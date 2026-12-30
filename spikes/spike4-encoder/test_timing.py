"""Timing unit tests (plan section 7). Run: python3 test_timing.py"""
import random
import sys

from timing import HoldNewestLimiter, quantize_delays

FAILURES = []


def check(name, cond, detail=""):
    print(f"{'PASS' if cond else 'FAIL'}  {name}  {detail}")
    if not cond:
        FAILURES.append(name)


def test_strictly_increasing_min_delay():
    rng = random.Random(1)
    pts = sorted(rng.uniform(0, 30) for _ in range(2000))
    delays = quantize_delays(pts, 30.0)
    check("strictly increasing / min 2cs", all(d >= 2 for d in delays),
          f"min delay {min(delays)}cs over {len(delays)} frames")


def test_static_gap_stop_clock():
    # One change at t=1, then static until stop at t=10.
    delays = quantize_delays([0.0, 1.0], 10.0)
    check("static gap carried by stop clock", delays == [100, 900],
          f"delays={delays}")


def test_same_tick_coalesce_pressure():
    # Burst of frames inside one centisecond: pushed apart by min delay.
    delays = quantize_delays([0.0, 0.001, 0.002, 0.003], 0.1)
    check("same-tick frames min-delay spaced", all(d >= 2 for d in delays),
          f"delays={delays}")


def test_hold_newest_single_change_then_static():
    for fps in (5, 10, 12, 15, 20):
        lim = HoldNewestLimiter(fps)
        emitted = []
        # Capture offers at 60Hz; content changes once at t=0.37, then static.
        change_t = 0.37
        for k in range(0, 181):  # 3 seconds
            t = k / 60
            frame = "changed" if t >= change_t else "initial"
            emitted += [(p, f) for (p, f) in lim.offer(t, frame)]
            emitted += lim.poll(t)
        emitted += lim.flush()
        changed = [p for (p, f) in emitted if f == "changed"]
        ok = bool(changed) and changed[0] - change_t <= 1.0 / fps + 1e-9
        check(f"hold-newest single change fps={fps}", ok,
              f"first changed emitted at {changed[0]:.3f}s "
              f"(change at {change_t}s, tick {1/fps:.3f}s)")


def test_hold_newest_keeps_newest_not_oldest():
    lim = HoldNewestLimiter(10)
    emitted = lim.offer(0.0, "a")          # immediate at start
    emitted += lim.offer(0.02, "b")        # held
    emitted += lim.offer(0.05, "c")        # replaces b
    emitted += lim.poll(0.1)               # tick emits c, never b
    frames = [f for (_p, f) in emitted]
    check("hold-newest drops superseded frame", frames == ["a", "c"],
          f"emitted={frames}")


def test_duration_error_2min_with_drops():
    rng = random.Random(7)
    fps = 10
    pts = []
    t = 0.0
    while t < 120.0:
        if rng.random() > 0.08:  # 8% dropped frames
            pts.append(t + rng.uniform(-0.004, 0.004))  # capture jitter
        t += 1.0 / fps
        if rng.random() < 0.01:
            t += rng.uniform(0.5, 3.0)  # static gaps
    pts = sorted(p for p in pts if p < 120.0)
    delays = quantize_delays(pts, 120.0)
    total_cs = sum(delays)
    err_ms = abs(total_cs * 10 - 120_000)
    check("duration error <=10ms over 2min with drops", err_ms <= 10,
          f"total {total_cs}cs, error {err_ms}ms, {len(pts)} frames")


def test_pause_excluded_by_caller_pts():
    # Caller subtracts paused intervals; a 5s pause must not add duration.
    delays = quantize_delays([0.0, 0.1, 0.2], 0.3)
    check("paused time excluded from pts", sum(delays) == 30,
          f"delays={delays}")


if __name__ == "__main__":
    test_strictly_increasing_min_delay()
    test_static_gap_stop_clock()
    test_same_tick_coalesce_pressure()
    test_hold_newest_single_change_then_static()
    test_hold_newest_keeps_newest_not_oldest()
    test_duration_error_2min_with_drops()
    test_pause_excluded_by_caller_pts()
    print(f"\n{len(FAILURES)} failure(s)")
    sys.exit(1 if FAILURES else 0)
