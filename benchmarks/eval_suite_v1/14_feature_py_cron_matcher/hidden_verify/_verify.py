import pathlib, re, subprocess, sys

root = pathlib.Path(__file__).resolve().parent
r = subprocess.run([sys.executable, "-m", "unittest", "test_cron_matcher.py", "-v"], cwd=str(root), capture_output=True, text=True)
if r.returncode != 0:
    print(r.stdout + r.stderr, file=sys.stderr)
    sys.exit(1)
m = re.search(r"Ran (\d+) tests?", r.stdout + r.stderr)
assert m and int(m.group(1)) >= 5, f"expected >=5 unit tests, got: {r.stdout + r.stderr}"

sys.path.insert(0, str(root))
from cron_matcher import field_matches
assert field_matches("1-10/3,20", 1) is True
assert field_matches("1-10/3,20", 4) is True
assert field_matches("1-10/3,20", 7) is True
assert field_matches("1-10/3,20", 10) is True
assert field_matches("1-10/3,20", 20) is True
assert field_matches("1-10/3,20", 6) is False
assert field_matches("*/4", 0) is True
assert field_matches("*/4", 12) is True
assert field_matches("*/4", 13) is False
for bad in ("*/0", "*/-2", "9-2"):
    try:
        field_matches(bad, 5)
        raise AssertionError(f"expected ValueError for {bad!r}")
    except ValueError:
        pass
print("OK")
