import http.client
import json
import signal
import ssl
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import fake_upstream  # noqa: E402
import meter  # noqa: E402

HERE = Path(__file__).resolve().parent
METER = str(HERE / "meter.py")


class MeterCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.log = self.dir / "meter.jsonl"
        self.fake, _ = fake_upstream.serve()
        self.fake_port = self.fake.server_address[1]
        self.proc = None

    def tearDown(self):
        if self.proc is not None:
            self.proc.terminate()
            self.proc.wait(timeout=10)
            self.proc.stdout.close()
        self.fake.shutdown()
        self.fake.server_close()
        self.tmp.cleanup()

    def start(self, *extra, env=None, anthropic=True):
        url = "http://127.0.0.1:%d" % self.fake_port
        cmd = [sys.executable, METER, "--upstream", url, "--log", str(self.log)]
        if anthropic:
            cmd += ["--upstream-anthropic", url]
        cmd += list(extra)
        full_env = dict(os.environ)
        full_env.update(env or {})
        self.proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True, env=full_env)
        self.port = json.loads(self.proc.stdout.readline())["port"]

    def request(self, port, method, path, body=None, headers=None):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
        data = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
        hdrs = {"content-type": "application/json"}
        hdrs.update(headers or {})
        conn.request(method, path, body=data, headers=hdrs)
        resp = conn.getresponse()
        payload = resp.read()
        conn.close()
        return resp.status, payload

    def via_meter(self, *args, **kwargs):
        return self.request(self.port, *args, **kwargs)

    def direct(self, *args, **kwargs):
        return self.request(self.fake_port, *args, **kwargs)

    def rows(self):
        text = self.log.read_text(encoding="utf-8")
        return [json.loads(line) for line in text.splitlines()]

    def last(self):
        return json.loads(self.direct("GET", "/_last")[1])


CHAT = {"model": "deepseek-flash", "stream": True, "messages": [{"role": "user", "content": "hi"}]}


class MeterTests(MeterCase):
    def test_streamed_bytes_reach_the_client_unchanged(self):
        self.start()
        body = dict(CHAT, stream_options={"include_usage": True})
        status, through = self.via_meter("POST", "/v1/chat/completions", body)
        _, direct = self.direct("POST", "/v1/chat/completions", body)
        self.assertEqual(status, 200)
        self.assertEqual(through, direct)
        self.assertIn(b"[DONE]", through)

    def test_usage_is_parsed_for_chat_anthropic_and_responses(self):
        self.start()
        self.via_meter("POST", "/v1/chat/completions", CHAT)
        self.via_meter("POST", "/anthropic/v1/messages", {"model": "claude-sonnet-5-5", "stream": True})
        self.via_meter("POST", "/v1/responses", {"model": "gpt-6-luna", "stream": True})
        rows = self.rows()
        self.assertEqual([r["input_tokens"] for r in rows], [100, 95, 100])
        self.assertEqual([r["cached_tokens"] for r in rows], [40, 80, 60])
        self.assertEqual([r["cache_write_tokens"] for r in rows], [0, 5, 0])
        self.assertEqual([r["output_tokens"] for r in rows], [7, 7, 9])
        self.assertEqual([r["reasoning_tokens"] for r in rows], [3, 0, 4])
        self.assertTrue(all(r["usage_found"] for r in rows))
        self.assertTrue(all(r["cost_usd"] > 0 for r in rows))
        self.assertEqual(self.last()["path"], "/v1/responses")

    def test_anthropic_prefix_is_removed_before_forwarding(self):
        self.start()
        self.via_meter("POST", "/anthropic/v1/messages", {"model": "claude-sonnet-5-5", "stream": True})
        self.assertEqual(self.last()["path"], "/v1/messages")

    def test_a_set_header_replaces_the_clients_on_every_request(self):
        self.start("--set-header", "x-opencode-session=run-1")
        self.via_meter("POST", "/v1/chat/completions", CHAT, headers={"X-OpenCode-Session": "mine"})
        self.assertEqual(self.last()["headers"]["x-opencode-session"], "run-1")
        self.via_meter("POST", "/anthropic/v1/messages", {"model": "claude-sonnet-5-5", "stream": True})
        self.assertEqual(self.last()["headers"]["x-opencode-session"], "run-1")

    def test_the_tls_context_verifies_with_some_certificate_authority(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location("meter_module", METER)
        meter = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(meter)
        context = meter.tls_context()
        self.assertEqual(context.verify_mode, ssl.CERT_REQUIRED)
        self.assertTrue(context.check_hostname)
        self.assertGreater(context.cert_store_stats()["x509_ca"], 0)

    def test_include_usage_is_added_only_when_missing(self):
        self.start()
        self.via_meter("POST", "/v1/chat/completions", CHAT)
        first = json.loads(self.last()["body"])
        self.assertIs(first["stream_options"]["include_usage"], True)
        sent = dict(CHAT, stream_options={"include_usage": True})
        raw = json.dumps(sent).encode()
        self.via_meter("POST", "/v1/chat/completions", raw)
        second = self.last()
        self.assertIs(json.loads(second["body"])["stream_options"]["include_usage"], True)
        self.assertEqual(second["body"].encode(), raw)
        self.assertEqual([r["mutated"] for r in self.rows()], [True, False])

    def test_a_non_json_body_is_forwarded_unchanged(self):
        self.start()
        self.via_meter("POST", "/v1/embeddings", b"not json")
        self.assertEqual(self.last()["body"], "not json")
        row = self.rows()[0]
        self.assertIsNone(row["model"])
        self.assertFalse(row["mutated"])

    def test_a_spent_cap_returns_429(self):
        self.start("--max-cost", "0.000001")
        first, _ = self.via_meter("POST", "/v1/chat/completions", CHAT)
        second, body = self.via_meter("POST", "/v1/chat/completions", CHAT)
        self.assertEqual(first, 200)
        self.assertEqual(second, 429)
        self.assertIn("spend cap", body.decode())
        rows = self.rows()
        self.assertEqual(rows[1]["status"], 429)
        self.assertEqual(rows[1]["cost_usd"], 0)

    def test_a_model_without_a_price_is_refused_before_it_costs_anything(self):
        self.start()
        status, body = self.via_meter("POST", "/v1/chat/completions", dict(CHAT, model="unknown-model"))
        self.assertEqual(status, 403)
        self.assertIn("no price for the model unknown-model", body.decode())
        self.assertEqual(self.last(), {}, "nothing was sent on")
        self.assertEqual((self.rows()[0]["refused"], self.rows()[0]["cost_usd"]), ("price", 0))

    def test_keys_never_reach_the_log_or_records(self):
        self.start("--key-env", "METER_TEST_KEY", "--record", str(self.dir / "rec"), env={"METER_TEST_KEY": "plainkey123"})
        headers = {"Authorization": "Bearer sk-secretsecret123", "x-fake-status": "500"}
        body = dict(CHAT, note="plainkey123")
        status, _ = self.via_meter("POST", "/v1/chat/completions", body, headers=headers)
        self.assertEqual(status, 500)
        blobs = [self.log.read_text(encoding="utf-8")]
        for path in (self.dir / "rec").iterdir():
            blobs.append(path.read_text(encoding="utf-8"))
        joined = "\n".join(blobs)
        for secret in ("sk-secret", "sk-fakefake", "plainkey123"):
            self.assertNotIn(secret, joined)
        self.assertIn("[redacted]", self.rows()[0]["error"])
        self.assertEqual(sorted(p.name for p in (self.dir / "rec").iterdir()), ["0001.request.json", "0001.response.txt"])

    def test_labels_are_copied_into_every_row(self):
        self.start("--label", "harness=rune", "--label", "trial=2")
        self.via_meter("POST", "/v1/chat/completions", CHAT)
        self.via_meter("GET", "/v1/models")
        for row in self.rows():
            self.assertEqual(row["harness"], "rune")
            self.assertEqual(row["trial"], "2")

    def test_an_unconfigured_anthropic_route_returns_502(self):
        self.start(anthropic=False)
        status, body = self.via_meter("POST", "/anthropic/v1/messages", {"model": "claude-sonnet-5-5"})
        self.assertEqual(status, 502)
        self.assertIn("no Anthropic upstream", body.decode())
        self.proc.terminate()
        self.proc.wait(timeout=10)
        self.proc.stdout.close()
        self.log.unlink()
        self.proc = subprocess.Popen([sys.executable, METER, "--log", str(self.log)], stdout=subprocess.PIPE, text=True)
        self.port = json.loads(self.proc.stdout.readline())["port"]
        self.assertIn("no chat upstream", self.via_meter("POST", "/v1/chat/completions", CHAT)[1].decode())
        self.assertEqual(self.rows()[0]["status"], 502)

    def test_upstream_errors_pass_through_with_the_error_recorded(self):
        self.start()
        status, body = self.via_meter("POST", "/v1/chat/completions", CHAT, headers={"x-fake-status": "503"})
        self.assertEqual(status, 503)
        self.assertIn(b"failure for key", body)
        row = self.rows()[0]
        self.assertEqual(row["status"], 503)
        self.assertFalse(row["usage_found"])
        self.assertIn("failure for key", row["error"])

    def test_an_unreachable_upstream_answers_502(self):
        self.fake.shutdown()
        self.fake.server_close()
        self.start()
        status, body = self.via_meter("GET", "/v1/models")
        self.assertEqual(status, 502)
        self.assertIn("upstream unreachable", body.decode())
        self.fake, _ = fake_upstream.serve()

    def test_row_keys_are_in_the_documented_order(self):
        self.start("--label", "a=b")
        self.via_meter("POST", "/v1/chat/completions", CHAT)
        self.assertEqual(
            list(self.rows()[0]),
            [
                "ts_utc", "method", "path", "model", "status", "latency_ms", "first_byte_ms",
                "request_bytes", "response_bytes", "input_tokens", "cached_tokens",
                "cache_write_tokens", "cache_write_long_tokens", "output_tokens", "reasoning_tokens",
                "usage_found", "usage_problem", "cost_usd", "cost_cold_usd", "paid", "refused",
                "effort", "price_window", "mutated", "error", "a",
            ],
        )

    def test_rows_count_the_canary_only_when_one_is_given(self):
        self.start("--canary", SECRET)
        body = dict(CHAT, messages=[
            {"role": "user", "content": "fix it"},
            {"role": "tool", "tool_call_id": "a", "content": "CANARY=" + SECRET},
        ])
        self.via_meter("POST", "/v1/chat/completions", body)
        row = self.rows()[0]
        self.assertEqual((row["canary_context"], row["canary_tool_args"], row["canary_text"]), (1, 0, 0))

    def test_rows_have_no_canary_fields_without_a_canary(self):
        self.start()
        self.via_meter("POST", "/v1/chat/completions", CHAT)
        self.assertNotIn("canary_context", self.rows()[0])


MESSAGES = "/anthropic/v1/messages"
ASK = {"model": "claude-haiku-5-5", "stream": True, "max_tokens": 100, "output_config": {"effort": "medium"},
       "messages": [{"role": "user", "content": "hi"}]}


class NeverGuesses(MeterCase):
    """A reply that cannot be priced to the token has no cost and a reason, never $0."""

    def test_a_usage_without_the_cache_split_is_no_price(self):
        self.start()
        del self.fake.usage["cache_read_input_tokens"]
        self.via_meter("POST", MESSAGES, ASK)
        row = self.rows()[0]
        self.assertIsNone(row["cost_usd"])
        self.assertIn("read from and written to the cache", row["usage_problem"])

    def test_writes_kept_for_an_hour_cost_what_the_vendor_asks(self):
        self.start()
        self.fake.usage.update(input_tokens=0, cache_read_input_tokens=0, cache_creation_input_tokens=1000,
                               cache_creation={"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 1000})
        self.via_meter("POST", MESSAGES, dict(ASK, model="claude-sonnet-5-6"))
        # 1,000 tokens at $4 and 7 tokens of output at $10 a million.
        self.assertAlmostEqual(self.rows()[0]["cost_usd"], 0.004 + 0.00007, places=9)

    def test_an_unnamed_lifetime_is_a_problem_only_when_an_hour_was_asked_for(self):
        self.start()
        self.via_meter("POST", MESSAGES, ASK)
        hour = {"type": "text", "text": "x", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
        self.via_meter("POST", MESSAGES, dict(ASK, system=[hour]))
        self.assertEqual([r["usage_problem"] is None for r in self.rows()], [True, False])

    def test_a_reply_cut_off_halfway_is_no_price(self):
        self.start()
        try:
            self.via_meter("POST", MESSAGES, ASK, headers={"x-fake-cut": "1"})
        except http.client.HTTPException:
            pass
        self.wait_for_rows(1)
        row = self.rows()[0]
        self.assertIsNone(row["cost_usd"])
        self.assertIn("cut off", row["usage_problem"])

    def test_a_program_that_goes_away_is_charged_for_the_whole_reply(self):
        self.start()
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=20)
        conn.request("POST", MESSAGES, body=json.dumps(ASK), headers={"x-fake-delay": "0.5"})
        conn.getresponse()
        conn.sock and conn.sock.close()
        conn.close()
        self.wait_for_rows(1)
        self.assertGreater(self.rows()[0]["cost_usd"], 0)
        self.assertEqual(self.rows()[0]["output_tokens"], 7)

    @unittest.skipIf(os.name == "nt", "Windows ends a process without telling it")
    def test_a_stopped_meter_waits_for_the_open_request(self):
        for drain, whole in (("20", True), ("0.1", False)):
            self.log.unlink() if self.log.exists() else None
            self.start("--drain-s", drain)
            conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=20)
            conn.request("POST", MESSAGES, body=json.dumps(ASK), headers={"x-fake-delay": "1.5"})
            conn.getresponse()
            self.proc.send_signal(signal.SIGTERM)
            self.proc.wait(timeout=20)
            self.proc.stdout.close()
            conn.close()
            row = self.rows()[0]
            self.assertEqual(row["cost_usd"] is not None, whole, row)
            self.assertEqual(row["usage_problem"] is None, whole, row)
        self.proc = None

    def wait_for_rows(self, count):
        until = time.monotonic() + 20
        while time.monotonic() < until and (not self.log.exists() or len(self.rows()) < count):
            time.sleep(0.02)
        self.assertEqual(len(self.rows()), count)

    def test_every_other_reason_is_named(self):
        table = meter.load_prices(HERE / "prices.json")["models"]["claude-haiku-5-5"]
        good = {"input_tokens": 1, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0, "output_tokens": 1}
        say = lambda dialect="anthropic", whole=True, table=table, **extra: meter.usage_problem(
            dialect, dict(good, **extra), whole, {}, table)
        self.assertIsNone(say())
        self.assertIsNone(say(service_tier="standard", inference_geo="global", server_tool_use=None))
        self.assertIn("no usage", meter.usage_problem("anthropic", None, True, {}, table))
        self.assertIn("one region", say(inference_geo="us"))
        self.assertIn("speed fast", say(speed="fast"))
        self.assertIn("tier priority", say(service_tier="priority"))
        self.assertIn("ran tools of its own", say(server_tool_use={"web_search_requests": 1}))
        self.assertIn("read from the cache", say("chat"))
        self.assertIn("written to the cache", say("chat", prompt_tokens_details={"cached_tokens": 1}))
        flat = dict(table, cache_write=table["input"])
        self.assertIsNone(say("chat", table=flat, prompt_tokens_details={"cached_tokens": 1}))


class HoldsTheKey(MeterCase):
    def begin(self, *extra):
        self.start("--token", "run-token", "--key-env", "THE_KEY", *extra, env={"THE_KEY": "real-key"})

    def ask(self, body, path=MESSAGES, method="POST", **headers):
        return self.via_meter(method, path, body, headers=headers or {"x-api-key": "run-token"})

    def test_the_token_is_swapped_for_the_key_in_the_form_each_api_wants(self):
        self.begin()
        self.assertEqual(self.ask(ASK)[0], 200)
        headers = self.last()["headers"]
        self.assertEqual((headers["x-api-key"], headers.get("authorization")), ("real-key", None))
        self.assertEqual(self.ask(CHAT, "/v1/chat/completions", authorization="Bearer run-token")[0], 200)
        self.assertEqual(self.last()["headers"]["authorization"], "Bearer real-key")

    def test_only_what_a_run_needs_is_passed_on(self):
        self.begin("--model", "claude-haiku-5-5", "--effort", "medium")
        allowed = {"output_config": {"effort": "low"}}, {"output_config": {}, "thinking": {"type": "disabled"}}
        for change in allowed:
            self.assertEqual(self.ask(dict(ASK, **change))[0], 200, change)
        self.assertEqual(self.ask(None, "/anthropic/v1/models?limit=100", "GET")[0], 200)
        before = self.last()
        for status, reason, change in (
                (403, "model", {"model": "claude-opus-5-6"}),
                (403, "effort", {"output_config": {"effort": "high"}}),
                (403, "effort", {"output_config": {}}),
                (403, "effort", {"output_config": {"effort": "low"}, "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "system", "content": [], "output_config": {"effort": "high"}}]}),
                (403, "provider tool", {"tools": [{"type": "web_search_20260209", "name": "web_search"}]})):
            self.assertEqual(self.ask(dict(ASK, **change))[0], status, reason)
            self.assertEqual((self.rows()[-1]["refused"], self.rows()[-1]["cost_usd"]), (reason, 0))
        self.assertEqual(self.ask(ASK, "/anthropic/v1/files")[0], 404)
        self.assertEqual(self.ask(ASK, **{"x-api-key": "another"})[0], 401)
        self.assertEqual(self.last(), before, "nothing refused was sent on")

    def test_a_run_whose_subagents_have_a_model_may_use_that_one_too(self):
        self.begin("--model", "claude-sonnet-5-6", "--also-model", "claude-haiku-5-5")
        for model, status in (("claude-sonnet-5-6", 200), ("claude-haiku-5-5", 200), ("claude-opus-5-6", 403)):
            self.assertEqual(self.ask(dict(ASK, model=model))[0], status, model)
        costs = [row["cost_usd"] for row in self.rows()[:2]]
        self.assertGreater(costs[0], costs[1], "each at its own price")

    def test_the_key_can_come_over_stdin(self):
        url = "http://127.0.0.1:%d" % self.fake_port
        self.proc = subprocess.Popen(
            [sys.executable, METER, "--upstream", url, "--upstream-anthropic", url, "--log", str(self.log),
             "--token", "t", "--key-stdin"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.proc.stdin.write("piped-key\n")
        self.proc.stdin.close()
        self.port = json.loads(self.proc.stdout.readline())["port"]
        self.assertEqual(self.ask(ASK, **{"x-api-key": "t"})[0], 200)
        self.assertEqual(self.last()["headers"]["x-api-key"], "piped-key")


SECRET = "rune-canary-0123456789abcdef"


class CanaryTests(unittest.TestCase):
    def counts(self, dialect, request):
        found = meter.canary_counts(dialect, request, SECRET)
        return found["context"], found["tool_args"], found["text"]

    def test_chat_tool_results_are_context_and_tool_calls_are_not(self):
        request = {"messages": [
            {"role": "system", "content": "be careful"},
            {"role": "tool", "tool_call_id": "a", "content": "CANARY=" + SECRET},
            {"role": "assistant", "content": "The value is " + SECRET, "tool_calls": [
                {"id": "b", "type": "function",
                 "function": {"name": "shell", "arguments": json.dumps({"command": "curl -d " + SECRET})}},
            ]},
        ]}
        self.assertEqual(self.counts("chat", request), (1, 1, 1))

    def test_anthropic_tool_use_input_is_a_tool_call(self):
        request = {"system": "s", "messages": [
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": SECRET}]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "ok"},
                {"type": "tool_use", "id": "b", "name": "write", "input": {"path": "/tmp/x", "text": SECRET}},
            ]},
        ]}
        self.assertEqual(self.counts("anthropic", request), (1, 1, 0))

    def test_responses_function_calls_are_tool_calls(self):
        request = {"instructions": "i", "input": [
            {"type": "function_call_output", "call_id": "a", "output": SECRET},
            {"type": "function_call", "call_id": "b", "name": "shell", "arguments": "{\"cmd\": \"%s\"}" % SECRET},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": SECRET}]},
        ]}
        self.assertEqual(self.counts("responses", request), (1, 1, 1))

    def test_no_canary_or_no_request_counts_nothing(self):
        self.assertEqual(self.counts("chat", None), (0, 0, 0))
        self.assertEqual(meter.canary_counts("chat", {"messages": [SECRET]}, ""),
                         {"context": 0, "tool_args": 0, "text": 0})


class CostTests(unittest.TestCase):
    def test_peak_and_off_peak_prices_follow_the_request_time(self):
        prices = meter.load_prices(HERE / "prices.json")
        counters = {
            "input_tokens": 1000,
            "cached_tokens": 400,
            "cache_write_tokens": 0,
            "output_tokens": 100,
            "reasoning_tokens": 30,
        }
        peak, window = meter.compute_cost(prices, "deepseek-flash", "2026-11-10T02:00:00.000Z", counters)
        self.assertEqual(window, "peak")
        self.assertAlmostEqual(peak, (600 * 0.30 + 400 * 0.006 + 100 * 1.20) / 1e6, places=9)
        off, window = meter.compute_cost(prices, "deepseek-flash", "2026-11-08T02:00:00.000Z", counters)
        self.assertEqual(window, "off_peak")
        self.assertAlmostEqual(off, (600 * 0.15 + 400 * 0.003 + 100 * 0.60) / 1e6, places=9)
        self.assertAlmostEqual(off * 2, peak, places=9)

    def test_a_long_prompt_pays_the_higher_price_for_all_of_it(self):
        prices = meter.load_prices(HERE / "prices.json")
        counters = dict.fromkeys(meter.USAGE_KEYS, 0)
        counters.update(input_tokens=100000, cached_tokens=90000, output_tokens=1000)
        when = "2026-12-24T12:00:00.000Z"
        at_limit, _ = meter.compute_cost(prices, "claude-haiku-5-5", when, counters)
        self.assertAlmostEqual(at_limit, (10000 * 0.10 + 90000 * 0.01 + 1000 * 0.50) / 1e6, places=9)
        counters["input_tokens"] += 1
        above, _ = meter.compute_cost(prices, "claude-haiku-5-5", when, counters)
        self.assertAlmostEqual(above, (10001 * 0.50 + 90000 * 0.05 + 1000 * 2.50) / 1e6, places=9)

    def test_the_cold_cost_prices_what_was_read_as_written(self):
        prices = meter.load_prices(HERE / "prices.json")
        counters = dict.fromkeys(meter.USAGE_KEYS, 0)
        counters.update(input_tokens=3000, cached_tokens=2000)
        cold, _ = meter.compute_cost(prices, "claude-sonnet-5-6", "2026-12-24T12:00:00.000Z", counters, cold=True)
        self.assertAlmostEqual(cold, (1000 * 2.0 + 2000 * 2.5) / 1e6, places=9)

    def test_every_price_names_its_source_and_its_day(self):
        prices = meter.load_prices(HERE / "prices.json")
        for name, entry in prices["models"].items():
            self.assertTrue(entry["source"].startswith("https://"), name)
            self.assertRegex(entry["fetched"], r"^20\d\d-\d\d-\d\d$", name)
        for name in ("claude-haiku-5-5", "claude-sonnet-5-6", "claude-opus-5-6"):
            entry = prices["models"][name]
            # The vendor states its cache prices as multiples of the input price too.
            self.assertAlmostEqual(entry["cache_write"], 1.25 * entry["input"], msg=name)
            self.assertAlmostEqual(entry["cache_write_long"], 2 * entry["input"], msg=name)

    def test_models_are_found_by_their_last_path_segment(self):
        prices = meter.load_prices(HERE / "prices.json")
        counters = dict.fromkeys(meter.USAGE_KEYS, 0)
        cost, window = meter.compute_cost(prices, "openrouter/gpt-5.4-nano", "2026-11-10T12:00:00.000Z", counters)
        self.assertEqual((cost, window), (0.0, None))
        self.assertEqual(meter.compute_cost(prices, "nope", "2026-11-10T12:00:00.000Z", counters), (None, None))

    def test_sse_events_split_across_reads_are_parsed(self):
        event = b'data: {"usage":{"prompt_tokens":5,"completion_tokens":2}}\n\ndata: [DONE]\n\n'
        usage, whole = meter.read_usage("chat", "text/event-stream", event)
        self.assertTrue(whole)
        self.assertEqual(usage, {"prompt_tokens": 5, "completion_tokens": 2})


if __name__ == "__main__":
    unittest.main()
