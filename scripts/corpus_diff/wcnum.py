"""Number parsing for WebCheck data — errors NEVER carry the value (privacy).

WebCheck writes money in its XML as decimal hryvnias ("D.DD"), quantities as decimal units
("D.DDD"); its tables hold SQLite NUMERIC (int or float). Everything here returns integer
minor units (kopecks / thousandths) and refuses a value it would have to round.
"""
from __future__ import annotations

from decimal import Decimal, InvalidOperation


class BadNumber(ValueError):
    """A number that does not parse or is more precise than its unit. Carries no value."""

    def __init__(self, what: str) -> None:
        super().__init__(f"bad number ({what})")
        self.what = what


def _scaled(value, scale: int, what: str) -> int:
    if value is None:
        raise BadNumber(f"{what}: absent")
    text = str(value).strip().replace(",", ".")
    if text == "":
        raise BadNumber(f"{what}: empty")
    try:
        d = Decimal(text) * scale
    except InvalidOperation:
        raise BadNumber(f"{what}: not a number") from None
    if d != d.to_integral_value():
        raise BadNumber(f"{what}: too precise")
    return int(d)


def kop(value, what: str = "money") -> int:
    """Hryvnias (decimal string or SQLite number) → kopecks."""
    if isinstance(value, float):
        # SQLite NUMERIC may come back as a float: round to the cent it denotes.
        value = format(value, ".6f")
    return _scaled(value, 100, what)


def milli(value, what: str = "quantity") -> int:
    """Units (decimal string or SQLite number) → thousandths."""
    if isinstance(value, float):
        value = format(value, ".6f")
    return _scaled(value, 1000, what)


xk = kop
xm = milli
