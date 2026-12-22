"""Synthetic, frozen store layouts. Never copies or opens a user's stores."""
import json
import os
import sqlite3
from pathlib import Path

NOW = "2026-09-26T12:00:00Z"
TS = "2026-09-25T10:00:00Z"
EPOCH = 1790330400
IDS = {"claude": "aaaaaaaa-1111-4111-8111-111111111111",
       "codex": "bbbbbbbb-2222-4222-8222-222222222222",
       "t3": "thread-fixture-333333", "opencode": "ses_fixture444444",
       "grok": "grok-fixture-555555",
       "antigravity": "cccccccc-6666-4666-8666-666666666666",
       "hermes": "hermes-fixture-777777"}


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, ensure_ascii=False), encoding="utf-8")


def jsonl(path, records):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("\n".join(json.dumps(r, ensure_ascii=False) for r in records) + "\n", encoding="utf-8")
    os.utime(path, (EPOCH, EPOCH))


def database(path, schema):
    path.parent.mkdir(parents=True, exist_ok=True)
    con = sqlite3.connect(path)
    con.execute("pragma journal_mode=WAL")  # Fixture creation only.
    con.executescript(schema)
    return con


def opencode_schema():
    path = Path(__file__).with_name("opencode_schema.sql")
    if not path.is_file():
        raise FileNotFoundError("build the OpenCode store from tests/fixtures/opencode_schema.sql")
    return path.read_text(encoding="utf-8")


def opencode_message(con, message_id, session_id, seq, kind, data, time_created):
    con.execute(
        "insert into session_message(id,session_id,seq,type,data,time_created) values (?,?,?,?,?,?)",
        (message_id, session_id, seq, kind, json.dumps(data), time_created),
    )


def opencode_part(con, message_id, session_id, ordinal, data, time_created, time_updated):
    con.execute(
        "insert into session_part(message_id,session_id,ordinal,data,time_created,time_updated) values (?,?,?,?,?,?)",
        (message_id, session_id, ordinal, json.dumps(data), time_created, time_updated),
    )


def create(home):
    home = Path(home)
    cwd = str(home / "project")
    Path(cwd).mkdir(parents=True, exist_ok=True)
    prompt = "Repair mailbox routing for café FIX-42"
    claude = home / ".claude/projects/fixture" / (IDS["claude"] + ".jsonl")
    jsonl(claude, [
        {"type": "user", "cwd": cwd, "gitBranch": "fixture", "timestamp": TS,
         "message": {"content": prompt}},
        {"type": "assistant", "timestamp": TS, "message": {"model": "fixture-model", "content": [
            {"type": "text", "text": "I will repair mailbox routing."},
            {"type": "tool_use", "id": "call1", "name": "Write", "input": {"file_path": str(home / "project/router.py"), "content": "fixed"}}]}},
        {"type": "user", "timestamp": TS, "message": {"content": [{"type": "tool_result", "tool_use_id": "call1", "content": "permission denied", "is_error": True}]}},
        {"type": "user", "timestamp": TS, "message": {"content": "Still broken, fix mailbox routing"}},
        {"type": "custom-title", "customTitle": "Mailbox routing", "timestamp": TS},
    ])
    # Bad lines and partial trailing writes must not discard earlier events.
    with claude.open("a", encoding="utf-8") as stream:
        stream.write('not json\n{"partial":')
    os.utime(claude, (EPOCH, EPOCH))
    rollout = home / ".codex/sessions/2026/09/25" / ("rollout-fixture-" + IDS["codex"] + ".jsonl")
    jsonl(rollout, [
        {"type": "session_meta", "timestamp": TS, "payload": {"id": IDS["codex"], "cwd": cwd, "timestamp": TS}},
        {"type": "response_item", "timestamp": TS, "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": prompt}]}},
        {"type": "response_item", "timestamp": TS, "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Mailbox fixed."}]}},
    ])
    con = database(home / ".codex/state_5.sqlite", """
        create table threads(id text primary key, cwd text, rollout_path text, created_at integer,
        updated_at integer, source text, git_branch text, name text, first_user_message text, model text,
        archived integer, originator text, agent_nickname text, agent_role text, thread_source text);
        create table thread_spawn_edges(parent_thread_id text, child_thread_id text);
    """)
    con.execute("insert into threads values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", (IDS["codex"], cwd, str(rollout), EPOCH, EPOCH + 1, "cli", "fixture", "Codex mailbox", prompt, "fixture-model", 0, "cli", None, None, "user"))
    con.commit(); con.close()
    con = database(home / ".t3/userdata/state.sqlite", """
        create table projection_projects(project_id text, workspace_root text, title text);
        create table projection_threads(thread_id text, title text, branch text, worktree_path text,
          created_at text, updated_at text, latest_user_message_at text, model_selection_json text,
          archived_at text, deleted_at text, project_id text);
        create table provider_session_runtime(thread_id text, provider_name text, provider_instance_id text, resume_cursor_json text, status text);
        create table projection_thread_messages(thread_id text, role text, text text, created_at text);
        create table projection_thread_activities(thread_id text, kind text, summary text, payload_json text, created_at text);
    """)
    con.execute("insert into projection_projects values (?,?,?)", ("project", cwd, "Fixture"))
    con.execute("insert into projection_threads values (?,?,?,?,?,?,?,?,?,?,?)", (IDS["t3"], "T3 mailbox", "fixture", cwd, TS, TS, TS, '{"model":"fixture-model"}', None, None, "project"))
    # Runtime insertion order deliberately differs from thread order. Filtering
    # in SQL follows the runtime status index, unlike filtering a full join later.
    con.execute("create index runtime_status on provider_session_runtime(status)")
    con.execute("insert into projection_threads values (?,?,?,?,?,?,?,?,?,?,?)", ("thread-second-fixture", "Home session", "fixture", str(home), TS, TS, TS, '{"model":"fixture-model"}', None, None, "project"))
    con.execute("insert into provider_session_runtime values (?,?,?,?,?)", ("thread-second-fixture", "codex", "codex", json.dumps({"threadId": IDS["codex"]}), "running"))
    con.execute("insert into provider_session_runtime values (?,?,?,?,?)", (IDS["t3"], "codex", "codex", json.dumps({"threadId": IDS["codex"]}), "running"))
    con.execute("insert into projection_thread_messages values (?,?,?,?)", (IDS["t3"], "user", prompt, TS))
    con.commit(); con.close()
    con = database(home / ".local/share/opencode/opencode.db", opencode_schema())
    con.execute("insert into session_v2 values (?,?,?,?,?,?,?,?,?)", (IDS["opencode"], None, cwd, "OpenCode mailbox", '{"id":"fixture-model"}', "build", EPOCH * 1000, (EPOCH + 2) * 1000 + 172, None))
    opencode_message(con, "msg_fixture_user", IDS["opencode"], 1, "user", {"text": prompt}, EPOCH * 1000 + 435)
    opencode_message(con, "msg_fixture_assistant", IDS["opencode"], 2, "assistant", {"model": {"id": "fixture-model"}, "content": []}, EPOCH * 1000 + 1000)
    opencode_part(con, "msg_fixture_assistant", IDS["opencode"], 0, {"type": "text", "text": "Assistant reply from session_part."}, EPOCH * 1000 + 1000, EPOCH * 1000 + 1000)
    con.commit(); con.close()
    grok = home / ".grok/sessions/fixture" / IDS["grok"]
    write_json(grok / "summary.json", {"info": {"cwd": cwd}, "generated_title": "Grok mailbox", "created_at": TS, "last_active_at": "2026-09-25T10:00:03Z", "current_model_id": "fixture-model"})
    jsonl(grok / "chat_history.jsonl", [{"type": "user", "prompt_index": 0, "timestamp": TS, "content": "<runtime_info>ignored</runtime_info><user_query>" + prompt + "</user_query>"}])
    antigravity = home / ".gemini/antigravity-cli"
    ag_logs = antigravity / "brain" / IDS["antigravity"] / ".system_generated/logs"
    con = database(antigravity / "conversation_summaries.db", """
        create table conversation_summaries(conversation_id text primary key, title text, preview text,
          workspace_uris text, last_modified_time text, parent_conversation_id text, status text);
    """)
    con.execute("insert into conversation_summaries values (?,?,?,?,?,?,?)", (
        IDS["antigravity"], "Antigravity mailbox", "", json.dumps(["file://" + cwd]),
        "2026-09-25T10:00:04Z", "", "DONE"))
    con.commit(); con.close()
    jsonl(ag_logs / "transcript.jsonl", [
        {"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "created_at": TS,
         "content": "<USER_REQUEST>\n" + prompt + "\n</USER_REQUEST>"},
        {"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "created_at": "2026-09-25T10:00:04Z",
         "model": "fixture-model", "content": "Mailbox fixed."},
    ])
    con = database(home / ".hermes/state.db", """
        create table sessions(id text primary key, started_at real, title text, parent_session_id text,
          origin_json text, input_tokens integer, output_tokens integer, time_updated real,
          git_repo_root text, cwd text, model text, archived integer, git_branch text);
        create table messages(id integer primary key, session_id text, role text, timestamp real,
          content text, tool_calls text, tool_call_id text, tool_name text, is_error integer);
    """)
    con.execute("insert into sessions values (?,?,?,?,?,?,?,?,?,?,?,?,?)", (
        IDS["hermes"], EPOCH, "Hermes mailbox", None, None, 0, 0, EPOCH + 5,
        cwd, cwd, "fixture-model", 0, "fixture"))
    con.execute("insert into messages values (?,?,?,?,?,?,?,?,?)", (
        1, IDS["hermes"], "user", EPOCH + 1, prompt, None, None, None, 0))
    con.execute("insert into messages values (?,?,?,?,?,?,?,?,?)", (
        2, IDS["hermes"], "assistant", EPOCH + 4, "Mailbox fixed.", None, None, None, 0))
    con.commit(); con.close()
    # Nothing the fixture writes keeps the time of the run.
    for path in home.rglob("*"):
        if path.is_file():
            os.utime(path, (EPOCH, EPOCH))
    return IDS.copy()
