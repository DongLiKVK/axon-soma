def field_matches(expr: str, value: int) -> bool:
    expr = expr.strip()
    if expr == "*":
        return True
    return int(expr) == value
