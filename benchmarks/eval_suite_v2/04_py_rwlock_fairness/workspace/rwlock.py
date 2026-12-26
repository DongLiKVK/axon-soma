import threading
from contextlib import contextmanager


class WriterPreferringRWLock:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._readers = 0

    def acquire_read(self) -> None:
        with self._lock:
            self._readers += 1

    def release_read(self) -> None:
        with self._lock:
            self._readers -= 1

    def acquire_write(self) -> None:
        self._lock.acquire()

    def release_write(self) -> None:
        self._lock.release()

    @contextmanager
    def read_lock(self):
        self.acquire_read()
        try:
            yield
        finally:
            self.release_read()

    @contextmanager
    def write_lock(self):
        self.acquire_write()
        try:
            yield
        finally:
            self.release_write()
