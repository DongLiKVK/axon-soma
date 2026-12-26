Trace correlation ID `corr-9821f4` across `logs/gateway.log`, `logs/auth.log`, `logs/worker.log`, and `logs/billing.log` (~1,000 lines total).

Write `trace_verdict.json` with:
- `"correlation_id"`
- `"failing_service"`
- `"http_status"` (integer)
- `"idempotency_key"`
