class SlidingWindowLimiter:
    def __init__(self, capacity: int, window_secs: float):
        if capacity <= 0 or window_secs <= 0:
            raise ValueError("capacity and window_secs must be positive")
        self.capacity = capacity
        self.window_secs = window_secs
        self._events: list[tuple[float, int]] = []

    def allow(self, now: float, cost: int = 1) -> bool:
        cutoff = now - self.window_secs
        self._events = [(ts, c) for ts, c in self._events if ts >= cutoff]
        used = sum(c for _, c in self._events)
        if used + 1 > self.capacity:
            return False
        self._events.append((now, cost))
        return True
