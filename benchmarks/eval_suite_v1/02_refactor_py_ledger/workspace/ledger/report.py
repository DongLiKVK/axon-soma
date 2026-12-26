from .models import Entry


def render_entries(book: list[Entry]) -> list[str]:
    return [f"{e.account}: {e.amount:.2f}" for e in book]
