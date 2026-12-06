use crate::{
    adapters::StoreAdapter,
    context::Context,
    model::{Event, Session},
    scrub::{CopySet, omit_blobs},
    storage::sqlite as db,
    util::{opt_s, parse_ts, s, truth},
};
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

pub struct Hermes;

fn columns(con: &Connection, table: &str) -> Result<HashSet<String>> {
    Ok(db::query(
        con,
        "select name from pragma_table_info(?)",
        &[json!(table)],
    )?
    .into_iter()
    .filter_map(|row| opt_s(&row, "name"))
    .collect())
}

fn projection(available: &HashSet<String>, names: &[&str], alias: &str) -> String {
    names
        .iter()
        .map(|name| {
            if available.contains(*name) {
                format!("{alias}.{name}")
            } else {
                format!("null as {name}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

impl Hermes {
    pub(crate) fn path(ctx: &Context) -> PathBuf {
        if let Some(home) = std::env::var_os("HERMES_HOME").filter(|home| !home.is_empty()) {
            return ctx.expand(&home.to_string_lossy()).join("state.db");
        }
        if cfg!(windows)
            && let Some(home) = std::env::var_os("LOCALAPPDATA").filter(|home| !home.is_empty())
        {
            return PathBuf::from(home).join("hermes").join("state.db");
        }
        ctx.home.join(".hermes").join("state.db")
    }

    fn list(ctx: &Context, prefix: Option<&str>) -> Result<Vec<Session>> {
        let path = Self::path(ctx);
        if !path.try_exists()? {
            return Ok(Vec::new());
        }
        let con = db::open_without_idle_sidecars(ctx, "hermes", &path)?;
        let sessions = columns(&con, "sessions")?;
        let messages = columns(&con, "messages")?;
        ensure!(
            sessions.contains("id") && messages.contains("session_id"),
            "unsupported Hermes session schema"
        );
        let stamps: Vec<_> = ["time_updated", "updated_at", "timestamp", "time_created"]
            .into_iter()
            .filter(|name| messages.contains(*name))
            .map(|name| format!("m.{name}"))
            .collect();
        let expression = match stamps.as_slice() {
            [] => "null".into(),
            [only] => only.clone(),
            _ => format!("coalesce({})", stamps.join(",")),
        };
        let activity =
            format!("(select max({expression}) from messages m where m.session_id=s.id)");
        let fields = projection(
            &sessions,
            &[
                "cwd",
                "title",
                "model",
                "parent_session_id",
                "origin_json",
                "started_at",
                "ended_at",
                "last_activity_at",
                "time_updated",
                "updated_at",
                "archived",
                "git_branch",
                "git_repo_root",
                "input_tokens",
                "output_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "reasoning_tokens",
                "api_call_count",
                "message_count",
            ],
            "s",
        );
        let rows = db::query(
            &con,
            &format!(
                "select s.id,{fields},{activity} as message_updated
             from sessions s where ?1 is null or substr(s.id,1,length(?1))=?1 order by s.id"
            ),
            &[json!(prefix)],
        )?;
        ctx.cover("hermes", Some(&path), "sessions", "read", None);
        Ok(rows.into_iter().filter_map(|row| {
            let origin = decode(&row["origin_json"]);
            if truth(&origin["imported_from"]) {
                return None;
            }
            let fields = ["time_updated", "updated_at", "last_activity_at", "ended_at", "message_updated", "started_at"];
            let updated = fields.iter().filter_map(|field| parse_ts(&row[field])).max();
            let repo = Path::new(s(&row, "git_repo_root"))
                .file_name()
                .and_then(|name| name.to_str());
            Some(json!({
                "harness":"hermes","home":ctx.tilde(path.parent()?),"id":row["id"],
                "parent":row["parent_session_id"],"kind":if truth(&row["parent_session_id"]) {"subagent"} else {"main"},
                "cwd":row["cwd"],"title":row["title"],"model":row["model"],"repo":repo,
                "branch":row["git_branch"],"started":db::stamp(&row["started_at"]),
                "updated":updated.map(crate::util::iso),
                "source_version":fields.iter().map(|field| &row[field]).collect::<Vec<_>>(),
                "source_count":row["message_count"],
                "archived":truth(&row["archived"]),"path":format!("{}#session={}",ctx.tilde(&path),s(&row,"id")),
                "input_tokens":row["input_tokens"],"output_tokens":row["output_tokens"],
                "cache_read_tokens":row["cache_read_tokens"],"cache_write_tokens":row["cache_write_tokens"],
                "reasoning_tokens":row["reasoning_tokens"],"calls":row["api_call_count"],
            }))
        }).collect())
    }
}

fn decode(value: &Value) -> Value {
    if let Some(text) = value.as_str() {
        serde_json::from_str(text).unwrap_or_else(|_| value.clone())
    } else {
        value.clone()
    }
}

impl StoreAdapter for Hermes {
    fn name(&self) -> &'static str {
        "hermes"
    }
    fn display_name(&self) -> &'static str {
        "Hermes"
    }
    fn homes(&self, ctx: &Context) -> Vec<PathBuf> {
        let path = Self::path(ctx);
        path.is_file()
            .then(|| path.parent().unwrap().to_path_buf())
            .into_iter()
            .collect()
    }
    fn sessions(
        &self,
        ctx: &Context,
        since: Option<DateTime<Utc>>,
        subagents: bool,
    ) -> Result<Vec<Session>> {
        let mut rows = Self::list(ctx, None)?;
        rows.retain(|row| {
            (subagents || !truth(&row["parent"]))
                && since.is_none_or(|since| parse_ts(&row["updated"]).is_some_and(|ts| ts >= since))
        });
        Ok(rows)
    }
    fn resolve(&self, ctx: &Context, ident: &str) -> Result<Vec<Session>> {
        Self::list(ctx, Some(ident))
    }
    fn events<'a>(
        &self,
        ctx: &'a Context,
        row: &'a Session,
        _: Option<&[String]>,
    ) -> Result<Box<dyn Iterator<Item = Event> + 'a>> {
        let path = Self::path(ctx);
        let con = db::open_without_idle_sidecars(ctx, "hermes", &path)?;
        let available = columns(&con, "messages")?;
        ensure!(
            available.contains("role"),
            "Hermes messages.role is missing"
        );
        let fields = projection(
            &available,
            &[
                "role",
                "content",
                "tool_calls",
                "tool_call_id",
                "tool_name",
                "timestamp",
                "time_created",
                "time_updated",
                "is_error",
            ],
            "m",
        );
        let id = if available.contains("id") {
            "m.id"
        } else {
            "m.rowid"
        };
        let rows = db::query(
            &con,
            &format!(
                "select cast({id} as text) as id,{fields} from messages m where m.session_id=? order by {id}"
            ),
            &[row["id"].clone()],
        )?;
        let mut events = Vec::new();
        for mut record in rows {
            let id = s(&record, "id").to_owned();
            let ts = ["timestamp", "time_created", "time_updated"]
                .iter()
                .find_map(|key| parse_ts(&record[key]));
            record["tool_calls"] = decode(&record["tool_calls"]);
            let omitted = omit_blobs(&mut record);
            let mut copies = CopySet::default();
            let encoded = record.to_string();
            copies.collect(&encoded);
            let record = copies.matcher().scrub_json(&encoded);
            let role = match s(&record, "role") {
                "user" => "prompt",
                "assistant" => "assistant",
                "tool" | "tool_result" => "result",
                "system" => "system",
                _ => continue,
            };
            let start = events.len();
            let content = crate::adapters::claude::body(&record["content"]);
            if !content.is_empty() || role == "result" {
                let mut event = Event::new(role, content, ts);
                event.model = opt_s(row, "model");
                event.tool_use_id = opt_s(&record, "tool_call_id");
                event.name = opt_s(&record, "tool_name");
                event.error = truth(&record["is_error"]);
                events.push(event);
            }
            for call in record["tool_calls"].as_array().into_iter().flatten() {
                let mut event = Event::new("tool", "", ts);
                let function = call.get("function").unwrap_or(call);
                event.name = opt_s(function, "name");
                event.id = opt_s(call, "id").or_else(|| opt_s(call, "tool_call_id"));
                event.input = function
                    .get("arguments")
                    .or_else(|| function.get("input"))
                    .map(decode);
                events.push(event);
            }
            for event in &mut events[start..] {
                event.native_id = Some(id.clone());
                event.blob_omitted = omitted;
            }
        }
        Ok(Box::new(events.into_iter()))
    }
    fn where_info(&self, ctx: &Context) -> Result<Vec<Value>> {
        let path = Self::path(ctx);
        if !path.try_exists()? {
            return Ok(Vec::new());
        }
        let rows = Self::list(ctx, None)?;
        Ok(vec![
            json!({"harness":"hermes","path":ctx.tilde(&path),"sessions":rows.len(),
            "newest":rows.iter().filter_map(|row|parse_ts(&row["updated"])).max(),
            "index":"sessions + messages (imported provider transcripts skipped)","notes":""}),
        ])
    }
}
