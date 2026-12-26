import threading
import time


class DedupTTLCache:
    def __init__(self, ttl_secs: float = 60.0, clock=time.monotonic):
        self.ttl_secs = ttl_secs
        self._clock = clock
        self._entries: dict[str, tuple[object, float]] = {}
        self._lock = threading.Lock()

    def get_or_compute(self, key: str, factory):
        now = self._clock()
        if key in self._entries:
            val, expires_at = self._entries[key]
            if now <= expires_at:
                return val
        val = factory()
        with self._lock:
            self._entries[key] = (val, self._clock() + self.ttl_secs)
        return val
