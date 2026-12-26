Fix the root-cause bugs in `SlidingWindowLimiter.allow(now, cost=1)` in `limiter.py`:

1. Events recorded at `ts <= now - window_secs` are expired and must be pruned (exact expiry boundary).
2. Passing `cost <= 0` must raise `ValueError`.
3. Capacity check must account for the full `cost` rather than assuming `1`.
Note: hidden boundary and multi-cost tests will be run after you finish.
