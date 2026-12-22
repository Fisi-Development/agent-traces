import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

import parity


class SchemaPreflightTests(unittest.TestCase):
    def test_missing_capability_stops_before_cases(self):
        with tempfile.TemporaryDirectory() as temp:
            module = Path(temp) / "jsonschema.py"
            for source, missing in (
                (None, "jsonschema"),
                ("", "jsonschema.Draft202012Validator"),
                ("from builtins import object as Draft202012Validator", "jsonschema.FormatChecker"),
            ):
                with self.subTest(missing=missing):
                    if source is not None:
                        module.write_text(source, encoding="utf-8")
                    result = subprocess.run(
                        [sys.executable, "-BS", parity.__file__, "--schema"],
                        env=dict(os.environ, PYTHONPATH=temp), capture_output=True, text=True, encoding="utf-8",
                    )
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(f"--schema requires {missing}", result.stderr)
                    self.assertIn("pip install --upgrade jsonschema", result.stderr)
                    self.assertNotIn("Traceback", result.stderr)

    @unittest.skipUnless(importlib.util.find_spec("jsonschema"), "requires optional jsonschema")
    def test_validator_uses_schema_and_format_checker(self):
        import jsonschema

        validator = parity.schema_validator()
        self.assertIsInstance(validator, jsonschema.Draft202012Validator)
        self.assertIsInstance(validator.format_checker, jsonschema.FormatChecker)
        self.assertFalse(validator.is_valid({}))


class CorpusAdapterCoverageTests(unittest.TestCase):
    def test_corpus_ids_match_registered_adapters(self):
        source = (parity.ROOT / "src/core.rs").read_text(encoding="utf-8")
        block = re.search(r"pub fn adapters\(\) -> Vec<Box<dyn StoreAdapter>> \{(.*?)\n\}", source, re.S)
        self.assertIsNotNone(block)
        adapters = sorted(re.findall(r"crate::adapters::([a-z0-9_]+)::", block.group(1)))
        ids = sorted(parity.corpus.IDS)
        missing = sorted(set(adapters) - set(ids))
        extra = sorted(set(ids) - set(adapters))
        detail = ", ".join(missing or extra or adapters)
        self.assertEqual(
            ids,
            adapters,
            "corpus.py IDS must model every core::adapters() entry: add a synthetic store for " + detail,
        )

    def test_golden_cases_cover_corpus_ids(self):
        entries = json.loads((parity.ROOT / "tests/golden/cases.json").read_text(encoding="utf-8"))
        resolved = {entry["id"].split(" ")[1] for entry in entries if entry["id"].startswith("resolve ")}
        missing = sorted(set(parity.corpus.IDS.values()) - resolved)
        self.assertEqual(
            missing,
            [],
            "golden cases.json must cover every corpus.IDS entry: run --update-golden for " + ", ".join(missing),
        )
