Fix `renderTemplate(tpl, ctx)` in `src/template.mjs`:
- Support dotted path lookups `{{user.name}}` (guard against `__proto__`/`constructor`/`prototype`).
- Support fallback default syntax `{{user.nick|anon}}` when value is `undefined`/`null`.
- HTML-escape interpolated values (`&`, `<`, `>`, `"`, `'`) in a single pass.
