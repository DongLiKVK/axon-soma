use std::collections::BTreeMap;

#[derive(Default)]
pub struct Counter {
    pub values: BTreeMap<String, i64>,
}

impl Counter {
    pub fn record(&mut self, name: &str, value: i64) {
        *self.values.entry(name.to_string()).or_insert(0) += value;
    }
}
