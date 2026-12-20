from dataclasses import dataclass
from datetime import date

from shop.calendar.business_days import add_business_days

HANDLING_DAYS = 2


@dataclass(frozen=True)
class Estimate:
    ships_on: date
    arrives_on: date


def estimate(ordered_on: date, transit_days: int, holidays: frozenset[date]) -> Estimate:
    ships_on = add_business_days(ordered_on, HANDLING_DAYS, holidays)
    arrives_on = add_business_days(ships_on, transit_days, holidays)
    return Estimate(ships_on=ships_on, arrives_on=arrives_on)
