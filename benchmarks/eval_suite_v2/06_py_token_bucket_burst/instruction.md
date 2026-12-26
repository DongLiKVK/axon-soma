Fix `TokenBucket` in `token_bucket.py`:
- Guard state with a lock for thread safety.
- Reject `cost <= 0` with `ValueError`.
- Never go negative on clock rollback (`max(0.0, now - self._last)`).
- Clamp tokens to `capacity` and support fractional refill accumulation.
