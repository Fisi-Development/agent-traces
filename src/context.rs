use crate::{
    adapters::t3::ResolveMemo,
    model::{Coverage, Diagnostic},
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Default)]
pub struct CodexScan {
    pub homes: Vec<PathBuf>,
    pub blocked: HashSet<PathBuf>,
    pub unlisted: HashSet<PathBuf>,
    pub held: HashSet<PathBuf>,
}

pub fn resolved_home_from(
    windows: bool,
    mut var: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> anyhow::Result<PathBuf> {
    let keys: &[&str] = if windows {
        &["AGENT_TRACES_HOME", "USERPROFILE", "HOME"]
    } else {
        &["AGENT_TRACES_HOME", "HOME"]
    };
    for key in keys {
        if let Some(value) = var(key)
            && !value.is_empty()
        {
            return Ok(PathBuf::from(value));
        }
    }
    if windows {
        anyhow::bail!("agent-traces needs USERPROFILE, HOME or AGENT_TRACES_HOME on Windows")
    }
    anyhow::bail!("agent-traces needs HOME or AGENT_TRACES_HOME")
}

pub fn resolved_home() -> anyhow::Result<PathBuf> {
    resolved_home_from(cfg!(windows), |key| std::env::var_os(key))
}

pub struct Context {
    pub home: PathBuf,
    pub cache_dir: PathBuf,
    pub out_dir: PathBuf,
    /// A test's own XDG data home, so a fixture never reads the host's store.
    #[cfg(test)]
    pub data_home: Option<PathBuf>,
    #[cfg(test)]
    pub codex_home: Option<Option<PathBuf>>,
    pub now: DateTime<Utc>,
    pub host_id: Option<String>,
    pub self_ids: HashSet<String>,
    pub diagnostics: RefCell<Vec<Diagnostic>>,
    malformed_records: RefCell<HashSet<(PathBuf, u64)>>,
    malformed_order: RefCell<Vec<(PathBuf, u64)>>,
    pub coverage: RefCell<Vec<Coverage>>,
    pub skipped: Cell<usize>,
    pub(crate) normalized_sync: Cell<bool>,
    /// Reuse store listings across the id resolutions in a single usage call.
    pub memo_stores: Cell<bool>,
    pub(crate) t3_resolve: RefCell<Option<ResolveMemo>>,
    pub(crate) claude_files: RefCell<HashMap<PathBuf, Vec<(PathBuf, bool)>>>,
    pub(crate) codex_rollouts: RefCell<HashMap<PathBuf, HashMap<String, Vec<PathBuf>>>>,
    pub codex_scan: RefCell<CodexScan>,
    /// How the last prefilter used the find index, for the `searched:` footer.
    pub index_summary: RefCell<Option<String>>,
    /// The find index and the transcripts it answered in the last prefilter,
    /// so `search_candidates` can score them without reading the transcripts.
    pub index_docs: RefCell<Option<crate::index::Served>>,
    pub known_sessions: RefCell<Vec<Value>>,
    known_keys: RefCell<HashSet<(String, String, String)>>,
    pub(crate) known_by_id: RefCell<HashMap<String, Vec<usize>>>,
    pub(crate) known_t3_by_provider: RefCell<HashMap<(String, String), Vec<usize>>>,
    pub(crate) canonical_paths: RefCell<HashMap<PathBuf, String>>,
    pub protected_sources: RefCell<HashSet<PathBuf>>,
}
impl Context {
    pub fn from_env() -> Self {
        Self::try_from_env().unwrap_or_else(|error| panic!("{error}"))
    }
    pub fn try_from_env() -> anyhow::Result<Self> {
        let home = resolved_home()?;
        let cache_dir = std::env::var_os("AGENT_TRACES_CACHE")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache").join("agent-traces"));
        let out_dir = std::env::var_os("AGENT_TRACES_OUT")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("agent-traces"));
        let now = std::env::var("AGENT_TRACES_NOW")
            .ok()
            .and_then(|s| crate::util::parse_ts(&Value::String(s)))
            .unwrap_or_else(Utc::now);
        Ok(Self {
            home,
            cache_dir,
            out_dir,
            #[cfg(test)]
            data_home: None,
            #[cfg(test)]
            codex_home: None,
            now,
            host_id: std::env::var("AGENT_TRACES_HOST_ID")
                .ok()
                .filter(|s| !s.is_empty()),
            self_ids: [
                "CLAUDE_CODE_SESSION_ID",
                "CODEX_THREAD_ID",
                "CODEX_SESSION_ID",
            ]
            .into_iter()
            .filter_map(|k| std::env::var(k).ok())
            .filter(|s| !s.is_empty())
            .collect(),
            diagnostics: RefCell::new(vec![]),
            malformed_records: RefCell::new(HashSet::new()),
            malformed_order: RefCell::new(vec![]),
            coverage: RefCell::new(vec![]),
            skipped: Cell::new(0),
            normalized_sync: Cell::new(false),
            memo_stores: Cell::new(false),
            t3_resolve: RefCell::new(None),
            claude_files: RefCell::new(HashMap::new()),
            codex_rollouts: RefCell::new(HashMap::new()),
            codex_scan: RefCell::new(CodexScan::default()),
            index_summary: RefCell::new(None),
            index_docs: RefCell::new(None),
            known_sessions: RefCell::new(vec![]),
            known_keys: RefCell::new(HashSet::new()),
            known_by_id: RefCell::new(HashMap::new()),
            known_t3_by_provider: RefCell::new(HashMap::new()),
            canonical_paths: RefCell::new(HashMap::new()),
            protected_sources: RefCell::new(HashSet::new()),
        })
    }
    /// The XDG data directory, which opencode's store honors. A test sets `data_home` instead of
    /// skipping, so its fixture reads its own store whatever the host configured.
    pub fn data_home(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(path) = &self.data_home {
            return path.clone();
        }
        std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.home.join(".local").join("share"))
    }
    pub fn protect_source(&self, path: &Path) {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        self.protected_sources.borrow_mut().insert(path);
    }
    pub fn remember(&self, rows: &[Value]) {
        for row in rows {
            let key = (
                crate::util::s(row, "harness").to_owned(),
                crate::util::s(row, "home").to_owned(),
                crate::util::s(row, "id").to_owned(),
            );
            if self.known_keys.borrow_mut().insert(key) {
                let index = self.known_sessions.borrow().len();
                self.known_by_id
                    .borrow_mut()
                    .entry(crate::util::s(row, "id").to_owned())
                    .or_default()
                    .push(index);
                if crate::util::s(row, "harness") == "t3"
                    && !crate::util::s(row, "provider_id").is_empty()
                {
                    self.known_t3_by_provider
                        .borrow_mut()
                        .entry((
                            crate::util::s(row, "provider").to_owned(),
                            crate::util::s(row, "provider_id").to_owned(),
                        ))
                        .or_default()
                        .push(index);
                }
                self.known_sessions.borrow_mut().push(row.clone());
            }
            let source = crate::util::s(row, "path");
            let (source, _, _) = crate::util::source_parts(source);
            if !source.is_empty() {
                self.protect_source(&self.expand(source));
            }
        }
    }
    /// Report one bad row of a row store (SQLite, or any store with no byte
    /// offsets). `malformed_record` deduplicates by offset, so key the offset on
    /// the row instead of passing 0, which would report only the first bad row
    /// of a store and hide the rest.
    pub fn malformed_row(
        &self,
        harness: Option<&str>,
        path: &Path,
        row: &str,
        message: impl Into<String>,
    ) {
        self.malformed_record(harness, path, row_offset(row), message);
    }
    pub fn malformed_record(
        &self,
        harness: Option<&str>,
        path: &Path,
        offset: u64,
        message: impl Into<String>,
    ) {
        let real = crate::storage::jsonl::locate(path);
        let real = real
            .canonicalize()
            .or_else(|_| std::path::absolute(&real))
            .unwrap_or(real);
        if self
            .malformed_records
            .borrow_mut()
            .insert((real.clone(), offset))
        {
            self.malformed_order.borrow_mut().push((real, offset));
            self.diagnostic("malformed_record", harness, Some(path), message);
        }
    }
    pub(crate) fn diagnostic_checkpoint(&self) -> (usize, usize) {
        (
            self.diagnostics.borrow().len(),
            self.malformed_order.borrow().len(),
        )
    }
    pub(crate) fn restore_diagnostics(&self, checkpoint: (usize, usize)) {
        self.diagnostics.borrow_mut().truncate(checkpoint.0);
        let mut order = self.malformed_order.borrow_mut();
        let mut seen = self.malformed_records.borrow_mut();
        while order.len() > checkpoint.1 {
            if let Some(key) = order.pop() {
                seen.remove(&key);
            }
        }
    }
    pub fn diagnostic(
        &self,
        code: &str,
        harness: Option<&str>,
        path: Option<&Path>,
        message: impl Into<String>,
    ) {
        self.diagnostics.borrow_mut().push(Diagnostic {
            code: code.into(),
            severity: "warning".into(),
            harness: harness.map(str::to_owned),
            store_id: path.map(|p| p.to_string_lossy().into_owned()),
            message: message.into(),
            retryable: code == "store_busy",
        });
    }
    pub fn cover(
        &self,
        harness: &str,
        path: Option<&Path>,
        capability: &str,
        status: &str,
        reason: Option<String>,
    ) {
        let item = Coverage {
            harness: harness.into(),
            store_id: path.map(|p| p.to_string_lossy().into_owned()),
            capability: capability.into(),
            status: status.into(),
            reason,
        };
        if !self.coverage.borrow().iter().any(|c| {
            c.harness == item.harness
                && c.store_id == item.store_id
                && c.capability == item.capability
                && c.status == item.status
        }) {
            self.coverage.borrow_mut().push(item);
        }
    }
    pub fn t3_settings(&self) -> Value {
        std::fs::read(self.home.join(".t3").join("userdata").join("settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null)
    }
    pub fn expand(&self, path: &str) -> PathBuf {
        if path == "~" {
            self.home.clone()
        } else if path.starts_with("~/") || path.starts_with("~\\") {
            self.home.join(&path[2..])
        } else {
            PathBuf::from(path)
        }
    }
    pub fn tilde(&self, path: &Path) -> String {
        path.strip_prefix(&self.home)
            .map(|p| {
                if p.as_os_str().is_empty() {
                    "~".to_owned()
                } else {
                    format!("~{}{}", std::path::MAIN_SEPARATOR, p.display())
                }
            })
            .unwrap_or_else(|_| path.to_string_lossy().into_owned())
    }
}

/// FNV-1a over a row key: a stable dedup offset for a store that has no byte
/// offsets, distinct for every row of that store.
fn row_offset(row: &str) -> u64 {
    row.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home_from(windows: bool, pairs: &[(&'static str, &'static str)]) -> anyhow::Result<PathBuf> {
        resolved_home_from(windows, |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| std::ffi::OsString::from(value))
        })
    }

    #[test]
    fn resolved_home_prefers_override_then_windows_profile_then_home() {
        assert_eq!(
            home_from(
                true,
                &[
                    ("AGENT_TRACES_HOME", "/override"),
                    ("USERPROFILE", "/profile"),
                    ("HOME", "/home"),
                ]
            )
            .unwrap(),
            PathBuf::from("/override")
        );
        assert_eq!(
            home_from(true, &[("USERPROFILE", "/profile"), ("HOME", "/home")]).unwrap(),
            PathBuf::from("/profile")
        );
        assert_eq!(
            home_from(true, &[("HOME", "/home")]).unwrap(),
            PathBuf::from("/home")
        );
        assert_eq!(
            home_from(false, &[("HOME", "/home"), ("USERPROFILE", "/profile")]).unwrap(),
            PathBuf::from("/home")
        );
    }

    #[test]
    fn resolved_home_ignores_empty_values_and_rejects_missing() {
        let empty = home_from(
            true,
            &[
                ("AGENT_TRACES_HOME", ""),
                ("USERPROFILE", ""),
                ("HOME", "/home"),
            ],
        )
        .unwrap();
        assert_eq!(empty, PathBuf::from("/home"));
        assert!(home_from(true, &[("AGENT_TRACES_HOME", "")]).is_err());
        assert!(home_from(false, &[]).is_err());
    }
}
