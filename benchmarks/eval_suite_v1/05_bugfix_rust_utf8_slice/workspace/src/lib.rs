pub mod truncate;

#[cfg(test)]
mod tests {
    use super::truncate::truncate_utf8;

    #[test]
    fn ascii_basic() {
        assert_eq!(truncate_utf8("hello", 10), "hello");
        assert_eq!(truncate_utf8("hello world", 8), "hello...");
    }
}
