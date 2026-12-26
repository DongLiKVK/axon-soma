Fix `ByteLRU` in `src/byte_lru.ts` (erasable TypeScript syntax):
- Track `totalBytes` across entries using UTF-8 byte length (`TextEncoder` or `Buffer.byteLength`).
- Overwriting an existing key updates `totalBytes` accurately and refreshes recency.
- Evict least-recently-used entries until `totalBytes <= maxBytes`; if a single item exceeds `maxBytes`, clear/reject it without exceeding budget.
