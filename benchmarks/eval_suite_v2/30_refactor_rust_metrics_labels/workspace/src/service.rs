use crate::counter::Counter;

pub fn track_hit(counter: &mut Counter, path: &str) {
    counter.record(path, 1);
}
