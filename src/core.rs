use crate::{
    adapters::StoreAdapter,
    context::Context,
    model::Session,
    util::{parse_ts, s},
};
use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde_json::Value;

#[derive(Clone, Debug, Default)]
pub struct Filters {
    pub harness: Option<String>,
    pub cwd: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub subagents: bool,
}
#[derive(Debug)]
pub enum SelectionError {
    NotFound(String),
    Ambiguous(Vec<Session>),
    Invalid(String),
}
impl std::fmt::Display for SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(s) => write!(f, "no session matches {s:?}"),
            Self::Ambiguous(rows) => write!(
                f,
                "AMBIGUOUS: {} sessions match; resolve the full id",
                rows.len()
            ),
            Self::Invalid(s) => f.write_str(s),
        }
    }
}
impl std::error::Error for SelectionError {}
pub fn adapters() -> Vec<Box<dyn StoreAdapter>> {
    vec![
        Box::new(crate::adapters::claude::Claude),
        Box::new(crate::adapters::codex::Codex),
        Box::new(crate::adapters::t3::T3),
        Box::new(crate::adapters::opencode::OpenCode),
        Box::new(crate::adapters::grok::Grok),
        Box::new(crate::adapters::antigravity::Antigravity),
        Box::new(crate::adapters::hermes::Hermes),
    ]
}
/// Adapter names in registry order. A command that lists, orders or counts
/// harnesses reads this instead of naming them again, so a new adapter cannot
/// fall out of one of those lists.
pub fn harnesses() -> Vec<&'static str> {
    adapters().iter().map(|a| a.name()).collect()
}
/// Harnesses `platform::live` reports as unsupported: every registered adapter
/// whose `liveness` is false.
pub fn harnesses_without_liveness() -> Vec<&'static str> {
    adapters()
        .iter()
        .filter(|a| !a.liveness())
        .map(|a| a.name())
        .collect()
}
/// Whether `platform::live` has a probe for `name`.
pub fn has_liveness(name: &str) -> bool {
    adapters().iter().any(|a| a.name() == name && a.liveness())
}
/// The adapter's prose name for `name`, or `name` itself when no adapter has it.
pub fn display_name(name: &str) -> String {
    adapters()
        .iter()
        .find(|a| a.name() == name)
        .map_or_else(|| name.to_owned(), |a| a.display_name().to_owned())
}
/// Historical display order for `touched`. New adapters follow in registry order.
pub fn harness_rank(name: &str) -> usize {
    match name {
        "claude" => 0,
        "codex" => 1,
        "grok" => 2,
        "t3" => 3,
        "opencode" => 4,
        _ => adapters()
            .iter()
            .position(|adapter| adapter.name() == name)
            .map_or(usize::MAX, |rank| rank + 5),
    }
}
/// The `--harness` help for a command that reads every adapter.
pub fn harness_help() -> String {
    format!("Comma-separated: {}", harnesses().join(", "))
}
pub fn adapter(name: &str) -> Result<Box<dyn StoreAdapter>> {
    adapters()
        .into_iter()
        .find(|a| a.name() == name)
        .ok_or_else(|| anyhow::anyhow!("no adapter for {name}"))
}
pub fn merge_t3(rows: Vec<Session>) -> Vec<Session> {
    let (mut others, t3): (Vec<_>, Vec<_>) =
        rows.into_iter().partition(|r| s(r, "harness") != "t3");
    // (harness, id) -> last index in `others`, the row `.rev().find` picked.
    // Unmatched T3 rows are pushed into `others` and stay candidates for later
    // rows, so they are added to the map too (later rows win, as with `.rev()`).
    let mut index: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::with_capacity(others.len());
    for (i, p) in others.iter().enumerate() {
        index.insert((s(p, "harness").to_owned(), s(p, "id").to_owned()), i);
    }
    // When several T3 threads ran one provider session, the most recently
    // active thread keeps the link (index in `others` -> its `updated`).
    let mut linked: std::collections::HashMap<usize, Option<DateTime<Utc>>> =
        std::collections::HashMap::new();
    for r in t3 {
        let key = (
            s(&r, "provider").to_owned(),
            s(&r, "provider_id").to_owned(),
        );
        if let Some(&i) = index.get(&key) {
            let updated = parse_ts(&r["updated"]);
            if linked.get(&i).is_some_and(|&held| held > updated) {
                continue;
            }
            linked.insert(i, updated);
            let target = &mut others[i];
            target["t3_thread"] = r["id"].clone();
            target["t3_title"] = r["title"].clone();
            target["provider_instance"] = r["provider_instance"].clone();
        } else {
            index.insert(
                (s(&r, "harness").to_owned(), s(&r, "id").to_owned()),
                others.len(),
            );
            others.push(r);
        }
    }
    others
}
pub fn cwd_match(ctx: &Context, cwd: &str, want: &str) -> bool {
    if cwd.is_empty() {
        return false;
    }
    if want == "." || want == "here" {
        let here = std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        cwd == here || cwd.starts_with(&(here + std::path::MAIN_SEPARATOR_STR))
    } else {
        cwd.to_lowercase()
            .contains(&ctx.expand(want).to_string_lossy().to_lowercase())
    }
}
pub fn gather(ctx: &Context, filters: &Filters) -> Result<Vec<Session>> {
    let names = filters
        .harness
        .as_ref()
        .map(|s| s.split(',').collect::<Vec<_>>());
    let mut rows = Vec::new();
    for a in adapters() {
        if names.as_ref().is_some_and(|n| !n.contains(&a.name())) {
            continue;
        }
        if a.homes(ctx).is_empty() {
            ctx.cover(
                a.name(),
                None,
                "sessions",
                "absent",
                Some("store not found".into()),
            );
        }
        match a.sessions(ctx, filters.since, filters.subagents) {
            Ok(rs) => {
                ctx.remember(&rs);
                rows.extend(rs.into_iter().filter(|r| {
                    filters
                        .cwd
                        .as_ref()
                        .is_none_or(|w| cwd_match(ctx, s(r, "cwd"), w))
                }));
            }
            Err(e) => ctx.diagnostic("store_unreadable", Some(a.name()), None, e.to_string()),
        }
    }
    if names.as_ref().is_none_or(|n| n.contains(&"t3")) {
        rows = merge_t3(rows);
    }
    // Adapters prefilter on file mtime, which moves when a harness appends an
    // undated metadata line to an old session. `--since` means last recorded
    // activity, so recheck it against `updated`.
    // A T3 row left unlinked here passed the adapter only as a link candidate
    // (see `adapters::t3::keep_since`), so it needs a dated `updated` in the window.
    if let Some(since) = filters.since {
        rows.retain(|r| parse_ts(&r["updated"]).map_or(s(r, "harness") != "t3", |d| d >= since));
    }
    if let Some(until) = filters.until {
        rows.retain(|r| parse_ts(&r["started"]).unwrap_or(ctx.now) <= until);
    }
    Ok(rows)
}
/// This host's short name, lowercased, to check the `@host` of an address.
pub(crate) fn local_host() -> &'static str {
    static HOST: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HOST.get_or_init(|| {
        std::env::var("AGENT_TRACES_HOST")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .or_else(|| {
                std::process::Command::new("hostname")
                    .output()
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            })
            .unwrap_or_default()
            .trim()
            .split('.')
            .next()
            .unwrap_or("")
            .to_lowercase()
    })
}
/// Splits the address form Telepathica and Harbor breadcrumbs use,
/// `harness:id` or `harness:id@host`, into an adapter name and the bare id.
/// Anything else, including T3's own `mcp:...` ids, passes through whole.
pub fn split_address(ident: &str) -> Result<(Option<&'static str>, String)> {
    split_address_on(ident, local_host())
}
fn split_address_on(ident: &str, here: &str) -> Result<(Option<&'static str>, String)> {
    let mut id = ident.trim();
    let mut only = None;
    if let Some((name, rest)) = id.split_once(':')
        && let Some(a) = adapters().into_iter().find(|a| a.name() == name)
    {
        only = Some(a.name());
        id = rest;
    }
    if let Some((bare, host)) = id.rsplit_once('@') {
        let host = host.split('.').next().unwrap_or("").to_lowercase();
        if !here.is_empty() && host != here {
            let addr = only.map(|n| format!("{n}:{bare}")).unwrap_or(bare.into());
            return Err(SelectionError::Invalid(format!(
                "{} is on {host}, not this host ({here}); run `agent-traces show {addr}` on {host}",
                ident.trim()
            ))
            .into());
        }
        id = bare;
    }
    Ok((only, id.to_owned()))
}
/// A T3 thread id without its `mcp:`, `thread:` or `import:` prefix.
pub fn bare_thread_id(id: &str) -> &str {
    match id.split_once(':') {
        Some((p, rest)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_alphabetic()) => rest,
        _ => id,
    }
}
pub fn resolve_any(ctx: &Context, ident: &str) -> Result<Vec<Session>> {
    let mut id = ident.trim().to_owned();
    let mut only = None;
    let path = ctx.expand(&id);
    if !path.exists() {
        (only, id) = split_address(&id)?;
    } else {
        let base = path.file_name().unwrap_or_default().to_string_lossy();
        if let Some(rest) = base.strip_prefix("agent-") {
            id = rest.split('.').next().unwrap_or("").into();
        } else {
            let re =
                regex::Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")?;
            if let Some(m) = re.find(&base) {
                id = m.as_str().into();
            }
        }
    }
    if id.chars().count() < 6 {
        return Err(SelectionError::Invalid(
            "id prefix too short; give at least 6 characters".into(),
        )
        .into());
    }
    let mut rows = Vec::new();
    for a in adapters() {
        if only.is_some_and(|n| n != a.name()) {
            continue;
        }
        if a.homes(ctx).is_empty() {
            ctx.cover(
                a.name(),
                None,
                "resolve",
                "absent",
                Some("store not found".into()),
            );
        }
        match a.resolve(ctx, &id) {
            Ok(rs) => {
                ctx.remember(&rs);
                rows.extend(rs)
            }
            Err(e) => ctx.diagnostic("store_unreadable", Some(a.name()), None, e.to_string()),
        }
    }
    Ok(rows)
}
pub fn pick_one(ctx: &Context, id: &str, prefer_provider: bool) -> Result<Session> {
    let mut rows = resolve_any(ctx, id)?;
    if rows.is_empty() {
        return Err(SelectionError::NotFound(id.into()).into());
    }
    if prefer_provider {
        rows = merge_t3(rows);
    }
    if rows.len() > 1
        && let Some(i) = exact_pick(&rows, id, prefer_provider)
    {
        let mut row = rows.remove(i);
        // The rest are T3 threads that once ran this session under an
        // earlier provider; keep the link when there is just one.
        if let [t3] = rows.as_slice()
            && s(t3, "harness") == "t3"
            && s(&row, "harness") != "t3"
        {
            row["t3_thread"] = t3["id"].clone();
            row["t3_title"] = t3["title"].clone();
        }
        return Ok(row);
    }
    if rows.len() > 1 {
        return Err(SelectionError::Ambiguous(rows).into());
    }
    let row = rows.remove(0);
    if prefer_provider && s(&row, "harness") == "t3" && !s(&row, "provider_id").is_empty() {
        let mut p: Vec<_> = resolve_any(ctx, s(&row, "provider_id"))?
            .into_iter()
            .filter(|r| s(r, "harness") == s(&row, "provider"))
            .collect();
        if p.len() == 1 {
            let mut r = p.remove(0);
            r["t3_thread"] = row["id"].clone();
            r["t3_title"] = row["title"].clone();
            r["provider_instance"] = row["provider_instance"].clone();
            return Ok(r);
        }
    }
    Ok(row)
}
/// Chooses among several matches when the query names one of them: the T3
/// thread under `--t3`, otherwise the session whose own id is the full query,
/// or the one session left once T3 threads that matched only through a
/// provider they ran earlier are set aside (they are wrappers of it).
fn exact_pick(rows: &[Session], ident: &str, prefer_provider: bool) -> Option<usize> {
    let want = split_address(ident).ok()?.1.to_lowercase();
    let only = |keep: &dyn Fn(&Session) -> bool| {
        let hits: Vec<_> = (0..rows.len()).filter(|&i| keep(&rows[i])).collect();
        (hits.len() == 1).then(|| hits[0])
    };
    if !prefer_provider && let Some(i) = only(&|r| s(r, "harness") == "t3") {
        return Some(i);
    }
    let exact = only(&|r| {
        let id = s(r, "id").to_lowercase();
        id == want || bare_thread_id(&id) == want
    });
    if exact.is_some() || !prefer_provider {
        return exact;
    }
    let names_it = |r: &Session| {
        let id = s(r, "id").to_lowercase();
        s(r, "harness") != "t3"
            || id.starts_with(&want)
            || bare_thread_id(&id).starts_with(&want)
            || s(r, "provider_id").to_lowercase().starts_with(&want)
    };
    let named: Vec<_> = (0..rows.len()).filter(|&i| names_it(&rows[i])).collect();
    match named.as_slice() {
        [i] if s(&rows[*i], "harness") != "t3" => Some(*i),
        _ => None,
    }
}
pub fn scope_summary(ctx: &Context) -> String {
    adapters()
        .iter()
        .map(|a| {
            let hs = a
                .homes(ctx)
                .iter()
                .map(|p| ctx.tilde(p))
                .collect::<Vec<_>>();
            format!(
                "{}({})",
                a.name(),
                if hs.is_empty() {
                    "absent".into()
                } else {
                    hs.join(", ")
                }
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}
pub fn legacy_row(row: &Session) -> Session {
    let mut r = row.clone();
    if let Some(map) = r.as_object_mut() {
        // Internal sync-db watermarks from SQLite adapters must not leak into v1 JSON output.
        map.remove("source_version");
        map.remove("source_count");
    }
    // Claude and Codex adapters read the stamp from the full first message
    // (launch::WINDOW); other rows fall back to the first_prompt excerpt.
    if row.get("launch_surface").is_none() {
        for (key, value) in crate::launch::fields(s(row, "first_prompt")) {
            r[key] = value;
        }
    }
    for key in ["started", "updated"] {
        r[key] = if let Some(d) = parse_ts(&r[key]) {
            Value::String(crate::util::iso(d))
        } else {
            Value::Null
        };
    }
    r
}
/// Fields `ls --fields` and `--count-by` accept: the row's own keys plus
/// `address`. Naming a field outside this list is an error, so a typo cannot
/// read as an empty column.
pub const LS_FIELDS: &[&str] = &[
    "address",
    "harness",
    "home",
    "id",
    "kind",
    "parent",
    "cwd",
    "branch",
    "title",
    "first_prompt",
    "launch_surface",
    "launch_subject",
    "launch_launcher",
    "launch_parent",
    "started",
    "updated",
    "model",
    "path",
    "t3_thread",
    "t3_title",
    "provider",
    "provider_id",
    "provider_instance",
    "originator",
    "agent_type",
    "entrypoint",
    "nickname",
    "status",
    "archived",
    "copies",
];
/// The address Telepathica and fleet rows use for a session on this host:
/// `t3:<thread>@host` when a T3 thread holds it, else `harness:id@host`.
pub fn address(row: &Session) -> String {
    address_on(row, local_host())
}
fn address_on(row: &Session, host: &str) -> String {
    let base = if s(row, "t3_thread").is_empty() {
        format!("{}:{}", s(row, "harness"), s(row, "id"))
    } else {
        format!("t3:{}", s(row, "t3_thread"))
    };
    if host.is_empty() {
        base
    } else {
        format!("{base}@{host}")
    }
}
/// One `ls` field of a legacy row; `address` is derived.
pub fn ls_field(row: &Session, name: &str) -> Value {
    if name == "address" {
        Value::String(address(row))
    } else {
        row.get(name).cloned().unwrap_or(Value::Null)
    }
}
/// Launch filters share the finalized fields used by legacy output and usage.
pub fn launch_keep(row: &Session, surfaces: &[String], launchers: &[String]) -> bool {
    if surfaces.is_empty() && launchers.is_empty() {
        return true;
    }
    let row = legacy_row(row);
    (surfaces.is_empty()
        || surfaces.iter().any(|v| {
            if v == "none" {
                [
                    "launch_surface",
                    "launch_subject",
                    "launch_launcher",
                    "launch_parent",
                ]
                .iter()
                .all(|k| row[*k].is_null())
            } else {
                row["launch_surface"].as_str() == Some(v.as_str())
            }
        }))
        && (launchers.is_empty()
            || launchers
                .iter()
                .any(|v| row["launch_launcher"].as_str() == Some(v.as_str())))
}

/// `ls --grep` and `--t3`: a session matches when any term appears,
/// case-insensitively, in its ids, titles, first prompt, cwd or branch.
pub fn ls_keep(row: &Session, terms: &[String], t3_only: bool) -> bool {
    if t3_only && s(row, "t3_thread").is_empty() && s(row, "harness") != "t3" {
        return false;
    }
    terms.is_empty() || {
        let hay = [
            "id",
            "parent",
            "t3_thread",
            "title",
            "t3_title",
            "first_prompt",
            "cwd",
            "branch",
        ]
        .map(|k| s(row, k).to_lowercase())
        .join("\n");
        terms.iter().any(|t| hay.contains(&t.to_lowercase()))
    }
}
pub fn sorted_recent(rows: &mut [Session]) {
    rows.sort_by_cached_key(|r| {
        std::cmp::Reverse(parse_ts(&r["updated"]).or_else(|| parse_ts(&r["started"])))
    });
}
pub fn exclude_self(ctx: &Context, rows: &mut Vec<Session>) {
    rows.retain(|r| {
        ![s(r, "id"), s(r, "parent"), s(r, "provider_id")]
            .iter()
            .any(|id| ctx.self_ids.contains(*id))
    });
}
pub fn absolute_path(ctx: &Context, path: &std::path::Path) -> Result<std::path::PathBuf> {
    Ok(clean(&std::path::absolute(
        ctx.expand(&path.to_string_lossy()),
    )?))
}
pub fn ensure_output_path(ctx: &Context, path: &std::path::Path) -> Result<std::path::PathBuf> {
    let path = ctx.expand(&path.to_string_lossy());
    let normalized = clean(&std::path::absolute(path)?);
    let physical = physical_path(&normalized);
    let mut protected = Vec::new();
    for a in adapters() {
        protected.extend(a.homes(ctx));
    }
    for parts in [
        vec![".hermes"],
        vec![".cursor"],
        vec![".gemini"],
        vec![".grok"],
        vec![".codex"],
        vec![".claude"],
        vec![".local", "share", "opencode"],
        vec!["Library", "Application Support", "Cursor"],
        vec!["Library", "Application Support", "Claude"],
    ] {
        let mut root = ctx.home.clone();
        for part in parts {
            root.push(part);
        }
        protected.push(root);
    }
    if let Ok(entries) = std::fs::read_dir(&ctx.home) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".claude") || name.starts_with(".codex") {
                protected.push(entry.path());
            }
        }
    }
    for key in ["CLAUDE_CONFIG_DIR", "CODEX_HOME"] {
        if let Some(p) = std::env::var_os(key).filter(|p| !p.is_empty()) {
            protected.push(ctx.expand(&p.to_string_lossy()));
        }
    }
    for source in ctx.protected_sources.borrow().iter() {
        protected.push(source.clone());
        if let Some(parent) = source.parent() {
            protected.push(parent.to_path_buf());
        }
    }
    // T3 keeps its git worktrees and per-task scratch folders beside its
    // store; those are ordinary task files, not session data. Only this
    // blanket ~/.t3 guard yields to them: a store configured or read inside
    // ~/.t3 stays protected above.
    let t3_root = physical_path(&clean(&ctx.home.join(".t3")));
    let in_t3_workspace = ["worktrees", "scratch"]
        .iter()
        .any(|dir| physical.starts_with(t3_root.join(dir)));
    if (physical.starts_with(&t3_root) && !in_t3_workspace)
        || protected
            .iter()
            .any(|p| physical.starts_with(physical_path(&clean(p))))
    {
        bail!(
            "refusing to write inside a session store: {}",
            normalized.display()
        );
    }
    Ok(normalized)
}
/// One atomic file write for the crate: create the parent directory, write `bytes`
/// to a `{name_prefix}.{pid}.{seq}.tmp` sibling, sync, rename over `destination`,
/// and remove the temp on failure. traces_db::open_writer keeps its own
/// create-new-only store creation: a store must never replace an existing one.
pub fn atomic_write(destination: &std::path::Path, bytes: &[u8], name_prefix: &str) -> Result<()> {
    atomic_write_mode(destination, bytes, name_prefix, false)
}

pub fn atomic_write_private(
    destination: &std::path::Path,
    bytes: &[u8],
    name_prefix: &str,
) -> Result<()> {
    atomic_write_mode(destination, bytes, name_prefix, true)
}

fn atomic_write_mode(
    destination: &std::path::Path,
    bytes: &[u8],
    name_prefix: &str,
    private: bool,
) -> Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = destination
        .parent()
        .ok_or_else(|| anyhow::anyhow!("output has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let (temp, mut file) = loop {
        let candidate = parent.join(format!(
            "{name_prefix}.{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    };
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, destination)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}
pub fn write_artifacts(ctx: &Context, artifacts: &[(std::path::PathBuf, String)]) -> Result<()> {
    for (path, content) in artifacts {
        let destination = ensure_output_path(ctx, path)?;
        let text = if cfg!(windows) {
            content.replace("\n", "\r\n")
        } else {
            content.clone()
        };
        atomic_write(&destination, text.as_bytes(), ".agent-traces")?;
    }
    Ok(())
}
fn physical_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut ancestor = path;
    let mut suffix = Vec::new();
    while !ancestor.exists() {
        if let Some(name) = ancestor.file_name() {
            suffix.push(name.to_os_string());
        }
        match ancestor.parent() {
            Some(p) => ancestor = p,
            None => break,
        }
    }
    let mut out = std::fs::canonicalize(ancestor).unwrap_or_else(|_| ancestor.to_path_buf());
    for s in suffix.into_iter().rev() {
        out.push(s);
    }
    out
}
fn clean(path: &std::path::Path) -> std::path::PathBuf {
    let mut p = std::path::PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                p.pop();
            }
            _ => p.push(c),
        }
    }
    p
}

#[cfg(test)]
mod safety_tests {
    use super::*;
    #[test]
    fn protects_unsupported_and_external_sources() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().join("home");
        std::fs::create_dir_all(&ctx.home).unwrap();
        let hermes = ctx.home.join(".hermes").join("state.db");
        assert!(ensure_output_path(&ctx, &hermes).is_err());
        let external = temp.path().join("external").join("rollout.jsonl");
        std::fs::create_dir_all(external.parent().unwrap()).unwrap();
        std::fs::write(&external, "unchanged").unwrap();
        ctx.protect_source(&external);
        assert!(write_artifacts(&ctx, &[(external.clone(), "destructive".into())]).is_err());
        assert_eq!(std::fs::read_to_string(external).unwrap(), "unchanged");
    }
    #[test]
    fn atomic_write_replaces_destination_and_leaves_no_temp() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("out").join("data.json");
        atomic_write(&destination, b"first", "claude-meta-rust-v3").unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"first");
        atomic_write(&destination, b"second", "claude-meta-rust-v3").unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"second");
        let siblings: Vec<String> = std::fs::read_dir(destination.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(siblings, vec!["data.json".to_string()]);
    }
    #[test]
    fn atomic_write_failure_removes_its_temp() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("out");
        let destination = parent.join("occupied");
        std::fs::create_dir_all(&destination).unwrap();
        assert!(atomic_write(&destination, b"bytes", "claude-meta-rust-v3").is_err());
        let siblings: Vec<String> = std::fs::read_dir(&parent)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(siblings, vec!["occupied".to_string()]);
    }
    #[test]
    fn t3_worktrees_are_writable_but_its_store_is_not() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().join("home");
        let tree = ctx.home.join(".t3").join("worktrees").join("repo");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(ctx.home.join(".t3").join("userdata")).unwrap();
        assert!(ensure_output_path(&ctx, &tree.join("notes.md")).is_ok());
        let store = ctx.home.join(".t3").join("userdata").join("notes.md");
        assert!(ensure_output_path(&ctx, &store).is_err());
        assert!(ensure_output_path(&ctx, &ctx.home.join(".t3").join("notes.md")).is_err());
    }
    #[test]
    fn t3_scratch_is_writable_but_its_store_is_not() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().join("home");
        let scratch = ctx.home.join(".t3").join("scratch").join("2026-10-24-task");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::create_dir_all(ctx.home.join(".t3").join("userdata")).unwrap();
        std::fs::write(
            ctx.home.join(".t3").join("userdata").join("state.sqlite"),
            b"",
        )
        .unwrap();
        let artifact = scratch.join("evidence").join("rendered-trace.md");
        assert!(ensure_output_path(&ctx, &artifact).is_ok());
        let store = ctx.home.join(".t3").join("userdata").join("notes.md");
        assert!(ensure_output_path(&ctx, &store).is_err());
        // A scratch-looking name elsewhere under .t3 is still refused.
        let lookalike = ctx.home.join(".t3").join("scratchpad").join("notes.md");
        assert!(ensure_output_path(&ctx, &lookalike).is_err());
        // A store read from inside ~/.t3 keeps its parent protected.
        let source = ctx.home.join(".t3").join("rollout.jsonl");
        ctx.protect_source(&source);
        assert!(ensure_output_path(&ctx, &artifact).is_err());
        let tree = ctx.home.join(".t3").join("worktrees").join("notes.md");
        assert!(ensure_output_path(&ctx, &tree).is_err());
    }
    #[test]
    fn ls_keep_matches_any_term_and_t3_membership() {
        let linked = serde_json::json!({"harness": "claude", "id": "a1", "cwd": "/w/acme-meta",
            "title": "Fix ledger", "t3_thread": "mcp:71426afb", "t3_title": "Ledger"});
        let bare = serde_json::json!({"harness": "codex", "id": "b2", "cwd": "/w/harbor",
            "branch": "authz/waits", "title": "Waits", "first_prompt": "count permission waits"});
        let t3 = serde_json::json!({"harness": "t3", "id": "mcp:9", "title": "thread"});
        let terms = |ts: &[&str]| ts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        assert!(ls_keep(&linked, &terms(&["acme"]), false));
        assert!(ls_keep(&linked, &terms(&["71426AFB"]), false));
        assert!(ls_keep(&bare, &terms(&["nomatch", "AUTHZ"]), false));
        assert!(ls_keep(&bare, &terms(&["permission waits"]), false));
        assert!(!ls_keep(&bare, &terms(&["ledger"]), false));
        assert!(ls_keep(&linked, &[], true));
        assert!(ls_keep(&t3, &[], true));
        assert!(!ls_keep(&bare, &[], true));
        assert!(!ls_keep(&bare, &terms(&["waits"]), true));
    }
    #[test]
    fn addresses_name_a_harness_and_check_the_host() {
        let (only, id) =
            split_address_on("claude:f91f78af@Local-Example.local", "local-example").unwrap();
        assert_eq!((only, id.as_str()), (Some("claude"), "f91f78af"));
        let (only, id) = split_address_on("t3:mcp:301cb290", "local-example").unwrap();
        assert_eq!((only, id.as_str()), (Some("t3"), "mcp:301cb290"));
        let (only, id) = split_address_on("mcp:301cb290", "local-example").unwrap();
        assert_eq!((only, id.as_str()), (None, "mcp:301cb290"));
        let err = split_address_on("t3:7b0f5ce8@remote-example", "local-example").unwrap_err();
        assert!(
            err.to_string()
                .contains("run `agent-traces show t3:7b0f5ce8` on remote-example")
        );
        let row = serde_json::json!({"harness": "claude", "id": "f91f78af", "t3_thread": ""});
        assert_eq!(
            address_on(&row, "local-example"),
            "claude:f91f78af@local-example"
        );
        let row =
            serde_json::json!({"harness": "codex", "id": "019a", "t3_thread": "mcp:301cb290"});
        assert_eq!(
            address_on(&row, "other-example"),
            "t3:mcp:301cb290@other-example"
        );
        assert_eq!(address_on(&row, ""), "t3:mcp:301cb290");
        let (only, id) =
            split_address_on(&address_on(&row, "other-example"), "other-example").unwrap();
        assert_eq!((only, id.as_str()), (Some("t3"), "mcp:301cb290"));
        assert_eq!(bare_thread_id("thread:abc"), "abc");
        assert_eq!(bare_thread_id("f91f78af-f067"), "f91f78af-f067");
    }
    #[test]
    fn an_address_reads_back_to_its_harness_and_id() {
        for (harness, id) in [("claude", "f91f78af-f067"), ("t3", "mcp:301cb290")] {
            let row = serde_json::json!({"harness": harness, "id": id});
            let addr = address_on(&row, "local-example");
            assert_eq!(addr, format!("{harness}:{id}@local-example"));
            let (only, back) = split_address_on(&addr, "local-example").unwrap();
            assert_eq!((only, back.as_str()), (Some(harness), id));
        }
        let row = serde_json::json!({"harness": "codex", "id": "019a"});
        assert_eq!(address_on(&row, ""), "codex:019a");
    }
    #[test]
    fn a_full_id_picks_its_own_session_over_a_t3_thread_that_once_ran_it() {
        let id = "f91f78af-f067-475f-b5a9-5ce9db542cea";
        let rows = vec![
            serde_json::json!({"harness":"claude","id":id}),
            serde_json::json!({"harness":"t3","id":"mcp:301cb290","provider":"codex","provider_id":"01a145f9"}),
        ];
        assert_eq!(exact_pick(&rows, id, true), Some(0));
        assert_eq!(exact_pick(&rows, &format!("claude:{id}"), true), Some(0));
        assert_eq!(exact_pick(&rows, id, false), Some(1));
        assert_eq!(exact_pick(&rows, "f91f78af", true), Some(0));
        assert_eq!(exact_pick(&rows, "f91f78af", false), Some(1));
        let own = vec![
            serde_json::json!({"harness":"claude","id":"abc123-1"}),
            serde_json::json!({"harness":"t3","id":"abc123-2"}),
        ];
        assert_eq!(exact_pick(&own, "abc123", true), None);
        let twins = vec![
            serde_json::json!({"harness":"claude","id":id}),
            serde_json::json!({"harness":"codex","id":id}),
        ];
        assert_eq!(exact_pick(&twins, id, true), None);
    }
    #[test]
    fn artifact_replace_preserves_prior_target_on_rename_failure() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().join("home");
        std::fs::create_dir_all(&ctx.home).unwrap();
        let target = temp.path().join("output.json");
        std::fs::write(&target, "old").unwrap();
        write_artifacts(&ctx, &[(target.clone(), "new".into())]).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        let dir = temp.path().join("existing-directory");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("keep"), "original").unwrap();
        assert!(write_artifacts(&ctx, &[(dir.clone(), "replace".into())]).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("keep")).unwrap(),
            "original"
        );
        assert!(!std::fs::read_dir(temp.path()).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".agent-traces-")
        }));
    }
}
#[cfg(test)]
mod merge_t3_tests {
    use super::*;
    use serde_json::json;
    fn t3(id: &str, provider: &str, provider_id: &str) -> Session {
        json!({"harness":"t3","id":id,"title":id,"provider":provider,
            "provider_id":provider_id,"provider_instance":format!("inst-{id}")})
    }
    #[test]
    fn the_last_matching_row_takes_the_t3_thread() {
        let rows = vec![
            json!({"harness":"claude","id":"a","home":"first"}),
            json!({"harness":"claude","id":"a","home":"second"}),
            json!({"harness":"codex","id":"a","home":"other"}),
            t3("thread-1", "claude", "a"),
        ];
        let out = merge_t3(rows);
        assert_eq!(out.len(), 3);
        assert!(out[0].get("t3_thread").is_none());
        assert_eq!(out[1]["t3_thread"], "thread-1");
        assert_eq!(out[1]["t3_title"], "thread-1");
        assert_eq!(out[1]["provider_instance"], "inst-thread-1");
        assert!(out[2].get("t3_thread").is_none());
    }
    #[test]
    fn unmatched_t3_rows_stay_whole_and_in_order() {
        let rows = vec![
            t3("x", "claude", "nope"),
            json!({"harness":"claude","id":"a"}),
            t3("y", "codex", "a"),
        ];
        let out = merge_t3(rows);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["id"], "a");
        assert!(out[0].get("t3_thread").is_none());
        assert_eq!(out[1]["id"], "x");
        assert_eq!(out[2]["id"], "y");
    }
    #[test]
    fn a_kept_t3_row_is_a_candidate_for_a_later_t3_row() {
        // Unmatched rows join `others`; a later row naming provider "t3" binds
        // to the last of them, not the first.
        let rows = vec![
            t3("u1", "claude", "none"),
            t3("u2", "claude", "none2"),
            t3("late", "t3", "u1"),
        ];
        let mut dup = rows.clone();
        dup.insert(1, t3("u1", "claude", "none3"));
        let out = merge_t3(rows);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["t3_thread"], "late");
        let out = merge_t3(dup);
        assert_eq!(out.len(), 3);
        assert!(out[0].get("t3_thread").is_none());
        assert_eq!(out[1]["t3_thread"], "late");
    }
    #[test]
    fn the_most_recently_active_thread_keeps_a_shared_provider_link() {
        let dated = |id: &str, updated: Value| {
            let mut r = t3(id, "claude", "a");
            r["updated"] = updated;
            r
        };
        for order in [["new", "old"], ["old", "new"]] {
            let mut rows = vec![json!({"harness":"claude","id":"a"})];
            for id in order {
                let when = if id == "new" {
                    "2026-11-09T00:00:00Z"
                } else {
                    "2026-11-01T00:00:00Z"
                };
                rows.push(dated(id, json!(when)));
            }
            rows.push(dated("undated", Value::Null));
            let out = merge_t3(rows);
            assert_eq!(out.len(), 1, "{order:?}");
            assert_eq!(out[0]["t3_thread"], "new", "{order:?}");
        }
    }
    #[test]
    fn legacy_row_strips_internal_sync_watermarks() {
        let row = json!({
            "harness": "opencode",
            "id": "ses_1",
            "started": "2026-09-25T10:00:00Z",
            "updated": "2026-09-25T10:00:02Z",
            "source_version": [1790330402172i64, null, null],
            "source_count": 4,
        });
        let out = legacy_row(&row);
        assert!(out.get("source_version").is_none());
        assert!(out.get("source_count").is_none());
        assert_eq!(out["id"], "ses_1");
    }

    #[test]
    fn atomic_write_skips_preexisting_temp_sibling_without_deleting_it() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = ".collision-test";
        let pid = std::process::id();
        let existing = dir.path().join(format!("{prefix}.{pid}.0.tmp"));
        std::fs::write(&existing, b"keep-me").unwrap();
        for seq in 0..8 {
            let sibling = dir.path().join(format!("{prefix}.{pid}.{seq}.tmp"));
            if !sibling.exists() {
                std::fs::write(&sibling, b"keep-me").unwrap();
            }
        }
        let target = dir.path().join("out.json");
        atomic_write(&target, b"fresh-payload", prefix).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"fresh-payload");
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");
    }
}
