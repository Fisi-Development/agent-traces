use std::{fs, path::Path};

#[test]
fn adapters_use_sqlite_columns_helper() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/adapters");
    let mut hits = Vec::new();
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        if source.contains("pragma_table_info") {
            hits.push(path.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    hits.sort();
    assert!(
        hits.is_empty(),
        "use traces_db::table_columns instead of inline pragma_table_info probes: {hits:?}"
    );
}
