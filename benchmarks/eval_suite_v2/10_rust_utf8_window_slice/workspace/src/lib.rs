pub fn window_slice(s: &str, center: usize, radius: usize) -> &str {
    let start = center - radius;
    let end = (center + radius).min(s.len());
    &s[start..end]
}
