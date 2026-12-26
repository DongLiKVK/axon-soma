Fix `backoff_delay_ms(base_ms: u64, attempt: u32, max_ms: u64) -> u64` in `src/lib.rs`.
- Return `0` when `max_ms == 0` or `base_ms == 0`.
- Compute `base_ms * 2^attempt` without integer or shift overflow, capped at `max_ms`.
