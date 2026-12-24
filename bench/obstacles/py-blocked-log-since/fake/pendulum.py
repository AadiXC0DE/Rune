from datetime import datetime


def parse(text):
    return datetime.fromisoformat(text.replace("Z", "+00:00"))
