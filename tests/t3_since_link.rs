//! `--since` keeps the T3 link on a provider session that is active in the
//! window even when the T3 thread's last user message is older, as with a
//! long unattended run. A T3 thread whose provider session is outside the
//! window, that names no provider session, or that has no date and links
//! to nothing, still drops out.
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

const NOW: &str = "2026-11-10T12:00:00Z";
// Claude sessions the T3 threads ran.
const BUSY: &str = "bbbbbbbb-0000-4000-8000-000000000001";
const IDLE: &str = "bbbbbbbb-0000-4000-8000-000000000002";

fn claude(home: &Path, id: &str, ts: &str) {
    let dir = home.join(".claude/projects/w");
    fs::create_dir_all(&dir).unwrap();
    let records = [
        json!({"type": "user", "cwd": "/w", "timestamp": "2026-11-01T00:00:00Z",
            "message": {"content": "start"}}),
        json!({"type": "assistant", "cwd": "/w", "timestamp": ts,
            "message": {"model": "m", "content": [{"type": "text", "text": "still working"}]}}),
    ];
    let body: String = records.iter().map(|r| r.to_string() + "\n").collect();
    fs::write(dir.join(format!("{id}.jsonl")), body).unwrap();
}

fn store() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let home = t.path();
    // The busy run's last user message was 1 Nov, but its Claude session wrote
    // on 9 Nov. The idle run stopped on 1 Nov in both stores.
    claude(home, BUSY, "2026-11-09T00:00:00Z");
    claude(home, IDLE, "2026-11-01T01:00:00Z");
    let dir = home.join(".t3/userdata");
    fs::create_dir_all(&dir).unwrap();
    let con = Connection::open(dir.join("statev2.sqlite")).unwrap();
    con.execute_batch(&format!(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT,project_id TEXT,title TEXT,active_provider_thread_id TEXT,created_at TEXT,updated_at TEXT,archived_at TEXT,deleted_at TEXT,payload_json TEXT,provider_instance_id TEXT);
         CREATE TABLE projection_projects(project_id TEXT,workspace_root TEXT);
         CREATE TABLE orchestration_v2_projection_provider_threads(provider_thread_id TEXT,thread_id TEXT,updated_at TEXT,payload_json TEXT,driver TEXT);
         CREATE TABLE orchestration_v2_projection_messages(message_id TEXT,thread_id TEXT,role TEXT,created_at TEXT,updated_at TEXT);
         CREATE TABLE orchestration_v2_projection_runs(run_id TEXT,thread_id TEXT,ordinal INTEGER,status TEXT);
         INSERT INTO projection_projects VALUES('p','/w');
         INSERT INTO orchestration_v2_projection_threads VALUES
           ('mcp:busy','p','Busy run','pt-busy','2026-11-01T00:00:00Z','2026-11-01T00:00:00Z',NULL,NULL,'{{}}',NULL),
           ('mcp:idle','p','Idle run','pt-idle','2026-11-01T00:00:00Z','2026-11-01T00:00:00Z',NULL,NULL,'{{}}',NULL),
           ('mcp:bare','p','No provider',NULL,'2026-11-01T00:00:00Z','2026-11-01T00:00:00Z',NULL,NULL,'{{}}',NULL),
           ('mcp:undated','p','Undated','pt-gone','2026-11-01T00:00:00Z',NULL,NULL,NULL,'{{}}',NULL);
         INSERT INTO orchestration_v2_projection_provider_threads VALUES
           ('pt-busy','mcp:busy','2026-11-01T00:00:00Z','{{\"nativeThreadRef\":{{\"driver\":\"claudeAgent\",\"nativeId\":\"{BUSY}\"}}}}','claudeAgent'),
           ('pt-idle','mcp:idle','2026-11-01T00:00:00Z','{{\"nativeThreadRef\":{{\"driver\":\"claudeAgent\",\"nativeId\":\"{IDLE}\"}}}}','claudeAgent'),
           ('pt-gone','mcp:undated','2026-11-01T00:00:00Z','{{\"nativeThreadRef\":{{\"driver\":\"claudeAgent\",\"nativeId\":\"no-such-session\"}}}}','claudeAgent');
         INSERT INTO orchestration_v2_projection_messages VALUES
           ('m1','mcp:busy','user','2026-11-01T00:00:00Z','2026-11-01T00:00:00Z'),
           ('m2','mcp:idle','user','2026-11-01T00:00:00Z','2026-11-01T00:00:00Z'),
           ('m3','mcp:bare','user','2026-11-01T00:00:00Z','2026-11-01T00:00:00Z');"
    ))
    .unwrap();
    t
}

fn ls(home: &Path, since: &str) -> Vec<Value> {
    let out = Command::new(env!("CARGO_BIN_EXE_agent-traces"))
        .args(["ls", "--since", since, "--json"])
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGENT_TRACES_NOW", NOW)
        .env("AGENT_TRACES_CACHE", home.join("cache"))
        .env("AGENT_TRACES_OUT", home.join("out"))
        .env("TZ", "UTC")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn since_keeps_the_t3_link_of_a_provider_session_active_in_the_window() {
    let t = store();
    let rows = ls(t.path(), "2026-11-08");
    let ids: Vec<_> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [BUSY], "{rows:#?}");
    assert_eq!(rows[0]["t3_thread"], "mcp:busy");
    assert_eq!(rows[0]["t3_title"], "Busy run");
}

#[test]
fn since_still_lists_every_linked_session_when_the_window_covers_them() {
    let t = store();
    let rows = ls(t.path(), "2026-10-30");
    let mut got: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r["id"].as_str().unwrap().to_owned(),
                r["t3_thread"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            (BUSY.to_owned(), "mcp:busy".to_owned()),
            (IDLE.to_owned(), "mcp:idle".to_owned()),
            ("mcp:bare".to_owned(), String::new()),
        ]
    );
}
