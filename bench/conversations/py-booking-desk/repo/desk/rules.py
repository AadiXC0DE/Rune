"""When a booking is allowed."""


class RuleError(Exception):
    """A booking that the rules do not allow."""


def overlaps(one, other):
    """Whether two bookings need the room at the same time. The end is not part of a booking, so
    one can begin in the minute in which another one ends."""
    return one.start < other.end and other.start < one.end


def check_times(start, end, room):
    if end <= start:
        raise RuleError("a booking has to end after it starts")
    if start.date() != end.date():
        raise RuleError("a booking has to end on the day it starts")
    if start.time() < room.opens or end.time() > room.closes:
        raise RuleError(
            "%s is open from %s to %s"
            % (room.name, room.opens.strftime("%H:%M"), room.closes.strftime("%H:%M"))
        )


def check(candidate, room, others):
    """Raises RuleError unless `candidate` can be booked next to the active bookings `others`."""
    check_times(candidate.start, candidate.end, room)
    for other in others:
        if other.id != candidate.id and overlaps(candidate, other):
            raise RuleError(
                "%s is taken from %s to %s (booking %d)"
                % (
                    room.name,
                    other.start.strftime("%H:%M"),
                    other.end.strftime("%H:%M"),
                    other.id,
                )
            )
