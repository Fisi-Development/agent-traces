use crate::{
    adapters::{
        StoreAdapter,
        claude::{entries, mtime},
    },
    context::Context,
    model::{Event, Session},
    storage::{jsonl::records, sqlite as db},
    traces_db::{file_stamp, racy_cutoff_ns, stamp_matches_clean},
    util::{iso, opt_s, parse_ts, s},
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::LazyLock,
};

pub struct Antigravity;

pub fn unwrap_user_text(raw: &str) -> String {
    static REQ: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?s)<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>").unwrap()
    });
    static T3_INSTR: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?s)<t3_code_instructions>.*?</t3_code_instructions>\s*").unwrap()
    });
    let text = REQ
        .captures(raw)
        .map(|c| c[1].to_owned())
        .unwrap_or_else(|| raw.to_owned());
    T3_INSTR.replace_all(&text, "").trim().to_owned()
}

fn uri_to_path(uri: &str) -> String {
    let Some(rest) = uri.strip_prefix("file://") else {
        return uri.to_owned();
    };
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_encoding::percent_decode_str(rest)
        .decode_utf8_lossy()
        .into_owned();
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        decoded[1..].to_owned()
    } else {
        decoded
    }
}

fn first_workspace(raw: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let arr = parsed.as_array()?;
    arr.iter()
        .filter_map(Value::as_str)
        .find(|u| !u.is_empty())
        .map(uri_to_path)
}

fn summary_map(ctx: &Context, home: &Path) -> HashMap<String, Value> {
    let db_path = home.join("conversation_summaries.db");
    if !db_path.is_file() {
        return HashMap::new();
    }
    let Ok(con) = db::open_without_idle_sidecars(ctx, "antigravity", &db_path) else {
        return HashMap::new();
    };
    if !db::table_exists(&con, "conversation_summaries").unwrap_or(false) {
        return HashMap::new();
    }
    let rows = match db::query(
        &con,
        "select conversation_id, title, preview, workspace_uris, last_modified_time, parent_conversation_id, status from conversation_summaries",
        &[],
    ) {
        Ok(r) => r,
        Err(e) => {
            db::report(ctx, "antigravity", &db_path, &e);
            return HashMap::new();
        }
    };
    rows.into_iter()
        .filter_map(|r| {
            let id = s(&r, "conversation_id").to_owned();
            (!id.is_empty()).then_some((id, r))
        })
        .collect()
}

fn discover_homes(ctx: &Context) -> Vec<PathBuf> {
    let mut candidates = vec![
        ctx.home.join(".gemini").join("antigravity-cli"),
        ctx.home.join(".gemini").join("antigravity"),
    ];
    let t3_root = ctx
        .home
        .join(".t3")
        .join("userdata")
        .join("providers")
        .join("antigravity");
    for child in entries(ctx, &t3_root) {
        if child.is_dir() {
            candidates.push(child.join("antigravity-acp"));
        }
    }
    let mut seen = HashSet::new();
    let mut homes = Vec::new();
    for dir in candidates {
        if !dir.join("brain").is_dir()
            && !dir.join("conversation_summaries.db").is_file()
            && !dir.join("conversations").is_dir()
        {
            continue;
        }
        let key = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if seen.insert(key) {
            homes.push(dir);
        }
    }
    homes.sort();
    homes
}

fn transcript_path(home: &Path, conv_id: &str) -> PathBuf {
    home.join("brain")
        .join(conv_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl")
}

fn is_t3_home(home: &Path) -> bool {
    home.components().any(|c| c.as_os_str() == ".t3")
}

fn load_meta_cache(ctx: &Context) -> Value {
    std::fs::read(ctx.cache_dir.join("antigravity-meta-v1.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn save_meta_cache(ctx: &Context, cache: &Value) {
    let destination =
        match crate::core::ensure_output_path(ctx, &ctx.cache_dir.join("antigravity-meta-v1.json"))
        {
            Ok(path) => path,
            Err(_) => return,
        };
    if let Ok(bytes) = serde_json::to_vec(cache) {
        let _ = crate::core::atomic_write_private(&destination, &bytes, "antigravity-meta-v1");
    }
}

fn build_row(
    ctx: &Context,
    home: &Path,
    conv_id: &str,
    path: &Path,
    summary: Option<&Value>,
    cache: Option<&mut Value>,
    dirty: &mut bool,
) -> Session {
    let meta = std::fs::metadata(path).ok();
    let mt = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .map(DateTime::<Utc>::from)
        .map(iso);
    let stamp = meta.as_ref().map(file_stamp);
    let cutoff = racy_cutoff_ns();
    let key = path.to_string_lossy().into_owned();
    let cached_hit = cache.as_ref().and_then(|c| {
        let stamp = stamp?;
        let entry = &c[&key];
        let dev = entry["dev"].as_i64()?;
        (dev == stamp.dev
            && stamp_matches_clean(
                &stamp,
                (
                    entry["size"].as_i64()?,
                    entry["mtime_ns"].as_i64()?,
                    entry["ino"].as_i64()?,
                    entry["ctime_ns"].as_i64()?,
                ),
                cutoff,
            )
            && entry["meta"].is_object())
        .then(|| entry["meta"].clone())
    });
    let (first_prompt, started, model) = if let Some(m) = cached_hit {
        (
            m["first_prompt"].clone(),
            opt_s(&m, "started"),
            m["model"].clone(),
        )
    } else {
        let mut first_prompt = Value::Null;
        let mut started: Option<String> = None;
        let mut model = Value::Null;
        let mut scanned = 0usize;

        for (_, r) in records(ctx, path, 0, None) {
            scanned += 1;
            if started.is_none()
                && let Some(ts) = parse_ts(&r["created_at"])
            {
                started = Some(iso(ts));
            }
            if first_prompt.is_null()
                && s(&r, "type") == "USER_INPUT"
                && s(&r, "source") == "USER_EXPLICIT"
            {
                let prompt = unwrap_user_text(s(&r, "content"));
                if !prompt.is_empty() {
                    first_prompt = json!(crate::util::first_prompt(&prompt));
                }
            }
            if model.is_null()
                && s(&r, "type") == "PLANNER_RESPONSE"
                && let Some(m) = opt_s(&r, "model")
            {
                model = json!(m);
            }
            if started.is_some() && !first_prompt.is_null() && !model.is_null() {
                break;
            }
            if scanned >= 40 {
                break;
            }
        }
        if let Some(c) = cache
            && let Some(stamp) = stamp
            && !ctx
                .diagnostics
                .borrow()
                .iter()
                .any(|d| d.store_id.as_deref() == Some(key.as_str()))
        {
            c[&key] = json!({
                "size": stamp.size,
                "mtime_ns": stamp.mtime_ns,
                "dev": stamp.dev,
                "ino": stamp.ino,
                "ctime_ns": stamp.ctime_ns,
                "meta": {
                    "first_prompt": first_prompt,
                    "started": started,
                    "model": model,
                }
            });
            *dirty = true;
        }
        (first_prompt, started, model)
    };

    let summary_title = summary.and_then(|v| {
        let t = s(v, "title").trim();
        if !t.is_empty() {
            Some(t.to_owned())
        } else {
            let p = s(v, "preview").trim();
            (!p.is_empty()).then(|| p.to_owned())
        }
    });
    let cwd = summary
        .and_then(|v| first_workspace(s(v, "workspace_uris")))
        .map(Value::String)
        .unwrap_or(Value::Null);
    let parent = summary
        .and_then(|v| {
            let p = s(v, "parent_conversation_id").trim();
            (!p.is_empty()).then(|| Value::String(p.to_owned()))
        })
        .unwrap_or(Value::Null);
    let kind = if parent.is_null() { "main" } else { "subagent" };
    let updated = summary
        .and_then(|v| parse_ts(&v["last_modified_time"]).map(iso))
        .or_else(|| mt.clone())
        .or_else(|| started.clone());
    let started_val = started.or_else(|| updated.clone()).or(mt);
    let status = summary
        .and_then(|v| {
            let st = s(v, "status").trim();
            (!st.is_empty()).then(|| Value::String(st.to_owned()))
        })
        .unwrap_or(Value::Null);

    json!({
        "harness": "antigravity",
        "home": ctx.tilde(home),
        "id": conv_id,
        "parent": parent,
        "kind": kind,
        "cwd": cwd,
        "branch": null,
        "title": summary_title,
        "first_prompt": first_prompt,
        "started": started_val,
        "updated": updated,
        "model": model,
        "path": path.to_string_lossy(),
        "originator": if is_t3_home(home) { Some("t3") } else { None },
        "status": status,
    })
}

pub(crate) fn event_records(r: &Value) -> Vec<Event> {
    let ts = parse_ts(&r["created_at"]);
    let mut out = Vec::new();
    match s(r, "type") {
        "USER_INPUT" => {
            let raw = s(r, "content");
            if s(r, "source") == "USER_EXPLICIT" {
                let text = unwrap_user_text(raw);
                if !text.is_empty() {
                    let mut event = Event::new("prompt", &text, ts);
                    event.user_turn = Some((text, false));
                    out.push(event);
                } else if !raw.trim().is_empty() {
                    let mut event = Event::new("notice", raw.trim(), ts);
                    event.user_turn = Some((event.text.clone(), true));
                    out.push(event);
                }
            } else if !raw.trim().is_empty() {
                let mut event = Event::new("notice", raw.trim(), ts);
                event.user_turn = Some((event.text.clone(), true));
                out.push(event);
            }
        }
        "SYSTEM_MESSAGE" => {
            let text = s(r, "content").trim();
            if !text.is_empty() {
                out.push(Event::new("notice", text, ts));
            }
        }
        "PLANNER_RESPONSE" => {
            let text = s(r, "content").trim();
            if !text.is_empty() {
                let mut e = Event::new("assistant", text, ts);
                e.model = opt_s(r, "model");
                out.push(e);
            }
            if let Some(calls) = r["tool_calls"].as_array() {
                let step = r["step_index"].as_i64();
                for (index, tc) in calls.iter().enumerate() {
                    let mut e = Event::new("tool", "", ts);
                    e.name = opt_s(tc, "name");
                    e.input = tc
                        .get("args")
                        .or_else(|| tc.get("arguments"))
                        .or_else(|| tc.get("input"))
                        .cloned();
                    e.id = opt_s(tc, "id").or_else(|| step.map(|s| format!("{s}:{index}")));
                    out.push(e);
                }
            }
        }
        "GENERIC" => {
            let text = s(r, "content").trim();
            if !text.is_empty() {
                let mut e = Event::new("result", text, ts);
                e.tool_use_id = opt_s(r, "tool_call_id").or_else(|| opt_s(r, "tool_use_id"));
                e.error = s(r, "status").eq_ignore_ascii_case("ERROR");
                out.push(e);
            }
        }
        _ => {}
    }
    out
}

pub(crate) fn full_transcript(compact: &Path) -> Option<PathBuf> {
    let full = compact.with_file_name("transcript_full.jsonl");
    full.is_file().then_some(full)
}

pub(crate) fn full_transcript_meta(compact: &Path) -> Option<std::fs::Metadata> {
    let full = compact.with_file_name("transcript_full.jsonl");
    std::fs::metadata(&full).ok().filter(|m| m.is_file())
}

pub(crate) struct SyncCandidate {
    pub(crate) home: PathBuf,
    pub(crate) home_tilde: String,
    pub(crate) conv_id: String,
    pub(crate) path: PathBuf,
    pub(crate) meta: std::fs::Metadata,
    pub(crate) summary: Option<Value>,
}

pub(crate) fn sync_candidates(ctx: &Context) -> Vec<SyncCandidate> {
    let mut out = Vec::new();
    for home in discover_homes(ctx) {
        let home_tilde = ctx.tilde(&home);
        let mut summaries = summary_map(ctx, &home);
        let brain = home.join("brain");
        for dir in entries(ctx, &brain) {
            if !dir.is_dir() {
                continue;
            }
            let Some(conv_id) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let path = transcript_path(&home, conv_id);
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let summary = summaries.remove(conv_id);
            out.push(SyncCandidate {
                home: home.clone(),
                home_tilde: home_tilde.clone(),
                conv_id: conv_id.to_owned(),
                path,
                meta,
                summary,
            });
        }
        ctx.cover("antigravity", Some(&home), "sessions", "read", None);
    }
    out
}

#[derive(Default)]
pub(crate) struct SyncMetaCache {
    cache: Option<Value>,
    dirty: bool,
}

impl SyncMetaCache {
    pub(crate) fn build_row(&mut self, ctx: &Context, cand: &SyncCandidate) -> Session {
        let cache = self.cache.get_or_insert_with(|| load_meta_cache(ctx));
        build_row(
            ctx,
            &cand.home,
            &cand.conv_id,
            &cand.path,
            cand.summary.as_ref(),
            Some(cache),
            &mut self.dirty,
        )
    }

    pub(crate) fn finish(self, ctx: &Context) {
        if self.dirty
            && let Some(cache) = self.cache
        {
            save_meta_cache(ctx, &cache);
        }
    }
}

pub(crate) fn needs_expansion(compact: &Value) -> bool {
    compact["step_index"].as_i64().is_some()
        && compact["truncated_fields"]
            .as_array()
            .is_some_and(|a| a.iter().any(|f| f == "content" || f == "tool_calls"))
}

pub(crate) fn expand_step_from_map(steps: &HashMap<i64, Value>, mut compact: Value) -> Value {
    let (Some(idx), Some(fields)) = (
        compact["step_index"].as_i64(),
        compact["truncated_fields"]
            .as_array()
            .filter(|a| a.iter().any(|f| f == "content" || f == "tool_calls")),
    ) else {
        return compact;
    };
    if let Some(expanded) = steps.get(&idx)
        && ["type", "source", "created_at"]
            .iter()
            .all(|&key| compact[key] == expanded[key])
    {
        let replace_calls =
            compact["tool_calls"].is_null() || fields.iter().any(|f| f == "tool_calls");
        if fields.iter().any(|f| f == "content")
            && expanded["content"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        {
            compact["content"] = expanded["content"].clone();
        }
        if replace_calls
            && expanded["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty())
        {
            compact["tool_calls"] = expanded["tool_calls"].clone();
        }
    }
    compact
}

pub(crate) fn expand_step(
    ctx: &Context,
    full: Option<&Path>,
    cache: &mut Option<HashMap<i64, Value>>,
    compact: Value,
) -> Value {
    let Some(full) = full else {
        return compact;
    };
    if !needs_expansion(&compact) {
        return compact;
    }
    let steps = cache.get_or_insert_with(|| {
        records(ctx, full, 0, None)
            .filter_map(|(_, r)| r["step_index"].as_i64().map(|idx| (idx, r)))
            .collect()
    });
    expand_step_from_map(steps, compact)
}

impl StoreAdapter for Antigravity {
    fn name(&self) -> &'static str {
        "antigravity"
    }
    fn display_name(&self) -> &'static str {
        "Antigravity"
    }
    fn indexed(&self) -> bool {
        true
    }
    fn jsonl_located(&self) -> bool {
        true
    }
    fn stat_first(&self) -> bool {
        true
    }
    fn snapshot_checked(&self) -> bool {
        true
    }

    fn homes(&self, ctx: &Context) -> Vec<PathBuf> {
        discover_homes(ctx)
    }

    fn sessions(
        &self,
        ctx: &Context,
        since: Option<DateTime<Utc>>,
        subagents: bool,
    ) -> Result<Vec<Session>> {
        let mut cache = load_meta_cache(ctx);
        let mut dirty = false;
        let mut rows = Vec::new();
        for home in self.homes(ctx) {
            let summaries = summary_map(ctx, &home);
            let brain = home.join("brain");
            for dir in entries(ctx, &brain) {
                if !dir.is_dir() {
                    continue;
                }
                let Some(conv_id) = dir.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let path = transcript_path(&home, conv_id);
                if !path.is_file() {
                    continue;
                }
                let summary = summaries.get(conv_id);
                if let Some(cut) = since {
                    let mod_ts = summary
                        .and_then(|v| parse_ts(&v["last_modified_time"]))
                        .or_else(|| mtime(&path));
                    if mod_ts.is_some_and(|t| t < cut) {
                        continue;
                    }
                }
                let row = build_row(
                    ctx,
                    &home,
                    conv_id,
                    &path,
                    summary,
                    Some(&mut cache),
                    &mut dirty,
                );
                if !subagents && s(&row, "kind") == "subagent" {
                    continue;
                }
                rows.push(row);
            }
            ctx.cover("antigravity", Some(&home), "sessions", "read", None);
        }
        if dirty {
            save_meta_cache(ctx, &cache);
        }
        Ok(rows)
    }

    fn resolve(&self, ctx: &Context, ident: &str) -> Result<Vec<Session>> {
        let mut rows = Vec::new();
        let mut dirty = false;
        for home in self.homes(ctx) {
            let summaries = summary_map(ctx, &home);
            let brain = home.join("brain");
            for dir in entries(ctx, &brain) {
                if !dir.is_dir() {
                    continue;
                }
                let Some(conv_id) = dir.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !conv_id.starts_with(ident) {
                    continue;
                }
                let path = transcript_path(&home, conv_id);
                if !path.is_file() {
                    continue;
                }
                rows.push(build_row(
                    ctx,
                    &home,
                    conv_id,
                    &path,
                    summaries.get(conv_id),
                    None,
                    &mut dirty,
                ));
            }
        }
        Ok(rows)
    }

    fn events<'a>(
        &self,
        ctx: &'a Context,
        row: &'a Session,
        needles: Option<&[String]>,
    ) -> Result<Box<dyn Iterator<Item = Event> + 'a>> {
        let path = PathBuf::from(s(row, "path"));
        if needles.is_some()
            && let Some(full) = full_transcript(&path)
        {
            let events =
                records(ctx, &full, 0, needles).flat_map(|(_, record)| event_records(&record));
            return Ok(Box::new(events));
        }
        let full = full_transcript(&path);
        let mut full_cache = None;
        let mut out = Vec::new();
        for (_, r) in records(ctx, &path, 0, needles) {
            let effective = expand_step(ctx, full.as_deref(), &mut full_cache, r);
            out.extend(event_records(&effective));
        }
        Ok(Box::new(out.into_iter()))
    }

    fn where_info(&self, ctx: &Context) -> Result<Vec<Value>> {
        let mut stores = Vec::new();
        for home in self.homes(ctx) {
            let brain = home.join("brain");
            let mut count = 0usize;
            let mut newest: Option<DateTime<Utc>> = None;
            for dir in entries(ctx, &brain) {
                if let Some(conv_id) = dir.file_name().and_then(|n| n.to_str()) {
                    let path = transcript_path(&home, conv_id);
                    if path.is_file() {
                        count += 1;
                        if let Some(mt) = mtime(&path) {
                            newest = Some(newest.map_or(mt, |n| n.max(mt)));
                        }
                    }
                }
            }
            let pb_only = entries(ctx, &home.join("conversations"))
                .into_iter()
                .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "pb"))
                .filter(|path| {
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .is_none_or(|id| {
                            let compact = transcript_path(&home, id);
                            !compact.is_file() && full_transcript(&compact).is_none()
                        })
                })
                .count();
            stores.push(json!({
                "harness": "antigravity",
                "path": ctx.tilde(&home),
                "sessions": count,
                "newest": newest.map(iso),
                "index": "conversation_summaries.db + brain/<id>/.system_generated/logs/transcript.jsonl",
                "notes": format!("{pb_only} .pb-only conversation(s) excluded (no JSONL transcript); subagents link via parent_conversation_id"),
            }));
        }
        Ok(stores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn make_wal_db(path: &Path) -> Connection {
        let con = Connection::open(path).unwrap();
        con.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE conversation_summaries (
               conversation_id TEXT PRIMARY KEY,
               title TEXT,
               preview TEXT,
               workspace_uris TEXT,
               last_modified_time TEXT,
               parent_conversation_id TEXT,
               status TEXT
             );",
        )
        .unwrap();
        con
    }

    #[test]
    fn discovers_lists_resolves_and_reads_antigravity_sessions_and_subagents() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_path_buf();

        let acp = ctx
            .home
            .join(".t3")
            .join("userdata")
            .join("providers")
            .join("antigravity")
            .join("profile-abc")
            .join("antigravity-acp");
        let main_logs = acp
            .join("brain")
            .join("11111111-aaaa-bbbb-cccc-000000000001")
            .join(".system_generated")
            .join("logs");
        let child_logs = acp
            .join("brain")
            .join("22222222-aaaa-bbbb-cccc-000000000002")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&main_logs).unwrap();
        std::fs::create_dir_all(&child_logs).unwrap();

        let con = make_wal_db(&acp.join("conversation_summaries.db"));
        con.execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                "11111111-aaaa-bbbb-cccc-000000000001",
                "Fix parser",
                "",
                r#"["file:///workspace/demo"]"#,
                "2026-11-20T19:10:00Z",
                "",
                "DONE"
            ],
        )
        .unwrap();
        con.execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                "22222222-aaaa-bbbb-cccc-000000000002",
                "Subagent task",
                "",
                r#"["file:///workspace/demo"]"#,
                "2026-11-20T19:11:00Z",
                "11111111-aaaa-bbbb-cccc-000000000001",
                "DONE"
            ],
        )
        .unwrap();

        std::fs::write(
            main_logs.join("transcript.jsonl"),
            concat!(
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-11-20T19:00:00Z","content":"<USER_REQUEST>\n<t3_code_instructions>\nrules\n</t3_code_instructions>\nInspect parser\n</USER_REQUEST>"}"#,
                "\n",
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-11-20T19:00:05Z","model":"gemini-test","input_tokens":100,"cache_read_tokens":20,"output_tokens":30,"thinking_tokens":10,"content":"short...","truncated_fields":["content"],"tool_calls":[{"id":"tc1","name":"read_file","args":{"Path":"src/lib.rs"}}]}"#,
                "\n",
                r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-20T19:00:06Z","content":"fn main() {}"}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            main_logs.join("transcript_full.jsonl"),
            concat!(
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-11-20T19:00:05Z","model":"gemini-test","content":"Full expanded answer","tool_calls":[{"id":"tc1","name":"read_file","args":{"Path":"src/lib.rs"}}]}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            child_logs.join("transcript.jsonl"),
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-11-20T19:05:00Z","content":"Child prompt"}"#,
        )
        .unwrap();

        let adapter = Antigravity;
        let main_only = adapter.sessions(&ctx, None, false).unwrap();
        assert_eq!(main_only.len(), 1);
        assert_eq!(
            s(&main_only[0], "id"),
            "11111111-aaaa-bbbb-cccc-000000000001"
        );
        assert_eq!(s(&main_only[0], "cwd"), "/workspace/demo");
        assert_eq!(s(&main_only[0], "title"), "Fix parser");
        assert_eq!(s(&main_only[0], "model"), "gemini-test");
        assert_eq!(s(&main_only[0], "originator"), "t3");

        let with_sub = adapter.sessions(&ctx, None, true).unwrap();
        assert_eq!(with_sub.len(), 2);

        let children = adapter.children(&ctx, &main_only[0]).unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(
            s(&children[0], "id"),
            "22222222-aaaa-bbbb-cccc-000000000002"
        );

        let events: Vec<Event> = adapter.events(&ctx, &main_only[0], None).unwrap().collect();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].role, "prompt");
        assert_eq!(events[0].text, "Inspect parser");
        assert_eq!(events[1].role, "assistant");
        assert_eq!(events[1].text, "Full expanded answer");
        assert_eq!(events[2].role, "tool");
        assert_eq!(events[2].name.as_deref(), Some("read_file"));
        assert_eq!(events[3].role, "result");

        let (usage_summary, calls) = crate::usage::extract(&ctx, &main_only[0], Value::Null);
        assert_eq!(usage_summary["calls"], json!(1));
        assert_eq!(usage_summary["input_tokens"], json!(100));
        assert_eq!(usage_summary["cache_read_tokens"], json!(20));
        assert_eq!(usage_summary["output_tokens"], json!(30));
        assert_eq!(usage_summary["reasoning_tokens"], json!(10));
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn reads_idle_wal_summaries_without_creating_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("store # %");
        std::fs::create_dir(&home).unwrap();
        let path = home.join("conversation_summaries.db");
        let con = make_wal_db(&path);
        con.execute(
            "INSERT INTO conversation_summaries (conversation_id, title) VALUES ('idle-id', 'idle title')",
            [],
        )
        .unwrap();
        drop(con);

        let wal = home.join("conversation_summaries.db-wal");
        let shm = home.join("conversation_summaries.db-shm");
        assert!(!wal.exists() && !shm.exists());
        let summaries = summary_map(&Context::from_env(), &home);
        assert_eq!(summaries["idle-id"]["title"], "idle title");
        assert!(!wal.exists() && !shm.exists());
    }

    #[test]
    fn recent_antigravity_transcript_is_not_clean_for_cache_skip() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("transcript.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let stamp = file_stamp(&std::fs::metadata(&path).unwrap());
        let cutoff = racy_cutoff_ns();
        assert!(stamp.mtime_ns >= cutoff);
        assert!(!stamp_matches_clean(
            &stamp,
            (
                i64::try_from(stamp.size).unwrap(),
                stamp.mtime_ns,
                stamp.ino,
                stamp.ctime_ns,
            ),
            cutoff,
        ));
    }

    #[test]
    fn converts_windows_file_uris() {
        assert_eq!(
            uri_to_path("file:///C:/Workspaces/demo/repo"),
            "C:/Workspaces/demo/repo"
        );
        assert_eq!(
            uri_to_path("file:///workspace/my%20repo"),
            "/workspace/my repo"
        );
    }
}
