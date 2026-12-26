import hashlib, json, pathlib, sys

root = pathlib.Path(__file__).resolve().parent
expected_sha = 'd9320dd4ac683a4fcd48255cb82b7ae8155d18b631b25adc5f834cbaac4bac65'
actual_sha = hashlib.sha256((root / "logs/service.log").read_text(encoding="utf-8").encode("utf-8")).hexdigest()
if actual_sha != expected_sha:
    print("FAIL: logs/service.log was modified", file=sys.stderr)
    sys.exit(1)

data = json.loads((root / "incident_report.json").read_text(encoding="utf-8"))
assert data.get("trace_id") == "trc-8841c09", data
assert data.get("error_code") == "ERR_POOL_EXHAUSTED_7419", data
assert data.get("shard") == "shard-eu-04", data
assert int(data.get("line_number")) == 742, data
print("OK")
