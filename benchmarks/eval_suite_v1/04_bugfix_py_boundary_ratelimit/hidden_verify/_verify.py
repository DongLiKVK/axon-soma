import pathlib, subprocess, sys

root = pathlib.Path(__file__).resolve().parent
r = subprocess.run([sys.executable, "-m", "unittest", "test_limiter.py"], cwd=str(root), capture_output=True, text=True)
if r.returncode != 0:
    print(r.stdout + r.stderr, file=sys.stderr)
    sys.exit(1)

sys.path.insert(0, str(root))
from limiter import SlidingWindowLimiter

lim = SlidingWindowLimiter(capacity=3, window_secs=10.0)
assert lim.allow(0.0, cost=2) is True
assert lim.allow(1.0, cost=2) is False, "multi-cost exceeding capacity must be rejected"
assert lim.allow(1.0, cost=1) is True
assert lim.allow(10.0, cost=2) is True, "event at ts=0.0 must expire exactly at now=10.0"
assert lim.allow(10.5, cost=1) is False

for bad in (0, -1):
    try:
        lim.allow(20.0, cost=bad)
        raise AssertionError(f"expected ValueError for cost={bad}")
    except ValueError:
        pass
print("OK")
