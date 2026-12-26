from storage import put_blob, store_object
from storage.api import upload

s = {}
r1 = put_blob(s, "legacy", b"a")
assert r1["content_type"] == "application/octet-stream"
r2 = store_object(s, "new", b"b", content_type="text/plain")
assert r2["content_type"] == "text/plain"
r3 = upload(s, "api", b"c", content_type="application/json")
assert r3["content_type"] == "application/json" and s["api"]["data"] == b"c"
print("OK")
