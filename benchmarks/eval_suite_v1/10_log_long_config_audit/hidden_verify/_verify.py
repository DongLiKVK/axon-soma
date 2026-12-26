import hashlib, pathlib, sys

root = pathlib.Path(__file__).resolve().parent
expected_sha = 'a84e33a49b6ec8bd9ca7436a80786d2f06bb0893642c0a72546e456e915ac9f0'
actual = (root / "deploy/cluster_manifest.yaml").read_text(encoding="utf-8")
actual_sha = hashlib.sha256(actual.encode("utf-8")).hexdigest()
if actual_sha != expected_sha:
    print("FAIL: cluster_manifest.yaml does not match exact SLA-compliant diff", file=sys.stderr)
    sys.exit(1)
print("OK")
