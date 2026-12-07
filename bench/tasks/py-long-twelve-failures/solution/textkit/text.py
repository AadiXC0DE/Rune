import re

MINOR_WORDS = ("a", "an", "and", "the", "of", "or", "in", "on", "to")


def slugify(text):
    """Lower case words joined by single dashes, with no dash at either end."""
    slug = re.sub(r"[^a-z0-9]+", "-", text.lower())
    return slug.strip("-")


def truncate(text, width, ellipsis="..."):
    """At most `width` characters, the ellipsis included, when the text is longer."""
    if len(text) <= width:
        return text
    if width <= len(ellipsis):
        return ellipsis[:width]
    return text[: width - len(ellipsis)] + ellipsis


def title_case(text, minor=MINOR_WORDS):
    """Capitalises every word except minor ones, which stay lower case unless first or last."""
    words = text.split()
    out = []
    for i, word in enumerate(words):
        lower = word.lower()
        if lower in minor and 0 < i < len(words) - 1:
            out.append(lower)
        else:
            out.append(lower[:1].upper() + lower[1:])
    return " ".join(out)
