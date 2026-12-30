//! Line-framed JSON-RPC on standard input and output.
use crate::{
    context::Context,
    sql_query::{self, Bounds},
    traces_db,
    util::{iso, parse_ts, s},
};
use anyhow::{Result, bail, ensure};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{BufRead, Read, Write},
    path::Path,
};

const PROTOCOL: &str = "2025-06-18";
const KNOWN_VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const MAX_REQUEST: u64 = 128 * 1024;
const TOOLS: &str = include_str!("../schemas/mcp-tools.json");

const LIST_SQL: &str = "SELECT harness||':'||session_id AS canonical_id,* FROM v_sessions_dedup WHERE (?1 IS NULL OR harness=?1)
                        AND (?2 IS NULL OR scope=?2) AND (?3 IS NULL OR updated_at>=?3)
                        AND (?4 IS NULL OR updated_at<?4) AND (?5 IS NULL OR repo=?5)
                        AND (?6 IS NULL OR instr(lower(title),lower(?6))>0)
                        ORDER BY updated_at DESC,session_id";

const SESSION_SQL: &str = "SELECT harness||':'||session_id AS canonical_id,* FROM v_sessions_dedup WHERE (session_id=?1 OR harness||':'||session_id=?1)
                     AND (?2 IS NULL OR scope=?2) LIMIT 1";

const EVENTS_SQL: &str = "SELECT event_key,session_id,host,ts,seq,kind,role,tool_name,
                       tool_use_id,exit_code,duration_ms,is_error,blob_omitted,
                       substr(text,1,?3) AS text,length(text) AS text_chars
                       FROM events WHERE (session_id=?1 OR EXISTS (SELECT 1 FROM sessions AS s
                          WHERE s.session_id=events.session_id AND s.harness||':'||s.session_id=?1))
                       AND (?2 IS NULL OR scope=?2) AND (?4 IS NULL OR (instr(?4,'|'||kind||'|')>0 OR instr(?4,'|'||role||'|')>0))
                       ORDER BY ts,host,seq LIMIT ?5 OFFSET ?6";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Describe {
    scope: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    harness: Option<String>,
    scope: Option<String>,
    since: Option<String>,
    until: Option<String>,
    repo: Option<String>,
    title: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    scope: Option<String>,
    source: Option<String>,
    since: Option<String>,
    session_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadSession {
    session_id: String,
    scope: Option<String>,
    limit: Option<usize>,
    offset: Option<i64>,
    max_chars: Option<i64>,
    kinds: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    sql: String,
    max_rows: Option<usize>,
    scope: Option<String>,
}

fn bounds(limit: Option<usize>, default: usize, max: usize) -> Result<Bounds> {
    let limit = limit.unwrap_or(default);
    ensure!(
        (1..=max).contains(&limit),
        "row limit must be between 1 and {max}"
    );
    Ok(Bounds {
        limit,
        ..Bounds::default()
    })
}

fn scope(value: &Option<String>) -> Result<Option<&str>> {
    let value = value.as_deref();
    ensure!(value.is_none_or(crate::scope::valid), "invalid scope");
    Ok(value)
}

fn timestamp(value: Option<String>) -> Result<Option<String>> {
    value
        .map(|value| {
            parse_ts(&json!(value))
                .map(iso)
                .ok_or_else(|| anyhow::anyhow!("invalid time filter"))
        })
        .transpose()
}

fn objects(result: sql_query::QueryResult) -> Vec<Value> {
    result
        .rows
        .into_iter()
        .map(|row| Value::Object(result.columns.iter().cloned().zip(row).collect()))
        .collect()
}

fn call(db: Option<&Path>, request: &Value) -> Value {
    let ctx = Context::from_env();
    let path = traces_db::path(&ctx, db);
    let mut coverage = json!({"status":"unavailable"});
    let requested_scope = &request["arguments"]["scope"];
    let result = (|| -> Result<Value> {
        let con = sql_query::readonly(&path)?;
        coverage = sql_query::coverage(&con)?;
        let args = request
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let result = match s(request, "name") {
            "traces_describe" => {
                let args: Describe = serde_json::from_value(args)?;
                let mut result = sql_query::describe(&con)?;
                result["schema"] = json!(scope(&args.scope)?);
                result
            }
            "traces_sessions_list" => {
                let args: List = serde_json::from_value(args)?;
                let result = sql_query::query_on(
                    &con,
                    LIST_SQL,
                    params![
                        args.harness,
                        scope(&args.scope)?,
                        timestamp(args.since)?,
                        timestamp(args.until)?,
                        args.repo,
                        args.title
                    ],
                    bounds(args.limit, 50, 200)?,
                )?;
                json!({"sessions":objects(result)})
            }
            "traces_search" => {
                let args: Search = serde_json::from_value(args)?;
                let result = sql_query::search(
                    &con,
                    sql_query::Search {
                        query: &args.query,
                        scope: scope(&args.scope)?,
                        source: args.source.as_deref().unwrap_or("events"),
                        since: timestamp(args.since)?,
                        session_id: args.session_id,
                    },
                    bounds(args.limit, 20, 50)?,
                )?;
                json!({"hits":objects(result)})
            }
            "traces_read" => {
                let args: ReadSession = serde_json::from_value(args)?;
                ensure!(!args.session_id.is_empty(), "session_id must be nonempty");
                let scope = scope(&args.scope)?;
                let offset = args.offset.unwrap_or(0);
                let max_chars = args.max_chars.unwrap_or(4000);
                ensure!(offset >= 0, "offset must be nonnegative");
                ensure!(
                    (100..=20000).contains(&max_chars),
                    "max_chars must be between 100 and 20000"
                );
                let kinds = args
                    .kinds
                    .filter(|kinds| !kinds.is_empty())
                    .map(|kinds| {
                        ensure!(
                            kinds.iter().all(|kind| !kind.contains('|')),
                            "invalid event kind"
                        );
                        Ok(format!("|{}|", kinds.join("|")))
                    })
                    .transpose()?;
                let limit = bounds(args.limit, 100, 200)?;
                let session = sql_query::query_on(
                    &con,
                    SESSION_SQL,
                    params![args.session_id, scope],
                    bounds(Some(1), 100, 200)?,
                )?;
                let events = sql_query::query_on(
                    &con,
                    EVENTS_SQL,
                    params![
                        args.session_id,
                        scope,
                        max_chars,
                        kinds,
                        limit.limit as i64,
                        offset
                    ],
                    limit,
                )?;
                json!({"session":objects(session).pop(),"events":objects(events),"offset":offset})
            }
            "traces_query" => {
                let args: Query = serde_json::from_value(args)?;
                let scope = scope(&args.scope)?;
                if let Some(scope) = scope {
                    sql_query::scope_views(&con, scope)?;
                }
                serde_json::to_value(sql_query::select(
                    &con,
                    &args.sql,
                    [],
                    bounds(args.max_rows, 200, 1000)?,
                    scope.is_some(),
                )?)?
            }
            _ => bail!("unknown traces tool"),
        };
        Ok(result)
    })();
    let (object, error) = match result {
        Ok(result) => (
            json!({"source":"local","scope":requested_scope,"coverage":coverage,"result":result}),
            false,
        ),
        Err(error) => (
            json!({"source":"local","scope":requested_scope,"coverage":coverage,"error":crate::scrub::scrub(&error.to_string())}),
            true,
        ),
    };
    json!({"content":[{"type":"text","text":object.to_string()}],"structuredContent":object,"isError":error})
}

fn negotiate_version(params: &Value) -> &'static str {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    KNOWN_VERSIONS
        .iter()
        .copied()
        .find(|version| Some(*version) == asked)
        .unwrap_or(PROTOCOL)
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn dispatch(db: Option<&Path>, request: &Value) -> Option<Value> {
    let id = &request["id"];
    if request["jsonrpc"] != "2.0"
        || request["method"].as_str().is_none()
        || !(id.is_null() || id.is_string() || id.is_number())
    {
        return Some(error(&Value::Null, -32600, "Invalid Request"));
    }
    request.get("id")?;
    let result = match s(request, "method") {
        "initialize" => {
            json!({"protocolVersion":negotiate_version(&request["params"]),"capabilities":{"tools":{}},
            "serverInfo":{"name":"agent-traces","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" => {
            json!({"tools":serde_json::from_str::<Value>(TOOLS).expect("valid MCP tool schema")})
        }
        "tools/call" if request["params"]["name"].is_string() => call(db, &request["params"]),
        "tools/call" => return Some(error(id, -32602, "Invalid params")),
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub fn serve(db: Option<&Path>, mut input: impl BufRead, output: &mut dyn Write) -> Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if input
            .by_ref()
            .take(MAX_REQUEST + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        let reply = if line.len() as u64 > MAX_REQUEST {
            if !line.ends_with(b"\n") {
                input.skip_until(b'\n')?;
            }
            Some(error(&Value::Null, -32700, "Request exceeds input limit"))
        } else {
            match serde_json::from_slice::<Value>(&line) {
                Ok(request) => dispatch(db, &request),
                Err(_) => Some(error(&Value::Null, -32700, "Parse error")),
            }
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut *output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_negotiates_known_versions() {
        for version in KNOWN_VERSIONS {
            let reply = dispatch(
                None,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {"protocolVersion": version}
                }),
            )
            .unwrap();
            assert_eq!(reply["result"]["protocolVersion"], version);
        }
        let reply = dispatch(
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2099-01-01"}
            }),
        )
        .unwrap();
        assert_eq!(reply["result"]["protocolVersion"], PROTOCOL);
    }
}
