def parse_ini(text: str) -> dict[str, dict[str, str]]:
    data: dict[str, dict[str, str]] = {}
    section = "DEFAULT"
    for line in text.splitlines():
        s = line.strip()
        if not s or s.startswith(("#", ";")):
            continue
        if s.startswith("[") and s.endswith("]"):
            section = s[1:-1]
            data.setdefault(section, {})
        elif "=" in s:
            k, v = s.split("=", 1)
            data.setdefault(section, {})[k.strip()] = v.strip()
    return data
