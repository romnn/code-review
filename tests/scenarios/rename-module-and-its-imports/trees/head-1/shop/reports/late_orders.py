from datetime import date

from shop.orders.models import Order
from shop.calendar.business_days import business_days_between


def late_orders(orders: list[Order], today: date, holidays: frozenset[date]) -> list[tuple[Order, int]]:
    late = []
    for order in orders:
        if order.delivered_on is not None:
            continue
        overdue = business_days_between(order.promised_on, today, holidays)
        if overdue > 0:
            late.append((order, overdue))
    return sorted(late, key=lambda pair: pair[1], reverse=True)
