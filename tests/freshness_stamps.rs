use std::{fs, path::PathBuf};

#[test]
fn adapters_use_the_shared_freshness_stamp_and_cutoff() {
    let adapters = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/adapters");
    let mut found = Vec::new();
    for entry in fs::read_dir(adapters).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        for pattern in ["fn meta_stamp", "2_000_000_000"] {
            if source.contains(pattern) {
                found.push(format!("{} contains {pattern}", path.display()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "use traces_db::file_stamp / racy_cutoff_ns: {}",
        found.join("; ")
    );
}
