Fix the concurrency and TTL expiration bugs in `DedupTTLCache.get_or_compute` in `dedup_cache.py`:

1. Under concurrent threads requesting the same missing or expired key, `factory()` must execute exactly once and all callers must receive that value.
2. An entry is expired when `now >= expires_at` (not `now > expires_at`).
3. If `factory()` raises an exception, nothing stale/broken may be stored, and subsequent calls must retry cleanly.
