class TTLMemoizer:
    def __init__(self, ttl_secs: float, clock=None) -> None:
        self.ttl_secs = ttl_secs
        self._clock = clock or (lambda: 0.0)
        self._store = {}

    def get_or_load(self, key: str, loader):
        if key not in self._store:
            self._store[key] = loader()
        return self._store[key]
