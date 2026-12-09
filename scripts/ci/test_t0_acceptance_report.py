"""Offline CLI fixtures for the optional operator handoff report."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parents[1]
SHA = "a" * 40
WINDOW = {
    "environment": "staging", "build_revision": SHA,
    "build_id": "900-1", "deploy_id": "2026.11.25.1+aaaaaaa",
    "image_digest": "sha256:" + "b" * 64,
    "worker_version": "11111111-1111-4111-8111-111111111111",
    "application_id": "22222222-2222-4222-8222-222222222222",
    "start": "2026-11-25T02:00:00Z", "end": "2026-11-25T02:05:00Z",
}
PRODUCTION = dict(WINDOW, environment="production")
WATCH_HEADER = b"utc\tsignal\tobservation\tdisposition\n"
WATCH_HELP = b"2026-11-25T02:01:00Z\thelp\tbranding-readbacks-and-deletions\tpass\n"
WATCH_EMPTY = b"2026-11-25T02:02:00Z\tnaming\tempty-room-rename\tpass\n"
WATCH_RETURN = b"2026-11-25T02:03:00.125+00:00\tnaming\toccupied-room-return\tpass\n"
HELP = {"schema": "help_embed_smoke.v3", "verdict": "PASS", "rows": [
    {"name": name, "result": "pass", "actual": "read-back branding, text and fields match; message deleted",
     "message_id": str(1000000000000000000 + i), "duration_ms": 10}
    for i, name in enumerate(("help", "help_topic", "help_warn", "help_error", "announcement", "echo",
                              "rsvp_ok", "rsvp_error", "voice_ok", "voice_warn", "voice_error"))
]}
NAMING = {"transport": "offline-naming-observations", "result": "pass", "checks": [
    {"check": name, "verdict": "pass"} for name in ("empty-room-rename", "occupied-room-return")
]}
GATEWAY = {"verdict": "observed", "build_sha": SHA, "signals": {
    "ready": 1, "gateway_resumed": 0, "shard_closed": 2,
    "gateway_reconnect_failed": 1, "identify_planned": 1, "resume_planned": 0}}
WINDOWED_GATEWAY = dict(GATEWAY, schema="passive_gateway_summary.v1",
                        window={key: WINDOW[key].replace("Z", ".000Z") for key in ("start", "end")})

def watch_rows(signal, *observations):
    return {"schema": "production_watch.v2", "signal": signal, "window": PRODUCTION, "rows": [
        {"utc": f"2026-11-25T02:0{index}:00Z", "observation": check, "disposition": disposition}
        for index, (check, disposition) in enumerate(observations, start=1)
    ]}

class T0AcceptanceReportTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.paths = {}

    def save(self, kind, source, window=WINDOW):
        path = self.root / f"{kind}.json"
        path.write_bytes(json.dumps(source).encode() if isinstance(source, dict) else source)
        self.paths[kind] = path
        return {"window": window, "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}

    def invoke(self, script, *args, stdin=None):
        result = subprocess.run([sys.executable, "-B", str(SCRIPTS / script), *args], input=stdin,
                                capture_output=True, check=True, timeout=10)
        self.assertEqual(result.stderr, b"")
        return result.stdout

    def run_report(self, bindings, expected=WINDOW):
        handoff = self.root / "handoff.json"
        handoff.write_text(json.dumps({"expected": expected, "observations": bindings}), encoding="utf-8")
        args = ["--handoff", str(handoff)]
        for kind, path in self.paths.items():
            args.extend((f"--{kind}-report", str(path)))
        raw = self.invoke("t0_acceptance_report.py", *args)
        self.assertNotIn(b"1000000000000000000", raw)
        return json.loads(raw)["observations"]

    def assemble_watch(self, signal, rows, window=PRODUCTION):
        source = self.root / "watch.tsv"
        source.write_bytes(WATCH_HEADER + rows)
        window_path = self.root / "window.json"
        window_path.write_bytes(json.dumps(window).encode() if isinstance(window, dict) else window)
        return subprocess.run(
            [sys.executable, "-B", str(SCRIPTS / "assemble_production_watch.py"),
             "--signal", signal, "--rows", str(source), "--window", str(window_path)],
            capture_output=True, timeout=10,
        )

    def test_watch_assembly_refuses_late_incomplete_or_unapproved_input_without_echo(self):
        late = WATCH_RETURN.replace(b"02:03:00.125+00:00", b"02:05:00.000000001Z")
        sentinel = b"synthetic private value"
        duplicate_key = b'{"environment":"' + sentinel + b'",' + json.dumps(PRODUCTION).encode()[1:]
        for index, (signal, source, window) in enumerate((
            ("naming", WATCH_EMPTY + late, PRODUCTION),
            ("naming", WATCH_EMPTY, PRODUCTION),
            ("naming", WATCH_EMPTY + WATCH_EMPTY, PRODUCTION),
            ("naming", WATCH_EMPTY + WATCH_HELP, PRODUCTION),
            ("naming", WATCH_EMPTY.replace(b"02:02:00", b"02:04:00") + WATCH_RETURN, PRODUCTION),
            ("help", WATCH_HELP.replace(b"pass", b"pass\t" + sentinel), PRODUCTION),
            ("help", WATCH_HELP.replace(b"pass", sentinel), PRODUCTION),
            ("help", WATCH_HELP.replace(b"pass", b" pass"), PRODUCTION),
            ("help", WATCH_HELP.replace(b"pass", b"\xff"), PRODUCTION),
            ("help", WATCH_HELP + b"0" * 65536, PRODUCTION),
            ("help", WATCH_HELP, WINDOW),
            ("help", WATCH_HELP, dict(PRODUCTION, end=None)),
            ("help", WATCH_HELP, dict(PRODUCTION, note=sentinel.decode())),
            ("help", WATCH_HELP, duplicate_key),
            (sentinel.decode(), WATCH_HELP, PRODUCTION),
        )):
            with self.subTest(case=index):
                refused = self.assemble_watch(signal, source, window)
                self.assertEqual((refused.returncode, refused.stdout), (2, b""))
                self.assertEqual(refused.stderr, b"production watch refused: missing or invalid rows or serving window\n")

    def test_staging_and_fixture_reports_cannot_cover_production(self):
        expected = dict(WINDOW, environment="production")
        bindings = {"help": self.save("help", HELP, expected), "naming": self.save("naming", NAMING, expected)}
        rows = self.run_report(bindings, expected)
        self.assertTrue(all(rows[kind]["status"] == "unverified" for kind in bindings))
