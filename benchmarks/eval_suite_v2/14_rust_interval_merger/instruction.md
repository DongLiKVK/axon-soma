Fix `merge_intervals(intervals: &[(i64, i64)]) -> Vec<(i64, i64)>` in `src/lib.rs`.
- Treat each pair as half-open `[start, end)`; ignore empty/inverted intervals (`start >= end`).
- Sort by start and merge overlapping or adjacent intervals (`next.0 <= cur.1`).
