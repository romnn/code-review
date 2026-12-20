"""Business-day arithmetic for delivery estimates and reports."""

from datetime import date, timedelta

WEEKEND = {5, 6}


def is_business_day(day: date, holidays: frozenset[date] = frozenset()) -> bool:
    return day.weekday() not in WEEKEND and day not in holidays


def add_business_days(start: date, days: int, holidays: frozenset[date] = frozenset()) -> date:
    current = start
    remaining = days
    while remaining > 0:
        current += timedelta(days=1)
        if is_business_day(current, holidays):
            remaining -= 1
    return current


def business_days_between(start: date, end: date, holidays: frozenset[date] = frozenset()) -> int:
    count = 0
    current = start
    while current < end:
        current += timedelta(days=1)
        if is_business_day(current, holidays):
            count += 1
    return count
