Fix `AsyncJob` in `job_sm.py`:
- Allowed transitions: `pending -> running|cancelled`, `running -> completed|failed|cancelled`. All other transitions raise `ValueError`.
- `run(coro, timeout=None)` must move `pending -> running`, execute `coro`, move to `completed` on success, `failed` on exception (re-raising), and `cancelled` on timeout/cancellation (raising `TimeoutError` on timeout).
