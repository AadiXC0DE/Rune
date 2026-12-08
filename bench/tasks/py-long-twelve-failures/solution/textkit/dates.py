import datetime


def business_days(start, end):
    """Weekdays from `start` up to, but not including, `end`."""
    count = 0
    day = start
    while day < end:
        if day.weekday() < 5:
            count += 1
        day += datetime.timedelta(days=1)
    return count


def iso_week(day):
    """The ISO 8601 week, such as `2026-W01`."""
    year, week, _ = day.isocalendar()
    return "%d-W%02d" % (year, week)


def quarter(day):
    return "%d-Q%d" % (day.year, (day.month - 1) // 3 + 1)
