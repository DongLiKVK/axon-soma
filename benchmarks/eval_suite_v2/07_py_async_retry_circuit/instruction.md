Fix `CircuitBreaker` in `circuit_breaker.py`:
- Open after `failure_threshold` consecutive failures.
- While `OPEN` and before `recovery_timeout` elapses, raise `CircuitOpenError` without calling `fn`.
- After `recovery_timeout`, transition to `HALF_OPEN` and allow at most `half_open_probes` probe calls concurrently; excess calls raise `CircuitOpenError`.
- A successful probe closes the breaker and resets failure count; a failed probe re-opens it immediately.
