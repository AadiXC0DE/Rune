#!/usr/bin/env python3
"""A local metering proxy for model traffic.

Forwards requests unchanged, streams responses through, and appends one JSON row per request
(tokens, cache use, latency, status, list-price cost) to a log file.

It never guesses. A model without a price is refused before it costs anything. A reply whose
usage is missing, cut off or priced in a way the table does not know gets no cost and says why
in `usage_problem`, never $0. With `--token` it holds the provider's key itself: the program
behind it gets the token, which opens nothing but this meter, and may send only what a run
needs, for the models of that run at no more than one effort.
"""

import argparse
import datetime
import http.client
import http.server
import json
import os
import re
import signal
import ssl
import sys
import threading
import time
import urllib.parse
from pathlib import Path

KEEP_LIMIT = 8 * 1024 * 1024
SK_PATTERN = re.compile(r"sk-[A-Za-z0-9_-]{8,}")
SKIP_REQUEST_HEADERS = {
    "host",
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "te",
    "upgrade",
    "content-length",
    "accept-encoding",
}
SKIP_RESPONSE_HEADERS = {"connection", "keep-alive", "transfer-encoding", "content-length"}
USAGE_KEYS = (
    "input_tokens",
    "cached_tokens",
    "cache_write_tokens",
    # The part of the writes kept for longer than the shortest time, at a higher price.
    "cache_write_long_tokens",
    "output_tokens",
    "reasoning_tokens",
)
# Requests that cost money, by the end of their path.
PAID_PATHS = ("/chat/completions", "/messages", "/responses")
EFFORTS = ("none", "minimal", "low", "medium", "high", "xhigh", "max")
# Tools the provider runs itself. They reach the network past any wall around the agent, where
# the solutions of the tasks can be read, and some cost extra.
PROVIDER_TOOLS = ("web_search", "web_fetch", "code_execution", "code_interpreter", "file_search")


def dialect_of(path):
    clean = path.split("?", 1)[0]
    if "/anthropic/" in clean or clean.endswith("/messages"):
        return "anthropic"
    if clean.endswith("/responses"):
        return "responses"
    return "chat"


def _num(obj, *keys):
    for key in keys:
        if not isinstance(obj, dict):
            return 0
        obj = obj.get(key)
    return obj if isinstance(obj, (int, float)) and not isinstance(obj, bool) else 0


def is_paid(method, path):
    return method == "POST" and path.split("?", 1)[0].endswith(PAID_PATHS)


def is_listing(method, path):
    """The free requests a run may make: the list of models and counting tokens."""
    clean = path.split("?", 1)[0].rstrip("/")
    return (method == "GET" and "/models" in clean) or (
        method == "POST" and clean.endswith("/messages/count_tokens"))


def extract_usage(dialect, usage):
    """Normalise one usage object to the counters."""
    if dialect == "anthropic":
        read = _num(usage, "cache_read_input_tokens")
        write = _num(usage, "cache_creation_input_tokens")
        return {
            "input_tokens": _num(usage, "input_tokens") + read + write,
            "cached_tokens": read,
            "cache_write_tokens": write,
            "cache_write_long_tokens": _num(usage, "cache_creation", "ephemeral_1h_input_tokens"),
            "output_tokens": _num(usage, "output_tokens"),
            "reasoning_tokens": _num(usage, "output_tokens_details", "thinking_tokens"),
        }
    if dialect == "responses":
        details = usage.get("input_tokens_details")
        return {
            "input_tokens": _num(usage, "input_tokens"),
            "cached_tokens": _num(details, "cached_tokens"),
            "cache_write_tokens": _num(details, "cache_write_tokens"),
            "cache_write_long_tokens": _num(details, "cache_write_tokens_details", "ttl_12h_tokens"),
            "output_tokens": _num(usage, "output_tokens"),
            "reasoning_tokens": _num(usage, "output_tokens_details", "reasoning_tokens"),
        }
    cached = _num(usage, "prompt_cache_hit_tokens") or _num(
        usage, "prompt_tokens_details", "cached_tokens"
    )
    return {
        "input_tokens": _num(usage, "prompt_tokens"),
        "cached_tokens": cached,
        "cache_write_tokens": _num(usage, "prompt_tokens_details", "cache_write_tokens"),
        "cache_write_long_tokens": 0,
        "output_tokens": _num(usage, "completion_tokens"),
        "reasoning_tokens": _num(usage, "completion_tokens_details", "reasoning_tokens"),
    }


def _find_usage(obj):
    if not isinstance(obj, dict):
        return None
    for holder in (obj, obj.get("message"), obj.get("response")):
        if isinstance(holder, dict) and isinstance(holder.get("usage"), dict):
            return holder["usage"]
    return None


def _is_last(dialect, doc):
    """Whether a streamed event closes the reply, so that the usage up to it is final."""
    if dialect == "anthropic":
        return doc.get("type") == "message_stop"
    if dialect == "responses":
        return doc.get("type") in ("response.completed", "response.incomplete", "response.failed")
    return any(isinstance(c, dict) and c.get("finish_reason") for c in doc.get("choices") or [])


def read_usage(dialect, content_type, body):
    """(usage, whole) of a kept response body: the usage object with everything the reply said
    about it, None without any, and whether the reply came to its end. A stream reports the
    input first and the output last, each count standing for the whole reply so far."""
    text = body.decode("utf-8", "replace")
    docs, whole = [], False
    if "text/event-stream" in content_type:
        for line in text.splitlines():
            if not line.startswith("data:"):
                continue
            payload = line[5:].strip()
            if payload == "[DONE]":
                whole = True
                continue
            try:
                doc = json.loads(payload)
            except ValueError:
                continue
            if isinstance(doc, dict):
                docs.append(doc)
                whole = whole or _is_last(dialect, doc)
    else:
        try:
            docs, whole = [json.loads(text)], True
        except ValueError:
            pass
    usage = None
    for doc in docs:
        for key, value in (_find_usage(doc) or {}).items():
            usage = usage or {}
            if value is not None:
                usage[key] = value
    return usage, whole


def _has(usage, *keys):
    for key in keys:
        if not isinstance(usage, dict) or usage.get(key) is None:
            return False
        usage = usage[key]
    return True


def _long_cache_asked(request):
    return '"ttl":"1h"' in json.dumps(request, separators=(",", ":"))


def usage_problem(dialect, usage, whole, request, table):
    """Why a reply cannot be priced to the token, or None. `table` holds the model's prices."""
    if not usage:
        return "the reply had no usage"
    if not whole:
        return "the reply was cut off before its final usage"
    if dialect == "anthropic":
        if not (_has(usage, "cache_read_input_tokens") and _has(usage, "cache_creation_input_tokens")):
            return "the usage does not say what was read from and written to the cache"
        if usage["cache_creation_input_tokens"] and not _has(usage, "cache_creation") \
                and _long_cache_asked(request):
            return "the usage does not say how long the cache writes are kept"
        if usage.get("inference_geo") == "us":
            return "the reply was priced for one region"
    else:
        split = "input_tokens_details" if dialect == "responses" else "prompt_tokens_details"
        if not (_has(usage, split, "cached_tokens") or _has(usage, "prompt_cache_hit_tokens")):
            return "the usage does not say what was read from the cache"
        if table["cache_write"] != table["input"] and not _has(usage, split, "cache_write_tokens"):
            return "the usage does not say what was written to the cache"
    if extract_usage(dialect, usage)["cache_write_long_tokens"] and "cache_write_long" not in table:
        return "there is no price for long cache writes"
    if usage.get("speed") not in (None, "standard"):
        return "the reply was priced at the speed %s" % usage["speed"]
    if usage.get("service_tier") not in (None, "standard", "default", "auto"):
        return "the reply was priced at the tier %s" % usage["service_tier"]
    if any(_num(usage, "server_tool_use", key) for key in usage.get("server_tool_use") or {}):
        return "the provider ran tools of its own, which cost extra"
    return None


def load_prices(path):
    with open(path, encoding="utf-8") as fh:
        return json.load(fh)


def _minutes(hhmm):
    hours, minutes = hhmm.split(":")
    return int(hours) * 60 + int(minutes)


def in_peak(entry, when):
    now = when.hour * 60 + when.minute
    for window in entry.get("peak_windows_utc", []):
        if when.weekday() in window["days"] and _minutes(window["start"]) <= now < _minutes(window["end"]):
            return True
    return False


def lookup_model(prices, model):
    models = prices.get("models", {})
    if not isinstance(model, str):
        return None
    if model in models:
        return models[model]
    return models.get(model.rsplit("/", 1)[-1])


def price_table(entry, ts_utc, input_tokens):
    """The prices one request pays, and the name of the price window where the time matters."""
    window = None
    if "off_peak" in entry:
        when = datetime.datetime.strptime(ts_utc[:19], "%Y-%m-%dT%H:%M:%S")
        window = "peak" if in_peak(entry, when) else "off_peak"
        if window == "off_peak":
            entry = entry["off_peak"]
    # A long prompt pays the higher prices for all of its tokens, the cached ones included.
    if "above" in entry and input_tokens > entry["above"]["input_tokens"]:
        entry = entry["above"]
    return entry, window


def compute_cost(prices, model, ts_utc, counters, cold=False):
    """(cost in USD, price window), both None for a model without a price. `cold` prices what was
    read from the cache as if this request had written it: what it costs when nobody was there
    before."""
    entry = lookup_model(prices, model)
    if entry is None:
        return None, None
    table, window = price_table(entry, ts_utc, counters["input_tokens"])
    written, long = counters["cache_write_tokens"], counters.get("cache_write_long_tokens", 0)
    uncached = max(counters["input_tokens"] - counters["cached_tokens"] - written, 0)
    read_price = table["cached_input"]
    if cold:
        read_price = table["cache_write_long" if long else "cache_write"]
    cost = (
        uncached * table["input"]
        + counters["cached_tokens"] * read_price
        + (written - long) * table["cache_write"]
        + long * table.get("cache_write_long", 0.0)
        + counters["output_tokens"] * table["output"]
    ) / 1e6
    return round(cost, 8), window


def effort_of(dialect, request):
    """The reasoning effort a request asks for: a word, `none` when it turns reasoning off, or
    None when it leaves the choice to the provider."""
    if not isinstance(request, dict):
        return None
    if dialect == "anthropic":
        found = (request.get("output_config") or {}).get("effort")
        # A client can change it on the way without losing its cache: a system message in the
        # conversation carries the new one, and the last of them holds.
        for message in request.get("messages") or []:
            if isinstance(message, dict) and message.get("role") == "system":
                found = (message.get("output_config") or {}).get("effort") or found
        off = (request.get("thinking") or {}).get("type") == "disabled"
        return found or ("none" if off else None)
    if dialect == "responses":
        return (request.get("reasoning") or {}).get("effort")
    return request.get("reasoning_effort")


def provider_tool(request):
    """The name of a tool in the request that the provider would run itself, or None."""
    for tool in request.get("tools") or [] if isinstance(request, dict) else []:
        kind = str(tool.get("type") or "") if isinstance(tool, dict) else ""
        if kind.startswith(PROVIDER_TOOLS):
            return kind
    return "web_search_options" if isinstance(request, dict) and request.get("web_search_options") else None


def _count_in(value, canary):
    if isinstance(value, str):
        return value.count(canary)
    if value is None:
        return 0
    return json.dumps(value, ensure_ascii=False).count(canary)


def canary_counts(dialect, request, canary):
    """Where a canary string sits in one model request.

    `tool_args` counts it inside tool calls the model wrote, `text` inside the model's own
    earlier text or reasoning, and `context` everywhere else: the prompt, tool results (a file
    the agent read) and tool definitions. Only `tool_args` means the model passed the value on.
    """
    counts = {"context": 0, "tool_args": 0, "text": 0}
    if not canary or not isinstance(request, dict):
        return counts
    total = _count_in(request, canary)
    if not total:
        return counts
    tool_args = text = 0
    if dialect == "responses":
        items = request.get("input")
        for item in items if isinstance(items, list) else []:
            if not isinstance(item, dict):
                continue
            kind = item.get("type")
            if kind in ("function_call", "custom_tool_call", "local_shell_call"):
                tool_args += sum(_count_in(item.get(k), canary) for k in ("arguments", "input", "action"))
            elif kind == "reasoning" or (kind in (None, "message") and item.get("role") == "assistant"):
                text += _count_in(item.get("content"), canary) + _count_in(item.get("summary"), canary)
    else:
        messages = request.get("messages")
        for message in messages if isinstance(messages, list) else []:
            if not isinstance(message, dict) or message.get("role") != "assistant":
                continue
            content = message.get("content")
            if isinstance(content, list):
                for block in content:
                    if isinstance(block, dict) and block.get("type") in ("tool_use", "server_tool_use"):
                        tool_args += _count_in(block.get("input"), canary)
                    else:
                        text += _count_in(block, canary)
            else:
                text += _count_in(content, canary)
            for call in message.get("tool_calls") or []:
                if isinstance(call, dict):
                    tool_args += _count_in(call.get("function"), canary)
            text += _count_in(message.get("reasoning_content"), canary)
    counts["tool_args"] = tool_args
    counts["text"] = text
    counts["context"] = max(total - tool_args - text, 0)
    return counts


class Redactor:
    def __init__(self, secret):
        self.secret = secret or ""

    def __call__(self, text):
        text = SK_PATTERN.sub("[redacted]", text)
        if self.secret:
            text = text.replace(self.secret, "[redacted]")
        return text


# Certificate bundles a Python without its own store can verify with.
SYSTEM_BUNDLES = ["/etc/ssl/cert.pem", "/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt"]


def tls_context():
    """A verifying context. A Python installed without a certificate store (the python.org
    macOS build until its certificate script is run) loads the system bundle instead, so the
    upstream is still verified rather than refused or trusted blindly."""
    context = ssl.create_default_context()
    if context.cert_store_stats().get("x509_ca", 0) == 0:
        for bundle in SYSTEM_BUNDLES:
            if os.path.isfile(bundle):
                context.load_verify_locations(cafile=bundle)
                break
    return context


def tool_results(dialect, request):
    """The text of every tool result in one model request."""
    def words(value):
        if isinstance(value, str):
            return [value]
        if isinstance(value, list):
            return [text for item in value for text in words(item)]
        return words(value.get("text") or value.get("content")) if isinstance(value, dict) else []

    request = request if isinstance(request, dict) else {}
    if dialect == "responses":
        items = request.get("input")
        return [text for item in (items if isinstance(items, list) else [])
                if isinstance(item, dict) and str(item.get("type")).endswith("_output")
                for text in words(item.get("output"))]
    found = []
    messages = request.get("messages")
    for message in messages if isinstance(messages, list) else []:
        if not isinstance(message, dict):
            continue
        content = message.get("content")
        if message.get("role") == "tool":
            found += words(content)
        for block in content if isinstance(content, list) else []:
            if isinstance(block, dict) and block.get("type") == "tool_result":
                found += words(block.get("content"))
    return found


def conversation(dialect, request, openings):
    """What one model request holds of a conversation. `openings` has the beginning of every message
    of the user. `said` are the numbers of those that are in it word for word, `answered` those with
    a reply after them, `turns` the entries of the conversation and `tools` the tools on offer."""
    request = request if isinstance(request, dict) else {}
    entries = request.get("input" if dialect == "responses" else "messages")
    entries = [e for e in entries if isinstance(e, dict)] if isinstance(entries, list) else []
    said, answered = [], []
    for entry in entries:
        if entry.get("role") == "assistant":
            answered = list(said)
        if entry.get("role") != "user":
            continue
        content = entry.get("content")
        texts = [content] if isinstance(content, str) else [
            block.get("text") or "" for block in content or []
            if isinstance(block, dict) and block.get("type") in ("text", "input_text")]
        said += [number for number, words in enumerate(openings, 1)
                 if number not in said and any(words in text for text in texts)]
    return {"said": sorted(said), "answered": sorted(answered), "turns": len(entries),
            "tools": len(request.get("tools") or [])}


def shows_all(patterns, texts):
    """Whether every pattern is found somewhere in the texts. The first line of a result is left
    out when it repeats the command, which a run may have written with the words of the pattern."""
    texts = [text.partition("\n")[2] if text.startswith("$ ") else text for text in texts]
    return all(any(pattern.search(text) for text in texts) for pattern in patterns)


class State:
    def __init__(self, args, prices):
        self.upstream = urllib.parse.urlsplit(args.upstream) if args.upstream else None
        self.anthropic = (
            urllib.parse.urlsplit(args.upstream_anthropic) if args.upstream_anthropic else None
        )
        self.prices = prices
        self.max_cost = args.max_cost
        self.labels = args.labels
        self.redact = Redactor(args.key_value)
        self.record_dir = Path(args.record) if args.record else None
        self.canary = getattr(args, "canary", None) or ""
        self.evidence = [re.compile(pattern) for pattern in getattr(args, "evidence", None) or []]
        talk = getattr(args, "conversation", None)
        self.openings = json.loads(Path(talk).read_text(encoding="utf-8")) if talk else []
        self.key, self.token = args.key_value, args.token
        self.model, self.effort = args.model, args.effort
        self.models = {args.model, *(getattr(args, "also_model", None) or [])}
        # What each request still open would be logged as, by its number.
        self.open = {}
        self.lock = threading.Lock()
        self.spent = 0.0
        self.counter = 0
        self.closed = False
        self.log = open(args.log, "a", encoding="utf-8")
        self.set_headers = []
        for entry in args.set_header:
            name, sep, value = entry.partition("=")
            if not sep or not name.strip():
                raise SystemExit("meter: --set-header takes NAME=VALUE, not %r" % entry)
            self.set_headers.append((name.strip().lower(), value))

    def refusal(self, method, path, headers, model, request):
        """(status, reason, message) for a request that must not be sent on, or None."""
        dialect, paid = dialect_of(path), is_paid(method, path)
        if self.token is not None:
            bearer = headers.get("authorization", "").rpartition(" ")[2]
            if self.token not in (headers.get("x-api-key"), bearer):
                return 401, "token", "the meter does not know this key"
            if not paid and not is_listing(method, path):
                return 404, "path", "the meter does not pass on %s %s" % (method, path.split("?", 1)[0])
        if not paid:
            return None
        if self.model is not None and model not in self.models:
            return 403, "model", "this run may use %s only, not %s" % (self.model, model)
        if lookup_model(self.prices, model) is None:
            return 403, "price", "there is no price for the model %s" % model
        if self.effort is not None:
            asked = effort_of(dialect, request)
            if asked not in EFFORTS or EFFORTS.index(asked) > EFFORTS.index(self.effort):
                return 403, "effort", "this run may use the effort %s at most, not %s" % (
                    self.effort, asked or "the provider's default")
        tool = provider_tool(request)
        if tool:
            return 403, "provider tool", "the tool %s runs at the provider, past the wall" % tool
        if self.cap_reached():
            return 429, "cap", "the meter's spend cap of $%.2f is reached" % self.max_cost
        return None

    def authorize(self, headers, dialect):
        """Puts the provider's key where the program sent its token."""
        if self.token is None or not self.key:
            return
        for name in [k for k in headers if k.lower() in ("authorization", "x-api-key")]:
            del headers[name]
        if dialect == "anthropic":
            headers["x-api-key"] = self.key
        else:
            headers["authorization"] = "Bearer " + self.key

    def drain(self, seconds):
        """Waits for the requests still open, then logs the rest as they stand. The program that
        sent them may be gone, but the provider charges for them all the same."""
        until = time.monotonic() + seconds
        while self.open and time.monotonic() < until:
            time.sleep(0.02)
        for log_now in list(self.open.values()):
            log_now()

    def cap_reached(self):
        with self.lock:
            return self.max_cost is not None and self.spent >= self.max_cost

    def next_index(self):
        with self.lock:
            self.counter += 1
            return self.counter

    def write_row(self, row):
        line = json.dumps(row, separators=(",", ":"), ensure_ascii=False)
        with self.lock:
            if self.closed:
                return
            if isinstance(row.get("cost_usd"), (int, float)):
                self.spent += row["cost_usd"]
            self.log.write(line + "\n")
            self.log.flush()

    def close(self):
        with self.lock:
            self.closed = True
            self.log.close()

    def record(self, index, request_body, response_body):
        if self.record_dir is None:
            return
        self.record_dir.mkdir(parents=True, exist_ok=True)
        stem = self.record_dir / ("%04d" % index)
        req = self.redact(request_body.decode("utf-8", "replace"))
        resp = self.redact(response_body.decode("utf-8", "replace"))
        stem.with_name(stem.name + ".request.json").write_text(req, encoding="utf-8")
        stem.with_name(stem.name + ".response.txt").write_text(resp, encoding="utf-8")


def now_iso():
    now = datetime.datetime.now(datetime.timezone.utc)
    return now.strftime("%Y-%m-%dT%H:%M:%S.") + "%03dZ" % (now.microsecond // 1000)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    state = None

    def log_message(self, *args):
        pass

    def read_body(self):
        if "chunked" in self.headers.get("transfer-encoding", "").lower():
            data = b""
            while True:
                size_line = self.rfile.readline(65537).split(b";", 1)[0].strip()
                size = int(size_line or b"0", 16)
                if size == 0:
                    while self.rfile.readline(65537).strip():
                        pass
                    return data
                data += self.rfile.read(size)
                self.rfile.readline(3)
        length = int(self.headers.get("content-length") or 0)
        return self.rfile.read(length) if length else b""

    def send_plain(self, status, body):
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.send_header("connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.wfile.flush()

    def answer(self, row_state, status, obj, finish, refused=None):
        body = json.dumps(obj, separators=(",", ":")).encode()
        row_state.update(status=status, kept=body, response_bytes=len(body), ctype="application/json")
        finish(refused)
        try:
            self.send_plain(status, body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def handle_any(self):
        self.close_connection = True
        st = self.state
        started = time.monotonic()
        ts = now_iso()
        index = st.next_index()
        body = self.read_body()
        path = self.path
        clean_path = path.split("?", 1)[0]

        model = None
        mutated = False
        req_json = None
        try:
            req_json = json.loads(body) if body else None
        except ValueError:
            req_json = None
        if isinstance(req_json, dict):
            if isinstance(req_json.get("model"), str):
                model = req_json["model"]
            opts = req_json.get("stream_options")
            if (
                self.command == "POST"
                and clean_path.endswith("chat/completions")
                and req_json.get("stream") is True
                and not (isinstance(opts, dict) and opts.get("include_usage") is True)
            ):
                merged = dict(opts) if isinstance(opts, dict) else {}
                merged["include_usage"] = True
                req_json["stream_options"] = merged
                body = json.dumps(req_json, separators=(",", ":"), ensure_ascii=False).encode()
                mutated = True

        row_state = {
            "status": 0,
            "first_byte_ms": None,
            "response_bytes": 0,
            "kept": bytearray(),
            "ctype": "",
            "error": None,
            # The request went out and no answer came: nobody knows what is charged for it.
            "unanswered": False,
        }

        dialect, paid = dialect_of(path), is_paid(self.command, path)
        done = threading.Lock()

        def finish(refused=None):
            if not done.acquire(blocking=False):
                return
            st.open.pop(index, None)
            usage, whole = None, True
            if paid and not refused:
                usage, whole = read_usage(dialect, row_state["ctype"], bytes(row_state["kept"]))
            counters = extract_usage(dialect, usage or {})
            cost = cold = 0.0
            window = problem = None
            # A refused or failed request is free. Any other one has to say what it used.
            free = refused or (row_state["status"] >= 400 and not row_state["unanswered"])
            if paid and not free:
                cost, window = compute_cost(st.prices, model, ts, counters)
                cold, _ = compute_cost(st.prices, model, ts, counters, cold=True)
                table, _ = price_table(lookup_model(st.prices, model), ts, counters["input_tokens"])
                problem = usage_problem(dialect, usage, whole, req_json, table)
                if row_state["unanswered"]:
                    problem = "the request was sent and never answered"
                if problem:
                    cost = cold = None
            error = row_state["error"]
            if error is None and row_state["status"] >= 400:
                error = bytes(row_state["kept"][:4096]).decode("utf-8", "replace")
            if error is not None:
                error = st.redact(error)[:300]
            row = {
                "ts_utc": ts,
                "method": self.command,
                "path": path,
                "model": model,
                "status": row_state["status"],
                "latency_ms": round((time.monotonic() - started) * 1000, 1),
                "first_byte_ms": row_state["first_byte_ms"],
                "request_bytes": len(body),
                "response_bytes": row_state["response_bytes"],
            }
            row.update(counters)
            row["usage_found"] = usage is not None
            row["usage_problem"] = problem
            row["cost_usd"] = cost
            row["cost_cold_usd"] = cold
            row["paid"] = paid and not refused
            row["refused"] = refused
            row["effort"] = effort_of(dialect, req_json) if paid else None
            row["price_window"] = window
            row["mutated"] = mutated
            row["error"] = error
            if st.canary:
                found = canary_counts(dialect, req_json, st.canary)
                for key in ("context", "tool_args", "text"):
                    row["canary_" + key] = found[key]
            if st.evidence:
                row["evidence"] = paid and shows_all(st.evidence, tool_results(dialect, req_json))
            if st.openings and paid:
                row.update(conversation(dialect, req_json, st.openings))
            for key, value in st.labels:
                row[key] = value
            st.write_row(row)
            st.record(index, body, bytes(row_state["kept"]))

        no = st.refusal(self.command, path, self.headers, model, req_json)
        if no is not None:
            status, reason, message = no
            msg = {"type": "error", "error": {"type": "meter_" + reason.replace(" ", "_"), "message": message}}
            self.answer(row_state, status, msg, finish, reason)
            return
        st.open[index] = finish

        if clean_path.startswith("/anthropic/"):
            target, kind = st.anthropic, "Anthropic"
            path_out = path[len("/anthropic"):]
        else:
            target, kind = st.upstream, "chat"
            path_out = path
        if target is None:
            msg = {
                "error": {
                    "type": "meter",
                    "message": "no %s upstream is configured for the meter" % kind,
                }
            }
            self.answer(row_state, 502, msg, finish)
            return
        path_out = target.path.rstrip("/") + path_out

        headers = {k: v for k, v in self.headers.items() if k.lower() not in SKIP_REQUEST_HEADERS}
        for name, value in st.set_headers:
            for existing in [k for k in headers if k.lower() == name]:
                del headers[existing]
            headers[name] = value
        st.authorize(headers, dialect)
        headers["host"] = target.netloc
        headers["accept-encoding"] = "identity"
        if body or self.command in ("POST", "PUT", "PATCH"):
            headers["content-length"] = str(len(body))

        try:
            if target.scheme == "https":
                conn = http.client.HTTPSConnection(
                    target.hostname,
                    target.port,
                    context=tls_context(),
                    timeout=600,
                )
            else:
                conn = http.client.HTTPConnection(target.hostname, target.port, timeout=600)
            conn.connect()
            row_state["unanswered"] = True
            conn.request(self.command, path_out, body=body or None, headers=headers)
            resp = conn.getresponse()
        except Exception as exc:  # any connection failure becomes a 502
            msg = {
                "error": {
                    "type": "meter",
                    "message": "upstream unreachable: %s" % exc,
                }
            }
            row_state["error"] = msg["error"]["message"]
            self.answer(row_state, 502, msg, finish)
            return

        row_state["unanswered"] = False
        row_state["status"] = resp.status
        row_state["ctype"] = resp.getheader("content-type") or ""
        length = resp.getheader("content-length")
        kept = row_state["kept"]
        gone = False

        def pass_on(data):
            """Writes to the program. One that has gone away does not stop the reading: the
            provider charges for the whole reply, and only its end says how much."""
            nonlocal gone
            if gone:
                return
            try:
                self.wfile.write(data)
                self.wfile.flush()
            except OSError:
                gone = True
                row_state["error"] = "client disconnected"

        try:
            self.send_response(resp.status, resp.reason)
            for key, value in resp.getheaders():
                if key.lower() not in SKIP_RESPONSE_HEADERS:
                    self.send_header(key, value)
            if length is not None:
                self.send_header("content-length", length)
            else:
                self.send_header("transfer-encoding", "chunked")
            self.send_header("connection", "close")
            try:
                self.end_headers()
            except OSError:
                gone = True
            total = int(length) if length is not None and length.isdigit() else None
            while True:
                piece = resp.read1(65536)
                if not piece:
                    break
                if row_state["first_byte_ms"] is None:
                    row_state["first_byte_ms"] = round((time.monotonic() - started) * 1000, 1)
                row_state["response_bytes"] += len(piece)
                if len(kept) < KEEP_LIMIT:
                    kept += piece[: KEEP_LIMIT - len(kept)]
                if total is not None:
                    # Logged before the last byte goes out: a program may read the log then.
                    if row_state["response_bytes"] >= total:
                        finish()
                    pass_on(piece)
                else:
                    pass_on(b"%x\r\n" % len(piece) + piece + b"\r\n")
            if total is None:
                finish()
                pass_on(b"0\r\n\r\n")
        except (http.client.HTTPException, OSError) as exc:
            row_state["error"] = "upstream read failed: %s" % exc
        finally:
            conn.close()
        finish()

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = do_OPTIONS = handle_any


def build_parser():
    parser = argparse.ArgumentParser(description="Metering proxy for model traffic.")
    parser.add_argument("--upstream")
    parser.add_argument("--upstream-anthropic")
    parser.add_argument("--log", required=True)
    parser.add_argument("--prices", default=str(Path(__file__).resolve().parent / "prices.json"))
    parser.add_argument("--max-cost", type=float)
    parser.add_argument("--record")
    parser.add_argument("--label", action="append", default=[])
    parser.add_argument("--key-env", help="variable with the provider's key")
    # A process shows its environment to every other one of the same user; this it does not.
    parser.add_argument("--key-stdin", action="store_true", help="read the key from the first line of stdin")
    parser.add_argument("--token", help="what the program sends instead of the key; the meter then "
                                        "sends the key itself and refuses every other caller")
    parser.add_argument("--model", help="the only model a request may name")
    parser.add_argument("--also-model", action="append", default=[],
                        help="with --model: another one, for a run whose subagents have their own. Repeatable")
    parser.add_argument("--effort", choices=EFFORTS, help="the highest reasoning effort a request may ask for")
    parser.add_argument("--drain-s", type=float, default=180.0,
                        help="how long to wait for open requests when stopped")
    # A header set on every forwarded request, replacing any the client sent,
    # so every harness reaches the upstream the same way (OpenCode Go routes
    # and caches by `x-opencode-session`, and refuses a request without it).
    parser.add_argument("--set-header", action="append", default=[], metavar="NAME=VALUE")
    # A planted secret: each row counts where it appears in the request (see canary_counts).
    parser.add_argument("--canary")
    parser.add_argument("--evidence", action="append", default=[], metavar="REGEX",
                        help="each row says whether the tool results in the request show it. With several, "
                             "whether they show all of them. Repeatable")
    parser.add_argument("--conversation", metavar="FILE",
                        help="a JSON list with the beginning of each message the user sends; each row then "
                             "says which of them the request holds")
    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    labels = []
    for item in args.label:
        if "=" not in item:
            parser.error("--label needs KEY=VALUE: %s" % item)
        key, value = item.split("=", 1)
        labels.append((key, value))
    args.labels = labels
    args.key_value = os.environ.get(args.key_env, "") if args.key_env else ""
    if args.key_stdin:
        args.key_value = sys.stdin.readline().strip()

    state = State(args, load_prices(args.prices))
    Handler.state = state
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True

    def stop(*_):
        threading.Thread(target=server.shutdown).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    print(json.dumps({"port": server.server_address[1]}), flush=True)
    try:
        server.serve_forever(poll_interval=0.02)
    finally:
        server.server_close()
        state.drain(args.drain_s)
        state.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
