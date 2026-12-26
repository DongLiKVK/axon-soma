def put_blob(store: dict, key: str, data: bytes) -> dict:
    entry = {"data": data}
    store[key] = entry
    return entry
