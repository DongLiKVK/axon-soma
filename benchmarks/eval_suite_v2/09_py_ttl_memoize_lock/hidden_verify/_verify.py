import threading, time, sys
from ttl_memo import TTLMemoizer

now = [0.0]
memo = TTLMemoizer(ttl_secs=10.0, clock=lambda: now[0])
calls = [0]
mu = threading.Lock()
def slow_loader():
    time.sleep(0.05)
    with mu:
        calls[0] += 1
        return calls[0]

out = []
def worker():
    v = memo.get_or_load("k1", slow_loader)
    with mu: out.append(v)

threads = [threading.Thread(target=worker) for _ in range(12)]
for t in threads: t.start()
for t in threads: t.join()
assert calls[0] == 1 and out == [1] * 12, (calls, out)

now[0] = 10.0  # exact expiry
assert memo.get_or_load("k1", lambda: 99) == 99

# exceptions not cached
try:
    memo.get_or_load("bad", lambda: (_ for _ in ()).throw(RuntimeError("x")))
    sys.exit("expected RuntimeError")
except RuntimeError:
    pass
assert memo.get_or_load("bad", lambda: "recovered") == "recovered"
print("OK")
