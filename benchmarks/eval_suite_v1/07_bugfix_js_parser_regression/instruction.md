Fix the parser regressions in `parseConfig(text)` in `src/parser.js`:

1. Handle both `\n` and `\r\n` line endings.
2. Only strip `#` comments outside double-quoted strings (preserve `#` inside `"..."` and support `\"` escapes).
3. Split on the FIRST `=` only so values containing `=` (URLs, DSNs) stay intact.
4. Preserve empty values (`empty = ` -> `""`).
5. Strip surrounding double quotes and unescape `\"` and `\\`.
