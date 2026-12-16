"""Stores invoices as JSON files, one per customer."""

import json
import os
from pathlib import Path

from billing.invoice import Invoice

STORE_DIR = Path(os.environ.get("BILLING_STORE", "/var/lib/billing"))


def path_for(customer_id: str) -> Path:
    """The file holding a customer's invoices."""
    return STORE_DIR / f"{customer_id}.json"


def save(customer_id: str, invoices: list[Invoice]) -> None:
    """Writes a customer's invoices, replacing what was there."""
    path = path_for(customer_id)
    path.parent.mkdir(parents=True, exist_ok=True)
    rows = [invoice.to_dict() for invoice in invoices]
    tmp = path.with_suffix(".tmp")
    with tmp.open("w", encoding="utf-8") as fh:
        json.dump(rows, fh, indent=2, sort_keys=True)
        fh.flush()
    tmp.replace(path)


def load(customer_id: str) -> list[Invoice]:
    """Reads a customer's invoices, oldest first."""
    path = path_for(customer_id)
    if not path.exists():
        return []
    with path.open(encoding="utf-8") as fh:
        rows = json.load(fh)
    invoices = [Invoice.from_dict(row) for row in rows]
    invoices.sort(key=lambda invoice: invoice.issued_at)
    return invoices


def total_due(customer_id: str) -> int:
    """The amount a customer still owes, in cents."""
    return sum(invoice.amount_due for invoice in load(customer_id) if not invoice.paid)
