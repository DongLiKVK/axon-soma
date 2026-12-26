pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let prefix = &s[..max_bytes - 3];
    format!("{prefix}...")
}
