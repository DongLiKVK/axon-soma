class TokenBucket:
    def __init__(self, rate_per_sec: float, capacity: float, now: float = 0.0) -> None:
        self.rate = rate_per_sec
        self.capacity = capacity
        self.tokens = capacity
        self._last = now

    def take(self, cost: float, now: float) -> bool:
        elapsed = now - self._last
        self.tokens += elapsed * self.rate
        self._last = now
        if self.tokens >= cost:
            self.tokens -= cost
            return True
        return False
