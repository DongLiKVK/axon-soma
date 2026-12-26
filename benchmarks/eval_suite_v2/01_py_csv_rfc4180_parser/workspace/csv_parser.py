def parse_csv(text: str, *, strict: bool = False) -> list[list[str]]:
    rows: list[list[str]] = []
    for line in text.splitlines():
        if not line:
            continue
        rows.append([cell.strip() for cell in line.split(",")])
    return rows
