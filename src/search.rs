//! Python-reference search ranking, with an in-process streaming candidate scan.
use crate::storage::jsonl::{escapable, fold, json_content};
pub use crate::util::event_text;
use crate::{
    adapters::{opencode::OpenCode, t3::t3_store_tables},
    context::Context,
    model::{Event, Session},
    util::{label, one_line, parse_ts, s},
};
use anyhow::{Result, bail};
use regex::bytes::{Regex, RegexBuilder};
use rusqlite::params_from_iter;
use std::{
    collections::{HashMap, HashSet},
    io::BufRead,
    path::Path,
};

#[derive(Clone, Debug)]
pub struct SearchOptions {
    pub terms: Vec<String>,
    pub scope: String,
    pub sort: String,
    pub include_self: bool,
    pub limit: usize,
}
impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            terms: vec![],
            scope: "prompts".into(),
            sort: "relevance".into(),
            include_self: false,
            limit: 15,
        }
    }
}
#[derive(Debug)]
pub struct SearchMatch {
    pub row: Session,
    pub hits: Vec<Event>,
    pub score: f64,
    pub match_kind: String,
}
#[derive(Debug)]
pub struct SearchResult {
    pub rows: Vec<SearchMatch>,
    pub total: usize,
}

pub fn roles(scope: &str) -> Result<&'static [&'static str]> {
    Ok(match scope {
        "prompts" => &["prompt", "command"],
        "assistant" => &["assistant"],
        "tools" => &["tool"],
        "results" => &["result"],
        "all" => &[
            "prompt",
            "command",
            "assistant",
            "tool",
            "result",
            "system",
            "notice",
        ],
        _ => bail!("unknown search scope: {scope}"),
    })
}
/// Decimal formatting rounds the exact binary float, as Python round(value, 2) does.
pub fn rounded_score(score: f64) -> f64 {
    format!("{score:.2}").parse().unwrap_or(score)
}
pub fn snippet(text: &str, terms: &[String], width: usize) -> String {
    let low = text.to_lowercase();
    let pos = terms
        .iter()
        .filter_map(|t| low.find(&t.to_lowercase()))
        .map(|b| low[..b].chars().count())
        .min()
        .unwrap_or(0);
    let start = pos.saturating_sub(width / 3);
    format!(
        "{}{}",
        if start > 0 { "…" } else { "" },
        one_line(
            &text.chars().skip(start).take(width).collect::<String>(),
            width
        )
    )
}
#[cfg(test)]
thread_local! {
    static PREFILTER_READS: std::cell::RefCell<HashMap<std::path::PathBuf, usize>> =
        std::cell::RefCell::new(HashMap::new());
}
#[cfg(test)]
fn file_matches(ctx: &Context, harness: &str, path: &Path, patterns: &[Regex]) -> bool {
    file_matches_multi(ctx, harness, path, &[patterns.to_vec()]).is_some_and(|found| found[0])
}
/// None when the transcript no longer exists: an index row (Codex state_5.sqlite)
/// can outlive its deleted rollout, and that is a missing session, not an
/// unreadable store.
fn file_matches_multi(
    ctx: &Context,
    harness: &str,
    path: &Path,
    queries: &[Vec<Regex>],
) -> Option<Vec<bool>> {
    Some(
        match file_matches_multi_inner(ctx, harness, path, queries) {
            Ok(found) => found,
            Err((_, error)) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err((found, error)) => {
                ctx.diagnostic(
                    "store_unreadable",
                    Some(harness),
                    Some(path),
                    error.to_string(),
                );
                found
            }
        },
    )
}
#[cfg(test)]
fn file_matches_inner(path: &Path, patterns: &[Regex]) -> std::io::Result<bool> {
    Ok(
        file_matches_multi_inner(&Context::from_env(), "claude", path, &[patterns.to_vec()])
            .map_err(|(_, error)| error)?[0],
    )
}
fn file_matches_multi_inner(
    ctx: &Context,
    harness: &str,
    path: &Path,
    queries: &[Vec<Regex>],
) -> std::result::Result<Vec<bool>, (Vec<bool>, std::io::Error)> {
    #[cfg(test)]
    PREFILTER_READS.with(|reads| *reads.borrow_mut().entry(path.to_path_buf()).or_default() += 1);
    let full = (harness == "antigravity")
        .then(|| crate::adapters::antigravity::full_transcript(path))
        .flatten();
    let path = full.as_deref().unwrap_or(path);
    let mut reader =
        crate::storage::jsonl::open(path).map_err(|error| (vec![false; queries.len()], error))?;
    let mut seen: Vec<_> = queries
        .iter()
        .map(|patterns| vec![false; patterns.len()])
        .collect();
    let mut remaining: Vec<_> = queries.iter().map(Vec::len).collect();
    let mut line = Vec::new();
    let mut record_number = 0;
    let mut offset = 0;
    loop {
        line.clear();
        // A query already satisfied before a later read error would have stopped
        // here in a single-query scan, so preserve its successful result.
        if reader
            .read_until(b'\n', &mut line)
            .map_err(|error| (remaining.iter().map(|n| *n == 0).collect(), error))?
            == 0
        {
            return Ok(remaining.iter().map(|n| *n == 0).collect());
        }
        record_number += 1;
        if let Err(error) = crate::storage::jsonl::validate(&line) {
            crate::storage::jsonl::report_record(
                ctx,
                Some(harness),
                path,
                offset,
                record_number - 1,
                &line,
                &error,
            );
        }
        offset += line.len() as u64;
        for ((patterns, seen), remaining) in queries.iter().zip(&mut seen).zip(&mut remaining) {
            for (pattern, seen) in patterns.iter().zip(seen) {
                if !*seen && pattern.is_match(&line) {
                    *seen = true;
                    *remaining -= 1;
                }
            }
        }
        if remaining.iter().all(|n| *n == 0) {
            return Ok(vec![true; queries.len()]);
        }
    }
}
// Opening read-only participates in the existing WAL. Never issue journal_mode=WAL,
// which would mutate a live database. SQLite read transactions remain short-lived.
//
// `within` names the ids (T3 thread ids, OpenCode session ids) the caller will keep.
// Each query then reads only those ids' rows through the store's index on the id
// column, so a narrow `--since` window costs its own rows, not a scan of every row
// in a multi-GB store. `None` reads every row.
fn sql_candidates(
    ctx: &Context,
    harness: &str,
    terms: &[String],
    roles: &[&str],
    within: Option<&HashSet<String>>,
) -> Result<HashSet<String>> {
    if within.is_some_and(HashSet::is_empty) {
        return Ok(HashSet::new());
    }
    if harness == "t3" {
        // T3 keeps v1 threads in state.sqlite and orchestrator v2 threads in
        // statev2.sqlite; a thread's transcript lives in one of them. Each
        // store reports its own error and keeps the other store's matches.
        let dir = ctx.home.join(".t3").join("userdata");
        let mut ids = HashSet::new();
        for (file, v2) in [("state.sqlite", false), ("statev2.sqlite", true)] {
            let path = dir.join(file);
            if !path.exists() {
                continue;
            }
            let found = crate::storage::sqlite::open(ctx, harness, &path).and_then(|con| {
                if v2 && !t3_store_tables(&con)?.messages {
                    return Ok(HashSet::new());
                }
                t3_candidates(&con, v2, terms, roles, within)
            });
            match found {
                Ok(found) => ids.extend(found),
                Err(e) => ctx.diagnostic(
                    "store_unreadable",
                    Some(harness),
                    Some(&path),
                    e.to_string(),
                ),
            }
        }
        return Ok(ids);
    }
    // The adapter owns the database path; a copy here drifted once already
    // (an empty XDG_DATA_HOME resolved to a relative opencode/opencode.db).
    let path = OpenCode::path(ctx);
    if !path.exists() {
        return Ok(HashSet::new());
    }
    let con = crate::storage::sqlite::open(ctx, harness, &path)?;
    register_may_hold(&con)?;
    let query = |sql: &str, args: Vec<String>| -> Result<HashSet<String>> {
        Ok(con
            .prepare(sql)?
            .query_map(params_from_iter(args), |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let mut ids = HashSet::new();
    let types = if roles.iter().all(|r| matches!(*r, "prompt" | "command")) {
        vec!["user"]
    } else {
        vec!["user", "assistant", "synthetic", "system"]
    };
    let sql = |only: &str, cond: &str| {
        format!(
            "select distinct session_id from session_message where {only}type in ({}) and {cond}",
            vec!["?"; types.len()].join(",")
        )
    };
    // OpenCode 2.x keeps assistant text and tool calls in `session_part`, not inline.
    // Only the part types the scope's roles come from: `text` gives assistant events,
    // `tool` gives tool calls and results.
    let mut part_types = Vec::new();
    if roles.contains(&"assistant") {
        part_types.push("text".to_owned());
    }
    if roles.iter().any(|r| matches!(*r, "tool" | "result")) {
        part_types.push("tool".to_owned());
    }
    let part_sql = |only: &str, cond: &str| {
        format!(
            "select distinct session_id from session_part where {only}type in ({}) and {cond}",
            vec!["?"; part_types.len()].join(",")
        )
    };
    let parts =
        !part_types.is_empty() && crate::storage::sqlite::table_exists(&con, "session_part")?;
    // A tool call's name and input are separate JSON fields of one row (an inline
    // `session_message` block or a `session_part`), so a tool scope splits the term.
    let tools = spans_tool_fields(roles);
    for (i, term) in terms.iter().enumerate() {
        // After the first term, only sessions that held every earlier term can matter.
        let (only, only_args) = only_ids("session_id", if i == 0 { within } else { Some(&ids) });
        let (cond, term_args) = if tools {
            tool_term(&["data"], term)
        } else {
            sql_term("data", term)
        };
        let mut args = only_args.clone();
        args.extend(types.iter().map(|t| t.to_string()));
        args.extend(term_args.iter().cloned());
        let mut got = query(&sql(&only, &cond), args)?;
        if parts {
            let mut args = only_args;
            args.extend(part_types.iter().cloned());
            args.extend(term_args);
            got.extend(query(&part_sql(&only, &cond), args)?);
        }
        if i == 0 {
            ids = got;
        } else {
            ids.retain(|id| got.contains(id));
        }
        if ids.is_empty() {
            break;
        }
    }
    Ok(ids)
}
/// The leading `where` clause that keeps only rows whose `column` is one of `ids`, and
/// its argument (the ids as one JSON array, so any number fits one parameter). SQLite
/// drives the lookup from the list through the store's index on `column`.
fn only_ids(column: &str, ids: Option<&HashSet<String>>) -> (String, Vec<String>) {
    match ids {
        Some(ids) => {
            let mut ids: Vec<&String> = ids.iter().collect();
            ids.sort();
            (
                format!("{column} in (select value from json_each(?)) and "),
                vec![serde_json::to_string(&ids).expect("string ids serialize")],
            )
        }
        None => (String::new(), Vec::new()),
    }
}
/// T3 threads whose messages or completed tools hold every term, from the
/// v1 (`state.sqlite`) or v2 (`statev2.sqlite`) projection tables.
fn t3_candidates(
    con: &rusqlite::Connection,
    v2: bool,
    terms: &[String],
    roles: &[&str],
    within: Option<&HashSet<String>>,
) -> Result<HashSet<String>> {
    register_may_hold(con)?;
    let query = |sql: &str, args: Vec<String>| -> Result<HashSet<String>> {
        Ok(con
            .prepare(sql)?
            .query_map(params_from_iter(args), |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let (messages, text, tools, tool_kind) = if v2 {
        (
            "orchestration_v2_projection_messages",
            "payload_json",
            "orchestration_v2_projection_turn_items",
            "type in ('command_execution','dynamic_tool','file_change','file_search','web_search') and status in ('completed','failed')",
        )
    } else {
        (
            "projection_thread_messages",
            "text",
            "projection_thread_activities",
            "kind='tool.completed'",
        )
    };
    let mut msg_roles = Vec::new();
    if roles.iter().any(|r| matches!(*r, "prompt" | "command")) {
        msg_roles.push("user".to_owned());
    }
    if roles.contains(&"assistant") {
        msg_roles.push("assistant".to_owned());
    }
    let tool_rows = spans_tool_fields(roles);
    // The scorer counts a thread that holds every term across its events, so each
    // term finds its threads in any eligible row, and the threads are intersected,
    // as OpenCode's sessions are.
    let mut ids = HashSet::new();
    for (i, term) in terms.iter().enumerate() {
        // After the first term, only threads that held every earlier term can matter.
        let (only, only_args) = only_ids("thread_id", if i == 0 { within } else { Some(&ids) });
        let mut got = HashSet::new();
        if !msg_roles.is_empty() {
            let (cond, args) = sql_term(text, term);
            let sql = format!(
                "select distinct thread_id from {messages} where {only}role in ({}) and {cond}",
                vec!["?"; msg_roles.len()].join(","),
            );
            let mut all = only_args.clone();
            all.extend(msg_roles.iter().cloned());
            all.extend(args);
            got.extend(query(&sql, all)?);
        }
        if tool_rows {
            // A v1 tool event takes its name and input from `summary` when the payload
            // holds none (adapters/t3.rs), so either column may hold the term.
            let columns: &[&str] = if v2 {
                &["payload_json"]
            } else {
                &["payload_json", "summary"]
            };
            let (cond, args) = tool_term(columns, term);
            let mut all = only_args;
            all.extend(args);
            got.extend(query(
                &format!(
                    "select distinct thread_id from {tools} where {only}{tool_kind} and {cond}"
                ),
                all,
            )?);
        }
        if i == 0 {
            ids = got;
        } else {
            ids.retain(|id| got.contains(id));
        }
        if ids.is_empty() {
            break;
        }
    }
    Ok(ids)
}
/// The SQL condition, and its arguments, under which `column` may hold `term` as the
/// scorer sees it: decoded and lowercased. A condition may keep extra rows; the scorer
/// decides, but a row it would match must never be dropped here. A term holding `%`
/// or `_` also keeps every row the LIKE prefilter before 0.4.25 kept, which read them
/// as wildcards, so no row that prefilter let through is lost.
fn sql_term(column: &str, term: &str) -> (String, Vec<String>) {
    let held = format!("agent_traces_may_hold({column}, ?)");
    if term.contains(['%', '_']) {
        (
            format!("({held} or {column} like ?)"),
            vec![term.to_owned(), format!("%{term}%")],
        )
    } else {
        (held, vec![term.to_owned()])
    }
}
/// Whether the scope reads tool events, whose text a raw row or line does not hold
/// in one piece (see `tool_words`).
fn spans_tool_fields(roles: &[&str]) -> bool {
    roles.iter().any(|r| matches!(*r, "tool" | "result"))
}
/// What a raw tool row or line must hold for its tool event to hold `term`, longest
/// first. A tool event's text joins its name and its input with a space
/// (`util::event_text`) and renders an object input with `": "` and `", "`, while the
/// raw row keeps the name and the input in separate fields (or T3 v1 columns) written
/// without those spaces. So a term with whitespace may span them, and each of its
/// words is looked for instead. Only the longest few distinct words are kept, which
/// keeps a superset and keeps a long phrase under SQLite's expression depth limit;
/// the scorer checks the phrase. A term that is only whitespace stays whole.
fn tool_words(term: &str) -> Vec<&str> {
    const MAX_WORDS: usize = 8;
    let mut words: Vec<&str> = term.split_whitespace().collect();
    if words.is_empty() {
        words = vec![term];
    }
    words.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    words.dedup();
    words.truncate(MAX_WORDS);
    words
}
/// The condition under which a tool row may hold `term` across `columns`: each of its
/// `tool_words` is in some column.
fn tool_term(columns: &[&str], term: &str) -> (String, Vec<String>) {
    let mut conds = Vec::new();
    let mut args = Vec::new();
    for word in tool_words(term) {
        let mut any = Vec::new();
        for column in columns {
            let (cond, more) = sql_term(column, word);
            any.push(cond);
            args.extend(more);
        }
        conds.push(format!("({})", any.join(" or ")));
    }
    (conds.join(" and "), args)
}
/// What `agent_traces_may_hold` looks for, built once per statement from its constant
/// term argument (SQLite auxiliary data).
struct Needle {
    /// The folded term and its folded JSON-escaped spelling.
    forms: [String; 2],
    /// A byte search that settles a match: an ASCII term's two spellings in ASCII case.
    sure: Option<Regex>,
    /// A byte search every row that may hold the term passes, apart from rows holding
    /// a JSON escape that could spell any character (`\u`, `\/`), which are decoded.
    /// For an ASCII term: KELVIN SIGN and CAPITAL I WITH DOT ABOVE, the only non-ASCII
    /// letters that lowercase to ASCII. For a non-ASCII term: every character whose
    /// lowercase holds the folded term's first non-ASCII character, from the same
    /// Unicode tables the scorer uses. None when no such gate is sound.
    gate: Option<Regex>,
}
impl Needle {
    fn new(term: &str) -> std::result::Result<Self, regex::Error> {
        let escaped = json_content(term);
        let forms = [fold(term), fold(&escaped)];
        let literals = |chars: &[char]| {
            let alts: Vec<String> = chars
                .iter()
                .map(|c| regex::escape(&c.to_string()))
                .collect();
            RegexBuilder::new(&alts.join("|")).build()
        };
        let (sure, gate) = if term.is_ascii() {
            let sure = RegexBuilder::new(&format!(
                "{}|{}",
                regex::escape(term),
                regex::escape(&escaped)
            ))
            .case_insensitive(true)
            .unicode(false)
            .build()?;
            (Some(sure), Some(literals(&['\u{212A}', '\u{130}'])?))
        } else {
            // A lossily decoded row holds U+FFFD for any invalid byte, so a term
            // holding one gets no gate.
            let gate = match forms[0].chars().find(|c| !c.is_ascii()) {
                Some(x) if x != char::REPLACEMENT_CHARACTER => {
                    let to_x: Vec<char> = (0..=0x10FFFFu32)
                        .filter_map(char::from_u32)
                        .filter(|c| c.to_lowercase().any(|l| l == x || (x == 'σ' && l == 'ς')))
                        .collect();
                    Some(literals(&to_x)?)
                }
                _ => None,
            };
            (None, gate)
        };
        Ok(Self { forms, sure, gate })
    }
    /// Whether a row may hold the term once decoded and lowercased like the scorer.
    fn may_hold(&self, row: &[u8]) -> bool {
        let found = |text: &str| {
            let low = fold(text);
            self.forms.iter().any(|f| low.contains(f.as_str()))
        };
        if self.sure.as_ref().is_some_and(|r| r.is_match(row)) {
            return true;
        }
        let escapes = memchr::memmem::find(row, b"\\u").is_some()
            || memchr::memmem::find(row, b"\\/").is_some();
        if !escapes && self.gate.as_ref().is_some_and(|g| !g.is_match(row)) {
            return false;
        }
        // Lossy, as the adapters decode: an invalid byte reads as U+FFFD.
        let text = String::from_utf8_lossy(row);
        if found(&text) {
            return true;
        }
        // A row that may spell a character as an escape is also read as JSON and
        // written back the way `json_content` spells the term. The row as stored was
        // tried first: T3 v1 `text` is plain text, never decoded by the scorer.
        escapes
            && serde_json::from_str::<serde_json::Value>(&text).is_ok_and(|v| found(&v.to_string()))
    }
}
/// `agent_traces_may_hold(text, term)`: whether the row may hold the term as the
/// scorer sees it (decoded, lowercased). A NULL or non-text row holds nothing.
/// An ASCII term costs one ASCII-case byte search per row, as LIKE did, and a
/// non-ASCII term one literal search; only rows that pass those, or hold a JSON
/// escape, are lowercased, and only the latter are parsed. OpenCode and T3 write JSON
/// with `JSON.stringify`, which keeps letters literal (on 6 Dec 2026 no row in either
/// store escaped a character above U+007F, while about one in a hundred held `\u`
/// from paths and terminal colour codes).
fn register_may_hold(con: &rusqlite::Connection) -> rusqlite::Result<()> {
    use rusqlite::functions::FunctionFlags;
    use rusqlite::types::ValueRef;
    con.create_scalar_function(
        "agent_traces_may_hold",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |f| {
            let needle = f.get_or_create_aux(1, |term| match term {
                ValueRef::Text(t) => Needle::new(&String::from_utf8_lossy(t)),
                _ => Needle::new(""),
            })?;
            Ok(match f.get_raw(0) {
                ValueRef::Text(b) | ValueRef::Blob(b) => needle.may_hold(b),
                _ => false,
            })
        },
    )
}
struct Doc {
    event: Event,
    tf: Vec<f64>,
    length: usize,
    first: bool,
}
/// One session's scored events and its share of the corpus statistics.
struct Scanned {
    docs: Vec<Doc>,
    covered: HashSet<String>,
    n_docs: usize,
    total_len: usize,
    df: Vec<usize>,
}
impl Scanned {
    fn listed(&self, lows: &[String]) -> bool {
        !self.docs.is_empty() && self.covered.len() == lows.len()
    }
}
fn scan(
    events: impl Iterator<Item = Event>,
    lows: &[String],
    scope: &[&str],
    first: &str,
) -> Scanned {
    let mut out = Scanned {
        docs: Vec::new(),
        covered: HashSet::new(),
        n_docs: 0,
        total_len: 0,
        df: vec![0; lows.len()],
    };
    for event in events {
        if !scope.contains(&event.role.as_str()) {
            continue;
        }
        let low = event_text(&event).to_lowercase();
        let length = low.matches(' ').count() + 1;
        let is_first = !first.is_empty()
            && matches!(event.role.as_str(), "prompt" | "command")
            && one_line(&low, 80) == first;
        out.n_docs += 1;
        out.total_len += length;
        let tf: Vec<f64> = lows.iter().map(|t| term_frequency(&low, t)).collect();
        if !tf.iter().any(|n| *n > 0.0) {
            continue;
        }
        // Python increments a dict entry once for each duplicate query term.
        for (i, t) in lows.iter().enumerate() {
            if tf[i] > 0.0 {
                out.covered.insert(t.clone());
                for (j, u) in lows.iter().enumerate() {
                    if u == t {
                        out.df[j] += 1;
                    }
                }
            }
        }
        out.docs.push(Doc {
            event,
            tf,
            length,
            first: is_first,
        });
    }
    out
}
fn bm25(tf: &[f64], length: usize, idf: &[f64], avgdl: f64) -> f64 {
    tf.iter()
        .zip(idf)
        .filter(|(f, _)| **f > 0.0)
        .map(|(f, idf)| idf * f * 2.2 / (f + 1.2 * (0.25 + 0.75 * length as f64 / avgdl)))
        .sum()
}
/// A mention of a hyphenated term inside a longer name, such as `k7-latch` in
/// `impl-k7-latch-r1`, counts this much of a whole-name mention.
const EMBEDDED_NAME_WEIGHT: f64 = 0.25;
/// Occurrences of a lowercased term in lowercased text. A plain term keeps the
/// Python reference's substring count. A hyphenated term is a name: an occurrence
/// that a name character (alphanumeric, `_` or `-`) touches on either side is
/// embedded in a longer name and weighs EMBEDDED_NAME_WEIGHT.
fn term_frequency(text: &str, term: &str) -> f64 {
    if !term.contains('-') {
        return text.matches(term).count() as f64;
    }
    let name_char = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    text.match_indices(term)
        .map(|(i, _)| {
            let before = text[..i].chars().next_back();
            let after = text[i + term.len()..].chars().next();
            if before.is_some_and(name_char) || after.is_some_and(name_char) {
                EMBEDDED_NAME_WEIGHT
            } else {
                1.0
            }
        })
        .sum()
}
/// The line filter for one term: a raw transcript line that may hold it.
fn term_pattern(t: &str) -> std::result::Result<Regex, regex::Error> {
    // The term as a JSON line may spell it: a mark (a quote, backslash, angle
    // bracket and so on) as itself, its short JSON escape or a `\u` escape. An
    // ASCII letter spelled as `\u` is not looked for: no writer the stores use
    // escapes one.
    let spelled: String = t
        .chars()
        .map(|c| {
            if !c.is_ascii() || !escapable(c) {
                return regex::escape(&c.to_string());
            }
            let mut forms = vec![
                regex::escape(&c.to_string()),
                format!("\\\\u{:04x}", c as u32),
            ];
            let short = json_content(&c.to_string());
            if short != c.to_string() {
                forms.push(regex::escape(&short));
            }
            if c == '/' {
                forms.push("\\\\/".into());
            }
            format!("(?:{})", forms.join("|"))
        })
        .collect();
    // A non-ASCII term may be spelled with JSON `\u` escapes, so a file
    // holding one stays a candidate. Simple case folding also misses the
    // one character whose Unicode lowercase expands, U+0130 (to `i` and
    // U+0307), and letters newer than the regex crate's case tables:
    // the term's own lowercase and uppercase and U+0130 itself are
    // alternatives too, and for an ASCII term with an `i`, U+0130 alone.
    // The line filter and the decoded text then decide.
    let pattern = if !t.is_ascii() {
        format!(
            "{spelled}|{}|{}|\\\\u|{}",
            regex::escape(&t.to_lowercase()),
            regex::escape(&t.to_uppercase()),
            '\u{130}'
        )
    } else if t.to_ascii_lowercase().contains('i') {
        format!("{spelled}|{}", '\u{130}')
    } else {
        spelled
    };
    RegexBuilder::new(&pattern).case_insensitive(true).build()
}
/// Select sessions whose raw sources contain every term without parsing their events.
/// Keeps harness encounter order and the reference SQL role predicates.
pub fn prefilter_candidates(
    ctx: &Context,
    rows: Vec<Session>,
    terms: &[String],
    scope: &[&str],
) -> Result<Vec<Session>> {
    Ok(prefilter_candidates_multi(ctx, rows, &[terms.to_vec()], scope)?.remove(0))
}
/// Select each query's candidates in one shared pass through transcript sources.
pub fn prefilter_candidates_multi(
    ctx: &Context,
    rows: Vec<Session>,
    queries: &[Vec<String>],
    scope: &[&str],
) -> Result<Vec<Vec<Session>>> {
    let mut candidates: Vec<_> = queries
        .iter()
        .map(|terms| {
            if terms.is_empty() {
                rows.clone()
            } else {
                Vec::new()
            }
        })
        .collect();
    if queries.iter().all(Vec::is_empty) {
        return Ok(candidates);
    }
    // A file holds a tool event's term when it holds each of the term's tool words.
    let tools = spans_tool_fields(scope);
    let patterns = queries
        .iter()
        .map(|terms| {
            terms
                .iter()
                .flat_map(|t| {
                    if tools {
                        tool_words(t)
                    } else {
                        vec![t.as_str()]
                    }
                })
                .map(term_pattern)
                .collect::<std::result::Result<Vec<_>, _>>()
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // Keep harness encounter order and stable ordering within every harness.
    let mut groups: Vec<(String, Vec<Session>)> = Vec::new();
    for row in rows {
        let h = s(&row, "harness").to_owned();
        if let Some((_, rs)) = groups.iter_mut().find(|(key, _)| *key == h) {
            rs.push(row);
        } else {
            groups.push((h, vec![row]));
        }
    }
    // The index answers the prompts and assistant scopes without reading transcripts;
    // whatever it cannot vouch for in this query is scanned raw below.
    let mut run = crate::index::Run::new(queries, scope);
    let file_groups: Vec<(String, Vec<String>)> = groups
        .iter()
        .filter(|(h, _)| crate::index::indexes(h))
        .map(|(h, rs)| {
            (
                h.clone(),
                rs.iter().map(|r| s(r, "path").to_owned()).collect(),
            )
        })
        .collect();
    run.prepare(ctx, &file_groups, queries);
    let mut memo = HashMap::new();
    for (h, rs) in groups {
        if crate::index::indexes(&h) {
            let mut missing = 0usize;
            for row in rs {
                let p = s(&row, "path");
                let keep = memo.entry(p.to_owned()).or_insert_with(|| {
                    let found = match run.answer(p) {
                        crate::index::Answer::Keep(keep) => Some(keep),
                        crate::index::Answer::Gone => None,
                        crate::index::Answer::Raw => {
                            file_matches_multi(ctx, &h, &ctx.expand(p), &patterns)
                        }
                    };
                    missing += usize::from(found.is_none());
                    found
                });
                let Some(keep) = keep else { continue };
                for (i, terms) in queries.iter().enumerate() {
                    if !terms.is_empty() && keep[i] {
                        candidates[i].push(row.clone());
                    }
                }
            }
            if missing > 0 {
                // Deleted transcripts are not unreadable stores: count them once,
                // as information, so coverage of the files that exist stays complete.
                ctx.diagnostics.borrow_mut().push(crate::model::Diagnostic {
                    code: "not_found".into(),
                    severity: "info".into(),
                    harness: Some(h.clone()),
                    store_id: None,
                    message: format!(
                        "{missing} indexed session(s) skipped: transcript file no longer on disk"
                    ),
                    retryable: false,
                });
            }
        } else if matches!(h.as_str(), "t3" | "opencode") {
            for (i, terms) in queries.iter().enumerate() {
                if terms.is_empty() {
                    continue;
                }
                let window: HashSet<String> = rs.iter().map(|r| s(r, "id").to_owned()).collect();
                match sql_candidates(ctx, &h, terms, scope, Some(&window)) {
                    Ok(ids) => candidates[i]
                        .extend(rs.iter().filter(|r| ids.contains(s(r, "id"))).cloned()),
                    Err(e) => ctx.diagnostic("store_unreadable", Some(&h), None, e.to_string()),
                }
            }
        }
    }
    run.finish(ctx);
    Ok(candidates)
}
pub fn search(ctx: &Context, rows: Vec<Session>, options: &SearchOptions) -> Result<SearchResult> {
    let terms: Vec<String> = options
        .terms
        .iter()
        .filter(|t| !t.is_empty())
        .cloned()
        .collect();
    if terms.is_empty() {
        bail!("give at least one search term");
    }
    let scope = roles(&options.scope)?;
    let rows = rows
        .into_iter()
        .filter(|row| {
            options.include_self
                || !["id", "parent", "provider_id"]
                    .iter()
                    .any(|key| ctx.self_ids.contains(s(row, key)))
        })
        .collect();
    let candidates = prefilter_candidates(ctx, rows, &terms, scope)?;
    search_candidates(ctx, candidates, options)
}
/// Score candidates already selected for this query, preserving its BM25 corpus.
pub fn search_candidates(
    ctx: &Context,
    candidates: Vec<Session>,
    options: &SearchOptions,
) -> Result<SearchResult> {
    let terms: Vec<String> = options
        .terms
        .iter()
        .filter(|t| !t.is_empty())
        .cloned()
        .collect();
    if terms.is_empty() {
        bail!("give at least one search term");
    }
    let scope = roles(&options.scope)?;
    let lows: Vec<String> = terms.iter().map(|t| t.to_lowercase()).collect();
    // The record reader keeps a line that holds any needle. A tool event's line holds
    // each of its term's tool words, so the longest is enough.
    let needles: Vec<String> = if spans_tool_fields(scope) {
        lows.iter().map(|t| tool_words(t)[0].to_owned()).collect()
    } else {
        lows.clone()
    };
    let mut df = vec![0usize; lows.len()];
    let mut n_docs = 0usize;
    let mut total_len = 0usize;
    let mut sessions = Vec::new();
    ctx.skipped.set(0);
    for row in candidates {
        let skipped_before = ctx.skipped.get();
        let ad = crate::core::adapter(s(&row, "harness"))?;
        let first = one_line(s(&row, "first_prompt"), 80).to_lowercase();
        // A transcript the index answered in this query is scored from its stored
        // events: nothing is read or parsed, and nothing counts as skipped.
        let served = ctx
            .index_docs
            .borrow()
            .as_ref()
            .and_then(|d| d.events(ctx, s(&row, "path")));
        let events: Box<dyn Iterator<Item = crate::model::Event>> = match served {
            Some(events) => Box::new(events.into_iter()),
            None => match ad.events(ctx, &row, Some(&needles)) {
                Ok(e) => e,
                Err(e) => {
                    ctx.diagnostic(
                        "store_unreadable",
                        Some(s(&row, "harness")),
                        None,
                        e.to_string(),
                    );
                    continue;
                }
            },
        };
        // Corpus statistics are kept per session and counted only for a session that
        // covers every term. A candidate the prefilter kept without every term is not
        // listed, so it must not move idf or avgdl either: otherwise how wide a
        // superset prefilter is would change the scores of the sessions it lists.
        let mut scanned = scan(events, &lows, scope, &first);
        // The raw line filter skips lines without decoding them, and which lines it
        // skips depends on their spelling (a `\u` escape sends a line on to decode).
        // A listed session that had skipped lines is scanned again from every record,
        // as the index stores it, and hits and statistics all come from that one
        // stream: the adapter's record handling (Claude's uuid dedup, for one) may
        // choose differently once no line is skipped.
        if scanned.listed(&lows) && ctx.skipped.get() > skipped_before {
            let seen = ctx.diagnostics.borrow().len();
            if let Ok(all) = ad.events(ctx, &row, None) {
                scanned = scan(all, &lows, scope, &first);
            }
            // The first read already reported its errors; keep only new ones.
            let mut diagnostics = ctx.diagnostics.borrow_mut();
            let fresh = diagnostics.split_off(seen);
            for d in fresh {
                let repeat = diagnostics.iter().any(|e| {
                    (&e.code, &e.harness, &e.store_id, &e.message)
                        == (&d.code, &d.harness, &d.store_id, &d.message)
                });
                if !repeat {
                    diagnostics.push(d);
                }
            }
        }
        if scanned.listed(&lows) {
            n_docs += scanned.n_docs;
            total_len += scanned.total_len;
            for (total, n) in df.iter_mut().zip(scanned.df) {
                *total += n;
            }
            sessions.push((row, scanned.docs));
        }
    }
    let avgdl = if n_docs > 0 {
        total_len as f64 / n_docs as f64
    } else {
        1.0
    };
    let idf: Vec<f64> = df
        .iter()
        .map(|df| (1.0 + (n_docs as f64 - *df as f64 + 0.5) / (*df as f64 + 0.5)).ln())
        .collect();
    let mut matches = Vec::new();
    for (mut row, docs) in sessions {
        let mut scored: Vec<_> = docs
            .into_iter()
            .map(|d| {
                let weight = match d.event.role.as_str() {
                    "prompt" | "command" => 1.5,
                    "tool" => 0.8,
                    "result" | "system" => 0.5,
                    _ => 1.0,
                };
                (
                    bm25(&d.tf, d.length, &idf, avgdl) * weight * if d.first { 1.2 } else { 1.0 },
                    d,
                )
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        let title = format!("{} {}", label(&row), s(&row, "t3_title")).to_lowercase();
        let ttf: Vec<f64> = lows.iter().map(|t| term_frequency(&title, t)).collect();
        let title_score = 2.0 * bm25(&ttf, title.split_whitespace().count().max(1), &idf, avgdl);
        let score = scored[0].0 + 0.5 * (1.0 + scored.len() as f64).ln() + title_score;
        let match_kind = if ttf.iter().all(|n| *n > 0.0) {
            "title"
        } else if scored
            .iter()
            .any(|(_, d)| d.first && d.tf.iter().all(|n| *n > 0.0))
        {
            "first prompt"
        } else {
            ""
        }
        .to_owned();
        let full = scored.iter().any(|(_, d)| d.tf.iter().all(|n| *n > 0.0));
        let hits = scored
            .into_iter()
            .filter(|(_, d)| !full || d.tf.iter().all(|n| *n > 0.0))
            .map(|(_, d)| d.event)
            .collect();
        row["_score"] = serde_json::json!(rounded_score(score));
        row["_match"] = serde_json::json!(match_kind);
        matches.push(SearchMatch {
            row,
            hits,
            score,
            match_kind,
        });
    }
    sort_matches(&mut matches, &options.sort);
    let total = matches.len();
    matches.truncate(options.limit);
    Ok(SearchResult {
        rows: matches,
        total,
    })
}
fn sort_matches(matches: &mut [SearchMatch], sort: &str) {
    match sort {
        "oldest" => matches.sort_by_key(|m| m.hits.iter().map(|e| e.ts).min().flatten()),
        "recent" => matches.sort_by(|a, b| {
            let rank = |m: &SearchMatch| match m.match_kind.as_str() {
                "title" => 2,
                "first prompt" => 1,
                _ => 0,
            };
            rank(b)
                .cmp(&rank(a))
                .then_with(|| parse_ts(&b.row["updated"]).cmp(&parse_ts(&a.row["updated"])))
        }),
        _ => matches.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| parse_ts(&b.row["updated"]).cmp(&parse_ts(&a.row["updated"])))
        }),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multi_prefilter_matches_single_queries_and_reads_each_file_once() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_path_buf();
        let store = temp.path().join(".claude/projects/test");
        std::fs::create_dir_all(&store).unwrap();
        let mut rows = Vec::new();
        for (id, text) in [
            ("one", "Alpha\nbeta\n"),
            ("two", "beta gamma\n"),
            ("three", "unrelated\n"),
        ] {
            let path = store.join(format!("{id}.jsonl"));
            std::fs::write(&path, text).unwrap();
            rows.push(serde_json::json!({"harness":"claude", "id":id, "path":path}));
        }
        // Duplicate rows must share the same source read without changing order.
        rows.push(rows[0].clone());
        let queries = vec![
            vec!["alpha".into(), "beta".into()],
            vec!["beta".into()],
            vec!["absent".into()],
        ];
        let scope = roles("all").unwrap();
        let expected: Vec<_> = queries
            .iter()
            .map(|q| prefilter_candidates(&ctx, rows.clone(), q, scope).unwrap())
            .collect();
        PREFILTER_READS.with(|reads| reads.borrow_mut().clear());
        let actual = prefilter_candidates_multi(&ctx, rows, &queries, scope).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            actual
                .iter()
                .map(|rows| rows.iter().map(|row| s(row, "id")).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            vec![vec!["one", "one"], vec!["one", "two", "one"], vec![]]
        );
        PREFILTER_READS.with(|reads| {
            let reads = reads.borrow();
            assert_eq!(reads.len(), 3);
            assert!(reads.values().all(|count| *count == 1));
        });
    }
    #[test]
    fn multi_prefilter_preserves_hits_before_a_later_read_error() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};
        let ctx = Context::from_env();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("partial.jsonl.zst");
        let text = format!("\"needle\"\n{}", "\"other\"\n".repeat(50000));
        let mut bytes = compress_to_vec(text.as_bytes(), CompressionLevel::Fastest);
        bytes.extend_from_slice(b"invalid next frame");
        std::fs::write(&path, bytes).unwrap();
        let rows = vec![serde_json::json!({"harness":"codex", "id":"one", "path":path})];
        let queries = vec![vec!["needle".into()], vec!["absent".into()]];
        let scope = roles("all").unwrap();
        let expected: Vec<_> = queries
            .iter()
            .map(|q| prefilter_candidates(&ctx, rows.clone(), q, scope).unwrap())
            .collect();
        ctx.diagnostics.borrow_mut().clear();
        let actual = prefilter_candidates_multi(&ctx, rows.clone(), &queries, scope).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(actual, vec![rows, vec![]]);
        assert_eq!(ctx.diagnostics.borrow().len(), 1);
    }
    #[test]
    fn shared_prefilter_groups_stably_and_memoizes_source_errors() {
        let ctx = Context::from_env();
        let temp = tempfile::tempdir().unwrap();
        let hit = temp.path().join("hit.jsonl");
        std::fs::write(&hit, b"\"TARGET.rs\"\n").unwrap();
        let miss = temp.path().join("miss.jsonl");
        std::fs::write(&miss, b"\"other.rs\"\n").unwrap();
        let missing = temp.path().join("missing.jsonl");
        let row = |h: &str, id: &str, p: &Path| serde_json::json!({"harness":h,"id":id,"path":p.to_str().unwrap()});
        let rows = vec![
            row("codex", "one", &hit),
            row("claude", "two", &hit),
            row("codex", "three", &hit),
            row("grok", "miss", &miss),
            row("grok", "absent-a", &missing),
            row("grok", "absent-b", &missing),
        ];
        let selected =
            prefilter_candidates(&ctx, rows, &["target.rs".into()], roles("all").unwrap()).unwrap();
        assert_eq!(
            selected.iter().map(|r| s(r, "id")).collect::<Vec<_>>(),
            vec!["one", "three", "two"]
        );
        assert_eq!(ctx.diagnostics.borrow().len(), 1);
    }
    #[test]
    fn a_deleted_transcript_loses_its_index_rows_and_keeps_the_not_found_note() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_path_buf();
        ctx.cache_dir = temp.path().join("cache");
        let path = temp.path().join(".claude/projects/test/gone.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "{\"type\":\"user\",\"message\":{\"content\":\"alpha prompt\"}}\n",
        )
        .unwrap();
        let rows = vec![serde_json::json!({"harness":"claude","id":"gone","path":path})];
        let scope = roles("prompts").unwrap();
        let rows_in_index = || -> i64 {
            rusqlite::Connection::open(ctx.cache_dir.join(crate::index::FILE_NAME))
                .unwrap()
                .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
                .unwrap()
        };
        let kept = prefilter_candidates(&ctx, rows.clone(), &["alpha".into()], scope).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(rows_in_index(), 1);
        assert_eq!(
            ctx.index_summary.borrow().as_deref(),
            Some("0 indexed, 1 refreshed now, 0 scanned raw")
        );
        std::fs::remove_file(&path).unwrap();
        let kept = prefilter_candidates(&ctx, rows, &["alpha".into()], scope).unwrap();
        assert!(kept.is_empty());
        assert_eq!(rows_in_index(), 0);
        let diagnostics = ctx.diagnostics.borrow();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            (
                diagnostics[0].code.as_str(),
                diagnostics[0].severity.as_str()
            ),
            ("not_found", "info")
        );
    }
    #[test]
    fn content_search_reaches_a_compressed_rollout() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};
        let ctx = Context::from_env();
        let temp = tempfile::tempdir().unwrap();
        let indexed = temp.path().join("rollout-a.jsonl");
        std::fs::write(
            temp.path().join("rollout-a.jsonl.zst"),
            compress_to_vec(
                &b"{\"t\":\"a needle here\"}\n"[..],
                CompressionLevel::Fastest,
            ),
        )
        .unwrap();
        assert!(file_matches(
            &ctx,
            "codex",
            &indexed,
            &[Regex::new("needle").unwrap()]
        ));
        assert!(!file_matches(
            &ctx,
            "codex",
            &indexed,
            &[Regex::new("absent").unwrap()]
        ));
        assert!(ctx.diagnostics.borrow().is_empty());
    }
    #[test]
    fn unreadable_source_reports_partial_coverage_but_no_match_does_not() {
        let ctx = Context::from_env();
        let temp = tempfile::tempdir().unwrap();
        let patterns = vec![Regex::new("needle").unwrap()];
        // A deleted transcript is a missing session, not partial coverage.
        assert!(!file_matches(
            &ctx,
            "claude",
            &temp.path().join("gone.jsonl"),
            &patterns
        ));
        assert!(ctx.diagnostics.borrow().is_empty());
        let absent = temp.path().join("missing.jsonl");
        std::fs::write(
            temp.path().join("missing.jsonl.zst"),
            b"\x28\xb5\x2f\xfd garbage",
        )
        .unwrap();
        assert!(!file_matches(&ctx, "claude", &absent, &patterns));
        assert_eq!(ctx.diagnostics.borrow().len(), 1);
        assert_eq!(ctx.diagnostics.borrow()[0].code, "store_unreadable");
        assert_eq!(
            ctx.diagnostics.borrow()[0].store_id.as_deref(),
            absent.to_str()
        );
        let empty = temp.path().join("empty.jsonl");
        std::fs::write(&empty, b"\"unrelated text\"\n").unwrap();
        assert!(!file_matches(&ctx, "claude", &empty, &patterns));
        assert_eq!(ctx.diagnostics.borrow().len(), 1);
        let defaults = SearchOptions::default();
        assert_eq!(
            (
                defaults.scope.as_str(),
                defaults.sort.as_str(),
                defaults.limit
            ),
            ("prompts", "relevance", 15)
        );
    }
    #[test]
    fn ordering_uses_full_scores_and_match_priority() {
        let make = |id: &str, score: f64, kind: &str, date: &str| SearchMatch {
            row: serde_json::json!({"id":id,"updated":date}),
            hits: vec![Event::new(
                "prompt",
                "hit",
                parse_ts(&serde_json::json!(date)),
            )],
            score,
            match_kind: kind.into(),
        };
        let mut rows = vec![
            make("a", 1.001, "title", "2020-01-01"),
            make("b", 1.002, "", "2022-01-01"),
            make("c", 1.001, "first prompt", "2021-01-01"),
        ];
        sort_matches(&mut rows, "score");
        assert_eq!(
            rows.iter().map(|m| s(&m.row, "id")).collect::<Vec<_>>(),
            vec!["b", "c", "a"]
        );
        sort_matches(&mut rows, "recent");
        assert_eq!(
            rows.iter().map(|m| s(&m.row, "id")).collect::<Vec<_>>(),
            vec!["a", "c", "b"]
        );
        sort_matches(&mut rows, "oldest");
        assert_eq!(
            rows.iter().map(|m| s(&m.row, "id")).collect::<Vec<_>>(),
            vec!["a", "c", "b"]
        );
    }
    #[test]
    fn exact_binary_decimal_rounding() {
        assert_eq!(rounded_score(2.675), 2.67);
        assert_eq!(rounded_score(2.685), 2.69);
        assert_eq!(rounded_score(1.125), 1.12);
    }
    #[test]
    fn bm25_hand_calculation() {
        let idf = (1.0_f64 + 8.5 / 2.5).ln();
        assert!((bm25(&[1.0], 10, &[idf], 10.0) - idf).abs() < 1e-12);
        assert!(bm25(&[2.0], 10, &[idf], 10.0) > idf);
        assert!(bm25(&[1.0], 20, &[idf], 10.0) < idf);
    }
    /// A candidate the prefilter kept but that lacks a term is not listed, and it
    /// must not move the listed sessions' scores either: a wider superset prefilter
    /// changes which such sessions reach the scorer, never the corpus statistics.
    #[test]
    fn non_matching_candidates_leave_scores_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_path_buf();
        ctx.cache_dir = temp.path().join("cache");
        let dir = temp.path().join(".claude/projects/test");
        std::fs::create_dir_all(&dir).unwrap();
        let session = |id: &str, prompts: &[&str]| {
            let path = dir.join(format!("{id}.jsonl"));
            let body: String = prompts
                .iter()
                .map(|p| {
                    serde_json::json!({"type": "user", "message": {"content": p}}).to_string()
                        + "\n"
                })
                .collect();
            std::fs::write(&path, body).unwrap();
            serde_json::json!({"harness": "claude", "id": id, "path": path})
        };
        let matching = session(
            "matching",
            &["alpha beta together", "an unrelated note", "alpha again"],
        );
        // Holds only one term, in several long messages, plus lines with neither.
        let partial = session(
            "partial",
            &[
                "alpha alone in a much longer message than the others here",
                "alpha alone once more, still without the second word",
                "filler",
                "more filler",
            ],
        );
        let options = SearchOptions {
            terms: vec!["alpha".into(), "beta".into()],
            ..SearchOptions::default()
        };
        let score = |rows: Vec<Session>| {
            let found = search_candidates(&ctx, rows, &options).unwrap();
            assert_eq!(
                found
                    .rows
                    .iter()
                    .map(|m| s(&m.row, "id"))
                    .collect::<Vec<_>>(),
                ["matching"]
            );
            found.rows[0].score
        };
        let alone = score(vec![matching.clone()]);
        let with_partial = score(vec![partial, matching]);
        assert_eq!(alone, with_partial);
    }
    /// The raw line filter decodes a line holding a `\u` escape and skips the same
    /// line written plainly. Neither spelling, nor whether the index served the
    /// transcript, may change a listed session's score.
    #[test]
    fn line_spelling_and_index_leave_scores_unchanged() {
        let options = SearchOptions {
            terms: vec!["café".into()],
            ..SearchOptions::default()
        };
        let score = |unrelated: &str, indexed: bool| {
            let temp = tempfile::tempdir().unwrap();
            let mut ctx = Context::from_env();
            ctx.home = temp.path().to_path_buf();
            ctx.cache_dir = temp.path().join("cache");
            let path = temp.path().join(".claude/projects/test/s.jsonl");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let line = |text: &str| {
                format!("{{\"type\":\"user\",\"message\":{{\"content\":\"{text}\"}}}}\n")
            };
            let body = [
                line("meet at the café"),
                line(unrelated),
                line("one more prompt with several words in it"),
            ]
            .concat();
            std::fs::write(&path, body).unwrap();
            let rows = vec![serde_json::json!({"harness": "claude", "id": "s", "path": path})];
            let found = if indexed {
                search(&ctx, rows, &options).unwrap()
            } else {
                search_candidates(&ctx, rows, &options).unwrap()
            };
            if indexed {
                assert!(ctx.index_docs.borrow().is_some());
            }
            assert_eq!(found.rows.len(), 1);
            found.rows[0].score
        };
        let plain = score("a crème brûlée and a long tail of words", false);
        let escaped = score(
            "a cr\\u00e8me br\\u00fbl\\u00e9e and a long tail of words",
            false,
        );
        let indexed = score("a crème brûlée and a long tail of words", true);
        assert_eq!(plain, escaped);
        assert_eq!(plain, indexed);
    }
    /// Claude keeps the first record of a uuid. A record the line filter skipped can
    /// hold the uuid of a later matching prompt, so the filtered read keeps that
    /// prompt and the full read drops it. Hits and corpus statistics must come from
    /// the same read: the session scores as the same transcript without the twin.
    /// (The index keeps the first record that has events instead, an accepted
    /// difference noted at `index.rs` `events`.)
    #[test]
    fn a_skipped_record_sharing_a_uuid_scores_from_one_read() {
        let found = |lines: &[&str]| {
            let temp = tempfile::tempdir().unwrap();
            let mut ctx = Context::from_env();
            ctx.home = temp.path().to_path_buf();
            ctx.cache_dir = temp.path().join("cache");
            let path = temp.path().join(".claude/projects/test/s.jsonl");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
            let rows = vec![serde_json::json!({"harness": "claude", "id": "s", "path": path})];
            let options = SearchOptions {
                terms: vec!["alpha".into(), "beta".into()],
                ..SearchOptions::default()
            };
            let result = search_candidates(&ctx, rows, &options).unwrap();
            assert_eq!(result.rows.len(), 1);
            let m = &result.rows[0];
            (
                m.score,
                m.hits.iter().map(|e| e.text.clone()).collect::<Vec<_>>(),
            )
        };
        let first = r#"{"type":"user","uuid":"u0","message":{"content":"alpha beta first"}}"#;
        let progress = r#"{"type":"progress","uuid":"u1","data":"working"}"#;
        let twin = r#"{"type":"user","uuid":"u1","message":{"content":"alpha beta twin"}}"#;
        let other = r#"{"type":"user","uuid":"u2","message":{"content":"something else"}}"#;
        let with_twin = found(&[first, progress, twin, other]);
        assert_eq!(with_twin, found(&[first, progress, other]));
        assert_eq!(with_twin.1, ["alpha beta first"]);
        assert!(with_twin.0 > 0.0, "{with_twin:?}");
    }
    /// The unfiltered second read of a listed raw transcript reports no read error the
    /// first read already reported.
    #[test]
    fn a_second_read_repeats_no_store_warning() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_path_buf();
        ctx.cache_dir = temp.path().join("cache");
        let path = temp.path().join(".claude/projects/test/s.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = "{\"type\":\"user\",\"message\":{\"content\":\"alpha here\"}}\n\
                    {\"type\":\"user\",\"message\":{\"content\":\"unrelated\"}}\n";
        let mut bytes = compress_to_vec(body.as_bytes(), CompressionLevel::Fastest);
        bytes.extend_from_slice(b"not a zstd frame");
        std::fs::write(temp.path().join(".claude/projects/test/s.jsonl.zst"), bytes).unwrap();
        let rows = vec![serde_json::json!({"harness": "claude", "id": "s", "path": path})];
        let options = SearchOptions {
            terms: vec!["alpha".into()],
            ..SearchOptions::default()
        };
        let result = search_candidates(&ctx, rows, &options).unwrap();
        assert_eq!(result.rows.len(), 1);
        let unreadable = ctx
            .diagnostics
            .borrow()
            .iter()
            .filter(|d| d.code == "store_unreadable")
            .count();
        assert_eq!(unreadable, 1, "{:?}", ctx.diagnostics.borrow());
    }
    #[test]
    fn hyphenated_terms_weigh_embedded_mentions_down() {
        // Plain terms keep the reference substring count.
        assert_eq!(term_frequency("latch k7-latch latches", "latch"), 3.0);
        // Whole names: text edges and punctuation other than `_` and `-` bound them.
        assert_eq!(
            term_frequency("k7-latch, (k7-latch) contracts/k7-latch.md", "k7-latch"),
            3.0
        );
        // Embedded in longer names, on either side.
        assert_eq!(
            term_frequency(
                "impl-k7-latch-r1 xk7-latch k7-latch_2 k7-latch-r2",
                "k7-latch"
            ),
            4.0 * EMBEDDED_NAME_WEIGHT
        );
        assert_eq!(
            term_frequency("é k7-latché", "k7-latch"),
            EMBEDDED_NAME_WEIGHT
        );
        assert_eq!(term_frequency("nothing here", "k7-latch"), 0.0);
    }
    #[test]
    fn snippet_counts_unicode_characters() {
        assert_eq!(snippet("ééé café later", &["café".into()], 6), "…é café");
    }
    #[test]
    fn prefilter_all_terms_across_lines_and_unicode() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        use std::io::Write;
        writeln!(f, "first ALPHA\nsecond KELVIN").unwrap();
        let p = vec![
            RegexBuilder::new("alpha")
                .case_insensitive(true)
                .build()
                .unwrap(),
            RegexBuilder::new("kelvin")
                .case_insensitive(true)
                .build()
                .unwrap(),
        ];
        assert!(file_matches_inner(f.path(), &p).unwrap());
        let p = vec![Regex::new("absent").unwrap()];
        assert!(!file_matches_inner(f.path(), &p).unwrap());
    }
}

#[cfg(test)]
mod sql_tests {
    use super::*;
    /// A phrase of more words than SQLite's expression depth (1000) still finds the
    /// tool row that holds it: only a few of its words become conditions.
    #[test]
    fn t3_prefilter_finds_a_long_phrase_in_a_tool_row() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp
            .path()
            .join(".t3")
            .join("userdata")
            .join("state.sqlite");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let con = rusqlite::Connection::open(&db).unwrap();
        con.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT); CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT);").unwrap();
        let phrase = (0..1001)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let payload = serde_json::json!({"data": {"input": phrase}}).to_string();
        con.execute(
            "INSERT INTO projection_thread_activities VALUES ('long','tool.completed','shell',?1),('other','tool.completed','shell','{}')",
            [payload],
        )
        .unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_owned();
        assert_eq!(
            sql_candidates(&ctx, "t3", &[phrase], &["tool"], None).unwrap(),
            HashSet::from(["long".into()])
        );
    }
    #[test]
    fn t3_prefilter_keeps_role_constraints_and_terms_across_messages() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp
            .path()
            .join(".t3")
            .join("userdata")
            .join("state.sqlite");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT); CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT); INSERT INTO projection_thread_messages VALUES ('same','user','alpha beta'),('split','user','alpha'),('split','user','beta'),('reply','assistant','alpha beta'); INSERT INTO projection_thread_activities VALUES ('tool','tool.completed','shell','alpha beta'),('summary-only','tool.completed','progress 50% alpha beta','{}'),('span','tool.completed','50%','{\"data\":{\"input\":\"done, 50 percent done\"}}');").unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_owned();
        let terms = vec!["alpha".into(), "beta".into()];
        assert_eq!(
            sql_candidates(&ctx, "t3", &terms, &["prompt"], None).unwrap(),
            HashSet::from(["same".into(), "split".into()])
        );
        assert_eq!(
            sql_candidates(&ctx, "t3", &terms, &["assistant"], None).unwrap(),
            HashSet::from(["reply".into()])
        );
        assert_eq!(
            sql_candidates(&ctx, "t3", &terms, &["tool"], None).unwrap(),
            HashSet::from(["tool".into(), "summary-only".into()])
        );
        // A literal `%` found only in a v1 tool summary. As a LIKE wildcard it also
        // keeps every row the earlier prefilter kept, here all of them.
        assert!(
            sql_candidates(&ctx, "t3", &["%".into()], &["tool"], None)
                .unwrap()
                .contains("summary-only")
        );
        assert_eq!(
            sql_candidates(
                &ctx,
                "t3",
                &["alpha".into(), "50% alpha".into()],
                &["tool"],
                None
            )
            .unwrap(),
            HashSet::from(["summary-only".into()])
        );
        // The event text joins the summary (the name) and the payload's input with a
        // space, so a term may span the two columns.
        assert!(
            sql_candidates(&ctx, "t3", &["50% done".into()], &["tool"], None)
                .unwrap()
                .contains("span")
        );
        // The reader must coexist with an uncommitted WAL writer and see only committed data.
        writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO projection_thread_messages VALUES ('uncommitted','user','alpha beta');").unwrap();
        assert_eq!(
            sql_candidates(&ctx, "t3", &terms, &["prompt"], None).unwrap(),
            HashSet::from(["same".into(), "split".into()])
        );
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn t3_prefilter_reads_the_v2_store_beside_v1() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".t3").join("userdata");
        std::fs::create_dir_all(&dir).unwrap();
        rusqlite::Connection::open(dir.join("state.sqlite")).unwrap().execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT); CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT); INSERT INTO projection_thread_messages VALUES ('v1','user','alpha beta');").unwrap();
        rusqlite::Connection::open(dir.join("statev2.sqlite")).unwrap().execute_batch(r#"PRAGMA journal_mode=WAL; CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT,role TEXT,payload_json TEXT); CREATE TABLE orchestration_v2_projection_turn_items(thread_id TEXT,type TEXT,status TEXT,payload_json TEXT); INSERT INTO orchestration_v2_projection_messages VALUES ('v2','user','{"text":"alpha beta"}'),('v2-split','user','{"text":"alpha"}'),('v2-split','user','{"text":"beta"}'),('v2-reply','assistant','{"text":"alpha beta"}'); INSERT INTO orchestration_v2_projection_turn_items VALUES ('v2-tool','command_execution','completed','{"output":"alpha beta"}'),('v2-running','command_execution','running','{"output":"alpha beta"}');"#).unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_owned();
        let terms = vec!["alpha".into(), "beta".into()];
        assert_eq!(
            sql_candidates(&ctx, "t3", &terms, &["prompt"], None).unwrap(),
            HashSet::from(["v1".into(), "v2".into(), "v2-split".into()])
        );
        assert_eq!(
            sql_candidates(&ctx, "t3", &terms, &["assistant"], None).unwrap(),
            HashSet::from(["v2-reply".into()])
        );
        assert_eq!(
            sql_candidates(&ctx, "t3", &terms, &["tool"], None).unwrap(),
            HashSet::from(["v2-tool".into()])
        );
    }

    /// A `--since` window reads only its own threads and sessions: a match outside it
    /// is not returned, and each query looks the window's ids up through the store's
    /// index on the id column instead of scanning every row (3 Dec 2026: a whole-store
    /// scan of a 14 GB statev2.sqlite took 2 min for a 113-thread window).
    #[test]
    fn sql_prefilter_reads_only_the_window() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".t3").join("userdata");
        std::fs::create_dir_all(&dir).unwrap();
        rusqlite::Connection::open(dir.join("state.sqlite")).unwrap().execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT); CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT); INSERT INTO projection_thread_messages VALUES ('v1-in','user','alpha beta'),('v1-out','user','alpha beta'); INSERT INTO projection_thread_activities VALUES ('v1-in','tool.completed','alpha beta','{}'),('v1-out','tool.completed','alpha beta','{}');").unwrap();
        let v2 = rusqlite::Connection::open(dir.join("statev2.sqlite")).unwrap();
        v2.execute_batch(r#"PRAGMA journal_mode=WAL; CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT,role TEXT,payload_json TEXT,created_at TEXT,message_id TEXT); CREATE INDEX orchestration_v2_projection_messages_thread_created_idx ON orchestration_v2_projection_messages(thread_id, created_at, message_id); CREATE TABLE orchestration_v2_projection_turn_items(thread_id TEXT,type TEXT,status TEXT,payload_json TEXT); CREATE INDEX orchestration_v2_projection_turn_items_thread_type_idx ON orchestration_v2_projection_turn_items(thread_id, type, status); INSERT INTO orchestration_v2_projection_messages(thread_id,role,payload_json) VALUES ('v2-in','user','{"text":"alpha beta"}'),('v2-out','user','{"text":"alpha beta"}'),('v2-split','user','{"text":"alpha"}'),('v2-split','user','{"text":"beta"}'); INSERT INTO orchestration_v2_projection_turn_items VALUES ('v2-in','command_execution','completed','{"output":"alpha beta"}'),('v2-out','command_execution','completed','{"output":"alpha beta"}');"#).unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_owned();
        ctx.data_home = Some(temp.path().join("data"));
        let oc_db = OpenCode::path(&ctx);
        std::fs::create_dir_all(oc_db.parent().unwrap()).unwrap();
        rusqlite::Connection::open(&oc_db).unwrap().execute_batch(r#"PRAGMA journal_mode=WAL; CREATE TABLE session_message(session_id TEXT,type TEXT,data TEXT); CREATE INDEX session_message_session_type_seq_idx ON session_message(session_id,type); CREATE TABLE session_part(session_id TEXT,type TEXT,data TEXT); CREATE INDEX session_part_session_message_idx ON session_part(session_id); INSERT INTO session_message VALUES ('oc-in','user','alpha beta'),('oc-out','user','alpha beta'); INSERT INTO session_part VALUES ('oc-in','tool','alpha beta'),('oc-out','tool','alpha beta'),('oc-part-in','tool','alpha beta'),('oc-part-out','tool','alpha beta');"#).unwrap();
        let terms: Vec<String> = vec!["alpha".into(), "beta".into()];
        let window = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<HashSet<_>>();
        let t3 = window(&["v1-in", "v2-in", "v2-split"]);
        for roles in [&["prompt"][..], &["tool"][..]] {
            let all = sql_candidates(&ctx, "t3", &terms, roles, None).unwrap();
            let got = sql_candidates(&ctx, "t3", &terms, roles, Some(&t3)).unwrap();
            assert!(
                all.contains("v1-out") && all.contains("v2-out"),
                "{roles:?}: {all:?}"
            );
            assert_eq!(got, all.intersection(&t3).cloned().collect(), "{roles:?}");
        }
        let oc_window = window(&["oc-in"]);
        for roles in [&["prompt"][..], &["tool"][..]] {
            assert_eq!(
                sql_candidates(&ctx, "opencode", &terms, roles, Some(&oc_window)).unwrap(),
                oc_window,
                "{roles:?}"
            );
            assert!(
                sql_candidates(&ctx, "opencode", &terms, roles, None)
                    .unwrap()
                    .contains("oc-out")
            );
        }
        // Sessions whose terms are only in tool parts: the `session_part` query alone
        // finds them, and it too keeps to the window.
        let parts_window = window(&["oc-part-in"]);
        assert_eq!(
            sql_candidates(&ctx, "opencode", &terms, &["tool"], Some(&parts_window)).unwrap(),
            parts_window
        );
        let all = sql_candidates(&ctx, "opencode", &terms, &["tool"], None).unwrap();
        assert!(
            all.contains("oc-part-in") && all.contains("oc-part-out"),
            "{all:?}"
        );
        assert!(
            sql_candidates(&ctx, "t3", &terms, &["prompt"], Some(&HashSet::new()))
                .unwrap()
                .is_empty()
        );
        // The window's lookup goes through the thread index, not a scan of the table.
        let (only, args) = only_ids("thread_id", Some(&t3));
        for sql in [
            format!(
                "explain query plan select distinct thread_id from orchestration_v2_projection_messages where {only}role in ('user') and payload_json like '%a%'"
            ),
            format!(
                "explain query plan select distinct thread_id from orchestration_v2_projection_turn_items where {only}type in ('command_execution') and status in ('completed') and payload_json like '%a%'"
            ),
        ] {
            let plan: Vec<String> = v2
                .prepare(&sql)
                .unwrap()
                .query_map(params_from_iter(&args), |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(
                plan.iter()
                    .any(|step| step.starts_with("SEARCH") && step.contains("USING INDEX")),
                "{sql}: {plan:?}"
            );
        }
    }
    /// The scorer lowercases decoded text, so the SQL prefilter must keep a thread
    /// whose raw JSON holds a term only in escaped form (a quote or backslash) or in
    /// another case of a non-ASCII letter, which SQLite LIKE does not fold.
    #[test]
    fn t3_prefilter_keeps_json_escaped_and_non_ascii_case_matches() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".t3").join("userdata");
        std::fs::create_dir_all(&dir).unwrap();
        rusqlite::Connection::open(dir.join("state.sqlite")).unwrap().execute_batch(r#"PRAGMA journal_mode=WAL; CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT); CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT); INSERT INTO projection_thread_messages VALUES ('v1-quote','user','say "hi" there'),('v1-accent','user','ÉCHEC total'),('v1-none','user','nothing'); INSERT INTO projection_thread_activities VALUES ('v1-tool','tool.completed','shell','{"out":"C:\\temp \"hi\""}');"#).unwrap();
        rusqlite::Connection::open(dir.join("statev2.sqlite")).unwrap().execute_batch(r#"PRAGMA journal_mode=WAL; CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT,role TEXT,payload_json TEXT); CREATE TABLE orchestration_v2_projection_turn_items(thread_id TEXT,type TEXT,status TEXT,payload_json TEXT); INSERT INTO orchestration_v2_projection_messages VALUES ('v2-quote','user','{"text":"say \"hi\" there"}'),('v2-accent','user','{"text":"Échec total"}'),('v2-none','user','{"text":"nothing"}'); INSERT INTO orchestration_v2_projection_turn_items VALUES ('v2-tool','command_execution','completed','{"output":"C:\\temp"}');"#).unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_owned();
        let find = |terms: &[&str], roles: &[&str]| {
            let terms: Vec<String> = terms.iter().map(|t| t.to_string()).collect();
            sql_candidates(&ctx, "t3", &terms, roles, None).unwrap()
        };
        assert_eq!(
            find(&["\"hi\""], &["prompt"]),
            HashSet::from(["v1-quote".into(), "v2-quote".into()])
        );
        assert_eq!(
            find(&["échec"], &["prompt"]),
            HashSet::from(["v1-accent".into(), "v2-accent".into()])
        );
        assert_eq!(
            find(&["c:\\temp"], &["tool"]),
            HashSet::from(["v1-tool".into(), "v2-tool".into()])
        );
        assert!(find(&["\"nothing else\""], &["prompt"]).is_empty());
    }

    /// Lowercasing the raw row must agree with lowercasing the decoded text: the `n` of
    /// a `\n` escape made `Σ` lowercase to final `ς`, while the scorer, seeing a newline,
    /// gets `σ`. A letter or quote spelled as a `\u` escape, a KELVIN SIGN that an
    /// ASCII `k` matches once lowercased, and a literal `\u` in plain v1 text all stay
    /// candidates.
    #[test]
    fn t3_prefilter_folds_like_the_scorer() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".t3").join("userdata");
        std::fs::create_dir_all(&dir).unwrap();
        rusqlite::Connection::open(dir.join("statev2.sqlite")).unwrap().execute_batch(r#"PRAGMA journal_mode=WAL; CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT,role TEXT,payload_json TEXT); CREATE TABLE orchestration_v2_projection_turn_items(thread_id TEXT,type TEXT,status TEXT,payload_json TEXT); INSERT INTO orchestration_v2_projection_messages VALUES ('sigma','user','{"text":"\nΣ"}'),('escaped','user','{"text":"\u00c9chec"}'),('quote','user','{"text":"needle\u0022tail"}'),('kelvin','user','{"text":"5 Kelvinprobe"}'),('none','user','{"text":"plain"}');"#).unwrap();
        // T3 v1 keeps message text as typed: a literal `\u0041` there is not an escape.
        rusqlite::Connection::open(dir.join("state.sqlite")).unwrap().execute_batch(r#"PRAGMA journal_mode=WAL; CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT); CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT); INSERT INTO projection_thread_messages VALUES ('v1-literal','user','{"sample":"café \u0041"}');"#).unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_owned();
        let find =
            |term: &str| sql_candidates(&ctx, "t3", &[term.to_owned()], &["prompt"], None).unwrap();
        assert_eq!(find("Σ"), HashSet::from(["sigma".into()]));
        assert_eq!(find("échec"), HashSet::from(["escaped".into()]));
        assert_eq!(find("needle\"tail"), HashSet::from(["quote".into()]));
        assert_eq!(find("kelvinprobe"), HashSet::from(["kelvin".into()]));
        let terms = vec!["café".to_owned(), "\\u0041".to_owned()];
        assert_eq!(
            sql_candidates(&ctx, "t3", &terms, &["prompt"], None).unwrap(),
            HashSet::from(["v1-literal".into()])
        );
    }

    /// Round 3 of PR 2689: rows the scorer matches that a byte gate once dropped: a
    /// KELVIN SIGN or an ASCII letter written as a JSON escape, an escaped slash,
    /// a letter newer than the regex crate's Unicode tables in mixed case, and an
    /// invalid byte the adapters decode as U+FFFD.
    #[test]
    fn sql_prefilter_keeps_rows_a_byte_gate_would_miss() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".t3").join("userdata");
        std::fs::create_dir_all(&dir).unwrap();
        rusqlite::Connection::open(dir.join("statev2.sqlite")).unwrap().execute_batch(r#"PRAGMA journal_mode=WAL; CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT,role TEXT,payload_json TEXT); CREATE TABLE orchestration_v2_projection_turn_items(thread_id TEXT,type TEXT,status TEXT,payload_json TEXT); INSERT INTO orchestration_v2_projection_messages VALUES ('kelvin','user','{"text":"\u212Aelvinprobe"}'),('letter','user','{"text":"n\u0065edleprobe"}'),('slash','user','{"text":"foo%\/bar"}'),('none','user','{"text":"plain"}');"#).unwrap();
        rusqlite::Connection::open(dir.join("state.sqlite")).unwrap().execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT); CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT); INSERT INTO projection_thread_messages VALUES ('newer','user','x ' || char(42958, 42959)),('invalid','user',CAST(x'7374617274ff7461696c' AS TEXT));").unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_owned();
        let find =
            |term: &str| sql_candidates(&ctx, "t3", &[term.to_owned()], &["prompt"], None).unwrap();
        assert_eq!(find("kelvinprobe"), HashSet::from(["kelvin".into()]));
        assert_eq!(find("needleprobe"), HashSet::from(["letter".into()]));
        assert_eq!(find("foo%/bar"), HashSet::from(["slash".into()]));
        // Rust lowercases U+A7CE to U+A7CF; the scorer finds the pair as the term.
        assert_eq!(find("\u{a7cf}\u{a7cf}"), HashSet::from(["newer".into()]));
        assert_eq!(find("start\u{fffd}tail"), HashSet::from(["invalid".into()]));
    }

    /// A JSONL line holds a quoted term as `\"`; the line filter must still keep it.
    #[test]
    fn jsonl_prefilter_keeps_json_escaped_terms() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        use std::io::Write;
        writeln!(f, r#"{{"text":"say \"HI\" from C:\\Temp"}}"#).unwrap();
        let p = vec![
            term_pattern("\"hi\"").unwrap(),
            term_pattern("c:\\temp").unwrap(),
        ];
        assert!(file_matches_inner(f.path(), &p).unwrap());
        let p = vec![term_pattern("\"bye\"").unwrap()];
        assert!(!file_matches_inner(f.path(), &p).unwrap());
    }

    #[test]
    fn a_broken_t3_store_keeps_the_other_stores_matches() {
        let terms = vec!["alpha".into()];
        let v1 = "PRAGMA journal_mode=WAL; CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT); CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT); INSERT INTO projection_thread_messages VALUES ('v1','user','alpha');";
        let v2 = r#"PRAGMA journal_mode=WAL; CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT,role TEXT,payload_json TEXT); CREATE TABLE orchestration_v2_projection_turn_items(thread_id TEXT,type TEXT,status TEXT,payload_json TEXT); INSERT INTO orchestration_v2_projection_messages VALUES ('v2','user','{"text":"alpha"}');"#;
        // An empty v1 store, then a v2 store missing its turn-items table.
        let broken_v2 = "PRAGMA journal_mode=WAL; CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT,role TEXT,payload_json TEXT);";
        for (v1_sql, v2_sql, want) in [
            ("PRAGMA journal_mode=WAL;", v2, "v2"),
            (v1, broken_v2, "v1"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join(".t3").join("userdata");
            std::fs::create_dir_all(&dir).unwrap();
            rusqlite::Connection::open(dir.join("state.sqlite"))
                .unwrap()
                .execute_batch(v1_sql)
                .unwrap();
            rusqlite::Connection::open(dir.join("statev2.sqlite"))
                .unwrap()
                .execute_batch(v2_sql)
                .unwrap();
            let mut ctx = Context::from_env();
            ctx.home = temp.path().to_owned();
            assert_eq!(
                sql_candidates(&ctx, "t3", &terms, &["prompt", "tool"], None).unwrap(),
                HashSet::from([want.into()])
            );
            let diagnostics = ctx.diagnostics.borrow();
            assert_eq!(diagnostics.len(), 1, "{want}");
            assert_eq!(diagnostics[0].code, "store_unreadable");
        }
    }

    #[test]
    fn t3_v2_search_skips_a_store_without_its_messages_projection() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".t3").join("userdata");
        std::fs::create_dir_all(&dir).unwrap();
        rusqlite::Connection::open(dir.join("state.sqlite"))
            .unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT); CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT); INSERT INTO projection_thread_messages VALUES ('v1','user','alpha');")
            .unwrap();
        rusqlite::Connection::open(dir.join("statev2.sqlite"))
            .unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE projection_projects(workspace_root TEXT); CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT);")
            .unwrap();
        let mut ctx = Context::from_env();
        ctx.home = temp.path().to_owned();
        assert_eq!(
            sql_candidates(&ctx, "t3", &["alpha".into()], &["prompt", "tool"], None).unwrap(),
            HashSet::from(["v1".into()])
        );
        assert!(ctx.diagnostics.borrow().is_empty());
    }
}
