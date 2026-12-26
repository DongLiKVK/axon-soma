Fix `parse_kv_pairs(input: &str) -> Result<Vec<(String, i64)>, ParseError>` in `src/lib.rs`.
- Return `Err(ParseError::MissingEquals(line_no))` when `=` is missing.
- Return `Err(ParseError::EmptyKey(line_no))` when key is empty after trim.
- Return `Err(ParseError::InvalidInt(line_no))` when value is not a valid `i64`.
- Skip blank lines and `#` comment lines. Never panic.
