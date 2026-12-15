//! At-least-once export of committed sync revisions.
use crate::{
    context::Context,
    core,
    scope::ScopeConfig,
    scrub::{CopySet, omit_blobs},
    sql_query,
    storage::sqlite,
    traces_db,
    util::s,
};
use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    store_id: String,
    revision: i64,
    next_seq: Option<i64>,
}

fn read_cursor(path: &Path, store_id: &str) -> Result<Cursor> {
    let cursor: Cursor = match fs::read_to_string(path) {
        Ok(body) => serde_json::from_str(&body).context("invalid delta cursor")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Cursor {
            store_id: store_id.to_owned(),
            ..Cursor::default()
        },
        Err(error) => return Err(error.into()),
    };
    ensure!(
        cursor.store_id == store_id,
        "delta cursor belongs to a different traces store"
    );
    ensure!(
        cursor.revision >= 0 && cursor.next_seq.is_none_or(|seq| seq >= 0),
        "invalid delta cursor position"
    );
    Ok(cursor)
}

fn classify(config: &ScopeConfig, session: &Value, original: &str) -> String {
    if !config.explicit || original == "company" {
        return original.to_owned();
    }
    let next = config.classify(session);
    if next == "company" || original == "unknown" || next == original {
        next.to_owned()
    } else {
        "unknown".to_owned()
    }
}

fn emit_scrubbed(output: &mut dyn Write, mut value: Value) -> Result<()> {
    omit_blobs(&mut value);
    let encoded = serde_json::to_string(&value)?;
    let mut copies = CopySet::default();
    copies.collect_json(&encoded);
    let clean = copies.matcher().replace_json(&encoded);
    output.write_all(clean.as_bytes())?;
    output.write_all(b"\n")?;
    Ok(())
}

fn wire_id(harness: &str, native: &str) -> String {
    if harness == "t3" {
        format!("t3:{}", core::bare_thread_id(native))
    } else {
        format!("{harness}:{native}")
    }
}

struct ExportSession {
    row: Value,
    aliases: Vec<Value>,
    source_key: Value,
}
fn session_op(
    con: &Connection,
    session: &str,
    host: &str,
    config: &ScopeConfig,
) -> Result<ExportSession> {
    let mut row = sqlite::query(
        con,
        "SELECT * FROM sessions WHERE session_id=?",
        &[json!(session)],
    )?
    .pop()
    .unwrap_or(Value::Null);
    let host_scope = sqlite::query(
        con,
        "SELECT scope,source_key FROM watermarks WHERE session_id=? AND host=?",
        &[json!(session), json!(host)],
    )?
    .pop()
    .unwrap_or(Value::Null);
    let mut aliases = sqlite::query(
        con,
        "SELECT * FROM t3_aliases WHERE t3_thread_id=? ORDER BY provider,native_session_id",
        &[json!(session)],
    )?;
    if row.is_object() {
        let stored = if row["scope"] == "company" || host_scope["scope"] == "company" {
            "company"
        } else {
            s(&row, "scope")
        };
        row["scope"] = json!(classify(config, &row, stored));
        let harness = s(&row, "harness").to_owned();
        row["native_id"] = row["session_id"].clone();
        row["session_id"] = json!(wire_id(&harness, session));
        let parent = row["parent_session_id"]
            .as_str()
            .map(|id| wire_id(&harness, id));
        row["meta"] = json!({"first_prompt":row["first_prompt"],"parent_session_id":parent,
            "t3_thread_id":row["t3_thread_id"],"input_tokens":row["input_tokens"],"output_tokens":row["output_tokens"],
            "tool_count":row["tool_count"],"turn_count":row["turn_count"],"error_count":row["error_count"]});
    }
    for alias in &mut aliases {
        if config.explicit {
            alias["scope"] = json!(classify(config, &row, s(alias, "scope")));
            let parent = sqlite::query(
                con,
                "SELECT * FROM sessions WHERE session_id=?",
                &[alias["parent_t3_thread_id"].clone()],
            )?
            .pop()
            .unwrap_or(Value::Null);
            alias["parent_scope"] = json!(classify(config, &parent, s(alias, "parent_scope")));
        }
        alias["t3_thread_id"] = json!(core::bare_thread_id(s(alias, "t3_thread_id")));
        if let Some(parent) = alias["parent_t3_thread_id"].as_str() {
            alias["parent_t3_thread_id"] = json!(core::bare_thread_id(parent));
        } else {
            alias["parent_scope"] = Value::Null;
        }
        let native = s(alias, "native_session_id");
        let provider = s(alias, "provider");
        alias["native_session_id"] = if native.is_empty() || provider.is_empty() {
            Value::Null
        } else {
            json!(wire_id(provider, native))
        };
    }
    Ok(ExportSession {
        row,
        aliases,
        source_key: host_scope["source_key"].clone(),
    })
}

fn batch(
    con: &Connection,
    op: &str,
    session: &str,
    host: &str,
    range: std::ops::Range<i64>,
    metadata: &Value,
    config: &ScopeConfig,
) -> Result<Value> {
    let mut files: HashMap<String, Vec<Value>> = HashMap::new();
    {
        let mut stmt = con.prepare_cached(
            "SELECT a.event_key,a.path,a.op FROM session_files a JOIN events e USING(event_key)
             WHERE e.session_id=?1 AND e.host=?2 AND e.seq>=?3 AND e.seq<?4 ORDER BY e.seq,a.rowid",
        )?;
        let rows = stmt.query_map(params![session, host, range.start, range.end], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (key, path, op) = row?;
            files
                .entry(key)
                .or_default()
                .push(json!({"path": path, "op": op}));
        }
    }
    let mut commits: HashMap<String, Vec<Value>> = HashMap::new();
    {
        let mut stmt = con.prepare_cached(
            "SELECT a.event_key,a.sha FROM session_commits a JOIN events e USING(event_key)
             WHERE e.session_id=?1 AND e.host=?2 AND e.seq>=?3 AND e.seq<?4 ORDER BY e.seq,a.rowid",
        )?;
        let rows = stmt.query_map(params![session, host, range.start, range.end], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (key, sha) = row?;
            commits.entry(key).or_default().push(Value::String(sha));
        }
    }
    let mut skills: HashMap<String, Vec<Value>> = HashMap::new();
    {
        let skill_sql = if crate::traces_db::has_session_skills_source(con) {
            "SELECT a.event_key,a.skill_name,a.path,a.source FROM session_skills a JOIN events e USING(event_key)
             WHERE e.session_id=?1 AND e.host=?2 AND e.seq>=?3 AND e.seq<?4 ORDER BY e.seq,a.rowid"
        } else {
            "SELECT a.event_key,a.skill_name,a.path,'tool' FROM session_skills a JOIN events e USING(event_key)
             WHERE e.session_id=?1 AND e.host=?2 AND e.seq>=?3 AND e.seq<?4 ORDER BY e.seq,a.rowid"
        };
        let mut stmt = con.prepare_cached(skill_sql)?;
        let rows = stmt.query_map(params![session, host, range.start, range.end], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (key, skill_name, path, source) = row?;
            skills
                .entry(key)
                .or_default()
                .push(json!({"skill_name": skill_name, "path": path, "source": source}));
        }
    }
    let mut stmt = con.prepare_cached(
        "SELECT event_key,seq,ts,role,kind,tool_name,tool_use_id,is_error,exit_code,duration_ms,model,phase,text,tool_input,blob_omitted,scope
         FROM events WHERE session_id=?1 AND host=?2 AND seq>=?3 AND seq<?4 ORDER BY seq",
    )?;
    let wire_session = &metadata["session_id"];
    let mut events = Vec::new();
    let rows = stmt.query_map(params![session, host, range.start, range.end], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, Option<i64>>(8)?,
            r.get::<_, Option<i64>>(9)?,
            r.get::<_, Option<String>>(10)?,
            r.get::<_, Option<String>>(11)?,
            r.get::<_, String>(12)?,
            r.get::<_, Option<String>>(13)?,
            r.get::<_, i64>(14)?,
            r.get::<_, String>(15)?,
        ))
    })?;
    for row in rows {
        let (
            key,
            seq,
            ts,
            role,
            kind,
            tool_name,
            tool_use_id,
            is_error,
            exit_code,
            duration_ms,
            model,
            phase,
            mut text,
            tool_input,
            blob_omitted,
            raw_scope,
        ) = row?;
        let scope = classify(config, metadata, &raw_scope);
        if kind == "tool_use" && text.is_empty() {
            text = tool_input.clone().unwrap_or_default();
        }
        if kind == "item_completed"
            && metadata["harness"] == "codex"
            && let Some(command) = tool_input.as_deref().filter(|s| !s.is_empty())
        {
            text = format!("Command: {command}\nOutput:\n{text}");
        }
        let ev_files = files.remove(&key).unwrap_or_default();
        let ev_commits = commits.remove(&key).unwrap_or_default();
        let ev_skills = skills.remove(&key).unwrap_or_default();
        events.push(json!({
            "event_key": key,
            "session_id": wire_session,
            "host": host,
            "seq": seq,
            "ts": ts,
            "role": role,
            "kind": kind,
            "tool_name": tool_name,
            "tool_use_id": tool_use_id,
            "is_error": is_error == 1,
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "model": model,
            "phase": phase,
            "text": text,
            "tool_input": tool_input,
            "blob_omitted": blob_omitted == 1,
            "scope": scope,
            "meta": {"model": model, "phase": phase, "tool_input": tool_input},
            "files": ev_files,
            "commits": ev_commits,
            "skills": ev_skills,
        }));
    }
    Ok(json!({"op": op, "session_id": wire_session, "host": host, "events": events}))
}

fn emit(output: &mut dyn Write, record: &Value) -> Result<()> {
    serde_json::to_writer(&mut *output, record)?;
    output.write_all(b"\n")?;
    Ok(())
}

fn stream(
    con: &Connection,
    mut cursor: Cursor,
    max_events: usize,
    config: &ScopeConfig,
    output: &mut dyn Write,
) -> Result<Cursor> {
    let coverage = sql_query::coverage(con)?;
    let ceiling: i64 = con.query_row(
        "SELECT coalesce(max(seq),0) FROM sqlite_sequence WHERE name='delta_log'",
        [],
        |r| r.get(0),
    )?;
    ensure!(
        cursor.revision <= ceiling,
        "delta cursor is ahead of the traces store"
    );
    emit(
        output,
        &json!({"op":"header","schema":1,"source":"local",
        "coverage":coverage,"cursor":cursor,"latest_revision":ceiling}),
    )?;
    let mut emitted = 0_i64;
    let mut operations = 0_usize;
    let max_events = i64::try_from(max_events)?;
    let mut stmt = con.prepare(
        "SELECT revision,session_id,host,op,first_seq,last_seq FROM delta_log
        WHERE revision>=? AND revision<=? ORDER BY revision",
    )?;
    let from = if cursor.next_seq.is_some() {
        cursor.revision
    } else {
        cursor.revision.saturating_add(1)
    };
    let mut rows = stmt.query(params![from, ceiling])?;
    while let Some(change) = rows.next()? {
        let revision: i64 = change.get(0)?;
        let session: String = change.get(1)?;
        let host: String = change.get(2)?;
        let op: String = change.get(3)?;
        let first: i64 = change.get(4)?;
        let end: i64 = change.get(5)?;
        let first = if revision == cursor.revision {
            cursor.next_seq.unwrap_or(first)
        } else {
            first
        };
        let count = end - first;
        let remaining = max_events - emitted;
        if count > remaining && op == "events_replace" {
            ensure!(
                operations > 0,
                "replacement requires {count} events; rerun with --max-events at least {count}"
            );
            break;
        }
        if operations >= 10_000 || (count > 0 && remaining == 0) {
            break;
        }
        let metadata = session_op(con, &session, &host, config)?;
        if metadata.row.is_object() {
            emit_scrubbed(
                output,
                json!({"op":"session_upsert","session_id":metadata.row["session_id"],"session":metadata.row,
                "source_key":metadata.source_key}),
            )?;
        }
        for alias in metadata.aliases {
            emit_scrubbed(output, json!({"op":"t3_alias","alias":alias}))?;
        }
        let stop = first + count.min(remaining);
        if count > 0 || op == "events_replace" {
            emit_scrubbed(
                output,
                batch(
                    con,
                    &op,
                    &session,
                    &host,
                    first..stop,
                    &metadata.row,
                    config,
                )?,
            )?;
        }
        emitted += stop - first;
        operations += 1;
        cursor.revision = revision;
        cursor.next_seq = (stop < end).then_some(stop);
        if cursor.next_seq.is_some() {
            break;
        }
    }
    emit(output, &json!({"op":"cursor","cursor":cursor}))?;
    output.flush()?;
    Ok(cursor)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut file = path.as_os_str().to_owned();
    file.push(suffix);
    file.into()
}

fn protected(db: &Path, candidate: &Path) -> Result<()> {
    let identity = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    for source in [
        db.to_owned(),
        sidecar(db, "-wal"),
        sidecar(db, "-shm"),
        sidecar(db, "-journal"),
    ] {
        ensure!(
            identity(candidate) != identity(&source),
            "export path overlaps the traces database"
        );
    }
    ensure!(
        !candidate
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("find-index-")),
        "export path overlaps the find index"
    );
    Ok(())
}

pub fn export(
    ctx: &Context,
    db: Option<&Path>,
    cursor: &Path,
    config: Option<&Path>,
    max_events: usize,
    out: Option<&Path>,
    stdout: &mut dyn Write,
) -> Result<()> {
    ensure!(max_events > 0, "--max-events must be positive");
    let db = std::path::absolute(traces_db::path(ctx, db))?;
    let config = ScopeConfig::load(ctx, config)?;
    let cursor_path = core::ensure_output_path(ctx, cursor)?;
    let lock_path = core::ensure_output_path(ctx, &sidecar(&cursor_path, ".lock"))?;
    protected(&db, &cursor_path)?;
    protected(&db, &lock_path)?;
    let out = out
        .filter(|out| *out != Path::new("-"))
        .map(|out| core::ensure_output_path(ctx, out))
        .transpose()?;
    if let Some(out) = &out {
        protected(&db, out)?;
        ensure!(
            *out != cursor_path && *out != lock_path,
            "export output overlaps the cursor"
        );
    }
    if let Some(parent) = cursor_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    lock.try_lock().context("delta cursor is in use")?;
    let mut con = sql_query::readonly(&db)?;
    let tx = con.transaction()?;
    let store_id: String =
        tx.query_row("SELECT value FROM meta WHERE key='store_id'", [], |r| {
            r.get(0)
        })?;
    let cursor = read_cursor(&cursor_path, &store_id)?;
    let next = if let Some(out) = out {
        let parent = out.parent().unwrap();
        fs::create_dir_all(parent)?;
        let mut output = tempfile::NamedTempFile::new_in(parent)?;
        let next = {
            let mut buffered = BufWriter::with_capacity(256 * 1024, &mut output);
            stream(&tx, cursor, max_events, &config, &mut buffered)?
        };
        output.as_file().sync_all()?;
        output.persist(out)?;
        next
    } else {
        let mut buffered = BufWriter::with_capacity(256 * 1024, stdout);
        stream(&tx, cursor, max_events, &config, &mut buffered)?
    };
    tx.commit()?;
    core::write_artifacts(ctx, &[(cursor_path, serde_json::to_string(&next)? + "\n")])
}
