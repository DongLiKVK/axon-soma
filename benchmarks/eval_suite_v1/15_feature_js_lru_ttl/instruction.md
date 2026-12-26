Extend `LruCache` in `src/lru_cache.js`:

1. Accept an optional second constructor argument `options = {}` supporting `defaultTtlMs` (default `null`) and `nowFn` (default `() => Date.now()`).
2. Accept optional `ttlMs` in `set(key, value, ttlMs = this.defaultTtlMs)`. An entry expires when `nowFn() >= expiresAt`.
3. Add `stats()` returning `{ hits, misses, evictions, expired }` (expired reads count as both `expired` and `misses`).
4. Add regression tests covering `defaultTtlMs`, per-entry TTL, and `stats()` in `test/lru_cache.test.js`, and run `node test/lru_cache.test.js`.
