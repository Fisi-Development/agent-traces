use std::{fs, path::PathBuf};

fn check_file(path: &PathBuf, patterns: &[&str], found: &mut Vec<String>) {
    if path.extension().is_none_or(|extension| extension != "rs") {
        return;
    }
    let source = fs::read_to_string(path).unwrap();
    for pattern in patterns {
        if source.contains(pattern) {
            found.push(format!("{} contains {pattern}", path.display()));
        }
    }
}

#[test]
fn adapters_use_the_shared_freshness_stamp_and_cutoff() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    for entry in fs::read_dir(src.join("adapters")).unwrap() {
        check_file(
            &entry.unwrap().path(),
            &["fn meta_stamp", "2_000_000_000"],
            &mut found,
        );
    }
    check_file(
        &src.join("index.rs"),
        &[
            "fn meta_stamp",
            "2_000_000_000",
            ".modified()",
            "as_nanos() as i64",
        ],
        &mut found,
    );
    assert!(
        found.is_empty(),
        "use traces_db::file_stamp / racy_cutoff_ns: {}",
        found.join("; ")
    );
}
