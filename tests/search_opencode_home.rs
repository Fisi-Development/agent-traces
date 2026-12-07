//! `find` reads OpenCode sessions through the adapter's path helper, so an exported but
//! empty `XDG_DATA_HOME` still reads `~/.local/share/opencode/opencode.db`, and a set one
//! reads that directory instead. `search::sql_candidates` once built the path itself with
//! no empty filter and searched a relative `opencode/opencode.db`, so an empty variable
//! answered from no OpenCode session while `ls` still listed them.
use rusqlite::{Connection, params};
use serde_json::Value;
use std::{fs, path::Path, process::Command};

const TERM: &str = "harbor-latch-k9";

fn store(base: &Path, id: &str) {
    let path = base.join("opencode/opencode.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let con = Connection::open(&path).unwrap();
    con.execute_batch(
        "PRAGMA journal_mode=WAL;\
         CREATE TABLE session_v2(id TEXT,parent_id TEXT,directory TEXT,title TEXT,model TEXT,agent TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);\
         CREATE TABLE session_message(session_id TEXT,type TEXT,data TEXT,time_created INTEGER,seq INTEGER);",
    )
    .unwrap();
    con.execute(
        "INSERT INTO session_v2 VALUES(?,NULL,'/fixture','Fixture','{}','agent',1793707200000,1793707200000,NULL)",
        [id],
    )
    .unwrap();
    con.execute(
        "INSERT INTO session_message VALUES(?,'user',?,1793707200000,1)",
        params![
            id,
            serde_json::json!({"text": format!("pin {TERM}")}).to_string()
        ],
    )
    .unwrap();
}

fn find(home: &Path, xdg: &Path) -> Vec<String> {
    find_in(home, xdg, "prompts", &[TERM])
}

fn find_in(home: &Path, xdg: &Path, scope: &str, terms: &[&str]) -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_agent-traces"))
        .arg("find")
        .args(terms)
        .args([
            "--harness",
            "opencode",
            "--in",
            scope,
            "--json",
            "--hits",
            "0",
        ])
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_DATA_HOME", xdg)
        .env("AGENT_TRACES_NOW", "2026-12-06T12:00:00Z")
        .env("AGENT_TRACES_HOST", "fixture-host")
        .env("AGENT_TRACES_CACHE", home.join("cache"))
        .env("AGENT_TRACES_OUT", home.join("out"))
        .env("TZ", "UTC")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| {
            let row: Value = serde_json::from_str(l).unwrap();
            row["id"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[test]
fn an_empty_xdg_data_home_reads_the_home_store() {
    let home = tempfile::tempdir().unwrap();
    store(&home.path().join(".local/share"), "ses-empty-home");
    assert_eq!(find(home.path(), Path::new("")), ["ses-empty-home"]);
}

/// OpenCode 2.x stores assistant text and tool calls in `session_part`, leaving
/// `session_message.data.content` empty. A term only a tool printed must still be found.
#[test]
fn find_matches_tool_results_and_replies_held_in_session_parts() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".local/share/opencode/opencode.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let con = Connection::open(&path).unwrap();
    con.execute_batch(
        "PRAGMA journal_mode=WAL;\
         CREATE TABLE session_v2(id TEXT,parent_id TEXT,directory TEXT,title TEXT,model TEXT,agent TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);\
         CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);\
         CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,call_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);\
         INSERT INTO session_v2 VALUES('ses-parts',NULL,'/fixture','Parts','{}','build',1793707200000,1793707200000,NULL);\
         INSERT INTO session_message VALUES('m1','ses-parts','user',1,1793707200000,1793707200000,'{\"text\":\"run the probe\"}');\
         INSERT INTO session_message VALUES('m2','ses-parts','assistant',2,1793707200000,1793707200000,'{\"content\":[]}');",
    )
    .unwrap();
    let tool = serde_json::json!({"type":"tool","id":"c1","name":"shell","state":{"status":"completed","input":{"command":"printf"},"content":[{"type":"text","text":format!("result {TERM}")}]}});
    let text = serde_json::json!({"type":"text","text":"printed harbor-reply-q4"});
    for (ord, part) in [tool, text].iter().enumerate() {
        con.execute(
            "INSERT INTO session_part VALUES('m2','ses-parts',?1,?2,NULL,1793707200000,1793707200000,?3)",
            params![ord as i64, part["type"].as_str().unwrap(), part.to_string()],
        )
        .unwrap();
    }
    drop(con);
    let xdg = Path::new("");
    assert_eq!(find_in(home.path(), xdg, "results", &[TERM]), ["ses-parts"]);
    // The reply lives in a text part of its own.
    assert_eq!(
        find_in(home.path(), xdg, "assistant", &["harbor-reply-q4"]),
        ["ses-parts"]
    );
    // Terms from two different parts still intersect to the session.
    assert_eq!(
        find_in(home.path(), xdg, "all", &[TERM, "harbor-reply-q4"]),
        ["ses-parts"]
    );
}

#[test]
fn a_set_xdg_data_home_reads_the_store_outside_home() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    store(xdg.path(), "ses-xdg-home");
    assert_eq!(find(home.path(), xdg.path()), ["ses-xdg-home"]);
}

/// OpenCode keeps messages and parts as JSON text: a quoted term is stored as `\"`, and
/// SQLite LIKE folds only ASCII case, so `échec` once missed a session that said `Échec`.
#[test]
fn find_matches_json_escaped_and_non_ascii_case_terms() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".local/share/opencode/opencode.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let con = Connection::open(&path).unwrap();
    con.execute_batch(
        "PRAGMA journal_mode=WAL;\
         CREATE TABLE session_v2(id TEXT,parent_id TEXT,directory TEXT,title TEXT,model TEXT,agent TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);\
         CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);\
         CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,call_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);\
         INSERT INTO session_v2 VALUES('ses-esc',NULL,'/fixture','Esc','{}','build',1793707200000,1793707200000,NULL);\
         INSERT INTO session_message VALUES('m2','ses-esc','assistant',2,1793707200000,1793707200000,'{\"content\":[]}');",
    )
    .unwrap();
    let user = serde_json::json!({"text":"pin \"harbor-q7\" Échec"});
    con.execute(
        "INSERT INTO session_message VALUES('m1','ses-esc','user',1,1793707200000,1793707200000,?1)",
        [user.to_string()],
    )
    .unwrap();
    let text = serde_json::json!({"type":"text","text":"ÉCHEC in C:\\Temp"});
    con.execute(
        "INSERT INTO session_part VALUES('m2','ses-esc',0,'text',NULL,1793707200000,1793707200000,?1)",
        [text.to_string()],
    )
    .unwrap();
    drop(con);
    let xdg = Path::new("");
    assert_eq!(
        find_in(home.path(), xdg, "prompts", &["\"harbor-q7\""]),
        ["ses-esc"]
    );
    assert_eq!(
        find_in(home.path(), xdg, "prompts", &["échec"]),
        ["ses-esc"]
    );
    assert_eq!(
        find_in(home.path(), xdg, "assistant", &["échec", "c:\\temp"]),
        ["ses-esc"]
    );
}

/// A tool event's text is its name, a space and its input rendered with `": "` and `", "`
/// (`util::event_text`); the row keeps the name and the input in separate JSON fields
/// written without those spaces. A term spanning them was in the event text and in no
/// raw row, so the prefilter once dropped the session before the scorer saw it.
#[test]
fn find_matches_tool_terms_spanning_name_and_input() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".local/share/opencode/opencode.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let con = Connection::open(&path).unwrap();
    con.execute_batch(
        "PRAGMA journal_mode=WAL;\
         CREATE TABLE session_v2(id TEXT,parent_id TEXT,directory TEXT,title TEXT,model TEXT,agent TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);\
         CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);\
         CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,call_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);\
         INSERT INTO session_v2 VALUES('ses-part',NULL,'/fixture','Part','{}','build',1793707200000,1793707200000,NULL);\
         INSERT INTO session_v2 VALUES('ses-inline',NULL,'/fixture','Inline','{}','build',1793707200000,1793707200000,NULL);\
         INSERT INTO session_v2 VALUES('ses-decoy',NULL,'/fixture','Decoy','{}','build',1793707200000,1793707200000,NULL);\
         INSERT INTO session_message VALUES('m1','ses-part','assistant',1,1793707200000,1793707200000,'{\"content\":[]}');",
    )
    .unwrap();
    let tool = |name: &str, command: &str| serde_json::json!({"type":"tool","id":"c1","name":name,"state":{"status":"completed","input":{"command":command},"content":[{"type":"text","text":"done"}]}});
    con.execute(
        "INSERT INTO session_part VALUES('m1','ses-part',0,'tool','c1',1793707200000,1793707200000,?1)",
        [tool("shell", "ls -la").to_string()],
    )
    .unwrap();
    let inline = serde_json::json!({"content":[tool("shell", "ls -la")]});
    con.execute(
        "INSERT INTO session_message VALUES('m2','ses-inline','assistant',1,1793707200000,1793707200000,?1)",
        [inline.to_string()],
    )
    .unwrap();
    // Every word of the term, but in two tool calls: the scorer drops it.
    let decoy = serde_json::json!({"content":[tool("shell", "pwd"), tool("read", "ls -la")]});
    con.execute(
        "INSERT INTO session_message VALUES('m3','ses-decoy','assistant',1,1793707200000,1793707200000,?1)",
        [decoy.to_string()],
    )
    .unwrap();
    drop(con);
    let xdg = Path::new("");
    for scope in ["tools", "all"] {
        let mut got = find_in(home.path(), xdg, scope, &["shell {\"command\": \"ls"]);
        got.sort();
        assert_eq!(got, ["ses-inline", "ses-part"], "{scope}");
    }
}
