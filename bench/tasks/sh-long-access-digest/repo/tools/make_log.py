"""Writes logs/access.log for the digest (deterministic, about 1.6 MB)."""

import sys
from pathlib import Path

LINES = 16000
PATHS = [
    "/", "/login", "/logout", "/api/items", "/api/items/search", "/api/cart", "/api/cart/add",
    "/api/orders", "/api/orders/history", "/static/app.js", "/static/app.css", "/static/logo.png",
    "/health", "/metrics", "/docs", "/docs/faq", "/account", "/account/settings", "/feed.xml",
    "/robots.txt",
]
WEIGHTS = [6, 3, 1, 14, 6, 9, 4, 5, 2, 8, 8, 5, 10, 3, 2, 1, 3, 1, 2, 1]
SPACED = ["/files/annual report.pdf", "/files/price list.csv", "/search/red shoes"]
AGENTS = ["Mozilla/5.0 (X11; Linux x86_64)", "curl/8.5.0", "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_1)"]
MONTH = "Dec"


class Rand:
    def __init__(self, seed):
        self.state = seed

    def next(self, bound):
        self.state = (self.state * 6364136223846793005 + 1442695040888963407) % (1 << 64)
        return (self.state >> 33) % bound


def pick_path(rand):
    roll = rand.next(sum(WEIGHTS))
    for path, weight in zip(PATHS, WEIGHTS):
        if roll < weight:
            return path
        roll -= weight
    return PATHS[-1]


def main():
    out = Path(sys.argv[1])
    out.parent.mkdir(parents=True, exist_ok=True)
    rand = Rand(97531)
    lines = []
    seconds = 0
    for _ in range(LINES):
        seconds += rand.next(4)
        hh, rest = divmod(seconds, 3600)
        mm, ss = divmod(rest, 60)
        day = 1 + hh // 24
        hh %= 24
        ip = "10.%d.%d.%d" % (rand.next(256), rand.next(256), 1 + rand.next(254))
        path = SPACED[rand.next(len(SPACED))] if rand.next(200) == 0 else pick_path(rand)
        if path.startswith("/api") and rand.next(5) < 3:
            path += "?page=%d&size=%d" % (1 + rand.next(9), 10 * (1 + rand.next(5)))
        method = "POST" if path.startswith(("/api/cart/add", "/login")) else "GET"
        roll = rand.next(100)
        if roll < 80:
            status = 200
        elif roll < 86:
            status = 304
        elif roll < 90:
            status = 301 if rand.next(2) else 302
        elif roll < 97:
            status = 404 if rand.next(3) else 403
        else:
            status = 500 if rand.next(4) else 503
        size = "-" if status == 304 else str(120 + rand.next(60000))
        latency = 1 + rand.next(2500 if rand.next(20) else 9000)
        line = '%s - - [%02d/%s/2026:%02d:%02d:%02d +0000] "%s %s HTTP/1.1" %d %s %d.%03d' % (
            ip, day, MONTH, hh, mm, ss, method, path, status, size, latency // 1000, latency % 1000,
        )
        if rand.next(3) == 0:
            line += ' "%s"' % AGENTS[rand.next(len(AGENTS))]
        lines.append(line)
    out.write_bytes(("\n".join(lines) + "\n").encode("ascii"))


if __name__ == "__main__":
    main()
