from ndjson_loader import parse_ndjson

raw = '\ufeff{"id":1}\n   \n{bad json}\n[1,2,3]\n{"id":2}\n'
recs, errs = parse_ndjson(raw)
assert recs == [{"id": 1}, {"id": 2}], recs
assert len(errs) == 2, errs
assert [e["line"] for e in errs] == [3, 4], errs
assert all(isinstance(e["error"], str) and e["error"] for e in errs)
print("OK")
