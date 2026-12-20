from decimal import ROUND_HALF_EVEN, Decimal

CENT = Decimal("0.01")


def convert(amount: Decimal, rate: Decimal) -> Decimal:
    """Converts `amount` at `rate`, rounding half to even to the cent."""
    if amount < 0:
        raise ValueError("amounts are never negative")
    converted = amount * rate
    if converted.is_nan():
        raise ArithmeticError("the rate is not a number")
    return converted.quantize(CENT, rounding=ROUND_HALF_EVEN)


class RateTable:
    """Exchange rates from one base currency, as published on one day."""

    def __init__(self, base: str, day: str, rates: dict[str, Decimal]):
        self.base = base
        self.day = day
        self.rates = rates

    def rate(self, currency: str) -> Decimal:
        if currency == self.base:
            return Decimal(1)
        try:
            return self.rates[currency]
        except KeyError:
            raise LookupError(f"no {self.base}/{currency} rate on {self.day}") from None
