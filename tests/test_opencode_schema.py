import importlib.util
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCHEMA = ROOT / "tests/fixtures/opencode_schema.sql"
RULE = "build the OpenCode store from tests/fixtures/opencode_schema.sql"


def load_corpus():
    spec = importlib.util.spec_from_file_location("corpus", ROOT / "tests/fixtures/corpus.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class OpenCodeSchemaTests(unittest.TestCase):
    def test_corpus_uses_shared_schema_and_assistant_part(self):
        self.assertTrue(SCHEMA.is_file(), RULE)
        with tempfile.TemporaryDirectory() as temp:
            corpus = load_corpus()
            ids = corpus.create(Path(temp))
            con = sqlite3.connect(Path(temp) / ".local/share/opencode/opencode.db")
            try:
                message_columns = [row[1] for row in con.execute("pragma table_info(session_message)")]
                part_columns = [row[1] for row in con.execute("pragma table_info(session_part)")]
                self.assertEqual(
                    message_columns,
                    ["id", "session_id", "seq", "type", "data", "time_created"],
                    RULE,
                )
                self.assertEqual(
                    part_columns,
                    ["message_id", "session_id", "ordinal", "data", "time_created", "time_updated"],
                    RULE,
                )
                messages = con.execute(
                    "select id, type, seq from session_message where session_id=? order by seq",
                    (ids["opencode"],),
                ).fetchall()
                self.assertEqual(
                    messages,
                    [("msg_fixture_user", "user", 1), ("msg_fixture_assistant", "assistant", 2)],
                    RULE,
                )
                parts = con.execute(
                    "select message_id, ordinal, data from session_part where session_id=?",
                    (ids["opencode"],),
                ).fetchall()
                self.assertEqual([(row[0], row[1]) for row in parts], [("msg_fixture_assistant", 0)], RULE)
                self.assertEqual(json.loads(parts[0][2]), {"type": "text", "text": "Assistant reply from session_part."})
            finally:
                con.close()

    def test_tier1_builds_store_from_shared_schema(self):
        source = (ROOT / "tests/tier1.rs").read_text(encoding="utf-8")
        self.assertIn('include_str!("fixtures/opencode_schema.sql")', source, RULE)
        self.assertNotIn("CREATE TABLE session_message", source, RULE)
        self.assertNotIn("CREATE TABLE session_part", source, RULE)


if __name__ == "__main__":
    unittest.main()
