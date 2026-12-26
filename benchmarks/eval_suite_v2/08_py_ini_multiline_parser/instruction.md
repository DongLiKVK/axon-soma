Fix `parse_ini(text)` in `ini_parser.py` to return `dict[str, dict[str, str]]`:
- Strip unquoted inline `#` or `;` comments while keeping `#` / `;` inside double quotes.
- Support indented continuation lines appended with `\n` to the previous key.
- Inherit keys from `[DEFAULT]` into all other sections (without overriding explicit keys).
