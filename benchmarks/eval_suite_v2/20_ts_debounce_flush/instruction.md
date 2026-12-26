Implement `createDebouncer(fn, delayMs, scheduler, options)` in `src/debounce.ts` (erasable TypeScript syntax).
- `scheduler` provides `setTimeout(cb, ms)` and `clearTimeout(id)`.
- Methods: `call(arg)`, `cancel()`, `flush()`, `pending()`.
- Support `{ leading?: boolean }` option.
