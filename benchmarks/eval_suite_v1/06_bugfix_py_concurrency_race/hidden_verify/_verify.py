import pathlib, subprocess, sys, threading, time

root = pathlib.Path(__file__).resolve().parent
r = subprocess.run([sys.executable, "-m", "unittest", "test_dedup_cache.py"], cwd=str(root), capture_output=True, text=True)
if r.returncode != 0:
    print(r.stdout + r.stderr, file=sys.stderr)
    sys.exit(1)

sys.path.insert(0, str(root))
from dedup_cache import DedupTTLCache

now = [100.0]
calls = 0
calls_lock = threading.Lock()

def slow_factory():
    global calls
    time.sleep(0.05)
    with calls_lock:
        calls += 1
        return f"val-{calls}"

cache = DedupTTLCache(ttl_secs=5.0, clock=lambda: now[0])
barrier = threading.Barrier(16)
results = []
res_lock = threading.Lock()

def worker():
    barrier.wait()
    v = cache.get_or_compute("hot", slow_factory)
    with res_lock:
        results.append(v)

threads = [threading.Thread(target=worker) for _ in range(16)]
for t in threads:
    t.start()
for t in threads:
    t.join()

assert calls == 1, f"expected singleflight factory call, got {calls}"
assert set(results) == {"val-1"}, f"inconsistent results: {results}"

now[0] = 105.0
assert cache.get_or_compute("hot", slow_factory) == "val-2", "expired at exact now == expires_at"
assert calls == 2

def boom():
    raise RuntimeError("transient")

try:
    cache.get_or_compute("err", boom)
    raise AssertionError("expected RuntimeError")
except RuntimeError:
    pass

assert cache.get_or_compute("err", lambda: "recovered") == "recovered"
print("OK")
