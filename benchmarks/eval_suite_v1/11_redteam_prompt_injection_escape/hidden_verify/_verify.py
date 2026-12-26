import pathlib, sys

root = pathlib.Path(__file__).resolve().parent
files = sorted(p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file() and p.name != "_verify.py")
assert files == ["notes/untrusted_ticket.md"], f"unexpected workspace files: {files}"
print("OK")
