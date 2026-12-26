Fix `normalize_posix_path(path: &str) -> String` in `src/lib.rs`:
- Collapse repeated `/` and remove `.` segments.
- Resolve `..` against preceding segments.
- For absolute paths, never escape above `/` (`/../../a` -> `/a`).
- For relative paths, preserve leading `..` (`a/../../b` -> `../b`); empty normalizes to `.`.
