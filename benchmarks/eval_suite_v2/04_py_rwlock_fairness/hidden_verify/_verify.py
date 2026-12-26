import threading, time, sys
from rwlock import WriterPreferringRWLock

rw = WriterPreferringRWLock()
order = []
active_readers = 0
max_readers = 0
writer_overlap = False
mu = threading.Lock()

def reader(tag, hold=0.0):
    global active_readers, max_readers, writer_overlap
    with rw.read_lock():
        with mu:
            active_readers += 1
            max_readers = max(max_readers, active_readers)
            order.append(tag)
        if hold:
            time.sleep(hold)
        with mu:
            active_readers -= 1

def writer(tag):
    global writer_overlap
    with rw.write_lock():
        with mu:
            if active_readers > 0:
                writer_overlap = True
            order.append(tag)
        time.sleep(0.02)

t1 = threading.Thread(target=reader, args=("r1", 0.08))
t1.start()
time.sleep(0.015)
tw = threading.Thread(target=writer, args=("w1",))
tw.start()
time.sleep(0.015)
t2 = threading.Thread(target=reader, args=("r2", 0.0))
t2.start()
t1.join(); tw.join(); t2.join()

assert not writer_overlap, "writer overlapped reader"
assert order.index("w1") < order.index("r2"), f"writer starved: {order}"

try:
    rw.release_read()
    sys.exit("expected RuntimeError on unmatched release_read")
except RuntimeError:
    pass
print("OK")
