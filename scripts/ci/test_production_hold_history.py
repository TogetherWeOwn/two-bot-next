"""Transport tests extracted from production hold reporter PR #2023."""

import importlib
import io
import os
import sys
import unittest
import urllib.parse
from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timezone
from email.message import Message
from pathlib import Path
from unittest import mock
from urllib.request import HTTPRedirectHandler, HTTPSHandler
from urllib.response import addinfourl

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))

import incident_issue
import production_hold_history as hold
import production_hold_receipts as receipts
import production_hold_timing as timing

REPO = "TogetherWeOwn/two-bot-next"
ENV = {"GITHUB_TOKEN": "fixture-token", "GITHUB_REPOSITORY": REPO}

def paged(rows, key=None):
    def serve(query):
        size, page = int(query["per_page"]), int(query["page"])
        chunk = rows[(page - 1) * size:page * size]
        return {key: chunk} if key else chunk
    return serve

class FakeGitHub:
    def __init__(self):
        self.routes = {}

    def request(self, method, path, token, body=None):
        assert method == "GET" and token == ENV["GITHUB_TOKEN"] and body is None
        url = urllib.parse.urlsplit(path)
        prefix = f"/repos/{REPO}/"
        assert url.path.startswith(prefix)
        query = dict(urllib.parse.parse_qsl(url.query))
        return self.routes[url.path[len(prefix):]](query)

def history(gh):
    return hold.History(ENV)

class EvidenceBoundTests(unittest.TestCase):
    def run_history(self, gh):
        with mock.patch.object(incident_issue, "_request", gh.request):
            return list(history(gh).pages("deployments", environment="production"))

    def test_malformed_pages_are_rejected(self):
        for payload in (None, {"deployments": []}, "text", [1], [[]], [None]):
            gh = FakeGitHub()
            gh.routes["deployments"] = lambda query, value=payload: value
            with self.subTest(payload=payload), self.assertRaises(incident_issue.IncidentError):
                self.run_history(gh)

    def test_pagination_walks_multiple_pages(self):
        gh = FakeGitHub()
        rows = [{"n": i} for i in range(hold.PAGE_SIZE * 2 + 5)]
        gh.routes["deployments"] = paged(rows)
        self.assertEqual(self.run_history(gh), rows)

class ReaderContractTests(unittest.TestCase):

    def test_shared_transport_bounds_and_duplicate_json(self):
        reader = hold.History(ENV)
        for raw, message in ((b'{"x":1,"x":2}', "not valid JSON"),
                             (b"x" * (incident_issue.MAX_RESPONSE_BYTES + 1), "size cap")):
            with self.subTest(message=message), \
                    mock.patch.object(incident_issue.urllib.request, "build_opener") as build:
                build.return_value.open.return_value = io.BytesIO(raw)
                with self.assertRaisesRegex(incident_issue.IncidentError, message):
                    reader.get("x")
                args, kwargs = build.return_value.open.call_args
                self.assertEqual(args[0].get_method(), "GET")
                self.assertEqual(kwargs["timeout"], 10)
                [handler] = [h for h in build.call_args.args if isinstance(h, HTTPRedirectHandler)]
                self.assertIsNone(handler.redirect_request(args[0], None, 302, "", {}, "https://other.example/"))

    def test_shared_transport_refuses_redirect(self):
        reader = hold.History(ENV)
        headers = Message()
        headers["Location"] = "https://other.example/"
        response = addinfourl(io.BytesIO(b"fixture"), headers, incident_issue.API, 302)
        response.msg = "redirect"
        with (mock.patch("socket.create_connection", side_effect=AssertionError("unexpected socket")),
              mock.patch.object(HTTPSHandler, "https_open", return_value=response) as send):
            with self.assertRaisesRegex(incident_issue.IncidentError, "refused redirect"):
                reader.get("x")
            send.assert_called_once()
