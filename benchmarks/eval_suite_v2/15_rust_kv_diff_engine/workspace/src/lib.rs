use std::collections::BTreeMap;

#[derive(Debug, PartialEq, Eq)]
pub enum DiffEntry {
    Added { key: String, value: String },
    Removed { key: String, value: String },
    Changed { key: String, before: String, after: String },
}

pub fn diff_maps(
    _before: &BTreeMap<String, String>,
    _after: &BTreeMap<String, String>,
) -> Vec<DiffEntry> {
    Vec::new()
}
