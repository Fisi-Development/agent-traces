//! A normalized store for sync, query, and export.
use crate::{
    adapters::{StoreAdapter, antigravity, claude, codex, grok, t3::T3},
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
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    iter::Peekable,
    path::{Path, PathBuf},
    str::Chars,
    sync::LazyLock,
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

pub fn event_key(harness: &str, source_key: &str, native_id: &str, block_idx: usize) -> String {
    sha256_hex(format!("{harness}|{source_key}|{native_id}|{block_idx}").as_bytes())[..32]
        .to_owned()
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
    scan_shell(&mut chars, false, &mut segments, 0);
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
                    scan_shell(chars, true, segments, nest + 1);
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
                    scan_shell(chars, true, segments, nest + 1);
                }
            }
            '`' => {
                active = true;
                let inner = read_backtick(chars);
                if nest < 8 {
                    let mut sub = inner.chars().peekable();
                    scan_shell(&mut sub, false, segments, nest + 1);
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
                                scan_shell(chars, true, segments, nest + 1);
                            }
                        }
                        '`' => {
                            let inner = read_backtick(chars);
                            if nest < 8 {
                                let mut sub = inner.chars().peekable();
                                scan_shell(&mut sub, false, segments, nest + 1);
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
    append: bool,
    unparsed_deliveries: i64,
    commit_tool_calls: HashMap<String, bool>,
}

impl SessionWriter<'_> {
    fn is_commit_tool_call(&mut self, call_id: &str) -> Result<bool> {
        if let Some(&creates_commit) = self.commit_tool_calls.get(call_id) {
            return Ok(creates_commit);
        }
        if !self.append {
            return Ok(false);
        }
        let found: Option<(Option<String>, Option<String>)> = self
            .tx
            .prepare_cached(
                "SELECT tool_name,tool_input FROM events
                 WHERE session_id=?1 AND host=?2 AND tool_use_id=?3 AND role='tool_use'
                 ORDER BY seq DESC LIMIT 1",
            )?
            .query_row(params![self.session_id, self.host, call_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let creates_commit = found
            .and_then(|(name, input)| name.zip(input))
            .is_some_and(|(name, input)| shell_tool_commits(&name, &input));
        self.commit_tool_calls
            .insert(call_id.to_owned(), creates_commit);
        Ok(creates_commit)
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
        let call_id = event.tool_use_id.or(event.id);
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
            let creates_commit = event
                .name
                .as_deref()
                .zip(tool_input.as_deref())
                .is_some_and(|(name, input)| shell_tool_commits(name, input));
            self.commit_tool_calls.insert(id.to_owned(), creates_commit);
        }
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
            && self.is_commit_tool_call(id)?
        {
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
    sha256_hex(&window[window.len().saturating_sub(TAIL as usize)..])
}

fn stream_lines(
    ctx: &Context,
    writer: &mut SessionWriter<'_>,
    mut reader: Box<dyn BufRead>,
    full_steps: Option<&Path>,
    mut mark: Watermark,
    mut window: Vec<u8>,
    metadata_copies: &mut CopySet,
) -> Result<Watermark> {
    let mut step_cache = None;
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
                let id = if writer.harness == "claude" {
                    opt_s(&record, "uuid")
                } else {
                    opt_s(&record, "id")
                };
                let native = id.unwrap_or_else(|| format!("byte:{offset}"));
                let record = if full_steps.is_some() {
                    antigravity::expand_step(ctx, full_steps, &mut step_cache, record)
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
    let key = sha256_hex(format!("{host}|{harness}|{}|{raw_id}", s(row, "home")).as_bytes());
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
    let full_steps = (harness == "antigravity")
        .then(|| antigravity::full_transcript(&source))
        .flatten();
    let version = latest_source(row, transcript.as_deref().filter(|_| mode == "compressed"))?;
    let revision = match (harness, full_steps.as_deref()) {
        ("claude", _) => claude::PARSER_REVISION.to_owned(),
        ("antigravity", Some(full)) => {
            format!("expanded:{}:", latest_source(&Value::Null, Some(full))?)
        }
        _ => String::new(),
    };
    let version = format!("{revision}{version}");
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
        sha256_hex(&tail(&mut file, length)?)
    } else {
        String::new()
    };
    let mut window = Vec::new();
    let mut append = false;
    if let Some(old) = &old
        && !full
        && !scope_changed
        && old.mode == mode
        && old
            .version
            .rsplit_once(':')
            .map_or("", |(prefix, _)| prefix)
            == revision.trim_end_matches(':')
    {
        if let Some(file) = &mut file {
            let size = file.metadata()?.len();
            if old.offset <= size {
                window = tail(file, old.offset)?;
                append = sha256_hex(&window) == old.tail;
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
        append,
        unparsed_deliveries: 0,
        commit_tool_calls: HashMap::new(),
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
            full_steps.as_deref(),
            mark,
            window,
            &mut metadata_copies,
        )?;
    } else if mode == "compressed" {
        mark = stream_lines(
            ctx,
            &mut writer,
            jsonl::open(transcript.as_ref().unwrap())?,
            full_steps.as_deref(),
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
    if harness == "claude" {
        let counter = format!("delivery_gap:{host}:{session_id}");
        if !append {
            tx.execute("DELETE FROM meta WHERE key=?", [&counter])?;
        }
        if writer.unparsed_deliveries > 0 {
            tx.execute("INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=meta.value+excluded.value",params![counter,writer.unparsed_deliveries])?;
        }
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
        coverage.insert(harness, stats);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_key_stays_the_first_32_hex_chars_of_sha256() {
        assert_eq!(
            event_key("claude", "home", "abc", 0),
            "5e58009a9116c4aa1285417b2bca4e53"
        );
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
}
