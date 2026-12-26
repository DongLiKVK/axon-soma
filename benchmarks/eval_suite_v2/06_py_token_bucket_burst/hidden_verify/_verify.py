import threading, sys
from token_bucket import TokenBucket

b = TokenBucket(rate_per_sec=2.0, capacity=4.0, now=0.0)
assert b.take(4.0, now=0.0)
assert not b.take(0.5, now=0.2)
assert b.take(1.0, now=0.5)
# Refill clamps to capacity
assert not b.take(5.0, now=100.0)
assert b.take(4.0, now=100.0)
# Clock rollback safe
assert not b.take(1.0, now=50.0)
# Invalid cost
try:
    b.take(0.0, now=101.0)
    sys.exit("expected ValueError")
except ValueError:
    pass
# Concurrent burst
b2 = TokenBucket(rate_per_sec=0.0, capacity=10.0, now=0.0)
ok = []
mu = threading.Lock()
def worker():
    r = b2.take(1.0, now=0.0)
    with mu:
        ok.append(r)
threads = [threading.Thread(target=worker) for _ in range(30)]
for t in threads: t.start()
for t in threads: t.join()
assert sum(ok) == 10, sum(ok)
print("OK")
