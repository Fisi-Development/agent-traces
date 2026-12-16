import importlib.util
import os
from pathlib import Path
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
