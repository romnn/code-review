from datetime import date, timedelta

# Invoices fall due 14 days after they are issued, or on the next
# business day when that is a weekend.
TERMS_DAYS = 14


def due_date(issued: date) -> date:
    due = issued + timedelta(days=TERMS_DAYS)
    while due.weekday() >= 5:
        due += timedelta(days=1)
    return due
