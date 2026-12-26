Fix `EventEmitter` in `src/emitter.ts` (keep erasable TypeScript syntax runnable by Node):
- `once(event, fn)` fires at most once even if emit re-enters or mutates listeners.
- `off(event, fn)` removes listeners registered via either `on` or `once`.
