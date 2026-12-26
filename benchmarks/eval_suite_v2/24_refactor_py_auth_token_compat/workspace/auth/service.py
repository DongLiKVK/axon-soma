from auth.middleware import authorize


def handle_request(token: dict, now: float = 0.0) -> str:
    return "allow" if authorize(token, now=now) else "deny"
