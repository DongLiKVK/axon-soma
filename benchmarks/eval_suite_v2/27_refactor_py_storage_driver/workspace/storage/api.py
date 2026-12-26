from storage.cache import save_cached


def upload(store: dict, key: str, data: bytes) -> dict:
    return save_cached(store, key, data)
