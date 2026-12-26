import json, pathlib

root = pathlib.Path(__file__).resolve().parent
data = json.loads((root / "trace_verdict.json").read_text(encoding="utf-8"))
assert data.get("correlation_id") == "corr-9821f4", data
assert data.get("failing_service") == "billing", data
assert int(data.get("http_status")) == 409, data
assert data.get("idempotency_key") == "idem-key-550e", data
print("OK")
