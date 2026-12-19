#!/usr/bin/env python3
"""A mock Halogen engine plus the small harness the lease-scheduler sims share.

The mock is an OpenAI chat server that also answers the endpoints the lease
scheduler reads from a real Halogen: `/props` (total_slots), `/slots` (per-slot
rows), `/cache` (pool.positions / used / held_regions / evicted / entries /
max_entries / stale_s) and the llama.cpp `llamacpp:kv_cache_usage` gauge on
`/metrics` (see `src/scheduler/telemetry.rs`). Nothing is measured from real
compute: a turn sleeps `prefill_tok / PREFILL_TPS` and then streams
`decode_tok` chunks, so a saturated hour fits in seconds and repeats the same
way.

Run as a server:  MOCK_PORT=11980 python3 mock_halogen.py
Or import it from a sim and call `boot(...)` (see scheduler_load_hour.py).

Knobs — env (global), then per-request headers (win):

  MOCK_PORT            listen port (required)                        11980
  MOCK_MODEL           model name it lists                    halogen-mock
  MOCK_SLOTS           /props total_slots                                 4
  MOCK_POOL            /cache pool.positions (tokens)                131072
  MOCK_MAX_ENTRIES     /cache max_entries (HALOGEN_CACHE_ENTRIES)        28
  MOCK_PREFILL_TPS     prefill tokens per second                       1000
  MOCK_DECODE_TPS      decode tokens per second                          70
  MOCK_CALLS           JSONL timing log        /tmp/mock_<port>.calls.jsonl
  MOCK_STALE_S         /cache stale_s value (unset: not reported)

  X-Mock-Prefill-Tok   tokens this turn prefills (default: body bytes / 4)
  X-Mock-Cached-Tok    of those, served from cache (`timings.cache_n`)     0
  X-Mock-Decode-Tok    tokens this turn decodes                            8
  X-Mock-Sleep         extra seconds to hold the slot before answering     0
  X-Mock-Tool-Turns    answer tool_calls this many turns, then stop        0
  X-Mock-Evict         bump the engine's `evicted` counter by N            0
  X-Mock-No-Usage      "1" answers without usage/timings (fallback path)

Every turn is logged to MOCK_CALLS as JSON lines, which is what the sims read
to prove prefills serialized and slots stayed busy:

  {"ev":"start","t":...,"port":...,"slot":n,"session":...,"prefill_tok":...}
  {"ev":"prefill_end","t":...,"slot":n,"session":...}
  {"ev":"end","t":...,"slot":n,"session":...,"tool":true,"secs":...}

The harness at the bottom (`Proxy`, `http`, `Report`) boots a real llmherd on a
scratch appconf that points only at mocks, and reads its dashboard payload and
`/metrics` back; both sims use it so neither touches the repo's `config/`.
"""
import base64
import json
import os
import shutil
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse


def env_num(name, default, cast=float):
    raw = os.environ.get(name)
    if raw is None or raw == "":
        return default
    return cast(raw)


class Mock:
    """One mock engine: knobs, live slot rows and an LRU KV-cache model."""

    def __init__(self, port=None, **over):
        self.port = int(port if port is not None else env_num("MOCK_PORT", 11980, int))
        self.model = over.get("model") or os.environ.get("MOCK_MODEL", "halogen-mock")
        self.slots = int(over.get("slots", env_num("MOCK_SLOTS", 4, int)))
        self.pool = int(over.get("pool", env_num("MOCK_POOL", 131072, int)))
        self.max_entries = int(over.get("max_entries", env_num("MOCK_MAX_ENTRIES", 28, int)))
        self.prefill_tps = float(over.get("prefill_tps", env_num("MOCK_PREFILL_TPS", 1000.0)))
        self.decode_tps = float(over.get("decode_tps", env_num("MOCK_DECODE_TPS", 70.0)))
        self.stale_s = over.get("stale_s", os.environ.get("MOCK_STALE_S"))
        self.calls = over.get("calls") or os.environ.get(
            "MOCK_CALLS", f"/tmp/mock_{self.port}.calls.jsonl")
        self.lock = threading.Lock()
        self.online = True
        # One row per engine slot: None free, else the session in it.
        self.slot_of = [None] * self.slots
        # KV model: session -> resident context tokens, in service order (LRU).
        self.resident = {}
        self.resident_order = []
        self.evicted = 0
        # Answered tool-call turns per session, for the turn script.
        self.tool_turns = {}
        self.logf = open(self.calls, "w")
        self._server = None

    @property
    def url(self):
        return f"http://127.0.0.1:{self.port}"

    def shutdown(self):
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        try:
            self.logf.close()
        except Exception:
            pass

    # -- KV cache model -----------------------------------------------------

    def note_ctx(self, session, ctx):
        """A turn finished with `ctx` tokens resident. Keep the pool inside
        `pool.positions`; every conversation dropped is one `evicted`."""
        with self.lock:
            if session in self.resident:
                self.resident_order.remove(session)
            self.resident[session] = ctx
            self.resident_order.append(session)
            total = sum(self.resident.values())
            while total > self.pool and len(self.resident_order) > 1:
                victim = self.resident_order.pop(0)
                total -= self.resident.pop(victim)
                self.evicted += 1

    def bump_evicted(self, n):
        with self.lock:
            self.evicted += int(n)

    def take_slot(self, session):
        with self.lock:
            for i, holder in enumerate(self.slot_of):
                if holder is None:
                    self.slot_of[i] = session
                    return i
            return -1

    def free_slot(self, i):
        with self.lock:
            if 0 <= i < self.slots:
                self.slot_of[i] = None

    def busy_count(self):
        with self.lock:
            return sum(1 for h in self.slot_of if h is not None)

    def slots_body(self):
        with self.lock:
            return {
                "slots": [
                    {
                        "index": i,
                        "busy": self.slot_of[i] is not None,
                        "state": "busy" if self.slot_of[i] is not None else "free",
                        "ctx_tokens": (self.resident.get(self.slot_of[i], 0)
                                       if self.slot_of[i] else 0),
                    }
                    for i in range(self.slots)
                ]
            }

    def cache_body(self):
        with self.lock:
            used = sum(self.resident.values())
            held = len(self.resident)
            body = {
                "pool": {
                    "positions": self.pool,
                    "used": used,
                    "held_regions": held,
                    "waiting_for_room": 0,
                    "waiting_s": 0.0,
                },
                "evicted": self.evicted,
                "entries": min(self.max_entries, held * 3),
                "max_entries": self.max_entries,
            }
            if self.stale_s is not None:
                body["stale_s"] = float(self.stale_s)
            return body

    def log(self, **row):
        row.setdefault("t", round(time.time(), 3))
        row.setdefault("port", self.port)
        with self.lock:
            self.logf.write(json.dumps(row) + "\n")
            self.logf.flush()

    def log_rows(self):
        try:
            return [json.loads(l) for l in open(self.calls) if l.strip()]
        except FileNotFoundError:
            return []

    def prefills(self):
        """(start, prefill_end, tokens, session) for every turn that prefilled
        more than nothing — the windows the prefill gate must serialize."""
        rows = self.log_rows()
        out = []
        open_at = {}
        for r in rows:
            key = (r.get("slot"), r.get("session"))
            if r.get("ev") == "start":
                open_at[key] = r
            elif r.get("ev") == "prefill_end" and key in open_at:
                s = open_at.pop(key)
                if s.get("prefill_tok", 0) - s.get("cached_tok", 0) > 0:
                    out.append((s["t"], r["t"], s["prefill_tok"], s["session"]))
        return out


class Handler(BaseHTTPRequestHandler):
    """Serves the mock in `self.mock` (one Mock per process)."""

    protocol_version = "HTTP/1.1"
    mock = None  # bound by `boot()`; every request runs against it

    def log_message(self, *a):
        pass

    # -- plumbing -----------------------------------------------------------

    def _json(self, code, obj):
        data = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _sse(self, chunk_obj):
        self.wfile.write(("data: " + json.dumps(chunk_obj) + "\n\n").encode())
        self.wfile.flush()

    def _num(self, name, default, cast=float):
        """A numeric header, junk-tolerant: anything unreadable is the default."""
        raw = self.headers.get(name)
        if raw is None:
            return default
        try:
            return cast(raw)
        except (TypeError, ValueError):
            return default

    # -- GET: engine endpoints ---------------------------------------------

    def do_GET(self):
        m = self.mock
        if m is None:
            return self._json(500, {"error": "mock not bound"})
        p = urlparse(self.path).path
        if not m.online:
            return self._json(503, {"error": "mock is offline"})
        if p == "/v1/models":
            return self._json(200, {"object": "list",
                                     "data": [{"id": m.model, "object": "model"}]})
        if p == "/props":
            return self._json(200, {"total_slots": m.slots, "model": m.model})
        if p == "/health":
            return self._json(200, {"ok": True, "slots": m.slots})
        if p == "/slots":
            return self._json(200, m.slots_body())
        if p == "/cache":
            return self._json(200, m.cache_body())
        if p == "/metrics":
            with m.lock:
                used = sum(m.resident.values())
            usage = used / m.pool if m.pool else 0.0
            data = (
                "# HELP llamacpp:kv_cache_usage KV cache usage, fraction 0..1\n"
                "# TYPE llamacpp:kv_cache_usage gauge\n"
                f"llamacpp:kv_cache_usage {usage:.4f}\n"
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; version=0.0.4")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            return self.wfile.write(data)
        if p == "/":
            return self._json(200, {"ok": True, "mock": "halogen"})
        return self._json(404, {"error": "not found"})

    # -- POST: chat ---------------------------------------------------------

    def do_POST(self):
        m = self.mock
        if m is None:
            return self._json(500, {"error": "mock not bound"})
        p = urlparse(self.path).path
        n = int(self.headers.get("Content-Length", 0) or 0)
        raw = self.rfile.read(n) if n else b"{}"
        if not m.online:
            return self._json(503, {"error": "mock is offline"})
        if p not in ("/v1/chat/completions", "/v1/completions"):
            return self._json(404, {"error": "not found"})
        try:
            body = json.loads(raw or b"{}")
        except Exception:
            body = {}

        session = self.headers.get("X-Session-Id") or "anon"
        stream = bool(body.get("stream"))
        prefill_tok = self._num("X-Mock-Prefill-Tok", max(1, len(raw) // 4), int)
        cached_tok = self._num("X-Mock-Cached-Tok", 0, int)
        decode_tok = self._num("X-Mock-Decode-Tok", 8, int)
        sleep_s = self._num("X-Mock-Sleep", 0.0)
        evict = self._num("X-Mock-Evict", 0, int)
        tool_turns = self._num("X-Mock-Tool-Turns", 0, int)
        no_usage = (self.headers.get("X-Mock-No-Usage") or "") == "1"

        # A tool result at the tail answers the previous tool call: the turn
        # script counts answered tool turns, so a continuation re-arms it.
        answered_tool = _last_is_tool_result(body)
        turn_no = m.tool_turns.get(session, 0)
        want_tool = (not answered_tool) and turn_no < tool_turns
        m.tool_turns[session] = turn_no + 1 if want_tool else 0
        if evict:
            m.bump_evicted(evict)

        slot = m.take_slot(session)
        started = time.time()
        m.log(ev="start", slot=slot, session=session, prefill_tok=prefill_tok,
              cached_tok=cached_tok, decode_tok=decode_tok, tool=bool(want_tool),
              stream=stream)
        try:
            prefill_s = float(max(prefill_tok - cached_tok, 0)) / m.prefill_tps
            time.sleep(min(sleep_s, 30.0) + prefill_s)
            m.log(ev="prefill_end", slot=slot, session=session)
            if stream:
                self._stream(want_tool, decode_tok, prefill_tok, cached_tok,
                             prefill_s, no_usage)
            else:
                self._answer(want_tool, decode_tok, prefill_tok, cached_tok,
                             prefill_s, no_usage)
            m.note_ctx(session, prefill_tok + decode_tok)
        finally:
            m.free_slot(slot)
            m.log(ev="end", slot=slot, session=session, tool=bool(want_tool),
                  secs=round(time.time() - started, 3))

    def _usage(self, prefill_tok, cached_tok, prefill_s, decode_tok, no_usage):
        if no_usage:
            return {}
        return {
            "usage": {
                "prompt_tokens": prefill_tok,
                "completion_tokens": decode_tok,
                "total_tokens": prefill_tok + decode_tok,
            },
            "timings": {
                "prompt_n": max(prefill_tok - cached_tok, 0),
                "cache_n": cached_tok,
                "prompt_ms": prefill_s * 1000.0,
                "predicted_n": decode_tok,
                "predicted_ms": decode_tok / (self.mock.decode_tps if self.mock else 1.0) * 1000.0,
            },
        }

    def _tool_payload(self):
        return [{
            "id": "call_%d" % int(time.time() * 1000),
            "type": "function",
            "function": {"name": "mock_tool", "arguments": "{\"n\":1}"},
        }]

    def _answer(self, want_tool, decode_tok, prefill_tok, cached_tok, prefill_s, no_usage):
        msg = {"role": "assistant", "content": "" if want_tool else "mock answer"}
        if want_tool:
            msg["tool_calls"] = self._tool_payload()
        out = {
            "id": "mock",
            "object": "chat.completion",
            "model": self.mock.model if self.mock else "mock",
            "choices": [{"index": 0, "message": msg,
                         "finish_reason": "tool_calls" if want_tool else "stop"}],
        }
        out.update(self._usage(prefill_tok, cached_tok, prefill_s, decode_tok, no_usage))
        self._json(200, out)

    def _stream(self, want_tool, decode_tok, prefill_tok, cached_tok, prefill_s, no_usage):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        first = {"choices": [{"index": 0, "delta": {"tool_calls": self._tool_payload()}
                              if want_tool else {"content": "m"}}]}
        self._sse(first)
        rate = self.mock.decode_tps if self.mock else 1.0
        step = 1.0 / rate if rate > 0 else 0.0
        for _ in range(max(decode_tok - 1, 0)):
            time.sleep(min(step, 0.05))
            self._sse({"choices": [{"index": 0, "delta": {"content": "."}}]})
        tail = {"choices": [{"index": 0, "delta": {},
                             "finish_reason": "tool_calls" if want_tool else "stop"}]}
        tail.update(self._usage(prefill_tok, cached_tok, prefill_s, decode_tok, no_usage))
        self._sse(tail)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def _last_is_tool_result(body):
    msgs = body.get("messages") if isinstance(body, dict) else None
    if not isinstance(msgs, list) or not msgs:
        return False
    last = msgs[-1]
    return isinstance(last, dict) and last.get("role") in ("tool", "toolResult", "tool_result")


class _Server(ThreadingHTTPServer):
    """Threading server with a real accept backlog: the sims keep many proxy
    connections in flight, and the stock backlog of 5 resets under it."""

    daemon_threads = True
    request_queue_size = 128


def boot(**over):
    """Start a mock engine on its own thread; return the Mock."""
    mock = Mock(**over)
    handler = type("Bound", (Handler,), {"mock": mock})
    server = _Server(("127.0.0.1", mock.port), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    mock._server = server
    return mock


# ---------------------------------------------------------------- harness --
# A real proxy process on a scratch appconf that points only at mocks, plus the
# little HTTP / report helpers both sims need. Keeping them here means a sim
# file is traffic and assertions only.


def http(url, body=None, headers=None, timeout=120):
    """One HTTP call. Returns (status, headers, text); a transport error comes
    back as (0, {}, str(err)) so a sim can assert instead of catching."""
    hdrs = {"Content-Type": "application/json"}
    hdrs.update(headers or {})
    data = body.encode() if isinstance(body, str) else body if body is not None else None
    req = urllib.request.Request(url, data=data, headers=hdrs)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, dict(r.headers), r.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers or {}), e.read().decode("utf-8", "replace")
    except Exception as e:  # noqa: BLE001 - the sim wants the fact, not the type
        return 0, {}, str(e)


class Result:
    """One chat turn as the client saw it."""

    def __init__(self, code, headers, text, secs):
        self.code = code
        self.headers = headers or {}
        self.text = text
        self.secs = secs

    def header(self, name):
        for k, v in self.headers.items():
            if k.lower() == name.lower():
                return v
        return None

    def __repr__(self):
        return f"Result({self.code}, {self.secs:.1f}s)"


class Proxy:
    """A llmherd process with its own scratch config: mock backends only, its
    own request log and tenant store, nothing from the repo's real `config/`."""

    def __init__(self, binary, port, backends, scheduler=None, settings=None,
                 tenants=None, ui_password="simpass"):
        self.port = int(port)
        self.binary = binary
        self.ui_password = ui_password
        self.dir = tempfile.mkdtemp(prefix="llmherd-sim.")
        self.logf = open(os.path.join(self.dir, "proxy.log"), "w")
        tenants_file = os.path.join(self.dir, "tenants.yaml")
        conf = {
            "backends": [{"url": u, "scheduler": m} for (u, m) in backends],
            "models": [],
            "settings": {
                "port": self.port,
                "host": "127.0.0.1",
                "timeout": 300,
                "stuck_timeout": 60,
                "detect_backend_slots": True,
                "tenant_priority": "global",
                "request_log_path": os.path.join(self.dir, "requests.jsonl"),
                "tenants_file": tenants_file,
                "web_ui": {"password": ui_password},
            },
        }
        if tenants:
            with open(tenants_file, "w") as f:
                f.write(_yaml_tenants(tenants))
        if settings:
            conf["settings"].update(settings)
        if scheduler:
            conf["settings"]["scheduler"] = scheduler
        self.conf_path = os.path.join(self.dir, "appconf.yaml")
        with open(self.conf_path, "w") as f:
            _dump_yaml(conf, f)
        self.proc = None

    @property
    def url(self):
        return f"http://127.0.0.1:{self.port}"

    def start(self, wait_s=60):
        self.proc = subprocess.Popen(
            [self.binary, "--no-tui", "-c", self.conf_path, "--port", str(self.port)],
            stdout=self.logf, stderr=subprocess.STDOUT)
        deadline = time.time() + wait_s
        while time.time() < deadline:
            code, _, _ = http(self.url + "/health", timeout=2)
            if code == 200 and self.model_up():
                return True
            time.sleep(0.25)
        return False

    def model_up(self):
        """True once a mock backend has been probed and its model is listed."""
        code, _, body = http(self.url + "/v1/models", timeout=3)
        return code == 200 and '"id"' in body

    def stop(self):
        if self.proc:
            try:
                self.proc.terminate()
                self.proc.wait(timeout=10)
            except Exception:
                try:
                    self.proc.kill()
                except Exception:
                    pass
        try:
            self.logf.close()
        except Exception:
            pass
        shutil.rmtree(self.dir, ignore_errors=True)

    def tail(self, n=40):
        try:
            return "".join(open(self.log_path).readlines()[-n:]) if False else \
                "".join(open(os.path.join(self.dir, "proxy.log")).readlines()[-n:])
        except Exception:
            return ""

    # -- operator views (Basic auth, like `curl -u` on the dashboard) -------

    def _auth(self):
        tok = base64.b64encode(f"admin:{self.ui_password}".encode()).decode()
        return {"Authorization": "Basic " + tok}

    def overview(self, window="5m"):
        code, _, body = http(f"{self.url}/ui/api/overview?window={window}",
                             headers=self._auth(), timeout=20)
        try:
            return json.loads(body)
        except Exception:
            return {}

    def backend(self, needle=""):
        """The overview payload row of one backend (first match by label)."""
        for b in self.overview().get("backends", []):
            if needle in str(b.get("label", "")) or not needle:
                return b
        return {}

    def metrics(self):
        _, _, body = http(self.url + "/metrics", timeout=20)
        out = {}
        for line in body.splitlines():
            if line.startswith("#") or " " not in line:
                continue
            name, val = line.rsplit(" ", 1)
            out[name] = val
        return out

    def counter(self, prefix):
        """Sum of every metric line whose name starts with `prefix`."""
        return sum(float(v) for k, v in self.metrics().items() if k.startswith(prefix))

    def chat(self, session, model, priority=None, key=None, timeout=120,
             prompt=None, mock=None, tool_timeout=None, max_queue_s=None,
             stream=False, extra=None, tail=None):
        """One chat turn. `key` authenticates the tenant (what makes a priority
        claim count at all); `mock` carries X-Mock-* knobs for the mock.
        `tail` appends messages AFTER the user turn — a tool-result message
        goes there, since the last message of a tool-result request is the
        tool result (what the proxy's run-start cross-check reads)."""
        body = json.dumps({
            "model": model,
            "stream": stream,
            "messages": (extra or []) + [{"role": "user", "content": prompt or f"turn for {session}"}] + (tail or []),
        })
        hdrs = {"X-Session-Id": session}
        if priority:
            hdrs["X-Session-Priority"] = priority
        if key:
            hdrs["X-Api-Key"] = key
        if tool_timeout:
            hdrs["X-Tool-Timeout"] = str(tool_timeout)
        if max_queue_s:
            hdrs["X-Max-Queue-Seconds"] = str(max_queue_s)
        for k, v in (mock or {}).items():
            hdrs[f"X-Mock-{k}"] = str(v)
        t0 = time.time()
        # The Python mock resets pooled connections once in a while under
        # concurrent load (a harness artifact no real engine shows), and the
        # proxy surfaces that as a 500 "error sending request". A harness
        # retries that; so do we.
        for _ in range(3):
            code, rhdr, text = http(self.url + "/v1/chat/completions", body=body,
                                    headers=hdrs, timeout=timeout)
            if not (code == 500 and "error sending request" in text):
                break
            time.sleep(0.2)
        return Result(code, rhdr, text, time.time() - t0)


class Report:
    """Assertion tally printed as a short table; `failed()` gives the exit code."""

    def __init__(self, title):
        self.title = title
        self.rows = []

    def check(self, name, ok, detail=""):
        self.rows.append(("PASS" if ok else "FAIL", name, str(detail)))
        return bool(ok)

    def failed(self):
        print(f"\n== {self.title} ==")
        print(f"{'result':6}  {'check':54} detail")
        for st, name, detail in self.rows:
            print(f"{st:6}  {name:54} {detail}")
        bad = sum(1 for st, _, _ in self.rows if st == "FAIL")
        print(f"\n{len(self.rows)} checks, {bad} failed")
        return bad


def _yaml_tenants(tenants):
    out = ["tenants:"]
    for t in tenants:
        out.append(f"  - name: {t['name']}")
        out.append("    keys:")
        for k in t.get("keys", []):
            out.append(f"      - {k}")
    return "\n".join(out) + "\n"


def _dump_yaml(obj, f, indent=0):
    """Minimal YAML writer for the config shapes above."""
    pad = "  " * indent
    if isinstance(obj, dict):
        for k, v in obj.items():
            if isinstance(v, dict) and v:
                f.write(f"{pad}{k}:\n")
                _dump_yaml(v, f, indent + 1)
            elif isinstance(v, list):
                if v:
                    f.write(f"{pad}{k}:\n")
                    _dump_yaml(v, f, indent + 1)
                else:
                    f.write(f"{pad}{k}: []\n")
            else:
                f.write(f"{pad}{k}: {_scalar(v)}\n")
    elif isinstance(obj, list):
        for v in obj:
            if isinstance(v, dict):
                first = True
                for k, val in v.items():
                    lead = f"{pad}- " if first else f"{pad}  "
                    first = False
                    if isinstance(val, (dict, list)) and val:
                        f.write(f"{lead}{k}:\n")
                        _dump_yaml(val, f, indent + 2)
                    else:
                        f.write(f"{lead}{k}: {_scalar(val)}\n")
            else:
                f.write(f"{pad}- {_scalar(v)}\n")


def _scalar(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if v is None:
        return "null"
    if isinstance(v, (int, float)):
        return str(v)
    s = str(v)
    if s == "" or any(c in s for c in ":#{}[]&,*"):
        return '"' + s.replace('"', '\\"') + '"'
    return s


if __name__ == "__main__":
    m = boot()
    print(f"mock halogen on {m.url} (slots={m.slots}, pool={m.pool}, "
          f"prefill={m.prefill_tps} t/s, decode={m.decode_tps} t/s)")
    try:
        while True:
            time.sleep(3600)
    except KeyboardInterrupt:
        m.shutdown()
