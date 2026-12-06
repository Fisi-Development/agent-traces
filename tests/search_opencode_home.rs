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
    let out = Command::new(env!("CARGO_BIN_EXE_agent-traces"))
        .args([
            "find",
            TERM,
            "--harness",
            "opencode",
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

#[test]
fn a_set_xdg_data_home_reads_the_store_outside_home() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    store(xdg.path(), "ses-xdg-home");
    assert_eq!(find(home.path(), xdg.path()), ["ses-xdg-home"]);
}
