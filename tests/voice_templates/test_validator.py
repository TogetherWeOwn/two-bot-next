"""Negative fixture controls. No renderer, network, DB, or third-party packages."""

import copy
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import validate

class CorpusTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.corpus = validate.load(validate.HERE / "corpus.json")
        cls.coverage = validate.load(validate.HERE / "coverage.json")
        cls.spec = (validate.ROOT / "docs/voice-rooms.md").read_bytes()

    def assert_bad(self, mutate, message):
        corpus, coverage = copy.deepcopy(self.corpus), copy.deepcopy(self.coverage)
        mutate(corpus, coverage)
        with self.assertRaisesRegex(validate.FixtureError, message):
            validate.validate(corpus, coverage, self.spec)

    def test_malformed_schema(self):
        mutations = [
            (lambda c, _: c.update(version=True), "corpus version"),
            (lambda c, _: c.update(unknown=True), "unknown fields"),
            (lambda c, _: c["cases"][0].pop("expected"), "missing fields"),
            (lambda c, _: c["cases"][0].update(context="missing"), "missing context"),
            (lambda c, _: c["cases"][0].update(input=42), "expected string"),
            (lambda c, _: c["cases"][0]["expected"].update(kind=[]), "unknown expected kind"),
            (lambda c, _: c["contexts"]["solo"].update(limit=True), "integer outside range"),
            (lambda c, _: c["contexts"]["solo"].update(limit=100), "integer outside range"),
            (lambda c, _: c["contexts"]["solo"].update(seed=""), "expected string"),
            (lambda c, _: c["contexts"]["solo"]["clock"].update(hour=24), "integer outside range"),
            (lambda c, _: c["contexts"]["solo"]["clock"].update(month="Sept"), "English civil clock"),
            (lambda c, _: c["contexts"]["solo"].update(owner_id="absent"), "owner absent"),
            (lambda c, _: c["contexts"]["solo"]["members"].append(c["contexts"]["solo"]["members"][0]), "duplicate member"),
            (lambda c, _: c["contexts"]["party-4"]["members"][0]["party"].update(maximum=1), "integer outside range"),
            (lambda c, _: c["cases"][0]["expected"].update(output=""), "expected string"),
            (lambda c, _: c["cases"][0]["expected"].update(output="x" * 101), "exceeds 100"),
            (lambda c, _: c["cases"][0]["expected"].update(output=" untrimmed "), "untrimmed"),
            (lambda c, _: c["cases"][1].update(id=c["cases"][0]["id"]), "duplicate case"),
            (lambda c, _: c["cases"][0]["covers"].append("token:@@missing@@"), "unknown coverage"),
        ]
        for mutate, message in mutations:
            with self.subTest(message=message):
                self.assert_bad(mutate, message)

    def validate_added_case(self, template, expected, covers):
        corpus, coverage = copy.deepcopy(self.corpus), copy.deepcopy(self.coverage)
        corpus["contexts"]["regression-control"] = copy.deepcopy(corpus["contexts"]["solo"])
        corpus["contexts"]["regression-control"]["seed"] = "regression-control"
        case = {"id": "regression-control", "input": template, "context": "regression-control",
                "expected": expected, "covers": covers}
        corpus["cases"].append(case)
        for feature in coverage["features"]:
            if feature["id"] in covers:
                feature["case_ids"].append(case["id"])
        return validate.validate(corpus, coverage, self.spec)

    def test_strict_json(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "invalid.json"
            for raw in ['{"version":1,"version":2}', '{"x":NaN}', '{"x":Infinity}', '{broken']:
                path.write_text(raw)
                with self.subTest(raw=raw), self.assertRaises(ValueError):
                    validate.load(path)

if __name__ == "__main__":
    unittest.main()
