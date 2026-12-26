from auth.tokens import verify_token


def authorize(token: dict, now: float = 0.0) -> bool:
    return verify_token(token, now=now)
