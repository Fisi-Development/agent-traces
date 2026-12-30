use regex::Regex;
use std::{
    fs,
    path::{Path, PathBuf},
};

fn scan(manifest: &Path) -> Vec<String> {
    let owner = manifest.join("src/traces_db.rs");
    let pattern = Regex::new(r"(?i)pragma[_\s]+table_info").unwrap();
    let mut stack = vec![manifest.join("src")];
    let mut hits = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path: PathBuf = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") || path == owner {
                continue;
            }
            let source = fs::read_to_string(&path).unwrap();
            if pattern.is_match(&source) {
                hits.push(
                    path.strip_prefix(manifest)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    hits.sort();
    hits
}

#[test]
fn src_uses_sqlite_columns_helper() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let hits = scan(manifest);
    assert!(
        hits.is_empty(),
        "use traces_db::table_columns instead of inline pragma probes: {hits:?}"
    );
}

fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (rel, content) in files {
        let path = dir.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
    dir
}

#[test]
fn fixture_catches_lowercase_underscore_probe() {
    let dir = fixture(&[(
        "src/nested/probe.rs",
        "SELECT * FROM pragma_table_info('events')",
    )]);
    assert_eq!(scan(dir.path()), vec!["src/nested/probe.rs"]);
}

#[test]
fn fixture_catches_uppercase_underscore_probe() {
    let dir = fixture(&[("src/probe.rs", "SELECT * FROM PRAGMA_TABLE_INFO('events')")]);
    assert_eq!(scan(dir.path()), vec!["src/probe.rs"]);
}

#[test]
fn fixture_catches_spaced_probe() {
    let dir = fixture(&[
        ("src/probe.rs", "PRAGMA table_info(events)"),
        ("src/nested/probe.rs", "pragma   table_info(events)"),
    ]);
    assert_eq!(
        scan(dir.path()),
        vec!["src/nested/probe.rs", "src/probe.rs"]
    );
}

#[test]
fn fixture_skips_owner_and_non_rust_files() {
    let dir = fixture(&[
        ("src/traces_db.rs", "SELECT * FROM pragma_table_info(?)"),
        ("src/notes.txt", "PRAGMA table_info(events)"),
        ("src/clean.rs", "let columns = table_columns(conn, table);"),
    ]);
    assert!(scan(dir.path()).is_empty());
}
