Fix `matchGlob(pattern, path)` in `src/glob.mjs`:
- Escape regex metacharacters (`.`, `+`, `(`, `)`, `[`, `]`, `{`, `}`, `^`, `$`).
- `*` matches any chars except `/`; `?` matches single char except `/`; `**` matches across `/` (including zero dirs when followed by `/`).
