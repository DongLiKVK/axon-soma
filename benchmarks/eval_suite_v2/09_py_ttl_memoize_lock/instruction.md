Fix `TTLMemoizer` in `ttl_memo.py`:
- Cache values for `ttl_secs` using injectable `clock`.
- Prevent thundering herd: concurrent misses for the same key call `loader()` exactly once.
- Exceptions raised by `loader()` must NOT be cached and must propagate.
- Entries expire when `now >= expires_at`.
