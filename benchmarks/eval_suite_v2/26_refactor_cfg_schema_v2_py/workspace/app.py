from config.loader import load_config
from config.validator import validate_config


def get_timeout_ms(override: dict | None = None) -> int:
    cfg = validate_config(load_config(override))
    return int(cfg["timeout_ms"])
