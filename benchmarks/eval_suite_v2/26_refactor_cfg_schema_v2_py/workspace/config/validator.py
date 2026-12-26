def validate_config(cfg: dict) -> dict:
    if cfg.get("timeout_ms", 0) <= 0:
        raise ValueError("timeout_ms must be positive")
    return cfg
