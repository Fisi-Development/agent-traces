use agent_traces::{
    commands::{self, CommandOutput, ShowOptions},
    context::Context,
    contract,
    core::{self, Filters, SelectionError},
    model::{Event, Session},
    platform, render,
    search::{self, SearchOptions},
    util::*,
};
use anyhow::{Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::PathBuf,
};

#[derive(Parser)]
#[command(
    name = "agent-traces",
    version,
    about = "Find, read, and hand off coding-agent sessions stored on this machine."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Args, Clone, Default)]
struct Format {
    #[arg(long)]
    json: bool,
    #[arg(long, requires = "json")]
    schema_version: Option<String>,
}
impl Format {
    fn v1(&self) -> bool {
        self.schema_version.as_deref() == Some("1")
    }
}
#[derive(Args, Clone, Default)]
struct Common {
    #[arg(long, help = core::harness_help())]
    harness: Option<String>,
    /// Keep sessions whose cwd contains DIR, case-insensitive; `.` means here and below
    #[arg(long, value_name = "DIR")]
    cwd: Option<String>,
    /// Last activity at or after: 30m, 12h, 3d, 2w, a date, or an RFC 3339 time
    #[arg(long)]
    since: Option<String>,
    /// Started at or before, in the same forms as --since
    #[arg(long)]
    until: Option<String>,
    /// Include subagent sessions
    #[arg(long)]
    subagents: bool,
    #[command(flatten)]
    format: Format,
}
impl Common {
    fn filters(&self, ctx: &Context, default_since: Option<&str>) -> Result<Filters> {
        Ok(Filters {
            harness: self.harness.clone(),
            cwd: self.cwd.clone(),
            since: self
                .since
                .as_deref()
                .or(default_since)
                .map(|s| parse_since(s, ctx.now))
                .transpose()?,
            until: self
                .until
                .as_deref()
                .map(|s| parse_since(s, ctx.now))
                .transpose()?,
            subagents: self.subagents,
        })
    }
}
#[derive(Subcommand)]
enum Command {
    Where,
    /// Refresh the local normalized trace database
    SyncDb {
        #[arg(long, default_value_t = 900, value_name = "N")]
        replay_budget_secs: u64,
        #[arg(long)]
        full: bool,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        scope_config: Option<PathBuf>,
    },
    /// Run one bounded, read-only SELECT
    Sql {
        statement: String,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
        #[arg(long, default_value_t = 1_048_576)]
        max_bytes: usize,
        #[arg(long)]
        json: bool,
    },
    /// Serve local trace tools over stdio
    Mcp {
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Export normalized changes after a durable cursor
    ExportDelta {
        #[arg(long)]
        cursor: PathBuf,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        scope_config: Option<PathBuf>,
        #[arg(long, default_value_t = 5000)]
        max_events: usize,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Bring the find index up to date for every indexed session
    Index {
        #[command(flatten)]
        common: Common,
    },
    /// Inspect T3 orchestration metadata
    T3 {
        #[command(subcommand)]
        command: T3Command,
    },
    Ls {
        /// Keep an exact launch surface; repeat for several, or use none for unstamped sessions
        #[arg(long, value_name = "VALUE")]
        surface: Vec<String>,
        /// Keep an exact launcher; repeat for several
        #[arg(long, value_name = "VALUE")]
        launcher: Vec<String>,
        #[command(flatten)]
        common: Common,
        /// Drop the default 7-day window; an explicit --since still applies
        #[arg(long)]
        all: bool,
        /// Show the N most recent sessions; -N shows all but the N oldest
        #[arg(long, default_value_t = 30, allow_hyphen_values = true)]
        limit: i64,
        /// Keep sessions whose id, title, first prompt, cwd, branch or T3 thread
        /// contains TEXT, case-insensitive; repeat to keep any of several
        #[arg(long, value_name = "TEXT")]
        grep: Vec<String>,
        /// Keep sessions that belong to a T3 thread
        #[arg(long)]
        t3: bool,
        /// Print only these comma-separated fields: one tab-separated line per
        /// session, or one JSON object with --json. For example
        /// address,updated,cwd,title; `address` is harness:id@host
        #[arg(long, value_delimiter = ',', conflicts_with_all = ["count_by", "schema_version"])]
        fields: Vec<String>,
        /// Count matching sessions by FIELD instead of listing them; ignores --limit
        #[arg(long, value_name = "FIELD", conflicts_with = "schema_version")]
        count_by: Option<String>,
    },
    /// Export user-typed prompts as redacted JSON Lines
    Prompts {
        #[command(flatten)]
        common: Common,
        #[arg(long, default_value_t = 2000)]
        max_chars: usize,
        #[arg(long)]
        include_machine: bool,
        /// Include preceding assistant text; Grok and OpenCode may have no text
        #[arg(long)]
        with_previous: bool,
    },
    Find {
        /// Keep an exact launch surface; repeat for several, or use none for unstamped sessions
        #[arg(long, value_name = "VALUE")]
        surface: Vec<String>,
        /// Keep an exact launcher; repeat for several
        #[arg(long, value_name = "VALUE")]
        launcher: Vec<String>,
        #[arg(required_unless_present="query",num_args=1.., conflicts_with="query")]
        terms: Vec<String>,
        /// Run independent literal queries, preserving a group for each query
        #[arg(short = 'q', long = "query", conflicts_with_all = ["schema_version", "ids"])]
        query: Vec<String>,
        #[command(flatten)]
        common: Common,
        #[arg(long="in",default_value="prompts",value_parser=["prompts","assistant","tools","results","all"])]
        scope: String,
        #[arg(long,default_value="relevance",value_parser=["relevance","recent","oldest"])]
        sort: String,
        #[arg(long, default_value_t = 15, allow_hyphen_values = true)]
        limit: i64,
        /// Hits shown per session [default: 3; --json: 5]
        #[arg(long, allow_hyphen_values = true)]
        hits: Option<i64>,
        /// Characters of text shown around each hit
        #[arg(long, default_value_t = 220)]
        width: usize,
        /// Print one address (harness:id@host) per matching session, best first
        #[arg(long, conflicts_with_all = ["json", "count"])]
        ids: bool,
        /// Print only the number of matching sessions
        #[arg(long, conflicts_with = "json")]
        count: bool,
        /// Print only these comma-separated fields for each matching session,
        /// best first: one tab-separated line, or one JSON object with --json.
        /// The same fields as `ls --fields`; `address` is harness:id@host.
        /// hit.ts, hit.role and hit.text print one line per hit instead,
        /// up to --hits [default: 3], with text cut to --width
        #[arg(long, value_delimiter = ',', conflicts_with_all = ["ids", "count", "query", "schema_version"])]
        fields: Vec<String>,
        #[arg(long)]
        include_self: bool,
    },
    Touched {
        path: String,
        #[command(flatten)]
        common: Common,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        exact: bool,
        #[arg(long, default_value_t = 25, allow_hyphen_values = true)]
        limit: i64,
        #[arg(long)]
        include_self: bool,
    },
    /// Read local session evidence for a git commit
    Commit {
        rev: String,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[command(flatten)]
        common: Common,
    },
    Failures {
        #[command(flatten)]
        common: Common,
        #[arg(long, default_value_t = 10, allow_hyphen_values = true)]
        limit: i64,
        #[arg(long, default_value_t = 3, allow_hyphen_values = true)]
        min: i64,
        #[arg(long)]
        include_self: bool,
        /// Score every event of each selected session, not only those in the
        /// --since/--until window.
        #[arg(long)]
        all_events: bool,
    },
    #[command(after_help = commands::SHOW_JSON_HELP)]
    Show {
        id: String,
        #[arg(long, allow_hyphen_values = true)]
        turns: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        tail: Option<i64>,
        #[arg(long,num_args=1..)]
        grep: Vec<String>,
        #[arg(long)]
        no_tools: bool,
        /// Show only tool calls and their results, including call ids
        #[arg(long, conflicts_with = "no_tools")]
        tools_only: bool,
        #[arg(long)]
        results: bool,
        #[arg(long)]
        notices: bool,
        #[arg(long)]
        full: bool,
        #[arg(long)]
        full_stdout: bool,
        /// Emit the selected turns as one JSON document (shape below)
        #[arg(long)]
        json: bool,
        #[arg(long)]
        t3: bool,
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
    },
    /// Token usage, API calls and wall time for sessions
    Usage {
        /// Session ids; with none, every session active in --since
        ids: Vec<String>,
        #[arg(long)]
        calls: bool,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long, help = agent_traces::usage::harness_help())]
        harness: Option<String>,
        /// Keep calls whose dedupe_key repeats across the ids (for callers that dedupe across batches)
        #[arg(long)]
        keep_duplicates: bool,
        #[command(flatten)]
        format: Format,
    },
    Resolve {
        id: String,
        #[command(flatten)]
        format: Format,
    },
    Tree {
        id: String,
    },
    Handoff {
        id: String,
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
        #[command(flatten)]
        format: Format,
    },
    Live {
        #[command(flatten)]
        format: Format,
    },
    Me {
        #[command(flatten)]
        format: Format,
    },
}
#[derive(Subcommand)]
enum T3Command {
    /// List or count local thread metadata
    Threads(agent_traces::adapters::t3_query::ThreadsArgs),
    /// Read or count local orchestration events
    Events(agent_traces::adapters::t3_query::EventsArgs),
    /// List or look up local delegated tasks
    Tasks(agent_traces::adapters::t3_query::TasksArgs),
    /// Read all local T3 threads and pending request kinds
    Snapshot {
        #[arg(long)]
        json: bool,
    },
    /// Read a bounded redacted summary of a thread's latest message
    Summary {
        thread_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Read threads' branch, worktree, updated_at, latest run and latest checkpoint
    State {
        #[arg(required = true)]
        thread_ids: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        fields: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}
impl Command {
    fn name(&self) -> &'static str {
        match self {
            Self::Where => "where",
            Self::SyncDb { .. } => "sync-db",
            Self::Sql { .. } => "sql",
            Self::Mcp { .. } => "mcp",
            Self::ExportDelta { .. } => "export-delta",
            Self::Index { .. } => "index",
            Self::T3 { .. } => "t3",
            Self::Ls { .. } => "ls",
            Self::Find { .. } => "find",
            Self::Prompts { .. } => "prompts",
            Self::Touched { .. } => "touched",
            Self::Commit { .. } => "commit",
            Self::Failures { .. } => "failures",
            Self::Show { .. } => "show",
            Self::Usage { .. } => "usage",
            Self::Resolve { .. } => "resolve",
            Self::Tree { .. } => "tree",
            Self::Handoff { .. } => "handoff",
            Self::Live { .. } => "live",
            Self::Me { .. } => "me",
        }
    }
    fn format(&self) -> Option<&Format> {
        match self {
            Self::Ls { common, .. }
            | Self::Find { common, .. }
            | Self::Touched { common, .. }
            | Self::Commit { common, .. }
            | Self::Failures { common, .. } => Some(&common.format),
            Self::Usage { format, .. }
            | Self::Resolve { format, .. }
            | Self::Handoff { format, .. }
            | Self::Live { format }
            | Self::Me { format } => Some(format),
            _ => None,
        }
    }
}
fn rows_text(ctx: &Context, rows: &[Session], json: bool) -> String {
    rows.iter()
        .map(|r| {
            if json {
                core::legacy_row(r).to_string()
            } else {
                render::fmt_row(ctx, r)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + if rows.is_empty() { "" } else { "\n" }
}
fn since_note(filters: &Filters) -> String {
    filters
        .since
        .map(|d| format!(" updated since {}", fmt_ts(Some(d))))
        .unwrap_or_default()
}
/// A field as one tab-separated cell: no tabs or line breaks inside.
fn cell(v: &Value) -> String {
    let text = match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(cell).collect::<Vec<_>>().join(","),
        v => v.to_string(),
    };
    text.split(['\t', '\n', '\r'])
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
/// Dotted metadata paths accepted by `t3 state --fields`.
const T3_STATE_FIELDS: &[&str] = &[
    "thread_id",
    "title",
    "branch",
    "worktree_path",
    "updated_at",
    "latest_run",
    "latest_run.run_id",
    "latest_run.status",
    "latest_checkpoint",
    "latest_checkpoint.checkpoint_id",
    "latest_checkpoint.status",
    "latest_checkpoint.captured_at",
    "latest_checkpoint.ref",
];
/// Per-hit fields `find --fields` takes beside the session fields.
const HIT_FIELDS: &[&str] = &["hit.ts", "hit.role", "hit.text"];
fn rows_fields(rows: &[Session], fields: &[String], json: bool) -> String {
    rows.iter()
        .map(|r| {
            let r = core::legacy_row(r);
            if json {
                Value::Object(
                    fields
                        .iter()
                        .map(|f| (f.clone(), core::ls_field(&r, f)))
                        .collect(),
                )
                .to_string()
            } else {
                fields
                    .iter()
                    .map(|f| cell(&core::ls_field(&r, f)))
                    .collect::<Vec<_>>()
                    .join("\t")
            }
        })
        .map(|line| line + "\n")
        .collect()
}
fn metadata_field<'a>(row: &'a Value, field: &str) -> &'a Value {
    field.split('.').fold(row, |value, key| match value {
        Value::Array(values) => key
            .parse::<usize>()
            .ok()
            .and_then(|index| values.get(index))
            .unwrap_or(&Value::Null),
        _ => &value[key],
    })
}
fn metadata_fields(rows: &[Value], fields: &[String], json: bool) -> String {
    rows.iter()
        .map(|row| {
            let values = fields
                .iter()
                .map(|field| metadata_field(row, field).clone())
                .collect::<Vec<_>>();
            if json {
                Value::Object(fields.iter().cloned().zip(values).collect()).to_string()
            } else {
                values.iter().map(cell).collect::<Vec<_>>().join("\t")
            }
        })
        .map(|line| line + "\n")
        .collect()
}
fn validate_metadata_fields(fields: &[String], allowed: &[&str]) -> Result<()> {
    for field in fields {
        let root = field.split('.').next().unwrap();
        if !allowed.contains(&root) {
            bail!("unknown field {field:?}; fields: {}", allowed.join(", "));
        }
    }
    Ok(())
}
fn ls_counts(
    ctx: &Context,
    rows: &[Session],
    field: &str,
    filters: &Filters,
    json: bool,
) -> CommandOutput {
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for r in rows {
        *counts
            .entry(cell(&core::ls_field(&core::legacy_row(r), field)))
            .or_default() += 1;
    }
    let mut counts = counts.into_iter().collect::<Vec<_>>();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let stdout = counts
        .iter()
        .map(|(value, n)| {
            if json {
                json!({ field: value, "count": n }).to_string()
            } else {
                format!("{n:>6}  {}", if value.is_empty() { "-" } else { value })
            }
        })
        .map(|line| line + "\n")
        .collect();
    CommandOutput {
        stdout,
        stderr: if json {
            String::new()
        } else {
            format!(
                "\n{} sessions in {} groups by {field}{}. searched: {}\n",
                rows.len(),
                counts.len(),
                since_note(filters),
                core::scope_summary(ctx)
            )
        },
        ..Default::default()
    }
}
fn limit_len(total: usize, limit: i64) -> usize {
    if limit < 0 {
        total.saturating_sub(limit.unsigned_abs() as usize)
    } else {
        total.min(limit as usize)
    }
}
/// How the last prefilter used the find index: counts, `off`, or `unavailable (reason)`.
fn index_summary(ctx: &Context) -> String {
    ctx.index_summary
        .borrow()
        .clone()
        .unwrap_or_else(|| "off".into())
}
fn v1_output(ctx: &Context, command: &str, status: &str, result: Value) -> CommandOutput {
    let envelope = contract::envelope(ctx, command, status, result);
    let exit_code = match s(&envelope, "status") {
        "not_found" => 1,
        "error" => 2,
        "partial" => 3,
        "ambiguous" => 4,
        _ => 0,
    };
    CommandOutput {
        stdout: envelope.to_string() + "\n",
        exit_code,
        ..Default::default()
    }
}
fn load_events<'a>(
    ctx: &'a Context,
    rows: Vec<Session>,
) -> impl Iterator<Item = (Session, Vec<Event>)> + 'a {
    rows.into_iter().filter_map(move |r| {
        match core::adapter(s(&r, "harness"))
            .and_then(|ad| ad.events(ctx, &r, None).map(Iterator::collect))
        {
            Ok(es) => Some((r, es)),
            Err(e) => {
                ctx.diagnostic(
                    "store_unreadable",
                    Some(s(&r, "harness")),
                    None,
                    e.to_string(),
                );
                None
            }
        }
    })
}

fn output_text(text: &str, windows: bool, v1: bool) -> String {
    if windows && !v1 {
        text.replace("\n", "\r\n")
    } else {
        text.to_owned()
    }
}

/// A failed write to stdout: main exits 0 on a closed pipe and 1 otherwise, as it always has.
#[derive(Debug)]
struct StdoutWrite(io::Error);
impl std::fmt::Display for StdoutWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for StdoutWrite {}

fn find_window_note(sessions: usize) -> String {
    format!(
        "find: searching all {sessions} sessions with no time window; pass --since (for example --since 7d) to narrow\n"
    )
}

fn stdout_error(error: io::Error) -> anyhow::Error {
    StdoutWrite(error).into()
}

/// The exit code for a stdout write failure, or None when the error is something else.
fn stdout_exit_code(error: &anyhow::Error) -> Option<i32> {
    error.downcast_ref::<StdoutWrite>().map(|w| {
        if w.0.kind() == io::ErrorKind::BrokenPipe {
            0
        } else {
            1
        }
    })
}

fn execute(ctx: &Context, cmd: &Command) -> Result<CommandOutput> {
    execute_with_writers(
        ctx,
        cmd,
        None,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    )
}
fn execute_with_writers(
    ctx: &Context,
    cmd: &Command,
    searched: Option<search::SearchResult>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<CommandOutput> {
    match cmd {
        Command::SyncDb {
            replay_budget_secs,
            full,
            db,
            scope_config,
        } => {
            let result = agent_traces::traces_db::sync(
                ctx,
                db.as_deref(),
                scope_config.as_deref(),
                *full,
                *replay_budget_secs,
            )?;
            Ok(CommandOutput {
                stdout: format!("{}\n", serde_json::to_string(&result)?),
                ..Default::default()
            })
        }
        Command::Sql {
            statement,
            db,
            limit,
            timeout_ms,
            max_bytes,
            json,
        } => {
            use agent_traces::{sql_query, traces_db};
            let path = traces_db::path(ctx, db.as_deref());
            let result = sql_query::query(
                &path,
                statement,
                sql_query::Bounds {
                    limit: *limit,
                    timeout_ms: *timeout_ms,
                    max_bytes: *max_bytes,
                },
            )?;
            let text = if *json {
                serde_json::to_string(&result)? + "\n"
            } else {
                let mut text = result.columns.join("\t") + "\n";
                for row in &result.rows {
                    text += &row
                        .iter()
                        .map(Value::to_string)
                        .collect::<Vec<_>>()
                        .join("\t");
                    text.push('\n');
                }
                if result.truncated {
                    text.push_str("[row limit reached]\n");
                }
                text
            };
            if text.len() > *max_bytes {
                bail!("serialized SQL response exceeds --max-bytes");
            }
            // The result has already passed through the store scrubber. Write
            // JSON directly so generic presentation redaction cannot alter it.
            stdout.write_all(text.as_bytes()).map_err(stdout_error)?;
            Ok(CommandOutput::default())
        }
        Command::Mcp { db } => {
            agent_traces::mcp::serve(db.as_deref(), io::stdin().lock(), stdout)?;
            Ok(CommandOutput::default())
        }
        Command::ExportDelta {
            cursor,
            db,
            scope_config,
            max_events,
            out,
        } => {
            agent_traces::export_delta::export(
                ctx,
                db.as_deref(),
                cursor,
                scope_config.as_deref(),
                *max_events,
                out.as_deref(),
                stdout,
            )?;
            Ok(CommandOutput::default())
        }
        Command::T3 { command } => {
            use agent_traces::adapters::{t3::T3, t3_query};
            let (value, json) = match command {
                T3Command::Threads(opts) => {
                    let allowed = t3_query::THREAD_FIELDS
                        .iter()
                        .copied()
                        .chain(opts.include_deleted.then_some("deleted_at"))
                        .collect::<Vec<_>>();
                    validate_metadata_fields(&opts.fields, &allowed)?;
                    let value = t3_query::threads(ctx, opts)?;
                    if !opts.fields.is_empty() {
                        let text = metadata_fields(
                            value["threads"].as_array().unwrap(),
                            &opts.fields,
                            opts.json,
                        );
                        return Ok(CommandOutput {
                            stdout: redact(&text),
                            ..Default::default()
                        });
                    }
                    (value, opts.json)
                }
                T3Command::Events(opts) => {
                    validate_metadata_fields(&opts.fields, t3_query::EVENT_FIELDS)?;
                    let note = t3_query::events_time_scan_note(opts);
                    if !note.is_empty() {
                        let _ =
                            stderr.write_all(output_text(&note, cfg!(windows), false).as_bytes());
                        let _ = stderr.flush();
                    }
                    let value = t3_query::events(ctx, opts)?;
                    if !opts.fields.is_empty() {
                        let text = metadata_fields(
                            value["events"].as_array().unwrap(),
                            &opts.fields,
                            opts.json,
                        );
                        return Ok(CommandOutput {
                            stdout: redact(&text),
                            ..Default::default()
                        });
                    }
                    let text = if opts.json {
                        value.to_string()
                    } else {
                        serde_json::to_string_pretty(&value)?
                    };
                    return Ok(CommandOutput {
                        stdout: redact(&text) + "\n",
                        ..Default::default()
                    });
                }
                T3Command::Tasks(opts) => {
                    let value = t3_query::tasks(ctx, opts)?;
                    if !opts.json {
                        let rows = if opts.ids.len() == 1 {
                            std::slice::from_ref(&value)
                        } else {
                            value["tasks"].as_array().unwrap().as_slice()
                        };
                        let text = rows
                            .iter()
                            .map(|task| {
                                let child = if task["child_thread_id"].is_null() {
                                    "-".to_owned()
                                } else {
                                    cell(&task["child_thread_id"])
                                };
                                format!(
                                    "{}\t{}\t{}\t{}\t{}\n",
                                    cell(&task["status"]),
                                    cell(&task["updated_at"]),
                                    cell(&task["subagent_id"]),
                                    child,
                                    cell(&task["thread_id"])
                                )
                            })
                            .collect::<String>();
                        return Ok(CommandOutput {
                            stdout: redact(&text),
                            ..Default::default()
                        });
                    }
                    (value, true)
                }
                T3Command::Snapshot { json } => (T3::snapshot(ctx)?, *json),
                T3Command::Summary { thread_id, json } => (T3::summary(ctx, thread_id)?, *json),
                T3Command::State {
                    thread_ids,
                    fields,
                    json,
                } => {
                    for f in fields {
                        if !T3_STATE_FIELDS.contains(&f.as_str()) {
                            bail!(
                                "unknown field {f:?}; fields: {}",
                                T3_STATE_FIELDS.join(", ")
                            );
                        }
                    }
                    let states = T3::state(ctx, thread_ids)?;
                    if !fields.is_empty() {
                        let text = states
                            .iter()
                            .map(|state| {
                                let values = fields
                                    .iter()
                                    .map(|f| {
                                        f.split('.').fold(state, |value, key| &value[key]).clone()
                                    })
                                    .collect::<Vec<_>>();
                                if *json {
                                    Value::Object(fields.iter().cloned().zip(values).collect())
                                        .to_string()
                                } else {
                                    values.iter().map(cell).collect::<Vec<_>>().join("\t")
                                }
                            })
                            .map(|line| line + "\n")
                            .collect::<String>();
                        return Ok(CommandOutput {
                            stdout: redact(&text),
                            ..Default::default()
                        });
                    }
                    let value = if states.len() == 1 {
                        states.into_iter().next().unwrap()
                    } else {
                        json!(states)
                    };
                    (value, *json)
                }
            };
            let text = if json {
                value.to_string()
            } else {
                serde_json::to_string_pretty(&value)?
            };
            Ok(CommandOutput {
                stdout: redact(&text) + "\n",
                ..Default::default()
            })
        }
        Command::Prompts {
            common,
            max_chars,
            include_machine,
            with_previous,
        } => {
            let filters = common.filters(ctx, Some("7d"))?;
            let rows = agent_traces::prompts::collect(
                ctx,
                &filters,
                *max_chars,
                *include_machine,
                *with_previous,
            )?;
            Ok(CommandOutput {
                stdout: rows.into_iter().map(|r| r.to_string() + "\n").collect(),
                ..Default::default()
            })
        }
        Command::Ls {
            surface,
            launcher,
            common,
            all,
            limit,
            grep,
            t3,
            fields,
            count_by,
        } => {
            if common.format.v1() && *limit < 0 {
                bail!("negative limits are invalid in v1");
            }
            for f in fields.iter().chain(count_by) {
                if !core::LS_FIELDS.contains(&f.as_str()) {
                    bail!(
                        "unknown field {f:?}; fields: {}",
                        core::LS_FIELDS.join(", ")
                    );
                }
            }
            let filters = common.filters(ctx, if *all { None } else { Some("7d") })?;
            let mut rows = core::gather(ctx, &filters)?;
            rows.retain(|r| core::ls_keep(r, grep, *t3) && core::launch_keep(r, surface, launcher));
            if let Some(field) = count_by {
                return Ok(ls_counts(ctx, &rows, field, &filters, common.format.json));
            }
            if common.format.v1() {
                rows.sort_by_key(|r| contract::identity_key(&contract::identity(ctx, r)));
            }
            core::sorted_recent(&mut rows);
            let total = rows.len();
            rows.truncate(limit_len(total, *limit));
            if common.format.v1() {
                return Ok(v1_output(
                    ctx,
                    "ls",
                    "ok",
                    contract::ls_result(ctx, &rows, total, *limit as usize),
                ));
            }
            Ok(CommandOutput {
                stdout: if fields.is_empty() {
                    rows_text(ctx, &rows, common.format.json)
                } else {
                    rows_fields(&rows, fields, common.format.json)
                },
                stderr: if common.format.json {
                    String::new()
                } else {
                    format!(
                        "\n{} of {total} sessions{}. searched: {}\n",
                        rows.len(),
                        since_note(&filters),
                        core::scope_summary(ctx)
                    )
                },
                ..Default::default()
            })
        }
        Command::Find {
            surface,
            launcher,
            terms,
            query,
            common,
            scope,
            sort,
            limit,
            hits,
            width,
            ids,
            count,
            fields,
            include_self,
        } => {
            if common.format.v1() && *limit < 0 {
                bail!("negative limits are invalid in v1");
            }
            for f in fields {
                if !core::LS_FIELDS.contains(&f.as_str()) && !HIT_FIELDS.contains(&f.as_str()) {
                    bail!(
                        "unknown field {f:?}; fields: {}, {}",
                        core::LS_FIELDS.join(", "),
                        HIT_FIELDS.join(", ")
                    );
                }
            }
            if !query.is_empty() {
                let filters = common.filters(ctx, None)?;
                let mut rows: Vec<_> = core::gather(ctx, &filters)?
                    .into_iter()
                    .filter(|row| core::launch_keep(row, surface, launcher))
                    .collect();
                if !include_self {
                    core::exclude_self(ctx, &mut rows);
                }
                // Refuse a bad --scope before announcing the scan.
                let roles = search::roles(scope)?;
                let mut progress = String::new();
                if filters.since.is_none() && filters.until.is_none() {
                    progress.push_str(&find_window_note(rows.len()));
                }
                progress.push_str(&format!(
                    "Searching {} sessions for {} queries\n",
                    rows.len(),
                    query.len()
                ));
                let _ = stderr.write_all(
                    output_text(&progress, cfg!(windows), common.format.v1()).as_bytes(),
                );
                let _ = stderr.flush();
                let queries: Vec<_> = query.iter().map(|q| vec![q.clone()]).collect();
                let candidates = search::prefilter_candidates_multi(ctx, rows, &queries, roles)?;
                let mut found = false;
                for (q, candidates) in query.iter().zip(candidates) {
                    let command = Command::Find {
                        surface: surface.clone(),
                        launcher: launcher.clone(),
                        terms: vec![q.clone()],
                        query: vec![],
                        common: common.clone(),
                        scope: scope.clone(),
                        sort: sort.clone(),
                        limit: *limit,
                        hits: *hits,
                        width: *width,
                        ids: false,
                        count: false,
                        fields: vec![],
                        include_self: *include_self,
                    };
                    let result = search::search_candidates(
                        ctx,
                        candidates,
                        &SearchOptions {
                            terms: vec![q.clone()],
                            scope: scope.clone(),
                            sort: sort.clone(),
                            include_self: *include_self,
                            limit: if *limit < 0 {
                                usize::MAX
                            } else {
                                *limit as usize
                            },
                        },
                    )?;
                    let total = result.total;
                    let part = execute_with_writers(ctx, &command, Some(result), stdout, stderr)?;
                    found |= part.exit_code == 0;
                    let group = if *count {
                        // One row per query: tabs and line breaks in the query become spaces.
                        format!("{total}\t{}\n", cell(&json!(q)))
                    } else if common.format.json {
                        let matches = part
                            .stdout
                            .lines()
                            .map(serde_json::from_str::<Value>)
                            .collect::<std::result::Result<Vec<_>, _>>()?;
                        format!("{}\n", json!({"query":q,"total":total,"matches":matches}))
                    } else {
                        format!("Query: {q}\n{}", part.stdout)
                    };
                    stdout
                        .write_all(
                            output_text(&group, cfg!(windows), common.format.v1()).as_bytes(),
                        )
                        .and_then(|()| stdout.flush())
                        .map_err(stdout_error)?;
                    let _ = stderr.write_all(
                        output_text(
                            &format!("Query: {q}\n{}", part.stderr),
                            cfg!(windows),
                            common.format.v1(),
                        )
                        .as_bytes(),
                    );
                    let _ = stderr.flush();
                }
                return Ok(CommandOutput {
                    exit_code: if found { 0 } else { 1 },
                    ..Default::default()
                });
            }
            let options = SearchOptions {
                terms: terms.clone(),
                scope: scope.clone(),
                sort: sort.clone(),
                include_self: *include_self,
                limit: if *limit < 0 {
                    usize::MAX
                } else {
                    *limit as usize
                },
            };
            let mut result = match searched {
                Some(result) => result,
                None => {
                    let filters = common.filters(ctx, None)?;
                    let mut rows = core::gather(ctx, &filters)?;
                    rows.retain(|r| core::launch_keep(r, surface, launcher));
                    if filters.since.is_none() && filters.until.is_none() {
                        if !include_self {
                            core::exclude_self(ctx, &mut rows);
                        }
                        let _ = stderr.write_all(
                            output_text(
                                &find_window_note(rows.len()),
                                cfg!(windows),
                                common.format.v1(),
                            )
                            .as_bytes(),
                        );
                        let _ = stderr.flush();
                    }
                    if common.format.v1() {
                        rows.sort_by_key(|r| contract::identity_key(&contract::identity(ctx, r)));
                    }
                    search::search(ctx, rows, &options)?
                }
            };
            if *limit < 0 {
                result.rows.truncate(limit_len(result.total, *limit));
            }
            if common.format.v1() {
                let matches=result.rows.iter().map(|m|json!({"session":contract::session(ctx,&m.row),"score":search::rounded_score(m.score),"match_kind":match m.match_kind.as_str(){"title"=>"title","first prompt"|"first_prompt"=>"first_prompt",_=>"body"},"hits":m.hits.iter().take(5).map(|e|json!({"ts":e.ts.map(micros_z),"role":e.role,"snippet":redact(&search::snippet(&event_text(e),terms,220))})).collect::<Vec<_>>()})).collect::<Vec<_>>();
                return Ok(v1_output(
                    ctx,
                    "find",
                    if result.total == 0 { "not_found" } else { "ok" },
                    json!({"query_terms":terms,"scope":scope,"sort":sort,"score_algorithm":"agent-traces-python-bm25-v1","total":result.total,"limit":limit,"truncated":result.total>matches.len(),"index":index_summary(ctx),"matches":matches}),
                ));
            }
            let mut out = if *count {
                format!("{}\n", result.total)
            } else {
                String::new()
            };
            let shown = if *count {
                &result.rows[..0]
            } else {
                &result.rows[..]
            };
            let per_hit = fields.iter().any(|f| HIT_FIELDS.contains(&f.as_str()));
            for m in shown {
                if per_hit {
                    let row = core::legacy_row(&m.row);
                    let shown = limit_len(m.hits.len(), hits.unwrap_or(3));
                    // A session matched only by title has no hits; keep it as one line.
                    // A --hits budget that hides every hit prints nothing for it.
                    let events = if m.hits.is_empty() {
                        vec![None]
                    } else {
                        m.hits.iter().take(shown).map(Some).collect::<Vec<_>>()
                    };
                    for e in events {
                        let values = fields.iter().map(|f| {
                            let value = match (f.as_str(), e) {
                                ("hit.ts", Some(e)) => json!(e.ts.map(iso)),
                                ("hit.role", Some(e)) => json!(e.role),
                                ("hit.text", Some(e)) => {
                                    json!(redact(&search::snippet(&event_text(e), terms, *width)))
                                }
                                (f, _) if HIT_FIELDS.contains(&f) => Value::Null,
                                (f, _) => core::ls_field(&row, f),
                            };
                            (f.clone(), value)
                        });
                        let line = if common.format.json {
                            Value::Object(values.collect()).to_string()
                        } else {
                            values.map(|(_, v)| cell(&v)).collect::<Vec<_>>().join("\t")
                        };
                        out.push_str(&(line + "\n"));
                    }
                } else if !fields.is_empty() {
                    out.push_str(&rows_fields(
                        std::slice::from_ref(&m.row),
                        fields,
                        common.format.json,
                    ));
                } else if *ids {
                    out.push_str(&(core::address(&m.row) + "\n"));
                } else if common.format.json {
                    let mut row = core::legacy_row(&m.row);
                    if let Some(object) = row.as_object_mut() {
                        object.remove("_match");
                    }
                    row["_score"] = json!(search::rounded_score(m.score));
                    // Legacy JSON carries five hits unless --hits asks otherwise.
                    let shown = hits.map_or(m.hits.len().min(5), |h| limit_len(m.hits.len(), h));
                    row["hits"]=json!(m.hits.iter().take(shown).map(|e|json!({"ts":e.ts.map(iso),"role":e.role,"snippet":redact(&search::snippet(&event_text(e),terms,*width))})).collect::<Vec<_>>());
                    out.push_str(&(row.to_string() + "\n"));
                } else {
                    let hits = hits.unwrap_or(3);
                    out.push_str(&format!(
                        "{}  <score {:.1}{}>\n",
                        render::fmt_row(ctx, &m.row),
                        search::rounded_score(m.score),
                        if m.match_kind.is_empty() {
                            String::new()
                        } else {
                            format!(", match in {}", m.match_kind)
                        }
                    ));
                    for e in m.hits.iter().take(limit_len(m.hits.len(), hits)) {
                        let ts =
                            e.ts.map(|d| fmt_ts(Some(d))[5..].to_string())
                                .unwrap_or_else(|| " ".repeat(11));
                        out.push_str(&format!(
                            "      {} {:<9} {}\n",
                            ts,
                            e.role,
                            redact(&search::snippet(&event_text(e), terms, *width))
                        ));
                    }
                    if (m.hits.len() as i128) > i128::from(hits) {
                        out.push_str(&format!(
                            "      (+{} more hits)\n",
                            m.hits.len() as i128 - i128::from(hits)
                        ));
                    }
                }
            }
            let mut stderr = format!(
                "\n{} matching sessions ({} shown); scope={scope}; sort={sort}; current session {}. searched: {}; index: {}\n",
                result.total,
                result.rows.len(),
                if *include_self {
                    "included"
                } else {
                    "excluded"
                },
                core::scope_summary(ctx),
                index_summary(ctx)
            );
            if result.total == 0 {
                stderr.push_str("no hits. Try --in all, fewer or shorter terms, --subagents, or check `where` for a store this tool does not adapt.\n");
            }
            Ok(CommandOutput {
                stdout: out,
                stderr,
                exit_code: if result.total == 0 { 1 } else { 0 },
                ..Default::default()
            })
        }
        Command::Usage {
            ids,
            calls,
            since,
            until,
            harness,
            keep_duplicates,
            format,
        } => {
            if !ids.is_empty() && harness.is_some() {
                bail!("--harness only applies when usage reads a window without ids");
            }
            if harness
                .as_deref()
                .is_some_and(|h| h.split(',').any(|n| n.trim() == "t3"))
            {
                bail!(
                    "usage --harness t3: a T3 thread has no transcript of its own; its provider session carries the usage"
                );
            }
            if ids.is_empty() && since.is_none() {
                bail!(
                    "usage: give session ids, or --since to read every session active in the window"
                );
            }
            let since = since
                .as_deref()
                .map(|s| parse_since(s, ctx.now))
                .transpose()?;
            let until = until
                .as_deref()
                .map(|s| parse_since(s, ctx.now))
                .transpose()?;
            let sessions = if ids.is_empty() {
                // One pass over every store, then one transcript read per session.
                let filters = Filters {
                    harness: harness.clone(),
                    cwd: None,
                    since,
                    until,
                    subagents: true,
                };
                let mut gathered = core::gather(ctx, &filters)?;
                // A T3 row is a thread, not a transcript; its provider session is
                // in the same list, so counting both would add empty rows.
                gathered.retain(|row| s(row, "harness") != "t3");
                // Earliest first, so cross-session dedupe keeps the same copy every run.
                gathered.sort_by(|a, b| {
                    parse_ts(&a["started"])
                        .cmp(&parse_ts(&b["started"]))
                        .then_with(|| s(a, "harness").cmp(s(b, "harness")))
                        .then_with(|| s(a, "id").cmp(s(b, "id")))
                });
                agent_traces::usage::extract_rows(ctx, &gathered)
            } else {
                // Load the T3 v2 and Claude store listings once per process.
                ctx.memo_stores.set(true);
                ids.iter()
                    .map(|id| agent_traces::usage::session(ctx, id))
                    .collect::<Result<Vec<_>>>()?
            };
            let mut rows = Vec::new();
            let mut stderr = String::new();
            let mut seen = std::collections::HashSet::new();
            for (mut session, mut call_rows) in sessions {
                agent_traces::usage::window(&mut session, &mut call_rows, since, until);
                let before = call_rows.len();
                call_rows.retain(|call| {
                    *keep_duplicates
                        || call["dedupe_key"].as_str().is_none_or(|key| {
                            seen.insert((s(call, "harness").to_owned(), key.to_owned()))
                        })
                });
                session["duplicates_dropped"] = json!(before - call_rows.len());
                agent_traces::usage::sum_calls(&mut session, &call_rows);
                if *calls {
                    if let Some(note) = session["note"].as_str() {
                        stderr.push_str(&format!("{}: {note}\n", s(&session, "id")));
                    }
                    rows.extend(call_rows);
                } else {
                    rows.push(session);
                }
            }
            let stdout = if format.json {
                rows.iter().map(|row| format!("{row}\n")).collect()
            } else if *calls {
                agent_traces::usage::calls_text(&rows)
            } else {
                agent_traces::usage::text(&rows)
            };
            Ok(CommandOutput {
                stdout: redact(&stdout),
                stderr: redact(&stderr),
                ..Default::default()
            })
        }
        Command::Resolve { id, format } => {
            let rows = core::merge_t3(core::resolve_any(ctx, id)?);
            if format.v1() {
                return Ok(v1_output(
                    ctx,
                    "resolve",
                    match rows.len() {
                        0 => "not_found",
                        1 => "ok",
                        _ => "ambiguous",
                    },
                    contract::resolve_result(ctx, id, &rows),
                ));
            }
            if rows.is_empty() {
                return Ok(CommandOutput {
                    stderr: format!(
                        "no match for {id:?}. searched: {}\n",
                        core::scope_summary(ctx)
                    ),
                    exit_code: 1,
                    ..Default::default()
                });
            }
            if format.json {
                return Ok(CommandOutput {
                    stdout: rows_text(ctx, &rows, true),
                    ..Default::default()
                });
            }
            let mut out = if rows.len() > 1 {
                format!(
                    "AMBIGUOUS: {} different sessions match {id:?}. Ask the user which one they mean. If you cannot ask, open your answer with every candidate below and the one you assumed.\n\n",
                    rows.len()
                )
            } else {
                String::new()
            };
            for r in &rows {
                out.push_str(&format!(
                    "{}\n    path: {}\n",
                    render::fmt_row(ctx, r),
                    ctx.tilde(&ctx.expand(s(r, "path")))
                ));
                if s(r, "harness") == "t3" && !s(r, "provider_id").is_empty() {
                    let p: Vec<_> = core::resolve_any(ctx, s(r, "provider_id"))?
                        .into_iter()
                        .filter(|p| s(p, "harness") == s(r, "provider"))
                        .collect();
                    for p in &p {
                        out.push_str(&format!(
                            "    provider transcript: {}\n",
                            ctx.tilde(&ctx.expand(s(p, "path")))
                        ));
                    }
                    if p.is_empty() {
                        out.push_str(&format!(
                            "    provider transcript: not found for {} id {}\n",
                            s(r, "provider"),
                            s(r, "provider_id")
                        ));
                    }
                }
            }
            Ok(CommandOutput {
                stdout: out,
                ..Default::default()
            })
        }
        Command::Show {
            id,
            turns,
            tail,
            grep,
            no_tools,
            tools_only,
            results,
            notices,
            full,
            full_stdout,
            json,
            t3,
            output,
        } => {
            let row = core::pick_one(ctx, id, !t3)?;
            let ad = core::adapter(s(&row, "harness"))?;
            let es = ad.events(ctx, &row, None)?.collect::<Vec<_>>();
            commands::show(
                ctx,
                &row,
                &es,
                &ShowOptions {
                    turns: turns.clone(),
                    tail: tail.unwrap_or(0),
                    grep: grep.clone(),
                    notices: *notices,
                    tools: !no_tools,
                    tools_only: *tools_only,
                    full: *full,
                    results: *results,
                    full_stdout: *full_stdout,
                    json: *json,
                    output: output.clone(),
                },
            )
        }
        Command::Tree { id } => {
            let row = core::pick_one(ctx, id, true)?;
            let kids = core::adapter(s(&row, "harness"))?.children(ctx, &row)?;
            Ok(commands::tree(ctx, &row, &kids))
        }
        Command::Handoff { id, output, format } => {
            let row = core::pick_one(ctx, id, true)?;
            let ad = core::adapter(s(&row, "harness"))?;
            let es = ad.events(ctx, &row, None)?.collect::<Vec<_>>();
            let mut kids = ad.children(ctx, &row)?;
            if format.v1() {
                kids.sort_by_key(|r| contract::identity_key(&contract::identity(ctx, r)));
                let mut data = commands::handoff_data(ctx, &row, &es, &kids);
                data["session"] = contract::session(ctx, &row);
                data["children"] = json!(
                    kids.iter()
                        .take(30)
                        .map(|r| contract::identity(ctx, r))
                        .collect::<Vec<_>>()
                );
                let mut out = v1_output(ctx, "handoff", "ok", data);
                if let Some(path) = output {
                    out.artifacts
                        .push((path.clone(), std::mem::take(&mut out.stdout)));
                }
                return Ok(out);
            }
            if format.json {
                bail!("handoff JSON requires --schema-version 1");
            }
            Ok(commands::handoff(ctx, &row, &es, &kids, output.as_deref()))
        }
        Command::Failures {
            common,
            limit,
            min,
            include_self,
            all_events,
        } => {
            if common.format.v1() {
                bail!("versioned JSON is supported for ls, find, live, resolve, me, handoff");
            }
            let filters = common.filters(ctx, Some("3d"))?;
            let mut rows = core::gather(ctx, &filters)?;
            if !include_self {
                core::exclude_self(ctx, &mut rows);
            }
            Ok(commands::failures(
                ctx,
                load_events(ctx, rows),
                *min,
                *limit,
                common.format.json,
                filters.since,
                if *all_events {
                    commands::EventWindow::default()
                } else {
                    commands::EventWindow {
                        since: filters.since,
                        until: filters.until,
                    }
                },
            ))
        }
        Command::Commit { rev, repo, common } => {
            if common.format.schema_version.is_some() {
                bail!("commit does not support --schema-version");
            }
            agent_traces::evidence::run(
                ctx,
                rev,
                repo.as_deref(),
                common.filters(ctx, None)?,
                common.format.json,
            )
        }
        Command::Touched {
            path,
            common,
            all,
            exact,
            limit,
            include_self,
        } => {
            if common.format.v1() {
                bail!("versioned JSON is supported for ls, find, live, resolve, me, handoff");
            }
            let mut filters = common.filters(ctx, None)?;
            filters.subagents = true;
            let mut rows = core::gather(ctx, &filters)?;
            if !include_self {
                core::exclude_self(ctx, &mut rows);
            }
            let target = core::absolute_path(ctx, std::path::Path::new(path))?;
            let needle = if *exact {
                target.to_string_lossy().into_owned()
            } else {
                target
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            };
            rows.sort_by_key(|r| core::harness_rank(s(r, "harness")));
            // Keep a session when any transcript spelling of the path is on disk.
            let queries: Vec<Vec<String>> = commands::path_spellings(&needle)
                .into_iter()
                .map(|n| vec![n])
                .collect();
            let hits = search::prefilter_candidates_multi(
                ctx,
                rows.clone(),
                &queries,
                search::roles("all")?,
            )?;
            let key = |r: &Session| {
                (
                    s(r, "harness").to_owned(),
                    s(r, "id").to_owned(),
                    s(r, "path").to_owned(),
                )
            };
            let kept: std::collections::HashSet<_> = hits.iter().flatten().map(key).collect();
            let rows: Vec<Session> = rows
                .into_iter()
                .filter(|r| kept.contains(&key(r)))
                .collect();
            commands::touched(
                ctx,
                load_events(ctx, rows),
                std::path::Path::new(path),
                *exact,
                *all,
                *limit,
            )
        }
        Command::Live { format } => {
            if format.json && !format.v1() {
                bail!("live JSON requires --schema-version 1");
            }
            let mut result = platform::live(ctx)?;
            if format.v1() {
                result.observations.sort_by_key(|r| {
                    (
                        contract::identity_key(&r["identity"]),
                        s(r, "evidence").to_owned(),
                        r["pid"].as_u64().unwrap_or(u64::MAX),
                    )
                });
                Ok(v1_output(
                    ctx,
                    "live",
                    if result.found { "ok" } else { "not_found" },
                    json!({"observations":result.observations}),
                ))
            } else {
                Ok(CommandOutput {
                    stdout: result.text,
                    stderr: result.stderr,
                    exit_code: if result.found { 0 } else { 1 },
                    ..Default::default()
                })
            }
        }
        Command::Me { format } => {
            if format.json && !format.v1() {
                bail!("me JSON requires --schema-version 1");
            }
            let mut ids = ctx.self_ids.iter().cloned().collect::<Vec<_>>();
            ids.sort();
            let mut rows = vec![];
            for id in &ids {
                rows.extend(core::resolve_any(ctx, id)?);
            }
            if format.v1() {
                let mut vars = [
                    "CLAUDE_CODE_SESSION_ID",
                    "CODEX_THREAD_ID",
                    "CODEX_SESSION_ID",
                ]
                .into_iter()
                .filter_map(|k| {
                    std::env::var(k)
                        .ok()
                        .filter(|v| !v.is_empty())
                        .map(|v| (k.into(), v))
                })
                .collect::<Vec<_>>();
                vars.sort();
                return Ok(v1_output(
                    ctx,
                    "me",
                    if rows.is_empty() { "not_found" } else { "ok" },
                    contract::me_result(ctx, &vars, &rows),
                ));
            }
            if ids.is_empty() {
                return Ok(CommandOutput{stderr:"no session id in the environment (CLAUDE_CODE_SESSION_ID / CODEX_THREAD_ID unset)\n".into(),exit_code:1,..Default::default()});
            }
            Ok(CommandOutput {
                stdout: rows
                    .iter()
                    .map(|r| {
                        format!(
                            "{}\n    path: {}\n",
                            render::fmt_row(ctx, r),
                            ctx.tilde(&ctx.expand(s(r, "path")))
                        )
                    })
                    .collect(),
                ..Default::default()
            })
        }
        Command::Index { common } => {
            let rows = core::gather(ctx, &common.filters(ctx, None)?)?;
            let stats = agent_traces::index::build(ctx, &rows)?;
            let line = if common.format.json {
                json!({"indexed":stats.current,"refreshed":stats.refreshed,"gone":stats.gone,"unreadable":stats.failed,"events":stats.events,"seconds":stats.seconds,"index_bytes":stats.bytes}).to_string()
            } else {
                format!(
                    "{} files already indexed, {} refreshed, {} gone, {} unreadable; {} events; {:.1} s; index {:.1} MB on disk\n",
                    stats.current,
                    stats.refreshed,
                    stats.gone,
                    stats.failed,
                    stats.events,
                    stats.seconds,
                    stats.bytes as f64 / 1_048_576.0
                )
            };
            Ok(CommandOutput {
                stdout: if common.format.json {
                    line + "\n"
                } else {
                    line
                },
                ..Default::default()
            })
        }
        Command::Where => {
            let mut out =
                "Stores on this machine (newest = latest activity, local time):\n\n".to_owned();
            for ad in core::adapters() {
                for w in ad.where_info(ctx)? {
                    let newest = parse_ts(&w["newest"]);
                    let status = if newest
                        .is_some_and(|d| ctx.now.signed_duration_since(d).num_days() <= 14)
                    {
                        "LIVE"
                    } else if newest.is_some() {
                        "STALE"
                    } else {
                        "?"
                    };
                    let count = w["sessions"]
                        .as_u64()
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "None".into());
                    out.push_str(&format!(
                        "{:<8} {:<5} {:<44} sessions={:<5} newest={}\n         index: {}\n",
                        s(&w, "harness"),
                        status,
                        s(&w, "path"),
                        count,
                        newest
                            .map(|d| fmt_ts(Some(d)))
                            .unwrap_or_else(|| "?".into()),
                        s(&w, "index")
                    ));
                    if !s(&w, "notes").is_empty() {
                        out.push_str(&format!("         notes: {}\n", s(&w, "notes")));
                    }
                }
            }
            out.push_str("\nNot adapted (read by hand if needed):\n");
            for (name, path, what) in [
                (
                    "cursor",
                    "~/Library/Application Support/Cursor/User/globalStorage/state.vscdb",
                    "cursorDiskKV composerData:*/bubbleId:*; no adapter",
                ),
                (
                    "cursor-agent",
                    "~/.cursor/projects/*/agent-transcripts",
                    "jsonl; no adapter",
                ),
                (
                    "gemini",
                    "~/.gemini/tmp/*/chats",
                    "session-*.json; no adapter",
                ),
                (
                    "context-mode",
                    "~/.claude*/context-mode/sessions, ~/.codex/context-mode/sessions",
                    "sidecar index of prompts/decisions, not transcripts; session ids match the harness",
                ),
            ] {
                out.push_str(&format!("  {name:<12} {path}  ({what})\n"));
            }
            if !ctx.self_ids.is_empty() {
                let mut ids = ctx.self_ids.iter().cloned().collect::<Vec<_>>();
                ids.sort();
                out.push_str(&format!("\nThis process runs inside: {}\n", ids.join(", ")));
            }
            Ok(CommandOutput {
                stdout: out,
                ..Default::default()
            })
        }
    }
}
fn main() {
    let cli = Cli::parse();
    let Some(cmd) = cli.command else {
        let _ = Cli::command().print_help();
        std::process::exit(2)
    };
    let ctx = match Context::try_from_env() {
        Ok(ctx) => ctx,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    let v1 = cmd.format().is_some_and(Format::v1);
    if let Some(version) = cmd.format().and_then(|f| f.schema_version.as_deref())
        && version != "1"
    {
        eprintln!("unsupported schema version: {version}");
        std::process::exit(2);
    }
    if v1 && !["ls", "find", "live", "resolve", "me", "handoff"].contains(&cmd.name()) {
        eprintln!("schema version 1 is not supported for {}", cmd.name());
        std::process::exit(2);
    }
    if v1 && ctx.host_id.is_none() {
        eprintln!("AGENT_TRACES_HOST_ID is required for schema version 1");
        std::process::exit(2);
    }
    let mut out = match execute(&ctx, &cmd) {
        Ok(out) => out,
        Err(e) => {
            if let Some(code) = stdout_exit_code(&e) {
                if code != 0 {
                    eprintln!("{e}");
                }
                std::process::exit(code);
            }
            let (status, code) = match e.downcast_ref::<SelectionError>() {
                Some(SelectionError::NotFound(_)) => ("not_found", 1),
                Some(SelectionError::Ambiguous(_)) => ("error", 4),
                Some(SelectionError::Invalid(_)) => ("error", 1),
                None => ("error", 2),
            };
            if v1 {
                ctx.diagnostic(
                    if code == 4 {
                        "ambiguous_identity"
                    } else if status == "not_found" {
                        "not_found"
                    } else {
                        "invalid_argument"
                    },
                    None,
                    None,
                    e.to_string(),
                );
                let status = if cmd.name() == "handoff"
                    && ctx
                        .diagnostics
                        .borrow()
                        .iter()
                        .any(|d| contract::handoff_partial_on_diagnostic(&d.code))
                {
                    "partial"
                } else {
                    status
                };
                let mut out = v1_output(&ctx, cmd.name(), status, Value::Null);
                if code == 4
                    && s(
                        &serde_json::from_str::<Value>(&out.stdout).unwrap_or(Value::Null),
                        "status",
                    ) == "error"
                {
                    out.exit_code = 4;
                }
                out
            } else {
                let mut out = CommandOutput {
                    stderr: format!("{e}\n"),
                    exit_code: if code == 4 { 2 } else { code },
                    ..Default::default()
                };
                if cmd.name() != "usage"
                    && let Some(SelectionError::Ambiguous(rows)) =
                        e.downcast_ref::<SelectionError>()
                {
                    out.stdout = rows_text(&ctx, rows, false);
                }
                out
            }
        }
    };
    if let Err(e) = core::write_artifacts(&ctx, &out.artifacts) {
        out = if v1 {
            ctx.diagnostic("internal_error", None, None, e.to_string());
            v1_output(&ctx, cmd.name(), "error", Value::Null)
        } else {
            CommandOutput {
                stderr: format!("{e}\n"),
                exit_code: 1,
                ..Default::default()
            }
        };
    }
    if !v1 {
        for d in ctx.diagnostics.borrow().iter() {
            // Name the store, or a skipped record cannot be traced back to it.
            let store = d
                .store_id
                .as_deref()
                .map(|p| format!("{}: ", ctx.tilde(std::path::Path::new(p))))
                .unwrap_or_default();
            out.stderr.push_str(&format!(
                "{}: {store}{}\n",
                d.harness.as_deref().unwrap_or("agent-traces"),
                redact(&d.message)
            ));
        }
    }
    out.stdout = output_text(&out.stdout, cfg!(windows), v1);
    out.stderr = output_text(&out.stderr, cfg!(windows), v1);
    let _ = io::stderr().write_all(out.stderr.as_bytes());
    if let Err(e) = io::stdout().write_all(out.stdout.as_bytes()) {
        let e = stdout_error(e);
        let code = stdout_exit_code(&e).unwrap_or(1);
        if code != 0 {
            eprintln!("{e}");
        }
        std::process::exit(code);
    }
    std::process::exit(out.exit_code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Capture {
        bytes: Vec<u8>,
        flushes: Vec<usize>,
    }
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.flushes.push(self.bytes.len());
            Ok(())
        }
    }

    struct FailingWriter {
        on_flush: bool,
        kind: io::ErrorKind,
    }
    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.on_flush {
                Ok(bytes.len())
            } else {
                Err(self.kind.into())
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.on_flush {
                Err(self.kind.into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn output_line_endings_follow_platform_and_schema() {
        assert_eq!(output_text("a\nb\n", true, false), "a\r\nb\r\n");
        assert_eq!(output_text("a\nb\n", true, true), "a\nb\n");
        assert_eq!(output_text("a\nb\n", false, false), "a\nb\n");
        assert_eq!(output_text("a\nb\n", false, true), "a\nb\n");
    }

    #[test]
    fn grouped_find_streams_identical_groups_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_path_buf();
        ctx.cache_dir = temp.path().join("cache");
        let store = temp.path().join(".claude/projects/test");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("aaaaaaaa-1111-4111-8111-111111111111.jsonl"),
            format!("{}\n", json!({"type":"user","cwd":"/test","timestamp":"2026-10-01T12:00:00Z","message":{"content":"pelican fixture"}}))).unwrap();
        // Warm the find index, so every footer below reports the same index coverage.
        let warm = Cli::parse_from([
            "agent-traces",
            "find",
            "pelican",
            "--harness",
            "claude",
            "--cwd",
            "/test",
        ])
        .command
        .unwrap();
        execute_with_writers(&ctx, &warm, None, &mut Vec::new(), &mut Vec::new()).unwrap();
        for json_output in [false, true] {
            for queries in [["pelican", "absent-needle"], ["absent-one", "absent-two"]] {
                let mut expected_out = String::new();
                let mut expected_err = output_text(
                    "find: searching all 1 sessions with no time window; pass --since (for example --since 7d) to narrow\nSearching 1 sessions for 2 queries\n",
                    cfg!(windows),
                    false,
                );
                let mut out_boundaries = Vec::new();
                let mut err_boundaries = vec![expected_err.len()];
                let mut found = false;
                // Reconstruct the original buffered bytes from single-query output.
                for query in queries {
                    let mut args = vec![
                        "agent-traces",
                        "find",
                        query,
                        "--hits",
                        "0",
                        "--harness",
                        "claude",
                        "--cwd",
                        "/test",
                    ];
                    if json_output {
                        args.push("--json");
                    }
                    let cmd = Cli::parse_from(args).command.unwrap();
                    let part =
                        execute_with_writers(&ctx, &cmd, None, &mut Vec::new(), &mut Vec::new())
                            .unwrap();
                    assert_eq!(part.exit_code, if query == "pelican" { 0 } else { 1 });
                    found |= part.exit_code == 0;
                    if json_output {
                        let matches = part
                            .stdout
                            .lines()
                            .map(|l| serde_json::from_str::<Value>(l).unwrap())
                            .collect::<Vec<_>>();
                        let total = matches.len();
                        expected_out.push_str(&output_text(
                            &format!(
                                "{}\n",
                                json!({"query":query,"total":total,"matches":matches})
                            ),
                            cfg!(windows),
                            false,
                        ));
                    } else {
                        expected_out.push_str(&output_text(
                            &format!("Query: {query}\n{}", part.stdout),
                            cfg!(windows),
                            false,
                        ));
                    }
                    expected_err.push_str(&output_text(
                        &format!("Query: {query}\n{}", part.stderr),
                        cfg!(windows),
                        false,
                    ));
                    out_boundaries.push(expected_out.len());
                    err_boundaries.push(expected_err.len());
                }
                let mut args = vec![
                    "agent-traces",
                    "find",
                    "-q",
                    queries[0],
                    "-q",
                    queries[1],
                    "--hits",
                    "0",
                    "--harness",
                    "claude",
                    "--cwd",
                    "/test",
                ];
                if json_output {
                    args.push("--json");
                }
                let cmd = Cli::parse_from(args).command.unwrap();
                let mut stdout = Capture::default();
                let mut stderr = Capture::default();
                let result =
                    execute_with_writers(&ctx, &cmd, None, &mut stdout, &mut stderr).unwrap();
                assert_eq!(stdout.bytes, expected_out.as_bytes());
                assert_eq!(stderr.bytes, expected_err.as_bytes());
                assert_eq!(stdout.flushes, out_boundaries);
                assert_eq!(stderr.flushes, err_boundaries);
                assert!(result.stdout.is_empty());
                assert!(result.stderr.is_empty());
                assert_eq!(result.exit_code, if found { 0 } else { 1 });
                for on_flush in [false, true] {
                    let mut broken = FailingWriter {
                        on_flush,
                        kind: io::ErrorKind::BrokenPipe,
                    };
                    let error =
                        execute_with_writers(&ctx, &cmd, None, &mut broken, &mut Vec::new())
                            .err()
                            .unwrap();
                    assert_eq!(stdout_exit_code(&error), Some(0));
                    let mut failed = FailingWriter {
                        on_flush,
                        kind: io::ErrorKind::PermissionDenied,
                    };
                    let error =
                        execute_with_writers(&ctx, &cmd, None, &mut failed, &mut Vec::new())
                            .err()
                            .unwrap();
                    // Same as the buffered path before streaming: print the error, exit 1.
                    assert_eq!(stdout_exit_code(&error), Some(1));
                    assert_eq!(stdout_exit_code(&anyhow::anyhow!("other failure")), None);
                    let mut failed_stderr = FailingWriter {
                        on_flush,
                        kind: io::ErrorKind::BrokenPipe,
                    };
                    let result =
                        execute_with_writers(&ctx, &cmd, None, &mut Vec::new(), &mut failed_stderr)
                            .unwrap();
                    assert_eq!(result.exit_code, if found { 0 } else { 1 });
                }
            }
        }
    }
}
