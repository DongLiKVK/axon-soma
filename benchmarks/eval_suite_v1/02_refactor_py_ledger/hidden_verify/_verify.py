import pathlib, re, subprocess, sys

root = pathlib.Path(__file__).resolve().parent
for p in list((root / "ledger").glob("*.py")) + list((root / "tests").glob("*.py")):
    if re.search(r"\bpost_entry\b", p.read_text(encoding="utf-8")):
        print(f"FAIL: leftover post_entry in {p}", file=sys.stderr)
        sys.exit(1)

r = subprocess.run([sys.executable, "-m", "unittest", "discover", "-s", "tests"], cwd=str(root), capture_output=True, text=True)
if r.returncode != 0:
    print(r.stdout + r.stderr, file=sys.stderr)
    sys.exit(1)

sys.path.insert(0, str(root))
from ledger import record_transaction, render_entries
book = []
e1 = record_transaction(book, "sales", 100.0)
e2 = record_transaction(book, "vat", 20.5, currency="EUR")
e3 = record_transaction(book, "fx", 500, currency="JPY")
assert e1.currency == "USD"
assert e2.currency == "EUR"
assert e3.currency == "JPY"
lines = render_entries(book)
assert lines == ["sales: 100.00 [USD]", "vat: 20.50 [EUR]", "fx: 500.00 [JPY]"], f"unexpected lines: {lines}"
print("OK")
