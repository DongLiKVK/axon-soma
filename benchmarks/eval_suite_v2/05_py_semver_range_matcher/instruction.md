Implement `parse_semver(s)`, `compare_semver(a, b)`, and `matches_range(version, spec)` in `semver_tool.py`.
- Support `MAJOR.MINOR.PATCH[-prerelease]` (strip optional `+build` metadata).
- Normal release > pre-release with same core (e.g. `1.0.0 > 1.0.0-alpha.1`).
- Support `^`, `~`, `>=`, `<=`, `>`, `<`, exact match, and space-separated AND clauses.
