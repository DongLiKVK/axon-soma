from semver_tool import compare_semver, matches_range

assert compare_semver("1.0.0-alpha.1", "1.0.0-alpha.2") == -1
assert compare_semver("1.0.0-alpha.1", "1.0.0") == -1
assert compare_semver("1.0.0+build.1", "1.0.0+build.2") == 0
assert matches_range("1.4.2", "^1.2.3")
assert not matches_range("2.0.0", "^1.2.3")
assert matches_range("0.2.9", "^0.2.3")
assert not matches_range("0.3.0", "^0.2.3")
assert matches_range("1.2.9", "~1.2.3")
assert not matches_range("1.3.0", "~1.2.3")
assert matches_range("1.5.0", ">=1.0.0 <2.0.0")
print("OK")
