//! `find` with no --since or --until reads every recorded session, which takes
//! minutes on a large store; it says so on stderr without changing results.
//! Runs the binary against a synthetic store with a cleared environment.
use serde_json::json;
use std::{fs, path::Path, process::Command};

const NOW: &str = "2026-10-05T12:00:00Z";

fn store() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join(".claude/projects/w");
    fs::create_dir_all(&dir).unwrap();
    for (id, ts) in [
        (
            "cccccccc-0000-4000-8000-000000000001",
            "2026-09-01T09:00:00Z",
        ),
        (
            "cccccccc-0000-4000-8000-000000000002",
            "2026-10-04T09:00:00Z",
        ),
    ] {
        let line = json!({"type": "user", "cwd": "/w", "timestamp": ts,
            "message": {"content": "heron sighting"}});
        fs::write(dir.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
    }
    t
}

fn run(home: &Path, args: &[&str]) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_agent-traces"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGENT_TRACES_NOW", NOW)
        .env("AGENT_TRACES_CACHE", home.join("cache"))
        .env("AGENT_TRACES_OUT", home.join("out"))
        .env("AGENT_TRACES_HOST", "testhost")
        .env("TZ", "UTC")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn an_unwindowed_find_notes_the_full_scan_and_keeps_every_result() {
    let t = store();
    let (stdout, stderr) = run(t.path(), &["find", "heron", "--ids"]);
    assert_eq!(stdout.lines().count(), 2, "{stdout}");
    assert!(stderr.contains("2 sessions"), "{stderr}");
    assert!(stderr.contains("--since"), "{stderr}");
}

#[test]
fn a_windowed_find_prints_no_note() {
    let t = store();
    for window in [["--since", "7d"], ["--until", "2026-09-30"]] {
        let mut args = vec!["find", "heron", "--ids"];
        args.extend(window);
        let (stdout, stderr) = run(t.path(), &args);
        assert_eq!(stdout.lines().count(), 1, "{window:?}: {stdout}");
        assert!(!stderr.contains("--since"), "{window:?}: {stderr}");
    }
}
