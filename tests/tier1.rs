//! Synthetic integration holdouts for the normalized CLI.
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

struct Fixture(TempDir);
impl Fixture {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn path(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }
    fn db(&self) -> Connection {
        Connection::open(self.path("cache/traces.sqlite")).unwrap()
    }
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-traces"));
        command
            .env("AGENT_TRACES_HOME", self.0.path())
            .env("AGENT_TRACES_CACHE", self.path("cache"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("HERMES_HOME", self.path("hermes"))
            .env("AGENT_TRACES_HOST_ID", "sample-host")
            .env_remove("AGENT_TRACES_SCOPE_CONFIG")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR");
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
    fn sync(&self) -> Value {
        serde_json::from_str(&self.ok(&["sync-db"])).unwrap()
    }
    fn source(&self, path: &str, sql: &str) -> Connection {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let con = Connection::open(path).unwrap();
        con.execute_batch(sql).unwrap();
        con
    }
    fn mcp(&self, requests: &[Value]) -> Vec<Value> {
        let mut process = self
            .command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = process.stdin.take().unwrap();
        for request in requests {
            writeln!(input, "{request}").unwrap();
        }
        drop(input);
        let out = process.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn lines(path: &Path, rows: &[Value], append: bool) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .append(append)
        .truncate(!append)
        .open(path)
        .unwrap();
    for row in rows {
        writeln!(file, "{row}").unwrap();
    }
}

const ROLLOUT: &str = ".codex/sessions/2026/12/06/rollout-2026-12-06T13-00-00-11111111-aaaa-7bbb-8ccc-111111111111.jsonl";
fn codex_records() -> Vec<Value> {
    vec![
        json!({"type":"session_meta","timestamp":"2026-12-06T21:00:00Z","payload":{"id":"sample-codex","cwd":"/work/sample","timestamp":"2026-12-06T21:00:00Z"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T21:00:01Z","payload":{"type":"function_call","name":"exec_command","call_id":"test-call","arguments":"{\"cmd\":\"echo example\"}"}}),
        json!({"type":"event_msg","timestamp":"2026-12-06T21:00:02Z","payload":{"type":"item_completed","item":{"type":"CommandExecution","call_id":"test-call","aggregated_output":"oldindexword","exit_code":3,"duration_ms":420,"status":"failed"}}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"text":"evidence"}]}}),
    ]
}

fn events(con: &Connection) -> Vec<(String, String, String, String, i64)> {
    con.prepare("SELECT event_key,role,text,ts,seq FROM events ORDER BY seq")
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}
fn matches(con: &Connection, word: &str) -> i64 {
    con.query_row(
        "SELECT count(*) FROM events_fts WHERE events_fts MATCH ?",
        [word],
        |r| r.get(0),
    )
    .unwrap()
}
fn fts_integrity(con: &Connection) {
    con.execute(
        "INSERT INTO events_fts(events_fts,rank) VALUES('integrity-check',1)",
        [],
    )
    .unwrap();
}

#[test]
fn antigravity_sync_expands_only_matching_truncated_steps() {
    let fixture = Fixture::new();
    let logs = fixture.path(".gemini/antigravity-cli/brain/sample/.system_generated/logs");
    let compact = logs.join("transcript.jsonl");
    let full = logs.join("transcript_full.jsonl");
    let prompt = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT",
        "created_at":"2026-12-06T21:00:00Z","content":"compactword","truncated_fields":["content"]});
    let reply = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL",
        "created_at":"2026-12-06T21:00:01Z","content":"otherword","truncated_fields":["content"]});
    lines(&compact, &[prompt.clone(), reply.clone()], false);
    fixture.sync();
    let con = fixture.db();
    let before = events(&con);
    assert_eq!(before.len(), 2);
    let mut expanded = prompt;
    expanded["content"] = json!("expandedword");
    expanded["truncated_fields"] = json!([]);
    let mut stale = reply;
    stale["created_at"] = json!("2026-12-05T21:00:01Z");
    stale["content"] = json!("staleword");
    lines(&full, &[expanded, stale], false);
    assert_eq!(fixture.sync()["changed"], 1);
    let after = events(&con);
    assert_eq!(after.len(), 2);
    assert_eq!(after[0].0, before[0].0);
    assert_eq!(after[0].1, "prompt");
    assert_eq!(after[0].2, "expandedword");
    assert_eq!(after[1], before[1]);
    assert_eq!(matches(&con, "compactword"), 0);
    assert_eq!(matches(&con, "expandedword"), 1);
    assert_eq!(fixture.sync()["changed"], 0);
    fs::remove_file(full).unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(events(&con), before);
}

fn skill_rows(con: &Connection) -> Vec<String> {
    con.prepare("SELECT skill_name || ':' || source FROM session_skills ORDER BY skill_name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn skill_reads_pair_antigravity_results_and_clean_quoted_paths() {
    let fixture = Fixture::new();
    let path = fixture
        .path(".gemini/antigravity-cli/brain/sample/.system_generated/logs/transcript.jsonl");
    lines(
        &path,
        &[
            json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","created_at":"2026-12-06T21:00:00Z","content":"read"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:01Z",
               "tool_calls":[{"name":"read_file","args":{"Path":"\"/path/skills/mayfly/SKILL.md\""}}]}),
            json!({"step_index":2,"type":"GENERIC","source":"MODEL","created_at":"2026-12-06T21:00:02Z","status":"DONE","content":"ok"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:03Z",
            "tool_calls":[
                {"name":"read_file","args":{"Path":"\"C:\\\\Users\\\\dev\\\\.agents\\\\skills\\\\win-skill\\\\SKILL.md\""}},
                {"name":"read_file","args":{"Path":"skills/error/SKILL.md"}},
                {"name":"run_command","args":{"CommandLine":"\"cat \\\"/path/skills/shell-skill/SKILL.md\\\"\\n\""}}
            ]}),
            json!({"step_index":4,"type":"GENERIC","source":"MODEL","created_at":"2026-12-06T21:00:04Z","status":"DONE","content":"ok"}),
            json!({"step_index":5,"type":"GENERIC","source":"MODEL","created_at":"2026-12-06T21:00:05Z","status":"ERROR","content":"failed"}),
            json!({"step_index":6,"type":"GENERIC","source":"MODEL","created_at":"2026-12-06T21:00:06Z","status":"DONE","content":"ok"}),
            json!({"step_index":7,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:07Z",
               "tool_calls":[{"name":"read_file","args":{"Path":"skills/dropped/SKILL.md"}}]}),
            json!({"step_index":8,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:08Z",
               "tool_calls":[{"name":"read_file","args":{"Path":"skills/kept/SKILL.md"}}]}),
            json!({"step_index":9,"type":"GENERIC","source":"MODEL","created_at":"2026-12-06T21:00:09Z","status":"DONE","content":"ok"}),
            json!({"step_index":10,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:10Z",
               "tool_calls":[{"name":"read_file","args":{"Path":"skills/dropped-append/SKILL.md"}}]}),
            json!({"step_index":11,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:11Z",
               "tool_calls":[{"name":"read_file","args":{"Path":"skills/appended/SKILL.md"}}]}),
        ],
        false,
    );
    fixture.sync();
    lines(
        &path,
        &[
            json!({"step_index":12,"type":"GENERIC","source":"MODEL","created_at":"2026-12-06T21:00:12Z","status":"DONE","content":"ok"}),
        ],
        true,
    );
    fixture.sync();
    let con = fixture.db();
    assert_eq!(
        skill_rows(&con),
        [
            "appended:file_read",
            "kept:file_read",
            "mayfly:file_read",
            "shell-skill:shell_read",
            "win-skill:file_read"
        ]
    );
    assert_eq!(con.query_row("SELECT count(*) FROM session_files WHERE path='/path/skills/mayfly/SKILL.md' AND op='read'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(con.query_row(r"SELECT count(*) FROM session_files WHERE path='C:\Users\dev\.agents\skills\win-skill\SKILL.md' AND op='read'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
}

#[test]
fn skill_reads_require_success_across_sync_and_export_provenance() {
    let fixture = Fixture::new();
    let path = fixture.path(ROLLOUT);
    let mut rows = vec![codex_records().remove(0)];
    for (id, cmd) in [
        ("cat", "cat ~/.agents/skills/delegate/SKILL.md"),
        ("git", "git diff skills/delegate/SKILL.md"),
        ("err", "cat skills/error/SKILL.md"),
        ("pending", "cat skills/pending/SKILL.md"),
    ] {
        rows.push(json!({"type":"response_item","timestamp":"2026-12-06T21:00:01Z","payload":{"type":"function_call",
            "name":"exec_command","call_id":id,"arguments":json!({"cmd":cmd}).to_string()}}));
    }
    rows.push(json!({"type":"response_item","timestamp":"2026-12-06T21:00:02Z","payload":{"type":"custom_tool_call",
        "name":"exec","call_id":"js","input":"await tools.exec_command({cmd: 'cat skills/sample/SKILL.md'})"}}));
    lines(&path, &rows, false);
    fixture.sync();
    let con = fixture.db();
    assert!(skill_rows(&con).is_empty());
    for id in ["cat", "git", "err", "js"] {
        lines(
            &path,
            &[
                json!({"type":"response_item","timestamp":"2026-12-06T21:00:03Z","payload":{
            "type":if id=="js" {"custom_tool_call_output"} else {"function_call_output"},
            "call_id":id,"exit_code":if id=="err" {1} else {0},"output":"result"}}),
            ],
            true,
        );
    }
    lines(
        &fixture.path(".claude/projects/sample/skill.jsonl"),
        &[
            json!({"type":"user","uuid":"u1","timestamp":"2026-12-06T21:00:00Z","cwd":"/work/sample","message":{"content":"read"}}),
            json!({"type":"assistant","uuid":"a1","timestamp":"2026-12-06T21:00:01Z","message":{"content":[
            {"type":"tool_use","id":"load","name":"Skill","input":{"skill":"native"}}]}}),
        ],
        false,
    );
    fixture.sync();
    let expected = ["delegate:shell_read", "native:tool", "sample:shell_read"];
    assert_eq!(skill_rows(&con), expected);
    lines(
        &path,
        &[
            json!({"type":"event_msg","timestamp":"2026-12-06T21:00:04Z","payload":{
        "type":"item_completed","item":{"type":"CommandExecution","call_id":"cat","aggregated_output":"result",
        "exit_code":0,"status":"completed"}}}),
        ],
        true,
    );
    fixture.sync();
    assert_eq!(skill_rows(&con), expected);
    assert!(
        fixture
            .ok(&["sql", "SELECT source FROM session_skills", "--json"])
            .contains("shell_read")
    );
    let cursor = fixture.path("skill-cursor.json");
    let delta: Vec<Value> = fixture
        .ok(&["export-delta", "--cursor", cursor.to_str().unwrap()])
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(delta[0]["schema"], 1);
    let mut skills: Vec<_> = delta
        .iter()
        .flat_map(|row| row["events"].as_array().into_iter().flatten())
        .flat_map(|e| e["skills"].as_array().into_iter().flatten())
        .map(|k| {
            format!(
                "{}:{}",
                k["skill_name"].as_str().unwrap(),
                k["source"].as_str().unwrap()
            )
        })
        .collect();
    skills.sort();
    assert_eq!(skills, expected);
    con.execute_batch(
        "DELETE FROM session_skills WHERE source='shell_read';
        ALTER TABLE session_skills DROP COLUMN source;
        UPDATE meta SET value='1' WHERE key='schema_version';",
    )
    .unwrap();
    fixture.sync();
    assert_eq!(skill_rows(&con), expected);
    assert_eq!(fixture.sync()["changed"], 0);
}

#[test]
fn schema_replay_defers_only_unchanged_sources() {
    let fixture = Fixture::new();
    let baseline = Fixture::new();
    let rows = codex_records();
    for store in [&fixture, &baseline] {
        for name in ["first", "second"] {
            lines(
                &store.path(&format!(".claude/projects/sample/{name}.jsonl")),
                &[
                    json!({"type":"user","uuid":"u1","timestamp":"2026-12-06T21:00:00Z","cwd":"/work/sample","message":{"content":"read"}}),
                    json!({"type":"assistant","uuid":"a1","timestamp":"2026-12-06T21:00:01Z","message":{"content":[
                        {"type":"tool_use","id":"load","name":"Skill","input":{"skill":name}}]}}),
                ],
                false,
            );
        }
        lines(&store.path(ROLLOUT), &rows[..2], false);
        assert_eq!(store.sync()["changed"], 3);
    }
    let con = fixture.db();
    con.execute_batch(
        "DELETE FROM session_skills;
        ALTER TABLE session_skills DROP COLUMN source;
        UPDATE meta SET value='1' WHERE key='schema_version';",
    )
    .unwrap();
    for store in [&fixture, &baseline] {
        lines(&store.path(ROLLOUT), &rows[2..], true);
    }
    let replay_count = || {
        con.query_row(
            "SELECT count(*) FROM watermarks WHERE mode='replay'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    let limited: Value =
        serde_json::from_str(&fixture.ok(&["sync-db", "--replay-budget-secs", "0"])).unwrap();
    assert_eq!(limited["coverage"]["claude"]["replay_pending"], 2);
    assert_eq!(limited["coverage"]["claude"]["status"], "read");
    assert_eq!(limited["changed"], 1);
    assert_eq!(replay_count(), 2);
    assert_eq!(matches(&con, "oldindexword"), 1);
    assert!(skill_rows(&con).is_empty());
    let drained = fixture.sync();
    assert_eq!(drained["changed"], 2);
    assert!(
        drained["coverage"]["claude"]
            .get("replay_pending")
            .is_none()
    );
    assert_eq!(replay_count(), 0);
    baseline.sync();
    let expected = skill_rows(&baseline.db());
    assert_eq!(expected, ["first:tool", "second:tool"]);
    assert_eq!(skill_rows(&con), expected);
    assert_eq!(fixture.sync()["changed"], 0);
    con.execute("UPDATE watermarks SET mode='replay'", [])
        .unwrap();
    let full: Value =
        serde_json::from_str(&fixture.ok(&["sync-db", "--full", "--replay-budget-secs", "0"]))
            .unwrap();
    assert_eq!(full["changed"], 3);
    assert_eq!(replay_count(), 0);
}

#[test]
fn schema_replay_defers_unchanged_compressed_sources() {
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};
    let fixture = Fixture::new();
    let plain = fixture.path(ROLLOUT);
    lines(&plain, &codex_records(), false);
    let zst = PathBuf::from(format!("{}.zst", plain.display()));
    fs::write(
        &zst,
        compress_to_vec(&fs::read(&plain).unwrap()[..], CompressionLevel::Fastest),
    )
    .unwrap();
    fs::remove_file(&plain).unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    let con = fixture.db();
    let marks = || {
        con.query_row(
            "SELECT w.mode, w.byte_offset, s.size, s.mtime_ns, s.ino, s.ctime_ns, s.stat_skip_ok
             FROM watermarks w JOIN source_stats s USING(source_key)",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            },
        )
        .unwrap()
    };
    let synced = marks();
    assert_eq!(synced.0, "compressed");
    assert_ne!(synced.1, synced.2);
    con.execute_batch(
        "ALTER TABLE session_skills DROP COLUMN source;
        UPDATE meta SET value='1' WHERE key='schema_version';",
    )
    .unwrap();
    let limited: Value =
        serde_json::from_str(&fixture.ok(&["sync-db", "--replay-budget-secs", "0"])).unwrap();
    assert_eq!(limited["coverage"]["codex"]["replay_pending"], 1);
    assert_eq!(limited["changed"], 0);
    let deferred = marks();
    assert_eq!(deferred.0, "replay");
    assert_eq!(
        (
            deferred.1, deferred.2, deferred.3, deferred.4, deferred.5, deferred.6
        ),
        (synced.1, synced.2, synced.3, synced.4, synced.5, synced.6)
    );
    let drained = fixture.sync();
    assert_eq!(drained["changed"], 1);
    assert!(drained["coverage"]["codex"].get("replay_pending").is_none());
    assert_eq!(marks().0, "compressed");
    assert_eq!(fixture.sync()["changed"], 0);
}

#[test]
fn codex_split_parse_every_boundary_and_rewrite() {
    let records = codex_records();
    let full = Fixture::new();
    lines(&full.path(ROLLOUT), &records, false);
    full.sync();
    let expected = events(&full.db());
    assert_eq!(expected.len(), 3);
    for cut in 1..records.len() {
        let fixture = Fixture::new();
        lines(&fixture.path(ROLLOUT), &records[..cut], false);
        fixture.sync();
        lines(&fixture.path(ROLLOUT), &records[cut..], true);
        fixture.sync();
        let con = fixture.db();
        assert_eq!(events(&con), expected, "split at {cut}");
        assert_eq!(fixture.sync()["changed"], 0);
        let info = con
            .query_row(
                "SELECT tool_use_id,exit_code,duration_ms,is_error FROM v_tool_calls",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(info, ("test-call".into(), 3, 420, 1));
        assert_eq!(matches(&con, "oldindexword"), 1);
        let mut rewritten = records.clone();
        rewritten[2]["payload"]["item"]["aggregated_output"] = json!("newindexword");
        lines(&fixture.path(ROLLOUT), &rewritten, false);
        assert_eq!(fixture.sync()["changed"], 1);
        assert_eq!(matches(&con, "oldindexword"), 0);
        assert_eq!(matches(&con, "newindexword"), 1);
        assert_eq!(fixture.sync()["changed"], 0);
        assert_eq!(events(&con).len(), 3);
        fts_integrity(&con);
    }
}

const OPENCODE_SCHEMA: &str = include_str!("fixtures/opencode_schema.sql");

#[test]
fn opencode_part_mutation_replaces_index_and_links() {
    let fixture = Fixture::new();
    let oc=fixture.source("data/opencode/opencode.db",
        &format!("PRAGMA journal_mode=WAL;{OPENCODE_SCHEMA}
         INSERT INTO session_v2 VALUES('oc-id',NULL,'/work/sample','test','{{}}',NULL,1796589330000,1796589330000,NULL);"));
    for (table, expected) in [
        (
            "session_v2",
            "id,parent_id,directory,title,model,agent,time_created,time_updated,time_archived",
        ),
        (
            "session_message",
            "id,session_id,seq,type,data,time_created",
        ),
        (
            "session_part",
            "message_id,session_id,ordinal,data,time_created,time_updated",
        ),
    ] {
        let columns: String = oc.query_row(
            "SELECT group_concat(name) FROM (SELECT name FROM pragma_table_info(?1) ORDER BY cid)",
            [table], |row| row.get(0),
        ).unwrap();
        assert_eq!(
            columns, expected,
            "build the OpenCode store from tests/fixtures/opencode_schema.sql: {table}"
        );
    }
    let prompt =
        json!({"text":"Initial", "skills":[{"name":"sample","path":"/skills/sample/SKILL.md"}]});
    let part = json!({"type":"tool","name":"edit","id":"edit1","state":{"status":"pending","input":{"filePath":"oldpathmarker.txt"}}});
    oc.execute(
        "INSERT INTO session_message VALUES('m1','oc-id',1,'user',?,1796589330000)",
        [prompt.to_string()],
    )
    .unwrap();
    oc.execute(
        "INSERT INTO session_message VALUES('m2','oc-id',2,'assistant','{}',1796589330000)",
        [],
    )
    .unwrap();
    oc.execute(
        "INSERT INTO session_part VALUES('m2','oc-id',0,?,1796589330000,1796589330000)",
        [part.to_string()],
    )
    .unwrap();
    fixture.sync();
    let con = fixture.db();
    assert_eq!(matches(&con, "oldpathmarker"), 1);
    assert_eq!(
        con.query_row("SELECT skill_name FROM session_skills", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "sample"
    );

    let done = json!({"type":"tool","name":"edit","id":"edit1","state":{"status":"completed",
        "input":{"filePath":"newpathmarker.txt"},"content":"completedmarker"}});
    oc.execute(
        "UPDATE session_part SET data=?,time_updated=time_updated+1000",
        [done.to_string()],
    )
    .unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&con, "oldpathmarker"), 0);
    assert_eq!(matches(&con, "completedmarker"), 1);
    assert_eq!(
        con.query_row("SELECT path FROM session_files", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "newpathmarker.txt"
    );
    assert_eq!(fixture.sync()["changed"], 0);
    let before = events(&con);
    fixture.ok(&["sync-db", "--full"]);
    assert_eq!(events(&con), before);
    let read = json!({"type":"tool","name":"read","id":"read1","state":{"status":"completed",
        "input":{"filePath":"skills/other/SKILL.md"},"content":"ok"}});
    oc.execute(
        "UPDATE session_part SET data=?,time_updated=time_updated+1000",
        [read.to_string()],
    )
    .unwrap();
    fixture.sync();
    assert_eq!(skill_rows(&con), ["other:file_read", "sample:adapter"]);
    fts_integrity(&con);
}

#[test]
fn hermes_probes_columns_skips_imports_and_retains_tool_ids() {
    let fixture = Fixture::new();
    let con=fixture.source("hermes/state.db",
        "CREATE TABLE sessions(id TEXT PRIMARY KEY,started_at REAL,title TEXT,parent_session_id TEXT,
            origin_json TEXT,input_tokens INTEGER,output_tokens INTEGER,time_updated REAL,git_repo_root TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY,session_id TEXT,role TEXT,timestamp REAL,
            content TEXT,tool_calls TEXT,tool_call_id TEXT);
         INSERT INTO sessions VALUES ('native',1796589330,'Test',NULL,NULL,21,9,1796589340,'/work/sample/');
         INSERT INTO sessions VALUES ('mirror',1796589330,'Duplicate',NULL,'{\"imported_from\":\"codex\"}',0,0,1796589340,NULL);
         INSERT INTO messages VALUES(1,'native','user',1796589331,'Look this up',NULL,NULL);
         INSERT INTO messages VALUES(3,'native','tool',1796589333,'Hermes result',NULL,'id-call');
         INSERT INTO messages VALUES(4,'mirror','user',1796589334,'duplicatemarker',NULL,NULL);");
    let calls = json!([{"id":"id-call","function":{"name":"skill_view","arguments":"{\"name\":\"native-skill\"}"}}]);
    con.execute(
        "INSERT INTO messages VALUES(2,'native','assistant',1796589332,NULL,?,NULL)",
        [calls.to_string()],
    )
    .unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    let traces = fixture.db();
    assert_eq!(matches(&traces, "duplicatemarker"), 0);
    assert_eq!(
        traces
            .query_row(
                "SELECT repo FROM sessions WHERE session_id='native'",
                [],
                |r| { r.get::<_, String>(0) }
            )
            .unwrap(),
        "sample"
    );
    assert_eq!(
        traces
            .query_row("SELECT result FROM v_tool_calls", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "Hermes result"
    );
    let usage = fixture.ok(&["usage", "hermes:native", "--json"]);
    assert!(usage.contains("\"input_tokens\":21"), "{usage}");
    con.execute(
        "UPDATE messages SET content='replacementword',timestamp=timestamp+20 WHERE id=3",
        [],
    )
    .unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&traces, "replacementword"), 1);
    fts_integrity(&traces);
}

#[test]
fn t3_aliases_are_scoped_and_provider_messages_are_not_read() {
    let fixture = Fixture::new();
    let t3=fixture.source(".t3/userdata/statev2.sqlite",
        "PRAGMA journal_mode=WAL;
         CREATE TABLE orchestration_v2_projection_threads(thread_id,title,created_at,updated_at,archived_at,
            provider_instance_id,payload_json,project_id,active_provider_thread_id,deleted_at);
         CREATE TABLE projection_projects(project_id,workspace_root);
         CREATE TABLE orchestration_v2_projection_provider_threads(provider_thread_id,thread_id,driver,payload_json,updated_at);
         CREATE TABLE orchestration_v2_projection_runs(thread_id,status,ordinal);
         CREATE TABLE orchestration_v2_projection_subagents(thread_id,child_thread_id,status,provider,updated_at);
         INSERT INTO orchestration_v2_projection_threads VALUES
            ('t3-parent','Parent','2026-12-06','2026-12-06',NULL,NULL,'{\"worktreePath\":\"/work/sample\"}',NULL,NULL,NULL),
            ('t3-child','credential=aliasTest-12345','2026-12-06','2026-12-06',NULL,NULL,'{\"worktreePath\":\"/other/sample\"}',NULL,'pt',NULL);
         INSERT INTO orchestration_v2_projection_subagents VALUES('t3-parent','t3-child','completed','codex','2026-12-06');
         INSERT INTO orchestration_v2_projection_provider_threads VALUES('pt','t3-child','codex',
            '{\"nativeThreadRef\":{\"nativeId\":\"sample-codex\"}}','2026-12-06');");
    // This schema has no T3 messages table. A dependency on provider turn
    // text would fail this sync or fail to emit the metadata below.
    lines(&fixture.path(ROLLOUT), &codex_records(), false);
    let config = fixture.path("scope.toml");
    fs::write(
        &config,
        "schema=1\n[[rule]]\nscope='personal'\npath=['^/work/']\n",
    )
    .unwrap();
    let args = ["sync-db", "--scope-config", config.to_str().unwrap()];
    fixture.ok(&args);
    let traces = fixture.db();
    let expected:(String,String,String,String)=traces.query_row(
        "SELECT parent_t3_thread_id,title,scope,parent_scope FROM t3_aliases WHERE t3_thread_id='t3-child'",[],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(
        expected,
        (
            "t3-parent".into(),
            "credential=[LORE-REDACTED:secret]".into(),
            "unknown".into(),
            "personal".into()
        )
    );
    assert_eq!(events(&traces).len(), 3);
    let before: i64 = traces
        .query_row("SELECT max(revision) FROM delta_log", [], |r| r.get(0))
        .unwrap();
    fixture.ok(&args);
    let after: i64 = traces
        .query_row("SELECT max(revision) FROM delta_log", [], |r| r.get(0))
        .unwrap();
    assert_eq!(before, after);
    drop(t3);
}

#[test]
fn negative_sql_and_serialized_budget() {
    let fixture = Fixture::new();
    lines(&fixture.path(ROLLOUT), &codex_records(), false);
    fixture.sync();
    for sql in [
        "ATTACH DATABASE ':memory:' AS x",
        "PRAGMA table_info(events)",
        "DELETE FROM events",
        "SELECT load_extension('example')",
        "WITH RECURSIVE x(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM x WHERE i<3) SELECT * FROM x",
        "SELECT 1; SELECT 2",
        "SELECT 1; /* quit */ DELETE FROM events",
        "SELECT * FROM sqlite_schema",
        "SELECT * FROM watermarks",
        "SELECT * FROM source_stats",
        "SELECT * FROM pragma_table_info('events')",
    ] {
        let out = fixture.run(&["sql", sql, "--json"]);
        assert!(!out.status.success(), "accepted {sql}");
        assert!(out.stdout.is_empty());
    }
    for limit in ["100", "1024"] {
        let text = "\\".repeat(600);
        assert!(
            !fixture
                .run(&[
                    "sql",
                    &format!("SELECT '{text}'"),
                    "--max-bytes",
                    limit,
                    "--json"
                ])
                .status
                .success()
        );
    }
    let rows: Value = serde_json::from_str(&fixture.ok(&[
        "sql",
        "/* start */ SELECT ';' AS a UNION ALL SELECT 'b'; -- end",
        "--limit",
        "1",
        "--json",
    ]))
    .unwrap();
    assert_eq!(
        rows,
        json!({"columns":["a"],"rows":[[";"]],"truncated":true})
    );
    assert_eq!(events(&fixture.db()).len(), 3);
}

#[test]
fn scrubbed_nested_blobs_cross_fields_and_claude_parent() {
    let fixture = Fixture::new();
    let parent = fixture.path(".claude/projects/sample/parent-sample.jsonl");
    lines(
        &parent,
        &[
            json!({"type":"user","uuid":"parent","timestamp":"2026-12-06T21:00:00Z","cwd":"/synthetic",
        "message":{"content":"Begin"}}),
        ],
        false,
    );
    let child = fixture.path(".claude/projects/sample/parent-sample/subagents/agent-example.jsonl");
    lines(
        &child,
        &[
            json!({"type":"user","uuid":"example-1","message":{"content":[{"type":"text","text":"copy is itemPass-13456"},
            {"type":"tool_result","tool_use_id":"cmd","content":[{"type":"text","text":"token=itemPass-13456"},
             {"type":"image","source":{"type":"base64","media_type":"image/png","data":"U0VRUkVU"}}]}]}}),
            json!({"type":"assistant","uuid":"example-2","message":{"model":"synthetic","usage":{"input_tokens":100,"output_tokens":25},
            "content":[{"type":"thinking","thinking":"short thought","signature":"fingerprint-only"},
            {"type":"tool_use","id":"tool","name":"Edit","input":{"file_path":"/tmp/itemPass-13456","auth_token":"itemPass-13456",
             "nested":{"encrypted_content":"fingerprint-two"}}}]}}),
        ],
        false,
    );
    fixture.sync();
    let con = fixture.db();
    let found = events(&con);
    assert!(
        found.iter().any(|e| e.2.contains("[image image/png 6B]")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .all(|e| !e.2.contains("itemPass") && !e.2.contains("fingerprint"))
    );
    let info: (String,i64,i64)=con.query_row("SELECT parent_session_id,input_tokens,output_tokens FROM sessions WHERE session_id='example'",[],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(info, ("parent-sample".into(), 100, 25));
    assert!(
        con.query_row(
            "SELECT min(blob_omitted) FROM events WHERE session_id='example'",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
    assert_eq!(
        con.query_row("SELECT path FROM session_files", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "/tmp/[LORE-REDACTED:secret]"
    );
    assert!(found.iter().any(|e| e.3 == "1970-01-01T00:00:00Z"));
}

#[test]
fn mcp_schema_and_search_and_delta_cursor() {
    let fixture = Fixture::new();
    let mut records = codex_records();
    lines(&fixture.path(ROLLOUT), &records, false);
    fixture.sync();
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"traces_search","arguments":{"query":"oldindexword"}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"traces_query","arguments":{"sql":"SELECT count(*) FROM events"}}}),
    ];
    let replies = fixture.mcp(&requests);
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        replies[1]["result"]["tools"],
        serde_json::from_str::<Value>(include_str!("../schemas/mcp-tools.json")).unwrap()
    );
    for reply in &replies[2..] {
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        assert_eq!(reply["result"]["structuredContent"]["source"], "local");
        assert_eq!(
            reply["result"]["structuredContent"]["coverage"]["codex"]["status"],
            "read"
        );
    }
    assert_eq!(
        replies[2]["result"]["structuredContent"]["result"]["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let cursor = fixture.path("cursor.json");
    let run = |count: &str| {
        fixture
            .ok(&[
                "export-delta",
                "--cursor",
                cursor.to_str().unwrap(),
                "--max-events",
                count,
            ])
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let first = run("1");
    assert_eq!(first[0]["op"], "header");
    assert_eq!(first[1]["op"], "session_upsert");
    assert_eq!(first[1]["session"]["session_id"], "codex:sample-codex");
    assert_eq!(first[2]["session_id"], "codex:sample-codex");
    assert_eq!(first[2]["events"][0]["kind"], "tool_use");
    assert_eq!(first[2]["events"][0]["is_error"], false);
    assert_eq!(first[2]["op"], "events_append");
    assert_eq!(first[2]["events"].as_array().unwrap().len(), 1);
    let second = run("2");
    assert_eq!(second[2]["events"].as_array().unwrap().len(), 2);
    assert_eq!(run("2").len(), 2);
    records[2]["payload"]["item"]["aggregated_output"] = json!("newword");
    lines(&fixture.path(ROLLOUT), &records, false);
    fixture.sync();
    let previous = fs::read(&cursor).unwrap();
    let rejected = fixture.run(&[
        "export-delta",
        "--cursor",
        cursor.to_str().unwrap(),
        "--max-events",
        "2",
    ]);
    assert!(
        !rejected.status.success(),
        "export-delta accepted a replacement larger than --max-events"
    );
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        stderr.contains("replacement requires 3 events; rerun with --max-events at least 3"),
        "export_delta.rs must keep the stderr sentence that sync_host.REPLACEMENT parses: {stderr}"
    );
    assert_eq!(fs::read(&cursor).unwrap(), previous);
    let replacement = run("3");
    assert_eq!(replacement[2]["op"], "events_replace");
    assert_eq!(replacement[2]["events"].as_array().unwrap().len(), 3);
    assert_eq!(run("3").len(), 2);
}

#[test]
fn partial_jsonl_and_two_hosts_preserve_source_history() {
    let fixture = Fixture::new();
    let rows = codex_records();
    let path = fixture.path(ROLLOUT);
    lines(&path, &rows[..2], false);
    let completion = rows[2].to_string();
    let cut = completion.len() / 2;
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&completion.as_bytes()[..cut]).unwrap();
    fixture.sync();
    let con = fixture.db();
    assert_eq!(events(&con).len(), 1);
    file.write_all(&completion.as_bytes()[cut..]).unwrap();
    writeln!(file).unwrap();
    lines(&path, &rows[3..], true);
    fixture.sync();
    let first = events(&con);
    assert_eq!(first.len(), 3);
    let out = fixture
        .command()
        .env("AGENT_TRACES_HOST_ID", "second-host")
        .arg("sync-db")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        con.query_row("SELECT count(*) FROM session_hosts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        con.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        con.query_row("SELECT count(DISTINCT event_key) FROM events", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        6
    );
    assert_eq!(fixture.sync()["changed"], 0);
    fts_integrity(&con);
}

#[test]
fn normalized_output_rejects_the_legacy_cache_path() {
    let fixture = Fixture::new();
    let path = fixture.path("cache/find-index-v4.sqlite");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"legacy cache sentinel").unwrap();
    assert!(
        !fixture
            .run(&["sync-db", "--db", path.to_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(fs::read(&path).unwrap(), b"legacy cache sentinel");
}

#[test]
fn mcp_scope_filters_every_projection() {
    let fixture = Fixture::new();
    lines(&fixture.path(ROLLOUT), &codex_records(), false);
    let config = fixture.path("scope.toml");
    fs::write(
        &config,
        "schema=1\n[[rule]]\nscope='personal'\npath=['^/WORK/']\n",
    )
    .unwrap();
    fixture.ok(&["sync-db", "--scope-config", config.to_str().unwrap()]);
    fixture.db().execute(
        "INSERT INTO sessions(session_id,scope,host,harness) VALUES('company-session','company','sample-host','codex')",
        [],
    ).unwrap();
    let mut requests = Vec::new();
    let mut call = |name: &str, arguments: Value| {
        requests.push(json!({"jsonrpc":"2.0","id":requests.len()+1,
            "method":"tools/call","params":{"name":name,"arguments":arguments}}));
    };
    call(
        "traces_query",
        json!({"sql":"SELECT count(*) FROM events","scope":"personal"}),
    );
    call(
        "traces_query",
        json!({"sql":"SELECT count(*) FROM events","scope":"company"}),
    );
    call(
        "traces_query",
        json!({"sql":"SELECT count(*) FROM main.events","scope":"company"}),
    );
    call(
        "traces_query",
        json!({"sql":"SELECT (WITH events AS (SELECT text FROM main.events) SELECT text FROM events LIMIT 1)","scope":"company"}),
    );
    call(
        "traces_query",
        json!({"sql":"SELECT count(*) FROM session_hosts","scope":"company"}),
    );
    call(
        "traces_sessions_list",
        json!({"scope":"personal","harness":"codex","limit":1}),
    );
    call(
        "traces_read",
        json!({"scope":"personal","session_id":"codex:sample-codex","kinds":["tool_result"],"offset":0}),
    );
    for sql in [
        "SELECT count(*) FROM v_sessions_dedup",
        "SELECT count(*) FROM main.v_sessions_dedup",
        "SELECT count(*) FROM (SELECT 1 FROM main.v_sessions_dedup)",
        "SELECT count(*) FROM main.v_tool_calls",
        "SELECT result FROM v_tool_calls",
        "SELECT count(*) FROM v_tool_calls",
    ] {
        call("traces_query", json!({"sql":sql,"scope":"personal"}));
    }
    call(
        "traces_query",
        json!({"sql":"SELECT count(*) FROM main.v_sessions_dedup"}),
    );
    let replies = fixture.mcp(&requests);
    let result = |i: usize| &replies[i]["result"]["structuredContent"]["result"];
    assert_eq!(result(0)["rows"], json!([[3]]), "{:?}", replies[0]);
    assert_eq!(result(1)["rows"], json!([[0]]), "{:?}", replies[1]);
    assert_eq!(replies[2]["result"]["isError"], true);
    assert_eq!(replies[3]["result"]["isError"], true);
    assert_eq!(result(4)["rows"], json!([[0]]), "{:?}", replies[4]);
    assert_eq!(result(5)["sessions"][0]["scope"], "personal");
    assert_eq!(result(6)["events"][0]["kind"], "item_completed");
    assert_eq!(result(7)["rows"], json!([[1]]), "{}", replies[7]);
    for reply in &replies[8..11] {
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let error = reply["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap();
        assert!(
            error.contains("prohibited") || error.contains("not authorized"),
            "{reply}"
        );
    }
    assert_eq!(
        result(11)["rows"],
        json!([["oldindexword"]]),
        "{}",
        replies[11]
    );
    assert_eq!(result(12)["rows"], json!([[1]]), "{}", replies[12]);
    assert_eq!(result(13)["rows"], json!([[2]]), "{}", replies[13]);
}

#[test]
fn mcp_reads_and_searches_large_events_with_bounded_responses() {
    let fixture = Fixture::new();
    lines(&fixture.path(ROLLOUT), &codex_records(), false);
    fixture.sync();
    let text = format!("zzz {}", "abc ".repeat(499_999));
    fixture
        .db()
        .execute(
            "UPDATE events SET text=? WHERE kind='item_completed'",
            [&text],
        )
        .unwrap();
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"traces_read","arguments":{"session_id":"codex:sample-codex","kinds":["item_completed"],"max_chars":200}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"traces_search","arguments":{"query":"zzz"}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"traces_query","arguments":{"sql":"SELECT count(*) FROM events WHERE instr(text,'zzz')>0"}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"traces_query","arguments":{"sql":"SELECT text FROM events WHERE kind='item_completed'"}}}),
    ];
    let replies = fixture.mcp(&requests);
    for reply in &replies[..3] {
        assert_eq!(reply["result"]["isError"], false, "{reply}");
    }
    let result = |i: usize| &replies[i]["result"]["structuredContent"]["result"];
    let event = &result(0)["events"][0];
    assert_eq!(event["text_chars"], 2_000_000);
    assert_eq!(event["text"], &text[..200]);
    let hits = result(1)["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["event_key"], event["event_key"]);
    assert!(hits[0]["snippet"].as_str().unwrap().contains("[zzz]"));
    assert_eq!(result(2)["rows"], json!([[1]]));
    assert_eq!(replies[3]["result"]["isError"], true);
    assert_eq!(
        replies[3]["result"]["structuredContent"]["error"],
        "serialized SQL response exceeds --max-bytes"
    );
}

#[test]
fn session_commits_extracts_git_metadata_paired_shell_and_exports_delta() {
    let fixture = Fixture::new();
    let claude_path = fixture.path(".claude/projects/sample/commit-session.jsonl");
    let full_sha = "0123456789ABCDEF0123456789abcdef01234567";
    let claude_records = vec![
        json!({"type":"user","uuid":"u1","timestamp":"2026-12-06T21:00:00Z","cwd":"/work/sample","message":{"content":"Make commits"}}),
        json!({"type":"assistant","uuid":"a1","timestamp":"2026-12-06T21:00:01Z","message":{"content":[
            {"type":"tool_use","id":"call-short-meta","name":"Bash","input":{"command":"git status"}},
            {"type":"tool_use","id":"call-full-meta","name":"Bash","input":{"command":"git status"}},
            {"type":"tool_use","id":"call-commit","name":"Bash","input":{"command":"git commit -m 'sample'"}},
            {"type":"tool_use","id":"call-root","name":"Bash","input":{"command":"git -C /work/sample commit -m 'init'"}},
            {"type":"tool_use","id":"call-chain","name":"Bash","input":{"command":"git add . && git commit -m 'chained'"}},
            {"type":"tool_use","id":"call-err","name":"Bash","input":{"command":"git commit -m 'fail'"}},
            {"type":"tool_use","id":"call-noncommit","name":"Bash","input":{"command":"echo '[tag deadbeef] fake'"}}
        ]}}),
        json!({"type":"user","uuid":"r1","timestamp":"2026-12-06T21:00:02Z","toolUseResult":{"gitOperation":{"commit":{"sha":"ABC1234"}}},"message":{"content":[
            {"type":"tool_result","tool_use_id":"call-short-meta","is_error":false,"content":"ok"}
        ]}}),
        json!({"type":"user","uuid":"r2","timestamp":"2026-12-06T21:00:03Z","toolUseResult":{"gitOperation":{"commit":{"sha":full_sha}}},"message":{"content":[
            {"type":"tool_result","tool_use_id":"call-full-meta","is_error":false,"content":"ok"}
        ]}}),
        json!({"type":"user","uuid":"r3","timestamp":"2026-12-06T21:00:04Z","message":{"content":[
            {"type":"tool_result","tool_use_id":"call-commit","is_error":false,"content":"[main 59470C061D23] Add change\n 1 file changed"},
            {"type":"tool_result","tool_use_id":"call-root","is_error":false,"content":"[main (root-commit) a1b2c3d] Initial commit\n 1 file changed"},
            {"type":"tool_result","tool_use_id":"call-chain","is_error":false,"content":"[feat/demo 7654321fedcb] Chained commit\n 2 files changed"},
            {"type":"tool_result","tool_use_id":"call-err","is_error":true,"content":"[main f00ba12] Should be ignored"},
            {"type":"tool_result","tool_use_id":"call-noncommit","is_error":false,"content":"[tag deadbeef] fake"}
        ]}}),
    ];
    lines(&claude_path, &claude_records, false);
    assert_eq!(fixture.sync()["changed"], 1);
    let con = fixture.db();
    let commits: Vec<String> = con
        .prepare("SELECT sha FROM session_commits WHERE session_id='commit-session' ORDER BY sha")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        commits,
        vec![
            full_sha.to_ascii_lowercase(),
            "59470c061d23".to_owned(),
            "7654321fedcb".to_owned(),
            "a1b2c3d".to_owned(),
            "abc1234".to_owned(),
        ]
    );
    let cursor = fixture.path("commits-cursor.json");
    let exported: Vec<Value> = fixture
        .ok(&[
            "export-delta",
            "--cursor",
            cursor.to_str().unwrap(),
            "--max-events",
            "100",
        ])
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut exported_commits: Vec<String> = exported
        .iter()
        .filter(|row| row["op"] == "events_append")
        .flat_map(|row| row["events"].as_array().into_iter().flatten())
        .filter(|event| event["role"] == "tool_result")
        .flat_map(|event| event["commits"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    exported_commits.sort();
    assert_eq!(exported_commits, commits);
}

#[test]
fn session_commits_pairs_across_incremental_sync_and_ignores_nonzero_exit() {
    let fixture = Fixture::new();
    let path = fixture.path(ROLLOUT);
    let part1 = vec![
        json!({"type":"session_meta","timestamp":"2026-12-06T21:00:00Z","payload":{"id":"sample-codex","cwd":"/work/sample","timestamp":"2026-12-06T21:00:00Z"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T21:00:01Z","payload":{"type":"function_call","name":"exec_command","call_id":"ok-commit","arguments":"{\"cmd\":\"git -C /work/sample commit -m 'ok'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T21:00:02Z","payload":{"type":"function_call","name":"exec_command","call_id":"bad-exit","arguments":"{\"cmd\":\"git commit -m 'bad'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T21:00:03Z","payload":{"type":"function_call","name":"exec_command","call_id":"non-commit","arguments":"{\"cmd\":\"git log -1\"}"}}),
    ];
    let part2 = vec![
        json!({"type":"event_msg","timestamp":"2026-12-06T21:00:04Z","payload":{"type":"item_completed","item":{"type":"CommandExecution","call_id":"ok-commit","aggregated_output":"[main 9876543abcdef] Incremental commit\n 1 file changed","exit_code":0,"duration_ms":50,"status":"completed"}}}),
        json!({"type":"event_msg","timestamp":"2026-12-06T21:00:05Z","payload":{"type":"item_completed","item":{"type":"CommandExecution","call_id":"bad-exit","aggregated_output":"[main badcafe] Nonzero exit","exit_code":1,"duration_ms":50,"status":"failed"}}}),
        json!({"type":"event_msg","timestamp":"2026-12-06T21:00:06Z","payload":{"type":"item_completed","item":{"type":"CommandExecution","call_id":"non-commit","aggregated_output":"[main 1122334] Log line","exit_code":0,"duration_ms":10,"status":"completed"}}}),
    ];
    lines(&path, &part1, false);
    assert_eq!(fixture.sync()["changed"], 1);
    let con = fixture.db();
    let before: i64 = con
        .query_row("SELECT count(*) FROM session_commits", [], |r| r.get(0))
        .unwrap();
    assert_eq!(before, 0);
    lines(&path, &part2, true);
    assert_eq!(fixture.sync()["changed"], 1);
    let after: Vec<String> = con
        .prepare("SELECT sha FROM session_commits ORDER BY sha")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(after, vec!["9876543abcdef".to_owned()]);
}

#[test]
fn session_commits_supports_exec_dedupes_completions_and_skips_unfinished_and_dry_run() {
    let fixture = Fixture::new();
    let path = fixture.path(ROLLOUT);
    let part1 = vec![
        json!({"type":"session_meta","timestamp":"2026-12-06T22:00:00Z","payload":{"id":"codex-edge","cwd":"/work/sample","timestamp":"2026-12-06T22:00:00Z"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:01Z","payload":{"type":"custom_tool_call","name":"exec","call_id":"exec-ok","input":"const result = await tools.exec_command({cmd: \"git commit -m 'synthetic'\"});"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:02Z","payload":{"type":"custom_tool_call_output","call_id":"exec-ok","output":"Process exited with code 0\n[main 1234567abcdef] Exec commit\n 1 file changed"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:03Z","payload":{"type":"function_call","name":"exec_command","call_id":"structured-fail","arguments":"{\"cmd\":\"git commit -m 'fail'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:04Z","payload":{"type":"function_call_output","call_id":"structured-fail","output":{"output":"[main bad1111] Failed","exit_code":1}}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:05Z","payload":{"type":"function_call","name":"exec_command","call_id":"still-running","arguments":"{\"cmd\":\"git commit -m 'wait'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:06Z","payload":{"type":"function_call_output","call_id":"still-running","output":"Chunk ID: c1\nWall time: 1s\nProcess running with session ID 9\nOutput:\n[main bad2222] Pending"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:07Z","payload":{"type":"function_call","name":"exec_command","call_id":"dry-run","arguments":"{\"cmd\":\"git commit --dry-run -m 'x' && echo '[main bad3333] dry'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:08Z","payload":{"type":"function_call_output","call_id":"dry-run","output":"Process exited with code 0\n[main bad3333] dry"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:09Z","payload":{"type":"function_call","name":"exec_command","call_id":"dupe-call","arguments":"{\"cmd\":\"git commit -m 'dupe'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:10Z","payload":{"type":"function_call_output","call_id":"dupe-call","output":"Process exited with code 0\n[main aaaabbbbcccc] First result"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:10Z","payload":{"type":"function_call","name":"exec_command","call_id":"running-spoof","arguments":"{\"cmd\":\"git commit -m 'spoof'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:11Z","payload":{"type":"function_call_output","call_id":"running-spoof","output":"Chunk ID: r1\nProcess running with session ID 9\nOutput:\nProcess exited with code 0\n[main bad4444] Spoofed exit"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:12Z","payload":{"type":"function_call","name":"exec_command","call_id":"chunk-subject","arguments":"{\"cmd\":\"git commit -m 'Fix Chunk ID: parser'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:13Z","payload":{"type":"function_call_output","call_id":"chunk-subject","output":"[main 777788889999] Fix Chunk ID: parser\n 1 file changed"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:14Z","payload":{"type":"function_call","name":"exec_command","call_id":"cancelled-call","arguments":"{\"cmd\":\"git commit -m 'cancel'\"}"}}),
        json!({"type":"event_msg","timestamp":"2026-12-06T22:00:15Z","payload":{"type":"item_completed","item":{"type":"CommandExecution","call_id":"cancelled-call","aggregated_output":"[main bad5555] Cancelled","status":"cancelled"}}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:16Z","payload":{"type":"function_call","name":"exec_command","call_id":"cp-skip","arguments":"{\"cmd\":\"git cherry-pick --skip\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:17Z","payload":{"type":"function_call_output","call_id":"cp-skip","output":"[main 555566667777] Cherry-pick skipped onto next commit"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:18Z","payload":{"type":"function_call","name":"exec_command","call_id":"cp-sign-nocommit","arguments":"{\"cmd\":\"git cherry-pick -S --no-commit deadbee\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:19Z","payload":{"type":"function_call_output","call_id":"cp-sign-nocommit","output":"[main bad6666] Not committed"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:20Z","payload":{"type":"function_call","name":"exec_command","call_id":"shared-prefix","arguments":"{\"cmd\":\"git commit -m 'prefix'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:21Z","payload":{"type":"function_call_output","call_id":"shared-prefix","output":"[main aaaaaaa] First prefix"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:21Z","payload":{"type":"function_call","name":"exec_command","call_id":"cmd-still-subject","arguments":"{\"cmd\":\"git commit -m 'still'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:22Z","payload":{"type":"function_call_output","call_id":"cmd-still-subject","output":"Process exited with code 0\nCommand is still running\n[main 333344445555] ok"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:22Z","payload":{"type":"function_call","name":"exec_command","call_id":"exit1-subject","arguments":"{\"cmd\":\"git commit -m 'Process exited with code 1'\"}"}}),
        json!({"type":"response_item","timestamp":"2026-12-06T22:00:23Z","payload":{"type":"function_call_output","call_id":"exit1-subject","output":"Chunk ID: x\nWall time: 1s\nProcess exited with code 0\nOutput:\n[main 444455556666] Process exited with code 1"}}),
    ];
    let part2 = vec![
        json!({"type":"event_msg","timestamp":"2026-12-06T22:00:22Z","payload":{"type":"item_completed","item":{"type":"CommandExecution","call_id":"dupe-call","aggregated_output":"[main aaaabbbbcccc] Duplicate completion","exit_code":0,"duration_ms":20,"status":"completed"}}}),
        json!({"type":"event_msg","timestamp":"2026-12-06T22:00:23Z","payload":{"type":"item_completed","item":{"type":"CommandExecution","call_id":"shared-prefix","aggregated_output":"[main aaaaaaa1111] Longer one\n[main aaaaaaa2222] Longer two","exit_code":0,"duration_ms":20,"status":"completed"}}}),
    ];
    lines(&path, &part1, false);
    assert_eq!(fixture.sync()["changed"], 1);
    lines(&path, &part2, true);
    assert_eq!(fixture.sync()["changed"], 1);

    let con = fixture.db();
    let commits: Vec<String> = con
        .prepare("SELECT sha FROM session_commits ORDER BY sha")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        commits,
        vec![
            "1234567abcdef".to_owned(),
            "333344445555".to_owned(),
            "444455556666".to_owned(),
            "555566667777".to_owned(),
            "777788889999".to_owned(),
            "aaaaaaa".to_owned(),
            "aaaaaaa1111".to_owned(),
            "aaaaaaa2222".to_owned(),
            "aaaabbbbcccc".to_owned(),
        ]
    );

    let cursor = fixture.path("edge-cursor.json");
    let exported: Vec<Value> = fixture
        .ok(&[
            "export-delta",
            "--cursor",
            cursor.to_str().unwrap(),
            "--max-events",
            "100",
        ])
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut exported_commits: Vec<String> = exported
        .iter()
        .filter(|row| row["op"] == "events_append")
        .flat_map(|row| row["events"].as_array().into_iter().flatten())
        .flat_map(|event| event["commits"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    exported_commits.sort();
    assert_eq!(exported_commits, commits);
}

#[test]
fn queued_delivery_repairs_unchanged_history_and_flags_unknown_shapes() {
    let fixture = Fixture::new();
    let path = fixture.path(".claude/projects/sample/delivery.jsonl");
    let rows = [
        json!({"type":"user","uuid":"one","timestamp":"2026-01-01T01:00:00Z","cwd":"/sample","message":{"content":"start"}}),
        json!({"type":"queue-operation","operation":"enqueue","content":"pending"}),
        json!({"type":"attachment","uuid":"two","timestamp":"2026-01-01T01:00:02Z","attachment":{"type":"queued_command","prompt":"deliveredsteer","commandMode":"prompt"}}),
        json!({"type":"attachment","uuid":"three","timestamp":"2026-01-01T01:00:03Z","attachment":{"type":"queued_command","prompt":"completionword","commandMode":"task-notification"}}),
    ];
    lines(&path, &rows, false);
    assert_eq!(fixture.sync()["changed"], 1);
    let db = fixture.db();
    let expected = events(&db);
    assert_eq!(expected.len(), 3);
    assert_eq!(expected[1].1, "prompt");
    assert_eq!(expected[1].2, "deliveredsteer");
    assert_eq!(expected[2].1, "notice");
    assert_eq!(expected[2].2, "completionword");
    assert_eq!(matches(&db, "completionword"), 1);
    assert!(
        fixture
            .ok(&["find", "completionword", "--in", "all", "--json"])
            .contains("delivery")
    );
    db.execute_batch(
        "DELETE FROM events WHERE text!='start'; UPDATE watermarks SET source_version='legacy';",
    )
    .unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(events(&db), expected);
    assert_eq!(
        db.query_row(
            "SELECT op FROM delta_log ORDER BY rowid DESC LIMIT 1",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "events_replace"
    );
    assert_eq!(fixture.sync()["changed"], 0);
    lines(
        &path,
        &[
            json!({"type":"attachment","attachment":{"type":"future_delivery","prompt":"not indexed"}}),
        ],
        true,
    );
    let result = fixture.sync();
    assert_eq!(result["coverage"]["claude"]["status"], "partial");
    assert_eq!(
        fixture.sync()["coverage"]["claude"]["unparsed_deliveries"],
        1
    );
    assert_eq!(events(&db), expected);
    lines(&path, &rows, false);
    assert_eq!(
        fixture.sync()["coverage"]["claude"]["unparsed_deliveries"],
        0
    );
}

#[test]
fn delivery_gaps_follow_current_host_and_present_sources() {
    let fixture = Fixture::new();
    let path = fixture.path(".claude/projects/sample/pruned.jsonl");
    lines(
        &path,
        &[
            json!({"type":"user","uuid":"start","timestamp":"2026-01-01T01:00:00Z","cwd":"/sample","message":{"content":"start"}}),
            json!({"type":"attachment","attachment":{"type":"queued_command","prompt":{"unknown":"shape"}}}),
        ],
        false,
    );
    let gaps = || fixture.sync()["coverage"]["claude"]["unparsed_deliveries"].clone();
    assert_eq!(gaps(), 1);
    let away = fixture.path("pruned.jsonl");
    fs::rename(&path, &away).unwrap();
    assert_eq!(gaps(), 0);
    fs::rename(&away, &path).unwrap();
    fixture
        .db()
        .execute(
            "INSERT INTO meta VALUES('delivery_gap:other-host:pruned','4')",
            [],
        )
        .unwrap();
    assert_eq!(gaps(), 1);
}

#[test]
fn antigravity_incremental_append_and_legacy_expanded_compat() {
    let fixture = Fixture::new();
    let logs = fixture.path(".gemini/antigravity-cli/brain/inc-ag/.system_generated/logs");
    let compact = logs.join("transcript.jsonl");
    let full = logs.join("transcript_full.jsonl");
    let step0 = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT",
        "created_at":"2026-12-06T21:00:00Z","content":"prompt zero"});
    let step1_c = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL",
        "created_at":"2026-12-06T21:00:01Z","content":"short one","truncated_fields":["content"]});
    let step1_f = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL",
        "created_at":"2026-12-06T21:00:01Z","content":"expandedone"});
    lines(&compact, &[step0.clone(), step1_c.clone()], false);
    lines(&full, &[step0.clone(), step1_f.clone()], false);
    assert_eq!(fixture.sync()["changed"], 1);

    let con = fixture.db();
    assert_eq!(matches(&con, "expandedone"), 1);

    let step2_c = json!({"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL",
        "created_at":"2026-12-06T21:00:02Z","content":"short two","truncated_fields":["content"]});
    let step2_f = json!({"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL",
        "created_at":"2026-12-06T21:00:02Z","content":"expandedtwo"});
    lines(&compact, &[step2_c], true);
    lines(&full, &[step2_f], true);
    assert_eq!(fixture.sync()["changed"], 1);
    let (op, first_seq, last_seq): (String, i64, i64) = con
        .query_row(
            "SELECT op,first_seq,last_seq FROM delta_log ORDER BY revision DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(op, "events_append");
    assert_eq!((first_seq, last_seq), (2, 3));
    assert_eq!(matches(&con, "expandedtwo"), 1);

    let mut retro = step1_f.clone();
    retro["content"] = json!("retroactiveone");
    lines(&full, &[retro], true);
    assert_eq!(fixture.sync()["changed"], 1);
    let op: String = con
        .query_row(
            "SELECT op FROM delta_log ORDER BY revision DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(op, "events_replace");
    assert_eq!(matches(&con, "retroactiveone"), 1);
    assert_eq!(matches(&con, "expandedone"), 0);
    fts_integrity(&con);

    let meta = fs::metadata(&full).unwrap();
    let modified = (
        meta.len(),
        meta.modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            .to_string(),
    );
    let legacy_full_hash = agent_traces::util::sha256_hex(
        json!([Value::Null, Value::Null, Value::Null, modified])
            .to_string()
            .as_bytes(),
    );
    let current_ver: String = con
        .query_row("SELECT source_version FROM watermarks LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    let base_ver = current_ver.strip_prefix("expanded:").unwrap();
    let legacy_ver = format!("expanded:{legacy_full_hash}:{base_ver}");
    con.execute("DELETE FROM source_stats", []).unwrap();
    con.execute("UPDATE watermarks SET source_version=?", [&legacy_ver])
        .unwrap();
    assert_eq!(fixture.sync()["changed"], 0);
    let cached_stats: i64 = con
        .query_row("SELECT count(*) FROM source_stats", [], |r| r.get(0))
        .unwrap();
    assert_eq!(cached_stats, 1);

    let pad = "p".repeat(5000);
    let early_c = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT",
        "created_at":"2026-12-06T21:00:00Z","content":"earlyshort","truncated_fields":["content"]});
    let early_f1 = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT",
        "created_at":"2026-12-06T21:00:00Z","content":"earlyalpha"});
    let early_f2 = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT",
        "created_at":"2026-12-06T21:00:00Z","content":"earlybravo"});
    let tail_c = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL",
        "created_at":"2026-12-06T21:00:01Z","content":pad});
    lines(&compact, &[early_c, tail_c.clone()], false);
    lines(&full, &[early_f1, tail_c.clone()], false);
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&con, "earlyalpha"), 1);

    let new_mtime = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
    lines(&full, &[early_f2, tail_c], false);
    fs::OpenOptions::new()
        .write(true)
        .open(&full)
        .unwrap()
        .set_modified(new_mtime)
        .unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&con, "earlybravo"), 1);
    assert_eq!(matches(&con, "earlyalpha"), 0);

    let torn_logs = fixture.path(".gemini/antigravity-cli/brain/torn-ag/.system_generated/logs");
    let torn_c = torn_logs.join("transcript.jsonl");
    let torn_f = torn_logs.join("transcript_full.jsonl");
    let t0 = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT",
        "created_at":"2026-12-06T21:00:00Z","content":"tornprompt"});
    lines(&torn_c, std::slice::from_ref(&t0), false);
    lines(&torn_f, std::slice::from_ref(&t0), false);
    fs::OpenOptions::new()
        .append(true)
        .open(&torn_f)
        .unwrap()
        .write_all(b"{")
        .unwrap();
    fixture.sync();
    let t1_c = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL",
        "created_at":"2026-12-06T21:00:01Z","content":"compactfallback","truncated_fields":["content"]});
    let t1_f = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL",
        "created_at":"2026-12-06T21:00:01Z","content":"shouldnotexpand"});
    lines(&torn_c, &[t1_c], true);
    lines(&torn_f, &[t1_f], true);
    let sync_out = fixture.sync();
    assert_eq!(sync_out["coverage"]["antigravity"]["status"], "partial");
    assert_eq!(matches(&con, "compactfallback"), 1);
    assert_eq!(matches(&con, "shouldnotexpand"), 0);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let cache_mode = fs::metadata(fixture.path("cache/antigravity-meta-v1.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(cache_mode, 0o600);

        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let kept = fixture.path(".claude/projects/sample/preserved-mtime.jsonl");
        let rec1 = json!({"type":"user","uuid":"pm-1","timestamp":"2026-01-01T01:00:00Z","cwd":"/sample","message":{"content":"firstmark"}});
        let rec2 = json!({"type":"user","uuid":"pm-1","timestamp":"2026-01-01T01:00:00Z","cwd":"/sample","message":{"content":"othertext"}});
        lines(&kept, &[rec1], false);
        fs::OpenOptions::new()
            .write(true)
            .open(&kept)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        assert_eq!(fixture.sync()["changed"], 1);
        assert_eq!(matches(&con, "firstmark"), 1);
        lines(&kept, &[rec2], false);
        fs::OpenOptions::new()
            .write(true)
            .open(&kept)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        assert_eq!(fixture.sync()["changed"], 1);
        assert_eq!(matches(&con, "othertext"), 1);
        assert_eq!(matches(&con, "firstmark"), 0);
    }
}

#[test]
fn concurrent_sync_and_scrubbed_id_collision_preserve_sequences() {
    let fixture = Fixture::new();
    let shared = fixture.path(".claude/projects/sample/concurrent-session.jsonl");
    let initial: Vec<Value> = (0..10)
        .map(|i| {
            json!({
                "type": "user",
                "uuid": format!("c-{i}"),
                "timestamp": format!("2026-01-01T01:00:{i:02}Z"),
                "cwd": "/sample",
                "message": {"content": format!("msg {i}")}
            })
        })
        .collect();
    lines(&shared, &initial, false);

    let mut handles = Vec::new();
    for _ in 0..6 {
        let mut cmd = fixture.command();
        cmd.arg("sync-db");
        handles.push(std::thread::spawn(move || cmd.output().unwrap()));
    }
    for handle in handles {
        let out = handle.join().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let con = fixture.db();
    let count: i64 = con
        .query_row(
            "SELECT count(*) FROM events WHERE session_id='concurrent-session'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let next_seq: i64 = con
        .query_row(
            "SELECT next_seq FROM watermarks WHERE session_id='concurrent-session'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 10);
    assert_eq!(next_seq, 10);
    let mode: String = con
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");

    lines(
        &shared,
        &[json!({
            "type": "user",
            "uuid": "c-10",
            "timestamp": "2026-01-01T01:00:10Z",
            "cwd": "/sample",
            "message": {"content": "msg 10"}
        })],
        true,
    );
    assert_eq!(fixture.sync()["changed"], 1);
    let seqs: Vec<i64> = con
        .prepare("SELECT seq FROM events WHERE session_id='concurrent-session' ORDER BY seq")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(seqs, (0..11).collect::<Vec<_>>());

    let tok_a = ["ghp_", &"a".repeat(36)].concat();
    let tok_b = ["ghp_", &"b".repeat(36)].concat();
    let col_a = fixture.path(&format!(".claude/projects/sample/{tok_a}.jsonl"));
    let col_b = fixture.path(&format!(".claude/projects/sample/{tok_b}.jsonl"));
    lines(
        &col_a,
        &[json!({
            "type": "user",
            "uuid": "ca-1",
            "timestamp": "2026-01-01T02:00:00Z",
            "cwd": "/sample",
            "message": {"content": "from-a"}
        })],
        false,
    );
    lines(
        &col_b,
        &[json!({
            "type": "user",
            "uuid": "cb-1",
            "timestamp": "2026-01-01T02:00:01Z",
            "cwd": "/sample",
            "message": {"content": "from-b"}
        })],
        false,
    );
    let out = fixture.sync();
    assert_eq!(out["coverage"]["claude"]["failed"], 0);
    let dupes: i64 = con
        .query_row(
            "SELECT count(*) FROM (SELECT session_id,host,seq,count(*) c FROM events GROUP BY 1,2,3 HAVING c > 1)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dupes, 0);
}

#[cfg(unix)]
#[test]
fn early_rewrite_with_growth_preserved_mtime_and_antigravity_meta_cache_refresh() {
    let fixture = Fixture::new();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);

    let claude_path = fixture.path(".claude/projects/sample/early-preserved.jsonl");
    let big_pad = "p".repeat(6000);
    let c0_a = json!({"type":"user","uuid":"ep-0","timestamp":"2026-01-01T01:00:00Z","cwd":"/sample","message":{"content":"origalpha"}});
    let c0_b = json!({"type":"user","uuid":"ep-0","timestamp":"2026-01-01T01:00:00Z","cwd":"/sample","message":{"content":"editbravo"}});
    let c1 = json!({"type":"assistant","uuid":"ep-1","timestamp":"2026-01-01T01:00:01Z","cwd":"/sample","message":{"content":[{"type":"text","text":big_pad}]}});
    lines(&claude_path, &[c0_a, c1.clone()], false);
    fs::OpenOptions::new()
        .write(true)
        .open(&claude_path)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    let con = fixture.db();
    assert_eq!(matches(&con, "origalpha"), 1);
    lines(&claude_path, &[c0_b, c1], false);
    fs::OpenOptions::new()
        .write(true)
        .open(&claude_path)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&con, "editbravo"), 1);
    assert_eq!(matches(&con, "origalpha"), 0);

    let ag_logs = fixture.path(".gemini/antigravity-cli/brain/grow-ag/.system_generated/logs");
    let ag_c = ag_logs.join("transcript.jsonl");
    let ag_f = ag_logs.join("transcript_full.jsonl");
    let ag_pad = "q".repeat(6000);
    let s0_c = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","created_at":"2026-12-06T21:00:00Z","content":"promptone"});
    let s0_c2 = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","created_at":"2026-12-06T21:00:00Z","content":"prompttwo"});
    let s1_c = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:01Z","content":"short","truncated_fields":["content"]});
    let s1_f1 = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:01Z","content":"fullalpha"});
    let s1_f2 = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:01Z","content":"fullbravo"});
    let s2 = json!({"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:02Z","content":ag_pad});
    lines(&ag_c, &[s0_c.clone(), s1_c.clone(), s2.clone()], false);
    lines(&ag_f, &[s0_c.clone(), s1_f1, s2.clone()], false);
    fs::OpenOptions::new()
        .write(true)
        .open(&ag_c)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    let listed1: Value =
        serde_json::from_str(&fixture.ok(&["ls", "--all", "--harness", "antigravity", "--json"]))
            .unwrap();
    assert_eq!(listed1["first_prompt"], "promptone");
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&con, "fullalpha"), 1);

    let s3 = json!({"step_index":3,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:03Z","content":"stepthree"});
    lines(&ag_c, std::slice::from_ref(&s3), true);
    lines(&ag_f, &[s0_c, s1_f2.clone(), s2.clone(), s3.clone()], false);
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&con, "fullbravo"), 1);
    assert_eq!(matches(&con, "fullalpha"), 0);
    assert_eq!(matches(&con, "stepthree"), 1);

    lines(&ag_c, &[s0_c2.clone(), s1_c, s2.clone(), s3.clone()], false);
    lines(&ag_f, &[s0_c2, s1_f2, s2, s3], false);
    fs::OpenOptions::new()
        .write(true)
        .open(&ag_c)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    let listed2: Value =
        serde_json::from_str(&fixture.ok(&["ls", "--all", "--harness", "antigravity", "--json"]))
            .unwrap();
    assert_eq!(listed2["first_prompt"], "prompttwo");
    assert_eq!(fixture.sync()["changed"], 1);
    let fp: String = con
        .query_row(
            "SELECT first_prompt FROM sessions WHERE session_id='grow-ag'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fp, "prompttwo");

    let ahead_logs = fixture.path(".gemini/antigravity-cli/brain/ahead-ag/.system_generated/logs");
    let ahead_c = ahead_logs.join("transcript.jsonl");
    let ahead_f = ahead_logs.join("transcript_full.jsonl");
    let a0 = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","created_at":"2026-12-06T21:00:00Z","content":"aheadprompt"});
    let a1_c = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:01Z","content":"shortone","truncated_fields":["content"]});
    let a1_f = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:01Z","content":"expandedone"});
    let a2_c = json!({"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:02Z","content":"shorttwo","truncated_fields":["content"]});
    let a2_f = json!({"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:02Z","content":"expandedtwo"});
    lines(&ahead_c, std::slice::from_ref(&a0), false);
    lines(&ahead_f, &[a0, a1_f], false);
    assert_eq!(fixture.sync()["changed"], 1);
    lines(&ahead_c, &[a1_c, a2_c], true);
    lines(&ahead_f, &[a2_f], true);
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&con, "expandedone"), 1);
    assert_eq!(matches(&con, "shortone"), 0);
    assert_eq!(matches(&con, "expandedtwo"), 1);
    assert_eq!(matches(&con, "shorttwo"), 0);

    let mal_logs = fixture.path(".gemini/antigravity-cli/brain/mal-fb-ag/.system_generated/logs");
    let mal_c = mal_logs.join("transcript.jsonl");
    let mal_f = mal_logs.join("transcript_full.jsonl");
    let m0 = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","created_at":"2026-12-06T21:00:00Z","content":"malprompt"});
    let m1 = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:01Z","model":"test-model","content":"m1"});
    let m2 = json!({"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:02Z","content":"m2"});
    let m3_c = json!({"step_index":3,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:03Z","content":"shortm3","truncated_fields":["content"]});
    let m3_f = json!({"step_index":3,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:03Z","content":"expandedm3"});
    let m4_c = json!({"step_index":4,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:04Z","content":"shortm4","truncated_fields":["content"]});
    let m4_f = json!({"step_index":4,"type":"PLANNER_RESPONSE","source":"MODEL","created_at":"2026-12-06T21:00:04Z","content":"expandedm4"});
    lines(&mal_c, &[m0.clone(), m1.clone()], false);
    lines(&mal_f, &[m0, m1, m3_f], false);
    assert_eq!(fixture.sync()["changed"], 1);
    lines(&mal_c, &[m2], true);
    fs::OpenOptions::new()
        .append(true)
        .open(&mal_c)
        .unwrap()
        .write_all(b"{bad json\n")
        .unwrap();
    lines(&mal_c, &[m3_c, m4_c], true);
    lines(&mal_f, &[m4_f], true);
    let mal_out = fixture.sync();
    assert_eq!(mal_out["changed"], 1);
    assert_eq!(mal_out["coverage"]["antigravity"]["status"], "partial");
    assert_eq!(matches(&con, "expandedm3"), 1);
    assert_eq!(matches(&con, "expandedm4"), 1);
}

#[cfg(unix)]
#[test]
fn stat_first_claude_detects_scope_repo_branch_redacted_cwd_multihost_and_revision() {
    let fixture = Fixture::new();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let backdate = |p: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
    };

    let repo_dir = fixture.path("work/repo-alpha");
    fs::create_dir_all(&repo_dir).unwrap();
    let s1 = fixture.path(".claude/projects/sample/scope-s1.jsonl");
    lines(
        &s1,
        &[json!({
            "type": "user",
            "uuid": "u-s1",
            "timestamp": "2026-12-06T21:00:00Z",
            "cwd": repo_dir.to_string_lossy(),
            "gitBranch": "feature-x",
            "message": {"content": "hello scope"}
        })],
        false,
    );
    backdate(&s1);

    let secret_seg = ["ghp_", &"x".repeat(36)].concat();
    let secret_cwd = format!("/work/{secret_seg}/proj");
    let s2 = fixture.path(".claude/projects/sample/scope-s2.jsonl");
    lines(
        &s2,
        &[json!({
            "type": "user",
            "uuid": "u-s2",
            "timestamp": "2026-12-06T21:00:01Z",
            "cwd": secret_cwd,
            "message": {"content": "hello redacted cwd"}
        })],
        false,
    );
    backdate(&s2);

    let scope_path = fixture.path("scope.toml");
    fs::write(
        &scope_path,
        "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"personal\"\nrepo = [\"^repo-alpha$\"]\n",
    )
    .unwrap();
    let sync_scoped = || -> Value {
        serde_json::from_str(&fixture.ok(&[
            "sync-db",
            "--scope-config",
            scope_path.to_str().unwrap(),
        ]))
        .unwrap()
    };

    assert_eq!(sync_scoped()["changed"], 2);
    let con = fixture.db();
    let scope_of = |sid: &str| -> String {
        con.query_row(
            "SELECT scope FROM sessions WHERE session_id=?",
            [sid],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(scope_of("scope-s1"), "unknown");
    assert_eq!(sync_scoped()["changed"], 0);

    fs::create_dir_all(repo_dir.join(".git")).unwrap();
    assert_eq!(sync_scoped()["changed"], 1);
    assert_eq!(scope_of("scope-s1"), "personal");
    assert_eq!(
        con.query_row(
            "SELECT repo FROM sessions WHERE session_id='scope-s1'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "repo-alpha"
    );
    assert_eq!(sync_scoped()["changed"], 0);

    fs::write(
        &scope_path,
        "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"company\"\nbranch = [\"^feature-x$\"]\n",
    )
    .unwrap();
    assert_eq!(sync_scoped()["changed"], 1);
    assert_eq!(scope_of("scope-s1"), "company");
    assert_eq!(sync_scoped()["changed"], 0);

    fs::write(
        &scope_path,
        format!(
            "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"company\"\nbranch = [\"^feature-x$\"]\n[[rule]]\nscope = \"fleet\"\npath = [\"{secret_seg}\"]\n"
        ),
    )
    .unwrap();
    assert_eq!(sync_scoped()["changed"], 1);
    assert_eq!(scope_of("scope-s2"), "fleet");

    assert_eq!(fixture.sync()["changed"], 2);
    assert_eq!(scope_of("scope-s1"), "unknown");
    assert_eq!(scope_of("scope-s2"), "unknown");
    assert_eq!(fixture.sync()["changed"], 0);

    let old_ver: String = con
        .query_row(
            "SELECT source_version FROM watermarks WHERE session_id='scope-s1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let downgraded = format!(
        "v1:{}",
        old_ver.split_once(':').map_or(old_ver.as_str(), |(_, b)| b)
    );
    con.execute(
        "UPDATE watermarks SET source_version=? WHERE session_id='scope-s1'",
        [&downgraded],
    )
    .unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    let upgraded: String = con
        .query_row(
            "SELECT source_version FROM watermarks WHERE session_id='scope-s1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(upgraded, old_ver);

    con.execute(
        "INSERT INTO session_hosts VALUES('scope-s1','newer-host','other-key','2099-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    con.execute(
        "UPDATE sessions SET host='newer-host', cwd='/other/place', branch='other' WHERE session_id='scope-s1'",
        [],
    )
    .unwrap();
    fs::write(
        &scope_path,
        "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"company\"\nbranch = [\"^feature-x$\"]\n",
    )
    .unwrap();
    assert_eq!(sync_scoped()["changed"], 1);
    let wm_scope: String = con
        .query_row(
            "SELECT scope FROM watermarks WHERE session_id='scope-s1' AND host='sample-host'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(wm_scope, "company");
}

#[cfg(unix)]
#[test]
fn stat_first_preserves_dedupe_subagents_malformed_and_antigravity_summary_removal() {
    let fixture = Fixture::new();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let backdate = |p: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
    };

    let home_a = fixture.path(".claude/projects/sample/dup-session.jsonl");
    let home_b = fixture.path(".claude-alt/projects/sample/dup-session.jsonl");
    lines(
        &home_a,
        &[json!({
            "type": "user",
            "uuid": "da-1",
            "timestamp": "2026-12-06T21:00:00Z",
            "cwd": "/work/sample",
            "message": {"content": "winneralpha first copy"}
        })],
        false,
    );
    lines(
        &home_b,
        &[json!({
            "type": "user",
            "uuid": "db-1",
            "timestamp": "2026-12-06T21:00:00Z",
            "cwd": "/work/sample",
            "message": {"content": "small"}
        })],
        false,
    );
    let sub1 = fixture.path(".claude/projects/sample/dup-session/subagents/agent-subone.jsonl");
    let wfsub = fixture
        .path(".claude/projects/sample/dup-session/subagents/workflows/wf1/agent-wfsubone.jsonl");
    lines(
        &sub1,
        &[json!({
            "type": "user",
            "uuid": "sub-1",
            "timestamp": "2026-12-06T21:01:00Z",
            "cwd": "/work/sample",
            "message": {"content": "subagentmarker"}
        })],
        false,
    );
    lines(
        &wfsub,
        &[json!({
            "type": "user",
            "uuid": "wf-1",
            "timestamp": "2026-12-06T21:02:00Z",
            "cwd": "/work/sample",
            "message": {"content": "workflowsubmarker"}
        })],
        false,
    );
    for p in [&home_a, &home_b, &sub1, &wfsub] {
        backdate(p);
    }

    let first = fixture.sync();
    assert_eq!(first["changed"], 3);
    assert_eq!(first["coverage"]["claude"]["sessions"], 3);
    let con = fixture.db();
    assert_eq!(matches(&con, "winneralpha"), 1);
    assert_eq!(matches(&con, "subagentmarker"), 1);
    assert_eq!(matches(&con, "workflowsubmarker"), 1);
    assert_eq!(fixture.sync()["changed"], 0);

    lines(
        &home_b,
        &[json!({
            "type": "user",
            "uuid": "db-2",
            "timestamp": "2026-12-06T21:05:00Z",
            "cwd": "/work/sample",
            "message": {"content": "winnerbravo overtaken in alt home with extra length"}
        })],
        true,
    );
    backdate(&home_b);
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&con, "winnerbravo"), 1);
    assert_eq!(matches(&con, "winneralpha"), 0);
    assert_eq!(fixture.sync()["changed"], 0);

    fs::remove_file(&home_b).unwrap();
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(matches(&con, "winneralpha"), 1);
    assert_eq!(matches(&con, "winnerbravo"), 0);

    let bad = fixture.path(".claude/projects/sample/malformed-s.jsonl");
    lines(
        &bad,
        &[json!({
            "type": "user",
            "uuid": "mal-1",
            "timestamp": "2026-12-06T21:00:00Z",
            "cwd": "/work/sample",
            "message": {"content": "validline"}
        })],
        false,
    );
    fs::OpenOptions::new()
        .append(true)
        .open(&bad)
        .unwrap()
        .write_all(b"{corrupt json line\n")
        .unwrap();
    backdate(&bad);
    let mal_first = fixture.sync();
    assert_eq!(mal_first["changed"], 1);
    assert_eq!(mal_first["coverage"]["claude"]["status"], "partial");
    let mal_second = fixture.sync();
    assert_eq!(mal_second["changed"], 0);
    assert_eq!(mal_second["coverage"]["claude"]["status"], "partial");

    let ag_home = fixture.path(".gemini/antigravity-cli");
    let ag_log = ag_home.join("brain/ag-sum/.system_generated/logs/transcript.jsonl");
    lines(
        &ag_log,
        &[json!({
            "step_index": 0,
            "type": "USER_INPUT",
            "source": "USER_EXPLICIT",
            "created_at": "2026-12-06T21:00:00Z",
            "content": "agprompt"
        })],
        false,
    );
    backdate(&ag_log);
    let sum_db = fixture.source(
        ".gemini/antigravity-cli/conversation_summaries.db",
        "CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, workspace_uris TEXT, last_modified_time TEXT, parent_conversation_id TEXT, status TEXT);
         INSERT INTO conversation_summaries VALUES('ag-sum','SummaryTitle',NULL,NULL,'2026-12-10T12:00:00Z',NULL,'completed');",
    );
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(
        con.query_row(
            "SELECT title FROM sessions WHERE session_id='ag-sum'",
            [],
            |r| r.get::<_, Option<String>>(0)
        )
        .unwrap(),
        Some("SummaryTitle".into())
    );
    assert_eq!(fixture.sync()["changed"], 0);

    sum_db
        .execute(
            "DELETE FROM conversation_summaries WHERE conversation_id='ag-sum'",
            [],
        )
        .unwrap();
    drop(sum_db);
    assert_eq!(fixture.sync()["changed"], 1);
    assert_eq!(
        con.query_row(
            "SELECT title FROM sessions WHERE session_id='ag-sum'",
            [],
            |r| r.get::<_, Option<String>>(0)
        )
        .unwrap(),
        None
    );

    let mut before = events(&con);
    before.sort();
    let full_out: Value = serde_json::from_str(&fixture.ok(&["sync-db", "--full"])).unwrap();
    assert_eq!(full_out["changed"], 5);
    let mut after = events(&con);
    after.sort();
    assert_eq!(after, before);
    fts_integrity(&con);
}

#[cfg(unix)]
#[test]
fn malformed_jsonl_preserves_stat_and_detects_same_size_early_repair() {
    let fixture = Fixture::new();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let backdate = |p: &Path, offset_secs: u64| {
        fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old_time + std::time::Duration::from_secs(offset_secs))
            .unwrap();
    };
    let pad = "z".repeat(7000);

    let claude_path = fixture.path(".claude/projects/sample/repair-claude.jsonl");
    fs::create_dir_all(claude_path.parent().unwrap()).unwrap();
    let claude_good_line = serde_json::to_string(&json!({
        "type": "user",
        "uuid": "rc-2",
        "timestamp": "2026-12-06T21:00:01Z",
        "cwd": "/work/sample",
        "message": {"content": "clauderepairedneedle"}
    }))
    .unwrap();
    let claude_bad_line = format!("X{}", &claude_good_line[1..]);
    let claude_head = serde_json::to_string(&json!({
        "type": "user",
        "uuid": "rc-1",
        "timestamp": "2026-12-06T21:00:00Z",
        "cwd": "/work/sample",
        "message": {"content": "claudebeforeneedle"}
    }))
    .unwrap();
    let claude_tail = serde_json::to_string(&json!({
        "type": "assistant",
        "uuid": "rc-3",
        "timestamp": "2026-12-06T21:00:02Z",
        "message": {"content": [{"type": "text", "text": pad}]}
    }))
    .unwrap();
    let claude_broken = format!("{claude_head}\n{claude_bad_line}\n{claude_tail}\n");
    let claude_repaired = format!("{claude_head}\n{claude_good_line}\n{claude_tail}\n");
    assert_eq!(claude_broken.len(), claude_repaired.len());
    assert_eq!(
        &claude_broken.as_bytes()[claude_broken.len() - 4096..],
        &claude_repaired.as_bytes()[claude_repaired.len() - 4096..]
    );
    fs::write(&claude_path, &claude_broken).unwrap();
    backdate(&claude_path, 0);

    let codex_path = fixture.path(".codex/sessions/2026/12/06/rollout-repair-codex.jsonl");
    fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
    let codex_meta = serde_json::to_string(&json!({
        "timestamp": "2026-12-06T21:00:00Z",
        "type": "session_meta",
        "payload": {"id": "repair-codex", "cwd": "/work/sample"}
    }))
    .unwrap();
    let codex_good_line = serde_json::to_string(&json!({
        "timestamp": "2026-12-06T21:00:01Z",
        "type": "response_item",
        "payload": {"type": "message", "role": "user", "content": [{"text": "codexrepairedneedle"}]}
    }))
    .unwrap();
    let codex_bad_line = format!("X{}", &codex_good_line[1..]);
    let codex_tail = serde_json::to_string(&json!({
        "timestamp": "2026-12-06T21:00:02Z",
        "type": "response_item",
        "payload": {"type": "message", "role": "assistant", "content": [{"text": pad}]}
    }))
    .unwrap();
    let codex_broken = format!("{codex_meta}\n{codex_bad_line}\n{codex_tail}\n");
    let codex_repaired = format!("{codex_meta}\n{codex_good_line}\n{codex_tail}\n");
    assert_eq!(codex_broken.len(), codex_repaired.len());
    assert_eq!(
        &codex_broken.as_bytes()[codex_broken.len() - 4096..],
        &codex_repaired.as_bytes()[codex_repaired.len() - 4096..]
    );
    fs::write(&codex_path, &codex_broken).unwrap();
    backdate(&codex_path, 0);

    let first = fixture.sync();
    assert_eq!(first["changed"], 2);
    assert_eq!(first["coverage"]["claude"]["status"], "partial");
    assert_eq!(first["coverage"]["codex"]["status"], "partial");
    let con = fixture.db();
    assert_eq!(matches(&con, "clauderepairedneedle"), 0);
    assert_eq!(matches(&con, "codexrepairedneedle"), 0);
    let stat_rows: Vec<(String, i64)> = {
        let mut stmt = con
            .prepare(
                "SELECT w.session_id, s.stat_skip_ok
                 FROM watermarks w
                 JOIN source_stats s ON s.source_key = w.source_key
                 ORDER BY w.session_id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        stat_rows,
        vec![
            ("repair-claude".to_owned(), -1),
            ("repair-codex".to_owned(), -1),
        ]
    );

    let second = fixture.sync();
    assert_eq!(second["changed"], 0);
    assert_eq!(second["coverage"]["claude"]["status"], "partial");

    fs::write(&claude_path, &claude_repaired).unwrap();
    backdate(&claude_path, 60);
    fs::write(&codex_path, &codex_repaired).unwrap();
    backdate(&codex_path, 60);

    let third = fixture.sync();
    assert_eq!(third["changed"], 2);
    assert_eq!(third["coverage"]["claude"]["status"], "read");
    assert_eq!(third["coverage"]["codex"]["status"], "read");
    assert_eq!(matches(&con, "clauderepairedneedle"), 1);
    assert_eq!(matches(&con, "codexrepairedneedle"), 1);
    let claude_skip_ok: i64 = con
        .query_row(
            "SELECT s.stat_skip_ok FROM watermarks w
             JOIN source_stats s ON s.source_key = w.source_key
             WHERE w.session_id='repair-claude'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(claude_skip_ok, 1);

    let fourth = fixture.sync();
    assert_eq!(fourth["changed"], 0);
    assert_eq!(fourth["coverage"]["claude"]["status"], "read");
    assert_eq!(fourth["coverage"]["codex"]["status"], "read");
    fts_integrity(&con);
}

#[cfg(unix)]
#[test]
fn legacy_cache_upgrade_corrects_stale_scope_and_cwd_and_preserves_malformed_diagnostics() {
    let fixture = Fixture::new();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let backdate = |p: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
    };
    let downgrade_source_stats_to_0510 = |con: &Connection| {
        con.execute_batch(
            "CREATE TABLE source_stats_legacy(
                source_key TEXT PRIMARY KEY,
                size INTEGER NOT NULL,
                mtime_ns INTEGER NOT NULL,
                dev INTEGER NOT NULL,
                ino INTEGER NOT NULL,
                ctime_ns INTEGER NOT NULL,
                full_size INTEGER,
                full_mtime_ns INTEGER,
                full_dev INTEGER,
                full_ino INTEGER,
                full_ctime_ns INTEGER,
                full_tail_hash TEXT,
                max_step_index INTEGER
            );
            INSERT INTO source_stats_legacy
            SELECT source_key,size,mtime_ns,dev,ino,ctime_ns,full_size,full_mtime_ns,
                   full_dev,full_ino,full_ctime_ns,full_tail_hash,max_step_index
            FROM source_stats;
            DROP TABLE source_stats;
            ALTER TABLE source_stats_legacy RENAME TO source_stats;",
        )
        .unwrap();
    };

    let clean = fixture.path(".claude/projects/sample/clean-legacy.jsonl");
    lines(
        &clean,
        &[json!({
            "type": "user",
            "uuid": "lg-1",
            "timestamp": "2026-12-06T21:00:00Z",
            "cwd": "/work/personal/app",
            "message": {"content": "cleanlegacy"}
        })],
        false,
    );
    let bad = fixture.path(".claude/projects/sample/bad-legacy.jsonl");
    lines(
        &bad,
        &[json!({
            "type": "user",
            "uuid": "lg-2",
            "timestamp": "2026-12-06T21:00:01Z",
            "cwd": "/work/personal/app",
            "message": {"content": "badlegacy"}
        })],
        false,
    );
    fs::OpenOptions::new()
        .append(true)
        .open(&bad)
        .unwrap()
        .write_all(b"{corrupt legacy json\n")
        .unwrap();
    let poisoned = fixture.path(".claude/projects/sample/poisoned-legacy.jsonl");
    lines(
        &poisoned,
        &[json!({
            "type": "user",
            "uuid": "lg-3",
            "timestamp": "2026-12-06T21:00:02Z",
            "cwd": "/work/company/app",
            "message": {"content": "poisonedlegacy"}
        })],
        false,
    );
    for p in [&clean, &bad, &poisoned] {
        backdate(p);
    }

    let scope_path = fixture.path("scope.toml");
    fs::write(
        &scope_path,
        "schema = 1\ndefault = \"personal\"\n[[rule]]\nscope = \"company\"\npath = [\"/work/company\"]\n",
    )
    .unwrap();
    let sync_scoped = || -> Value {
        serde_json::from_str(&fixture.ok(&[
            "sync-db",
            "--scope-config",
            scope_path.to_str().unwrap(),
        ]))
        .unwrap()
    };

    let init = sync_scoped();
    assert_eq!(init["changed"], 3);
    assert_eq!(init["coverage"]["claude"]["status"], "partial");

    let con = fixture.db();
    let rev_before = |sid: &str| -> i64 {
        con.query_row(
            "SELECT coalesce(max(revision),0) FROM delta_log WHERE session_id=?",
            [sid],
            |r| r.get(0),
        )
        .unwrap()
    };
    let clean_rev = rev_before("clean-legacy");
    let bad_rev = rev_before("bad-legacy");

    con.execute(
        "UPDATE sessions SET scope='personal', cwd=NULL WHERE session_id='poisoned-legacy'",
        [],
    )
    .unwrap();
    con.execute(
        "UPDATE events SET scope='personal' WHERE session_id='poisoned-legacy'",
        [],
    )
    .unwrap();
    con.execute(
        "UPDATE watermarks SET scope='personal' WHERE session_id='poisoned-legacy'",
        [],
    )
    .unwrap();
    downgrade_source_stats_to_0510(&con);

    let upgraded = sync_scoped();
    assert_eq!(upgraded["changed"], 1);
    assert_eq!(upgraded["coverage"]["claude"]["status"], "partial");
    assert_eq!(rev_before("clean-legacy"), clean_rev);
    assert_eq!(rev_before("bad-legacy"), bad_rev);

    let poisoned_scope: String = con
        .query_row(
            "SELECT scope FROM sessions WHERE session_id='poisoned-legacy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let poisoned_bad_events: i64 = con
        .query_row(
            "SELECT count(*) FROM events WHERE session_id='poisoned-legacy' AND scope!='company'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(poisoned_scope, "company");
    assert_eq!(poisoned_bad_events, 0);

    let skip_flag = |sid: &str| -> i64 {
        con.query_row(
            "SELECT s.stat_skip_ok FROM watermarks w
             JOIN source_stats s ON s.source_key = w.source_key
             WHERE w.session_id=?",
            [sid],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(skip_flag("clean-legacy"), 1);
    assert_eq!(skip_flag("poisoned-legacy"), 1);
    assert_eq!(skip_flag("bad-legacy"), 0);

    let repeat = sync_scoped();
    assert_eq!(repeat["changed"], 0);
    assert_eq!(repeat["coverage"]["claude"]["status"], "partial");
    assert_eq!(rev_before("clean-legacy"), clean_rev);
    assert_eq!(rev_before("bad-legacy"), bad_rev);

    let stale_cwd = fixture.path(".claude/projects/sample/stale-cwd-legacy.jsonl");
    lines(
        &stale_cwd,
        &[json!({
            "type": "user",
            "uuid": "lg-4",
            "timestamp": "2026-12-06T21:00:03Z",
            "cwd": "/work/company/other",
            "message": {"content": "stalecwdlegacy"}
        })],
        false,
    );
    backdate(&stale_cwd);
    assert_eq!(fixture.sync()["changed"], 4);
    con.execute(
        "UPDATE sessions SET cwd=NULL WHERE session_id='stale-cwd-legacy'",
        [],
    )
    .unwrap();
    downgrade_source_stats_to_0510(&con);

    assert_eq!(fixture.sync()["changed"], 1);
    let repaired_cwd: Option<String> = con
        .query_row(
            "SELECT cwd FROM sessions WHERE session_id='stale-cwd-legacy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(repaired_cwd.as_deref(), Some("/work/company/other"));

    let scoped_after = sync_scoped();
    assert_eq!(scoped_after["changed"], 4);
    let stale_cwd_scope: String = con
        .query_row(
            "SELECT scope FROM sessions WHERE session_id='stale-cwd-legacy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale_cwd_scope, "company");
    fts_integrity(&con);
}

#[cfg(unix)]
#[test]
fn claude_workflow_ignores_non_regular_files_including_fifo() {
    let fixture = Fixture::new();
    let main_log = fixture.path(".claude/projects/sample/wf-parent.jsonl");
    let wf_dir = fixture.path(".claude/projects/sample/wf-parent/subagents/workflows/wf1");
    let good_wf = wf_dir.join("agent-goodwf.jsonl");
    let fifo_wf = wf_dir.join("agent-fifo.jsonl");
    let dir_wf = wf_dir.join("agent-dir.jsonl");

    lines(
        &main_log,
        &[json!({
            "type": "user",
            "uuid": "wfp-1",
            "timestamp": "2026-12-06T21:00:00Z",
            "cwd": "/work/sample",
            "message": {"content": "wfparentprompt"}
        })],
        false,
    );
    lines(
        &good_wf,
        &[json!({
            "type": "user",
            "uuid": "wfg-1",
            "timestamp": "2026-12-06T21:01:00Z",
            "cwd": "/work/sample",
            "message": {"content": "wfgoodprompt"}
        })],
        false,
    );
    fs::create_dir_all(&dir_wf).unwrap();
    let status = Command::new("mkfifo").arg(&fifo_wf).status().unwrap();
    assert!(status.success());

    let out = fixture.sync();
    assert_eq!(out["changed"], 2);
    assert_eq!(out["coverage"]["claude"]["sessions"], 2);
    assert_eq!(out["coverage"]["claude"]["status"], "read");
    let con = fixture.db();
    assert_eq!(matches(&con, "wfparentprompt"), 1);
    assert_eq!(matches(&con, "wfgoodprompt"), 1);
    assert_eq!(fixture.sync()["changed"], 0);
    fts_integrity(&con);
}

#[cfg(unix)]
#[test]
fn redacted_claude_minimal_scope_check_tracks_scope_repo_subagents_edits_and_malformed() {
    let fixture = Fixture::new();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let backdate = |p: &Path, offset_secs: u64| {
        fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old_time + std::time::Duration::from_secs(offset_secs))
            .unwrap();
    };

    let secret_cwd_seg = ["ghp_", &"a".repeat(36)].concat();
    let secret_branch_seg = ["ghp_", &"b".repeat(36)].concat();
    let repo_dir = fixture.path(&format!("work/{secret_cwd_seg}/repo-redacted"));
    fs::create_dir_all(&repo_dir).unwrap();
    let filler = "m".repeat(4096);

    let main_cwd = fixture.path(".claude/projects/sample/redacted-main-cwd.jsonl");
    let mut main_cwd_rows = vec![
        json!({"type": "file-history-snapshot", "timestamp": "2026-12-06T21:00:00Z"}),
        json!({
            "type": "user",
            "uuid": "rmc-0",
            "timestamp": "2026-12-06T21:00:01Z",
            "cwd": "",
            "message": {"content": "falsy cwd first"}
        }),
        json!({
            "type": "user",
            "uuid": "rmc-1",
            "timestamp": "2026-12-06T21:00:02Z",
            "cwd": repo_dir.to_string_lossy(),
            "gitBranch": "main",
            "message": {"content": "redactedmaincwdneedle"}
        }),
    ];
    for i in 0..140 {
        main_cwd_rows.push(json!({
            "type": "assistant",
            "uuid": format!("rmc-pad-{i}"),
            "timestamp": "2026-12-06T21:00:03Z",
            "message": {"content": [{"type": "text", "text": filler}]}
        }));
    }
    lines(&main_cwd, &main_cwd_rows, false);

    let main_branch = fixture.path(".claude/projects/sample/redacted-main-branch.jsonl");
    let mut main_branch_rows = vec![json!({
        "type": "user",
        "uuid": "rmb-1",
        "timestamp": "2026-12-06T21:01:00Z",
        "cwd": "/work/plain-dir",
        "gitBranch": format!("feat/{secret_branch_seg}"),
        "message": {"content": "redactedmainbranchneedle"}
    })];
    for i in 0..140 {
        main_branch_rows.push(json!({
            "type": "assistant",
            "uuid": format!("rmb-pad-{i}"),
            "timestamp": "2026-12-06T21:01:01Z",
            "message": {"content": [{"type": "text", "text": filler}]}
        }));
    }
    lines(&main_branch, &main_branch_rows, false);

    let sub_cwd =
        fixture.path(".claude/projects/sample/redacted-main-cwd/subagents/agent-redactedsub.jsonl");
    lines(
        &sub_cwd,
        &[
            json!({
                "type": "user",
                "uuid": "rsub-1",
                "timestamp": "2026-12-06T21:02:00Z",
                "cwd": repo_dir.to_string_lossy(),
                "gitBranch": "main",
                "message": {"content": "redactedsubneedle"}
            }),
            json!({
                "type": "assistant",
                "uuid": "rsub-2",
                "timestamp": "2026-12-06T21:02:01Z",
                "message": {"content": [{"type": "text", "text": filler}]}
            }),
        ],
        false,
    );

    let wf_branch = fixture.path(
        ".claude/projects/sample/redacted-main-cwd/subagents/workflows/wf1/agent-redactedwf.jsonl",
    );
    lines(
        &wf_branch,
        &[json!({
            "type": "user",
            "uuid": "rwf-1",
            "timestamp": "2026-12-06T21:03:00Z",
            "cwd": "/work/plain-dir",
            "gitBranch": format!("wf/{secret_branch_seg}"),
            "message": {"content": "redactedwfneedle"}
        })],
        false,
    );

    let bad_redacted = fixture.path(".claude/projects/sample/redacted-malformed.jsonl");
    lines(
        &bad_redacted,
        &[json!({
            "type": "user",
            "uuid": "rbad-1",
            "timestamp": "2026-12-06T21:04:00Z",
            "cwd": repo_dir.to_string_lossy(),
            "message": {"content": "redactedbadneedle"}
        })],
        false,
    );
    fs::OpenOptions::new()
        .append(true)
        .open(&bad_redacted)
        .unwrap()
        .write_all(b"{corrupt redacted line\n")
        .unwrap();

    for p in [&main_cwd, &main_branch, &sub_cwd, &wf_branch, &bad_redacted] {
        backdate(p, 0);
    }

    let scope_path = fixture.path("scope.toml");
    fs::write(
        &scope_path,
        "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"personal\"\nrepo = [\"^repo-redacted$\"]\n",
    )
    .unwrap();
    let sync_scoped = || -> Value {
        serde_json::from_str(&fixture.ok(&[
            "sync-db",
            "--scope-config",
            scope_path.to_str().unwrap(),
        ]))
        .unwrap()
    };

    let init = sync_scoped();
    assert_eq!(init["changed"], 5);
    assert_eq!(init["coverage"]["claude"]["status"], "partial");

    let con = fixture.db();
    let scope_of = |sid: &str| -> String {
        con.query_row(
            "SELECT scope FROM sessions WHERE session_id=?",
            [sid],
            |r| r.get(0),
        )
        .unwrap()
    };
    let raw_leaks: i64 = con
        .query_row(
            "SELECT count(*) FROM sessions WHERE coalesce(cwd,'') LIKE ?1 OR coalesce(branch,'') LIKE ?2",
            rusqlite::params![format!("%{secret_cwd_seg}%"), format!("%{secret_branch_seg}%")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw_leaks, 0);

    let stored_cwd: String = con
        .query_row(
            "SELECT cwd FROM sessions WHERE session_id='redacted-main-cwd'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(stored_cwd.contains("[LORE-REDACTED:"));
    let stored_branch: String = con
        .query_row(
            "SELECT branch FROM sessions WHERE session_id='redacted-main-branch'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(stored_branch.contains("[LORE-REDACTED:"));

    let skip_flag = |sid: &str| -> i64 {
        con.query_row(
            "SELECT s.stat_skip_ok FROM watermarks w
             JOIN source_stats s ON s.source_key = w.source_key
             WHERE w.session_id=?",
            [sid],
            |r| r.get(0),
        )
        .unwrap()
    };
    for sid in [
        "redacted-main-cwd",
        "redacted-main-branch",
        "redactedsub",
        "redactedwf",
    ] {
        assert_eq!(skip_flag(sid), 1, "{sid}");
    }
    assert_eq!(skip_flag("redacted-malformed"), -1);

    let max_rev_before: i64 = con
        .query_row("SELECT coalesce(max(revision),0) FROM delta_log", [], |r| {
            r.get(0)
        })
        .unwrap();
    let idle = sync_scoped();
    assert_eq!(idle["changed"], 0);
    assert_eq!(idle["coverage"]["claude"]["status"], "partial");
    let max_rev_after: i64 = con
        .query_row("SELECT coalesce(max(revision),0) FROM delta_log", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(max_rev_after, max_rev_before);

    fs::create_dir_all(repo_dir.join(".git")).unwrap();
    let after_git = sync_scoped();
    assert_eq!(after_git["changed"], 3);
    assert_eq!(scope_of("redacted-main-cwd"), "personal");
    assert_eq!(scope_of("redactedsub"), "personal");
    assert_eq!(scope_of("redacted-malformed"), "personal");
    assert_eq!(scope_of("redacted-main-branch"), "unknown");
    assert_eq!(scope_of("redactedwf"), "unknown");
    assert_eq!(
        con.query_row(
            "SELECT repo FROM sessions WHERE session_id='redacted-main-cwd'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap(),
        "repo-redacted"
    );
    assert_eq!(sync_scoped()["changed"], 0);

    fs::write(
        &scope_path,
        format!(
            "schema = 1\ndefault = \"unknown\"\n\
             [[rule]]\nscope = \"fleet\"\npath = [\"{secret_cwd_seg}\"]\n\
             [[rule]]\nscope = \"company\"\nbranch = [\"{secret_branch_seg}\"]\n"
        ),
    )
    .unwrap();
    let after_rules = sync_scoped();
    assert_eq!(after_rules["changed"], 5);
    assert_eq!(scope_of("redacted-main-cwd"), "fleet");
    assert_eq!(scope_of("redactedsub"), "fleet");
    assert_eq!(scope_of("redacted-malformed"), "fleet");
    assert_eq!(scope_of("redacted-main-branch"), "company");
    assert_eq!(scope_of("redactedwf"), "company");
    assert_eq!(sync_scoped()["changed"], 0);

    lines(
        &main_cwd,
        &[json!({
            "type": "user",
            "uuid": "rmc-appended",
            "timestamp": "2026-12-06T21:10:00Z",
            "cwd": repo_dir.to_string_lossy(),
            "message": {"content": "redactedappendedturnneedle"}
        })],
        true,
    );
    backdate(&main_cwd, 60);
    let after_append = sync_scoped();
    assert_eq!(after_append["changed"], 1);
    assert_eq!(matches(&con, "redactedappendedturnneedle"), 1);
    assert_eq!(sync_scoped()["changed"], 0);

    let raw_leaks_after: i64 = con
        .query_row(
            "SELECT count(*) FROM sessions WHERE coalesce(cwd,'') LIKE ?1 OR coalesce(branch,'') LIKE ?2",
            rusqlite::params![format!("%{secret_cwd_seg}%"), format!("%{secret_branch_seg}%")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw_leaks_after, 0);
    fts_integrity(&con);
}

#[test]
fn sync_db_reports_a_locked_store_as_locked_and_rejects_a_foreign_one() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.path("cache")).unwrap();
    let holder = fixture.db();
    holder
        .execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO meta VALUES ('schema_version','1');
             BEGIN EXCLUSIVE; INSERT INTO meta VALUES ('pending','1');",
        )
        .unwrap();
    let locked = fixture.run(&["sync-db"]);
    let stderr = String::from_utf8_lossy(&locked.stderr);
    assert!(!locked.status.success());
    assert!(
        !stderr.contains("not a normalized traces store"),
        "{stderr}"
    );
    assert!(stderr.contains("locked"), "{stderr}");
    holder.execute_batch("ROLLBACK").unwrap();

    holder
        .execute_batch("DROP TABLE meta; CREATE TABLE other(x)")
        .unwrap();
    let foreign = fixture.run(&["sync-db"]);
    let stderr = String::from_utf8_lossy(&foreign.stderr);
    assert!(!foreign.status.success());
    assert!(stderr.contains("not a normalized traces store"), "{stderr}");

    holder
        .execute_batch("DROP TABLE other; CREATE TABLE sqliteArchive(x)")
        .unwrap();
    let lookalike = fixture.run(&["sync-db"]);
    let stderr = String::from_utf8_lossy(&lookalike.stderr);
    assert!(!lookalike.status.success());
    assert!(stderr.contains("not a normalized traces store"), "{stderr}");
    let tables: i64 = holder
        .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tables, 1);
}

#[test]
fn sync_db_initializes_a_store_another_writer_switched_to_wal_before_its_schema() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.path("cache")).unwrap();
    let mode: String = fixture
        .db()
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    assert!(
        fs::metadata(fixture.path("cache/traces.sqlite"))
            .unwrap()
            .len()
            > 0
    );
    fixture.sync();
    let version: String = fixture
        .db()
        .query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(version, "2");
}

#[test]
fn codex_replay_exports_native_command_with_unchanged_output() {
    let fixture = Fixture::new();
    let mut rows = codex_records();
    rows[2]["payload"]["item"]["command"] =
        json!(["sh", "-c", "echo native_marker credential=aliasTest-12345"]);
    lines(&fixture.path(ROLLOUT), &rows, false);
    fixture.sync();
    let cursor = fixture.path("cursor.json");
    let export = ["export-delta", "--cursor", cursor.to_str().unwrap()];
    fixture.ok(&export);
    fixture
        .db()
        .execute(
            "UPDATE events SET tool_input=NULL WHERE kind='item_completed'",
            [],
        )
        .unwrap();
    fixture.ok(&["sync-db", "--full"]);
    let result = fixture.ok(&export);
    assert!(!result.contains("aliasTest-12345"));
    let ops: Vec<Value> = result
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let replacement = ops.iter().find(|op| op["op"] == "events_replace").unwrap();
    let hit = replacement["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "item_completed")
        .unwrap();
    let text = hit["text"].as_str().unwrap();
    assert!(text.contains("native_marker"), "{hit}");
    assert!(text.ends_with("Output:\noldindexword"));
    assert!(text.contains("REDACTED"));
    assert_eq!(fixture.sync()["changed"], 0);
    let output: String = fixture
        .db()
        .query_row(
            "SELECT text FROM events WHERE kind='item_completed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(output, "oldindexword");
}

#[test]
fn a_renumbered_volume_does_not_reparse_unchanged_sources() {
    let fixture = Fixture::new();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let backdate = |p: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
    };
    let claude = fixture.path(".claude/projects/sample/renumbered.jsonl");
    lines(
        &claude,
        &[json!({
            "type": "user",
            "uuid": "u-renumbered",
            "timestamp": "2026-12-06T21:00:00Z",
            "cwd": "/work/sample",
            "message": {"content": "renumberedword"}
        })],
        false,
    );
    backdate(&claude);
    let rollout = fixture.path(ROLLOUT);
    lines(&rollout, &codex_records(), false);
    backdate(&rollout);
    assert_eq!(fixture.sync()["changed"], 2);
    assert_eq!(fixture.sync()["changed"], 0);

    let con = fixture.db();
    let revision = |con: &Connection| -> i64 {
        con.query_row("SELECT coalesce(max(revision),0) FROM delta_log", [], |r| {
            r.get(0)
        })
        .unwrap()
    };
    let before = revision(&con);
    con.execute(
        "UPDATE source_stats SET dev=dev+7, full_dev=CASE WHEN full_dev IS NULL THEN NULL ELSE full_dev+7 END",
        [],
    )
    .unwrap();
    assert_eq!(fixture.sync()["changed"], 0);
    assert_eq!(revision(&con), before);
    assert_eq!(matches(&con, "renumberedword"), 1);
    assert_eq!(matches(&con, "oldindexword"), 1);
}
