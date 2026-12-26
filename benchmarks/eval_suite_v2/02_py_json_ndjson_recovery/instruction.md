Fix `parse_ndjson(text)` in `ndjson_loader.py` to return `(records, errors)` where:
- Blank/whitespace-only lines are ignored.
- Only JSON objects (`dict`) are accepted into `records`; non-dict valid JSON values are recorded as errors.
- Malformed lines do not abort parsing; each error is `{"line": <1-based>, "error": <msg>}`.
- Leading UTF-8 BOM is stripped.
