use crate::{
    adapters::StoreAdapter,
    context::{CodexScan, Context},
    model::{Event, Session},
    storage::{jsonl, sqlite as db},
    util::{
        TOOL_PREVIEW_CHARS, first_prompt, one_line, opt_s, parse_ts, python_json, s, truth,
        value_text,
    },
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};
pub struct Codex;
fn quiet_dirs(path: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}
fn children(scan: &mut CodexScan, root: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                scan.unlisted.insert(root.to_path_buf());
            }
            return out;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(prefix) {
            continue;
        }
        let path = root.join(entry.file_name());
        let kind = entry.file_type().ok();
        let is_dir = kind.as_ref().is_some_and(|kind| kind.is_dir());
        let is_symlink = kind.as_ref().is_some_and(|kind| kind.is_symlink());
        let is_file = kind.as_ref().is_some_and(|kind| kind.is_file());
        if is_dir {
            out.push(path);
        } else if is_symlink || !is_file {
            match std::fs::metadata(&path) {
                Ok(meta) => {
                    if meta.is_dir() {
                        out.push(path);
                    }
                }
                Err(error) => {
                    let not_found = error.kind() == std::io::ErrorKind::NotFound;
                    if is_symlink || !not_found {
                        scan.blocked.insert(path.clone());
                    }
                    if !prefix.is_empty() && !not_found {
                        scan.unlisted.insert(path.clone());
                    }
                }
            }
        }
    }
    out
}
fn codex_places(ctx: &Context) -> CodexScan {
    let mut scan = CodexScan::default();
    let mut candidates = Vec::new();
    #[cfg(test)]
    let codex_home = match &ctx.codex_home {
        Some(value) => value.clone(),
        None => std::env::var_os("CODEX_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
    };
    #[cfg(not(test))]
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let Some(h) = codex_home {
        candidates.push(h);
    }
    candidates.push(ctx.home.join(".codex"));
    let roots = children(&mut scan, &ctx.home, ".codex");
    for root in &roots {
        candidates.push(root.clone());
    }
    for root in &roots {
        candidates.extend(children(&mut scan, root, ""));
    }
    let settings = ctx.t3_settings();
    if let Some(instances) = settings["providerInstances"].as_object() {
        for v in instances.values() {
            if s(v, "driver") == "codex" {
                let home = s(&v["config"], "homePath").trim();
                if !home.is_empty() {
                    candidates.push(ctx.expand(home));
                }
            }
        }
    }
    let mut seen = HashSet::new();
    for p in candidates {
        let index = p.join("state_5.sqlite");
        let indexed = if ctx.normalized_sync.get() {
            match std::fs::symlink_metadata(&index) {
                Ok(_) => true,
                Err(error) => {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        scan.blocked.insert(p.clone());
                    }
                    false
                }
            }
        } else {
            index.exists()
        };
        let key = if indexed {
            index
        } else {
            let sessions = p.join("sessions");
            if !quiet_dirs(&sessions).iter().any(|dir| {
                let n = dir.file_name().unwrap_or_default().to_string_lossy();
                n.len() == 4 && n.starts_with("20") && n.chars().all(|c| c.is_ascii_digit())
            }) {
                continue;
            }
            sessions
        };
        let resolved = std::fs::canonicalize(&key)
            .unwrap_or(key)
            .to_string_lossy()
            .into_owned();
        let resolved = if cfg!(windows) {
            resolved.to_lowercase()
        } else {
            resolved
        };
        if seen.insert(resolved) {
            scan.homes.push(p);
        }
    }
    scan
}
/// Two Codex homes can index the same thread and transcript (a copied or
/// migrated state_5.sqlite). Keeps one row per id and transcript, preferring
/// the home that holds the file; different transcripts under one id stay.
fn canonical_parent_cached(cache: &mut HashMap<PathBuf, PathBuf>, path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => {
            let canon_dir = cache.entry(dir.to_path_buf()).or_insert_with(|| {
                std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
            });
            canon_dir.join(name)
        }
        _ => path.to_path_buf(),
    }
}

fn canonical_path_cached(cache: &mut HashMap<PathBuf, PathBuf>, path: &Path) -> PathBuf {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    }
    canonical_parent_cached(cache, path)
}

fn one_row_per_transcript(ctx: &Context, rows: Vec<Session>) -> Vec<Session> {
    let mut dir_cache: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut norm_path = |raw: &str| {
        let p = ctx.expand(raw);
        let p = canonical_path_cached(&mut dir_cache, &p)
            .to_string_lossy()
            .into_owned();
        if cfg!(windows) { p.to_lowercase() } else { p }
    };
    let norm_home = |raw: &str| {
        let p = ctx.expand(raw);
        let p = std::fs::canonicalize(&p)
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned();
        if cfg!(windows) { p.to_lowercase() } else { p }
    };
    let mut home_norm: HashMap<String, String> = HashMap::new();
    let mut out: Vec<Session> = Vec::new();
    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    for row in rows {
        let raw_path = s(&row, "path");
        let key_path = if raw_path.is_empty() {
            String::new()
        } else {
            norm_path(raw_path)
        };
        let k = (s(&row, "id").to_owned(), key_path);
        if k.1.is_empty() {
            out.push(row);
            continue;
        }
        let row_home = s(&row, "home").to_owned();
        let nh = home_norm
            .entry(row_home.clone())
            .or_insert_with(|| norm_home(&row_home))
            .clone();
        let row_owns = Path::new(&k.1).starts_with(&nh);
        match seen.get(&k) {
            Some(&i) => {
                let prev_home = s(&out[i], "home").to_owned();
                let pnh = home_norm
                    .entry(prev_home.clone())
                    .or_insert_with(|| norm_home(&prev_home))
                    .clone();
                if !Path::new(&k.1).starts_with(&pnh) && row_owns {
                    out[i] = row;
                }
            }
            None => {
                seen.insert(k, out.len());
                out.push(row);
            }
        }
    }
    out
}
impl Codex {
    fn index_rows(
        &self,
        ctx: &Context,
        home: &Path,
        filter: &str,
        args: &[Value],
    ) -> Option<Vec<Session>> {
        let path = home.join("state_5.sqlite");
        if ctx.normalized_sync.get() {
            if let Err(error) = std::fs::symlink_metadata(&path)
                && error.kind() == std::io::ErrorKind::NotFound
            {
                return Some(vec![]);
            }
        } else if !path.exists() {
            return Some(vec![]);
        }
        let con = db::open(ctx, "codex", &path).ok()?;
        let result = (|| -> Result<Vec<Session>> {
            let rows = db::query(&con, &format!("select * from threads {filter}"), args)?;
            let mut parents = HashMap::new();
            if db::table_exists(&con, "thread_spawn_edges")? {
                for r in db::query(
                    &con,
                    "select parent_thread_id,child_thread_id from thread_spawn_edges",
                    &[],
                )? {
                    parents.insert(
                        s(&r, "child_thread_id").to_owned(),
                        r["parent_thread_id"].clone(),
                    );
                }
            }
            Ok(rows.iter().map(|r| {
                let parent=parents.get(s(r,"id")).cloned().unwrap_or(Value::Null);let src=s(r,"source");let sub=truth(&parent)||(!r["thread_source"].is_null()&&!matches!(s(r,"thread_source"),""|"user"))||src.contains("subagent");
                let mut name=r["name"].clone();if !truth(&name)&&sub&&truth(&r["agent_nickname"]) {name=json!(format!("{} ({})",s(r,"agent_nickname"),if s(r,"agent_role").is_empty(){"subagent"}else{s(r,"agent_role")}));}
                json!({"harness":"codex","home":ctx.tilde(home),"id":r["id"],"parent":parent,"kind":if sub{"subagent"}else if src=="exec"{"worker"}else{"main"},"cwd":r["cwd"],"branch":r["git_branch"],"title":if truth(&name){name}else{Value::Null},"first_prompt":if r.get("first_user_message").is_some(){json!(first_prompt(s(r,"first_user_message")))}else{Value::Null},"started":db::stamp(&r["created_at"]),"updated":db::stamp(&r["updated_at"]),"model":r["model"],"path":r["rollout_path"],"archived":truth(&r["archived"]),"originator":r["originator"],"nickname":r["agent_nickname"]})
            }).zip(rows.iter()).map(|(mut row,r):(Value,_)|{for (key,value) in crate::launch::fields(s(r,"first_user_message")){row[key]=value;}row}).collect())
        })();
        match result {
            Ok(r) => {
                ctx.cover("codex", Some(&path), "sessions", "read", None);
                Some(r)
            }
            Err(e) => {
                db::report(ctx, "codex", &path, &e);
                None
            }
        }
    }
    fn rows(
        &self,
        ctx: &Context,
        home: &Path,
        filter: &str,
        args: &[Value],
    ) -> Result<Vec<Session>> {
        Ok(self.index_rows(ctx, home, filter, args).unwrap_or_default())
    }
    fn from_rollout(ctx: &Context, home: &Path, path: &Path) -> Session {
        let rec = jsonl::records(ctx, path, 0, None)
            .next()
            .map(|(_, v)| v)
            .unwrap_or(Value::Null);
        let meta = if s(&rec, "type") == "session_meta" {
            rec["payload"].clone()
        } else {
            Value::Null
        };
        let filename = path.file_name().unwrap_or_default().to_string_lossy();
        let stem = filename.strip_suffix(".zst").unwrap_or(&filename);
        let fallback = stem
            .chars()
            .rev()
            .skip(6)
            .take(35)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        let updated = crate::adapters::claude::mtime(path)
            .map(|t| json!(crate::util::iso(t)))
            .unwrap_or(Value::Null);
        // Persona subagents name the parent at the top; spawned threads only
        // under `source.subagent.thread_spawn` (as `children` reads them).
        let parent = if truth(&meta["parent_thread_id"]) {
            meta["parent_thread_id"].clone()
        } else {
            meta["source"]["subagent"]["thread_spawn"]["parent_thread_id"].clone()
        };
        json!({"harness":"codex","home":ctx.tilde(home),"id":if truth(&meta["id"]){meta["id"].clone()}else{json!(fallback)},"parent":parent,"kind":"unindexed","cwd":meta["cwd"],"title":null,"first_prompt":null,"started":meta["timestamp"],"updated":updated,"model":null,"path":path.to_string_lossy(),"originator":meta["originator"]})
    }
    /// Every rollout under a home's `sessions/` (by day) and
    /// `archived_sessions/`, one file per transcript: a `.jsonl.zst` only
    /// when no plain `.jsonl` sits beside it, as the reader prefers the plain
    /// file.
    fn rollout_files(home: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for (root, depth) in [
            (home.join("sessions"), 4),
            (home.join("archived_sessions"), 1),
        ] {
            for entry in walkdir::WalkDir::new(root)
                .min_depth(depth)
                .max_depth(depth)
                .follow_links(true)
                .into_iter()
                .filter_map(std::result::Result::ok)
            {
                let name = entry.file_name().to_string_lossy();
                let plain = name.ends_with(".jsonl");
                if entry.file_type().is_file()
                    && name.starts_with("rollout-")
                    && (plain
                        || name.ends_with(".jsonl.zst")
                            && !entry.path().with_extension("").is_file())
                {
                    out.push(entry.into_path());
                }
            }
        }
        out
    }
    #[cfg(test)]
    fn transcript(ctx: &Context, raw: &Path) -> String {
        Self::transcript_cached(ctx, raw, &mut HashMap::new())
    }
    fn transcript_cached(
        ctx: &Context,
        raw: &Path,
        dir_cache: &mut HashMap<PathBuf, PathBuf>,
    ) -> String {
        let p = ctx.expand(&raw.to_string_lossy());
        let p = match p.to_string_lossy().strip_suffix(".zst") {
            Some(plain) => PathBuf::from(plain),
            None => p,
        };
        let p = std::path::absolute(&p).unwrap_or(p);
        let p = canonical_parent_cached(dir_cache, &p)
            .to_string_lossy()
            .into_owned();
        if cfg!(windows) { p.to_lowercase() } else { p }
    }
    fn indexed(
        ctx: &Context,
        homes: &[PathBuf],
        dir_cache: &mut HashMap<PathBuf, PathBuf>,
    ) -> (HashSet<String>, HashSet<String>) {
        let (mut paths, mut stale) = (HashSet::new(), HashSet::new());
        for home in homes {
            let index = home.join("state_5.sqlite");
            if !index.exists() {
                continue;
            }
            let Ok(con) = db::open(ctx, "codex", &index) else {
                continue;
            };
            match db::query(&con, "select id,rollout_path from threads", &[]) {
                Ok(rows) => {
                    for r in rows {
                        let path = ctx.expand(s(&r, "rollout_path"));
                        if !jsonl::exists(&path) {
                            stale.insert(s(&r, "id").to_owned());
                        }
                        paths.insert(Self::transcript_cached(ctx, &path, dir_cache));
                    }
                }
                Err(error) => db::report(ctx, "codex", &index, &error),
            }
        }
        (paths, stale)
    }
    /// A home's rollout files named for one session id, from a listing made once per process.
    fn rollouts_of(ctx: &Context, home: &Path, id: &str) -> Vec<PathBuf> {
        let mut cache = ctx.codex_rollouts.borrow_mut();
        let by_id = cache.entry(home.to_path_buf()).or_insert_with(|| {
            let mut by_id: HashMap<String, Vec<PathBuf>> = HashMap::new();
            for path in Self::rollout_files(home) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if let Some(id) = name.get(28..64) {
                    by_id.entry(id.to_owned()).or_default().push(path);
                }
            }
            by_id
        });
        by_id.get(id).cloned().unwrap_or_default()
    }
    /// The rows of one Codex session plus every rollout of its id in `homes`:
    /// a T3 restart continues a session in a new rollout and the index names
    /// only the newest, and archived or compressed copies sit beside it.
    pub fn session_rollouts(ctx: &Context, homes: &[PathBuf], rows: Vec<Session>) -> Vec<Session> {
        let Some(id) = rows.first().map(|r| s(r, "id").to_owned()) else {
            return rows;
        };
        let mut out = rows;
        for home in homes {
            for path in Self::rollouts_of(ctx, home, &id) {
                let row = Self::from_rollout(ctx, home, &path);
                if s(&row, "id") == id {
                    out.push(row);
                }
            }
        }
        one_row_per_transcript(ctx, out)
    }
    fn unindexed(
        ctx: &Context,
        home: &Path,
        since: Option<DateTime<Utc>>,
        (paths, stale): &(HashSet<String>, HashSet<String>),
        dir_cache: &mut HashMap<PathBuf, PathBuf>,
    ) -> Vec<Session> {
        Self::rollout_files(home)
            .into_iter()
            .filter(|p| {
                since.is_none_or(|t| crate::adapters::claude::mtime(p).is_none_or(|m| m >= t))
            })
            .filter(|p| !paths.contains(&Self::transcript_cached(ctx, p, dir_cache)))
            .map(|p| Self::from_rollout(ctx, home, &p))
            .filter(|r| !stale.contains(s(r, "id")))
            .collect()
    }
}
impl StoreAdapter for Codex {
    fn name(&self) -> &'static str {
        "codex"
    }
    fn display_name(&self) -> &'static str {
        "Codex"
    }
    fn indexed(&self) -> bool {
        true
    }
    fn jsonl_located(&self) -> bool {
        true
    }
    fn homes(&self, ctx: &Context) -> Vec<PathBuf> {
        codex_places(ctx).homes
    }
    fn sessions(
        &self,
        ctx: &Context,
        since: Option<DateTime<Utc>>,
        subagents: bool,
    ) -> Result<Vec<Session>> {
        let mut out = Vec::new();
        let places = codex_places(ctx);
        let homes = places.homes.clone();
        if ctx.normalized_sync.get() {
            *ctx.codex_scan.borrow_mut() = places;
        }
        let mut dir_cache: HashMap<PathBuf, PathBuf> = HashMap::new();
        let indexed = if let Some(t) = since {
            let indexed = Self::indexed(ctx, &homes, &mut dir_cache);
            for home in &homes {
                match self.index_rows(ctx, home, "where updated_at >= ?", &[json!(t.timestamp())]) {
                    Some(rows) => out.extend(rows),
                    None => {
                        if ctx.normalized_sync.get() {
                            ctx.codex_scan.borrow_mut().held.insert(home.clone());
                        }
                    }
                }
            }
            indexed
        } else {
            let (mut paths, mut stale) = (HashSet::new(), HashSet::new());
            for home in &homes {
                let Some(rows) = self.index_rows(ctx, home, "", &[]) else {
                    if ctx.normalized_sync.get() {
                        ctx.codex_scan.borrow_mut().held.insert(home.clone());
                    }
                    continue;
                };
                for r in &rows {
                    let raw = s(r, "path");
                    if !raw.is_empty() {
                        let path = ctx.expand(raw);
                        if !jsonl::exists(&path) {
                            stale.insert(s(r, "id").to_owned());
                        }
                        paths.insert(Self::transcript_cached(ctx, &path, &mut dir_cache));
                    }
                }
                out.extend(rows);
            }
            (paths, stale)
        };
        let held = ctx.codex_scan.borrow().held.clone();
        for home in &homes {
            if held.contains(home) {
                continue;
            }
            out.extend(Self::unindexed(ctx, home, since, &indexed, &mut dir_cache));
        }
        if !subagents {
            out.retain(|r| {
                s(r, "kind") != "subagent" && !(s(r, "kind") == "unindexed" && truth(&r["parent"]))
            });
        }
        Ok(one_row_per_transcript(ctx, out))
    }
    fn resolve(&self, ctx: &Context, id: &str) -> Result<Vec<Session>> {
        let mut out = Vec::new();
        for home in self.homes(ctx) {
            let mut rows = self.rows(ctx, &home, "where id like ?", &[json!(format!("{id}%"))])?;
            if rows.is_empty() {
                for path in Self::rollout_files(&home) {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    if name[8..].contains(id) {
                        rows.push(Self::from_rollout(ctx, &home, &path));
                    }
                }
            }
            out.extend(rows);
        }
        Ok(one_row_per_transcript(ctx, out))
    }
    fn events<'a>(
        &self,
        ctx: &'a Context,
        row: &'a Session,
        needles: Option<&[String]>,
    ) -> Result<Box<dyn Iterator<Item = Event> + 'a>> {
        let path = Path::new(s(row, "path"));
        Ok(Box::new(
            jsonl::records(ctx, path, 0, needles).filter_map(|(_, rec)| codex_event(&rec)),
        ))
    }
    fn prompt_events(&self, ctx: &Context, row: &Session) -> Result<Vec<Event>> {
        let mut headless = false;
        let mut events = vec![];
        for (_, record) in jsonl::records(ctx, Path::new(s(row, "path")), 0, None) {
            if s(&record, "type") == "session_meta" {
                headless |= s(&record["payload"], "source") == "exec";
            }
            if let Some(event) = codex_event(&record) {
                events.push(event);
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
    fn children(&self, ctx: &Context, row: &Session) -> Result<Vec<Session>> {
        let home = ctx.expand(s(row, "home"));
        let all = self.rows(ctx, &home, "", &[])?;
        let mut kids: HashMap<String, Session> = all
            .into_iter()
            .filter(|r| r["parent"] == row["id"])
            .map(|r| (s(&r, "id").into(), r))
            .collect();
        let start = parse_ts(&row["started"])
            .map(|t| t.timestamp())
            .unwrap_or(0);
        for mut r in self.rows(ctx, &home, "where created_at >= ?", &[json!(start)])? {
            if kids.contains_key(s(&r, "id"))
                || r["id"] == row["id"]
                || !jsonl::exists(Path::new(s(&r, "path")))
            {
                continue;
            }
            if let Some((_, rec)) = jsonl::records(ctx, Path::new(s(&r, "path")), 0, None).next()
                && s(&rec, "type") == "session_meta"
            {
                let p = &rec["payload"];
                if p["parent_thread_id"] == row["id"]
                    || p["source"]["subagent"]["thread_spawn"]["parent_thread_id"] == row["id"]
                {
                    r["kind"] = json!("subagent");
                    r["parent"] = row["id"].clone();
                    kids.insert(s(&r, "id").into(), r.clone());
                }
            }
        }
        let mut out = kids.into_values().collect::<Vec<_>>();
        out.sort_by(|a, b| s(a, "started").cmp(s(b, "started")));
        Ok(out)
    }
    fn where_info(&self, ctx: &Context) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for home in self.homes(ctx) {
            let path = home.join("state_5.sqlite");
            let counts = db::read(
                ctx,
                "codex",
                &path,
                "select count(*) as n,max(updated_at) as newest from threads",
                &[],
            )
            .unwrap_or_default();
            let r = counts.first().cloned().unwrap_or(Value::Null);
            let newest = parse_ts(&r["newest"]);
            let mut notes = Vec::new();
            let sessions = home.join("sessions");
            if std::fs::symlink_metadata(&sessions)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                notes.push(format!(
                    "sessions/ is a symlink to {}",
                    ctx.tilde(&std::fs::canonicalize(sessions).unwrap_or_default())
                ));
            }
            for index in ["session_index.jsonl", "history.jsonl"] {
                if let (Some(newest), Some(mtime)) = (
                    newest,
                    std::fs::metadata(home.join(index))
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .map(DateTime::<Utc>::from),
                ) {
                    let lag = newest - mtime;
                    if lag > chrono::Duration::days(1) {
                        notes.push(format!(
                            "{index} is stale by {} days; do not search it",
                            lag.num_days()
                        ));
                    }
                }
            }
            out.push(json!({"harness":"codex","path":ctx.tilde(&home),"sessions":r["n"],"newest":newest,"index":"state_5.sqlite threads (sessions/ + archived_sessions/ rollouts)","notes":notes.join("; ")}));
        }
        Ok(out)
    }
}
pub(crate) fn codex_event(rec: &Value) -> Option<Event> {
    let ts = parse_ts(&rec["timestamp"]);
    let p = &rec["payload"];
    match s(rec, "type") {
        "response_item" => match s(p, "type") {
            "message" => {
                let text = p["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b["text"].as_str())
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                if text.trim().is_empty() {
                    return None;
                }
                match s(p, "role") {
                    "user" => {
                        let (role, cleaned) =
                            crate::adapters::claude::classify_claude_text(&text, p);
                        let machine = role != "prompt"
                            || [
                                "# AGENTS.md instructions",
                                "# Context from my IDE setup",
                                "<codex_delegation>",
                                "<environment_context>",
                            ]
                            .iter()
                            .any(|prefix| text.trim_start().starts_with(prefix));
                        let notice = [
                            "<",
                            "# AGENTS.md instructions",
                            "# Context from my IDE setup",
                        ]
                        .iter()
                        .any(|prefix| text.trim_start().starts_with(prefix));
                        let mut event =
                            Event::new(if notice { "notice" } else { "prompt" }, &text, ts);
                        event.user_turn = Some((if machine { text } else { cleaned }, machine));
                        Some(event)
                    }
                    "assistant" => {
                        let mut e = Event::new("assistant", text, ts);
                        e.phase = opt_s(p, "phase");
                        Some(e)
                    }
                    _ => None,
                }
            }
            kind @ ("function_call" | "custom_tool_call" | "local_shell_call"
            | "web_search_call" | "tool_search_call") => {
                let mut e = Event::new("tool", "", ts);
                e.name = Some(
                    if s(p, "name").is_empty() {
                        kind
                    } else {
                        s(p, "name")
                    }
                    .into(),
                );
                e.input = Some(if kind == "function_call" {
                    p["arguments"].clone()
                } else {
                    p.get("input").unwrap_or(&p["action"]).clone()
                });
                e.id = opt_s(p, "call_id");
                Some(e)
            }
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output" => {
                let raw = p["output"].clone();
                let parsed_str = raw
                    .as_str()
                    .and_then(|raw_str| serde_json::from_str::<Value>(raw_str).ok())
                    .filter(Value::is_object);
                let obj = if raw.is_object() {
                    Some(raw.clone())
                } else {
                    parsed_str
                };
                let mut output = raw;
                if output.is_object() {
                    output = db::or(
                        &output["output"],
                        &db::or(&output["content"], &json!(python_json(&output))),
                    );
                } else if let Some(a) = output.as_array() {
                    output = json!(
                        a.iter()
                            .filter(|v| v.is_object())
                            .map(|v| s(v, "text"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                }
                let text = if !truth(&output) {
                    String::new()
                } else {
                    value_text(&output)
                };
                let probe = if !truth(&output) {
                    String::new()
                } else if let Some(sv) = output.as_str() {
                    sv.to_owned()
                } else {
                    output.to_string()
                };
                let first = probe.chars().take(TOOL_PREVIEW_CHARS).collect::<String>();
                let mut e = Event::new("result", text, ts);
                static ERROR_RE: std::sync::LazyLock<regex::Regex> =
                    std::sync::LazyLock::new(|| {
                        regex::Regex::new(
                            r#""exit_code":\s*-?[1-9]|Process exited with code -?[1-9]|^error"#,
                        )
                        .unwrap()
                    });
                let structured_exit = p["exit_code"]
                    .as_i64()
                    .or_else(|| p["exitCode"].as_i64())
                    .or_else(|| {
                        obj.as_ref().and_then(|o| {
                            o["exit_code"]
                                .as_i64()
                                .or_else(|| o["exitCode"].as_i64())
                                .or_else(|| o["metadata"]["exit_code"].as_i64())
                                .or_else(|| o["metadata"]["exitCode"].as_i64())
                        })
                    });
                let (header_exit, header_running) = parse_runner_header(&e.text);
                e.exit_code = structured_exit.or(header_exit);
                let status = [
                    s(p, "status"),
                    obj.as_ref().map_or("", |o| s(o, "status")),
                    obj.as_ref().map_or("", |o| s(&o["metadata"], "status")),
                ]
                .into_iter()
                .find(|st| !st.is_empty())
                .unwrap_or("");
                let structured_error = truth(&p["is_error"])
                    || truth(&p["isError"])
                    || obj.as_ref().is_some_and(|o| {
                        truth(&o["is_error"])
                            || truth(&o["isError"])
                            || truth(&o["error"])
                            || truth(&o["metadata"]["is_error"])
                            || truth(&o["metadata"]["isError"])
                    });
                e.incomplete = status_is_incomplete(status)
                    || truth(&p["running"])
                    || obj.as_ref().is_some_and(|o| {
                        truth(&o["running"])
                            || o.get("completed").and_then(Value::as_bool) == Some(false)
                    })
                    || (structured_exit.is_none() && header_running);
                e.error = e.exit_code.is_some_and(|code| code != 0)
                    || status_is_error(status)
                    || structured_error
                    || (e.exit_code.is_none() && ERROR_RE.is_match(&first));
                e.tool_use_id = opt_s(p, "call_id");
                Some(e)
            }
            _ => None,
        },
        "event_msg" => match s(p, "type") {
            "turn_aborted" => {
                let mut e = Event::new(
                    "system",
                    format!("[turn aborted: {}]", p["reason"].as_str().unwrap_or("None")),
                    ts,
                );
                e.error = true;
                Some(e)
            }
            "error" | "stream_error" => {
                let text = if truth(&p["message"]) {
                    s(p, "message").to_owned()
                } else {
                    python_json(p)
                };
                let mut e = Event::new("system", format!("[error] {}", one_line(&text, 300)), ts);
                e.error = true;
                Some(e)
            }
            _ => None,
        },
        "compacted" => Some(Event::new("system", "[compacted]", ts)),
        _ => None,
    }
}
fn status_is_incomplete(status: &str) -> bool {
    matches!(
        status,
        "running" | "in_progress" | "pending" | "queued" | "starting" | "waiting"
    )
}

fn status_is_error(status: &str) -> bool {
    matches!(
        status,
        "failed"
            | "error"
            | "declined"
            | "cancelled"
            | "canceled"
            | "timeout"
            | "timed_out"
            | "interrupted"
            | "aborted"
    )
}

fn parse_runner_header(text: &str) -> (Option<i64>, bool) {
    let mut exit_code = None;
    let mut saw_chunk_id = false;
    let mut running = false;
    for line in text.lines() {
        if line == "Output:" {
            break;
        }
        if let Some(rest) = line.strip_prefix("Process exited with code ") {
            let code_tok = rest.split_whitespace().next().unwrap_or("");
            if let Ok(code) = code_tok.parse::<i64>() {
                exit_code = Some(code);
                break;
            }
        }
        if line.starts_with("Process running with session ID ")
            || line.starts_with("Command is still running")
            || line.starts_with("Command still running")
        {
            running = true;
            break;
        }
        if line.starts_with("Chunk ID: ") {
            saw_chunk_id = true;
            continue;
        }
        if line.starts_with("Wall time: ")
            || line.starts_with("Original token count: ")
            || line.starts_with("Total output lines: ")
        {
            continue;
        }
        break;
    }
    if running {
        (None, true)
    } else {
        (exit_code, saw_chunk_id && exit_code.is_none())
    }
}

/// The completion is a standalone record. Parsing after a watermark does not
/// need to recover an earlier call from the rollout.
pub(crate) fn completed_event(record: &Value) -> Option<Event> {
    let payload = &record["payload"];
    if s(record, "type") != "event_msg" || s(payload, "type") != "item_completed" {
        return None;
    }
    let item = &payload["item"];
    let known = [
        "CommandExecution",
        "McpToolCall",
        "FileChange",
        "command_execution",
        "mcp_tool_call",
        "file_change",
        "commandExecution",
        "mcpToolCall",
        "fileChange",
    ];
    let (kind, item) = if known.contains(&s(item, "type")) {
        (s(item, "type"), item)
    } else {
        known
            .iter()
            .find_map(|&kind| item.get(kind).map(|item| (kind, item)))?
    };
    let mut event = Event::new(
        "result",
        item.get("aggregated_output")
            .or_else(|| item.get("output"))
            .or_else(|| item.get("result"))
            .map_or_else(String::new, crate::adapters::claude::body),
        parse_ts(&record["timestamp"]),
    );
    event.completed = true;
    if matches!(
        kind,
        "CommandExecution" | "command_execution" | "commandExecution"
    ) {
        event.input = item
            .get("command")
            .filter(|command| match command {
                Value::String(s) => !s.is_empty(),
                Value::Array(args) => !args.is_empty() && args.iter().all(Value::is_string),
                _ => false,
            })
            .cloned();
    }
    event.tool_use_id = opt_s(item, "call_id")
        .or_else(|| opt_s(item, "callId"))
        .or_else(|| opt_s(payload, "call_id"))
        .or_else(|| opt_s(item, "id"));
    event.name = opt_s(item, "name")
        .or_else(|| opt_s(item, "tool"))
        .or_else(|| Some(kind.to_owned()));
    event.exit_code = item["exit_code"]
        .as_i64()
        .or_else(|| item["exitCode"].as_i64());
    event.duration_ms = item["duration_ms"]
        .as_i64()
        .or_else(|| item["durationMs"].as_i64())
        .or_else(|| payload["duration_ms"].as_i64());
    let status = s(item, "status");
    event.incomplete = status_is_incomplete(status)
        || truth(&item["running"])
        || item.get("completed").and_then(Value::as_bool) == Some(false);
    event.error = event.exit_code.is_some_and(|code| code != 0)
        || status_is_error(status)
        || truth(&item["is_error"])
        || truth(&item["isError"])
        || truth(&item["error"])
        || truth(&item["result"]["isError"]);
    if let Some(changes) = item["changes"].as_array() {
        event.files.extend(changes.iter().filter_map(|change| {
            Some((
                opt_s(change, "path")?,
                opt_s(change, "kind").unwrap_or_else(|| "change".to_owned()),
            ))
        }));
    } else if let Some(changes) = item["changes"].as_object() {
        event.files.extend(
            changes
                .keys()
                .map(|path| (path.to_owned(), "change".to_owned())),
        );
    }
    Some(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codex_event_roles_and_errors() {
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"# AGENTS.md instructions for test"}]}})).unwrap();
        assert_eq!(e.role, "notice");
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":{"output":"Process exited with code 2"}}})).unwrap();
        assert!(e.error);
        assert_eq!(e.exit_code, Some(2));
        assert!(!e.incomplete);
        assert_eq!(e.tool_use_id.as_deref(), Some("c"));
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c2","output":{"output":"[main bad1111] x","exit_code":1}}})).unwrap();
        assert!(e.error);
        assert_eq!(e.exit_code, Some(1));
        assert!(!e.incomplete);
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c3","output":{"output":"[main bad2222] x","metadata":{"exit_code":1}}}})).unwrap();
        assert!(e.error);
        assert_eq!(e.exit_code, Some(1));
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c4","output":"Chunk ID: c4\nWall time: 1s\nProcess running with session ID 9\nOutput:\n[main bad3333] x"}})).unwrap();
        assert!(!e.error);
        assert!(e.incomplete);
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c5","output":{"output":"[main bad4444] x","status":"running"}}})).unwrap();
        assert!(e.incomplete);
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c6","output":"Chunk ID: c6\nWall time: 1s\nProcess running with session ID 9\nOutput:\nProcess exited with code 0\n[main bad5555] x"}})).unwrap();
        assert!(e.incomplete);
        assert_eq!(e.exit_code, None);
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c7","output":"[main good111] Fix Chunk ID: parser\n 1 file changed"}})).unwrap();
        assert!(!e.incomplete);
        assert!(!e.error);
        assert_eq!(e.exit_code, None);
        let c=completed_event(&json!({"type":"event_msg","timestamp":"2026-12-06T22:00:00Z","payload":{"type":"item_completed","item":{"type":"CommandExecution","call_id":"c8","aggregated_output":"[main bad6666] x","status":"cancelled"}}})).unwrap();
        assert!(c.error);
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c9","output":"Process exited with code 0\nCommand is still running\n[main good222] ok"}})).unwrap();
        assert_eq!(e.exit_code, Some(0));
        assert!(!e.incomplete);
        assert!(!e.error);
        let e=codex_event(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c10","output":"Chunk ID: x\nWall time: 1s\nProcess exited with code 0\nOutput:\n[main good333] Process exited with code 1"}})).unwrap();
        assert_eq!(e.exit_code, Some(0));
        assert!(!e.incomplete);
        assert!(!e.error);
    }
}

#[cfg(test)]
mod database_tests {
    use super::*;
    #[test]
    fn codex_rows_keep_missing_fields_and_discover_metadata_children() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join(".codex");
        std::fs::create_dir_all(&home).unwrap();
        let con = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        con.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE threads(id TEXT,cwd TEXT,created_at INTEGER,updated_at INTEGER,rollout_path TEXT,source TEXT,agent_nickname TEXT,agent_role TEXT);CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT);").unwrap();
        let child = home.join("child.jsonl");
        std::fs::write(&child,r#"{"type":"session_meta","payload":{"source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent"}}}}}"#).unwrap();
        con.execute(
            "INSERT INTO threads VALUES('parent','/work',1700000000,1700000001,'','cli',NULL,NULL)",
            [],
        )
        .unwrap();
        con.execute(
            "INSERT INTO threads VALUES('child','/work',1700000002,1700000003,?,'exec',NULL,NULL)",
            [child.to_string_lossy().as_ref()],
        )
        .unwrap();
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        let rows = Codex.rows(&ctx, &home, "", &[]).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0]["first_prompt"].is_null());
        assert!(rows[0]["model"].is_null());
        assert_eq!(rows[1]["kind"], "worker");
        let kids = Codex.children(&ctx, &rows[0]).unwrap();
        assert_eq!(kids.len(), 1);
        assert_eq!(kids[0]["kind"], "subagent");
        assert_eq!(kids[0]["parent"], "parent");
    }
    #[test]
    fn a_compressed_unindexed_rollout_resolves_and_reads() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join(".codex");
        let day = home.join("sessions/2026/10/01");
        std::fs::create_dir_all(&day).unwrap();
        let id = "01a00000-0000-7000-8000-00000000c0de";
        let body = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/repo\",\"timestamp\":\"2026-10-01T17:41:37Z\"}}}}\n\
             {{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"compressed hello\"}}]}}}}\n"
        );
        std::fs::write(
            day.join(format!("rollout-2026-10-01T10-41-37-{id}.jsonl.zst")),
            compress_to_vec(body.as_bytes(), CompressionLevel::Fastest),
        )
        .unwrap();
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        std::fs::write(home.join("state_5.sqlite"), b"").unwrap();
        let rows = Codex.resolve(&ctx, &id[..13]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], id);
        assert_eq!(rows[0]["cwd"], "/repo");
        let texts = Codex
            .events(&ctx, &rows[0], None)
            .unwrap()
            .map(|e| serde_json::to_string(&e).unwrap())
            .collect::<Vec<_>>();
        assert!(
            texts.iter().any(|t| t.contains("compressed hello")),
            "{texts:?}"
        );
    }
    fn index_thread(home: &Path, id: &str, rollout: &Path) {
        std::fs::create_dir_all(home).unwrap();
        let con = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        con.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE threads(id TEXT,cwd TEXT,created_at INTEGER,updated_at INTEGER,rollout_path TEXT,source TEXT,archived INTEGER,name TEXT);").unwrap();
        let name = home.file_name().unwrap().to_string_lossy().into_owned();
        con.execute(
            "INSERT INTO threads VALUES(?,'/repo',1700000000,1700000001,?,'cli',1,?)",
            [id, rollout.to_string_lossy().as_ref(), &name],
        )
        .unwrap();
    }
    #[test]
    fn two_indexes_of_one_archived_rollout_resolve_to_one_session() {
        let dir = tempfile::tempdir().unwrap();
        let owner = dir.path().join(".codex");
        let other = dir.path().join(".codex-work");
        let archived = owner.join("archived_sessions");
        std::fs::create_dir_all(&archived).unwrap();
        let id = "019eb9ff-338d-79e2-8be3-8444bb8fb03a";
        let rollout = archived.join(format!("rollout-2026-10-20T10-00-00-{id}.jsonl"));
        std::fs::write(
            &rollout,
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}\n"),
        )
        .unwrap();
        index_thread(&owner, id, &rollout);
        // The second index names the same file through a different spelling.
        index_thread(
            &other,
            id,
            &owner
                .join("archived_sessions/../archived_sessions")
                .join(rollout.file_name().unwrap()),
        );
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        let rows = Codex.resolve(&ctx, id).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["home"], ctx.tilde(&owner));
        let listed = Codex.sessions(&ctx, None, true).unwrap();
        assert_eq!(
            listed.iter().filter(|r| r["id"] == id).count(),
            1,
            "{listed:?}"
        );
        // Two different transcripts under one id stay two candidates.
        let third = dir.path().join(".codex-old");
        let elsewhere = third.join("archived_sessions");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let second = elsewhere.join(rollout.file_name().unwrap());
        std::fs::write(&second, "{}\n").unwrap();
        index_thread(&third, id, &second);
        assert_eq!(Codex.resolve(&ctx, id).unwrap().len(), 2);
    }
    #[test]
    fn the_home_holding_the_transcript_wins_when_it_comes_second() {
        let dir = tempfile::tempdir().unwrap();
        // ~/.codex is discovered first but only indexes ~/.codex-work's file.
        let first = dir.path().join(".codex");
        let owner = dir.path().join(".codex-work");
        let archived = owner.join("archived_sessions");
        std::fs::create_dir_all(&archived).unwrap();
        let id = "019eb9ff-338d-79e2-8be3-8444bb8fb03b";
        let rollout = archived.join(format!("rollout-2026-10-20T10-00-00-{id}.jsonl"));
        std::fs::write(&rollout, "{}\n").unwrap();
        index_thread(&first, id, &rollout);
        index_thread(&owner, id, &rollout);
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        let rows = Codex.resolve(&ctx, id).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["home"], ctx.tilde(&owner));
        assert_eq!(rows[0]["title"], ".codex-work");
    }
    #[test]
    fn listing_includes_rollouts_the_index_lacks_within_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join(".codex");
        let day = home.join("sessions/2026/11/16");
        std::fs::create_dir_all(&day).unwrap();
        let indexed = "019eb9ff-338d-79e2-8be3-8444bb8fb0aa";
        let missing = "019eb9ff-338d-79e2-8be3-8444bb8fb0bb";
        let indexed_path = day.join(format!("rollout-2026-11-16T10-00-00-{indexed}.jsonl"));
        std::fs::write(&indexed_path, "{}\n").unwrap();
        index_thread(&home, indexed, &indexed_path);
        std::fs::write(
            day.join(format!("rollout-2026-11-16T10-05-00-{missing}.jsonl")),
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{missing}\",\"cwd\":\"/repo\",\"timestamp\":\"2026-11-16T10:05:00Z\"}}}}\n"),
        )
        .unwrap();
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        let ids = |rows: Vec<Session>| {
            rows.iter()
                .map(|r| s(r, "id").to_owned())
                .collect::<Vec<_>>()
        };
        // Full listing: the indexed thread once, the unindexed rollout once.
        let all = ids(Codex.sessions(&ctx, None, false).unwrap());
        assert_eq!(all.iter().filter(|i| *i == indexed).count(), 1, "{all:?}");
        assert_eq!(all.iter().filter(|i| *i == missing).count(), 1, "{all:?}");
        // A window that the file's last write falls in still lists it, with
        // that write as its last activity.
        let since = Utc::now() - chrono::Duration::hours(1);
        let rows = Codex.sessions(&ctx, Some(since), false).unwrap();
        let row = rows.iter().find(|r| r["id"] == missing).expect("windowed");
        assert_eq!(row["kind"], "unindexed");
        assert!(
            parse_ts(&row["updated"]).is_some_and(|t| t >= since),
            "{row}"
        );
        // A window after the last write leaves it out.
        let later = Utc::now() + chrono::Duration::hours(1);
        assert!(
            !ids(Codex.sessions(&ctx, Some(later), false).unwrap()).contains(&missing.to_owned())
        );
        // An unindexed subagent rollout lists only with subagents.
        let child = "019eb9ff-338d-79e2-8be3-8444bb8fb0cc";
        std::fs::write(
            day.join(format!("rollout-2026-11-16T10-06-00-{child}.jsonl")),
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{child}\",\"parent_thread_id\":\"{missing}\"}}}}\n"),
        )
        .unwrap();
        assert!(!ids(Codex.sessions(&ctx, None, false).unwrap()).contains(&child.to_owned()));
        assert!(ids(Codex.sessions(&ctx, None, true).unwrap()).contains(&child.to_owned()));
        // Another home's index naming this home's file keeps the indexed row.
        let other = dir.path().join(".codex-work");
        let shared = "019eb9ff-338d-79e2-8be3-8444bb8fb0dd";
        let shared_path = day.join(format!("rollout-2026-11-16T10-08-00-{shared}.jsonl"));
        std::fs::write(&shared_path, "{}\n").unwrap();
        index_thread(&other, shared, &shared_path);
        let rows = Codex.sessions(&ctx, None, false).unwrap();
        let hits = rows
            .iter()
            .filter(|r| r["id"] == shared)
            .collect::<Vec<_>>();
        assert_eq!(hits.len(), 1, "{rows:?}");
        assert_eq!(hits[0]["title"], ".codex-work");
        // A spawned thread names its parent only under source.subagent.
        let spawned = "019eb9ff-338d-79e2-8be3-8444bb8fb0ee";
        std::fs::write(
            day.join(format!("rollout-2026-11-16T10-09-00-{spawned}.jsonl")),
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{spawned}\",\"source\":{{\"subagent\":{{\"thread_spawn\":{{\"parent_thread_id\":\"{missing}\"}}}}}}}}}}\n"),
        )
        .unwrap();
        assert!(!ids(Codex.sessions(&ctx, None, false).unwrap()).contains(&spawned.to_owned()));
        let rows = Codex.sessions(&ctx, None, true).unwrap();
        let row = rows.iter().find(|r| r["id"] == spawned).expect("listed");
        assert_eq!(row["parent"], missing);
        // A plain rollout and its compressed sibling are one transcript.
        let twin = "019eb9ff-338d-79e2-8be3-8444bb8fb0ff";
        let twin_path = day.join(format!("rollout-2026-11-16T10-10-00-{twin}.jsonl"));
        std::fs::write(
            &twin_path,
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{twin}\"}}}}\n"),
        )
        .unwrap();
        {
            use ruzstd::encoding::{CompressionLevel, compress_to_vec};
            let body = format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{twin}\"}}}}\n");
            std::fs::write(
                twin_path.with_extension("jsonl.zst"),
                compress_to_vec(body.as_bytes(), CompressionLevel::Fastest),
            )
            .unwrap();
        }
        let rows = Codex.sessions(&ctx, None, false).unwrap();
        let hits = rows.iter().filter(|r| r["id"] == twin).collect::<Vec<_>>();
        assert_eq!(hits.len(), 1, "{rows:?}");
        assert!(s(hits[0], "path").ends_with(".jsonl"), "{:?}", hits[0]);
        // A different transcript under an indexed id still lists, in full and
        // in a window the indexed row falls outside of.
        let old = dir.path().join(".codex-old");
        let old_day = old.join("archived_sessions");
        std::fs::create_dir_all(&old_day).unwrap();
        let first = old_day.join(format!("rollout-2026-01-01T00-00-00-{missing}.jsonl"));
        std::fs::write(&first, "{}\n").unwrap();
        index_thread(&old, missing, &first);
        let rows = Codex.sessions(&ctx, None, false).unwrap();
        assert_eq!(
            rows.iter().filter(|r| r["id"] == missing).count(),
            2,
            "{rows:?}"
        );
        let rows = Codex.sessions(&ctx, Some(since), false).unwrap();
        let hits = rows
            .iter()
            .filter(|r| r["id"] == missing)
            .collect::<Vec<_>>();
        assert_eq!(hits.len(), 1, "{rows:?}");
        assert_eq!(hits[0]["kind"], "unindexed");
    }
    #[test]
    fn a_bare_rollout_name_keys_like_the_walked_path() {
        let ctx = Context::from_env();
        let name = "rollout-2026-11-16T10-00-00-019eb9ff-338d-79e2-8be3-8444bb8fb0aa.jsonl";
        let here = std::env::current_dir().unwrap();
        assert_eq!(
            Codex::transcript(&ctx, Path::new(name)),
            Codex::transcript(&ctx, &here.join(name))
        );
        assert!(Path::new(&Codex::transcript(&ctx, Path::new(name))).is_absolute());
    }
    #[test]
    fn unindexed_rollout_has_legacy_absent_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-test.jsonl");
        std::fs::write(&path,r#"{"type":"session_meta","payload":{"id":"thread","cwd":"/repo","timestamp":"2026-01-01T00:00:00Z"}}"#).unwrap();
        let ctx = Context::from_env();
        let row = Codex::from_rollout(&ctx, dir.path(), &path);
        assert_eq!(row["id"], "thread");
        assert_eq!(row["started"], "2026-01-01T00:00:00Z");
        assert!(row.get("archived").is_none());
        assert!(row.get("branch").is_none());
    }
    #[cfg(unix)]
    #[test]
    fn symlinked_rollout_deduplicates_across_homes() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        let home_a = dir.path().join(".codex");
        let home_b = dir.path().join(".codex-alt");
        let day_a = home_a.join("sessions/2026/11/16");
        let day_b = home_b.join("sessions/2026/11/16");
        std::fs::create_dir_all(&day_a).unwrap();
        std::fs::create_dir_all(&day_b).unwrap();
        let id = "019eb9ff-338d-79e2-8be3-8444bb8fb111";
        let target = day_a.join(format!("rollout-2026-11-16T10-15-00-{id}.jsonl"));
        let link = day_b.join(format!("rollout-2026-11-16T10-15-00-{id}.jsonl"));
        std::fs::write(
            &target,
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}\n"),
        )
        .unwrap();
        symlink(&target, &link).unwrap();
        index_thread(&home_a, id, &target);
        index_thread(&home_b, id, &link);
        let rows = Codex.sessions(&ctx, None, false).unwrap();
        let hits: Vec<_> = rows.iter().filter(|r| r["id"] == id).collect();
        assert_eq!(hits.len(), 1, "{rows:?}");
    }
    #[test]
    fn unreadable_index_holds_profile_instead_of_listing_loose_rollouts() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join(".codex");
        let day = home.join("sessions/2026/11/20");
        std::fs::create_dir_all(&day).unwrap();
        let id = "019eb9ff-338d-79e2-8be3-8444bb8fb123";
        std::fs::write(
            day.join(format!("rollout-2026-11-20T10-00-00-{id}.jsonl")),
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}\n"),
        )
        .unwrap();
        let con = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        con.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE other(id TEXT);")
            .unwrap();
        drop(con);
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        ctx.codex_home = Some(None);
        ctx.normalized_sync.set(true);
        let rows = Codex.sessions(&ctx, None, true).unwrap();
        assert!(rows.is_empty(), "{rows:?}");
        assert!(ctx.codex_scan.borrow().held.contains(&home));
        assert!(
            ctx.coverage
                .borrow()
                .iter()
                .any(|c| { c.harness == "codex" && c.status == "unreadable" })
        );
        assert!(
            ctx.diagnostics
                .borrow()
                .iter()
                .any(|d| d.code == "store_unreadable")
        );
    }
}
