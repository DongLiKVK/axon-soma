from flags.evaluator import is_enabled


def route_variant(flag_name: str, user_id: str = "", env: dict | None = None) -> str:
    return "on" if is_enabled(flag_name, user_id=user_id, env=env) else "off"
