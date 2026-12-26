Fix `truncate_utf8(s: &str, max_bytes: usize) -> String` in `src/truncate.rs`:

1. If `s.len() <= max_bytes`, return `s.to_string()`.
2. If `max_bytes < 3`, do not underflow and do not append `"..."`; return the longest valid UTF-8 prefix whose byte length is `<= max_bytes`.
3. Otherwise (`max_bytes >= 3`), return the longest valid UTF-8 prefix fitting within `max_bytes - 3` bytes followed by `"..."`.
4. Never panic on multi-byte CJK or emoji inputs.
