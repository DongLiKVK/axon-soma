import json


def parse_ndjson(text: str) -> tuple[list[dict], list[dict]]:
    records = [json.loads(line) for line in text.splitlines() if line]
    return records, []
