Fix `parse_csv(text, *, strict=False)` in `csv_parser.py` so it properly handles:
1. Leading UTF-8 BOM (`\ufeff`).
2. Quoted fields containing commas, embedded newlines (`\n` / `\r\n`), and escaped quotes (`""`).
3. When `strict=True`, raise `ValueError` if row widths differ from the first row.
4. Ignore a single trailing newline at EOF without emitting an extra empty row.
