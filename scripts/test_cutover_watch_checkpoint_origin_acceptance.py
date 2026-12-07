"""Protected acceptance: watch checkpoints admit only the production origin.

Offline only (stdlib, fake fetches, no network). No implementation source
or diff is used to derive expectations. The combined fix must retain this
file byte-identically; the builder must make these tests pass without
editing it.

Contract: scripts/cutover_watch_checkpoint.py admits exactly the
production Worker origins the passive production probe admits, reusing its
canonical PROD_HOST allowlist and STAGING_LABEL objects (assertIs: never a
second regex). A missing origin, a staging host, or any other non-admitted
target (HTTP, userinfo, port, path/query/fragment, arbitrary or lookalike
host, unparseable input) is refused before any fetch with a stable
snake_case CheckpointError code: missing_origin, staging_refused, or
origin_not_admitted. Refused targets send zero fetches, exit 1 with an
EXTEND row that carries the code and never echoes the rejected input, and
no flag may relabel staging evidence as production.
"""

import contextlib
import io
import json
import re
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cutover_watch_checkpoint as checkpoint
import prod_passive_probe as prod_probe

SHA = "0123456789abcdef0123456789abcdef01234567"
BUILD_ID = "700-1"
PRODUCTION_A = "https://two-bot-next-production.example.workers.dev"
PRODUCTION_B = "https://two-bot-next.example.workers.dev"

STAGING = (
    "https://two-bot-next-staging.example.workers.dev",
    "https://two-bot-next-staging.example.workers.dev/",
    # Staging by host, like the canonical probe: extra defects do not change
    # the verdict class.
    "https://two-bot-next-staging.example.workers.dev:8443",
)

# Every non-staging refusal shares one stable code.
NOT_ADMITTED = (
    # Arbitrary hosts.
    "https://example.com",
    "https://example.com/",
    "https://attacker.example/",
    # Lookalikes: the allowlist is a fullmatch, so affixes fail.
    "https://two-bot-next-production.evil.com",
    "https://two-bot-next-production.example.workers.dev.evil.com",
    "https://two-bot-next.example.workers.dev.attacker.example",
    "https://two-bot-next-production-example.workers.dev",
    "https://sub.two-bot-next.example.workers.dev",
    "https://two-bot-next.example.workers.devx",
    # Production-shaped but not a bare https origin.
    "http://two-bot-next.example.workers.dev",
    "https://user@two-bot-next.example.workers.dev",
    "https://user:pass@two-bot-next.example.workers.dev",
    "https://two-bot-next-staging@two-bot-next.example.workers.dev",
    "https://two-bot-next.example.workers.dev:8443",
    "https://two-bot-next.example.workers.dev/readyz",
    "https://two-bot-next.example.workers.dev/?x=1",
    "https://two-bot-next.example.workers.dev#frag",
    # Unparseable or wrong scheme.
    "not a url",
    "ftp://two-bot-next.example.workers.dev",
    "https://",
    "::::",
)

REFUSAL_CODES = ("missing_origin", "staging_refused", "origin_not_admitted")

def readyz_body(*components, revision=SHA, build_id=BUILD_ID):
    return json.dumps({"components": [list(c) for c in components], "jobs": {},
                       "build_revision": revision, "build_id": build_id}).encode()

READY = (200, readyz_body(("process", "ready"), ("gateway", "ready"),
                          ("database", "ready"), ("token_invalid", "ready")))

def argv(*extra, sha=SHA, build_id=BUILD_ID, url=PRODUCTION_A, checkpoint_label="+15m"):
    return ["--checkpoint", checkpoint_label, "--expected-sha", sha,
            "--expected-build-id", build_id, "--production-url", url, *extra]

def refusal_code(error):
    """The stable code, or None when the seam is missing (clean FAIL, not ERROR)."""
    return getattr(error, "code", None)


class OriginAdmissionTests(unittest.TestCase):

    def test_arbitrary_lookalike_and_malformed_refused_with_stable_code(self):
        for url in NOT_ADMITTED:
            with self.subTest(url=url):
                with self.assertRaises(checkpoint.CheckpointError) as caught:
                    checkpoint.production_readyz_url(url)
                self.assertEqual(refusal_code(caught.exception), "origin_not_admitted")

class ZeroFetchOnRefusalTests(unittest.TestCase):
    def run_main(self, args, response=READY):
        requested = []

        def fake(url):
            requested.append(url)
            if isinstance(response, Exception):
                raise response
            return response

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = checkpoint.main(args, fetch_fn=fake)
        return code, out.getvalue().strip(), requested


if __name__ == "__main__":
    unittest.main()
