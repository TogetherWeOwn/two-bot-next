from contextlib import redirect_stderr, redirect_stdout
import gzip
from http.server import BaseHTTPRequestHandler, HTTPServer
import io
import json
from pathlib import Path
import sys
import threading
import unittest
from unittest.mock import patch
import warnings

sys.path.insert(0, str(Path(__file__).resolve().parent))
import production_metrics_readback as readback

TOKEN = "synthetic-scrape-token-0123456789abcdef"
REVISION = "a" * 40
READY = json.dumps({"build_revision": REVISION, "build_id": "12-1"}).encode()
DEFAULT = b"""# TYPE two_bot_build_info gauge
two_bot_build_info{deploy_id="2026.12.24.1+aaaaaaa"} 1
# HELP two_bot_automod_decisions_total Decisions by outcome.
# TYPE two_bot_gateway_events_total counter
two_bot_gateway_events_total{event="READY"} 1
two_bot_gateway_latency_seconds NaN
two_bot_handler_duration_seconds_bucket{le="+Inf"} 4
# TYPE two_bot_event_store_consumer_lag_seconds gauge
two_bot_event_store_consumer_lag_seconds 0.5
"""
EVENT_STORE = b"""# TYPE two_bot_event_store_capture_enabled gauge
two_bot_event_store_capture_enabled 1
# TYPE two_bot_event_store_table_bytes gauge
two_bot_event_store_table_bytes 8192
# TYPE two_bot_event_store_rows_estimate gauge
two_bot_event_store_rows_estimate{kind="other"} 0
"""
DEFAULT_PATH, EVENT_STORE_PATH = "/ops/metrics", "/ops/metrics?view=event-store"


class Production(HTTPServer):
    def __init__(self, routes):
        super().__init__(("127.0.0.1", 0), Handler)
        self.routes = {"/readyz": [(200, READY)], DEFAULT_PATH: [(200, DEFAULT)], EVENT_STORE_PATH: [(200, EVENT_STORE)], **routes}
        self.received = []


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.received.append((self.path, self.headers.get("Authorization")))
        answers = self.server.routes.get(self.path, [(404, b"not found")])
        status, body, *declared = answers.pop(0) if len(answers) > 1 else answers[0]
        length = declared[0] if declared else len(body)
        self.send_response(status)
        if status == 302:
            self.send_header("Location", "/elsewhere")
        if length is not None:
            self.send_header("Content-Length", str(length))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


def run(routes=None, token=TOKEN):
    server = Production(routes or {})
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01})
    thread.start()
    printed = io.StringIO()
    try:
        with patch.object(readback, "PRODUCTION_URL", f"http://127.0.0.1:{server.server_port}"), \
                redirect_stdout(printed), redirect_stderr(printed), warnings.catch_warnings():
            warnings.simplefilter("always")
            code = readback.main({"PRODUCTION_METRICS_SCRAPE_TOKEN": token})
    finally:
        server.shutdown()
        thread.join()
        server.server_close()
    return code, printed.getvalue(), server.received


class ReadbackTests(unittest.TestCase):
    def verdicts(self, routes):
        code, printed, _ = run(routes)
        self.assertNotIn(TOKEN, printed)
        self.assertNotIn("two_bot_", printed)
        return code, [line.partition(" view=")[2] for line in printed.splitlines()]

    def test_two_readable_views_pass_with_time_and_revision_and_only_they_get_the_token(self):
        code, printed, received = run()
        self.assertEqual(code, 0, printed)
        for line, view in zip(printed.splitlines(), ("default", "event-store"), strict=True):
            self.assertRegex(line, rf"^\d{{4}}-\d\d-\d\dT\d\d:\d\d:\d\dZ revision={REVISION} build=12-1 view={view} PASS$")
        self.assertEqual(received, [("/readyz", None), (DEFAULT_PATH, f"Bearer {TOKEN}"),
                                    (EVENT_STORE_PATH, f"Bearer {TOKEN}"), ("/readyz", None)])

    def test_an_unreadable_page_fails_only_its_own_view(self):
        packed = gzip.compress(EVENT_STORE)
        for page, word in (
                (packed, "not_utf8"),
                (packed.decode("utf-8", "replace").encode(), "replacement_character"),
                (EVENT_STORE + b"<html>\n", "malformed_line"),
                (EVENT_STORE + b"two_bot_x one\n", "malformed_line"),
                (EVENT_STORE.replace(b"table_bytes gauge", b"table_bytes counter"), "expected_type_missing"),
                (EVENT_STORE.replace(b"table_bytes 8192", b"table_bytes NaN"), "expected_sample_missing"),
                (b"", "expected_type_missing"),
                (EVENT_STORE + b"\n" * readback.METRICS_BODY_BYTES, "body_over_cap")):
            with self.subTest(word, page=page[:40]):
                self.assertEqual(self.verdicts({EVENT_STORE_PATH: [(200, page)]}),
                                 (1, ["default PASS", f"event-store FAIL ({word})"]))

    def test_a_page_cut_after_the_required_samples_fails_when_its_length_was_declared(self):
        for path, page, expected in (
                (DEFAULT_PATH, DEFAULT, ["default FAIL (incomplete_body)", "event-store PASS"]),
                (EVENT_STORE_PATH, EVENT_STORE, ["default PASS", "event-store FAIL (incomplete_body)"])):
            whole = page + b"two_bot_event_store_index_bytes 4096\n"
            with self.subTest(path):
                self.assertEqual(self.verdicts({path: [(200, page, len(whole))]}), (1, expected))
                self.assertEqual(self.verdicts({path: [(200, whole)]}), (0, ["default PASS", "event-store PASS"]))
                self.assertEqual(self.verdicts({path: [(200, page, None)]}), (0, ["default PASS", "event-store PASS"]))

    def test_a_view_that_serves_the_other_page_fails(self):
        self.assertEqual(self.verdicts({EVENT_STORE_PATH: [(200, DEFAULT)]}),
                         (1, ["default PASS", "event-store FAIL (expected_type_missing)"]))
        self.assertEqual(self.verdicts({DEFAULT_PATH: [(200, EVENT_STORE)]}),
                         (1, ["default FAIL (expected_type_missing)", "event-store PASS"]))

    def test_an_error_or_redirect_fails_and_is_never_followed(self):
        for status, word in ((401, "http_401"), (504, "http_504"), (204, "http_204"), (302, "redirect_refused")):
            with self.subTest(status):
                code, printed, received = run({DEFAULT_PATH: [(status, b"")]})
                self.assertEqual((code, [line.partition(" view=")[2] for line in printed.splitlines()]),
                                 (1, [f"default FAIL ({word})", "event-store PASS"]))
                self.assertNotIn("/elsewhere", [path for path, _ in received])

    def test_a_deploy_during_the_read_fails_the_run(self):
        later = READY.replace(b"12-1", b"13-1")
        code, printed, _ = run({"/readyz": [(200, READY), (200, later)]})
        self.assertEqual((code, printed.splitlines()[-1]), (1, "production metrics readback: refused (build_changed_during_read)"))

    def test_the_token_is_not_sent_without_a_build_identity_or_when_malformed(self):
        for word, case in (("build_identity_unreadable", {"routes": {"/readyz": [(200, b"{}")]}}),
                           ("http_503", {"routes": {"/readyz": [(503, READY)]}}),
                           ("token_missing_or_malformed", {"token": ""}),
                           ("token_missing_or_malformed", {"token": "short"}),
                           ("token_missing_or_malformed", {"token": TOKEN + "\nX-Other: 1"})):
            with self.subTest(word, case=case):
                code, printed, received = run(**case)
                self.assertEqual((code, printed), (1, f"production metrics readback: refused ({word})\n"))
                self.assertEqual([sent for _, sent in received if sent], [])


if __name__ == "__main__":
    unittest.main()
