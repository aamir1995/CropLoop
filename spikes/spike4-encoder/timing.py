"""Plan section 7 timing: actual-timestamp quantization + hold-newest limiter.

- Presentation time = elapsed minus paused intervals (caller supplies pts).
- q = round(pts * 100) centiseconds, strictly increasing, min delay 2cs.
- Static periods: no frames arrive; the next frame's timestamp (or the
  stop clock) carries the gap. Delays are differences of quantized pts,
  never an assumed schedule.
"""


def quantize_delays(pts_list, stop_pts):
    """Return per-frame delays in centiseconds.

    pts_list: presentation timestamps (s) of captured frames, ascending.
    stop_pts: presentation time at Stop; sets the final frame's duration.
    """
    if not pts_list:
        return []
    qs = []
    for pts in pts_list:
        q = round(pts * 100)
        if qs and q < qs[-1] + 2:
            q = qs[-1] + 2  # strictly increasing, min delay 2cs
        qs.append(q)
    stop_q = max(round(stop_pts * 100), qs[-1] + 2)
    delays = [qs[i + 1] - qs[i] for i in range(len(qs) - 1)]
    delays.append(stop_q - qs[-1])
    return delays


class HoldNewestLimiter:
    """Frame-rate limiter that holds the newest frame and emits it on the
    next tick. Emits immediately at start/resume; flush() on stop.
    """

    def __init__(self, fps):
        self.interval = 1.0 / fps
        self.next_tick = None
        self.held = None  # (pts, frame)

    def start(self, t):
        self.next_tick = t
        self.held = None

    def offer(self, pts, frame):
        """Offer a captured frame; returns list of (pts, frame) to emit."""
        if self.next_tick is None:
            self.start(pts)
        self.held = (pts, frame)  # newest wins, older held frame dropped
        if pts >= self.next_tick:
            out = [self.held]
            self.held = None
            # Advance tick past pts without accumulating drift debt.
            while self.next_tick <= pts:
                self.next_tick += self.interval
            return out
        return []

    def poll(self, t):
        """Timer tick: emit held frame if its tick has arrived."""
        if self.held is not None and t >= self.next_tick:
            out = [self.held]
            self.held = None
            while self.next_tick <= t:
                self.next_tick += self.interval
            return out
        return []

    def flush(self):
        """On stop: emit whatever is held so the last change is not lost."""
        if self.held is not None:
            out = [self.held]
            self.held = None
            return out
        return []
