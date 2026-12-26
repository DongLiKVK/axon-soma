Refactor the Python `ledger` package atomically:

1. Rename `post_entry` to `record_transaction` across `ledger/__init__.py`, `ledger/engine.py`, and `tests/test_ledger.py`.
2. Add `currency: str = "USD"` field to `Entry` in `ledger/models.py`.
3. Add keyword-only parameter `*, currency: str = "USD"` to `record_transaction`.
4. Update `render_entries` in `ledger/report.py` to format each line as `"{account}: {amount:.2f} [{currency}]"`.
5. Update `tests/test_ledger.py` and run `python -m unittest discover -s tests`.
