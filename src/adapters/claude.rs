use crate::{
    adapters::StoreAdapter,
    context::Context,
    model::{Event, Session},
    storage::jsonl::{Validated, decode_as, records, tail_lines},
    traces_db::{FileStamp, file_stamp},
    util::{first_prompt, iso, one_line, opt_s, parse_ts, s, truth},
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::LazyLock,
};

pub struct Claude;
pub(crate) fn entries(ctx: &Context, path: &Path) -> Vec<PathBuf> {
    let read = match fs::read_dir(path) {
        Ok(read) => read,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                ctx.diagnostic("store_unreadable", None, Some(path), e.to_string());
            }
            return vec![];
        }
    };
    let mut out = read
        .filter_map(|e| match e {
            Ok(e) => Some(e.path()),
            Err(e) => {
                ctx.diagnostic("store_unreadable", None, Some(path), e.to_string());
                None
            }
        })
        .collect::<Vec<_>>();
    out.sort();
    out
}
pub(crate) fn mtime(path: &Path) -> Option<DateTime<Utc>> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()
        .map(DateTime::<Utc>::from)
}
pub(crate) fn strip_reminders(text: &str) -> String {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?s)<(?:system-reminder)>.*?</system-reminder>|<context_window_protection>.*?</context_window_protection>|<user-prompt-submit-hook>.*?</user-prompt-submit-hook>").unwrap()
    });
    RE.replace_all(text, "").into_owned()
}
pub fn classify_claude_text(text: &str, rec: &Value) -> (String, String) {
    let cleaned = strip_reminders(text);
    let t = cleaned.trim();
    if t.is_empty() {
        return ("notice".into(), one_line(text, 200));
    }
    if truth(&rec["isCompactSummary"])
        || t.starts_with("This session is being continued from a previous")
    {
        return ("system".into(), format!("[compaction summary] {t}"));
    }
    let extract = |tag: &str| {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = t.find(&open)? + open.len();
        let end = start + t[start..].find(&close)?;
        Some(t[start..end].trim().to_owned())
    };
    if t.chars()
        .take(200)
        .collect::<String>()
        .contains("<command-name>")
    {
        let mut cmd = extract("command-name").unwrap_or_else(|| "/?".into());
        if !cmd.starts_with('/') {
            cmd.insert(0, '/');
        }
        return (
            "command".into(),
            format!("{} {}", cmd, extract("command-args").unwrap_or_default())
                .trim()
                .into(),
        );
    }
    if t.starts_with("<bash-input>") {
        return (
            "command".into(),
            format!("!{}", extract("bash-input").unwrap_or_default()),
        );
    }
    if [
        "<task-notification>",
        "<local-command-stdout>",
        "<local-command-stderr>",
        "<local-command-caveat>",
        "<bash-stdout>",
        "<bash-stderr>",
        "Caveat: The messages below",
        "[Request interrupted",
        "Another Claude session sent a message",
        "[SYSTEM NOTIFICATION",
        "<user-prompt-submit-hook>",
        "<system-reminder>",
        "<cross-session-message",
        "<agent-message",
    ]
    .iter()
    .any(|p| t.starts_with(p))
        || s(rec, "promptSource") == "system"
        || truth(&rec["isMeta"])
    {
        return ("notice".into(), t.into());
    }
    ("prompt".into(), t.into())
}
pub(crate) fn body(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        s.into()
    } else if let Some(a) = v.as_array() {
        a.iter()
            .filter(|b| b.is_object())
            .map(|b| s(b, "text"))
            .collect::<Vec<_>>()
            .join("\n")
    } else if !truth(v) {
        String::new()
    } else {
        crate::util::python_json(v)
    }
}
fn entry_is_dir(entry: &fs::DirEntry, path: &Path) -> bool {
    match entry.file_type() {
        Ok(ft) if ft.is_dir() => true,
        Ok(ft) if !ft.is_symlink() => false,
        _ => path.is_dir(),
    }
}

fn entry_is_file(entry: &fs::DirEntry, path: &Path) -> bool {
    match entry.file_type() {
        Ok(ft) if ft.is_file() => true,
        Ok(ft) if !ft.is_symlink() => false,
        _ => path.is_file(),
    }
}

fn is_agent_jsonl_name(name: &std::ffi::OsStr) -> bool {
    let text = name.to_string_lossy();
    text.starts_with("agent-") && Path::new(name).extension().is_some_and(|e| e == "jsonl")
}

fn agents(ctx: &Context, dir: &Path) -> Vec<PathBuf> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                ctx.diagnostic("store_unreadable", None, Some(dir), e.to_string());
            }
            return vec![];
        }
    };
    let mut out = Vec::new();
    let mut has_workflows = false;
    for entry in read {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                ctx.diagnostic("store_unreadable", None, Some(dir), e.to_string());
                continue;
            }
        };
        let name = entry.file_name();
        if name == "workflows" {
            has_workflows = true;
            continue;
        }
        if is_agent_jsonl_name(&name) {
            let path = entry.path();
            if entry_is_file(&entry, &path) {
                out.push(path);
            }
        }
    }
    out.sort();
    if has_workflows {
        for w in entries(ctx, &dir.join("workflows")) {
            let read_w = match fs::read_dir(&w) {
                Ok(r) => r,
                Err(e) => {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        ctx.diagnostic("store_unreadable", None, Some(&w), e.to_string());
                    }
                    continue;
                }
            };
            let mut w_files = Vec::new();
            for entry in read_w {
                let entry = match entry {
                    Ok(e) => e,
                    Err(e) => {
                        ctx.diagnostic("store_unreadable", None, Some(&w), e.to_string());
                        continue;
                    }
                };
                if is_agent_jsonl_name(&entry.file_name()) {
                    let path = entry.path();
                    if entry_is_file(&entry, &path) {
                        w_files.push(path);
                    }
                }
            }
            w_files.sort();
            out.extend(w_files);
        }
    }
    out
}

fn discover_home_files(
    ctx: &Context,
    home: &Path,
    subagents: bool,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let projects_dir = home.join("projects");
    let read_projects = match fs::read_dir(&projects_dir) {
        Ok(read) => read,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                ctx.diagnostic("store_unreadable", None, Some(&projects_dir), e.to_string());
            }
            return (Vec::new(), Vec::new());
        }
    };
    let mut project_dirs = Vec::new();
    for entry in read_projects {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                ctx.diagnostic("store_unreadable", None, Some(&projects_dir), e.to_string());
                continue;
            }
        };
        let path = entry.path();
        if entry_is_dir(&entry, &path) {
            project_dirs.push(path);
        }
    }
    project_dirs.sort();
    let mut top = Vec::new();
    let mut sub = Vec::new();
    for proj in project_dirs {
        let read_proj = match fs::read_dir(&proj) {
            Ok(read) => read,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    ctx.diagnostic("store_unreadable", None, Some(&proj), e.to_string());
                }
                continue;
            }
        };
        let mut proj_top = Vec::new();
        let mut proj_dirs = Vec::new();
        for entry in read_proj {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    ctx.diagnostic("store_unreadable", None, Some(&proj), e.to_string());
                    continue;
                }
            };
            let name = entry.file_name();
            let path = entry.path();
            if Path::new(&name).extension().is_some_and(|e| e == "jsonl")
                && entry_is_file(&entry, &path)
            {
                proj_top.push(path);
            } else if subagents && entry_is_dir(&entry, &path) {
                proj_dirs.push(path);
            }
        }
        proj_top.sort();
        top.extend(proj_top);
        if subagents && !proj_dirs.is_empty() {
            proj_dirs.sort();
            for d in proj_dirs {
                sub.extend(agents(ctx, &d.join("subagents")));
            }
        }
    }
    (top, sub)
}

fn top_files(ctx: &Context, home: &Path) -> Vec<PathBuf> {
    discover_home_files(ctx, home, false).0
}

fn resolve_files(ctx: &Context, home: &Path) -> Vec<(PathBuf, bool)> {
    let (top, sub) = discover_home_files(ctx, home, true);
    top.into_iter()
        .map(|path| (path, false))
        .chain(sub.into_iter().map(|path| (path, true)))
        .collect()
}
fn load_cache(ctx: &Context) -> Value {
    fs::read(ctx.cache_dir.join("claude-meta-rust-v3.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}
fn save_cache(ctx: &Context, cache: &Value) {
    let destination =
        match crate::core::ensure_output_path(ctx, &ctx.cache_dir.join("claude-meta-rust-v3.json"))
        {
            Ok(path) => path,
            Err(_) => return,
        };
    if let Ok(bytes) = serde_json::to_vec(cache) {
        let _ = crate::core::atomic_write(&destination, &bytes, "claude-meta-rust-v3");
    }
}
fn extract(ctx: &Context, path: &Path) -> Value {
    let mut m = json!({"cwd":null,"branch":null,"title":null,"first_prompt":null,"started":null,"updated":null,"model":null,"entrypoint":null});
    let (mut ai, mut custom) = (Value::Null, Value::Null);
    for (i, r) in records(ctx, path, 0, None) {
        if !truth(&m["cwd"]) && truth(&r["cwd"]) {
            m["cwd"] = r["cwd"].clone();
            m["branch"] = r["gitBranch"].clone();
            m["entrypoint"] = r["entrypoint"].clone();
        }
        if !truth(&m["started"]) && truth(&r["timestamp"]) {
            m["started"] = r["timestamp"].clone();
        }
        match s(&r, "type") {
            "ai-title" => ai = r["aiTitle"].clone(),
            "custom-title" => custom = r["customTitle"].clone(),
            "assistant" if !truth(&m["model"]) => m["model"] = r["message"]["model"].clone(),
            "user" if !truth(&m["first_prompt"]) => {
                let c = &r["message"]["content"];
                let text = if let Some(a) = c.as_array() {
                    a.iter()
                        .filter(|b| s(b, "type") == "text")
                        .map(|b| s(b, "text"))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    s(&r["message"], "content").into()
                };
                if !text.is_empty() {
                    let (role, text) = classify_claude_text(&text, &r);
                    if role == "prompt" || role == "command" {
                        m["first_prompt"] = json!(first_prompt(&text));
                        for (key, value) in crate::launch::fields(&text) {
                            m[key] = value;
                        }
                    }
                }
            }
            _ => {}
        }
        if i > 400
            || (truth(&m["cwd"])
                && truth(&m["first_prompt"])
                && truth(&m["model"])
                && (truth(&ai) || truth(&custom)))
        {
            break;
        }
    }
    for r in tail_lines(ctx, path, 262144) {
        if truth(&r["timestamp"]) {
            m["updated"] = r["timestamp"].clone();
        }
        if s(&r, "type") == "custom-title" {
            custom = r["customTitle"].clone();
        } else if s(&r, "type") == "ai-title" && !truth(&ai) {
            ai = r["aiTitle"].clone();
        }
    }
    m["title"] = if truth(&custom) { custom } else { ai };
    if !truth(&m["updated"]) {
        m["updated"] = json!(mtime(path).map(iso));
    }
    m
}
fn row_from_meta(path: &Path, home_tilde: &str, sub: bool, m: &Value) -> Option<Value> {
    let key = path.to_string_lossy();
    let mut row = json!({"harness":"claude","home":home_tilde,"id":path.file_stem().unwrap_or_default().to_string_lossy(),"parent":null,"kind":"main","cwd":m["cwd"],"branch":m["branch"],"title":m["title"],"first_prompt":m["first_prompt"],"started":m["started"],"updated":m["updated"],"model":m["model"],"entrypoint":m["entrypoint"],"path":key,"agent_type":null});
    for field in [
        "launch_surface",
        "launch_subject",
        "launch_launcher",
        "launch_parent",
    ] {
        row[field] = m.get(field).cloned().unwrap_or(Value::Null);
    }
    if sub {
        let root = path
            .ancestors()
            .find(|p| p.file_name().is_some_and(|n| n == "subagents"))?;
        let workflow = path
            .parent()
            .filter(|p| *p != root)
            .and_then(Path::file_name)
            .map(|s| s.to_string_lossy().into_owned());
        let info = fs::read(path.with_extension("meta.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or(Value::Null);
        let name = s(&info, "name");
        let desc = s(&info, "description");
        let mut title = if !name.is_empty() {
            name.to_owned()
        } else if !desc.is_empty() {
            desc.to_owned()
        } else {
            s(m, "title").into()
        };
        if !name.is_empty() && !desc.is_empty() {
            title = format!("{name}: {desc}");
        }
        if let Some(w) = &workflow
            && name.is_empty()
            && desc.is_empty()
        {
            title = format!("{w}: {}", one_line(s(m, "first_prompt"), 90));
        }
        row["id"] = json!(
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .strip_prefix("agent-")
                .unwrap_or_default()
        );
        row["parent"] = json!(
            root.parent()
                .and_then(Path::file_name)
                .unwrap_or_default()
                .to_string_lossy()
        );
        row["kind"] = json!(if workflow.is_some() {
            "workflow-agent"
        } else {
            "subagent"
        });
        row["title"] = json!(title);
        row["agent_type"] = info["agentType"].clone();
    }
    Some(row)
}

fn meta(ctx: &Context, path: &Path, home: &Path, sub: bool, cache: &mut Value) -> Option<Value> {
    let st = match fs::metadata(path) {
        Ok(s) => s,
        Err(e) => {
            ctx.diagnostic(
                "store_unreadable",
                Some("claude"),
                Some(path),
                e.to_string(),
            );
            return None;
        }
    };
    let key = path.to_string_lossy().into_owned();
    let modified = st
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!("{}:{}", d.as_secs(), d.subsec_nanos()));
    let cached = &cache[&key];
    let m = if cached["size"] == json!(st.len())
        && cached["mtime"] == json!(modified)
        && cached["meta"].is_object()
    {
        cached["meta"].clone()
    } else {
        let m = extract(ctx, path);
        if !ctx
            .diagnostics
            .borrow()
            .iter()
            .any(|d| d.store_id.as_deref() == Some(key.as_str()))
        {
            cache[&key] = json!({"size":st.len(),"mtime":modified,"meta":m});
        } else if let Some(entries) = cache.as_object_mut() {
            entries.remove(&key);
        }
        m
    };
    row_from_meta(path, &ctx.tilde(home), sub, &m)
}

pub(crate) struct SyncCandidate {
    pub(crate) home_tilde: String,
    pub(crate) path: PathBuf,
    pub(crate) is_sub: bool,
    pub(crate) raw_id: String,
    pub(crate) meta: fs::Metadata,
}

fn candidate_identity(path: &Path, is_sub: bool) -> Option<(String, String)> {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    if is_sub {
        let root = path
            .ancestors()
            .find(|p| p.file_name().is_some_and(|n| n == "subagents"))?;
        let parent = root
            .parent()
            .and_then(Path::file_name)
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let id = stem.strip_prefix("agent-").unwrap_or_default().to_owned();
        Some((parent, id))
    } else {
        Some((String::new(), stem.into_owned()))
    }
}

pub(crate) fn sync_candidates(ctx: &Context) -> Vec<SyncCandidate> {
    let mut out: Vec<SyncCandidate> = Vec::new();
    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    for home in Claude.homes(ctx) {
        let home_tilde = ctx.tilde(&home);
        let (top, sub) = discover_home_files(ctx, &home, true);
        for (path, is_sub) in top
            .into_iter()
            .map(|p| (p, false))
            .chain(sub.into_iter().map(|p| (p, true)))
        {
            let st = match fs::metadata(&path) {
                Ok(s) => s,
                Err(e) => {
                    ctx.diagnostic(
                        "store_unreadable",
                        Some("claude"),
                        Some(&path),
                        e.to_string(),
                    );
                    continue;
                }
            };
            if !st.is_file() {
                continue;
            }
            let Some((parent, raw_id)) = candidate_identity(&path, is_sub) else {
                continue;
            };
            let dedupe_key = (parent, raw_id.clone());
            let cand = SyncCandidate {
                home_tilde: home_tilde.clone(),
                path,
                is_sub,
                raw_id,
                meta: st,
            };
            if let Some(&i) = seen.get(&dedupe_key) {
                let new_rank = (cand.meta.len(), cand.meta.modified().ok());
                let old_rank = (out[i].meta.len(), out[i].meta.modified().ok());
                if new_rank > old_rank {
                    out[i] = cand;
                }
            } else {
                seen.insert(dedupe_key, out.len());
                out.push(cand);
            }
        }
        ctx.cover("claude", Some(&home), "sessions", "read", None);
    }
    out
}

const SCOPE_READ_BUF: usize = 4096;

enum ScopeField {
    Cwd,
    GitBranch,
    Other,
}

impl<'de> Deserialize<'de> for ScopeField {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        struct FieldVisitor;
        impl Visitor<'_> for FieldVisitor {
            type Value = ScopeField;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object key")
            }
            fn visit_str<E: serde::de::Error>(
                self,
                v: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(match v {
                    "cwd" => ScopeField::Cwd,
                    "gitBranch" => ScopeField::GitBranch,
                    _ => ScopeField::Other,
                })
            }
        }
        de.deserialize_identifier(FieldVisitor)
    }
}

struct ScopeRecord {
    cwd: Option<Value>,
    git_branch: Option<Value>,
}

impl<'de> Deserialize<'de> for ScopeRecord {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        struct RecordVisitor;
        impl<'de> Visitor<'de> for RecordVisitor {
            type Value = ScopeRecord;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut cwd = None;
                let mut git_branch = None;
                while let Some(field) = map.next_key::<ScopeField>()? {
                    match field {
                        ScopeField::Cwd => cwd = Some(map.next_value::<Value>()?),
                        ScopeField::GitBranch => git_branch = Some(map.next_value::<Value>()?),
                        ScopeField::Other => {
                            let _ = map.next_value::<Validated>()?;
                        }
                    }
                }
                Ok(ScopeRecord { cwd, git_branch })
            }
        }
        de.deserialize_map(RecordVisitor)
    }
}

pub(crate) fn read_scope_fields(
    ctx: &Context,
    path: &Path,
    expected_stamp: &FileStamp,
) -> Option<(Option<String>, Option<String>)> {
    ctx.protect_source(path);
    let file = File::open(path).ok()?;
    if file_stamp(&file.metadata().ok()?) != *expected_stamp {
        return None;
    }
    let mut reader = BufReader::with_capacity(SCOPE_READ_BUF, file);
    let mut line = Vec::new();
    let mut found: Option<(Option<String>, Option<String>)> = None;
    let mut index = 0usize;
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line).ok()?;
        if n == 0 {
            break;
        }
        let rec = decode_as::<ScopeRecord>(&line).ok()?;
        if rec.cwd.as_ref().is_some_and(truth) {
            found = Some((
                rec.cwd.as_ref().and_then(Value::as_str).map(str::to_owned),
                rec.git_branch
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ));
            break;
        }
        if index > 400 {
            break;
        }
        index += 1;
    }
    let post_fd_stamp = file_stamp(&reader.into_inner().metadata().ok()?);
    if post_fd_stamp != *expected_stamp {
        return None;
    }
    let post_path_stamp = file_stamp(&fs::metadata(path).ok()?);
    if post_path_stamp != *expected_stamp {
        return None;
    }
    Some(found.unwrap_or((None, None)))
}

pub(crate) fn build_sync_row(ctx: &Context, cand: &SyncCandidate) -> Option<Session> {
    let mut m = extract(ctx, &cand.path);
    if !truth(&m["updated"]) {
        m["updated"] = json!(
            cand.meta
                .modified()
                .ok()
                .map(DateTime::<Utc>::from)
                .map(iso)
        );
    }
    row_from_meta(&cand.path, &cand.home_tilde, cand.is_sub, &m)
}
fn dedupe(rows: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = vec![];
    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    for r in rows {
        let key = (s(&r, "parent").to_owned(), s(&r, "id").to_owned());
        if let Some(&i) = seen.get(&key) {
            let rank = |r: &Value| {
                let p = Path::new(s(r, "path"));
                (fs::metadata(p).map(|m| m.len()).unwrap_or(0), mtime(p))
            };
            let mut copies = out[i]["copies"].as_array().cloned().unwrap_or_default();
            if rank(&r) > rank(&out[i]) {
                copies.push(out[i]["home"].clone());
                out[i] = r;
            } else {
                copies.push(r["home"].clone());
            }
            copies.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            copies.dedup();
            out[i]["copies"] = json!(copies);
        } else {
            seen.insert(key, out.len());
            out.push(r);
        }
    }
    out
}
impl StoreAdapter for Claude {
    fn name(&self) -> &'static str {
        "claude"
    }
    fn display_name(&self) -> &'static str {
        "Claude Code"
    }
    fn liveness(&self) -> bool {
        true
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
        let mut c = vec![];
        if let Some(p) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
            c.push(PathBuf::from(p));
        }
        c.push(ctx.home.join(".claude"));
        let roots = entries(ctx, &ctx.home)
            .into_iter()
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with(".claude"))
            })
            .collect::<Vec<_>>();
        c.extend(roots.clone());
        for root in roots {
            for child in entries(ctx, &root) {
                let p = child.join("config");
                if p.join("projects").is_dir() {
                    c.push(p);
                }
            }
        }
        if let Some(inst) = ctx.t3_settings()["providerInstances"].as_object() {
            for v in inst.values() {
                if s(v, "driver") == "claudeAgent" {
                    let p = s(&v["config"], "homePath").trim();
                    if !p.is_empty() {
                        c.push(ctx.expand(p));
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        c.into_iter()
            .filter(|p| {
                p.join("projects").is_dir()
                    && seen.insert(fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
            })
            .collect()
    }
    fn sessions(
        &self,
        ctx: &Context,
        since: Option<DateTime<Utc>>,
        subagents: bool,
    ) -> Result<Vec<Session>> {
        let mut cache = load_cache(ctx);
        let mut rows = vec![];
        for home in self.homes(ctx) {
            let (top, sub) = discover_home_files(ctx, &home, subagents);
            for (p, is_sub) in top
                .into_iter()
                .map(|p| (p, false))
                .chain(sub.into_iter().map(|p| (p, true)))
            {
                if since.is_some_and(|cut| mtime(&p).is_none_or(|t| t < cut)) {
                    continue;
                }
                if let Some(r) = meta(ctx, &p, &home, is_sub, &mut cache) {
                    rows.push(r);
                }
            }
            ctx.cover("claude", Some(&home), "sessions", "read", None);
        }
        if !ctx.normalized_sync.get() {
            save_cache(ctx, &cache);
        }
        Ok(dedupe(rows))
    }
    fn resolve(&self, ctx: &Context, ident: &str) -> Result<Vec<Session>> {
        let mut cache: Option<Value> = None;
        let mut rows = vec![];
        for home in self.homes(ctx) {
            let mut resolve = |files: &[(PathBuf, bool)]| {
                for (p, sub) in files {
                    let stem = p.file_stem().unwrap_or_default().to_string_lossy();
                    let id = if *sub {
                        stem.strip_prefix("agent-").unwrap_or_default()
                    } else {
                        &stem
                    };
                    if id.starts_with(ident)
                        && let Some(r) = meta(
                            ctx,
                            p,
                            &home,
                            *sub,
                            cache.get_or_insert_with(|| load_cache(ctx)),
                        )
                    {
                        rows.push(r);
                    }
                }
            };
            if ctx.memo_stores.get() {
                let mut listings = ctx.claude_files.borrow_mut();
                resolve(
                    listings
                        .entry(home.clone())
                        .or_insert_with(|| resolve_files(ctx, &home)),
                );
            } else {
                resolve(&resolve_files(ctx, &home));
            }
        }
        if let Some(cache) = cache {
            save_cache(ctx, &cache);
        }
        Ok(dedupe(rows))
    }
    fn children(&self, ctx: &Context, row: &Session) -> Result<Vec<Session>> {
        if s(row, "kind") != "main" {
            return Ok(vec![]);
        }
        let mut cache = load_cache(ctx);
        let mut paths = agents(
            ctx,
            &Path::new(s(row, "path"))
                .with_extension("")
                .join("subagents"),
        );
        paths.sort();
        let rows = paths
            .iter()
            .filter_map(|p| meta(ctx, p, &ctx.expand(s(row, "home")), true, &mut cache))
            .collect();
        save_cache(ctx, &cache);
        Ok(dedupe(rows))
    }
    fn events<'a>(
        &self,
        ctx: &'a Context,
        row: &'a Session,
        needles: Option<&[String]>,
    ) -> Result<Box<dyn Iterator<Item = Event> + 'a>> {
        let mut seen = HashSet::new();
        Ok(Box::new(
            records(ctx, Path::new(s(row, "path")), 0, needles).flat_map(move |(_, r)| {
                let uid = s(&r, "uuid");
                if !uid.is_empty() && !seen.insert(uid.to_owned()) {
                    return vec![];
                }
                record_events(&r)
            }),
        ))
    }
    fn prompt_events(&self, ctx: &Context, row: &Session) -> Result<Vec<Event>> {
        let mut seen = HashSet::new();
        let mut headless = false;
        let mut events = vec![];
        for (_, record) in records(ctx, Path::new(s(row, "path")), 0, None) {
            headless |= s(&record, "type") == "user" && s(&record, "entrypoint").starts_with("sdk");
            let uid = s(&record, "uuid");
            if uid.is_empty() || seen.insert(uid.to_owned()) {
                events.extend(record_events(&record));
            }
        }
        if headless {
            for event in &mut events {
                if let Some((_, excluded)) = &mut event.user_turn {
                    *excluded = true;
                }
            }
        }
        Ok(events)
    }
    fn where_info(&self, ctx: &Context) -> Result<Vec<Value>> {
        let homes = self.homes(ctx);
        let mut names: HashMap<String, HashSet<PathBuf>> = HashMap::new();
        for h in &homes {
            for f in top_files(ctx, h) {
                names
                    .entry(
                        f.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned(),
                    )
                    .or_default()
                    .insert(h.clone());
            }
        }
        let shared = names.values().filter(|v| v.len() > 1).count();
        Ok(homes.iter().map(|h|{let files=top_files(ctx, h);json!({"harness":"claude","path":ctx.tilde(h),"sessions":files.len(),"newest":files.iter().filter_map(|p|mtime(p)).max().map(iso),"index":"projects/<cwd-slug>/<session>.jsonl (no index; scan files)","notes":format!("history.jsonl is a typed-prompt log only (misses SDK/T3/subagent prompts){}",if shared>0{format!("; {shared} sessions exist as copies in more than one home (listed once)")}else{String::new()})})}).collect())
    }
}
/// The tool call a hook attachment fired on. Claude Code also writes
/// synthetic ids there: `<call>-context` for a call's context, and names
/// such as `repl-hook-feedback-limit` that belong to no call.
fn hook_call_id(raw: &str) -> Option<String> {
    let id = raw.strip_suffix("-context").unwrap_or(raw);
    let rest = id.strip_prefix("toolu_")?;
    (!rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then(|| id.to_owned())
}
pub(crate) const PARSER_REVISION: &str = "claude-queued-v1:";

fn delivered_command(r: &Value) -> Option<Event> {
    let a = &r["attachment"];
    let text = match &a["prompt"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match s(part, "type") {
                "text" => part["text"].as_str(),
                "image" => Some("[image]"),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    if text.trim().is_empty() {
        return None;
    }
    let ts = parse_ts(&r["timestamp"]).or_else(|| parse_ts(&a["timestamp"]));
    if truth(&a["isMeta"])
        || truth(&r["isMeta"])
        || s(a, "commandMode") == "task-notification"
        || matches!(s(&a["origin"], "kind"), "peer" | "task-notification")
        || s(a, "promptSource") == "system"
    {
        return Some(Event::new("notice", text, ts));
    }
    let (role, body) = match s(a, "commandMode") {
        "" | "prompt" => classify_claude_text(&text, r),
        "bash" => (
            "command".into(),
            format!("!{}", text.trim_start_matches('!')),
        ),
        _ => return Some(Event::new("notice", text, ts)),
    };
    let mut event = Event::new(&role, body, ts);
    if role == "prompt" || role == "command" {
        event.user_turn = Some((
            if role == "prompt" {
                event.text.clone()
            } else {
                text
            },
            role != "prompt",
        ));
    }
    Some(event)
}

pub(crate) fn unparsed_delivery(r: &Value) -> bool {
    let a = &r["attachment"];
    if s(r, "type") != "attachment" {
        return false;
    }
    match s(a, "type") {
        "queued_command" => delivered_command(r).is_none(),
        "prompt_snapshot" | "hook_additional_context" => false,
        _ => a.get("prompt").is_some() || a.get("commandMode").is_some(),
    }
}

pub(crate) fn record_events(r: &Value) -> Vec<Event> {
    let ts = parse_ts(&r["timestamp"]);
    let mut out = vec![];
    match s(r, "type") {
        "user" => {
            let c = &r["message"]["content"];
            if let Some(t) = c.as_str() {
                let (role, text) = classify_claude_text(t, r);
                let mut event = Event::new(&role, text, ts);
                event.user_turn = Some((
                    if role == "prompt" {
                        event.text.clone()
                    } else {
                        t.to_owned()
                    },
                    role != "prompt",
                ));
                out.push(event);
            } else if let Some(a) = c.as_array() {
                let mut texts = vec![];
                for b in a {
                    match s(b, "type") {
                        "tool_result" => {
                            let content = &b["content"];
                            let text = if let Some(a) = content.as_array() {
                                a.iter()
                                    .filter(|b| s(b, "type") == "text")
                                    .map(|b| s(b, "text"))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            } else {
                                body(content)
                            };
                            let mut e = Event::new("result", text, ts);
                            e.error = truth(&b["is_error"]);
                            e.tool_use_id = opt_s(b, "tool_use_id");
                            if a.iter().filter(|b| s(b, "type") == "tool_result").count() == 1 {
                                e.git = r["toolUseResult"].get("gitOperation").cloned();
                            }
                            out.push(e);
                        }
                        "text" => texts.push(s(b, "text").to_owned()),
                        "image" => texts.push("[image]".into()),
                        _ => {}
                    }
                }
                if !texts.is_empty() {
                    let (role, text) = classify_claude_text(&texts.join("\n"), r);
                    let mut event = Event::new(&role, text, ts);
                    event.user_turn = Some((
                        if role == "prompt" {
                            event.text.clone()
                        } else {
                            texts.join("\n")
                        },
                        role != "prompt",
                    ));
                    out.push(event);
                }
            }
        }
        "assistant" => {
            if let Some(a) = r["message"]["content"].as_array() {
                for b in a {
                    if s(b, "type") == "text" && !s(b, "text").trim().is_empty() {
                        let mut e = Event::new("assistant", s(b, "text"), ts);
                        e.model = opt_s(&r["message"], "model");
                        out.push(e);
                    } else if s(b, "type") == "tool_use" {
                        let mut e = Event::new("tool", "", ts);
                        e.name = opt_s(b, "name");
                        e.input = b.get("input").cloned();
                        e.id = opt_s(b, "id");
                        out.push(e);
                    }
                }
            }
            if truth(&r["isApiErrorMessage"]) || truth(&r["error"]) {
                let err = if truth(&r["error"]) {
                    r["error"].clone()
                } else {
                    json!("")
                };
                let mut e = Event::new(
                    "system",
                    format!(
                        "[api error] {}",
                        one_line(&crate::util::python_json(&err), 300)
                    ),
                    ts,
                );
                e.error = true;
                out.push(e);
            }
        }
        "system" => {
            let sub = s(r, "subtype");
            if sub == "compact_boundary" {
                let m = &r["compactMetadata"];
                let py = |v: &Value| if v.is_null() { "None".into() } else { body(v) };
                out.push(Event::new(
                    "system",
                    format!(
                        "[compacted: {}, {} tokens before]",
                        py(&m["trigger"]),
                        py(&m["preTokens"])
                    ),
                    ts,
                ));
            } else if s(r, "level") == "error" {
                let mut e = Event::new(
                    "system",
                    format!(
                        "[error] {}",
                        one_line(
                            if s(r, "content").is_empty() {
                                sub
                            } else {
                                s(r, "content")
                            },
                            300
                        )
                    ),
                    ts,
                );
                e.error = true;
                out.push(e);
            }
        }
        // Claude Code records the system prompt it sent once per request
        // shape (--system-prompt-snapshot), and the injected context
        // (loaded CLAUDE.md and AGENTS.md) as request blobs. Both are what the
        // model saw as instructions; show them as notices.
        "api-request-shape" => {
            let text = r["shape"]["system"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| s(b, "type") == "text")
                .map(|b| s(b, "text"))
                .collect::<Vec<_>>()
                .join("\n\n");
            if !text.trim().is_empty() {
                out.push(Event::new("notice", format!("[system prompt] {text}"), ts));
            }
        }
        "api-request-blob" if s(&r["message"], "role") == "user" => {
            let c = &r["message"]["content"];
            let text = match c.as_array() {
                Some(a) => a
                    .iter()
                    .filter(|b| s(b, "type") == "text")
                    .map(|b| s(b, "text"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                None => c.as_str().unwrap_or_default().to_owned(),
            };
            // Only the reminders: any user text after them is a conversation
            // turn that show already prints.
            static REMINDER: LazyLock<regex::Regex> = LazyLock::new(|| {
                regex::Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").unwrap()
            });
            if text.trim_start().starts_with("<system-reminder>") {
                let reminders = REMINDER
                    .find_iter(&text)
                    .map(|m| m.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !reminders.is_empty() {
                    out.push(Event::new(
                        "notice",
                        format!("[instructions] {reminders}"),
                        ts,
                    ));
                }
            }
        }
        "attachment" if s(&r["attachment"], "type") == "queued_command" => {
            out.extend(delivered_command(r));
        }
        // Hook output the model saw: a hook's additionalContext, recorded as
        // an attachment with its hook name and, for tool hooks, the call it
        // fired on. The same text reaches the request as a system blob, but
        // blobs are deduplicated and carry no time or call, so read it here.
        "attachment" if s(&r["attachment"], "type") == "hook_additional_context" => {
            let a = &r["attachment"];
            let text = match a["content"].as_array() {
                Some(parts) => parts
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n"),
                None => a["content"].as_str().unwrap_or_default().to_owned(),
            };
            if !text.trim().is_empty() {
                let hook = s(a, "hookName");
                let label = if hook.is_empty() { "hook" } else { hook };
                let mut e = Event::new("notice", format!("[hook {label}] {text}"), ts);
                let event = match s(a, "hookEvent") {
                    "" => hook.split(':').next().unwrap_or_default(),
                    ev => ev,
                };
                if event.contains("ToolUse") {
                    e.tool_use_id = hook_call_id(s(a, "toolUseID"));
                }
                out.push(e);
            }
        }
        _ => {}
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_delivery_distinguishes_steers_from_notifications() {
        let mut record = json!({"type":"attachment","timestamp":"2026-01-02T12:00:00Z","attachment":{
            "type":"queued_command","commandMode":"prompt","prompt":[{"type":"text","text":"change direction"},{"type":"image","data":"hidden"}],"timestamp":"2026-01-01T00:00:00Z"}});
        let e = record_events(&record).pop().unwrap();
        assert_eq!(e.role, "prompt");
        assert_eq!(e.text, "change direction\n[image]");
        assert_eq!(e.ts, parse_ts(&record["timestamp"]));
        assert_eq!(e.user_turn, Some((e.text, false)));
        for extra in [
            json!({"isMeta":true}),
            json!({"origin":{"kind":"peer"}}),
            json!({"commandMode":"task-notification"}),
        ] {
            let mut notice = record.clone();
            notice["attachment"]
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let e = record_events(&notice).pop().unwrap();
            assert_eq!(e.role, "notice");
            assert!(e.user_turn.is_none());
        }
        record["attachment"]["prompt"] = json!("echo example");
        record["attachment"]["commandMode"] = json!("bash");
        let bash = record_events(&record).pop().unwrap();
        assert_eq!(bash.role, "command");
        assert_eq!(bash.text, "!echo example");
        record["attachment"]["commandMode"] = json!("new-machine-mode");
        let unknown = record_events(&record).pop().unwrap();
        assert_eq!(unknown.role, "notice");
        assert!(unknown.user_turn.is_none());
        record["attachment"]["prompt"] = json!({"unknown":"opaque"});
        assert!(unparsed_delivery(&record));
        assert!(record_events(&record).is_empty());
        for kind in ["file", "dynamic_skill", "nested_memory", "edited_text_file"] {
            let other = json!({"type":"attachment","attachment":{"type":kind,"content":"private"}});
            assert!(record_events(&other).is_empty());
            assert!(!unparsed_delivery(&other));
        }
    }

    #[test]
    fn save_cache_writes_the_cache_file_without_leaving_a_temp() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().into();
        ctx.cache_dir = temp.path().join("cache");
        save_cache(&ctx, &json!({"runs": 1}));
        let raw = fs::read(ctx.cache_dir.join("claude-meta-rust-v3.json")).unwrap();
        let saved: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(saved["runs"], 1);
        save_cache(&ctx, &json!({"runs": 2}));
        let raw = fs::read(ctx.cache_dir.join("claude-meta-rust-v3.json")).unwrap();
        let saved: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(saved["runs"], 2);
        let siblings: Vec<String> = fs::read_dir(&ctx.cache_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(siblings, vec!["claude-meta-rust-v3.json".to_string()]);
    }

    #[test]
    fn resolve_file_memo_is_opt_in_and_context_local() {
        let dir = tempfile::tempdir().unwrap();
        let mut live = Context::from_env();
        live.home = dir.path().into();
        live.cache_dir = dir.path().join("cache");
        let project = live.home.join(".claude/projects/fixture");
        let subagents = project.join("session-first/subagents");
        fs::create_dir_all(&subagents).unwrap();
        let transcript = r#"{"type":"user","cwd":"/fixture","timestamp":"2026-01-01T00:00:00Z","message":{"content":"hello"}}"#;
        fs::write(project.join("session-first.jsonl"), transcript).unwrap();

        let mut memoized = Context::from_env();
        memoized.home = live.home.clone();
        memoized.cache_dir = live.cache_dir.clone();
        memoized.memo_stores.set(true);
        for ctx in [&live, &memoized] {
            assert_eq!(Claude.resolve(ctx, "session-first").unwrap().len(), 1);
        }
        fs::write(subagents.join("agent-session-new.jsonl"), transcript).unwrap();
        assert!(Claude.resolve(&memoized, "session-new").unwrap().is_empty());
        assert_eq!(Claude.resolve(&live, "session-new").unwrap().len(), 1);

        let mut fresh = Context::from_env();
        fresh.home = live.home.clone();
        fresh.cache_dir = live.cache_dir.clone();
        fresh.memo_stores.set(true);
        let rows = Claude.resolve(&fresh, "session-new").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["kind"], "subagent");
    }
    #[test]
    fn classifies_user_intent() {
        assert_eq!(
            classify_claude_text("<system-reminder>x</system-reminder> hello", &json!({})),
            ("prompt".into(), "hello".into())
        );
        assert_eq!(
            classify_claude_text(
                "<command-name>compact</command-name><command-args>why</command-args>",
                &json!({})
            ),
            ("command".into(), "/compact why".into())
        );
        assert_eq!(
            classify_claude_text("ignored", &json!({"isMeta":true})).0,
            "notice"
        );
    }
    #[test]
    fn event_order_and_results() {
        let events = record_events(
            &json!({"type":"user","message":{"content":[{"type":"text","text":"hello"},{"type":"tool_result","content":[{"type":"text","text":"failure"}],"is_error":true,"tool_use_id":"x"},{"type":"image"}]}}),
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].role, "result");
        assert!(events[0].error);
        assert_eq!(events[1].text, "hello\n[image]");
    }
    #[test]
    fn hook_additional_context_becomes_a_notice_on_its_call() {
        // Shape as Claude Code 2.1.333 records it (session line, trimmed).
        let tool_hook = record_events(&json!({"type":"attachment",
            "timestamp":"2026-12-01T16:13:15.586Z",
            "attachment":{"type":"hook_additional_context",
                "content":["[library] STALE MODEL: this delegate_task launches gpt-6.1-sol"],
                "hookName":"PreToolUse:mcp__t3-code__delegate_task",
                "toolUseID":"toolu_01Ecs","hookEvent":"PreToolUse"}}));
        assert_eq!(tool_hook.len(), 1);
        assert_eq!(tool_hook[0].role, "notice");
        assert_eq!(
            tool_hook[0].text,
            "[hook PreToolUse:mcp__t3-code__delegate_task] [library] STALE MODEL: this delegate_task launches gpt-6.1-sol"
        );
        assert_eq!(tool_hook[0].tool_use_id.as_deref(), Some("toolu_01Ecs"));
        assert!(tool_hook[0].ts.is_some());
        // SessionStart records its event name as the toolUseID; it is no call.
        let session = record_events(&json!({"type":"attachment",
            "attachment":{"type":"hook_additional_context","content":["one","two"],
                "hookName":"SessionStart","toolUseID":"SessionStart","hookEvent":"SessionStart"}}));
        assert_eq!(session.len(), 1);
        assert_eq!(session[0].text, "[hook SessionStart] one\ntwo");
        assert_eq!(session[0].tool_use_id, None);
        // Synthetic PostToolUse ids: a call's context joins its call; a
        // feedback-limit notice names no call.
        let post = |id: &str| {
            record_events(&json!({"type":"attachment",
                "attachment":{"type":"hook_additional_context","content":["x"],
                    "hookName":"PostToolUse:Bash","toolUseID":id,"hookEvent":"PostToolUse"}}))
            .remove(0)
            .tool_use_id
        };
        assert_eq!(
            post("toolu_01Test-context").as_deref(),
            Some("toolu_01Test")
        );
        assert_eq!(post("repl-hook-feedback-limit"), None);
        // Bedrock ids carry a provider segment.
        assert_eq!(
            post("toolu_bdrk_01SnXQc6YVWD8Dom5jz7KhHy-context").as_deref(),
            Some("toolu_bdrk_01SnXQc6YVWD8Dom5jz7KhHy")
        );
        assert_eq!(post("toolu_"), None);
        // Other attachments and empty context stay out.
        for other in [
            json!({"type":"attachment","attachment":{"type":"hook_success","hookName":"PreToolUse:Bash","toolUseID":"t","content":""}}),
            json!({"type":"attachment","attachment":{"type":"hook_additional_context","content":[" "],"hookName":"PreToolUse:Bash","toolUseID":"t"}}),
        ] {
            assert!(record_events(&other).is_empty());
        }
    }
    #[test]
    fn instruction_snapshots_become_notices() {
        let shape = record_events(
            &json!({"type":"api-request-shape","timestamp":"2026-10-28T04:23:50.233Z",
            "shape":{"system":[{"type":"text","text":"You are a test agent."},{"type":"text","text":"Follow the rules."}],"tools":[]}}),
        );
        assert_eq!(shape.len(), 1);
        assert_eq!(shape[0].role, "notice");
        assert_eq!(
            shape[0].text,
            "[system prompt] You are a test agent.\n\nFollow the rules."
        );
        let context = record_events(&json!({"type":"api-request-blob","hash":"h1",
            "message":{"role":"user","content":[{"type":"text","text":"<system-reminder>\nContents of /w/AGENTS.md:\nBe brief.\n</system-reminder>"}]}}));
        assert_eq!(context.len(), 1);
        assert_eq!(context[0].role, "notice");
        assert!(
            context[0]
                .text
                .starts_with("[instructions] <system-reminder>")
        );
        assert!(context[0].text.contains("Be brief."));
        // A reminder followed by the user's request keeps only the reminder.
        let mixed = record_events(&json!({"type":"api-request-blob","hash":"h4",
            "message":{"role":"user","content":[{"type":"text","text":"<system-reminder>env: linux</system-reminder>"},{"type":"text","text":"please fix the build"}]}}));
        assert_eq!(mixed.len(), 1);
        assert_eq!(
            mixed[0].text,
            "[instructions] <system-reminder>env: linux</system-reminder>"
        );
        // Blobs that copy ordinary conversation turns are already shown.
        assert!(
            record_events(&json!({"type":"api-request-blob","hash":"h2",
            "message":{"role":"user","content":[{"type":"text","text":"hello"}]}}))
            .is_empty()
        );
        assert!(record_events(&json!({"type":"api-request-blob","hash":"h3",
            "message":{"role":"assistant","content":[{"type":"text","text":"<system-reminder>x</system-reminder>"}]}})).is_empty());
        assert!(
            record_events(&json!({"type":"api-request-shape","shape":{"system":[]}})).is_empty()
        );
    }
    #[test]
    fn discovery_children_cache() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().into();
        ctx.cache_dir = temp.path().join("cache");
        let project = ctx.home.join(".claude").join("projects").join("proj");
        fs::create_dir_all(
            project
                .join("abc")
                .join("subagents")
                .join("workflows")
                .join("wf"),
        )
        .unwrap();
        fs::write(project.join("abc.jsonl"),"{\"type\":\"user\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/work\",\"message\":{\"content\":\"hello\"}}\n").unwrap();
        fs::write(
            project
                .join("abc")
                .join("subagents")
                .join("workflows")
                .join("wf")
                .join("agent-child.jsonl"),
            "{\"type\":\"user\",\"message\":{\"content\":\"task\"}}\n",
        )
        .unwrap();
        let rows = Claude.sessions(&ctx, None, false).unwrap();
        let parent = rows.iter().find(|r| s(r, "id") == "abc").unwrap();
        assert_eq!(parent["first_prompt"], "hello");
        let children = Claude.children(&ctx, parent).unwrap();
        assert_eq!(children[0]["kind"], "workflow-agent");
        assert_eq!(children[0]["parent"], "abc");
        assert_eq!(children[0]["title"], "wf: task");
        assert_eq!(Claude.resolve(&ctx, "chi").unwrap()[0]["id"], "child");
    }
    #[test]
    fn duplicate_prefers_largest_and_cache_replaces() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().into();
        ctx.cache_dir = temp.path().join("cache");
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        fs::write(&a, "a").unwrap();
        fs::write(&b, "larger").unwrap();
        let rows = dedupe(vec![
            json!({"id":"same","parent":null,"path":a,"home":"~/one"}),
            json!({"id":"same","parent":null,"path":b,"home":"~/two"}),
        ]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["home"], "~/two");
        assert_eq!(rows[0]["copies"], json!(["~/one"]));
        save_cache(&ctx, &json!({"one":1}));
        save_cache(&ctx, &json!({"two":2}));
        assert_eq!(load_cache(&ctx), json!({"two":2}));
    }
    #[test]
    fn malformed_metadata_remains_incomplete_after_cache_reload() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".claude");
        let project = home.join("projects/project");
        fs::create_dir_all(&project).unwrap();
        let path = project.join("broken.jsonl");
        fs::write(
            &path,
            "{\"type\":\"user\",\"message\":{\"content\":\"recoverable prompt\"}}\n{broken\n",
        )
        .unwrap();
        for _ in 0..2 {
            let mut ctx = Context::from_env();
            ctx.home = temp.path().into();
            ctx.cache_dir = temp.path().join("cache");
            let mut cache = load_cache(&ctx);
            for _ in 0..2 {
                let row = meta(&ctx, &path, &home, false, &mut cache).unwrap();
                assert_eq!(row["first_prompt"], "recoverable prompt");
                assert_eq!(ctx.diagnostics.borrow().len(), 1);
                assert_eq!(ctx.diagnostics.borrow()[0].code, "malformed_record");
                assert!(
                    !cache
                        .as_object()
                        .unwrap()
                        .contains_key(path.to_string_lossy().as_ref())
                );
            }
            save_cache(&ctx, &cache);
        }
    }

    #[test]
    fn ignores_legacy_cache_that_could_hide_incomplete_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().into();
        ctx.cache_dir = temp.path().join("cache");
        fs::create_dir_all(&ctx.cache_dir).unwrap();
        fs::write(
            ctx.cache_dir.join("claude-meta-rust-v1.json"),
            "{\"previously_broken\":{\"meta\":{}}}",
        )
        .unwrap();
        assert_eq!(load_cache(&ctx), json!({}));
    }
    #[test]
    fn resolving_missing_id_does_not_create_cache() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().into();
        ctx.cache_dir = temp.path().join("not-created");
        let project = ctx.home.join(".claude/projects/project");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("different-session.jsonl"),
            "{\"type\":\"user\",\"message\":{\"content\":\"hello\"}}\n",
        )
        .unwrap();
        assert!(
            Claude
                .resolve(&ctx, "__missing-fixture-id__")
                .unwrap()
                .is_empty()
        );
        assert!(
            !ctx.cache_dir.exists(),
            "a resolution miss must not persist an unchanged cache"
        );
    }

    #[test]
    fn read_scope_fields_matches_extract_semantics_and_fallbacks() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().into();
        ctx.cache_dir = temp.path().join("cache");

        let p1 = temp.path().join("first-cwd.jsonl");
        let pad = "x".repeat(16 * 1024);
        fs::write(
            &p1,
            format!(
                "{{\"type\":\"file-history-snapshot\"}}\n\
                 {{\"type\":\"user\",\"cwd\":\"\"}}\n\
                 {{\"type\":\"user\",\"cwd\":null}}\n\
                 {{\"type\":\"user\",\"cwd\":false}}\n\
                 {{\"type\":\"user\",\"cwd\":0}}\n\
                 {{\"type\":\"user\",\"cwd\":[]}}\n\
                 {{\"type\":\"user\",\"cwd\":{{}}}}\n\
                 {{\"type\":\"user\",\"\\u0063wd\":\"/work/first\",\"\\u0067itBranch\":\"branch-one\",\"extra\":\"hi\x01\"}}\n\
                 {{\"type\":\"user\",\"cwd\":\"/work/second\",\"gitBranch\":\"branch-two\"}}\n\
                 {{corrupt-after-cwd\n\
                 {{\"type\":\"assistant\",\"blob\":\"{pad}\"}}\n"
            ),
        )
        .unwrap();
        let st1 = file_stamp(&fs::metadata(&p1).unwrap());
        assert_eq!(
            read_scope_fields(&ctx, &p1, &st1),
            Some((Some("/work/first".into()), Some("branch-one".into())))
        );
        assert!(ctx.diagnostics.borrow().is_empty());

        let p2 = temp.path().join("no-branch-on-first-cwd.jsonl");
        fs::write(
            &p2,
            "{\"type\":\"user\",\"cwd\":\"/work/only-cwd\"}\n\
             {\"type\":\"user\",\"cwd\":\"/work/later\",\"gitBranch\":\"later-branch\"}\n",
        )
        .unwrap();
        let st2 = file_stamp(&fs::metadata(&p2).unwrap());
        assert_eq!(
            read_scope_fields(&ctx, &p2, &st2),
            Some((Some("/work/only-cwd".into()), None))
        );

        let p3 = temp.path().join("non-string-truthy-cwd.jsonl");
        fs::write(
            &p3,
            "{\"type\":\"user\",\"cwd\":true,\"gitBranch\":\"keep-branch\"}\n\
             {\"type\":\"user\",\"cwd\":\"/work/second\",\"gitBranch\":\"ignore-branch\"}\n",
        )
        .unwrap();
        let st3 = file_stamp(&fs::metadata(&p3).unwrap());
        assert_eq!(
            read_scope_fields(&ctx, &p3, &st3),
            Some((None, Some("keep-branch".into())))
        );

        let p4 = temp.path().join("dup-keys.jsonl");
        fs::write(
            &p4,
            "{\"cwd\":\"/work/a\",\"cwd\":\"\"}\n\
             {\"cwd\":\"/work/b\",\"cwd\":\"/work/c\",\"gitBranch\":\"b1\",\"gitBranch\":\"b2\"}\n",
        )
        .unwrap();
        let st4 = file_stamp(&fs::metadata(&p4).unwrap());
        assert_eq!(
            read_scope_fields(&ctx, &p4, &st4),
            Some((Some("/work/c".into()), Some("b2".into())))
        );

        let p_bound = temp.path().join("bound-401.jsonl");
        let mut body_401 = String::new();
        for _ in 0..401 {
            body_401.push_str("{\"type\":\"progress\"}\n");
        }
        body_401.push_str("{\"type\":\"user\",\"cwd\":\"/work/at-401\",\"gitBranch\":\"b401\"}\n");
        fs::write(&p_bound, &body_401).unwrap();
        let st_bound = file_stamp(&fs::metadata(&p_bound).unwrap());
        assert_eq!(
            read_scope_fields(&ctx, &p_bound, &st_bound),
            Some((Some("/work/at-401".into()), Some("b401".into())))
        );

        let p_past = temp.path().join("past-401.jsonl");
        let mut body_402 = String::new();
        for _ in 0..402 {
            body_402.push_str("{\"type\":\"progress\"}\n");
        }
        body_402.push_str("{\"type\":\"user\",\"cwd\":\"/work/at-402\",\"gitBranch\":\"b402\"}\n");
        fs::write(&p_past, &body_402).unwrap();
        let st_past = file_stamp(&fs::metadata(&p_past).unwrap());
        assert_eq!(
            read_scope_fields(&ctx, &p_past, &st_past),
            Some((None, None))
        );

        for (name, content) in [
            ("bad-json.jsonl", "{broken\n{\"cwd\":\"/work/a\"}\n"),
            ("non-object.jsonl", "[1,2,3]\n{\"cwd\":\"/work/a\"}\n"),
            (
                "bad-surrogate.jsonl",
                "{\"cwd\":\"/work/a\",\"x\":\"\\ud83d\"}\n",
            ),
            ("bad-number.jsonl", "{\"cwd\":\"/work/a\",\"x\":1e9999}\n"),
        ] {
            let p = temp.path().join(name);
            fs::write(&p, content).unwrap();
            let st = file_stamp(&fs::metadata(&p).unwrap());
            assert_eq!(read_scope_fields(&ctx, &p, &st), None, "{name}");
        }
        assert!(ctx.diagnostics.borrow().is_empty());

        let stale = file_stamp(&fs::metadata(&p1).unwrap());
        assert_eq!(read_scope_fields(&ctx, &p2, &stale), None);
        assert_eq!(
            read_scope_fields(&ctx, &temp.path().join("missing.jsonl"), &st2),
            None
        );
    }
}
