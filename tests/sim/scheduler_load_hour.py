#!/usr/bin/env python3
"""A saturated hour on one 4-slot mock engine, replayed at sim speed.

What the unit tests cannot say is what this proves: the lease scheduler, driven
from the real dispatch loop against an engine that answers `/props`, `/slots`
and `/cache`, keeps its promises under load — the eviction budget holds, no
class starves, prefills serialize, and a tool wait keeps its slot. Timings are
scaled (a turn is about a second, starvations are seconds not hours), so the
whole hour runs in well under three minutes.

    python3 tests/sim/scheduler_load_hour.py [path/to/llmherd]

Exit code is the number of failed checks.

The mix (`src/scheduler` classes, all as authenticated tenants so the claims
count): one `top` agent, two `high` agents, four `normal` agents (one of them
the long-tool-wait tenant), a `background` batch indexer hammering cold
prefills, and one `low` session that runs early and then not for a long idle
gap — the run after that gap is the boosted one.
"""
import os
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mock_halogen as M  # noqa: E402

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
PORT_PROXY = 11970
PORT_MOCK = 11971
SLOTS = 4
POOL = 4000              # KV positions: four ~2k contexts oversubscribe it
PREFILL_TPS = 5000.0     # scaled: a 3k cold prefill is 0.6 s, not 30 s
DECODE_TPS = 500.0
BUDGET = 3               # max_evictions_per_10min (the sim runs inside one window)
SMALL_PREFILL = 2000     # prefill_small_tokens: bigger ones pass the gate

# Scheduler tunables at sim scale. Every name here is a real `settings.scheduler`
# key; the values are the spec's defaults divided by roughly a thousand so an
# hour of pressure fits in a minute.
SCHED = {
    "telemetry_poll_s": 1,
    # engines coming and going are noticed by the health round: at sim
    # speed the 10 s default would dominate every scene.
    "health_round_s": 1,
    "park_grace_s": {"low": 0, "background": 0, "normal": 0, "high": 0},
    "top_park_s": 1,
    "min_steal_s": 0,
    "k_same": 2,
    "k_high": 1,
    "default_tool_timeout_s": 30,
    "network_grace_s": 2,
    "evict_immunity_s": 0,
    "max_evictions_per_10min": BUDGET,
    "default_short_s": 1,
    "long_threshold_s": 5,
    "prefill_small_tokens": SMALL_PREFILL,
    "low_prefill_max_stall_s": 1,
    "background_prefill_max_stall_s": 6,
    "prefill_gate_max_wait_s": 4,
    "low_boost_after_s": 3,
    "keepalive_s": 2,
    # `top` must not park the engine for the whole replay: release its slot
    # during a tool wait almost at once, and bound how long a top run that has
    # no slot may hold the engine throttled.
    "top_release_min_s": 1,
    "top_prefill_margin_s": 1,
    "top_run_bound_s": 20,
    "throttle_top_for_ms": 500,
    "prefill_gate_max_wait_s": 2,
    "warm_window_s": 300,
    "fair_half_life_s": 60,
    # The KV floors are tokens, so they scale with the 4k pool: at the default
    # 2048 / 8192 the background floor alone is twice the whole pool and no
    # background run could ever be admitted beside a warm normal conversation.
    "kv_margin_floor": {"low": 50, "background": 100},
}

KEY = "simkey-loadhour-0001"


class Poller(threading.Thread):
    """Samples the dashboard payload while the hour runs: what the lease board
    and the stall badges showed is only observable from the outside."""

    daemon = True

    def __init__(self, proxy):
        super().__init__()
        self.proxy = proxy
        self.stop_at: float | None = None
        self.states = {}          # slot -> highest state count seen
        self.stall_codes = {}     # code -> times seen
        self.held_seen = 0
        self.busy_peak = 0
        self.rows = 0
        self.evicted_seen = False

    def run(self):
        end = self.stop_at or (time.time() + 60)
        while time.time() < end:
            b = self.proxy.backend()
            slots = b.get("slots") or []
            busy = 0
            for s in slots:
                st = s.get("state")
                self.states[st] = self.states.get(st, 0) + 1
                if st in ("ACTIVE", "HELD"):
                    busy += 1
                if st == "HELD":
                    self.held_seen += 1
            self.busy_peak = max(self.busy_peak, busy)
            for row in b.get("stalls") or []:
                code = row.get("code") or "?"
                self.stall_codes[code] = self.stall_codes.get(code, 0) + 1
            self.rows += 1
            time.sleep(0.3)


def agent(proxy, out, name, turns, priority=None, prompt_tok=1500, growth=400,
          tool_turns=0, tool_wait=0.0, tool_timeout=None, start_delay=0.0,
          warm_after=0, max_queue_s=None):
    """One client: `turns` sequential chat turns with a tool wait between them.

    The first turn of a run pays a cold prefill; the follow-ups answer the tool
    call (a tool-result message), which is what keeps the lease HELD.
    """
    time.sleep(start_delay)
    for i in range(turns):
        extra = []
        if i > 0 and tool_turns:
            extra = [{"role": "tool", "tool_call_id": "call_prev", "content": "ok"}]
        tok = prompt_tok + i * growth if i > warm_after else 300
        res = proxy.chat(
            name, "halogen-mock", priority=priority, key=KEY, timeout=45,
            prompt=f"turn {i} of {name} " + ("x" * 40),
            extra=extra,
            tool_timeout=tool_timeout, max_queue_s=max_queue_s,
            mock={"Prefill-Tok": tok, "Cached-Tok": 0 if i == 0 else prompt_tok + (i - 1) * growth,
                  "Decode-Tok": 700, "Tool-Turns": tool_turns if i == 0 else 0},
        )
        out.append((name, i, res))
        if tool_wait and i < turns - 1:
            time.sleep(tool_wait)


def main():
    binary = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "target/debug/llmherd")
    if not os.path.exists(binary):
        print(f"no proxy binary at {binary}; run `cargo build` first")
        return 2
    rep = M.Report("scheduler_load_hour — 4-slot mock, saturated hour at sim speed")
    calls = f"/tmp/load_hour.calls.{os.getpid()}.jsonl"
    m = M.boot(port=PORT_MOCK, slots=SLOTS, pool=POOL, prefill_tps=PREFILL_TPS,
               decode_tps=DECODE_TPS, calls=calls)
    proxy = M.Proxy(binary, PORT_PROXY, [(m.url, "lease")], scheduler=SCHED,
                    tenants=[{"name": "load", "keys": [KEY]}])
    ok = proxy.start(45)
    rep.check("the proxy boots and lists the mock engine", ok)
    if not ok:
        print(proxy.tail(40))
        return rep.failed()

    # Lease mode is what makes any of this the scheduler's path.
    mode = ""
    for _ in range(40):
        mode = proxy.backend().get("scheduler", "")
        if mode == "lease":
            break
        time.sleep(0.5)
    rep.check("the engine resolved to lease mode", mode == "lease", mode)

    poller = Poller(proxy)
    poller.stop_at = time.time() + 120
    poller.start()

    results = []
    threads = [
        # one top agent, tool-calling, holds its slot through waits
        threading.Thread(target=agent, args=(proxy, results, "top-agent", 3),
                         kwargs=dict(priority="top", prompt_tok=900, growth=100, tool_turns=1,
                                     tool_wait=1.0, tool_timeout=6)),
        # two high agents
        threading.Thread(target=agent, args=(proxy, results, "high-1", 4),
                         kwargs=dict(priority="high", prompt_tok=700, growth=100)),
        threading.Thread(target=agent, args=(proxy, results, "high-2", 4),
                         kwargs=dict(priority="high", prompt_tok=700, growth=100)),
        # four normal agents; one of them is the long-tool-wait tenant
        threading.Thread(target=agent, args=(proxy, results, "norm-1", 3),
                         kwargs=dict(prompt_tok=600, growth=100, tool_turns=1, tool_wait=1.0, tool_timeout=300)),
        threading.Thread(target=agent, args=(proxy, results, "norm-2", 3),
                         kwargs=dict(prompt_tok=600, growth=100, tool_turns=1, tool_wait=0.8, tool_timeout=300)),
        threading.Thread(target=agent, args=(proxy, results, "norm-3", 3),
                         kwargs=dict(prompt_tok=600, growth=100, tool_turns=1, tool_wait=1.5, tool_timeout=5)),
        threading.Thread(target=agent, args=(proxy, results, "norm-4", 3), kwargs=dict(prompt_tok=600, growth=100)),
        # background batch indexer: cold 3k prefills back to back
        threading.Thread(target=agent, args=(proxy, results, "bg-index", 4),
                         kwargs=dict(priority="background", prompt_tok=3000, growth=200, max_queue_s=5)),
        # the low tenant: an early run, then a long starved gap, then a boosted run
        threading.Thread(target=agent, args=(proxy, results, "low-slow", 1),
                         kwargs=dict(priority="low", start_delay=0.0, max_queue_s=5)),
    ]
    t0 = time.time()
    print("hour replay starts", flush=True)
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    busy_secs = time.time() - t0

    # The starved `low` session: idle since its first run, then a new run that
    # must be boosted (`low_boost_after_s` is 3 s here) and must not wait forever.
    time.sleep(SCHED["low_boost_after_s"] + 1)
    low_late = proxy.chat("low-slow", "halogen-mock", priority="low", key=KEY,
                          timeout=45, mock={"Prefill-Tok": 700, "Decode-Tok": 120})
    results.append(("low-slow", 1, low_late))

    print(f"traffic done after {time.time()-t0:.1f}s", flush=True)

    # Deterministic displacement: four tool-wait fillers park the engine in
    # HELD, then a `top` request must take a slot — parking one HELD lease is
    # a preemption, so the displacement counter must move every single run.
    fill = []
    fts = [threading.Thread(target=agent, args=(proxy, fill, f"fill-{i}", 2),
                            kwargs=dict(tool_turns=1, tool_wait=6.0, tool_timeout=300,
                                        prompt_tok=600, growth=100))
           for i in range(4)]
    for t in fts:
        t.start()
    held = 0
    for _ in range(40):
        held = sum(1 for s in proxy.backend().get("slots") or []
                   if s.get("state") == "HELD")
        if held >= 4:
            break
        time.sleep(0.25)
    rep.check("the engine was full of tool waits before the top", held >= 4,
              f"HELD={held}")
    top_take = proxy.chat("top-park", "halogen-mock", priority="top", key=KEY,
                          timeout=45, mock={"Prefill-Tok": 300, "Decode-Tok": 70})
    rep.check("the top request took a slot from the full engine", top_take.code == 200,
              f"top answered {top_take.code} in {top_take.secs:.1f}s")
    for t in fts:
        t.join()
    results += fill

    poller.stop_at = time.time() + 0.5
    poller.join(timeout=10)

    # Every lease must be back: after the traffic, the engine drains to FREE or
    # PARKED within the park grace.
    states, drained = [], False
    for _ in range(40):
        states = [s.get("state") for s in (proxy.backend().get("slots") or [])]
        if states and all(s in ("FREE", "PARKED") for s in states):
            drained = True
            break
        time.sleep(0.5)

    evict = float(proxy.metrics().get(
        f'llmherd_scheduler_evictions_total{{engine="127.0.0.1:{PORT_MOCK}",cause="evict"}}', 0))
    steal = float(proxy.metrics().get(
        f'llmherd_scheduler_evictions_total{{engine="127.0.0.1:{PORT_MOCK}",cause="steal"}}', 0))
    preempt = float(proxy.metrics().get(
        f'llmherd_scheduler_evictions_total{{engine="127.0.0.1:{PORT_MOCK}",cause="preempt"}}', 0))
    waste_secs_1m = sum(float(v) for k, v in proxy.metrics().items()
                        if k.startswith('llmherd_waste_seconds{') and 'window="1m"' in k)
    waste_1m = float(proxy.backend().get("waste", {}).get("waste_1m") or 0.0)
    engine_evicted = m.cache_body()["evicted"]
    big = [w for w in m.prefills() if w[2] > SMALL_PREFILL]

    served = [r for _, _, r in results if r.code == 200]
    failed = [(n, i, r.code, r.text[:70]) for n, i, r in results if r.code != 200]
    print(f"\nhour replayed in {busy_secs:.1f}s: {len(served)}/{len(results)} turns served, "
          f"evict={evict:.0f} steal={steal:.0f} preempt={preempt:.0f}, "
          f"engine evictions={engine_evicted}, big prefills={len(big)}, "
          f"stall codes={sorted(poller.stall_codes)}")

    # `low` and `background` may be refused while starting them would push a warm
    # normal conversation out of the pool (spec "KV headroom margin"): that is a
    # 429 naming the rule. Nothing else may fail, and no higher class ever.
    refused = [(n, i) for n, i, r in results
               if n in ("bg-index", "low-slow") and r.code == 429
               and r.header("X-Queue-Stall") in ("kv_headroom", "load_high", "higher_active")]
    lost = [f for f in failed if (f[0], f[1]) not in refused]
    rep.check("every turn was served or refused by an admission rule",
              not lost, f"refused: {refused}, lost: {lost[:5]}")
    rep.check("the starved low run eventually ran (boost)", low_late.code == 200,
              f"low late run answered {low_late.code} after {low_late.secs:.1f}s")
    rep.check("displacements stayed inside the eviction budget",
              evict + steal <= BUDGET, f"evict {evict:.0f} + steal {steal:.0f} <= {BUDGET}")
    rep.check("the budget was actually exercised (some class was displaced)",
              evict + steal + preempt > 0, f"evict {evict:.0f} steal {steal:.0f} preempt {preempt:.0f}")
    rep.check("the mock oversubscribed its KV pool (real eviction pressure)",
              engine_evicted > 0, f"/cache evicted={engine_evicted}")
    rep.check("big prefills were serialized one at a time",
              not overlaps(big), f"{len(big)} gated prefills, overlap: {overlaps(big)[:3]}")
    rep.check("a lease stayed HELD across a tool wait", poller.held_seen > 0,
              f"HELD samples={poller.held_seen}, slot states={poller.states}")
    rep.check("the engine stayed busy while the hour ran", poller.busy_peak >= SLOTS - 1,
              f"peak busy slots={poller.busy_peak}/{SLOTS}")
    rep.check("queued requests reported stall reasons", bool(poller.stall_codes),
              f"codes={sorted(poller.stall_codes)}")
    rep.check("waste_1m stayed under the engine's own capacity",
              waste_secs_1m <= 60.0 * SLOTS,
              f"waste_seconds 1m={waste_secs_1m:.1f} GPU-s <= {60 * SLOTS}")
    rep.check("waste was collected (evictions left re-prefill to count)",
              waste_1m > 0.0 or waste_secs_1m > 0.0,
              f"waste_1m={waste_1m:.3f} waste_seconds_1m={waste_secs_1m:.1f}")
    rep.check("every lease came back (no leak after the hour)", drained,
              f"states={states}")

    code = rep.failed()
    proxy.stop()
    m.shutdown()
    try:
        os.remove(calls)
    except OSError:
        pass
    return code


def overlaps(windows):
    """Prefill windows that ran together — the prefill gate says there are none."""
    hits = []
    for i in range(len(windows)):
        for j in range(i + 1, len(windows)):
            a, b = windows[i], windows[j]
            if a[0] < b[1] and b[0] < a[1]:
                hits.append(f"{a[3]}@{a[0]:.2f} ~ {b[3]}@{b[0]:.2f}")
    return hits


if __name__ == "__main__":
    sys.exit(1 if main() else 0)
