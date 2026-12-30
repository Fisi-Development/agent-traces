use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

const ALLOWED: &[(&str, &str)] = &[
    ("src/evidence.rs", "git"),
    ("src/util.rs", "/usr/sbin/scutil"),
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn first_literal(rest: &str) -> String {
    let rest = rest.trim_start();
    if let Some(literal) = rest.strip_prefix('"') {
        literal.split('"').next().unwrap_or("").to_owned()
    } else {
        "<non-literal>".to_owned()
    }
}

#[test]
fn runtime_subprocesses_match_allowlist() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    let mut found = BTreeSet::new();
    for path in files {
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(&path).unwrap();
        let mut rest = text.as_str();
        while let Some(pos) = rest.find("Command::new(") {
            let after = &rest[pos + "Command::new(".len()..];
            found.insert((rel.clone(), first_literal(after)));
            rest = after;
        }
    }
    let allowed: BTreeSet<(String, String)> = ALLOWED
        .iter()
        .map(|(file, exe)| ((*file).to_owned(), (*exe).to_owned()))
        .collect();
    assert_eq!(
        found, allowed,
        "runtime subprocesses must stay within the documented allowlist"
    );
    let docs = fs::read_to_string(root.join("docs/architecture.md")).unwrap();
    assert!(!docs.contains("No runtime command shells out"));
    for exe in ["git", "/usr/sbin/scutil"] {
        assert!(docs.contains(exe), "architecture.md omits {exe}");
    }
}
