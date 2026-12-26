import json
from pathlib import Path


def is_enabled(flag_name: str, user_id: str = "", env: dict | None = None) -> bool:
    data = json.loads(Path("flags/flags.json").read_text(encoding="utf-8"))
    return bool(data.get(flag_name, False))
