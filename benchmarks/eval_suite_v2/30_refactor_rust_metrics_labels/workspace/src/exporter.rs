use crate::counter::Counter;

pub fn export_lines(counter: &Counter) -> Vec<String> {
    counter.values.iter().map(|(k, v)| format!("{k}={v}")).collect()
}
