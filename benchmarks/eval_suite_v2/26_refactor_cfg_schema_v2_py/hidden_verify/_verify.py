import sys
from app import get_timeout_ms
from config.loader import load_config

assert load_config()["schema_version"] == 2
assert get_timeout_ms() == 3000
assert get_timeout_ms({"timeout_ms": 1500}) == 1500
assert get_timeout_ms({"network": {"timeout_ms": 5000}}) == 5000
try:
    get_timeout_ms({"network": {"timeout_ms": -1}})
    sys.exit("expected ValueError")
except ValueError:
    pass
print("OK")
