Fix `deepMerge(target, source)` in `src/deep_merge.mjs`:
- Do not mutate `target` or `source`.
- Skip `__proto__`, `constructor`, and `prototype` keys.
- Recursively merge plain objects; replace arrays/primitives cleanly.
