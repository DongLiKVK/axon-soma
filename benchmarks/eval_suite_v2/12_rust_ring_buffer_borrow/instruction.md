Fix `RingBuffer<T>` in `src/lib.rs`:
- When full, `push` overwrites the oldest item and advances `head` so logical order stays FIFO.
- `get(idx)` returns logical index `0..len` (oldest = 0).
- `pop()` removes and returns the oldest item, or `None` if empty.
