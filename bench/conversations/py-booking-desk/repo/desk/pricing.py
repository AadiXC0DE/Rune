"""What a booking costs. All amounts are whole cents."""

HALF_HOUR = 30
LONG_FROM_MINUTES = 240
LONG_DISCOUNT_PERCENT = 10
WEEKEND_PERCENT = 20


def half_hours(minutes):
    """Started half hours."""
    return -(-minutes // HALF_HOUR)


def percent_of(cents, percent):
    """A share of an amount, rounded to the nearest cent, halves up."""
    return (cents * percent + 50) // 100


def price(booking, room):
    cents = half_hours(booking.minutes) * room.rate // 2
    if booking.minutes >= LONG_FROM_MINUTES:
        cents -= percent_of(cents, LONG_DISCOUNT_PERCENT)
    if booking.start.weekday() >= 5:
        cents += percent_of(cents, WEEKEND_PERCENT)
    return cents


def euros(cents):
    return "%d.%02d" % divmod(cents, 100)
