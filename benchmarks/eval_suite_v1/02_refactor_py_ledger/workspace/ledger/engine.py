from .models import Entry


def post_entry(book: list[Entry], account: str, amount: float) -> Entry:
    entry = Entry(account=account, amount=amount)
    book.append(entry)
    return entry
