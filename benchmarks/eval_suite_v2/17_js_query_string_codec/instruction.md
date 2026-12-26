Fix `parseQuery(raw)` in `src/query.mjs`:
- Strip leading `?`.
- Decode `+` as space before `decodeURIComponent`.
- Preserve repeated keys as arrays of strings.
- Ignore dangerous keys (`__proto__`, `constructor`, `prototype`) and return a null-prototype object or plain safe object.
