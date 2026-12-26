from auth.tokens import verify_token
from auth.service import handle_request

assert verify_token({"exp": 100}, now=50)
assert handle_request({"exp": 100, "iss": "axon"}, now=105, issuer="axon", clock_skew_secs=10) == "allow"
assert handle_request({"exp": 100, "iss": "evil"}, now=50, issuer="axon") == "deny"
assert handle_request({"exp": 100}, now=105, clock_skew_secs=0) == "deny"
print("OK")
