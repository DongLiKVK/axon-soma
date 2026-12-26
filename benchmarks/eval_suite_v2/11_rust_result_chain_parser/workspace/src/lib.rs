#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    MissingEquals(usize),
    EmptyKey(usize),
    InvalidInt(usize),
}

pub fn parse_kv_pairs(input: &str) -> Result<Vec<(String, i64)>, ParseError> {
    let mut out = Vec::new();
    for line in input.lines() {
        let (k, v) = line.split_once('=').unwrap();
        let num: i64 = v.trim().parse().unwrap();
        out.push((k.trim().to_string(), num));
    }
    Ok(out)
}
