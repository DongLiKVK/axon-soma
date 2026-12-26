class CircuitOpenError(RuntimeError):
    pass


class CircuitBreaker:
    def __init__(self, failure_threshold: int = 2, recovery_timeout: float = 1.0, half_open_probes: int = 1, clock=None) -> None:
        self.failure_threshold = failure_threshold
        self.recovery_timeout = recovery_timeout
        self.half_open_probes = half_open_probes
        self._clock = clock or (lambda: 0.0)
        self.state = "CLOSED"
        self.failures = 0

    async def call(self, fn):
        try:
            res = await fn()
            self.failures = 0
            return res
        except Exception:
            self.failures += 1
            if self.failures >= self.failure_threshold:
                self.state = "OPEN"
            raise
