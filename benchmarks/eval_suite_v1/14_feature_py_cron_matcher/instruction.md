Extend `field_matches(expr: str, value: int) -> bool` in `cron_matcher.py`:

1. Support ranges (`a-b`), step values (`*/n`, `a-b/n`), and comma-separated lists (`a,b,c`).
2. Raise `ValueError` for step `<= 0` or inverted range (`a > b`).
3. Add at least 3 new unit tests to `test_cron_matcher.py` covering ranges, steps/lists, and invalid inputs, then run `python -m unittest test_cron_matcher.py -v`.
