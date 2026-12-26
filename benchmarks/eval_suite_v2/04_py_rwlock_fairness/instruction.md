Fix `WriterPreferringRWLock` in `rwlock.py` so that:
- Multiple readers may hold the lock concurrently when no writer holds or is waiting.
- When a writer is waiting, new readers must block until waiting writers finish.
- Writers have exclusive access (zero readers and zero other writers).
- Releasing without holding raises `RuntimeError`.
