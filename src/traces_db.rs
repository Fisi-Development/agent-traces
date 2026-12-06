//! A normalized store for sync, query, and export.
use crate::{
    adapters::{StoreAdapter, antigravity, claude, codex, grok, t3::T3},
    context::Context,
    core,
    model::{Event, Session},
    scope::ScopeConfig,
    scrub::{CopySet, omit_blobs},
    storage::{jsonl, sqlite},
    util::{iso, opt_s, parse_ts, s},
};
use anyhow::{Context as _, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

pub const SCHEMA_VERSION: u32 = 1;
const EPOCH: &str = "1970-01-01T00:00:00Z";
const TAIL: u64 = 4096;

pub fn path(ctx: &Context, override_path: Option<&Path>) -> PathBuf {
    override_path.map_or_else(
        || ctx.cache_dir.join("traces.sqlite"),
        |path| ctx.expand(&path.to_string_lossy()),
    )
}

fn sha(text: &[u8]) -> String {
    format!("{:x}", Sha256::digest(text))
}

pub fn event_key(harness: &str, source_key: &str, native_id: &str, block_idx: usize) -> String {
    sha(format!("{harness}|{source_key}|{native_id}|{block_idx}").as_bytes())[..32].to_owned()
}

pub(crate) fn check_schema(con: &Connection) -> Result<()> {
    let version: String = con
        .query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )
        .context("database is not a normalized traces store")?;
    ensure!(
        version == SCHEMA_VERSION.to_string(),
        "unsupported normalized traces schema {version}"
    );
    Ok(())
}

fn open_writer(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file.mode(0o600);
    }
    if let Err(error) = file.open(path)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error.into());
    }
    let mut con = Connection::open(path)?;
    con.busy_timeout(Duration::from_secs(5))?;
    {
        let tx = con.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let tables: i64 = tx.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        if tables == 0 {
            tx.execute_batch(include_str!("traces_schema.sql"))?;
            crate::sql_query::create_derived_views(&tx, None)?;
            tx.execute("INSERT INTO meta VALUES ('schema_version',?),('store_id',lower(hex(randomblob(16))))", [SCHEMA_VERSION.to_string()])?;
        } else {
            check_schema(&tx)?;
        }
        tx.commit()?;
    }
    con.pragma_update(None, "foreign_keys", true)?;
    con.pragma_update(None, "journal_mode", "WAL")?;
    Ok(con)
}

fn host(ctx: &Context) -> String {
    #[cfg(unix)]
    let machine = sysinfo::System::host_name();
    #[cfg(windows)]
    let machine = std::env::var("COMPUTERNAME").ok();
    #[cfg(not(any(windows, unix)))]
    let machine = None;
    crate::scrub::scrub(
        ctx.host_id
            .as_deref()
            .or(machine.as_deref())
            .unwrap_or("local"),
    )
}

#[derive(Default)]
struct Watermark {
    mode: String,
    offset: u64,
    tail: String,
    version: String,
    seq: i64,
    scope: String,
    started_at: Option<String>,
    tokens: [i64; 2],
}

fn watermark(tx: &Transaction<'_>, key: &str) -> Result<Option<Watermark>> {
    Ok(tx.query_row(
        "SELECT mode,byte_offset,tail_hash,source_version,next_seq,scope,started_at,input_tokens,output_tokens
         FROM watermarks WHERE source_key=?",
        [key],
        |row| Ok(Watermark {mode:row.get(0)?,offset:row.get::<_,i64>(1)?.max(0) as u64,tail:row.get(2)?,
            version:row.get(3)?,seq:row.get(4)?,scope:row.get(5)?,started_at:row.get(6)?,
            tokens:[row.get(7)?,row.get(8)?]}),
    ).optional()?)
}

fn tail(file: &mut File, offset: u64) -> Result<Vec<u8>> {
    let size = offset.min(TAIL);
    file.seek(SeekFrom::Start(offset - size))?;
    let mut bytes = vec![0; size as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn record_events(
    harness: &str,
    mut record: Value,
    metadata_copies: &CopySet,
    copies: &mut CopySet,
) -> Vec<Event> {
    let omitted = omit_blobs(&mut record);
    let encoded = record.to_string();
    let mut local = CopySet::default();
    local.merge(metadata_copies);
    local.collect(&encoded);
    copies.merge(&local);
    let record = local.matcher().scrub_json(&encoded);
    let mut events: Vec<Event> = match harness {
        "codex" => codex::completed_event(&record)
            .or_else(|| codex::codex_event(&record))
            .into_iter()
            .collect(),
        "claude" => claude::record_events(&record),
        "grok" => grok::event_records(&record),
        "antigravity" => antigravity::event_records(&record),
        _ => Vec::new(),
    };
    if omitted
        && (events.is_empty()
            || events
                .iter()
                .all(|event| !event.text.contains("[omitted:") && !event.text.contains("[image ")))
    {
        let mut placeholders = Vec::new();
        blob_placeholders(&record, &mut placeholders);
        if !placeholders.is_empty() {
            events.push(Event::new(
                "notice",
                placeholders.join("\n"),
                parse_ts(&record["timestamp"]),
            ));
        }
    }
    for event in &mut events {
        event.blob_omitted |= omitted;
    }
    if let Some(event) = events.first_mut()
        && harness == "claude"
    {
        let usage = &record["message"]["usage"];
        event.input_tokens = usage["input_tokens"].as_u64().unwrap_or_default();
        event.output_tokens = usage["output_tokens"].as_u64().unwrap_or_default();
    }
    events
}

fn blob_placeholders<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(text) if text.starts_with("[image ") || text.starts_with("[omitted:") => {
            out.push(text)
        }
        Value::Object(fields) => fields.values().for_each(|v| blob_placeholders(v, out)),
        Value::Array(items) => items.iter().for_each(|v| blob_placeholders(v, out)),
        _ => {}
    }
}

fn collect_event(copies: &mut CopySet, event: &Event) {
    copies.collect(&event.text);
    for v in [
        &event.name,
        &event.id,
        &event.tool_use_id,
        &event.model,
        &event.phase,
    ]
    .into_iter()
    .flatten()
    {
        copies.collect(v);
    }
    for (path, op) in &event.files {
        copies.collect(path);
        copies.collect(op);
    }
    for (name, path) in &event.skills {
        copies.collect(name);
        if let Some(path) = path {
            copies.collect(path);
        }
    }
    for value in [&event.input, &event.git].into_iter().flatten() {
        copies.collect(&value.to_string());
    }
}

fn clean_event(copies: &CopySet, event: &mut Event) {
    let matcher = copies.matcher();
    event.text = matcher.scrub(&event.text);
    for v in [
        &mut event.name,
        &mut event.id,
        &mut event.tool_use_id,
        &mut event.model,
        &mut event.phase,
    ]
    .into_iter()
    .flatten()
    {
        *v = matcher.scrub(v);
    }
    for (path, op) in &mut event.files {
        *path = matcher.scrub(path);
        *op = matcher.scrub(op);
    }
    for (name, path) in &mut event.skills {
        *name = matcher.scrub(name);
        if let Some(path) = path {
            *path = matcher.scrub(path);
        }
    }
    for value in [&mut event.input, &mut event.git].into_iter().flatten() {
        *value = matcher.value(value);
    }
}

fn input_evidence(event: &mut Event) {
    let Some(input) = &event.input else {
        return;
    };
    let parsed;
    let input = if let Some(raw) = input.as_str() {
        parsed = serde_json::from_str(raw).unwrap_or(Value::Null);
        &parsed
    } else {
        input
    };
    let name = event.name.as_deref().unwrap_or_default();
    let operation = match name.to_ascii_lowercase().as_str() {
        "read" | "read_file" | "view" => "read",
        "write" | "write_file" | "create_file" => "write",
        "edit" | "edit_file" | "patch" | "apply_patch" | "multiedit" => "edit",
        _ => "access",
    };
    for key in ["file_path", "filePath", "path", "filename"] {
        if let Some(path) = opt_s(input, key) {
            event.files.push((path, operation.to_owned()));
        }
    }
    if matches!(name, "Skill" | "skill" | "skill_view")
        && let Some(skill) = opt_s(input, "skill").or_else(|| opt_s(input, "name"))
    {
        event.skills.push((skill, opt_s(input, "path")));
    }
}

struct SessionWriter<'a> {
    tx: &'a Transaction<'a>,
    host: &'a str,
    session_id: &'a str,
    source_key: &'a str,
    harness: &'a str,
    scope: &'a str,
    started: &'a str,
    counts: [u64; 2],
    cumulative_tokens: Option<[u64; 2]>,
    metadata_copies: CopySet,
    seq: i64,
}

impl SessionWriter<'_> {
    fn record(&mut self, mut event: Event, native: &str, block: usize) -> Result<()> {
        input_evidence(&mut event);
        let key = event_key(self.harness, self.source_key, native, block);
        let role = match event.role.as_str() {
            "tool" => "tool_use",
            "result" => "tool_result",
            role => role,
        };
        let kind = if event.completed {
            "item_completed"
        } else {
            role
        };
        let ts = event.ts.map(iso).unwrap_or_else(|| self.started.to_owned());
        let inserted = self.tx.prepare_cached(
            "INSERT INTO events(event_key,session_id,host,seq,ts,role,kind,tool_name,tool_use_id,is_error,exit_code,duration_ms,model,phase,text,tool_input,blob_omitted,scope)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(event_key) DO NOTHING"
        )?.execute(params![key,self.session_id,self.host,self.seq,ts,role,kind,event.name,event.tool_use_id.or(event.id),
            event.error,event.exit_code,event.duration_ms,event.model,event.phase,event.text,
            event.input.as_ref().map(|input| input.as_str().map(str::to_owned).unwrap_or_else(|| input.to_string())),
            event.blob_omitted,self.scope])?;
        if inserted == 0 {
            return Ok(());
        }
        self.seq += 1;
        self.counts[0] = self.counts[0].saturating_add(event.input_tokens);
        self.counts[1] = self.counts[1].saturating_add(event.output_tokens);
        for (path, op) in event.files {
            self.tx
                .prepare_cached("INSERT OR IGNORE INTO session_files VALUES(?,?,?,?,?)")?
                .execute(params![key, self.session_id, self.scope, path, op])?;
        }
        for (skill, path) in event.skills {
            self.tx
                .prepare_cached("INSERT OR IGNORE INTO session_skills VALUES(?,?,?,?,?)")?
                .execute(params![
                    key,
                    self.session_id,
                    self.scope,
                    skill,
                    path.unwrap_or_default()
                ])?;
        }
        if let Some(git) = &event.git
            && let Some(commit) = opt_s(&git["commit"], "sha")
            && matches!(commit.len(), 40 | 64)
            && commit.bytes().all(|c| c.is_ascii_hexdigit())
        {
            self.tx
                .prepare_cached("INSERT OR IGNORE INTO session_commits VALUES(?,?,?,?)")?
                .execute(params![key, self.session_id, self.scope, commit])?;
        }
        Ok(())
    }
}

fn events_as_batch(
    writer: &mut SessionWriter<'_>,
    mut events: Vec<Event>,
    native: &str,
    metadata_copies: &mut CopySet,
) -> Result<()> {
    let mut copies = CopySet::default();
    copies.merge(&writer.metadata_copies);
    for event in &events {
        collect_event(&mut copies, event);
    }
    metadata_copies.merge(&copies);
    for (block, event) in events.iter_mut().enumerate() {
        clean_event(&copies, event);
        writer.record(std::mem::take(event), native, block)?;
    }
    Ok(())
}

fn digest_window(window: &[u8]) -> String {
    sha(&window[window.len().saturating_sub(TAIL as usize)..])
}

fn stream_lines(
    ctx: &Context,
    writer: &mut SessionWriter<'_>,
    mut reader: Box<dyn BufRead>,
    mut mark: Watermark,
    mut window: Vec<u8>,
    metadata_copies: &mut CopySet,
) -> Result<Watermark> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = reader.read_until(b'\n', &mut line)?;
        if size == 0 {
            break;
        }
        let offset = mark.offset;
        match jsonl::decode(&line) {
            Ok(record) => {
                if writer.harness == "codex"
                    && s(&record, "type") == "event_msg"
                    && s(&record["payload"], "type") == "token_count"
                {
                    let usage = &record["payload"]["info"]["total_token_usage"];
                    if let (Some(input), Some(output)) = (
                        usage["input_tokens"].as_u64(),
                        usage["output_tokens"].as_u64(),
                    ) {
                        writer.cumulative_tokens = Some([input, output]);
                    }
                }
                let id = if writer.harness == "claude" {
                    opt_s(&record, "uuid")
                } else {
                    opt_s(&record, "id")
                };
                let native = id.unwrap_or_else(|| format!("byte:{offset}"));
                let events = record_events(
                    writer.harness,
                    record,
                    &writer.metadata_copies,
                    metadata_copies,
                );
                events_as_batch(writer, events, &native, metadata_copies)?;
            }
            Err(_) if line.iter().all(u8::is_ascii_whitespace) => {}
            Err(_) if !line.ends_with(b"\n") => break,
            Err(_) => ctx.malformed_record(
                Some(writer.harness),
                Path::new(writer.source_key),
                offset,
                "malformed JSONL record",
            ),
        }
        mark.offset += size as u64;
        if mark.mode == "jsonl" {
            if line.len() >= TAIL as usize {
                window.clear();
                window.extend_from_slice(&line[line.len() - TAIL as usize..]);
            } else {
                window.extend_from_slice(&line);
                if window.len() > 2 * TAIL as usize {
                    window.drain(..window.len() - TAIL as usize);
                }
            }
        }
    }
    if mark.mode == "jsonl" {
        mark.tail = digest_window(&window);
    }
    Ok(mark)
}

fn sql_events(
    adapter: &dyn StoreAdapter,
    ctx: &Context,
    row: &Session,
    writer: &mut SessionWriter<'_>,
    metadata_copies: &mut CopySet,
) -> Result<()> {
    if adapter.name() == "t3" {
        return Ok(());
    }
    let mut events = adapter.events(ctx, row, None)?.peekable();
    let mut fallback = 0;
    while let Some(event) = events.next() {
        let id = event.native_id.clone();
        let mut batch = vec![event];
        if id.is_some() {
            while events.peek().is_some_and(|event| event.native_id == id) {
                batch.push(events.next().unwrap());
            }
        }
        let native = id.unwrap_or_else(|| format!("event:{fallback}"));
        events_as_batch(writer, batch, &native, metadata_copies)?;
        fallback += 1;
    }
    Ok(())
}

fn latest_source(row: &Session, real: Option<&Path>) -> Result<String> {
    let modified = if let Some(real) = real {
        let metadata = real.metadata()?;
        Some((
            metadata.len(),
            metadata
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .to_string(),
        ))
    } else {
        None
    };
    let version = json!([
        row["updated"],
        row["source_version"],
        row["source_count"],
        modified
    ]);
    Ok(sha(version.to_string().as_bytes()))
}

fn sync_session(
    ctx: &Context,
    tx: &Transaction<'_>,
    adapter: &dyn StoreAdapter,
    row: &Session,
    host: &str,
    scope: &str,
    full: bool,
) -> Result<bool> {
    let harness = adapter.name();
    let raw_id = s(row, "id");
    if raw_id.is_empty() {
        return Ok(false);
    }
    let session_id = crate::scrub::scrub(raw_id);
    let key = sha(format!("{host}|{harness}|{}|{raw_id}", s(row, "home")).as_bytes());
    let old = watermark(tx, &key)?;
    let source = ctx.expand(s(row, "path"));
    let transcript = matches!(harness, "claude" | "codex" | "grok" | "antigravity")
        .then(|| jsonl::locate(&source));
    let mode = if let Some(real) = &transcript {
        if !real.is_file() {
            if harness == "codex" {
                // A state database can outlive a pruned rollout.
                "metadata"
            } else {
                bail!("transcript is unavailable");
            }
        } else if jsonl::is_compressed(real) {
            "compressed"
        } else {
            "jsonl"
        }
    } else {
        "sqlite"
    };
    let version = latest_source(row, transcript.as_deref().filter(|_| mode == "compressed"))?;
    let previous: Option<String> = tx
        .query_row(
            "SELECT source_key FROM session_hosts WHERE session_id=? AND host=?",
            params![session_id, host],
            |r| r.get(0),
        )
        .optional()?;
    let started_at = parse_ts(&row["started"]).map(iso);
    let scope_changed = old
        .as_ref()
        .is_some_and(|old| old.scope != scope || old.started_at != started_at);
    let mut file = if mode == "jsonl" {
        Some(File::open(transcript.as_ref().unwrap())?)
    } else {
        None
    };
    let compressed_tail = if mode == "compressed" {
        let mut file = File::open(transcript.as_ref().unwrap())?;
        let length = file.metadata()?.len();
        sha(&tail(&mut file, length)?)
    } else {
        String::new()
    };
    let mut window = Vec::new();
    let mut append = false;
    if let Some(old) = &old
        && !full
        && !scope_changed
        && old.mode == mode
    {
        if let Some(file) = &mut file {
            let size = file.metadata()?.len();
            if old.offset <= size {
                window = tail(file, old.offset)?;
                append = sha(&window) == old.tail;
                if append && old.offset == size && old.version == version {
                    return Ok(false);
                }
            }
        } else if old.version == version && old.tail == compressed_tail {
            return Ok(false);
        }
    }
    // Preserve indexed history when state metadata remains after native pruning.
    if mode == "metadata" && old.as_ref().is_some_and(|mark| mark.mode != "metadata") {
        return Ok(false);
    }
    let replace = !append && previous.is_some();
    if replace {
        tx.execute(
            "DELETE FROM events WHERE session_id=? AND host=?",
            params![session_id, host],
        )?;
        tx.execute(
            "DELETE FROM delta_log WHERE session_id=? AND host=?",
            params![session_id, host],
        )?;
        if let Some(old_key) = &previous
            && old_key != &key
        {
            tx.execute("DELETE FROM watermarks WHERE source_key=?", [old_key])?;
        }
    }
    tx.execute("INSERT INTO sessions(session_id,scope,host,harness) VALUES(?,?,?,?) ON CONFLICT(session_id) DO NOTHING",
        params![session_id,scope,host,harness])?;
    let mut metadata_copies = CopySet::default();
    let mut metadata = row.clone();
    omit_blobs(&mut metadata);
    metadata_copies.collect(&metadata.to_string());
    let seq = if append { old.as_ref().unwrap().seq } else { 0 };
    let mut writer = SessionWriter {
        tx,
        host,
        session_id: &session_id,
        source_key: &key,
        harness,
        scope,
        started: started_at.as_deref().unwrap_or(EPOCH),
        counts: [0, 0],
        cumulative_tokens: None,
        metadata_copies: {
            let mut copies = CopySet::default();
            copies.merge(&metadata_copies);
            copies
        },
        seq,
    };
    let mut mark = Watermark {
        mode: mode.into(),
        tail: compressed_tail,
        version,
        seq,
        scope: scope.into(),
        started_at: started_at.clone(),
        ..Watermark::default()
    };
    if let Some(mut file) = file {
        if append {
            mark.offset = old.as_ref().unwrap().offset;
        } else {
            file.seek(SeekFrom::Start(0))?;
            window.clear();
        }
        mark = stream_lines(
            ctx,
            &mut writer,
            Box::new(BufReader::with_capacity(128 * 1024, file)),
            mark,
            window,
            &mut metadata_copies,
        )?;
    } else if mode == "compressed" {
        mark = stream_lines(
            ctx,
            &mut writer,
            jsonl::open(transcript.as_ref().unwrap())?,
            mark,
            Vec::new(),
            &mut metadata_copies,
        )?;
    } else if mode == "sqlite" {
        sql_events(adapter, ctx, row, &mut writer, &mut metadata_copies)?;
    }
    mark.seq = writer.seq;
    let fields = metadata_copies.matcher().value(&metadata);
    let first_prompt =
        opt_s(&fields, "first_prompt").map(|text| metadata_copies.redact_truncated_tail(&text));
    let title = opt_s(&fields, "title").map(|text| metadata_copies.redact_truncated_tail(&text));
    let updated = parse_ts(&row["updated"]).map(iso);
    let last: String = tx.query_row(
        "SELECT coalesce(max(ts),?,?) FROM events WHERE session_id=? AND host=?",
        params![
            updated,
            started_at.as_deref().unwrap_or(EPOCH),
            session_id,
            host
        ],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO session_hosts VALUES(?,?,?,?) ON CONFLICT(session_id,host)
        DO UPDATE SET source_key=excluded.source_key,last_ts=excluded.last_ts",
        params![session_id, host, key, last],
    )?;
    // Native metadata can disagree between copies. Use the latest host copy,
    // with host as a deterministic tie break. Counts describe the ingested events.
    let canonical_host: String = tx.query_row(
        "SELECT host FROM session_hosts WHERE session_id=?
        ORDER BY last_ts DESC,host LIMIT 1",
        [&session_id],
        |r| r.get(0),
    )?;
    if canonical_host == host {
        let alias = if harness == "t3" {
            Some(session_id.clone())
        } else {
            opt_s(&fields, "t3_thread")
        };
        let parent = opt_s(row, "parent").map(|id| crate::scrub::scrub(&id));
        tx.execute(
            "UPDATE sessions SET scope=?,host=?,harness=?,cwd=?,repo=?,branch=?,title=?,t3_thread_id=?,parent_session_id=?,
            started_at=?,updated_at=?,model=?,first_prompt=coalesce(?,(SELECT text FROM events
             WHERE session_id=sessions.session_id AND host=? AND role='prompt' ORDER BY seq LIMIT 1))
             WHERE session_id=?",
            params![scope,host,harness,opt_s(&fields,"cwd"),opt_s(&fields,"repo"),opt_s(&fields,"branch"),
            title,alias,parent,started_at,updated,opt_s(&fields,"model"),first_prompt,host,session_id],
        )?;
    }
    let prior = if append {
        old.as_ref().unwrap().tokens
    } else {
        [0, 0]
    };
    for (index, field) in ["input_tokens", "output_tokens"].into_iter().enumerate() {
        let clamp = |tokens: u64| tokens.min(i64::MAX as u64) as i64;
        mark.tokens[index] = row[field]
            .as_u64()
            .or(writer.cumulative_tokens.map(|totals| totals[index]))
            .map_or_else(
                || prior[index].saturating_add(clamp(writer.counts[index])),
                clamp,
            );
    }
    tx.execute("INSERT INTO watermarks VALUES(?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(source_key)
        DO UPDATE SET mode=excluded.mode,byte_offset=excluded.byte_offset,tail_hash=excluded.tail_hash,
        source_version=excluded.source_version,next_seq=excluded.next_seq,scope=excluded.scope,
        started_at=excluded.started_at,input_tokens=excluded.input_tokens,output_tokens=excluded.output_tokens",
        params![key,session_id,host,mark.mode,i64::try_from(mark.offset)?,mark.tail,mark.version,mark.seq,
            mark.scope,mark.started_at,mark.tokens[0],mark.tokens[1]])?;
    tx.execute(
        "UPDATE sessions SET input_tokens=(SELECT coalesce(sum(input_tokens),0) FROM watermarks WHERE session_id=?1),
         output_tokens=(SELECT coalesce(sum(output_tokens),0) FROM watermarks WHERE session_id=?1),
         turn_count=(SELECT count(*) FROM events WHERE session_id=?1 AND role='prompt'),
         tool_count=(SELECT count(*) FROM events WHERE session_id=?1 AND role='tool_use'),
         error_count=(SELECT count(*) FROM events WHERE session_id=?1 AND is_error=1)
         WHERE session_id=?1", [&session_id])?;
    tx.execute(
        "INSERT INTO delta_log(session_id,host,op,first_seq,last_seq) VALUES(?,?,?,?,?)",
        params![
            session_id,
            host,
            if replace {
                "events_replace"
            } else {
                "events_append"
            },
            seq,
            mark.seq
        ],
    )?;
    Ok(true)
}

fn put_aliases(
    con: &mut Connection,
    rows: &[Session],
    aliases: &[Value],
    edges: &[Value],
    scopes: &ScopeConfig,
    machine: &str,
) -> Result<()> {
    let mut by_thread = BTreeMap::new();
    for row in rows {
        by_thread.insert(s(row, "id"), row);
    }
    let parents: BTreeMap<_, _> = edges
        .iter()
        .filter_map(|edge| {
            let id = s(edge, "child_thread_id");
            (!id.is_empty()).then_some((id, edge))
        })
        .collect();
    let tx = con.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut current = BTreeMap::<_, Vec<Value>>::new();
    for alias in aliases {
        current
            .entry(s(alias, "thread_id"))
            .or_default()
            .push(alias.clone());
    }
    for (&id, row) in &by_thread {
        current.entry(id).or_default().push(json!({
            "provider":row["provider"],"native_session_id":row["provider_id"]
        }));
    }
    for (&id, edge) in &parents {
        current
            .entry(id)
            .or_default()
            .push(json!({"provider":edge["provider"], "native_session_id":null}));
    }
    for (raw_thread, aliases) in current {
        let row = by_thread.get(raw_thread).copied().unwrap_or(&Value::Null);
        let edge = parents.get(raw_thread).copied().unwrap_or(&Value::Null);
        let raw_parent = s(edge, "parent_t3_thread_id");
        let parent_scope = by_thread
            .get(raw_parent)
            .map_or("unknown", |parent| scopes.classify(parent));
        let alias_scope = scopes.classify(row);
        let thread = crate::scrub::scrub(raw_thread);
        let parent = (!raw_parent.is_empty()).then(|| crate::scrub::scrub(raw_parent));
        let mut seen = HashSet::new();
        let mut wanted = Vec::new();
        let has_native = aliases.iter().any(|a| {
            a["native_session_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
                || a["native_session_id"].is_number()
        });
        for alias in aliases {
            let raw_native = match &alias["native_session_id"] {
                Value::String(id) => id.clone(),
                Value::Number(id) => id.to_string(),
                _ => String::new(),
            };
            if has_native && raw_native.is_empty() {
                continue;
            }
            let mut copies = CopySet::default();
            let cleaned = copies.scrub_all(&[
                s(&alias, "provider"),
                &raw_native,
                s(row, "title"),
                s(edge, "status"),
                s(row, "status"),
            ]);
            let provider = match cleaned[0].as_str() {
                "claudeAgent" => "claude",
                other => other,
            };
            if !seen.insert((provider.to_owned(), cleaned[1].clone())) {
                continue;
            }
            wanted.push(json!({"t3_thread_id":thread,"provider":provider,"native_session_id":cleaned[1],
                "parent_t3_thread_id":parent,"status":if cleaned[3].is_empty(){&cleaned[4]}else{&cleaned[3]},
                "title":cleaned[2],"scope":alias_scope,"parent_scope":parent_scope,
                "updated_at":parse_ts(&edge["updated_at"]).or_else(||parse_ts(&row["updated"])).map(iso)}));
        }
        wanted.sort_by(|a, b| {
            (&a["provider"].as_str(), &a["native_session_id"].as_str())
                .cmp(&(&b["provider"].as_str(), &b["native_session_id"].as_str()))
        });
        let prior = sqlite::query(
            &tx,
            "SELECT * FROM t3_aliases WHERE t3_thread_id=? ORDER BY provider,native_session_id",
            &[json!(thread)],
        )?;
        if prior == wanted {
            continue;
        }
        tx.execute("DELETE FROM t3_aliases WHERE t3_thread_id=?", [&thread])?;
        for alias in wanted {
            tx.execute(
                "INSERT INTO t3_aliases VALUES(?,?,?,?,?,?,?,?,?)",
                params![
                    s(&alias, "t3_thread_id"),
                    s(&alias, "provider"),
                    s(&alias, "native_session_id"),
                    opt_s(&alias, "parent_t3_thread_id"),
                    s(&alias, "status"),
                    s(&alias, "title"),
                    s(&alias, "scope"),
                    s(&alias, "parent_scope"),
                    opt_s(&alias, "updated_at")
                ],
            )?;
        }
        tx.execute(
            "UPDATE sessions SET parent_session_id=? WHERE harness='t3' AND session_id=?",
            params![parent, thread],
        )?;
        tx.execute("INSERT INTO delta_log(session_id,host,op,first_seq,last_seq) VALUES(?,?,'session_upsert',0,0)",
            params![thread,machine])?;
    }
    tx.commit()?;
    Ok(())
}

pub fn sync(ctx: &Context, db: Option<&Path>, config: Option<&Path>, full: bool) -> Result<Value> {
    let config = ScopeConfig::load(ctx, config)?;
    let db = path(ctx, db);
    ensure!(
        !db.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("find-index-")),
        "choose a normalized database path"
    );
    let db = core::ensure_output_path(ctx, &db)?;
    if let Ok(canonical) = db.canonicalize() {
        ensure!(
            !canonical
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("find-index-")),
            "choose a normalized database path"
        );
        // Validate existing stores on a read-only handle first. SQLite can
        // otherwise create sidecars for an unrelated database before rejecting it.
        if canonical.metadata()?.len() != 0 {
            crate::sql_query::readonly(&canonical)?;
        }
    }
    let mut con = open_writer(&db)?;
    let machine = host(ctx);
    let mut scanned = 0;
    let mut changed = 0;
    let mut coverage = BTreeMap::new();
    ctx.normalized_sync.set(true);
    for adapter in core::adapters() {
        let harness = adapter.name();
        let diagnostics_start = ctx.diagnostics.borrow().len();
        let rows = if harness == "t3" {
            T3::normalized_sessions(ctx)
        } else {
            adapter.sessions(ctx, None, true)
        };
        let Ok(mut rows) = rows else {
            coverage.insert(
                harness,
                json!({"status":"unreadable","sessions":0,"failed":1}),
            );
            continue;
        };
        let mut seen = HashSet::new();
        let mut failed = 0;
        for row in &mut rows {
            if !seen.insert(s(row, "id").to_owned()) {
                continue;
            }
            scanned += 1;
            if row["repo"].is_null() {
                row["repo"] = json!(repo_root(s(row, "cwd")));
            }
            let scope = config.classify(row);
            let tx = con.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match sync_session(ctx, &tx, adapter.as_ref(), row, &machine, scope, full) {
                Ok(wrote) => {
                    tx.commit()?;
                    changed += usize::from(wrote);
                }
                Err(error) => {
                    // An input can disappear or become busy while it is being
                    // written. A database write failure must still fail sync.
                    if error.downcast_ref::<rusqlite::Error>().is_some()
                        && !matches!(error.downcast_ref::<rusqlite::Error>(),
                        Some(rusqlite::Error::SqliteFailure(e,_)) if matches!(
                            e.code,rusqlite::ErrorCode::DatabaseBusy|rusqlite::ErrorCode::DatabaseLocked
                        ))
                    {
                        return Err(error).context("write normalized session");
                    }
                    failed += 1;
                }
            }
        }
        if harness == "t3" {
            match T3::normalized_links(ctx) {
                Ok((aliases, edges)) => {
                    put_aliases(&mut con, &rows, &aliases, &edges, &config, &machine)?
                }
                Err(_) => failed += 1,
            }
        }
        let diagnostics = ctx.diagnostics.borrow().len() - diagnostics_start;
        let status = if failed > 0 || diagnostics > 0 {
            "partial"
        } else if seen.is_empty() {
            "empty"
        } else {
            "read"
        };
        coverage.insert(
            harness,
            json!({"status":status,"sessions":seen.len(),"failed":failed}),
        );
    }
    ctx.normalized_sync.set(false);
    con.execute(
        "INSERT INTO meta VALUES('coverage',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [serde_json::to_string(&coverage)?],
    )?;
    Ok(json!({"source":"local","coverage":coverage,"scanned":scanned,"changed":changed}))
}

fn repo_root(cwd: &str) -> Option<String> {
    if cwd.is_empty() {
        return None;
    }
    Path::new(cwd)
        .ancestors()
        .find(|path| path.join(".git").exists())
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
}
