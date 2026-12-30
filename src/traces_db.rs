//! A normalized store for sync, query, and export.
use crate::{
    adapters::{StoreAdapter, antigravity, claude, codex, grok, parser_revision, t3::T3},
    context::Context,
    core,
    model::{Event, Session},
    scope::ScopeConfig,
    scrub::{CopySet, omit_blobs},
    storage::{jsonl, sqlite},
    util::{iso, opt_s, parse_ts, s, sha256_hex, value_text},
};
use anyhow::{Context as _, Result, bail, ensure};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    iter::Peekable,
    path::{Path, PathBuf},
    str::Chars,
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const SCHEMA_VERSION: u32 = 2;
const EPOCH: &str = "1970-01-01T00:00:00Z";
const TAIL: u64 = 4096;
const BATCH_SESSIONS: usize = 256;
const BATCH_EVENTS: i64 = 20_000;
const RACY_WINDOW_NS: u128 = 2_000_000_000;
const STAT_SKIP_INELIGIBLE: i64 = -1;
const STAT_SKIP_UNVERIFIED: i64 = 0;
const STAT_SKIP_ELIGIBLE: i64 = 1;
const SYNC_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

fn adapter_has(harness: &str, capability: impl Fn(&dyn StoreAdapter) -> bool) -> bool {
    core::adapters()
        .iter()
        .any(|adapter| adapter.name() == harness && capability(adapter.as_ref()))
}

pub fn path(ctx: &Context, override_path: Option<&Path>) -> PathBuf {
    override_path.map_or_else(
        || ctx.cache_dir.join("traces.sqlite"),
        |path| ctx.expand(&path.to_string_lossy()),
    )
}

pub fn event_key(harness: &str, source_key: &str, native_id: &str, block_idx: usize) -> String {
    sha256_hex(format!("{harness}|{source_key}|{native_id}|{block_idx}").as_bytes())[..32]
        .to_owned()
}

fn is_locked(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn store_error(error: rusqlite::Error) -> anyhow::Error {
    let context = if is_locked(&error) {
        "traces store is locked by another writer; retry"
    } else {
        "database is not a normalized traces store"
    };
    anyhow::Error::new(error).context(context)
}

fn schema_version(con: &Connection) -> Result<String> {
    let version: String = con
        .query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )
        .map_err(store_error)?;
    Ok(version)
}

pub(crate) fn check_schema(con: &Connection) -> Result<()> {
    let version = schema_version(con)?;
    ensure!(
        version == SCHEMA_VERSION.to_string(),
        "unsupported normalized traces schema {version}"
    );
    Ok(())
}

pub(crate) fn check_readable_schema(con: &Connection) -> Result<u32> {
    let version = schema_version(con)?;
    match version.as_str() {
        "1" => Ok(1),
        v if v == SCHEMA_VERSION.to_string() => Ok(SCHEMA_VERSION),
        _ => bail!("unsupported normalized traces schema {version}"),
    }
}

pub(crate) fn table_columns(con: &Connection, table: &str) -> Result<HashSet<String>> {
    Ok(sqlite::query(
        con,
        "select name from pragma_table_info(?)",
        &[json!(table)],
    )?
    .into_iter()
    .filter_map(|row| opt_s(&row, "name"))
    .collect())
}

pub(crate) fn table_column_types(con: &Connection, table: &str) -> Result<Vec<Value>> {
    sqlite::query(
        con,
        "select name,type from pragma_table_info(?) order by cid",
        &[json!(table)],
    )
}

pub(crate) fn has_session_skills_source(con: &Connection) -> bool {
    table_columns(con, "session_skills").is_ok_and(|columns| columns.contains("source"))
}

fn has_store_objects(con: &Connection) -> Result<bool> {
    con.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE substr(name, 1, 7) <> 'sqlite_')",
        [],
        |row| row.get(0),
    )
    .map_err(store_error)
}

fn has_source_stats_column(con: &Connection, name: &str) -> bool {
    table_columns(con, "source_stats").is_ok_and(|columns| columns.contains(name))
}

fn has_index(con: &Connection, name: &str) -> bool {
    con.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND name=?)",
        [name],
        |row| row.get(0),
    )
    .unwrap_or(false)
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
    con.busy_timeout(SYNC_BUSY_TIMEOUT)?;
    let initialized = if has_store_objects(&con)? {
        schema_version(&con)? == SCHEMA_VERSION.to_string()
            && has_source_stats_column(&con, "ctime_ns")
            && has_source_stats_column(&con, "stat_skip_ok")
            && has_index(&con, "events_personal_signals")
    } else {
        false
    };
    if !initialized {
        let tx = con.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !has_store_objects(&tx)? {
            tx.execute_batch(include_str!("traces_schema.sql"))?;
            crate::sql_query::create_derived_views(&tx, None)?;
            tx.execute(
                "INSERT INTO meta VALUES ('schema_version',?),('store_id',lower(hex(randomblob(16))))",
                [SCHEMA_VERSION.to_string()],
            )?;
        } else if schema_version(&tx)? == "1" {
            tx.execute_batch(
                "ALTER TABLE session_skills ADD COLUMN source TEXT NOT NULL DEFAULT 'tool';
                 UPDATE watermarks SET mode='replay' WHERE mode <> 'metadata';
                 UPDATE meta SET value='2' WHERE key='schema_version';",
            )?;
        } else {
            check_schema(&tx)?;
        }
        if !has_source_stats_column(&tx, "ctime_ns") {
            tx.execute_batch(
                "DROP TABLE IF EXISTS source_stats;
                 CREATE TABLE source_stats(
                    source_key TEXT PRIMARY KEY,
                    size INTEGER NOT NULL,
                    mtime_ns INTEGER NOT NULL,
                    dev INTEGER NOT NULL,
                    ino INTEGER NOT NULL,
                    ctime_ns INTEGER NOT NULL,
                    full_size INTEGER,
                    full_mtime_ns INTEGER,
                    full_dev INTEGER,
                    full_ino INTEGER,
                    full_ctime_ns INTEGER,
                    full_tail_hash TEXT,
                    max_step_index INTEGER,
                    stat_skip_ok INTEGER NOT NULL DEFAULT 0
                )",
            )?;
        } else if !has_source_stats_column(&tx, "stat_skip_ok") {
            tx.execute_batch(
                "ALTER TABLE source_stats ADD COLUMN stat_skip_ok INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        if !has_index(&tx, "events_personal_signals") {
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS events_personal_signals ON events(session_id,seq,is_error,tool_name,scope)
                 WHERE scope = 'personal' AND (is_error OR tool_name IS NOT NULL);",
            )?;
        }
        tx.commit()?;
    }
    con.pragma_update(None, "foreign_keys", true)?;
    let journal_mode: String = con.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("wal")
        && let Err(error) = con.pragma_update(None, "journal_mode", "WAL")
        && !is_locked(&error)
    {
        return Err(error.into());
    }
    con.pragma_update(None, "cache_size", -65536)?;
    con.pragma_update(None, "temp_store", "MEMORY")?;
    con.pragma_update(None, "wal_autocheckpoint", 8192)?;
    Ok(con)
}

fn host(ctx: &Context) -> String {
    let machine = crate::util::host_name(ctx.host_id.as_deref());
    crate::scrub::scrub(machine.as_deref().unwrap_or("local"))
}

#[derive(Clone, Default, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) size: u64,
    pub(crate) mtime_ns: i64,
    pub(crate) dev: i64,
    pub(crate) ino: i64,
    pub(crate) ctime_ns: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatSkipCheck {
    Skip,
    NeedLiveScope,
    NoSkip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceStat {
    size: i64,
    mtime_ns: i64,
    dev: i64,
    ino: i64,
    ctime_ns: i64,
    full_size: Option<i64>,
    full_mtime_ns: Option<i64>,
    full_dev: Option<i64>,
    full_ino: Option<i64>,
    full_ctime_ns: Option<i64>,
    full_tail_hash: Option<String>,
    max_step_index: Option<i64>,
    stat_skip_ok: i64,
}

fn source_key(host: &str, harness: &str, home: &str, raw_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(host.as_bytes());
    hasher.update(b"|");
    hasher.update(harness.as_bytes());
    hasher.update(b"|");
    hasher.update(home.as_bytes());
    hasher.update(b"|");
    hasher.update(raw_id.as_bytes());
    format!("{:x}", hasher.finalize())
}

struct CachedSource {
    session_id: String,
    mark: Watermark,
    stat: Option<SourceStat>,
    owner_matches: bool,
    owner_conflicts: bool,
    session_host: Option<String>,
    cwd: Option<String>,
    branch: Option<String>,
}

struct SyncCache {
    sources: HashMap<String, CachedSource>,
    written_session_owners: HashMap<String, String>,
    repo_roots: HashMap<String, Option<String>>,
    scope_cache: HashMap<String, HashMap<String, String>>,
    racy_cutoff_ns: i64,
    has_scope_fields: bool,
}

impl SyncCache {
    fn load(con: &Connection, host: &str, load_scope_fields: bool) -> Result<Self> {
        let mut sources = HashMap::new();
        let sql = if load_scope_fields {
            "SELECT w.source_key,w.session_id,w.mode,w.byte_offset,w.tail_hash,w.source_version,
                    w.next_seq,w.scope,w.started_at,w.input_tokens,w.output_tokens,
                    s.size,s.mtime_ns,s.dev,s.ino,s.ctime_ns,s.full_size,s.full_mtime_ns,
                    s.full_dev,s.full_ino,s.full_ctime_ns,s.full_tail_hash,s.max_step_index,
                    s.stat_skip_ok,sh.source_key,sess.host,sess.cwd,sess.branch
             FROM watermarks w
             LEFT JOIN source_stats s ON s.source_key = w.source_key
             LEFT JOIN session_hosts sh ON sh.session_id = w.session_id AND sh.host = w.host
             LEFT JOIN sessions sess ON sess.session_id = w.session_id
             WHERE w.host = ?"
        } else {
            "SELECT w.source_key,w.session_id,w.mode,w.byte_offset,w.tail_hash,w.source_version,
                    w.next_seq,w.scope,w.started_at,w.input_tokens,w.output_tokens,
                    s.size,s.mtime_ns,s.dev,s.ino,s.ctime_ns,s.full_size,s.full_mtime_ns,
                    s.full_dev,s.full_ino,s.full_ctime_ns,s.full_tail_hash,s.max_step_index,
                    s.stat_skip_ok,sh.source_key,NULL,NULL,NULL
             FROM watermarks w
             LEFT JOIN source_stats s ON s.source_key = w.source_key
             LEFT JOIN session_hosts sh ON sh.session_id = w.session_id AND sh.host = w.host
             WHERE w.host = ?"
        };
        {
            let mut stmt = con.prepare(sql)?;
            let rows = stmt.query_map([host], |row| {
                let key: String = row.get(0)?;
                let stat = match row.get::<_, Option<i64>>(11)? {
                    Some(size) => Some(SourceStat {
                        size,
                        mtime_ns: row.get(12)?,
                        dev: row.get(13)?,
                        ino: row.get(14)?,
                        ctime_ns: row.get(15)?,
                        full_size: row.get(16)?,
                        full_mtime_ns: row.get(17)?,
                        full_dev: row.get(18)?,
                        full_ino: row.get(19)?,
                        full_ctime_ns: row.get(20)?,
                        full_tail_hash: row.get(21)?,
                        max_step_index: row.get(22)?,
                        stat_skip_ok: row.get(23)?,
                    }),
                    None => None,
                };
                let sh_owner: Option<String> = row.get(24)?;
                let owner_matches = sh_owner.as_deref() == Some(key.as_str());
                let owner_conflicts = sh_owner
                    .as_deref()
                    .is_some_and(|owner| owner != key.as_str());
                Ok((
                    key,
                    CachedSource {
                        session_id: row.get(1)?,
                        mark: Watermark {
                            mode: row.get(2)?,
                            offset: row.get::<_, i64>(3)?.max(0) as u64,
                            tail: row.get(4)?,
                            version: row.get(5)?,
                            seq: row.get(6)?,
                            scope: row.get(7)?,
                            started_at: row.get(8)?,
                            tokens: [row.get(9)?, row.get(10)?],
                        },
                        stat,
                        owner_matches,
                        owner_conflicts,
                        session_host: row.get(25)?,
                        cwd: row.get(26)?,
                        branch: row.get(27)?,
                    },
                ))
            })?;
            for entry in rows {
                let (key, cached) = entry?;
                sources.insert(key, cached);
            }
        }
        let racy_cutoff_ns = racy_cutoff_ns();
        Ok(Self {
            sources,
            written_session_owners: HashMap::new(),
            repo_roots: HashMap::new(),
            scope_cache: HashMap::new(),
            racy_cutoff_ns,
            has_scope_fields: load_scope_fields,
        })
    }

    fn repo_root(&mut self, cwd: &str) -> Option<String> {
        Self::repo_root_map(&mut self.repo_roots, cwd)
    }

    fn repo_root_map(
        repo_roots: &mut HashMap<String, Option<String>>,
        cwd: &str,
    ) -> Option<String> {
        if cwd.is_empty() {
            return None;
        }
        if let Some(found) = repo_roots.get(cwd) {
            return found.clone();
        }
        let found = repo_root(cwd);
        repo_roots.insert(cwd.to_owned(), found.clone());
        found
    }

    fn owner_ok_strict(&self, key: &str, cached: &CachedSource) -> bool {
        match self.written_session_owners.get(&cached.session_id) {
            Some(owner) => owner == key,
            None => cached.owner_matches,
        }
    }

    fn owner_conflicts(&self, session_id: &str, key: &str, cached: &CachedSource) -> bool {
        match self.written_session_owners.get(session_id) {
            Some(owner) => owner != key,
            None => session_id != cached.session_id || cached.owner_conflicts,
        }
    }

    fn scope_matches_parts(
        repo_roots: &mut HashMap<String, Option<String>>,
        scope_cache: &mut HashMap<String, HashMap<String, String>>,
        cached: &CachedSource,
        host: &str,
        config: &ScopeConfig,
    ) -> StatSkipCheck {
        if !config.explicit {
            return if cached.mark.scope == config.classify_fields("", "", "") {
                StatSkipCheck::Skip
            } else {
                StatSkipCheck::NoSkip
            };
        }
        if cached.session_host.as_deref() != Some(host) {
            return StatSkipCheck::NeedLiveScope;
        }
        let cwd = cached.cwd.as_deref().unwrap_or("");
        let branch = cached.branch.as_deref().unwrap_or("");
        if cwd.contains("[LORE-REDACTED:") || branch.contains("[LORE-REDACTED:") {
            return StatSkipCheck::NeedLiveScope;
        }
        if let Some(scope) = scope_cache
            .get(cwd)
            .and_then(|by_branch| by_branch.get(branch))
        {
            return if cached.mark.scope == scope.as_str() {
                StatSkipCheck::Skip
            } else {
                StatSkipCheck::NoSkip
            };
        }
        let repo = Self::repo_root_map(repo_roots, cwd);
        let computed = config
            .classify_fields(repo.as_deref().unwrap_or(""), cwd, branch)
            .to_owned();
        let matched = cached.mark.scope == computed;
        scope_cache
            .entry(cwd.to_owned())
            .or_default()
            .insert(branch.to_owned(), computed);
        if matched {
            StatSkipCheck::Skip
        } else {
            StatSkipCheck::NoSkip
        }
    }

    fn claude_stat_skip_check(
        &mut self,
        key: &str,
        stamp: &FileStamp,
        host: &str,
        config: &ScopeConfig,
    ) -> StatSkipCheck {
        let Some(cached) = self.sources.get(key) else {
            return StatSkipCheck::NoSkip;
        };
        if cached.mark.mode != "jsonl"
            || cached.mark.offset != stamp.size
            || !revision_matches(
                &cached.mark.version,
                parser_revision("claude", false),
                "claude",
            )
            || !self.owner_ok_strict(key, cached)
        {
            return StatSkipCheck::NoSkip;
        }
        let Some(stat) = cached.stat.as_ref() else {
            return StatSkipCheck::NoSkip;
        };
        if stat.stat_skip_ok != STAT_SKIP_ELIGIBLE
            || !stamp_matches_clean(
                stamp,
                (stat.size, stat.mtime_ns, stat.ino, stat.ctime_ns),
                self.racy_cutoff_ns,
            )
        {
            return StatSkipCheck::NoSkip;
        }
        Self::scope_matches_parts(
            &mut self.repo_roots,
            &mut self.scope_cache,
            cached,
            host,
            config,
        )
    }

    #[cfg(all(test, unix))]
    fn can_stat_skip_claude(
        &mut self,
        key: &str,
        stamp: &FileStamp,
        host: &str,
        config: &ScopeConfig,
    ) -> bool {
        self.claude_stat_skip_check(key, stamp, host, config) == StatSkipCheck::Skip
    }

    fn claude_live_scope_matches(
        &mut self,
        key: &str,
        cwd: &str,
        branch: &str,
        config: &ScopeConfig,
    ) -> bool {
        let Some(cached) = self.sources.get(key) else {
            return false;
        };
        let repo = Self::repo_root_map(&mut self.repo_roots, cwd);
        let computed = config.classify_fields(repo.as_deref().unwrap_or(""), cwd, branch);
        cached.mark.scope == computed
    }

    fn can_stat_skip_antigravity(
        &mut self,
        key: &str,
        stamp: &FileStamp,
        base_version: &str,
        full_meta: Option<&fs::Metadata>,
        host: &str,
        config: &ScopeConfig,
    ) -> bool {
        let Some(cached) = self.sources.get(key) else {
            return false;
        };
        let revision = if full_meta.is_some() { "expanded:" } else { "" };
        if cached.mark.mode != "jsonl"
            || cached.mark.offset != stamp.size
            || !revision_matches(&cached.mark.version, revision, "antigravity")
            || !version_matches(&cached.mark.version, revision, base_version, "antigravity")
            || !self.owner_ok_strict(key, cached)
        {
            return false;
        }
        let Some(stat) = cached.stat.as_ref() else {
            return false;
        };
        if stat.stat_skip_ok != STAT_SKIP_ELIGIBLE
            || !stamp_matches_clean(
                stamp,
                (stat.size, stat.mtime_ns, stat.ino, stat.ctime_ns),
                self.racy_cutoff_ns,
            )
        {
            return false;
        }
        match full_meta {
            Some(fm) => {
                let fstamp = file_stamp(fm);
                let (Some(fs), Some(fm_ns), Some(_), Some(fi), Some(fc)) = (
                    stat.full_size,
                    stat.full_mtime_ns,
                    stat.full_dev,
                    stat.full_ino,
                    stat.full_ctime_ns,
                ) else {
                    return false;
                };
                if !stamp_matches_clean(&fstamp, (fs, fm_ns, fi, fc), self.racy_cutoff_ns)
                    || !stat
                        .full_tail_hash
                        .as_deref()
                        .is_some_and(|h| h.starts_with("f:"))
                {
                    return false;
                }
            }
            None => {
                if stat.full_size.is_some() {
                    return false;
                }
            }
        }
        Self::scope_matches_parts(
            &mut self.repo_roots,
            &mut self.scope_cache,
            cached,
            host,
            config,
        ) == StatSkipCheck::Skip
    }
}

pub(crate) fn file_stamp(meta: &fs::Metadata) -> FileStamp {
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64);
    #[cfg(unix)]
    let (dev, ino, ctime_ns) = {
        use std::os::unix::fs::MetadataExt;
        let ctime_ns = (meta.ctime() as i128)
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.ctime_nsec() as i128)
            .clamp(0, i64::MAX as i128) as i64;
        (meta.dev() as i64, meta.ino() as i64, ctime_ns)
    };
    #[cfg(not(unix))]
    let (dev, ino, ctime_ns) = (0, 0, i64::MAX);
    FileStamp {
        size,
        mtime_ns,
        dev,
        ino,
        ctime_ns,
    }
}

pub(crate) fn racy_cutoff_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .saturating_sub(RACY_WINDOW_NS)
        .min(i64::MAX as u128) as i64
}

pub(crate) fn stamp_matches_clean(
    stamp: &FileStamp,
    stored: (i64, i64, i64, i64),
    racy_cutoff_ns: i64,
) -> bool {
    cfg!(unix)
        && i64::try_from(stamp.size).ok() == Some(stored.0)
        && stamp.mtime_ns == stored.1
        && stamp.ino == stored.2
        && stamp.ctime_ns == stored.3
        && stamp.mtime_ns < racy_cutoff_ns
        && stamp.ctime_ns < racy_cutoff_ns
}

fn watermark_con(con: &Connection, key: &str) -> Result<Option<Watermark>> {
    Ok(con
        .prepare_cached(
            "SELECT mode,byte_offset,tail_hash,source_version,next_seq,scope,started_at,input_tokens,output_tokens
             FROM watermarks WHERE source_key=?",
        )?
        .query_row([key], |row| {
            Ok(Watermark {
                mode: row.get(0)?,
                offset: row.get::<_, i64>(1)?.max(0) as u64,
                tail: row.get(2)?,
                version: row.get(3)?,
                seq: row.get(4)?,
                scope: row.get(5)?,
                started_at: row.get(6)?,
                tokens: [row.get(7)?, row.get(8)?],
            })
        })
        .optional()?)
}

fn session_host_con(con: &Connection, session_id: &str, host: &str) -> Result<Option<String>> {
    Ok(con
        .prepare_cached("SELECT source_key FROM session_hosts WHERE session_id=? AND host=?")?
        .query_row(params![session_id, host], |row| row.get(0))
        .optional()?)
}

fn source_stat_con(con: &Connection, key: &str) -> Result<Option<SourceStat>> {
    Ok(con
        .prepare_cached(
            "SELECT size,mtime_ns,dev,ino,ctime_ns,full_size,full_mtime_ns,full_dev,full_ino,full_ctime_ns,full_tail_hash,max_step_index,stat_skip_ok
             FROM source_stats WHERE source_key=?",
        )?
        .query_row([key], |row| {
            Ok(SourceStat {
                size: row.get(0)?,
                mtime_ns: row.get(1)?,
                dev: row.get(2)?,
                ino: row.get(3)?,
                ctime_ns: row.get(4)?,
                full_size: row.get(5)?,
                full_mtime_ns: row.get(6)?,
                full_dev: row.get(7)?,
                full_ino: row.get(8)?,
                full_ctime_ns: row.get(9)?,
                full_tail_hash: row.get(10)?,
                max_step_index: row.get(11)?,
                stat_skip_ok: row.get(12)?,
            })
        })
        .optional()?)
}

fn upsert_source_stat(con: &Connection, key: &str, stat: &SourceStat) -> Result<()> {
    con.prepare_cached(
        "INSERT INTO source_stats(source_key,size,mtime_ns,dev,ino,ctime_ns,full_size,full_mtime_ns,full_dev,full_ino,full_ctime_ns,full_tail_hash,max_step_index,stat_skip_ok)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)
         ON CONFLICT(source_key) DO UPDATE SET
           size=excluded.size,
           mtime_ns=excluded.mtime_ns,
           dev=excluded.dev,
           ino=excluded.ino,
           ctime_ns=excluded.ctime_ns,
           full_size=excluded.full_size,
           full_mtime_ns=excluded.full_mtime_ns,
           full_dev=excluded.full_dev,
           full_ino=excluded.full_ino,
           full_ctime_ns=excluded.full_ctime_ns,
           full_tail_hash=excluded.full_tail_hash,
           max_step_index=excluded.max_step_index,
           stat_skip_ok=excluded.stat_skip_ok",
    )?
    .execute(params![
        key,
        stat.size,
        stat.mtime_ns,
        stat.dev,
        stat.ino,
        stat.ctime_ns,
        stat.full_size,
        stat.full_mtime_ns,
        stat.full_dev,
        stat.full_ino,
        stat.full_ctime_ns,
        stat.full_tail_hash,
        stat.max_step_index,
        stat.stat_skip_ok,
    ])?;
    Ok(())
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
    local.collect_json(&encoded);
    copies.merge(&local);
    let record = local.matcher().scrub_json_value(&encoded, record);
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
        copies.collect_json(&value.to_string());
    }
}

fn clean_field(matcher: &crate::scrub::Matcher<'_>, value: &mut String) {
    if let std::borrow::Cow::Owned(clean) = matcher.scrub_cow(value) {
        *value = clean;
    }
}

fn clean_event(matcher: &crate::scrub::Matcher<'_>, event: &mut Event) {
    clean_field(matcher, &mut event.text);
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
        clean_field(matcher, v);
    }
    for (path, op) in &mut event.files {
        clean_field(matcher, path);
        clean_field(matcher, op);
    }
    for (name, path) in &mut event.skills {
        clean_field(matcher, name);
        if let Some(path) = path {
            clean_field(matcher, path);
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
    input_files(name, input, &mut event.files);
    if matches!(name, "Skill" | "skill" | "skill_view")
        && let Some(skill) = opt_s(input, "skill").or_else(|| opt_s(input, "name"))
    {
        event.skills.push((skill, opt_s(input, "path")));
    }
}

fn decode_json_string(raw: &str) -> String {
    if raw.starts_with('"')
        && let Ok(decoded) = serde_json::from_str::<String>(raw)
    {
        return decoded;
    }
    raw.to_owned()
}

fn input_files(name: &str, input: &Value, files: &mut Vec<(String, String)>) {
    let operation = match name.to_ascii_lowercase().as_str() {
        "read" | "read_file" | "view" => "read",
        "write" | "write_file" | "create_file" => "write",
        "edit" | "edit_file" | "patch" | "apply_patch" | "multiedit" => "edit",
        _ => "access",
    };
    for key in [
        "file_path",
        "filePath",
        "path",
        "filename",
        "Path",
        "TargetFile",
    ] {
        if let Some(path) = opt_s(input, key) {
            files.push((decode_json_string(&path), operation.to_owned()));
        }
    }
}

fn is_shell_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash"
            | "shell"
            | "exec_command"
            | "shell_command"
            | "local_shell"
            | "local_shell_call"
            | "run_command"
            | "run_terminal_cmd"
            | "terminal"
    )
}

fn shell_tool_commits(tool_name: &str, raw_input: &str) -> bool {
    if tool_name.eq_ignore_ascii_case("exec") {
        return match serde_json::from_str::<Value>(raw_input) {
            Ok(Value::Object(map)) => object_command_commits(&Value::Object(map)),
            Ok(Value::String(script)) => crate::evidence::exec_command(&script)
                .is_some_and(|cmd| shell_command_creates_commit(&cmd, 0)),
            Ok(_) => false,
            Err(_) => crate::evidence::exec_command(raw_input)
                .is_some_and(|cmd| shell_command_creates_commit(&cmd, 0)),
        };
    }
    if !is_shell_tool(tool_name) {
        return false;
    }
    match serde_json::from_str::<Value>(raw_input) {
        Ok(Value::Object(map)) => object_command_commits(&Value::Object(map)),
        Ok(Value::String(text)) => shell_command_creates_commit(&text, 0),
        Ok(Value::Array(items)) => argv_creates_commit(&items, 0),
        Ok(_) => false,
        Err(_) => shell_command_creates_commit(raw_input, 0),
    }
}

fn object_command_commits(value: &Value) -> bool {
    for key in ["command", "cmd", "CommandLine", "command_line", "script"] {
        match value.get(key) {
            Some(Value::String(text)) => return shell_command_creates_commit(text, 0),
            Some(Value::Array(items)) => return argv_creates_commit(items, 0),
            _ => {}
        }
    }
    if let Some(action) = value.get("action").filter(|v| v.is_object()) {
        return object_command_commits(action);
    }
    false
}

fn argv_creates_commit(items: &[Value], depth: usize) -> bool {
    let tokens: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    segment_creates_commit(&tokens, depth)
}

fn shell_command_creates_commit(command: &str, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    let mut segments = Vec::new();
    let mut chars = command.chars().peekable();
    scan_shell(&mut chars, false, &mut segments, 0, false);
    segments
        .iter()
        .any(|segment| segment_creates_commit(segment, depth))
}

fn read_backtick(chars: &mut Peekable<Chars<'_>>) -> String {
    let mut inner = String::new();
    while let Some(ch) = chars.next() {
        if ch == '`' {
            break;
        }
        if ch == '\\'
            && let Some(escaped) = chars.next()
        {
            if !matches!(escaped, '`' | '\\' | '$') {
                inner.push('\\');
            }
            inner.push(escaped);
            continue;
        }
        inner.push(ch);
    }
    inner
}

fn read_heredoc_delim(chars: &mut Peekable<Chars<'_>>) -> Option<(String, bool)> {
    let strip_tabs = if chars.peek() == Some(&'-') {
        chars.next();
        true
    } else {
        false
    };
    while matches!(chars.peek(), Some(' ' | '\t')) {
        chars.next();
    }
    let mut delim = String::new();
    let mut quote = None;
    while let Some(&c) = chars.peek() {
        if let Some(q) = quote {
            chars.next();
            if c == q {
                quote = None;
            } else {
                delim.push(c);
            }
        } else if c == '\'' || c == '"' {
            chars.next();
            quote = Some(c);
        } else if c == '\\' {
            chars.next();
            if let Some(escaped) = chars.next()
                && escaped != '\n'
            {
                delim.push(escaped);
            }
        } else if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')') {
            break;
        } else {
            chars.next();
            delim.push(c);
        }
    }
    (!delim.is_empty()).then_some((delim, strip_tabs))
}

fn skip_heredocs(chars: &mut Peekable<Chars<'_>>, heredocs: &mut Vec<(String, bool)>) {
    for (delim, strip_tabs) in heredocs.drain(..) {
        loop {
            let mut line = String::new();
            let mut saw_newline = false;
            for ch in chars.by_ref() {
                if ch == '\n' {
                    saw_newline = true;
                    break;
                }
                line.push(ch);
            }
            let trimmed = line.strip_suffix('\r').unwrap_or(&line);
            let candidate = if strip_tabs {
                trimmed.trim_start_matches('\t')
            } else {
                trimmed
            };
            if candidate == delim || !saw_newline {
                break;
            }
        }
    }
}

fn scan_shell(
    chars: &mut Peekable<Chars<'_>>,
    stop_on_rparen: bool,
    segments: &mut Vec<Vec<String>>,
    nest: usize,
    mark_outputs: bool,
) {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut active = false;
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let flush_token = |token: &mut String, active: &mut bool, tokens: &mut Vec<String>| {
        if *active {
            tokens.push(std::mem::take(token));
            *active = false;
        }
    };
    let flush_segment = |tokens: &mut Vec<String>, segments: &mut Vec<Vec<String>>| {
        if !tokens.is_empty() {
            segments.push(std::mem::take(tokens));
        }
    };
    while let Some(c) = chars.next() {
        match c {
            ')' if stop_on_rparen => {
                flush_token(&mut token, &mut active, &mut tokens);
                flush_segment(&mut tokens, segments);
                return;
            }
            '(' if stop_on_rparen => {
                flush_token(&mut token, &mut active, &mut tokens);
                flush_segment(&mut tokens, segments);
                if nest < 8 {
                    scan_shell(chars, true, segments, nest + 1, mark_outputs);
                }
            }
            '(' | ')' => {
                flush_token(&mut token, &mut active, &mut tokens);
                flush_segment(&mut tokens, segments);
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                active = true;
                if nest < 8 {
                    scan_shell(chars, true, segments, nest + 1, mark_outputs);
                }
            }
            '`' => {
                active = true;
                let inner = read_backtick(chars);
                if nest < 8 {
                    let mut sub = inner.chars().peekable();
                    scan_shell(&mut sub, false, segments, nest + 1, mark_outputs);
                }
            }
            '\'' => {
                active = true;
                for ch in chars.by_ref() {
                    if ch == '\'' {
                        break;
                    }
                    token.push(ch);
                }
            }
            '"' => {
                active = true;
                while let Some(ch) = chars.next() {
                    match ch {
                        '"' => break,
                        '\\' => {
                            if let Some(escaped) = chars.next()
                                && escaped != '\n'
                            {
                                token.push(escaped);
                            }
                        }
                        '$' if chars.peek() == Some(&'(') => {
                            chars.next();
                            if nest < 8 {
                                scan_shell(chars, true, segments, nest + 1, mark_outputs);
                            }
                        }
                        '`' => {
                            let inner = read_backtick(chars);
                            if nest < 8 {
                                let mut sub = inner.chars().peekable();
                                scan_shell(&mut sub, false, segments, nest + 1, mark_outputs);
                            }
                        }
                        other => token.push(other),
                    }
                }
            }
            '\\' => {
                if let Some(escaped) = chars.next()
                    && escaped != '\n'
                {
                    token.push(escaped);
                    active = true;
                }
            }
            '#' if !active => {
                while let Some(&next) = chars.peek() {
                    if next == '\n' {
                        break;
                    }
                    chars.next();
                }
            }
            '<' => {
                if chars.peek() == Some(&'<') {
                    chars.next();
                    if chars.peek() == Some(&'<') {
                        chars.next();
                        flush_token(&mut token, &mut active, &mut tokens);
                    } else {
                        flush_token(&mut token, &mut active, &mut tokens);
                        if let Some(spec) = read_heredoc_delim(chars) {
                            heredocs.push(spec);
                        }
                    }
                } else {
                    flush_token(&mut token, &mut active, &mut tokens);
                }
            }
            '>' => {
                if active && token.bytes().all(|b| b.is_ascii_digit()) {
                    token.clear();
                    active = false;
                } else {
                    flush_token(&mut token, &mut active, &mut tokens);
                }
                if mark_outputs && chars.peek() != Some(&'&') {
                    tokens.push(">".to_owned());
                }
                if chars.peek() == Some(&'&') {
                    chars.next();
                    while chars
                        .peek()
                        .is_some_and(|ch| ch.is_ascii_digit() || *ch == '-')
                    {
                        chars.next();
                    }
                } else if matches!(chars.peek(), Some('>' | '|')) {
                    chars.next();
                }
            }
            ';' | '&' | '|' | '\n' => {
                flush_token(&mut token, &mut active, &mut tokens);
                flush_segment(&mut tokens, segments);
                if (c == '&' && chars.peek() == Some(&'&'))
                    || (c == '|' && matches!(chars.peek(), Some('|' | '&')))
                {
                    chars.next();
                } else if c == '\n' && !heredocs.is_empty() {
                    skip_heredocs(chars, &mut heredocs);
                }
            }
            c if c.is_whitespace() => {
                flush_token(&mut token, &mut active, &mut tokens);
            }
            other => {
                token.push(other);
                active = true;
            }
        }
    }
    flush_token(&mut token, &mut active, &mut tokens);
    flush_segment(&mut tokens, segments);
}

fn is_env_assignment(token: &str) -> bool {
    token.split_once('=').is_some_and(|(key, _)| {
        key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn command_basename(token: &str) -> &str {
    let name = token.rsplit(['/', '\\']).next().unwrap_or(token);
    name.strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name)
}

fn segment_creates_commit(tokens: &[String], depth: usize) -> bool {
    let mut i = 0;
    loop {
        let Some(tok) = tokens.get(i).map(String::as_str) else {
            return false;
        };
        if is_env_assignment(tok)
            || matches!(
                tok,
                "if" | "then"
                    | "elif"
                    | "else"
                    | "do"
                    | "while"
                    | "until"
                    | "!"
                    | "{"
                    | "time"
                    | "command"
                    | "builtin"
                    | "nohup"
            )
        {
            i += 1;
            continue;
        }
        if command_basename(tok) == "env" {
            i += 1;
            while let Some(arg) = tokens.get(i).map(String::as_str) {
                if matches!(arg, "-u" | "--unset" | "-C" | "--chdir") {
                    i += 2;
                } else if arg == "--" {
                    i += 1;
                    break;
                } else if arg.starts_with('-') || is_env_assignment(arg) {
                    i += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        break;
    }
    let Some(cmd) = tokens.get(i).map(|t| command_basename(t)) else {
        return false;
    };
    if cmd.eq_ignore_ascii_case("git") {
        return git_subcommand_creates_commit(&tokens[i + 1..]);
    }
    if matches!(cmd, "bash" | "sh" | "zsh" | "dash" | "ksh") {
        let mut j = i + 1;
        while let Some(arg) = tokens.get(j).map(String::as_str) {
            if arg == "--" {
                break;
            }
            if matches!(arg, "-o" | "+o") {
                j += 2;
                continue;
            }
            if arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('c') {
                if let Some(script) = tokens.get(j + 1) {
                    return shell_command_creates_commit(script, depth + 1);
                }
                break;
            }
            if !arg.starts_with('-') {
                break;
            }
            j += 1;
        }
    } else if cmd.eq_ignore_ascii_case("pwsh") || cmd.eq_ignore_ascii_case("powershell") {
        let mut j = i + 1;
        while let Some(arg) = tokens.get(j).map(String::as_str) {
            if arg.eq_ignore_ascii_case("-c") || arg.eq_ignore_ascii_case("-command") {
                if let Some(script) = tokens.get(j + 1) {
                    return shell_command_creates_commit(script, depth + 1);
                }
                break;
            }
            j += 1;
        }
    } else if cmd.eq_ignore_ascii_case("cmd") {
        let mut j = i + 1;
        while let Some(arg) = tokens.get(j).map(String::as_str) {
            if arg.eq_ignore_ascii_case("/c") {
                if let Some(script) = tokens.get(j + 1) {
                    return shell_command_creates_commit(script, depth + 1);
                }
                break;
            }
            j += 1;
        }
    }
    false
}

fn git_subcommand_creates_commit(args: &[String]) -> bool {
    let mut i = 0;
    while let Some(arg) = args.get(i).map(String::as_str) {
        if matches!(
            arg,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--super-prefix"
                | "--config-env"
        ) {
            if i + 1 >= args.len() {
                return false;
            }
            i += 2;
        } else if arg.starts_with("-C")
            || arg.starts_with("-c")
            || arg.starts_with("--git-dir=")
            || arg.starts_with("--work-tree=")
            || arg.starts_with("--namespace=")
            || arg.starts_with("--super-prefix=")
            || arg.starts_with("--config-env=")
            || arg.starts_with("--exec-path=")
            || matches!(
                arg,
                "-p" | "--paginate"
                    | "-P"
                    | "--no-pager"
                    | "--no-replace-objects"
                    | "--bare"
                    | "--literal-pathspecs"
                    | "--glob-pathspecs"
                    | "--noglob-pathspecs"
                    | "--icase-pathspecs"
                    | "--no-optional-locks"
                    | "--no-lazy-fetch"
                    | "--no-advice"
            )
        {
            i += 1;
        } else if arg.starts_with('-') {
            return false;
        } else {
            return match arg {
                "commit" => !commit_is_dry_run(&args[i + 1..]),
                "merge" | "cherry-pick" | "revert" | "am" => {
                    !non_committing_git_flags(arg, &args[i + 1..])
                }
                _ => false,
            };
        }
    }
    false
}

fn commit_is_dry_run(args: &[String]) -> bool {
    let mut j = 0;
    while let Some(arg) = args.get(j).map(String::as_str) {
        if arg == "--" {
            break;
        }
        if matches!(
            arg,
            "-m" | "--message"
                | "-F"
                | "--file"
                | "-C"
                | "--reuse-message"
                | "-c"
                | "--reedit-message"
                | "--fixup"
                | "--squash"
                | "-t"
                | "--template"
                | "--author"
                | "--date"
                | "--cleanup"
                | "--trailer"
                | "--pathspec-from-file"
        ) {
            j += 2;
            continue;
        }
        if matches!(
            arg,
            "--dry-run" | "--short" | "--porcelain" | "--long" | "-h" | "--help"
        ) {
            return true;
        }
        j += 1;
    }
    false
}

fn non_committing_git_flags(subcommand: &str, args: &[String]) -> bool {
    let mut j = 0;
    while let Some(arg) = args.get(j).map(String::as_str) {
        if arg == "--" {
            break;
        }
        let takes_value = match subcommand {
            "merge" => matches!(
                arg,
                "-m" | "-F"
                    | "--file"
                    | "-s"
                    | "--strategy"
                    | "-X"
                    | "--strategy-option"
                    | "--cleanup"
                    | "--into-name"
            ),
            "cherry-pick" | "revert" => matches!(
                arg,
                "-m" | "--mainline" | "--strategy" | "-X" | "--strategy-option" | "--cleanup"
            ),
            "am" => matches!(
                arg,
                "--whitespace"
                    | "--directory"
                    | "--exclude"
                    | "--include"
                    | "--patch-format"
                    | "--quoted-cr"
                    | "--empty"
            ),
            _ => false,
        };
        if takes_value {
            j += 2;
            continue;
        }
        if matches!(arg, "--no-commit" | "--abort" | "--quit" | "-h" | "--help")
            || (matches!(subcommand, "cherry-pick" | "revert") && arg == "-n")
        {
            return true;
        }
        j += 1;
    }
    false
}

fn extract_commit_shas(text: &str) -> Vec<String> {
    static COMMIT_LINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\[(?:detached HEAD|[^\]\s]+)(?: \(root-commit\))? ([0-9a-fA-F]{7,40})\]")
            .unwrap()
    });
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(caps) = COMMIT_LINE.captures(line) {
            out.push(caps[1].to_ascii_lowercase());
        }
    }
    out
}

fn skill_name(path: &str) -> Option<&str> {
    let mut parts = path.rsplit(['/', '\\']);
    if parts.next()? != "SKILL.md" {
        return None;
    }
    parts
        .next()
        .filter(|name| !matches!(*name, "" | "." | ".." | "~"))
}

fn shell_skill_paths(command: &Value, paths: &mut Vec<String>, depth: usize) {
    if depth > 4 {
        return;
    }
    let mut segments = Vec::new();
    match command {
        Value::Object(_) => {
            if let Some(cmd) = [
                "command",
                "cmd",
                "CommandLine",
                "command_line",
                "script",
                "action",
            ]
            .iter()
            .find_map(|key| command.get(key))
            {
                shell_skill_paths(cmd, paths, depth + 1);
            }
            return;
        }
        Value::Array(argv) => segments.push(
            argv.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        ),
        Value::String(cmd) => {
            let decoded = decode_json_string(cmd);
            scan_shell(
                &mut decoded.chars().peekable(),
                false,
                &mut segments,
                0,
                true,
            )
        }
        _ => return,
    }
    for segment in segments {
        let Some((tool, args)) = segment.split_first() else {
            continue;
        };
        let name = command_basename(tool).to_ascii_lowercase();
        if matches!(name.as_str(), "sh" | "bash" | "zsh" | "pwsh" | "powershell") {
            if let Some(cmd) = args
                .windows(2)
                .find(|w| matches!(w[0].as_str(), "-c" | "-lc" | "-Command"))
            {
                shell_skill_paths(&Value::String(cmd[1].clone()), paths, depth + 1);
            }
            continue;
        }
        if !matches!(
            name.as_str(),
            "cat" | "sed" | "head" | "tail" | "bat" | "less" | "open" | "read_text" | "get-content"
        ) || (name == "sed"
            && args
                .iter()
                .any(|arg| arg.starts_with("-i") || arg.starts_with("--in-place")))
        {
            continue;
        }
        for (i, path) in args.iter().enumerate() {
            if !path.starts_with('-')
                && !path.contains('=')
                && skill_name(path).is_some()
                && (i == 0 || args[i - 1] != ">")
            {
                paths.push(path.clone());
            }
        }
    }
}

#[derive(Default)]
struct ToolEvidence {
    creates_commit: bool,
    reads: Vec<String>,
    shell: bool,
}

impl ToolEvidence {
    fn new(name: &str, raw: &str) -> Self {
        let exec = name.eq_ignore_ascii_case("exec");
        let mut evidence = Self {
            creates_commit: shell_tool_commits(name, raw),
            shell: exec || is_shell_tool(name),
            reads: Vec::new(),
        };
        if !raw.contains("SKILL.md") {
            return evidence;
        }
        let input = serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()));
        if evidence.shell {
            let command = if exec
                && let Some(script) = input.as_str()
                && let Some(cmd) = crate::evidence::exec_command(script)
            {
                Value::String(cmd)
            } else {
                input
            };
            shell_skill_paths(&command, &mut evidence.reads, 0);
        } else {
            let mut files = Vec::new();
            input_files(name, &input, &mut files);
            evidence
                .reads
                .extend(files.into_iter().filter_map(|(path, op)| {
                    (op == "read" && skill_name(&path).is_some()).then_some(path)
                }));
        }
        evidence
    }
}

struct SessionWriter<'a> {
    tx: &'a Connection,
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
    append: bool,
    unparsed_deliveries: i64,
    tool_calls: HashMap<String, ToolEvidence>,
    pending_ag_calls: VecDeque<String>,
}

fn ag_step_prefix(id: &str) -> Option<&str> {
    id.split_once(':').map(|(step, _)| step)
}

impl SessionWriter<'_> {
    fn tool_evidence(&mut self, call_id: &str) -> Result<ToolEvidence> {
        if let Some(call) = self.tool_calls.get_mut(call_id) {
            return Ok(ToolEvidence {
                creates_commit: call.creates_commit,
                shell: call.shell,
                reads: std::mem::take(&mut call.reads),
            });
        }
        if !self.append {
            return Ok(ToolEvidence::default());
        }
        let found: Option<(String, String)> = self
            .tx
            .prepare_cached(
                "SELECT coalesce(tool_name,''),coalesce(tool_input,'') FROM events
                 WHERE session_id=?1 AND host=?2 AND tool_use_id=?3 AND role='tool_use'
                 ORDER BY seq DESC LIMIT 1",
            )?
            .query_row(params![self.session_id, self.host, call_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let mut call = found
            .map(|(name, input)| ToolEvidence::new(&name, &input))
            .unwrap_or_default();
        if !call.reads.is_empty()
            && self
                .tx
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM events e JOIN session_skills k USING(event_key)
             WHERE e.session_id=?1 AND e.host=?2 AND e.tool_use_id=?3 AND e.role='tool_result'
             AND k.source IN ('file_read','shell_read'))",
                )?
                .query_row(params![self.session_id, self.host, call_id], |row| {
                    row.get::<_, bool>(0)
                })?
        {
            call.reads.clear();
        }
        self.tool_calls.insert(
            call_id.to_owned(),
            ToolEvidence {
                creates_commit: call.creates_commit,
                ..Default::default()
            },
        );
        Ok(call)
    }

    fn next_pending_ag_call(&mut self) -> Result<Option<String>> {
        if let Some(id) = self.pending_ag_calls.pop_front() {
            return Ok(Some(id));
        }
        if !self.append {
            return Ok(None);
        }
        let latest: Option<String> = self
            .tx
            .prepare_cached(
                "SELECT e.tool_use_id FROM events e
                 WHERE e.session_id=?1 AND e.host=?2 AND e.role='tool_use'
                   AND e.tool_use_id IS NOT NULL AND e.tool_use_id <> ''
                   AND e.seq < ?3
                   AND NOT EXISTS (
                       SELECT 1 FROM events p
                       WHERE p.session_id=e.session_id AND p.host=e.host
                         AND p.role='prompt' AND p.seq > e.seq AND p.seq < ?3
                   )
                 ORDER BY e.seq DESC LIMIT 1",
            )?
            .query_row(params![self.session_id, self.host, self.seq], |row| {
                row.get(0)
            })
            .optional()?;
        let Some(latest_id) = latest else {
            return Ok(None);
        };
        let found: Option<String> = if let Some(step) = ag_step_prefix(&latest_id) {
            let prefix = format!("{step}:");
            self.tx
                .prepare_cached(
                    "SELECT e.tool_use_id FROM events e
                     WHERE e.session_id=?1 AND e.host=?2 AND e.role='tool_use'
                       AND e.seq < ?3
                       AND substr(e.tool_use_id, 1, length(?4)) = ?4
                       AND NOT EXISTS (
                           SELECT 1 FROM events r
                           WHERE r.session_id=e.session_id AND r.host=e.host
                             AND r.role='tool_result' AND r.tool_use_id=e.tool_use_id
                       )
                     ORDER BY e.seq ASC LIMIT 1",
                )?
                .query_row(
                    params![self.session_id, self.host, self.seq, prefix],
                    |row| row.get(0),
                )
                .optional()?
        } else {
            self.tx
                .prepare_cached(
                    "SELECT e.tool_use_id FROM events e
                     WHERE e.session_id=?1 AND e.host=?2 AND e.role='tool_use'
                       AND e.tool_use_id=?3
                       AND NOT EXISTS (
                           SELECT 1 FROM events r
                           WHERE r.session_id=e.session_id AND r.host=e.host
                             AND r.role='tool_result' AND r.tool_use_id=e.tool_use_id
                       )
                     LIMIT 1",
                )?
                .query_row(params![self.session_id, self.host, latest_id], |row| {
                    row.get(0)
                })
                .optional()?
        };
        Ok(found)
    }

    fn record_skill(&self, key: &str, skill: &str, path: &str, source: &str) -> Result<()> {
        self.tx
            .prepare_cached("INSERT OR IGNORE INTO session_skills VALUES(?,?,?,?,?,?)")?
            .execute(params![
                key,
                self.session_id,
                self.scope,
                skill,
                path,
                source
            ])?;
        Ok(())
    }

    fn call_has_commit(&self, call_id: &str, sha: &str) -> Result<bool> {
        let found: Option<i64> = self
            .tx
            .prepare_cached(
                "SELECT 1 FROM events e
                 JOIN session_commits c ON c.event_key = e.event_key
                 WHERE e.session_id = ?1 AND e.host = ?2 AND e.tool_use_id = ?3
                   AND (c.sha = ?4
                        OR (length(c.sha) IN (40, 64) AND length(?4) < length(c.sha) AND substr(c.sha, 1, length(?4)) = ?4))
                 LIMIT 1",
            )?
            .query_row(params![self.session_id, self.host, call_id, sha], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(found.is_some())
    }

    fn record(&mut self, mut event: Event, native: &str, block: usize) -> Result<()> {
        let adapter_skills = event.skills.len();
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
        let mut call_id = event.tool_use_id.or(event.id);
        if self.harness == "antigravity" {
            if role == "prompt" {
                self.pending_ag_calls.clear();
            } else if role == "tool_result" {
                if call_id.is_none() {
                    call_id = self.next_pending_ag_call()?;
                } else if let Some(id) = call_id.as_deref() {
                    self.pending_ag_calls.retain(|pending| pending != id);
                }
            }
        }
        let tool_input = event.input.as_ref().map(value_text);
        let inserted = self.tx.prepare_cached(
            "INSERT INTO events(event_key,session_id,host,seq,ts,role,kind,tool_name,tool_use_id,is_error,exit_code,duration_ms,model,phase,text,tool_input,blob_omitted,scope)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(event_key) DO NOTHING"
        )?.execute(params![key,self.session_id,self.host,self.seq,ts,role,kind,event.name,call_id,
            event.error,event.exit_code,event.duration_ms,event.model,event.phase,event.text,
            tool_input,event.blob_omitted,self.scope])?;
        if inserted == 0 {
            return Ok(());
        }
        self.seq += 1;
        self.counts[0] = self.counts[0].saturating_add(event.input_tokens);
        self.counts[1] = self.counts[1].saturating_add(event.output_tokens);
        if role == "tool_use"
            && let Some(id) = call_id.as_deref().filter(|id| !id.is_empty())
        {
            let evidence = event
                .name
                .as_deref()
                .zip(tool_input.as_deref())
                .map(|(name, input)| ToolEvidence::new(name, input))
                .unwrap_or_default();
            self.tool_calls.insert(id.to_owned(), evidence);
            if self.harness == "antigravity" {
                if let Some(step) = ag_step_prefix(id)
                    && self
                        .pending_ag_calls
                        .front()
                        .and_then(|first| ag_step_prefix(first))
                        != Some(step)
                {
                    self.pending_ag_calls.clear();
                }
                self.pending_ag_calls.push_back(id.to_owned());
            }
        }
        for (path, op) in event.files {
            self.tx
                .prepare_cached("INSERT OR IGNORE INTO session_files VALUES(?,?,?,?,?)")?
                .execute(params![key, self.session_id, self.scope, path, op])?;
        }
        for (index, (skill, path)) in event.skills.into_iter().enumerate() {
            let source = if index < adapter_skills {
                "adapter"
            } else {
                "tool"
            };
            self.record_skill(&key, &skill, path.as_deref().unwrap_or_default(), source)?;
        }
        let mut git_sha = None;
        if let Some(git) = &event.git
            && let Some(commit) = opt_s(&git["commit"], "sha")
            && (7..=64).contains(&commit.len())
            && commit.bytes().all(|c| c.is_ascii_hexdigit())
        {
            let normalized = commit.to_ascii_lowercase();
            let already_linked = match call_id.as_deref().filter(|id| !id.is_empty()) {
                Some(id) => self.call_has_commit(id, &normalized)?,
                None => false,
            };
            if !already_linked {
                self.tx
                    .prepare_cached("INSERT OR IGNORE INTO session_commits VALUES(?,?,?,?)")?
                    .execute(params![key, self.session_id, self.scope, &normalized])?;
            }
            git_sha = Some(normalized);
        }
        if role == "tool_result"
            && !event.error
            && !event.incomplete
            && event.exit_code.unwrap_or(0) == 0
            && let Some(id) = call_id.as_deref().filter(|id| !id.is_empty())
        {
            let evidence = self.tool_evidence(id)?;
            let source = if evidence.shell {
                "shell_read"
            } else {
                "file_read"
            };
            for path in evidence.reads {
                if let Some(skill) = skill_name(&path) {
                    self.record_skill(&key, skill, &path, source)?;
                }
            }
            if !evidence.creates_commit {
                return Ok(());
            }
            for sha in extract_commit_shas(&event.text) {
                if git_sha.as_deref().is_some_and(|full| {
                    full == sha || (matches!(full.len(), 40 | 64) && full.starts_with(&sha))
                }) || self.call_has_commit(id, &sha)?
                {
                    continue;
                }
                self.tx
                    .prepare_cached("INSERT OR IGNORE INTO session_commits VALUES(?,?,?,?)")?
                    .execute(params![key, self.session_id, self.scope, sha])?;
            }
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
    if events.is_empty() {
        return Ok(());
    }
    let mut copies = CopySet::default();
    copies.merge(&writer.metadata_copies);
    for event in &events {
        collect_event(&mut copies, event);
    }
    metadata_copies.merge(&copies);
    let matcher = copies.matcher();
    for (block, event) in events.iter_mut().enumerate() {
        clean_event(&matcher, event);
        writer.record(std::mem::take(event), native, block)?;
    }
    Ok(())
}

fn digest_window(window: &[u8]) -> String {
    sha256_hex(&window[window.len().saturating_sub(TAIL as usize)..])
}

struct FullExpand<'a> {
    path: Option<&'a Path>,
    tail: Option<&'a HashMap<i64, Value>>,
    expected_hash: Option<&'a str>,
    max_step_index: Option<i64>,
}

type FullStat = (FileStamp, Option<String>);

struct StreamedLines {
    mark: Watermark,
    max_step_index: Option<i64>,
    full_stat: Option<FullStat>,
}

fn read_full_snapshot(
    ctx: &Context,
    full_path: &Path,
    load_steps: bool,
) -> Result<(HashMap<i64, Value>, FileStamp, String)> {
    let file = File::open(full_path)?;
    let mut stamp = file_stamp(&file.metadata()?);
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut steps = HashMap::new();
    let mut line = Vec::new();
    let mut consumed = 0u64;
    let mut verified = true;
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        hasher.update(&line);
        let offset = consumed;
        consumed += n as u64;
        let terminated = line.ends_with(b"\n");
        if !terminated {
            verified = false;
        }
        if load_steps {
            match jsonl::decode(&line) {
                Ok(record) => {
                    if let Some(idx) = record["step_index"].as_i64() {
                        steps.insert(idx, record);
                    }
                }
                Err(_) if line.iter().all(u8::is_ascii_whitespace) => {}
                Err(_) => {
                    verified = false;
                    if terminated {
                        ctx.malformed_record(
                            Some("antigravity"),
                            full_path,
                            offset,
                            "malformed JSONL record",
                        );
                    }
                }
            }
        } else if !line.iter().all(u8::is_ascii_whitespace) && jsonl::validate(&line).is_err() {
            verified = false;
        }
    }
    let end_stamp = file_stamp(&reader.into_inner().metadata()?);
    if consumed != stamp.size || stamp != end_stamp {
        verified = false;
        stamp.size = consumed;
    }
    let digest = format!("{:x}", hasher.finalize());
    let tagged = format!("{}:{digest}", if verified { "f" } else { "u" });
    Ok((steps, stamp, tagged))
}

fn stream_lines(
    ctx: &Context,
    writer: &mut SessionWriter<'_>,
    mut reader: Box<dyn BufRead>,
    mut expand: FullExpand<'_>,
    mut mark: Watermark,
    mut window: Vec<u8>,
    metadata_copies: &mut CopySet,
) -> Result<Option<StreamedLines>> {
    let mut full_snapshot: Option<(HashMap<i64, Value>, FileStamp, String)> = None;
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
                if writer.harness == "claude" && claude::unparsed_delivery(&record) {
                    writer.unparsed_deliveries += 1;
                }
                if writer.harness == "antigravity"
                    && let Some(idx) = record["step_index"].as_i64()
                {
                    expand.max_step_index = Some(expand.max_step_index.map_or(idx, |m| m.max(idx)));
                }
                let id = if writer.harness == "claude" {
                    opt_s(&record, "uuid")
                } else {
                    opt_s(&record, "id")
                };
                let native = id.unwrap_or_else(|| format!("byte:{offset}"));
                let record = if let Some(full_path) = expand.path
                    && antigravity::needs_expansion(&record)
                {
                    if let Some(tail_steps) = expand.tail {
                        let Some(idx) = record["step_index"].as_i64() else {
                            return Ok(None);
                        };
                        if !tail_steps.contains_key(&idx) {
                            return Ok(None);
                        }
                        antigravity::expand_step_from_map(tail_steps, record)
                    } else {
                        if full_snapshot.is_none() {
                            let (steps, st, tagged) = read_full_snapshot(ctx, full_path, true)?;
                            if expand
                                .expected_hash
                                .is_some_and(|want| want != tagged.as_str())
                            {
                                return Ok(None);
                            }
                            full_snapshot = Some((steps, st, tagged));
                        }
                        antigravity::expand_step_from_map(
                            &full_snapshot.as_ref().unwrap().0,
                            record,
                        )
                    }
                } else {
                    record
                };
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
    let full_stat = full_snapshot.map(|(_, st, hash)| (st, Some(hash)));
    Ok(Some(StreamedLines {
        mark,
        max_step_index: expand.max_step_index,
        full_stat,
    }))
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
    Ok(sha256_hex(version.to_string().as_bytes()))
}

fn delivery_gaps(con: &Connection, host: &str, seen: &HashSet<String>) -> Result<i64> {
    let mut query = con
        .prepare("SELECT key, CAST(value AS INTEGER) FROM meta WHERE key GLOB 'delivery_gap:*'")?;
    let counters = query
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    if counters.is_empty() {
        return Ok(0);
    }
    Ok(seen
        .iter()
        .filter_map(|id| {
            let id = crate::scrub::scrub(id);
            counters.get(&format!("delivery_gap:{host}:{id}"))
        })
        .sum())
}

fn revision_matches(old_version: &str, revision: &str, harness: &str) -> bool {
    let old_prefix = old_version
        .rsplit_once(':')
        .map_or("", |(prefix, _)| prefix);
    let want = revision.trim_end_matches(':');
    if old_prefix == want {
        return true;
    }
    harness == "antigravity" && want == "expanded" && old_prefix.starts_with("expanded:")
}

fn version_matches(old_version: &str, revision: &str, base_version: &str, harness: &str) -> bool {
    if old_version.len() == revision.len() + base_version.len()
        && old_version.starts_with(revision)
        && old_version.ends_with(base_version)
    {
        return true;
    }
    if harness == "antigravity"
        && revision == "expanded:"
        && let Some(rest) = old_version.strip_prefix("expanded:")
        && let Some((_, old_base)) = rest.split_once(':')
    {
        return old_base == base_version;
    }
    false
}

fn legacy_full_hash(old_version: &str) -> Option<&str> {
    let rest = old_version.strip_prefix("expanded:")?;
    let (hash, _) = rest.split_once(':')?;
    (!hash.is_empty()).then_some(hash)
}

fn file_tail_hash(path: &Path, offset: u64) -> Result<String> {
    let mut file = File::open(path)?;
    Ok(sha256_hex(&tail(&mut file, offset)?))
}

fn file_sha256(path: &Path) -> Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, format!("{:x}", hasher.finalize())))
}

fn stamp_changed_at_same_size(stamp: &FileStamp, stat: Option<&SourceStat>) -> bool {
    let Some(prev) = stat else {
        return false;
    };
    let Ok(size_i64) = i64::try_from(stamp.size) else {
        return true;
    };
    if prev.size != size_i64 {
        return false;
    }
    prev.mtime_ns != stamp.mtime_ns || prev.ino != stamp.ino || prev.ctime_ns != stamp.ctime_ns
}

fn identity_changed(stamp: &FileStamp, stat: Option<&SourceStat>) -> bool {
    stat.is_some_and(|prev| prev.ino != stamp.ino)
}

struct FullAppend {
    steps: HashMap<i64, Value>,
    stamp: FileStamp,
    tail_hash: Option<String>,
    prev_max_step: i64,
}

enum FullState {
    None,
    Unchanged {
        stamp: FileStamp,
        tail_hash: Option<String>,
        max_step: Option<i64>,
    },
    Appended(FullAppend),
    Replaced,
}

fn read_full_append(
    full: &Path,
    prev_size: u64,
    prev_sha256: &str,
    prev_max_step: i64,
) -> Result<Option<FullAppend>> {
    let file = File::open(full)?;
    let stamp_start = file_stamp(&file.metadata()?);
    if stamp_start.size <= prev_size {
        return Ok(None);
    }
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut remaining = prev_size;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = reader.read(&mut buf[..want])?;
        if n == 0 {
            return Ok(None);
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    if format!("{:x}", hasher.clone().finalize()) != prev_sha256 {
        return Ok(None);
    }
    let mut steps = HashMap::new();
    let mut line = Vec::new();
    let mut consumed = prev_size;
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            return Ok(None);
        }
        hasher.update(&line);
        match jsonl::decode(&line) {
            Ok(record) => {
                let Some(idx) = record["step_index"].as_i64() else {
                    return Ok(None);
                };
                if idx <= prev_max_step {
                    return Ok(None);
                }
                steps.insert(idx, record);
            }
            Err(_) if line.iter().all(u8::is_ascii_whitespace) => {}
            Err(_) => return Ok(None),
        }
        consumed += n as u64;
    }
    let stamp_end = file_stamp(&reader.into_inner().metadata()?);
    if consumed != stamp_start.size || stamp_start != stamp_end {
        return Ok(None);
    }
    let tail_hash = Some(format!("f:{:x}", hasher.finalize()));
    Ok(Some(FullAppend {
        steps,
        stamp: stamp_end,
        tail_hash,
        prev_max_step,
    }))
}

fn check_full_steps(
    ctx: &Context,
    full_path: &Path,
    old: &Watermark,
    stat: Option<&SourceStat>,
    racy_cutoff_ns: i64,
) -> Result<FullState> {
    let meta = full_path.metadata()?;
    let stamp = file_stamp(&meta);
    if let Some(stat) = stat
        && let (Some(fs), Some(fm), Some(_), Some(fi), Some(fc)) = (
            stat.full_size,
            stat.full_mtime_ns,
            stat.full_dev,
            stat.full_ino,
            stat.full_ctime_ns,
        )
    {
        if stamp_matches_clean(&stamp, (fs, fm, fi, fc), racy_cutoff_ns)
            && stat
                .full_tail_hash
                .as_deref()
                .is_some_and(|h| h.starts_with("f:") || h.starts_with("u:"))
        {
            return Ok(FullState::Unchanged {
                stamp,
                tail_hash: stat.full_tail_hash.clone(),
                max_step: stat.max_step_index,
            });
        }
        if fs >= 0
            && let Some(prev_hash) = stat.full_tail_hash.as_deref()
        {
            let prev_size_u64 = fs as u64;
            let raw_prev = prev_hash
                .strip_prefix("f:")
                .or_else(|| prev_hash.strip_prefix("u:"));
            if prev_size_u64 == stamp.size {
                if fm == stamp.mtime_ns
                    && fi == stamp.ino
                    && fc == stamp.ctime_ns
                    && raw_prev.is_some_and(|raw| {
                        file_sha256(full_path).is_ok_and(|(sz, cur)| sz == stamp.size && cur == raw)
                    })
                {
                    return Ok(FullState::Unchanged {
                        stamp,
                        tail_hash: Some(prev_hash.to_owned()),
                        max_step: stat.max_step_index,
                    });
                }
                return Ok(FullState::Replaced);
            }
            if prev_size_u64 < stamp.size
                && fi == stamp.ino
                && let Some(verified_hash) = prev_hash.strip_prefix("f:")
                && let Some(prev_max) = stat.max_step_index
                && let Some(appended) =
                    read_full_append(full_path, prev_size_u64, verified_hash, prev_max)?
            {
                return Ok(FullState::Appended(appended));
            }
            return Ok(FullState::Replaced);
        }
    }
    if let Some(old_hash) = legacy_full_hash(&old.version)
        && latest_source(&Value::Null, Some(full_path))? == old_hash
    {
        let (_, fstamp, tagged) = read_full_snapshot(ctx, full_path, false)?;
        if fstamp.size == stamp.size && tagged.starts_with("f:") {
            return Ok(FullState::Unchanged {
                stamp: fstamp,
                tail_hash: Some(tagged),
                max_step: None,
            });
        }
    }
    Ok(FullState::Replaced)
}

struct PreparedSession {
    session_id: String,
    key: String,
    mode: &'static str,
    transcript: Option<PathBuf>,
    full_steps: Option<PathBuf>,
    full_tail: Option<HashMap<i64, Value>>,
    version: String,
    started_at: Option<String>,
    previous: Option<String>,
    old: Option<Watermark>,
    file: Option<File>,
    stamp: FileStamp,
    row_stamp: Option<FileStamp>,
    compressed_tail: String,
    window: Vec<u8>,
    append: bool,
    full_stat: Option<(FileStamp, Option<String>)>,
    prev_max_step: Option<i64>,
}

enum PrepareOutcome {
    Skip,
    Ready(Box<PreparedSession>),
    SnapshotMismatch,
}

struct PendingStat {
    key: String,
    expected_mark: Watermark,
    expected_stat: Option<SourceStat>,
    new_stat: SourceStat,
}

struct ReplayBudget {
    started: Instant,
    limit: Duration,
    pending: usize,
}

enum FastDecision {
    Skip(Option<Box<PendingStat>>),
    NeedsWrite { force_full: bool },
}

fn scrubbed_scope_fields(row: &Session) -> (Option<String>, Option<String>) {
    let mut metadata_copies = CopySet::default();
    let mut metadata = row.clone();
    omit_blobs(&mut metadata);
    metadata_copies.collect_json(&metadata.to_string());
    let fields = metadata_copies.matcher().value(&metadata);
    (opt_s(&fields, "cwd"), opt_s(&fields, "branch"))
}

fn session_scope_fields_stale(
    con: &Connection,
    cache: &SyncCache,
    cached: &CachedSource,
    session_id: &str,
    host: &str,
    row: &Session,
) -> Result<bool> {
    let (session_host, db_cwd, db_branch) = if cache.has_scope_fields {
        (
            cached.session_host.clone(),
            cached.cwd.clone(),
            cached.branch.clone(),
        )
    } else {
        let found: Option<(String, Option<String>, Option<String>)> = con
            .prepare_cached("SELECT host,cwd,branch FROM sessions WHERE session_id=?")?
            .query_row([session_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        match found {
            Some((h, c, b)) => (Some(h), c, b),
            None => (None, None, None),
        }
    };
    let Some(sess_host) = session_host.as_deref() else {
        return Ok(true);
    };
    if sess_host != host {
        return Ok(false);
    }
    if db_cwd
        .as_deref()
        .is_some_and(|v| v.contains("[LORE-REDACTED:"))
        || db_branch
            .as_deref()
            .is_some_and(|v| v.contains("[LORE-REDACTED:"))
    {
        return Ok(false);
    }
    let (want_cwd, want_branch) = scrubbed_scope_fields(row);
    Ok(db_cwd != want_cwd || db_branch != want_branch)
}

#[allow(clippy::too_many_arguments)]
fn check_fast_skip(
    ctx: &Context,
    con: &Connection,
    cache: &SyncCache,
    harness: &str,
    row: &Session,
    host: &str,
    scope: &str,
    full: bool,
    replay: &mut ReplayBudget,
    had_diag: bool,
    row_stamp: Option<FileStamp>,
) -> Result<FastDecision> {
    let raw_id = s(row, "id");
    if raw_id.is_empty() {
        return Ok(FastDecision::Skip(None));
    }
    if full {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    let session_id = crate::scrub::scrub(raw_id);
    let key = source_key(host, harness, s(row, "home"), raw_id);
    let Some(cached) = cache.sources.get(&key) else {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    };
    let old_mark = &cached.mark;
    if cache.owner_conflicts(&session_id, &key, cached) {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    let stat = cached.stat.as_ref();
    let source = ctx.expand(s(row, "path"));
    let located = adapter_has(harness, |adapter| adapter.jsonl_located())
        .then(|| jsonl::locate_with_metadata(&source));
    let mut stamp = FileStamp {
        size: 0,
        mtime_ns: 0,
        dev: 0,
        ino: 0,
        ctime_ns: i64::MAX,
    };
    let mut transcript: Option<PathBuf> = None;
    let mode = if let Some(found) = located {
        match found {
            Some((real, meta)) if meta.is_file() => {
                stamp = file_stamp(&meta);
                let mode = if jsonl::is_compressed(&real) {
                    "compressed"
                } else {
                    "jsonl"
                };
                transcript = Some(real);
                mode
            }
            _ => {
                if harness == "codex" {
                    "metadata"
                } else {
                    bail!("transcript is unavailable");
                }
            }
        }
    } else {
        "sqlite"
    };
    if mode == "metadata" && old_mark.mode != "metadata" {
        return Ok(FastDecision::Skip(None));
    }
    let full_steps = (harness == "antigravity")
        .then(|| antigravity::full_transcript(&source))
        .flatten();
    let base_version = latest_source(row, transcript.as_deref().filter(|_| mode == "compressed"))?;
    let revision = parser_revision(harness, full_steps.is_some());
    let started_at = parse_ts(&row["started"]).map(iso);
    let scope_changed = old_mark.scope != scope || old_mark.started_at != started_at;
    let defer = old_mark.mode == "replay" && replay.started.elapsed() >= replay.limit;
    if scope_changed
        || (old_mark.mode != mode && !defer)
        || !revision_matches(&old_mark.version, revision, harness)
        || !version_matches(&old_mark.version, revision, &base_version, harness)
    {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    let mut skip = |pending| {
        if defer {
            replay.pending += 1;
            FastDecision::Skip(None)
        } else {
            FastDecision::Skip(pending)
        }
    };
    if mode == "sqlite" || mode == "metadata" {
        return Ok(if old_mark.tail.is_empty() {
            skip(None)
        } else {
            FastDecision::NeedsWrite { force_full: false }
        });
    }
    let stamp_size_i64 = i64::try_from(stamp.size)?;
    if defer
        && mode == "jsonl"
        && (old_mark.offset != stamp.size || stat.is_none_or(|s| s.size != stamp_size_i64))
    {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    if mode == "compressed" {
        if stat.is_some_and(|s| {
            stamp_matches_clean(
                &stamp,
                (s.size, s.mtime_ns, s.ino, s.ctime_ns),
                cache.racy_cutoff_ns,
            )
        }) {
            return Ok(skip(None));
        }
        if stamp_changed_at_same_size(&stamp, stat) || identity_changed(&stamp, stat) {
            return Ok(FastDecision::NeedsWrite { force_full: false });
        }
        let compressed_tail = file_tail_hash(transcript.as_ref().unwrap(), stamp.size)?;
        if old_mark.tail == compressed_tail {
            let new_stat = SourceStat {
                size: stamp_size_i64,
                mtime_ns: stamp.mtime_ns,
                dev: stamp.dev,
                ino: stamp.ino,
                ctime_ns: stamp.ctime_ns,
                full_size: None,
                full_mtime_ns: None,
                full_dev: None,
                full_ino: None,
                full_ctime_ns: None,
                full_tail_hash: None,
                max_step_index: None,
                stat_skip_ok: STAT_SKIP_UNVERIFIED,
            };
            let pending = (stat != Some(&new_stat)).then(|| {
                Box::new(PendingStat {
                    key,
                    expected_mark: old_mark.clone(),
                    expected_stat: stat.cloned(),
                    new_stat,
                })
            });
            return Ok(skip(pending));
        }
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    if old_mark.offset != stamp.size
        || stamp_changed_at_same_size(&stamp, stat)
        || identity_changed(&stamp, stat)
    {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    let stat_first = adapter_has(harness, |adapter| adapter.stat_first());
    if stat_first && row_stamp != Some(stamp) {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    let diag_before = ctx.diagnostics.borrow().len();
    let full_state = if let Some(full_path) = &full_steps {
        check_full_steps(ctx, full_path, old_mark, stat, cache.racy_cutoff_ns)?
    } else {
        FullState::None
    };
    if matches!(full_state, FullState::Replaced)
        || (defer && matches!(full_state, FullState::Appended(_)))
    {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    if stat_first
        && stat.is_none_or(|s| s.stat_skip_ok == STAT_SKIP_UNVERIFIED)
        && session_scope_fields_stale(con, cache, cached, &session_id, host, row)?
    {
        return Ok(FastDecision::NeedsWrite { force_full: true });
    }
    let any_diag = had_diag || ctx.diagnostics.borrow().len() > diag_before;
    let desired_skip_ok = |current_stamp: &FileStamp, full_clean: bool| -> i64 {
        if any_diag {
            return match stat {
                Some(s) if s.stat_skip_ok == STAT_SKIP_UNVERIFIED => STAT_SKIP_UNVERIFIED,
                _ => STAT_SKIP_INELIGIBLE,
            };
        }
        if stat.is_some_and(|s| s.stat_skip_ok == STAT_SKIP_INELIGIBLE) {
            return STAT_SKIP_INELIGIBLE;
        }
        if stat_first && row_stamp == Some(*current_stamp) && full_clean {
            STAT_SKIP_ELIGIBLE
        } else {
            STAT_SKIP_UNVERIFIED
        }
    };
    if let Some(prev) = stat
        && matches!(full_state, FullState::None | FullState::Unchanged { .. })
        && stamp_matches_clean(
            &stamp,
            (prev.size, prev.mtime_ns, prev.ino, prev.ctime_ns),
            cache.racy_cutoff_ns,
        )
    {
        let new_stat = match full_state {
            FullState::None => {
                let mut next = prev.clone();
                next.stat_skip_ok = desired_skip_ok(&stamp, true);
                next
            }
            FullState::Unchanged {
                stamp: fstamp,
                tail_hash,
                max_step,
            } => {
                let full_clean = tail_hash.as_deref().is_some_and(|h| h.starts_with("f:"));
                SourceStat {
                    size: prev.size,
                    mtime_ns: prev.mtime_ns,
                    dev: prev.dev,
                    ino: prev.ino,
                    ctime_ns: prev.ctime_ns,
                    full_size: Some(i64::try_from(fstamp.size)?),
                    full_mtime_ns: Some(fstamp.mtime_ns),
                    full_dev: Some(fstamp.dev),
                    full_ino: Some(fstamp.ino),
                    full_ctime_ns: Some(fstamp.ctime_ns),
                    full_tail_hash: tail_hash,
                    max_step_index: max_step,
                    stat_skip_ok: desired_skip_ok(&stamp, full_clean),
                }
            }
            FullState::Appended(_) | FullState::Replaced => unreachable!(),
        };
        let pending = (prev != &new_stat).then(|| {
            Box::new(PendingStat {
                key,
                expected_mark: old_mark.clone(),
                expected_stat: Some(prev.clone()),
                new_stat,
            })
        });
        return Ok(skip(pending));
    }
    let mut file = File::open(transcript.as_ref().unwrap())?;
    let meta = file.metadata()?;
    stamp = file_stamp(&meta);
    if old_mark.offset != stamp.size
        || stamp_changed_at_same_size(&stamp, stat)
        || identity_changed(&stamp, stat)
        || (stat_first && row_stamp != Some(stamp))
    {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    let window = tail(&mut file, old_mark.offset)?;
    if sha256_hex(&window) != old_mark.tail {
        return Ok(FastDecision::NeedsWrite { force_full: false });
    }
    let stamp_size_i64 = i64::try_from(stamp.size)?;
    match full_state {
        FullState::None => {
            let new_stat = SourceStat {
                size: stamp_size_i64,
                mtime_ns: stamp.mtime_ns,
                dev: stamp.dev,
                ino: stamp.ino,
                ctime_ns: stamp.ctime_ns,
                full_size: None,
                full_mtime_ns: None,
                full_dev: None,
                full_ino: None,
                full_ctime_ns: None,
                full_tail_hash: None,
                max_step_index: stat.and_then(|s| s.max_step_index),
                stat_skip_ok: desired_skip_ok(&stamp, true),
            };
            let pending = (stat != Some(&new_stat)).then(|| {
                Box::new(PendingStat {
                    key,
                    expected_mark: old_mark.clone(),
                    expected_stat: stat.cloned(),
                    new_stat,
                })
            });
            Ok(skip(pending))
        }
        FullState::Unchanged {
            stamp: fstamp,
            tail_hash,
            max_step,
        } => {
            let full_clean = tail_hash.as_deref().is_some_and(|h| h.starts_with("f:"));
            let new_stat = SourceStat {
                size: stamp_size_i64,
                mtime_ns: stamp.mtime_ns,
                dev: stamp.dev,
                ino: stamp.ino,
                ctime_ns: stamp.ctime_ns,
                full_size: Some(i64::try_from(fstamp.size)?),
                full_mtime_ns: Some(fstamp.mtime_ns),
                full_dev: Some(fstamp.dev),
                full_ino: Some(fstamp.ino),
                full_ctime_ns: Some(fstamp.ctime_ns),
                full_tail_hash: tail_hash,
                max_step_index: max_step,
                stat_skip_ok: desired_skip_ok(&stamp, full_clean),
            };
            let pending = (stat != Some(&new_stat)).then(|| {
                Box::new(PendingStat {
                    key,
                    expected_mark: old_mark.clone(),
                    expected_stat: stat.cloned(),
                    new_stat,
                })
            });
            Ok(skip(pending))
        }
        FullState::Appended(_) => Ok(FastDecision::Skip(None)),
        FullState::Replaced => Ok(FastDecision::NeedsWrite { force_full: false }),
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_locked(
    target: &BatchTarget<'_>,
    tx: &Connection,
    row: &Session,
    scope: &str,
    racy_cutoff_ns: i64,
    force_full: bool,
    expected_row_stamp: Option<Option<FileStamp>>,
) -> Result<PrepareOutcome> {
    let ctx = target.ctx;
    let harness = target.adapter.name();
    let host = target.host;
    let full = target.full || force_full;
    let raw_id = s(row, "id");
    if raw_id.is_empty() {
        return Ok(PrepareOutcome::Skip);
    }
    let session_id = crate::scrub::scrub(raw_id);
    let key = source_key(host, harness, s(row, "home"), raw_id);
    let old = watermark_con(tx, &key)?;
    let stat = source_stat_con(tx, &key)?;
    let previous = session_host_con(tx, &session_id, host)?;
    let source = ctx.expand(s(row, "path"));
    let located = adapter_has(harness, |adapter| adapter.jsonl_located())
        .then(|| jsonl::locate_with_metadata(&source));
    let mut stamp = FileStamp {
        size: 0,
        mtime_ns: 0,
        dev: 0,
        ino: 0,
        ctime_ns: i64::MAX,
    };
    let mut transcript: Option<PathBuf> = None;
    let mode = if let Some(found) = located {
        match found {
            Some((real, meta)) if meta.is_file() => {
                stamp = file_stamp(&meta);
                let mode = if jsonl::is_compressed(&real) {
                    "compressed"
                } else {
                    "jsonl"
                };
                transcript = Some(real);
                mode
            }
            _ => {
                if harness == "codex" {
                    "metadata"
                } else {
                    bail!("transcript is unavailable");
                }
            }
        }
    } else {
        "sqlite"
    };
    if mode == "jsonl"
        && let Some(expected) = expected_row_stamp
        && expected != Some(stamp)
    {
        return Ok(PrepareOutcome::SnapshotMismatch);
    }
    if mode == "metadata" && old.as_ref().is_some_and(|mark| mark.mode != "metadata") {
        return Ok(PrepareOutcome::Skip);
    }
    let row_stamp = expected_row_stamp.flatten();
    let full_steps = (harness == "antigravity")
        .then(|| antigravity::full_transcript(&source))
        .flatten();
    let base_version = latest_source(row, transcript.as_deref().filter(|_| mode == "compressed"))?;
    let revision = parser_revision(harness, full_steps.is_some());
    let version = format!("{revision}{base_version}");
    let started_at = parse_ts(&row["started"]).map(iso);
    let scope_changed = old
        .as_ref()
        .is_some_and(|old| old.scope != scope || old.started_at != started_at);
    let same_owner = previous.as_deref().is_none_or(|prev| prev == key);
    let eligible = same_owner
        && old.as_ref().is_some_and(|old| {
            !full
                && !scope_changed
                && old.mode == mode
                && revision_matches(&old.version, revision, harness)
        });

    if eligible {
        let old_mark = old.as_ref().unwrap();
        let same_version = version_matches(&old_mark.version, revision, &base_version, harness);
        if mode == "sqlite" || mode == "metadata" {
            if same_version && old_mark.tail.is_empty() {
                return Ok(PrepareOutcome::Skip);
            }
        } else if mode == "compressed" {
            let compressed_tail = file_tail_hash(transcript.as_ref().unwrap(), stamp.size)?;
            let mutated_in_place = stamp_changed_at_same_size(&stamp, stat.as_ref())
                || identity_changed(&stamp, stat.as_ref());
            if same_version && !mutated_in_place && old_mark.tail == compressed_tail {
                return Ok(PrepareOutcome::Skip);
            }
            return Ok(PrepareOutcome::Ready(Box::new(PreparedSession {
                session_id,
                key,
                mode,
                transcript,
                full_steps,
                full_tail: None,
                version,
                started_at,
                previous,
                old,
                file: None,
                stamp,
                row_stamp,
                compressed_tail,
                window: Vec::new(),
                append: false,
                full_stat: None,
                prev_max_step: None,
            })));
        } else if mode == "jsonl" {
            let full_state = if let Some(full_path) = &full_steps {
                check_full_steps(ctx, full_path, old_mark, stat.as_ref(), racy_cutoff_ns)?
            } else {
                FullState::None
            };
            let mut file = File::open(transcript.as_ref().unwrap())?;
            stamp = file_stamp(&file.metadata()?);
            if let Some(expected) = expected_row_stamp
                && expected != Some(stamp)
            {
                return Ok(PrepareOutcome::SnapshotMismatch);
            }
            let mutated_in_place = stamp_changed_at_same_size(&stamp, stat.as_ref())
                || identity_changed(&stamp, stat.as_ref());
            let mut window = Vec::new();
            let mut tail_ok = false;
            if !mutated_in_place && old_mark.offset <= stamp.size {
                window = tail(&mut file, old_mark.offset)?;
                tail_ok = sha256_hex(&window) == old_mark.tail;
            }
            if tail_ok
                && old_mark.offset == stamp.size
                && same_version
                && matches!(
                    full_state,
                    FullState::None | FullState::Unchanged { .. } | FullState::Appended(_)
                )
            {
                return Ok(PrepareOutcome::Skip);
            }
            let (append, full_tail, full_stat, prev_max_step) = match full_state {
                FullState::None => (
                    tail_ok,
                    None,
                    None,
                    stat.as_ref().and_then(|s| s.max_step_index),
                ),
                FullState::Unchanged {
                    stamp: fstamp,
                    tail_hash,
                    max_step,
                } => (tail_ok, None, Some((fstamp, tail_hash)), max_step),
                FullState::Appended(app) if tail_ok => (
                    true,
                    Some(app.steps),
                    Some((app.stamp, app.tail_hash)),
                    Some(app.prev_max_step),
                ),
                FullState::Appended(_) | FullState::Replaced => (false, None, None, None),
            };
            return Ok(PrepareOutcome::Ready(Box::new(PreparedSession {
                session_id,
                key,
                mode,
                transcript,
                full_steps,
                full_tail,
                version,
                started_at,
                previous,
                old,
                file: Some(file),
                stamp,
                row_stamp,
                compressed_tail: String::new(),
                window,
                append,
                full_stat,
                prev_max_step,
            })));
        }
    }

    let mut file = None;
    let mut compressed_tail = String::new();
    if mode == "jsonl" {
        let f = File::open(transcript.as_ref().unwrap())?;
        stamp = file_stamp(&f.metadata()?);
        if let Some(expected) = expected_row_stamp
            && expected != Some(stamp)
        {
            return Ok(PrepareOutcome::SnapshotMismatch);
        }
        file = Some(f);
    } else if mode == "compressed" {
        let mut f = File::open(transcript.as_ref().unwrap())?;
        stamp = file_stamp(&f.metadata()?);
        compressed_tail = sha256_hex(&tail(&mut f, stamp.size)?);
    }
    Ok(PrepareOutcome::Ready(Box::new(PreparedSession {
        session_id,
        key,
        mode,
        transcript,
        full_steps,
        full_tail: None,
        version,
        started_at,
        previous,
        old,
        file,
        stamp,
        row_stamp,
        compressed_tail,
        window: Vec::new(),
        append: false,
        full_stat: None,
        prev_max_step: None,
    })))
}

struct WrittenSession {
    key: String,
    session_id: String,
    watermark: Watermark,
    stat: Option<SourceStat>,
    canonical_host: String,
    cwd: Option<String>,
    branch: Option<String>,
    events_written: i64,
}

fn write_session(
    target: &BatchTarget<'_>,
    tx: &Connection,
    row: &Session,
    scope: &str,
    prep: PreparedSession,
    prior_diag: bool,
) -> Result<Option<WrittenSession>> {
    let ctx = target.ctx;
    let adapter = target.adapter;
    let host = target.host;
    let diag_before = ctx.diagnostics.borrow().len();
    let harness = adapter.name();
    let PreparedSession {
        session_id,
        key,
        mode,
        transcript,
        full_steps,
        full_tail,
        version,
        started_at,
        previous,
        old,
        file,
        stamp,
        row_stamp,
        compressed_tail,
        mut window,
        append,
        full_stat,
        prev_max_step,
    } = prep;
    let replace = !append && previous.is_some();
    if replace {
        tx.prepare_cached("DELETE FROM events WHERE session_id=? AND host=?")?
            .execute(params![session_id, host])?;
        tx.prepare_cached("DELETE FROM delta_log WHERE session_id=? AND host=?")?
            .execute(params![session_id, host])?;
        if let Some(old_key) = &previous
            && old_key != &key
        {
            tx.prepare_cached("DELETE FROM watermarks WHERE source_key=?")?
                .execute([old_key])?;
            tx.prepare_cached("DELETE FROM source_stats WHERE source_key=?")?
                .execute([old_key])?;
        }
    }
    tx.prepare_cached(
        "INSERT INTO sessions(session_id,scope,host,harness) VALUES(?,?,?,?) ON CONFLICT(session_id) DO NOTHING",
    )?
    .execute(params![session_id, scope, host, harness])?;
    let mut metadata_copies = CopySet::default();
    let mut metadata = row.clone();
    omit_blobs(&mut metadata);
    metadata_copies.collect_json(&metadata.to_string());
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
        append,
        unparsed_deliveries: 0,
        tool_calls: HashMap::new(),
        pending_ag_calls: VecDeque::new(),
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
    let mut max_step_index = if append { prev_max_step } else { None };
    let mut streamed_full_stat = None;
    let mut end_stamp: Option<FileStamp> = None;
    if let Some(mut file) = file {
        if append {
            mark.offset = old.as_ref().unwrap().offset;
        } else {
            file.seek(SeekFrom::Start(0))?;
            window.clear();
        }
        let expected_hash = if append {
            full_stat.as_ref().and_then(|(_, h)| h.as_deref())
        } else {
            None
        };
        let limit = stamp.size.saturating_sub(mark.offset);
        let Some(streamed) = stream_lines(
            ctx,
            &mut writer,
            Box::new(BufReader::with_capacity(128 * 1024, file.take(limit))),
            FullExpand {
                path: full_steps.as_deref(),
                tail: full_tail.as_ref(),
                expected_hash,
                max_step_index,
            },
            mark,
            window,
            &mut metadata_copies,
        )?
        else {
            return Ok(None);
        };
        end_stamp = transcript
            .as_deref()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| file_stamp(&m));
        mark = streamed.mark;
        max_step_index = streamed.max_step_index;
        streamed_full_stat = streamed.full_stat;
    } else if mode == "compressed" {
        let Some(streamed) = stream_lines(
            ctx,
            &mut writer,
            jsonl::open(transcript.as_ref().unwrap())?,
            FullExpand {
                path: full_steps.as_deref(),
                tail: None,
                expected_hash: None,
                max_step_index,
            },
            mark,
            Vec::new(),
            &mut metadata_copies,
        )?
        else {
            return Ok(None);
        };
        mark = streamed.mark;
        max_step_index = streamed.max_step_index;
        streamed_full_stat = streamed.full_stat;
    } else if mode == "sqlite" {
        sql_events(adapter, ctx, row, &mut writer, &mut metadata_copies)?;
    }
    mark.seq = writer.seq;
    let fields = metadata_copies.matcher().value(&metadata);
    let first_prompt =
        opt_s(&fields, "first_prompt").map(|text| metadata_copies.redact_truncated_tail(&text));
    let title = opt_s(&fields, "title").map(|text| metadata_copies.redact_truncated_tail(&text));
    let updated = parse_ts(&row["updated"]).map(iso);
    let last: String = tx
        .prepare_cached("SELECT coalesce(max(ts),?,?) FROM events WHERE session_id=? AND host=?")?
        .query_row(
            params![
                updated,
                started_at.as_deref().unwrap_or(EPOCH),
                session_id,
                host
            ],
            |r| r.get(0),
        )?;
    tx.prepare_cached(
        "INSERT INTO session_hosts VALUES(?,?,?,?) ON CONFLICT(session_id,host)
        DO UPDATE SET source_key=excluded.source_key,last_ts=excluded.last_ts",
    )?
    .execute(params![session_id, host, key, last])?;
    let canonical_host: String = tx
        .prepare_cached(
            "SELECT host FROM session_hosts WHERE session_id=?
        ORDER BY last_ts DESC,host LIMIT 1",
        )?
        .query_row([&session_id], |r| r.get(0))?;
    let written_cwd = opt_s(&fields, "cwd");
    let written_branch = opt_s(&fields, "branch");
    if canonical_host == host {
        let alias = if harness == "t3" {
            Some(session_id.clone())
        } else {
            opt_s(&fields, "t3_thread")
        };
        let parent = opt_s(row, "parent").map(|id| crate::scrub::scrub(&id));
        tx.prepare_cached(
            "UPDATE sessions SET scope=?,host=?,harness=?,cwd=?,repo=?,branch=?,title=?,t3_thread_id=?,parent_session_id=?,
            started_at=?,updated_at=?,model=?,first_prompt=coalesce(?,(SELECT text FROM events
             WHERE session_id=sessions.session_id AND host=? AND role='prompt' ORDER BY seq LIMIT 1))
             WHERE session_id=?",
        )?
        .execute(params![
            scope,
            host,
            harness,
            written_cwd,
            opt_s(&fields, "repo"),
            written_branch,
            title,
            alias,
            parent,
            started_at,
            updated,
            opt_s(&fields, "model"),
            first_prompt,
            host,
            session_id
        ])?;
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
    if harness == "claude" {
        let counter = format!("delivery_gap:{host}:{session_id}");
        if !append {
            tx.prepare_cached("DELETE FROM meta WHERE key=?")?
                .execute([&counter])?;
        }
        if writer.unparsed_deliveries > 0 {
            tx.prepare_cached("INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=meta.value+excluded.value")?
                .execute(params![counter, writer.unparsed_deliveries])?;
        }
    }
    tx.prepare_cached(
        "INSERT INTO watermarks VALUES(?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(source_key)
        DO UPDATE SET mode=excluded.mode,byte_offset=excluded.byte_offset,tail_hash=excluded.tail_hash,
        source_version=excluded.source_version,next_seq=excluded.next_seq,scope=excluded.scope,
        started_at=excluded.started_at,input_tokens=excluded.input_tokens,output_tokens=excluded.output_tokens",
    )?
    .execute(params![
        key,
        session_id,
        host,
        mark.mode,
        i64::try_from(mark.offset)?,
        mark.tail,
        mark.version,
        mark.seq,
        mark.scope,
        mark.started_at,
        mark.tokens[0],
        mark.tokens[1]
    ])?;
    let had_any_diag = prior_diag || ctx.diagnostics.borrow().len() > diag_before;
    let stat = if matches!(mode, "jsonl" | "compressed") {
        let resolved_full = full_stat.or(streamed_full_stat);
        let (full_size, full_mtime_ns, full_dev, full_ino, full_ctime_ns, full_tail_hash) =
            if let Some((fstamp, fh)) = resolved_full {
                (
                    Some(i64::try_from(fstamp.size)?),
                    Some(fstamp.mtime_ns),
                    Some(fstamp.dev),
                    Some(fstamp.ino),
                    Some(fstamp.ctime_ns),
                    fh,
                )
            } else if let Some(full_path) = &full_steps {
                let (_, fstamp, fh) = read_full_snapshot(ctx, full_path, false)?;
                (
                    Some(i64::try_from(fstamp.size)?),
                    Some(fstamp.mtime_ns),
                    Some(fstamp.dev),
                    Some(fstamp.ino),
                    Some(fstamp.ctime_ns),
                    Some(fh),
                )
            } else {
                (None, None, None, None, None, None)
            };
        let snapshot_matched = adapter_has(harness, |adapter| adapter.snapshot_checked())
            && mode == "jsonl"
            && row_stamp == Some(stamp)
            && end_stamp == Some(stamp)
            && mark.offset == stamp.size;
        let full_clean = full_steps.is_none()
            || full_tail_hash
                .as_deref()
                .is_some_and(|h| h.starts_with("f:"));
        let stat_skip_ok = if had_any_diag {
            STAT_SKIP_INELIGIBLE
        } else if snapshot_matched && full_clean {
            STAT_SKIP_ELIGIBLE
        } else {
            STAT_SKIP_UNVERIFIED
        };
        let s = SourceStat {
            size: i64::try_from(stamp.size)?,
            mtime_ns: stamp.mtime_ns,
            dev: stamp.dev,
            ino: stamp.ino,
            ctime_ns: stamp.ctime_ns,
            full_size,
            full_mtime_ns,
            full_dev,
            full_ino,
            full_ctime_ns,
            full_tail_hash,
            max_step_index,
            stat_skip_ok,
        };
        upsert_source_stat(tx, &key, &s)?;
        Some(s)
    } else {
        None
    };
    let (turn_count, tool_count, error_count): (i64, i64, i64) = tx
        .prepare_cached(
            "SELECT coalesce(sum(role='prompt'),0),
                    coalesce(sum(role='tool_use'),0),
                    coalesce(sum(is_error=1),0)
             FROM events WHERE session_id=?1",
        )?
        .query_row([&session_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    tx.prepare_cached(
        "UPDATE sessions SET input_tokens=(SELECT coalesce(sum(input_tokens),0) FROM watermarks WHERE session_id=?1),
         output_tokens=(SELECT coalesce(sum(output_tokens),0) FROM watermarks WHERE session_id=?1),
         turn_count=?2, tool_count=?3, error_count=?4
         WHERE session_id=?1",
    )?
    .execute(params![&session_id, turn_count, tool_count, error_count])?;
    tx.prepare_cached(
        "INSERT INTO delta_log(session_id,host,op,first_seq,last_seq) VALUES(?,?,?,?,?)",
    )?
    .execute(params![
        session_id,
        host,
        if replace {
            "events_replace"
        } else {
            "events_append"
        },
        seq,
        mark.seq
    ])?;
    let events_written = (writer.seq - seq).max(0);
    drop(writer);
    let (cached_cwd, cached_branch) = if canonical_host == host {
        (written_cwd, written_branch)
    } else {
        (None, None)
    };
    Ok(Some(WrittenSession {
        key,
        session_id,
        watermark: mark,
        stat,
        canonical_host,
        cwd: cached_cwd,
        branch: cached_branch,
        events_written,
    }))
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
    let mut prior_by_thread: HashMap<String, Vec<Value>> = HashMap::new();
    for row in sqlite::query(
        con,
        "SELECT * FROM t3_aliases ORDER BY t3_thread_id,provider,native_session_id",
        &[],
    )? {
        let tid = s(&row, "t3_thread_id").to_owned();
        prior_by_thread.entry(tid).or_default().push(row);
    }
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
    let mut updates: Vec<(String, Option<String>, Vec<Value>)> = Vec::new();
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
        let prior = prior_by_thread
            .get(&thread)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if prior == wanted.as_slice() {
            continue;
        }
        updates.push((thread, parent, wanted));
    }
    if updates.is_empty() {
        return Ok(());
    }
    let tx = con.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (thread, parent, wanted) in updates {
        tx.prepare_cached("DELETE FROM t3_aliases WHERE t3_thread_id=?")?
            .execute([&thread])?;
        for alias in wanted {
            tx.prepare_cached("INSERT INTO t3_aliases VALUES(?,?,?,?,?,?,?,?,?)")?
                .execute(params![
                    s(&alias, "t3_thread_id"),
                    s(&alias, "provider"),
                    s(&alias, "native_session_id"),
                    opt_s(&alias, "parent_t3_thread_id"),
                    s(&alias, "status"),
                    s(&alias, "title"),
                    s(&alias, "scope"),
                    s(&alias, "parent_scope"),
                    opt_s(&alias, "updated_at")
                ])?;
        }
        tx.prepare_cached(
            "UPDATE sessions SET parent_session_id=? WHERE harness='t3' AND session_id=?",
        )?
        .execute(params![parent, thread])?;
        tx.prepare_cached(
            "INSERT INTO delta_log(session_id,host,op,first_seq,last_seq) VALUES(?,?,'session_upsert',0,0)",
        )?
        .execute(params![thread, machine])?;
    }
    tx.commit()?;
    Ok(())
}

fn is_fatal_sqlite_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<rusqlite::Error>().is_some()
        && !matches!(
            error.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(e, _))
                if matches!(
                    e.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
}

struct BatchTarget<'a> {
    ctx: &'a Context,
    adapter: &'a dyn StoreAdapter,
    rows: &'a [Session],
    host: &'a str,
    full: bool,
}

struct BatchItem<'a> {
    idx: usize,
    scope: &'a str,
    prior_diag: bool,
    row_stamp: Option<FileStamp>,
    force_full: bool,
}

type RefreshRow<'a, 'c> =
    &'a mut dyn FnMut(usize, &mut SyncCache) -> Option<(Session, &'c str, Option<FileStamp>, bool)>;

fn flush_batch<'c>(
    target: &BatchTarget<'_>,
    con: &mut Connection,
    cache: &mut SyncCache,
    batch: &mut Vec<BatchItem<'c>>,
    counts: &mut (usize, usize),
    mut refresh: Option<RefreshRow<'_, 'c>>,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let check_snapshot = adapter_has(target.adapter.name(), |adapter| adapter.snapshot_checked());
    let mut tx = con.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut tx_events = 0i64;
    for item in batch.drain(..) {
        let mut row: Cow<'_, Session> = Cow::Borrowed(&target.rows[item.idx]);
        let mut scope = item.scope;
        let mut prior_diag = item.prior_diag;
        let mut row_stamp = item.row_stamp;
        let mut force_full = item.force_full;
        let mut refreshes = 0u8;
        loop {
            let diag_ckpt = target.ctx.diagnostic_checkpoint();
            let sp = tx.savepoint()?;
            let expected_stamp = check_snapshot.then_some(row_stamp);
            let prep = match prepare_locked(
                target,
                &sp,
                row.as_ref(),
                scope,
                cache.racy_cutoff_ns,
                force_full,
                expected_stamp,
            ) {
                Ok(PrepareOutcome::Ready(prep)) => *prep,
                Ok(PrepareOutcome::Skip) => {
                    sp.commit()?;
                    break;
                }
                Ok(PrepareOutcome::SnapshotMismatch) => {
                    drop(sp);
                    target.ctx.restore_diagnostics(diag_ckpt);
                    if refreshes < 2
                        && let Some(refresh_fn) = refresh.as_deref_mut()
                        && let Some((new_row, new_scope, new_stamp, new_diag)) =
                            refresh_fn(item.idx, cache)
                    {
                        refreshes += 1;
                        row = Cow::Owned(new_row);
                        scope = new_scope;
                        row_stamp = new_stamp;
                        prior_diag = new_diag;
                        continue;
                    }
                    counts.1 += 1;
                    break;
                }
                Err(error) => {
                    drop(sp);
                    if is_fatal_sqlite_error(&error) {
                        return Err(error).context("write normalized session");
                    }
                    counts.1 += 1;
                    break;
                }
            };
            match write_session(target, &sp, row.as_ref(), scope, prep, prior_diag) {
                Ok(Some(written)) => {
                    sp.commit()?;
                    cache
                        .written_session_owners
                        .insert(written.session_id.clone(), written.key.clone());
                    cache.sources.insert(
                        written.key,
                        CachedSource {
                            session_id: written.session_id,
                            mark: written.watermark,
                            stat: written.stat,
                            owner_matches: true,
                            owner_conflicts: false,
                            session_host: Some(written.canonical_host),
                            cwd: written.cwd,
                            branch: written.branch,
                        },
                    );
                    counts.0 += 1;
                    tx_events += written.events_written;
                    if tx_events >= BATCH_EVENTS {
                        tx.commit()?;
                        tx = con.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        tx_events = 0;
                    }
                    break;
                }
                Ok(None) => {
                    drop(sp);
                    target.ctx.restore_diagnostics(diag_ckpt);
                    if force_full {
                        counts.1 += 1;
                        break;
                    }
                    force_full = true;
                }
                Err(error) => {
                    drop(sp);
                    if is_fatal_sqlite_error(&error) {
                        return Err(error).context("write normalized session");
                    }
                    counts.1 += 1;
                    break;
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn extract_claude_row<'c>(
    ctx: &Context,
    cand: &claude::SyncCandidate,
    cache: &mut SyncCache,
    config: &'c ScopeConfig,
) -> Option<(Session, &'c str, Option<FileStamp>, bool)> {
    let pre = fs::metadata(&cand.path).ok().map(|m| file_stamp(&m));
    let diag_before = ctx.diagnostics.borrow().len();
    let mut row = claude::build_sync_row(ctx, cand)?;
    let had_diag = ctx.diagnostics.borrow().len() > diag_before;
    let post = fs::metadata(&cand.path).ok().map(|m| file_stamp(&m));
    let row_stamp = match (pre, post) {
        (Some(a), Some(b)) if a == b => Some(a),
        _ => None,
    };
    if row["repo"].is_null() {
        row["repo"] = json!(cache.repo_root(s(&row, "cwd")));
    }
    let scope = config.classify(&row);
    Some((row, scope, row_stamp, had_diag))
}

fn extract_antigravity_row<'c>(
    ctx: &Context,
    ag_meta: &mut antigravity::SyncMetaCache,
    cand: &antigravity::SyncCandidate,
    cache: &mut SyncCache,
    config: &'c ScopeConfig,
) -> (Session, &'c str, Option<FileStamp>, bool) {
    let pre = fs::metadata(&cand.path).ok().map(|m| file_stamp(&m));
    let diag_before = ctx.diagnostics.borrow().len();
    let mut row = ag_meta.build_row(ctx, cand);
    let had_diag = ctx.diagnostics.borrow().len() > diag_before;
    let post = fs::metadata(&cand.path).ok().map(|m| file_stamp(&m));
    let row_stamp = match (pre, post) {
        (Some(a), Some(b)) if a == b => Some(a),
        _ => None,
    };
    if row["repo"].is_null() {
        row["repo"] = json!(cache.repo_root(s(&row, "cwd")));
    }
    let scope = config.classify(&row);
    (row, scope, row_stamp, had_diag)
}

fn record_pending_stat(
    cache: &mut SyncCache,
    pending_stats: &mut Vec<PendingStat>,
    pending: PendingStat,
) {
    if let Some(entry) = cache.sources.get_mut(&pending.key) {
        entry.stat = Some(pending.new_stat.clone());
    }
    pending_stats.push(pending);
}

#[allow(clippy::too_many_arguments)]
fn sync_claude(
    ctx: &Context,
    adapter: &dyn StoreAdapter,
    con: &mut Connection,
    cache: &mut SyncCache,
    config: &ScopeConfig,
    machine: &str,
    full: bool,
    replay: &mut ReplayBudget,
    pending_stats: &mut Vec<PendingStat>,
    scanned: &mut usize,
    counts: &mut (usize, usize),
) -> Result<HashSet<String>> {
    let candidates = claude::sync_candidates(ctx);
    let mut seen = HashSet::with_capacity(candidates.len());
    let mut slow_rows: Vec<Session> = Vec::new();
    let mut slow_cands: Vec<claude::SyncCandidate> = Vec::new();
    let mut batch: Vec<BatchItem<'_>> = Vec::new();
    for cand in candidates {
        if !seen.insert(cand.raw_id.clone()) {
            continue;
        }
        *scanned += 1;
        if cand.raw_id.is_empty() {
            continue;
        }
        if !full {
            let stamp = file_stamp(&cand.meta);
            let key = source_key(machine, "claude", &cand.home_tilde, &cand.raw_id);
            match cache.claude_stat_skip_check(&key, &stamp, machine, config) {
                StatSkipCheck::Skip => continue,
                StatSkipCheck::NeedLiveScope => {
                    if let Some((cwd, branch)) = claude::read_scope_fields(ctx, &cand.path, &stamp)
                        && cache.claude_live_scope_matches(
                            &key,
                            cwd.as_deref().unwrap_or(""),
                            branch.as_deref().unwrap_or(""),
                            config,
                        )
                    {
                        continue;
                    }
                }
                StatSkipCheck::NoSkip => {}
            }
        }
        let Some((row, scope, row_stamp, had_diag)) = extract_claude_row(ctx, &cand, cache, config)
        else {
            continue;
        };
        match check_fast_skip(
            ctx, con, cache, "claude", &row, machine, scope, full, replay, had_diag, row_stamp,
        ) {
            Ok(FastDecision::Skip(stat)) => {
                if let Some(pending) = stat {
                    record_pending_stat(cache, pending_stats, *pending);
                }
            }
            Ok(FastDecision::NeedsWrite { force_full }) => {
                let idx = slow_rows.len();
                slow_rows.push(row);
                slow_cands.push(cand);
                batch.push(BatchItem {
                    idx,
                    scope,
                    prior_diag: had_diag,
                    row_stamp,
                    force_full,
                });
                if batch.len() >= BATCH_SESSIONS {
                    let target = BatchTarget {
                        ctx,
                        adapter,
                        rows: &slow_rows,
                        host: machine,
                        full,
                    };
                    let mut refresh = |i: usize, c: &mut SyncCache| {
                        extract_claude_row(ctx, &slow_cands[i], c, config)
                    };
                    flush_batch(&target, con, cache, &mut batch, counts, Some(&mut refresh))?;
                    slow_rows.clear();
                    slow_cands.clear();
                }
            }
            Err(error) => {
                if is_fatal_sqlite_error(&error) {
                    return Err(error).context("write normalized session");
                }
                counts.1 += 1;
            }
        }
    }
    let target = BatchTarget {
        ctx,
        adapter,
        rows: &slow_rows,
        host: machine,
        full,
    };
    let mut refresh =
        |i: usize, c: &mut SyncCache| extract_claude_row(ctx, &slow_cands[i], c, config);
    flush_batch(&target, con, cache, &mut batch, counts, Some(&mut refresh))?;
    Ok(seen)
}

#[allow(clippy::too_many_arguments)]
fn sync_antigravity(
    ctx: &Context,
    adapter: &dyn StoreAdapter,
    con: &mut Connection,
    cache: &mut SyncCache,
    config: &ScopeConfig,
    machine: &str,
    full: bool,
    replay: &mut ReplayBudget,
    pending_stats: &mut Vec<PendingStat>,
    scanned: &mut usize,
    counts: &mut (usize, usize),
) -> Result<HashSet<String>> {
    let candidates = antigravity::sync_candidates(ctx);
    let mut seen = HashSet::with_capacity(candidates.len());
    let mut ag_meta = antigravity::SyncMetaCache::default();
    let mut slow_rows: Vec<Session> = Vec::new();
    let mut slow_cands: Vec<antigravity::SyncCandidate> = Vec::new();
    let mut batch: Vec<BatchItem<'_>> = Vec::new();
    for cand in candidates {
        if !seen.insert(cand.conv_id.clone()) {
            continue;
        }
        *scanned += 1;
        if !full
            && cand.summary.is_none()
            && let Ok(modified) = cand.meta.modified()
        {
            let stamp = file_stamp(&cand.meta);
            let key = source_key(machine, "antigravity", &cand.home_tilde, &cand.conv_id);
            let mt = iso(chrono::DateTime::<chrono::Utc>::from(modified));
            let base_version = sha256_hex(
                json!([mt, Value::Null, Value::Null, Value::Null])
                    .to_string()
                    .as_bytes(),
            );
            let full_meta = antigravity::full_transcript_meta(&cand.path);
            if cache.can_stat_skip_antigravity(
                &key,
                &stamp,
                &base_version,
                full_meta.as_ref(),
                machine,
                config,
            ) {
                continue;
            }
        }
        let (row, scope, row_stamp, had_diag) =
            extract_antigravity_row(ctx, &mut ag_meta, &cand, cache, config);
        match check_fast_skip(
            ctx,
            con,
            cache,
            "antigravity",
            &row,
            machine,
            scope,
            full,
            replay,
            had_diag,
            row_stamp,
        ) {
            Ok(FastDecision::Skip(stat)) => {
                if let Some(pending) = stat {
                    record_pending_stat(cache, pending_stats, *pending);
                }
            }
            Ok(FastDecision::NeedsWrite { force_full }) => {
                let idx = slow_rows.len();
                slow_rows.push(row);
                slow_cands.push(cand);
                batch.push(BatchItem {
                    idx,
                    scope,
                    prior_diag: had_diag,
                    row_stamp,
                    force_full,
                });
                if batch.len() >= BATCH_SESSIONS {
                    let target = BatchTarget {
                        ctx,
                        adapter,
                        rows: &slow_rows,
                        host: machine,
                        full,
                    };
                    let mut refresh = |i: usize, c: &mut SyncCache| {
                        Some(extract_antigravity_row(
                            ctx,
                            &mut ag_meta,
                            &slow_cands[i],
                            c,
                            config,
                        ))
                    };
                    flush_batch(&target, con, cache, &mut batch, counts, Some(&mut refresh))?;
                    slow_rows.clear();
                    slow_cands.clear();
                }
            }
            Err(error) => {
                if is_fatal_sqlite_error(&error) {
                    return Err(error).context("write normalized session");
                }
                counts.1 += 1;
            }
        }
    }
    let target = BatchTarget {
        ctx,
        adapter,
        rows: &slow_rows,
        host: machine,
        full,
    };
    let mut refresh = |i: usize, c: &mut SyncCache| {
        Some(extract_antigravity_row(
            ctx,
            &mut ag_meta,
            &slow_cands[i],
            c,
            config,
        ))
    };
    flush_batch(&target, con, cache, &mut batch, counts, Some(&mut refresh))?;
    ag_meta.finish(ctx);
    Ok(seen)
}

fn codex_unseen_owner(
    con: &Connection,
    ctx: &Context,
    machine: &str,
    rows: &[Session],
    pinned: &HashMap<String, String>,
    homes: &[PathBuf],
) -> Result<bool> {
    if rows.is_empty() {
        return Ok(con
            .prepare_cached("SELECT 1 FROM sessions WHERE harness='codex' LIMIT 1")?
            .query_row([], |_| Ok(()))
            .optional()?
            .is_some());
    }
    for row in rows {
        let raw = s(row, "id");
        let Some(owner) = pinned.get(&crate::scrub::scrub(raw)) else {
            continue;
        };
        if owner == &source_key(machine, "codex", s(row, "home"), raw) {
            continue;
        }
        let visible = homes
            .iter()
            .any(|home| owner == &source_key(machine, "codex", &ctx.tilde(home), raw));
        if !visible {
            return Ok(true);
        }
    }
    Ok(false)
}

fn codex_owners(
    ctx: &Context,
    con: &Connection,
    cache: &SyncCache,
    machine: &str,
    rows: &[Session],
) -> Result<HashMap<String, String>> {
    let (blocked, unlisted, held, homes) = {
        let scan = ctx.codex_scan.borrow();
        (
            scan.blocked.iter().cloned().collect::<Vec<_>>(),
            scan.unlisted.iter().cloned().collect::<Vec<_>>(),
            scan.held.clone(),
            scan.homes.clone(),
        )
    };
    if held.is_empty() && blocked.is_empty() && unlisted.is_empty() {
        return Ok(HashMap::new());
    }
    let mut pinned: HashMap<String, String> = HashMap::new();
    let mut held = held;
    for (key, cached) in &cache.sources {
        if !cached.owner_matches {
            continue;
        }
        pinned.insert(cached.session_id.clone(), key.clone());
        for home in &blocked {
            if !held.contains(home)
                && key == &source_key(machine, "codex", &ctx.tilde(home), &cached.session_id)
            {
                held.insert(home.clone());
                ctx.diagnostic(
                    "store_unreadable",
                    Some("codex"),
                    Some(home),
                    "cannot inspect a previously synced Codex profile",
                );
            }
        }
    }
    if held.is_empty()
        && !unlisted.is_empty()
        && codex_unseen_owner(con, ctx, machine, rows, &pinned, &homes)?
    {
        held = unlisted.iter().cloned().collect();
        ctx.diagnostic(
            "store_unreadable",
            Some("codex"),
            None,
            "cannot verify the saved source while Codex profile discovery is incomplete",
        );
    }
    ctx.codex_scan.borrow_mut().held = held;
    if ctx.codex_scan.borrow().held.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(pinned)
}

pub fn sync(
    ctx: &Context,
    db: Option<&Path>,
    config: Option<&Path>,
    full: bool,
    replay_budget_secs: u64,
) -> Result<Value> {
    let started = Instant::now();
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
        if canonical.metadata()?.len() != 0 {
            let con = crate::sql_query::readonly_with_timeout(&canonical, SYNC_BUSY_TIMEOUT)?;
            if has_store_objects(&con)? && schema_version(&con)? != "1" {
                check_schema(&con)?;
            }
        }
    }
    let mut con = open_writer(&db)?;
    let machine = host(ctx);
    let mut cache = SyncCache::load(&con, &machine, config.explicit)?;
    let mut pending_stats: Vec<PendingStat> = Vec::new();
    let mut scanned = 0;
    let mut changed = 0;
    let mut coverage = BTreeMap::new();
    ctx.normalized_sync.set(true);
    for adapter in core::adapters() {
        let harness = adapter.name();
        let diagnostics_start = ctx.diagnostics.borrow().len();
        let mut counts = (changed, 0usize);
        let mut replay = ReplayBudget {
            started,
            limit: Duration::from_secs(replay_budget_secs),
            pending: 0,
        };
        let seen = if harness == "claude" {
            sync_claude(
                ctx,
                adapter.as_ref(),
                &mut con,
                &mut cache,
                &config,
                &machine,
                full,
                &mut replay,
                &mut pending_stats,
                &mut scanned,
                &mut counts,
            )?
        } else if harness == "antigravity" {
            sync_antigravity(
                ctx,
                adapter.as_ref(),
                &mut con,
                &mut cache,
                &config,
                &machine,
                full,
                &mut replay,
                &mut pending_stats,
                &mut scanned,
                &mut counts,
            )?
        } else {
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
            let pinned = if harness == "codex" {
                codex_owners(ctx, &con, &cache, &machine, &rows)?
            } else {
                HashMap::new()
            };
            let mut seen = HashSet::with_capacity(rows.len());
            let mut batch: Vec<BatchItem<'_>> = Vec::new();
            for idx in 0..rows.len() {
                let raw = s(&rows[idx], "id").to_owned();
                if !pinned.is_empty()
                    && pinned.get(&crate::scrub::scrub(&raw)).is_some_and(|owner| {
                        owner != &source_key(&machine, harness, s(&rows[idx], "home"), &raw)
                    })
                {
                    continue;
                }
                if !seen.insert(raw) {
                    continue;
                }
                scanned += 1;
                if rows[idx]["repo"].is_null() {
                    rows[idx]["repo"] = json!(cache.repo_root(s(&rows[idx], "cwd")));
                }
                let scope = config.classify(&rows[idx]);
                match check_fast_skip(
                    ctx,
                    &con,
                    &cache,
                    harness,
                    &rows[idx],
                    &machine,
                    scope,
                    full,
                    &mut replay,
                    false,
                    None,
                ) {
                    Ok(FastDecision::Skip(stat)) => {
                        if let Some(pending) = stat {
                            record_pending_stat(&mut cache, &mut pending_stats, *pending);
                        }
                    }
                    Ok(FastDecision::NeedsWrite { force_full }) => {
                        batch.push(BatchItem {
                            idx,
                            scope,
                            prior_diag: false,
                            row_stamp: None,
                            force_full,
                        });
                        if batch.len() >= BATCH_SESSIONS {
                            let target = BatchTarget {
                                ctx,
                                adapter: adapter.as_ref(),
                                rows: &rows,
                                host: &machine,
                                full,
                            };
                            flush_batch(
                                &target,
                                &mut con,
                                &mut cache,
                                &mut batch,
                                &mut counts,
                                None,
                            )?;
                        }
                    }
                    Err(error) => {
                        if is_fatal_sqlite_error(&error) {
                            return Err(error).context("write normalized session");
                        }
                        counts.1 += 1;
                    }
                }
            }
            let target = BatchTarget {
                ctx,
                adapter: adapter.as_ref(),
                rows: &rows,
                host: &machine,
                full,
            };
            flush_batch(&target, &mut con, &mut cache, &mut batch, &mut counts, None)?;
            if harness == "t3" {
                match T3::normalized_links(ctx) {
                    Ok((aliases, edges)) => {
                        put_aliases(&mut con, &rows, &aliases, &edges, &config, &machine)?
                    }
                    Err(_) => counts.1 += 1,
                }
            }
            seen
        };
        changed = counts.0;
        let failed = counts.1;
        let diagnostics = ctx.diagnostics.borrow().len() - diagnostics_start;
        let gaps: i64 = if harness == "claude" {
            delivery_gaps(&con, &machine, &seen)?
        } else {
            0
        };
        let status = if failed > 0 || diagnostics > 0 || gaps > 0 {
            "partial"
        } else if seen.is_empty() {
            "empty"
        } else {
            "read"
        };
        let mut stats = json!({"status":status,"sessions":seen.len(),"failed":failed});
        if harness == "claude" {
            stats["unparsed_deliveries"] = json!(gaps);
        }
        if harness == "codex" {
            let held = ctx.codex_scan.borrow().held.len();
            if held > 0 {
                stats["held_locations"] = json!(held);
            }
        }
        if replay.pending > 0 {
            stats["replay_pending"] = json!(replay.pending);
        }
        coverage.insert(harness, stats);
    }
    ctx.normalized_sync.set(false);
    let coverage_json = serde_json::to_string(&coverage)?;
    let existing_coverage: Option<String> = con
        .query_row("SELECT value FROM meta WHERE key='coverage'", [], |r| {
            r.get(0)
        })
        .optional()?;
    let need_coverage = existing_coverage.as_deref() != Some(coverage_json.as_str());
    if !pending_stats.is_empty() || need_coverage {
        let tx = con.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for pending in &pending_stats {
            if watermark_con(&tx, &pending.key)?.as_ref() == Some(&pending.expected_mark)
                && source_stat_con(&tx, &pending.key)? == pending.expected_stat
            {
                upsert_source_stat(&tx, &pending.key, &pending.new_stat)?;
            }
        }
        if need_coverage {
            tx.execute(
                "INSERT INTO meta VALUES('coverage',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [&coverage_json],
            )?;
        }
        tx.commit()?;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_id_wins_over_the_machine_name() {
        let mut ctx = Context::from_env();
        ctx.host_id = Some("pinned-host".into());
        assert_eq!(host(&ctx), "pinned-host");
    }

    #[test]
    fn table_column_types_keeps_definition_order_and_types() {
        let con = Connection::open_in_memory().unwrap();
        con.execute_batch("create table sample(first TEXT, second INTEGER)")
            .unwrap();
        assert_eq!(
            table_column_types(&con, "sample").unwrap(),
            vec![
                json!({"name": "first", "type": "TEXT"}),
                json!({"name": "second", "type": "INTEGER"}),
            ]
        );
    }

    #[test]
    fn event_key_stays_the_first_32_hex_chars_of_sha256() {
        assert_eq!(
            event_key("claude", "home", "abc", 0),
            "5e58009a9116c4aa1285417b2bca4e53"
        );
    }

    #[test]
    fn shell_skill_reads_require_a_read_command_and_input_path() {
        for cmd in [
            "cat skills/sample/SKILL.md",
            "sed -n '1,4p' skills/sample/SKILL.md",
            "head -10 skills/sample/SKILL.md",
            "tail skills/sample/SKILL.md | less",
            "bat skills/sample/SKILL.md",
            "less skills/sample/SKILL.md",
            "open skills/sample/SKILL.md",
            "read_text skills/sample/SKILL.md",
            "Get-Content -LiteralPath 'skills/sample/SKILL.md'",
            r#"{"command":["sh","-lc","cat skills/sample/SKILL.md"]}"#,
        ] {
            assert_eq!(
                ToolEvidence::new("exec", cmd).reads,
                ["skills/sample/SKILL.md"],
                "{cmd}"
            );
        }
        for cmd in [
            "git diff",
            "test -f",
            "ls",
            "rm",
            "echo cat",
            "cat >",
            "cat source >>",
            "sed -i 's/old/new/'",
            "touch",
            "printf 'text' >",
        ] {
            let input = format!("{cmd} skills/sample/SKILL.md");
            assert!(
                ToolEvidence::new("Bash", &input).reads.is_empty(),
                "{input}"
            );
        }
    }

    #[test]
    fn shell_commit_detection_handles_flags_chains_and_subshells() {
        for (tool, input) in [
            ("Bash", r#"{"command":"git commit -m 'init'"}"#),
            (
                "bash",
                r#"{"command":"git -C /work/sample commit -m 'msg'"}"#,
            ),
            (
                "exec_command",
                r#"{"cmd":"git -c user.name=Bot commit -m 'x'"}"#,
            ),
            (
                "shell",
                r#"{"command":"git --git-dir=/repo/.git --work-tree=/repo commit -m 'x'"}"#,
            ),
            (
                "shell",
                r#"{"command":"git --git-dir /repo/.git --work-tree /repo merge feature"}"#,
            ),
            (
                "Bash",
                r#"{"command":"git add . && git commit -m 'chained'"}"#,
            ),
            (
                "Bash",
                r#"{"command":"cd /work/sample; git cherry-pick deadbee"}"#,
            ),
            (
                "Bash",
                r#"{"command":"git revert --no-edit deadbee || true"}"#,
            ),
            ("Bash", r#"{"command":"git am patch.mbox | cat"}"#),
            (
                "Bash",
                r#"{"command":"(cd /work/sample && git commit -m 'sub')"}"#,
            ),
            (
                "run_command",
                r#"{"CommandLine":"GIT_AUTHOR_NAME=Bot git commit -m \"$(cat <<'EOF'\nFix (case)\nEOF\n)\""}"#,
            ),
            (
                "local_shell_call",
                r#"{"type":"exec","command":["bash","-lc","git -C /work/sample commit -m ok"]}"#,
            ),
            (
                "local_shell_call",
                r#"{"command":["git","commit","-m","direct-argv"]}"#,
            ),
            (
                "Bash",
                r#"{"command":"OUT=$(git commit -m 'sub') && echo \"$OUT\""}"#,
            ),
            (
                "exec",
                r#"const result = await tools.exec_command({cmd: "git commit -m 'synthetic'"});"#,
            ),
            ("exec", r#"{"cmd":"git commit -m 't3-exec'"}"#),
            ("Bash", r#"{"command":"git commit -m '--dry-run'"}"#),
            ("Bash", r#"{"command":"git cherry-pick --skip"}"#),
        ] {
            assert!(shell_tool_commits(tool, input), "{tool}: {input}");
        }
    }

    #[test]
    fn shell_commit_detection_rejects_non_commit_commands() {
        for (tool, input) in [
            ("Bash", r#"{"command":"git status"}"#),
            ("Bash", r#"{"command":"git log -n 5 --oneline"}"#),
            ("Bash", r#"{"command":"echo '[main deadbeef] fake'"}"#),
            ("Bash", r#"{"command":"echo \"git commit -m fake\""}"#),
            (
                "Bash",
                r#"{"command":"echo \"$(printf \"a; git commit -m fake\")\""}"#,
            ),
            (
                "Bash",
                r#"{"command":"cat <<'EOF'\ngit commit -m fake\nEOF\necho '[main deadbeef]'"}"#,
            ),
            (
                "Bash",
                r##"{"command":"# git commit -m fake\necho '[main deadbeef]'"}"##,
            ),
            ("Read", r#"{"command":"git commit -m 'wrong-tool'"}"#),
            ("exec_command", r#"{"cmd":"git diff HEAD~1"}"#),
            ("Bash", r#"{"command":"git -C"}"#),
            (
                "Bash",
                r#"{"command":"git commit --dry-run -m 'x' && echo '[main deadbeef] fake'"}"#,
            ),
            ("Bash", r#"{"command":"git commit --short"}"#),
            ("Bash", r#"{"command":"git merge --no-commit feature"}"#),
            ("Bash", r#"{"command":"git cherry-pick -n deadbee"}"#),
            (
                "Bash",
                r#"{"command":"git cherry-pick -S --no-commit deadbee"}"#,
            ),
            (
                "Bash",
                r#"{"command":"git cherry-pick -s --no-commit deadbee"}"#,
            ),
            (
                "exec",
                r#"const r = await tools.exec_command({cmd: "git status"});"#,
            ),
        ] {
            assert!(!shell_tool_commits(tool, input), "{tool}: {input}");
        }
    }

    #[test]
    fn commit_summary_parser_extracts_and_lowercases_shas() {
        assert_eq!(
            extract_commit_shas("[main 59470C061D23] Fix session commits\n 1 file changed\n"),
            vec!["59470c061d23"]
        );
        assert_eq!(
            extract_commit_shas("[main (root-commit) A1B2C3D] Initial commit\r\n"),
            vec!["a1b2c3d"]
        );
        assert_eq!(
            extract_commit_shas("[detached HEAD 0123456789ABCDEF] Detached\n"),
            vec!["0123456789abcdef"]
        );
        assert_eq!(
            extract_commit_shas("Output:\n[feat/a deadbee] One\n[feat/a cafebab] Two\n"),
            vec!["deadbee", "cafebab"]
        );
        assert!(extract_commit_shas("[main 123456] Too short").is_empty());
        assert!(extract_commit_shas("  [main deadbeef] Indented line").is_empty());
        assert!(extract_commit_shas(&format!("[main {}] Too long", "a".repeat(41))).is_empty());
    }

    #[test]
    fn writer_creates_and_restores_personal_signals_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traces.sqlite");
        let con = open_writer(&path).unwrap();
        assert_eq!(schema_version(&con).unwrap(), "2");
        assert!(has_index(&con, "events_personal_signals"));
        con.execute_batch("DROP INDEX events_personal_signals")
            .unwrap();
        drop(con);

        let migrated = open_writer(&path).unwrap();
        assert!(has_index(&migrated, "events_personal_signals"));
    }

    #[test]
    fn writer_keeps_full_synchronous_durability() {
        let dir = tempfile::tempdir().unwrap();
        let con = open_writer(&dir.path().join("traces.sqlite")).unwrap();
        let sync: i64 = con
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2);
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_mismatch_refreshes_scope_and_defers_without_refresh() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(3600);
        let backdate = |p: &Path, offset_secs: u64| {
            fs::OpenOptions::new()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(old_time + Duration::from_secs(offset_secs))
                .unwrap();
        };
        let proj = dir.path().join(".claude/projects/sample");
        fs::create_dir_all(&proj).unwrap();
        let scope_path = dir.path().join("scope.toml");
        fs::write(
            &scope_path,
            "schema = 1\ndefault = \"personal\"\n[[rule]]\nscope = \"company\"\npath = [\"/work/company\"]\n",
        )
        .unwrap();

        let mut ctx = Context::from_env();
        ctx.home = dir.path().to_path_buf();
        ctx.cache_dir = dir.path().join("cache");
        ctx.out_dir = dir.path().join("out");
        ctx.data_home = Some(dir.path().join("data"));
        ctx.host_id = Some("test-host".into());
        let config = ScopeConfig::load(&ctx, Some(&scope_path)).unwrap();
        let db_path = ctx.cache_dir.join("traces.sqlite");
        let mut con = open_writer(&db_path).unwrap();
        let machine = host(&ctx);
        let mut cache = SyncCache::load(&con, &machine, config.explicit).unwrap();
        cache.racy_cutoff_ns = i64::MAX;
        let adapter = claude::Claude;

        let s1 = proj.join("snap-refresh.jsonl");
        fs::write(
            &s1,
            "{\"type\":\"file-history-snapshot\",\"timestamp\":\"2026-12-06T21:00:00Z\"}\n",
        )
        .unwrap();
        backdate(&s1, 0);
        let cand1 = claude::SyncCandidate {
            home_tilde: "~/.claude".into(),
            path: s1.clone(),
            is_sub: false,
            raw_id: "snap-refresh".into(),
            meta: fs::metadata(&s1).unwrap(),
        };
        let (row1, scope1, stamp1, diag1) =
            extract_claude_row(&ctx, &cand1, &mut cache, &config).unwrap();
        assert_eq!(scope1, "personal");
        assert!(stamp1.is_some());

        fs::OpenOptions::new()
            .append(true)
            .open(&s1)
            .unwrap()
            .write_all(
                b"{\"type\":\"user\",\"uuid\":\"u-co-1\",\"timestamp\":\"2026-12-06T21:01:00Z\",\"cwd\":\"/work/company/app\",\"message\":{\"content\":\"company prompt one\"}}\n",
            )
            .unwrap();
        backdate(&s1, 60);

        let rows1 = [row1];
        let cands1 = [cand1];
        let mut batch1 = vec![BatchItem {
            idx: 0,
            scope: scope1,
            prior_diag: diag1,
            row_stamp: stamp1,
            force_full: false,
        }];
        let mut counts1 = (0usize, 0usize);
        let target1 = BatchTarget {
            ctx: &ctx,
            adapter: &adapter,
            rows: &rows1,
            host: &machine,
            full: false,
        };
        let mut refresh1 =
            |i: usize, c: &mut SyncCache| extract_claude_row(&ctx, &cands1[i], c, &config);
        flush_batch(
            &target1,
            &mut con,
            &mut cache,
            &mut batch1,
            &mut counts1,
            Some(&mut refresh1),
        )
        .unwrap();
        assert_eq!(counts1, (1, 0));
        let sess_scope1: String = con
            .query_row(
                "SELECT scope FROM sessions WHERE session_id='snap-refresh'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let bad_events1: i64 = con
            .query_row(
                "SELECT count(*) FROM events WHERE session_id='snap-refresh' AND scope!='company'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let wm_scope1: String = con
            .query_row(
                "SELECT scope FROM watermarks WHERE session_id='snap-refresh'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let key1 = source_key(&machine, "claude", "~/.claude", "snap-refresh");
        let stat1 = source_stat_con(&con, &key1).unwrap().unwrap();
        assert_eq!(sess_scope1, "company");
        assert_eq!(bad_events1, 0);
        assert_eq!(wm_scope1, "company");
        assert_eq!(stat1.stat_skip_ok, STAT_SKIP_ELIGIBLE);
        let after_stamp1 = file_stamp(&fs::metadata(&s1).unwrap());
        assert!(cache.can_stat_skip_claude(&key1, &after_stamp1, &machine, &config));

        let s2 = proj.join("snap-defer.jsonl");
        fs::write(
            &s2,
            "{\"type\":\"file-history-snapshot\",\"timestamp\":\"2026-12-06T21:00:00Z\"}\n",
        )
        .unwrap();
        backdate(&s2, 0);
        let initial_len2 = fs::metadata(&s2).unwrap().len() as i64;
        let cand2 = claude::SyncCandidate {
            home_tilde: "~/.claude".into(),
            path: s2.clone(),
            is_sub: false,
            raw_id: "snap-defer".into(),
            meta: fs::metadata(&s2).unwrap(),
        };
        let (row2_init, scope2_init, stamp2_init, diag2_init) =
            extract_claude_row(&ctx, &cand2, &mut cache, &config).unwrap();
        let rows2_init = [row2_init];
        let mut batch2_init = vec![BatchItem {
            idx: 0,
            scope: scope2_init,
            prior_diag: diag2_init,
            row_stamp: stamp2_init,
            force_full: false,
        }];
        let mut counts2_init = (0usize, 0usize);
        let target2_init = BatchTarget {
            ctx: &ctx,
            adapter: &adapter,
            rows: &rows2_init,
            host: &machine,
            full: false,
        };
        flush_batch(
            &target2_init,
            &mut con,
            &mut cache,
            &mut batch2_init,
            &mut counts2_init,
            None,
        )
        .unwrap();
        assert_eq!(counts2_init, (1, 0));

        let (row2_stale, scope2_stale, stamp2_stale, diag2_stale) =
            extract_claude_row(&ctx, &cand2, &mut cache, &config).unwrap();
        assert_eq!(scope2_stale, "personal");
        fs::OpenOptions::new()
            .append(true)
            .open(&s2)
            .unwrap()
            .write_all(
                b"{\"type\":\"user\",\"uuid\":\"u-co-2\",\"timestamp\":\"2026-12-06T21:02:00Z\",\"cwd\":\"/work/company/app\",\"message\":{\"content\":\"company prompt two\"}}\n",
            )
            .unwrap();
        backdate(&s2, 60);

        let rows2_stale = [row2_stale];
        let mut batch2_stale = vec![BatchItem {
            idx: 0,
            scope: scope2_stale,
            prior_diag: diag2_stale,
            row_stamp: stamp2_stale,
            force_full: false,
        }];
        let mut counts2_stale = (0usize, 0usize);
        let target2_stale = BatchTarget {
            ctx: &ctx,
            adapter: &adapter,
            rows: &rows2_stale,
            host: &machine,
            full: false,
        };
        flush_batch(
            &target2_stale,
            &mut con,
            &mut cache,
            &mut batch2_stale,
            &mut counts2_stale,
            None,
        )
        .unwrap();
        assert_eq!(counts2_stale, (0, 1));
        let wm_offset2: i64 = con
            .query_row(
                "SELECT byte_offset FROM watermarks WHERE session_id='snap-defer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(wm_offset2, initial_len2);
        let key2 = source_key(&machine, "claude", "~/.claude", "snap-defer");
        let after_stamp2 = file_stamp(&fs::metadata(&s2).unwrap());
        assert!(!cache.can_stat_skip_claude(&key2, &after_stamp2, &machine, &config));

        let (row2_fresh, scope2_fresh, stamp2_fresh, diag2_fresh) =
            extract_claude_row(&ctx, &cand2, &mut cache, &config).unwrap();
        assert_eq!(scope2_fresh, "company");
        let rows2_fresh = [row2_fresh];
        let mut batch2_fresh = vec![BatchItem {
            idx: 0,
            scope: scope2_fresh,
            prior_diag: diag2_fresh,
            row_stamp: stamp2_fresh,
            force_full: false,
        }];
        let mut counts2_fresh = (0usize, 0usize);
        let target2_fresh = BatchTarget {
            ctx: &ctx,
            adapter: &adapter,
            rows: &rows2_fresh,
            host: &machine,
            full: false,
        };
        flush_batch(
            &target2_fresh,
            &mut con,
            &mut cache,
            &mut batch2_fresh,
            &mut counts2_fresh,
            None,
        )
        .unwrap();
        assert_eq!(counts2_fresh, (1, 0));
        let sess_scope2: String = con
            .query_row(
                "SELECT scope FROM sessions WHERE session_id='snap-defer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sess_scope2, "company");
        assert!(cache.can_stat_skip_claude(&key2, &after_stamp2, &machine, &config));

        cache
            .sources
            .get_mut(&key2)
            .unwrap()
            .stat
            .as_mut()
            .unwrap()
            .stat_skip_ok = STAT_SKIP_UNVERIFIED;
        assert!(!cache.can_stat_skip_claude(&key2, &after_stamp2, &machine, &config));
        cache
            .sources
            .get_mut(&key2)
            .unwrap()
            .stat
            .as_mut()
            .unwrap()
            .stat_skip_ok = STAT_SKIP_INELIGIBLE;
        assert!(!cache.can_stat_skip_claude(&key2, &after_stamp2, &machine, &config));
        cache
            .sources
            .get_mut(&key2)
            .unwrap()
            .stat
            .as_mut()
            .unwrap()
            .stat_skip_ok = STAT_SKIP_ELIGIBLE;
        assert!(cache.can_stat_skip_claude(&key2, &after_stamp2, &machine, &config));

        cache.sources.get_mut(&key2).unwrap().cwd = Some("/work/[LORE-REDACTED:github]/app".into());
        assert_eq!(
            cache.claude_stat_skip_check(&key2, &after_stamp2, &machine, &config),
            StatSkipCheck::NeedLiveScope
        );
        assert!(cache.claude_live_scope_matches(&key2, "/work/company/app", "", &config));
        assert!(!cache.claude_live_scope_matches(&key2, "/work/personal/app", "", &config));

        cache.sources.get_mut(&key2).unwrap().cwd = Some("/work/company/app".into());
        cache.sources.get_mut(&key2).unwrap().branch = Some("feat/[LORE-REDACTED:secret]".into());
        assert_eq!(
            cache.claude_stat_skip_check(&key2, &after_stamp2, &machine, &config),
            StatSkipCheck::NeedLiveScope
        );

        cache.sources.get_mut(&key2).unwrap().branch = None;
        cache.sources.get_mut(&key2).unwrap().session_host = Some("other-host".into());
        assert_eq!(
            cache.claude_stat_skip_check(&key2, &after_stamp2, &machine, &config),
            StatSkipCheck::NeedLiveScope
        );

        cache
            .sources
            .get_mut(&key2)
            .unwrap()
            .stat
            .as_mut()
            .unwrap()
            .stat_skip_ok = STAT_SKIP_INELIGIBLE;
        assert_eq!(
            cache.claude_stat_skip_check(&key2, &after_stamp2, &machine, &config),
            StatSkipCheck::NoSkip
        );
    }
}
