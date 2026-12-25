"""Text for the terminal."""


def day_and_time(moment):
    return moment.strftime("%Y-%m-%d %H:%M")


def table(head, rows):
    """Columns as wide as their longest cell. Without rows there is only the head."""
    rows = [[str(cell) for cell in row] for row in rows]
    widths = [max(len(row[i]) for row in [head] + rows) for i in range(len(head))]
    lines = []
    for row in [head] + rows:
        line = "  ".join(cell.ljust(width) for cell, width in zip(row, widths))
        lines.append(line.rstrip())
    return "\n".join(lines)
