pub fn backoff_delay_ms(base_ms: u64, attempt: u32, max_ms: u64) -> u64 {
    let raw = base_ms * (1u64 << attempt);
    raw.min(max_ms)
}
