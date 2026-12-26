def verify_token(token: dict, now: float = 0.0) -> bool:
    return token.get("exp", 0) >= now
