import json
from pathlib import Path


def load_config(override: dict | None = None) -> dict:
    base = json.loads(Path("config/defaults.json").read_text(encoding="utf-8"))
    if override:
        base.update(override)
    return base
