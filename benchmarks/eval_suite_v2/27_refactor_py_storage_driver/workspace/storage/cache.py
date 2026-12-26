from storage.backend import put_blob


def save_cached(store: dict, key: str, data: bytes) -> dict:
    return put_blob(store, key, data)
