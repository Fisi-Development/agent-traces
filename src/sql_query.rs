//! Bounded SELECT access to the public projections of the local store.
use crate::traces_db;
use anyhow::{Result, bail, ensure};
use rusqlite::{
    Connection, OpenFlags, PrepFlags,
    config::DbConfig,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit,
    types::ValueRef,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};

const SQL_BYTES: usize = 64 * 1024;
const MAX_SQLITE_VALUE_BYTES: i32 = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct Bounds {
    pub limit: usize,
    pub timeout_ms: u64,
    pub max_bytes: usize,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            limit: 200,
            timeout_ms: 5000,
            max_bytes: 1_048_576,
        }
    }
}

impl Bounds {
    fn validate(self) -> Result<()> {
        ensure!(
            (1..=10_000).contains(&self.limit),
            "--limit must be between 1 and 10000"
        );
        ensure!(
            (1..=5000).contains(&self.timeout_ms),
            "--timeout-ms must be between 1 and 5000"
        );
        ensure!(
            (1..=16_777_216).contains(&self.max_bytes),
            "--max-bytes must be between 1 and 16777216"
        );
        Ok(())
    }
}

#[derive(Serialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub truncated: bool,
}

const SESSION_COLUMNS: &[&str] = &[
    "session_id",
    "scope",
    "host",
    "harness",
    "cwd",
    "repo",
    "branch",
    "title",
    "t3_thread_id",
    "parent_session_id",
    "started_at",
    "updated_at",
    "model",
    "first_prompt",
    "input_tokens",
    "output_tokens",
    "turn_count",
    "tool_count",
    "error_count",
];

const BASE_TABLES: &[&str] = &[
    "sessions",
    "session_hosts",
    "events",
    "session_files",
    "session_commits",
    "session_skills",
    "t3_aliases",
    "memory_docs",
];

const DEDUP_SQL: &str = "SELECT s.session_id,s.scope,s.host,s.harness,s.cwd,s.repo,s.branch,s.title,
            coalesce(s.t3_thread_id,(SELECT min(a.t3_thread_id) FROM main.t3_aliases a
              WHERE a.provider=s.harness AND a.native_session_id=s.session_id AND a.scope=s.scope)) AS t3_thread_id,
            s.parent_session_id,s.started_at,s.updated_at,s.model,s.first_prompt,
            s.input_tokens,s.output_tokens,s.turn_count,s.tool_count,s.error_count
          FROM main.sessions s WHERE s.harness<>'t3' OR NOT EXISTS (
            SELECT 1 FROM main.t3_aliases a JOIN main.sessions native ON native.harness=a.provider
              AND native.session_id=a.native_session_id AND native.scope=a.scope
            WHERE a.t3_thread_id=s.session_id AND a.scope=s.scope
          )";

const CALLS_SQL: &str = "SELECT calls.event_key,calls.session_id,calls.host,calls.tool_use_id,calls.tool_name,
            calls.ts,calls.scope,calls.tool_input,results.event_key AS result_event_key,
            results.text AS result,results.is_error,results.exit_code,results.duration_ms
          FROM main.events calls LEFT JOIN main.events results ON results.rowid=(
            SELECT result.rowid FROM main.events result WHERE result.session_id=calls.session_id AND result.host=calls.host
              AND result.tool_use_id=calls.tool_use_id AND result.scope=calls.scope
              AND result.kind IN ('tool_result', 'item_completed')
            ORDER BY (result.kind = 'item_completed') DESC, result.ts, result.event_key LIMIT 1
          ) AND results.scope=calls.scope
          WHERE calls.kind='tool_use'";

const SEARCH_SQL: &str = "SELECT e.event_key,e.session_id,e.ts,e.kind,e.tool_name,
             snippet(events_fts,-1,'[',']',' … ',32) AS snippet
             FROM events_fts JOIN events e ON e.rowid=events_fts.rowid
             WHERE events_fts MATCH ?1 AND (?2 IS NULL OR e.scope=?2)
             AND (?3 IS NULL OR e.ts>=?3) AND (?4 IS NULL OR e.session_id=?4)
             ORDER BY e.ts DESC,e.event_key";

const DERIVED_VIEWS: [(&str, &str, &str); 2] = [
    ("v_sessions_dedup", "scoped_sessions_dedup", DEDUP_SQL),
    ("v_tool_calls", "scoped_tool_calls", CALLS_SQL),
];

pub(crate) fn create_derived_views(con: &Connection, scope: Option<&str>) -> Result<()> {
    for (view, scoped_view, query) in DERIVED_VIEWS {
        let sql = if let Some(scope) = scope {
            format!(
                "CREATE TEMP VIEW {scoped_view} AS SELECT * FROM ({query}) WHERE scope='{scope}';
                 CREATE TEMP VIEW {view} AS SELECT * FROM temp.{scoped_view}"
            )
        } else {
            format!("CREATE VIEW {view} AS {query}")
        };
        con.execute_batch(&sql)?;
    }
    Ok(())
}

fn approved(table: &str, column: &str) -> bool {
    let fields: &[&str] = match table {
        "sessions" | "v_sessions_dedup" => SESSION_COLUMNS,
        "session_hosts" => &["session_id", "host", "source_key", "last_ts"],
        "events" => &[
            "event_key",
            "session_id",
            "host",
            "seq",
            "ts",
            "role",
            "kind",
            "tool_name",
            "tool_use_id",
            "is_error",
            "exit_code",
            "duration_ms",
            "model",
            "phase",
            "text",
            "tool_input",
            "blob_omitted",
            "scope",
            "rowid",
        ],
        "session_files" => &["event_key", "session_id", "scope", "path", "op"],
        "session_commits" => &["event_key", "session_id", "scope", "sha"],
        "session_skills" => &[
            "event_key",
            "session_id",
            "scope",
            "skill_name",
            "path",
            "source",
        ],
        "t3_aliases" => &[
            "t3_thread_id",
            "provider",
            "native_session_id",
            "parent_t3_thread_id",
            "status",
            "title",
            "scope",
            "parent_scope",
            "updated_at",
        ],
        "memory_docs" => &["doc_id", "scope", "path", "title", "text", "modified_at"],
        "v_tool_calls" => &[
            "event_key",
            "session_id",
            "host",
            "tool_use_id",
            "tool_name",
            "ts",
            "scope",
            "tool_input",
            "result_event_key",
            "result",
            "is_error",
            "exit_code",
            "duration_ms",
        ],
        _ => return false,
    };
    column.is_empty()
        || fields
            .iter()
            .any(|field| field.eq_ignore_ascii_case(column))
}

const FUNCTIONS: &[&str] = &[
    "abs",
    "avg",
    "coalesce",
    "count",
    "date",
    "datetime",
    "glob",
    "group_concat",
    "ifnull",
    "instr",
    "json_array_length",
    "json_extract",
    "json_type",
    "json_valid",
    "julianday",
    "length",
    "like",
    "lower",
    "ltrim",
    "max",
    "min",
    "nullif",
    "replace",
    "round",
    "rtrim",
    "strftime",
    "substr",
    "substring",
    "sum",
    "time",
    "total",
    "trim",
    "typeof",
    "unicode",
    "unixepoch",
    "upper",
];

fn authorizer(ctx: AuthContext<'_>, scoped: bool) -> Authorization {
    let allowed = match ctx.action {
        AuthAction::Select => true,
        AuthAction::Read {
            table_name,
            column_name,
        } => {
            let table_only = ctx.database_name.is_none() && column_name.is_empty();
            let is_main = ctx.database_name == Some("main");
            if !scoped {
                (is_main || table_only) && approved(table_name, column_name)
            } else if is_main {
                // Derived views use distinct TEMP accessors so expanding a
                // main view can never grant access to its underlying tables.
                match ctx.accessor {
                    Some("session_hosts") if table_name == "watermarks" => {
                        ["session_id", "host", "scope"].contains(&column_name)
                    }
                    Some("scoped_sessions_dedup") => {
                        matches!(table_name, "sessions" | "t3_aliases")
                            && approved(table_name, column_name)
                    }
                    Some("scoped_tool_calls") => {
                        table_name == "events" && approved(table_name, column_name)
                    }
                    Some(view) => {
                        view == table_name
                            && BASE_TABLES.contains(&table_name)
                            && approved(table_name, column_name)
                    }
                    None => false,
                }
            } else {
                (ctx.database_name == Some("temp") || table_only)
                    && (approved(table_name, column_name)
                        || DERIVED_VIEWS.iter().any(|(view, scoped_view, _)| {
                            ctx.accessor == Some(view)
                                && table_name == *scoped_view
                                && approved(view, column_name)
                        }))
            }
        }
        AuthAction::Function { function_name } => FUNCTIONS
            .iter()
            .any(|name| name.eq_ignore_ascii_case(function_name)),
        _ => false,
    };
    if allowed {
        Authorization::Allow
    } else {
        Authorization::Deny
    }
}

pub(crate) fn scope_views(con: &Connection, scope: &str) -> Result<()> {
    ensure!(crate::scope::valid(scope), "invalid scope");
    // The caller supplies a closed-enum label. Only our fixed TEMP views
    // are prepared while query_only is off. Main was opened read-only.
    con.pragma_update(None, "query_only", false)?;
    let skills_has_source = traces_db::has_session_skills_source(con);
    for table in BASE_TABLES {
        let where_clause = match *table {
            "session_hosts" => format!("EXISTS (SELECT 1 FROM main.watermarks w WHERE
                w.session_id=session_hosts.session_id AND w.host=session_hosts.host AND w.scope='{scope}')"),
            "t3_aliases" => format!("scope='{scope}' AND (parent_t3_thread_id IS NULL OR parent_scope='{scope}')"),
            _ => format!("scope='{scope}'"),
        };
        let select_cols = if *table == "session_skills" && !skills_has_source {
            "event_key, session_id, scope, skill_name, path, 'tool' AS source"
        } else {
            "*"
        };
        con.execute_batch(&format!(
            "CREATE TEMP VIEW {table} AS SELECT {select_cols} FROM main.{table} WHERE {where_clause}"
        ))?;
    }
    create_derived_views(con, Some(scope))?;
    con.pragma_update(None, "query_only", true)?;
    Ok(())
}

pub(crate) fn readonly(path: &Path) -> Result<Connection> {
    let con = readonly_with_timeout(path, Duration::ZERO)?;
    traces_db::check_readable_schema(&con)?;
    Ok(con)
}

pub(crate) fn readonly_with_timeout(path: &Path, timeout: Duration) -> Result<Connection> {
    let con = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    con.busy_timeout(timeout)?;
    con.pragma_update(None, "query_only", true)?;
    con.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    con.pragma_update(None, "trusted_schema", false)?;
    // The optional rusqlite extension loader is disabled at build time.
    Ok(con)
}

pub(crate) fn coverage(con: &Connection) -> Result<Value> {
    use rusqlite::OptionalExtension;
    let raw: Option<String> = con
        .query_row("SELECT value FROM meta WHERE key='coverage'", [], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| json!({})))
}

fn whitespace_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | 0x0c) {
            i += 1;
        } else if bytes[i..].starts_with(b"--") {
            i += bytes[i..].iter().take_while(|&&b| b != b'\n').count();
        } else if bytes[i..].starts_with(b"/*") {
            i = bytes[i + 2..]
                .windows(2)
                .position(|x| x == b"*/")
                .map_or(bytes.len(), |end| i + end + 4);
        } else {
            break;
        }
    }
    i
}

fn single_select(sql: &str, scoped: bool) -> Result<()> {
    ensure!(
        !sql.contains('\0') && sql.len() <= SQL_BYTES,
        "invalid SQL length or embedded NUL"
    );
    let bytes = sql.as_bytes();
    let start = whitespace_and_comments(bytes, 0);
    let end = start
        + bytes[start..]
            .iter()
            .take_while(|b| b.is_ascii_alphabetic())
            .count();
    let first = &bytes[start..end];
    ensure!(
        first.eq_ignore_ascii_case(b"select") || first.eq_ignore_ascii_case(b"with"),
        "expected a SELECT statement"
    );
    if first.eq_ignore_ascii_case(b"with") {
        ensure!(
            !scoped,
            "scoped SELECT does not permit common table expressions"
        );
        let next = whitespace_and_comments(bytes, end);
        let keyword = &bytes[next..next
            + bytes[next..]
                .iter()
                .take_while(|b| b.is_ascii_alphabetic())
                .count()];
        ensure!(
            !keyword.eq_ignore_ascii_case(b"recursive"),
            "recursive SQL is forbidden"
        );
    }
    let mut i = end;
    loop {
        i = whitespace_and_comments(bytes, i);
        let Some(&b) = bytes.get(i) else { break };
        i += 1;
        match b {
            b'w' | b'W'
                if scoped
                    && bytes[i..]
                        .get(..3)
                        .is_some_and(|v| v.eq_ignore_ascii_case(b"ith")) =>
            {
                let word =
                    |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii();
                let starts_token = i < 2 || !word(bytes[i - 2]);
                let ends_token = bytes.get(i + 3).is_none_or(|&b| !word(b));
                // SQLite reports CTE names through the authorizer's accessor
                // field too. Never let SQL claim the name of a fixed view.
                ensure!(
                    !(starts_token && ends_token),
                    "scoped SELECT does not permit common table expressions"
                );
            }
            b';' => {
                ensure!(
                    whitespace_and_comments(bytes, i) == bytes.len(),
                    "multiple SQL statements are forbidden"
                );
                break;
            }
            b'\'' | b'"' | b'`' | b'[' => {
                let close = if b == b'[' { b']' } else { b };
                loop {
                    let Some(offset) = bytes[i..].iter().position(|&next| next == close) else {
                        bail!("unterminated SQL quote");
                    };
                    i += offset + 1;
                    if close != b']' && bytes.get(i) == Some(&close) {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn constrain(con: &Connection, deadline: Instant) -> Result<()> {
    con.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, SQL_BYTES as i32)?;
    // SQLite needs to read a complete value before it can filter or truncate
    // it. collect() enforces the separate serialized response limit.
    con.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_SQLITE_VALUE_BYTES)?;
    con.set_limit(Limit::SQLITE_LIMIT_COLUMN, 256)?;
    con.progress_handler(500, Some(move || Instant::now() >= deadline))?;
    Ok(())
}

pub fn query(path: &Path, sql: &str, bounds: Bounds) -> Result<QueryResult> {
    let con = readonly(path)?;
    query_on(&con, sql, [], bounds)
}

pub(crate) fn query_on(
    con: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
    bounds: Bounds,
) -> Result<QueryResult> {
    select(con, sql, parameters, bounds, false)
}

pub(crate) fn select(
    con: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
    bounds: Bounds,
    scoped: bool,
) -> Result<QueryResult> {
    bounds.validate()?;
    single_select(sql, scoped)?;
    let deadline = Instant::now() + Duration::from_millis(bounds.timeout_ms);
    constrain(con, deadline)?;
    con.authorizer(Some(move |ctx: AuthContext<'_>| authorizer(ctx, scoped)))?;
    // SQLite's FTS implementation reads private shadow tables and a PRAGMA
    // internally. Free-form SELECTs use ordinary projections. Search uses a
    // fixed, parameterized MATCH statement on its own read-only connection.
    let mut statement = con.prepare_with_flags(sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
    ensure!(
        statement.readonly() && statement.column_count() > 0,
        "expected a read-only SELECT"
    );
    collect(&mut statement, parameters, bounds, deadline)
}

fn collect(
    statement: &mut rusqlite::Statement<'_>,
    parameters: impl rusqlite::Params,
    bounds: Bounds,
    deadline: Instant,
) -> Result<QueryResult> {
    let mut out = QueryResult {
        columns: statement
            .column_names()
            .iter()
            .map(ToString::to_string)
            .collect(),
        rows: Vec::new(),
        truncated: false,
    };
    let mut bytes = serde_json::to_vec(&out)?.len() + 1;
    ensure!(
        bytes <= bounds.max_bytes,
        "serialized SQL response exceeds --max-bytes"
    );
    let columns = out.columns.len();
    let mut rows = statement.query(parameters)?;
    while let Some(row) = rows.next()? {
        ensure!(Instant::now() < deadline, "SQL query timed out");
        if out.rows.len() == bounds.limit {
            out.truncated = true;
            break;
        }
        let mut result = Vec::with_capacity(columns);
        for index in 0..columns {
            result.push(match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) => json!(value),
                ValueRef::Text(value) => {
                    ensure!(
                        value.len() <= bounds.max_bytes,
                        "serialized SQL response exceeds --max-bytes"
                    );
                    json!(String::from_utf8_lossy(value))
                }
                ValueRef::Blob(_) => bail!("blob output is unsupported"),
            });
        }
        bytes += serde_json::to_vec(&result)?.len() + usize::from(!out.rows.is_empty());
        ensure!(
            bytes <= bounds.max_bytes,
            "serialized SQL response exceeds --max-bytes"
        );
        out.rows.push(result);
    }
    ensure!(Instant::now() < deadline, "SQL query timed out");
    Ok(out)
}

pub(crate) struct Search<'a> {
    pub query: &'a str,
    pub source: &'a str,
    pub scope: Option<&'a str>,
    pub since: Option<String>,
    pub session_id: Option<String>,
}

pub(crate) fn search(con: &Connection, args: Search<'_>, bounds: Bounds) -> Result<QueryResult> {
    bounds.validate()?;
    ensure!(
        !args.query.trim().is_empty() && args.query.len() <= 4096,
        "expected a nonempty FTS query of up to 4096 bytes"
    );
    let deadline = Instant::now() + Duration::from_millis(bounds.timeout_ms);
    constrain(con, deadline)?;
    let sql = match args.source {
        "events" => SEARCH_SQL,
        "memory_docs" => bail!(
            "traces_search source \"memory_docs\" is retired; search live file-backed memory with `python3 tools/memory.py find <terms>` or use traces_search for sessions"
        ),
        _ => bail!("invalid search source"),
    };
    let mut statement = con.prepare(sql)?;
    collect(
        &mut statement,
        rusqlite::params![args.query, args.scope, args.since, args.session_id],
        bounds,
        deadline,
    )
}

pub(crate) fn describe(con: &Connection) -> Result<Value> {
    let tables: Vec<_> = BASE_TABLES
        .iter()
        .chain(DERIVED_VIEWS.iter().map(|(view, _, _)| view))
        .map(|&table| {
            let columns = traces_db::table_column_types(con, table)?;
            Ok(json!({"name":table,"columns":columns}))
        })
        .collect::<Result<_>>()?;
    Ok(json!({"schema_version":traces_db::SCHEMA_VERSION,"tables":tables}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_docs_search_reports_the_retired_surface() {
        let con = Connection::open_in_memory().unwrap();
        let args = Search {
            query: "anything",
            source: "memory_docs",
            scope: None,
            since: None,
            session_id: None,
        };
        let Err(error) = search(&con, args, Bounds::default()) else {
            panic!("memory_docs search succeeded");
        };
        let error = error.to_string();
        assert!(
            error.contains("traces_search source \"memory_docs\" is retired"),
            "{error}"
        );
        assert!(error.contains("tools/memory.py find"), "{error}");
        assert!(error.contains("use traces_search for sessions"), "{error}");
        assert!(
            !error.contains("lore_search"),
            "memory_docs retired message must not name lore_search; point to tools/memory.py find or traces_search: {error}"
        );
    }
}
