"""Imports orders from the old shop's CSV export, which the new shop replaced in 2024."""

import csv
from decimal import Decimal

from shop.orders.models import Order, OrderLine


def import_legacy(path: str) -> list[Order]:
    orders: dict[str, Order] = {}
    with open(path, newline="", encoding="latin-1") as source:
        for row in csv.DictReader(source, delimiter=";"):
            order = orders.setdefault(row["Bestellnr"], Order(number=row["Bestellnr"], lines=[]))
            order.lines.append(
                OrderLine(
                    sku=row["Artikel"],
                    quantity=int(row["Menge"]),
                    unit_price=Decimal(row["Preis"].replace(",", ".")),
                )
            )
    return list(orders.values())
