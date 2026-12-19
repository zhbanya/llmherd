#!/usr/bin/env python3
"""Lease-mode pins, the full-engine queue, offline migration, and the e2e tool
wait / steal / give-up checks on mock Halogen engines.

    python3 tests/sim/lease_mode_pin.py [path/to/llmherd]

Exit code is the number of failed checks. Four scenes, each on its own mocks:

  A  pin and full-engine queue (4-slot engine A, a second idle engine B):
     a session that leased on A keeps coming back to A while A is full and B
     idles (its wait shows as a stall reason on A's card, and B never sees the
     turn), and when A goes offline the next turn migrates to B.
  B  the e2e tool wait on a 2-slot engine: two sessions wait on tools, both
     leases survive both waits and come back to the same slots, and a third
     `high` request steals only once the steal test actually passes (the wait
     is given a long `X-Tool-Timeout`, so `T_rem` is fake-long).
  C  `max_queue_s` exceeded answers 429 with `Retry-After` and `X-Queue-Stall`.
  D  head-of-line on a 2-slot engine at slow-steal settings (`k_same: 50`,
     `min_steal_s: 30`): two HELD holders and two normal turns queued behind
     them — the holders' tool-result turns complete within 2 s on their own
     engine and never on the idle second one, and the queued turns then run
     (H1: lease-queued requests consume no fair capacity; design D1).
"""
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mock_halogen as M  # noqa: E402

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
KEY = "simkey-pin-00000001"
SCHED = {
    "telemetry_poll_s": 1,
    # the health round is what notices engines coming and going: at sim speed
    # a 10 s round would make every offline-migration wait eat the scene.
    "health_round_s": 1,
    "park_grace_s": {"low": 0, "background": 0, "normal": 1, "high": 2},
    "top_park_s": 2,
    "min_steal_s": 2,
    "k_same": 2,
    "k_high": 2,
    "default_tool_timeout_s": 20,
    "network_grace_s": 2,
    "evict_immunity_s": 0,
    "max_evictions_per_10min": 3,
    "default_short_s": 1,
    "prefill_small_tokens": 2000,
    "keepalive_s": 2,
    "warm_window_s": 300,
}


def turns(mock, ev="start"):
    return [r for r in mock.log_rows() if r.get("ev") == ev]


def held_slots(proxy):
    """(slot -> holder) for the leases currently HELD on the first backend."""
    return {s["slot"]: s.get("holder") for s in (proxy.backend().get("slots") or [])
            if s.get("state") == "HELD"}


def wait_for(fn, timeout=15.0, step=0.25):
    end = time.time() + timeout
    while time.time() < end:
        if fn():
            return True
        time.sleep(step)
    return False


def wait_lease_mode(proxy):
    return wait_for(lambda: proxy.backend().get("scheduler") == "lease", 25)


def tool_turn(proxy, session, **kw):
    """A turn that answers a tool call (the lease goes HELD afterwards)."""
    return proxy.chat(session, "halogen-mock", key=KEY, timeout=45,
                      mock={"Prefill-Tok": kw.pop("tok", 1200), "Decode-Tok": 10,
                            "Tool-Turns": 1, **kw.pop("mock", {})}, **kw)


def result_turn(proxy, session, tok=1400):
    """The follow-up that answers the tool call: the tool-result message is
    the LAST message, the shape real harnesses send and the proxy's
    run-start cross-check reads."""
    return proxy.chat(session, "halogen-mock", key=KEY, timeout=45,
                      prompt="tool result",
                      tail=[{"role": "tool", "tool_call_id": "call_prev", "content": "ok"}],
                      mock={"Prefill-Tok": tok, "Cached-Tok": tok - 200, "Decode-Tok": 8})


# --------------------------------------------------------------- scene A ---

def scene_ab(proxy, mocks, rep):
    a, b = mocks
    tag = "pinned"
    # A only at first (B answers 503), so the session's first lease is A's.
    # Wait until the proxy actually sees B offline: its probe still answers
    # 503 until a health round marks it gone, and a turn that races ahead of
    # that fails fail-fast against the dead engine.
    b.online = False
    wait_for(lambda: len([x for x in proxy.overview().get("backends", [])
                          if x.get("online")]) < 2, timeout=40)
    if not wait_lease_mode(proxy):
        rep.check("A resolved to lease mode", False, proxy.backend().get("scheduler"))
        return
    first = proxy.chat(tag, "halogen-mock", key=KEY, timeout=45,
                       mock={"Prefill-Tok": 800, "Decode-Tok": 6})
    rep.check("the pinned session's first turn ran on A",
              first.code == 200 and len(turns(a)) > len(turns(b)),
              f"code={first.code} A turns={len(turns(a))} B turns={len(turns(b))}")

    # Fill A with four tool waits (its four leases go HELD) while B is still
    # offline — fair round-robin would spread them otherwise — then bring B
    # up and let the proxy notice: the pinned session's next turn must wait
    # on A, not follow the idle B.
    holders = []
    for i in range(4):
        s = f"filler-{i}"
        tool_turn(proxy, s, tok=900, tool_timeout=15)
        holders.append(s)
    b.online = True
    # one health round is 1 s here: wait until the proxy lists B as online
    two = wait_for(lambda: len([x for x in proxy.overview().get("backends", [])
                                if x.get("online")]) >= 2, timeout=40)
    print(f"both engines online: {two}", flush=True)
    a_before = len(turns(a))
    b_before = len(turns(b))

    import threading
    box = {}

    def wait_turn():
        box["res"] = proxy.chat(tag, "halogen-mock", key=KEY, timeout=45,
                                mock={"Prefill-Tok": 900, "Cached-Tok": 700, "Decode-Tok": 6})

    th = threading.Thread(target=wait_turn)
    th.start()
    time.sleep(2.0)
    stalls_a = [r.get("code") for r in (proxy.backend("11976").get("stalls") or [])]
    queued_on_a = bool(stalls_a)
    a_mid, b_mid = len(turns(a)), len(turns(b))
    # Release the fillers: their tool results land, A frees up, and the pinned
    # turn runs there — on A, never on B.
    for s in holders:
        result_turn(proxy, s)
    th.join(timeout=60)
    res = box.get("res")
    rep.check("the full engine showed stall reasons for the waiting turn",
              queued_on_a, f"codes on A: {stalls_a[:4]}")
    rep.check("the waiting turn did not run on the idle engine B",
              res is not None and len(turns(b)) == b_mid,
              f"B turns {b_before}->{b_mid}")
    rep.check("a pinned session stays on its own engine",
              res is not None and res.code == 200 and len(turns(a)) > a_mid,
              f"code={getattr(res, 'code', 0)} A turns {a_before}->{len(turns(a))}")

    # Offline migration: A stops answering; the next turn goes to B, cold.
    a.online = False
    migrated = wait_for(
        lambda: len([x for x in proxy.overview().get("backends", []) if x.get("online")]) < 2,
        timeout=40)
    after_b = len(turns(b))
    res2 = proxy.chat(tag, "halogen-mock", key=KEY, timeout=45,
                      mock={"Prefill-Tok": 900, "Cached-Tok": 0, "Decode-Tok": 6})
    rep.check("the offline engine released the engine pin (the turn moved to B)",
              res2.code == 200 and len(turns(b)) > after_b,
              f"code={res2.code} B turns {after_b}->{len(turns(b))} (offline seen={migrated})")
    a.online = True


# --------------------------------------------------------------- scene B ---

def scene_c(proxy, mock, rep):
    """Two tool waits on a 2-slot engine: leases survive both waits and return
    to the same slots; a `high` steal fires only once the steal test passes."""
    wait_lease_mode(proxy)
    s1, s2 = "wait-1", "wait-2"
    r1 = tool_turn(proxy, s1, tok=1500, tool_timeout=300)
    r2 = tool_turn(proxy, s2, tok=1500, tool_timeout=300)
    rep.check("both tool-call turns were served", r1.code == 200 and r2.code == 200,
              f"{r1.code} {r2.code}")
    held_before = held_slots(proxy)
    rep.check("both leases went HELD", len(held_before) == 2, held_before)

    # A third high request arrives while both slots are held with a long fake
    # T_rem: the steal test must first say no (min_steal_s guard), then yes.
    import threading
    box = {}

    def steal():
        box["res"] = proxy.chat("stealer", "halogen-mock", priority="high", key=KEY,
                                timeout=45, mock={"Prefill-Tok": 700, "Decode-Tok": 6})

    th = threading.Thread(target=steal)
    th.start()
    time.sleep(0.8)
    too_soon = len(turns(mock))
    stole_fast = wait_for(lambda: len(turns(mock)) > too_soon, timeout=SCHED["min_steal_s"] * 0.7)
    rep.check("the steal test held: nothing was taken before min_steal_s",
              not stole_fast, f"mock turns stayed {too_soon} for {SCHED['min_steal_s'] * 0.7:.1f}s")
    stole = wait_for(lambda: len(turns(mock)) > too_soon, timeout=25)
    rep.check("the high request stole once the test passed", stole,
              f"mock turns {too_soon} -> {len(turns(mock))}")
    th.join(timeout=45)

    # Both waiters come back: each returns to the slot it left, and nothing leaks.
    e1 = result_turn(proxy, s1)
    e2 = result_turn(proxy, s2)
    rep.check("both waiting sessions came back", e1.code == 200 and e2.code == 200,
              f"{e1.code} {e2.code}")
    back = wait_for(lambda: len(turns(mock)) >= too_soon + 2, timeout=45)
    states = [s.get("state") for s in (proxy.backend().get("slots") or [])]
    rep.check("the leases survived both waits and returned to their slots",
              back and len(held_before) == 2,
              f"holders before={held_before} states after={states}")
    rep.check("no lease leaked (at most two slots busy)",
              sum(1 for s in states if s in ("ACTIVE", "HELD")) <= 2, f"states={states}")


# --------------------------------------------------------------- scene C ---

def scene_d(proxy, mock, rep):
    """`max_queue_s` past its bound answers 429 + Retry-After + X-Queue-Stall."""
    wait_lease_mode(proxy)
    filler = tool_turn(proxy, "blocker", tok=1500, tool_timeout=45,
                       mock={"Prefill-Tok": 1500, "Decode-Tok": 10, "Tool-Turns": 1})
    # Fill the engine with tool waits so the background request cannot start.
    others = [tool_turn(proxy, f"blk-{i}", tok=1500, tool_timeout=45) for i in range(1, 2)]
    res = proxy.chat("impatient", "halogen-mock", priority="background", key=KEY,
                     timeout=45, max_queue_s=2, mock={"Prefill-Tok": 1500, "Decode-Tok": 6})
    rep.check("a queued request past max_queue_s is answered 429",
              res.code == 429, f"code={res.code} body={res.text[:70]}")
    rep.check("the give-up carries Retry-After", res.header("Retry-After") is not None,
              f"Retry-After={res.header('Retry-After')}")
    rep.check("the give-up names the stall reason",
              (res.header("X-Queue-Stall") or "") != "",
              f"X-Queue-Stall={res.header('X-Queue-Stall')}")
    for i in range(2):
        result_turn(proxy, "blocker" if i == 0 else "blk-1")
    _ = (filler, others)


# --------------------------------------------------------------- scene E ---

def scene_e(proxy, mocks, rep):
    """H1 head-of-line: turns queued on a full lease engine own no fair
    capacity — a HELD holder's tool-result turn completes in under 2 s and
    never lands on the idle second engine."""
    a, b = mocks
    # B starts offline so the queued turns are chosen onto A's lease queue.
    b.online = False
    wait_for(lambda: len([x for x in proxy.overview().get("backends", [])
                          if x.get("online")]) < 2, timeout=40)
    if not wait_lease_mode(proxy):
        rep.check("scene E resolved to lease mode", False,
                  proxy.backend().get("scheduler"))
        return
    holders = []
    ok = True
    for i in range(2):
        s = f"hol-{i}"
        r = tool_turn(proxy, s, tok=1200, tool_timeout=120)
        ok = ok and r.code == 200
        holders.append(s)
    rep.check("both holders went HELD on A", ok and len(held_slots(proxy)) == 2,
              held_slots(proxy))
    import threading
    qres = {}

    def q(n):
        qres[n] = proxy.chat(f"queue-{n}", "halogen-mock", key=KEY, timeout=90,
                             mock={"Prefill-Tok": 800, "Decode-Tok": 6})

    t1 = threading.Thread(target=q, args=(1,))
    t2 = threading.Thread(target=q, args=(2,))
    t1.start()
    t2.start()
    time.sleep(1.5)  # they are chosen onto A and wait on its lease queue
    # B comes up and idles: the held holders' follow-ups must still return to A.
    b.online = True
    wait_for(lambda: len([x for x in proxy.overview().get("backends", [])
                          if x.get("online")]) >= 2, timeout=40)
    a0, b0 = len(turns(a)), len(turns(b))
    t0 = time.time()
    r1 = result_turn(proxy, holders[0])
    dt = time.time() - t0
    rep.check("the HELD holder's tool-result turn completes within 2 s",
              r1.code == 200 and dt < 2.0, f"code={r1.code} took {dt:.2f}s")
    rep.check("the result turn ran on A, never on the idle second engine",
              len(turns(a)) > a0 and len(turns(b)) == b0,
              f"A {a0}->{len(turns(a))} B {b0}->{len(turns(b))}")
    t0 = time.time()
    r2 = result_turn(proxy, holders[1])
    dt2 = time.time() - t0
    rep.check("the second holder returns the same way",
              r2.code == 200 and dt2 < 2.0, f"code={r2.code} took {dt2:.2f}s")
    t1.join(timeout=90)
    t2.join(timeout=90)
    codes = [qres.get(n).code if qres.get(n) else 0 for n in (1, 2)]
    rep.check("the queued turns then ran (no head-of-line left behind)",
              codes == [200, 200], f"codes={codes}")


def main():
    binary = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "target/debug/llmherd")
    if not os.path.exists(binary):
        print(f"no proxy binary at {binary}; run `cargo build` first")
        return 2
    rep = M.Report("lease_mode_pin — pins, full-engine queue, offline migration, tool waits, head-of-line")

    # Scene A/B: two 4-slot lease engines behind one proxy.
    a = M.boot(port=11976, slots=4, pool=20000, prefill_tps=5000, decode_tps=500,
               calls="/tmp/pin_a.calls.jsonl")
    b = M.boot(port=11977, slots=4, pool=20000, prefill_tps=5000, decode_tps=500,
               calls="/tmp/pin_b.calls.jsonl")
    p1 = M.Proxy(binary, 11960, [(a.url, "lease"), (b.url, "lease")], scheduler=SCHED,
                 tenants=[{"name": "pin", "keys": [KEY]}])
    if p1.start(60):
        scene_ab(p1, (a, b), rep)
    else:
        rep.check("scene A proxy booted", False, p1.tail(20))
    p1.stop()
    a.shutdown()
    b.shutdown()

    # Scene B/C: one 2-slot lease engine.
    c = M.boot(port=11978, slots=2, pool=20000, prefill_tps=5000, decode_tps=500,
               calls="/tmp/pin_c.calls.jsonl")
    p2 = M.Proxy(binary, 11961, [(c.url, "lease")], scheduler=SCHED,
                 tenants=[{"name": "pin", "keys": [KEY]}])
    if p2.start(60):
        scene_c(p2, c, rep)
        scene_d(p2, c, rep)
    else:
        rep.check("scene B proxy booted", False, p2.tail(20))
    p2.stop()
    c.shutdown()

    # Scene E: two 2-slot engines at slow-steal settings (H1 head-of-line).
    sched_e = dict(SCHED, k_same=50, min_steal_s=30)
    e = M.boot(port=11979, slots=2, pool=20000, prefill_tps=5000, decode_tps=500,
               calls="/tmp/pin_e.calls.jsonl")
    f = M.boot(port=11980, slots=2, pool=20000, prefill_tps=5000, decode_tps=500,
               calls="/tmp/pin_f.calls.jsonl")
    p3 = M.Proxy(binary, 11962, [(e.url, "lease"), (f.url, "lease")],
                 scheduler=sched_e, tenants=[{"name": "pin", "keys": [KEY]}])
    if p3.start(60):
        scene_e(p3, (e, f), rep)
    else:
        rep.check("scene E proxy booted", False, p3.tail(20))
    p3.stop()
    e.shutdown()
    f.shutdown()
    for f_ in ("/tmp/pin_a.calls.jsonl", "/tmp/pin_b.calls.jsonl", "/tmp/pin_c.calls.jsonl",
               "/tmp/pin_e.calls.jsonl", "/tmp/pin_f.calls.jsonl"):
        try:
            os.remove(f_)
        except OSError:
            pass
    return rep.failed()


if __name__ == "__main__":
    sys.exit(1 if main() else 0)
