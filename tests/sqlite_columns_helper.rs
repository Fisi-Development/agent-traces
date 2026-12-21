use std::{
    fs,
    path::{Path, PathBuf},
};

#[test]
fn src_uses_sqlite_columns_helper() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let owner = manifest.join("src/traces_db.rs");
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
            if source.contains("pragma_table_info") {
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
    assert!(
        hits.is_empty(),
        "use traces_db::table_columns instead of inline pragma_table_info probes: {hits:?}"
    );
}
