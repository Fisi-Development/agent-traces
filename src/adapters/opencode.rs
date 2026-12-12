use crate::{
    adapters::StoreAdapter,
    context::Context,
    model::{Event, Session},
    storage::sqlite as db,
    util::{opt_s, parse_ts, s, truth, value_text},
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf};
pub struct OpenCode;
impl OpenCode {
    pub(crate) fn path(ctx: &Context) -> PathBuf {
        ctx.data_home().join("opencode").join("opencode.db")
    }
    fn query(&self, ctx: &Context, filter: &str, args: &[Value]) -> Result<Vec<Session>> {
        let path = Self::path(ctx);
        if !path.exists() {
            return Ok(vec![]);
        }
        let con = match db::open(ctx, "opencode", &path) {
            Ok(c) => c,
            Err(_) => return Ok(vec![]),
        };
        if !db::table_exists(&con, "session_v2")? {
            ctx.diagnostic(
                "unsupported_store",
                Some("opencode"),
                Some(&path),
                "session_v2 table is absent",
            );
            ctx.cover(
                "opencode",
                Some(&path),
                "sessions",
                "unreadable",
                Some("session_v2 table is absent".into()),
            );
            return Ok(vec![]);
        }
        let (watermark_fields, watermark_joins) = if ctx.normalized_sync.get() {
            let mut fields = String::new();
            let mut joins = String::new();
            for (table, alias, id) in [
                ("session_message", "sm_wm", "message_updated"),
                ("session_part", "sp_wm", "part_updated"),
            ] {
                let columns = db::query(
                    &con,
                    "select name from pragma_table_info(?)",
                    &[json!(table)],
                )?;
                let has = |name: &str| columns.iter().any(|col| col["name"].as_str() == Some(name));
                if has("session_id") && has("time_updated") {
                    fields.push_str(&format!(",{alias}.{id}"));
                    joins.push_str(&format!(
                        " left join (select session_id, max(time_updated) as {id} from {table} group by session_id) {alias} on {alias}.session_id=session_v2.id"
                    ));
                }
            }
            (fields, joins)
        } else {
            (String::new(), String::new())
        };
        let first_user = if db::table_exists(&con, "session_message")? {
            let columns = db::query(
                &con,
                "select name from pragma_table_info('session_message')",
                &[],
            )?;
            let has = |name: &str| columns.iter().any(|col| col["name"].as_str() == Some(name));
            if ["session_id", "type", "seq", "data"].iter().all(|c| has(c)) {
                ",(select data from session_message fu where fu.session_id=session_v2.id and fu.type='user' order by fu.seq limit 1) as first_user_data"
            } else {
                ""
            }
        } else {
            ""
        };
        let rows = match db::query(
            &con,
            &format!(
                "select session_v2.id,session_v2.parent_id,session_v2.directory,session_v2.title,session_v2.model,session_v2.agent,session_v2.time_created,session_v2.time_updated,session_v2.time_archived{watermark_fields}{first_user} from session_v2{watermark_joins} {filter}"
            ),
            args,
        ) {
            Ok(r) => r,
            Err(e) => {
                db::report(ctx, "opencode", &path, &e);
                return Ok(vec![]);
            }
        };
        ctx.cover("opencode", Some(&path), "sessions", "read", None);
        Ok(rows.iter().map(|r| {let model:Value=serde_json::from_str(s(r,"model")).unwrap_or(Value::Null);
            json!({"harness":"opencode","home":ctx.tilde(path.parent().unwrap()),"id":r["id"],"parent":r["parent_id"],"kind":if truth(&r["parent_id"]){"subagent"}else{"main"},"cwd":r["directory"],"branch":null,"title":r["title"],"first_prompt":null,"started":db::stamp(&r["time_created"]),"updated":db::stamp(&r["time_updated"]),"source_version":[r["time_updated"].clone(),r["message_updated"].clone(),r["part_updated"].clone()],"model":model["id"],"path":format!("{}#session={}",ctx.tilde(&path),s(r,"id")),"archived":truth(&r["time_archived"])})
        }).zip(rows.iter()).map(|(mut row,r):(Value,_)|{
            let text=serde_json::from_str::<Value>(s(r,"first_user_data")).ok().and_then(|d|opt_s(&d,"text")).unwrap_or_default();
            for (key,value) in crate::launch::fields(&text){row[key]=value;}
            row
        }).collect())
    }
}
impl StoreAdapter for OpenCode {
    fn name(&self) -> &'static str {
        "opencode"
    }
    fn display_name(&self) -> &'static str {
        "OpenCode"
    }
    fn homes(&self, ctx: &Context) -> Vec<PathBuf> {
        let p = Self::path(ctx);
        if p.exists() {
            vec![p.parent().unwrap().into()]
        } else {
            vec![]
        }
    }
    fn sessions(
        &self,
        ctx: &Context,
        since: Option<DateTime<Utc>>,
        subagents: bool,
    ) -> Result<Vec<Session>> {
        let mut conditions = Vec::new();
        let mut args = Vec::new();
        if let Some(t) = since {
            conditions.push("time_updated >= ?");
            args.push(json!(t.timestamp_millis()));
        }
        if !subagents {
            conditions.push("parent_id is null");
        }
        self.query(
            ctx,
            &if conditions.is_empty() {
                String::new()
            } else {
                format!("where {}", conditions.join(" and "))
            },
            &args,
        )
    }
    fn resolve(&self, ctx: &Context, id: &str) -> Result<Vec<Session>> {
        self.query(ctx, "where id like ?", &[json!(format!("{id}%"))])
    }
    fn events<'a>(
        &self,
        ctx: &'a Context,
        row: &'a Session,
        _needles: Option<&[String]>,
    ) -> Result<Box<dyn Iterator<Item = Event> + 'a>> {
        let path = Self::path(ctx);
        let con = db::open(ctx, "opencode", &path)?;
        con.execute_batch("BEGIN")?;
        // `select *`: stores from before `session_message.id` have no id column.
        let rows = match db::query(
            &con,
            "select * from session_message where session_id=? order by seq",
            &[row["id"].clone()],
        ) {
            Ok(v) => v,
            Err(e) => {
                db::report(ctx, "opencode", &path, &e);
                return Err(e);
            }
        };
        let parts = match message_parts(&con, &row["id"]) {
            Ok(p) => p,
            Err(e) => {
                db::report(ctx, "opencode", &path, &e);
                return Err(e);
            }
        };
        let mut out = Vec::new();
        for r in rows {
            let first = out.len();
            let ts = parse_ts(&r["time_created"]);
            let mut d = match serde_json::from_str::<Value>(s(&r, "data")) {
                Ok(v) => v,
                Err(e) => {
                    ctx.diagnostic(
                        "malformed_record",
                        Some("opencode"),
                        Some(&path),
                        e.to_string(),
                    );
                    continue;
                }
            };
            let omitted = crate::scrub::omit_blobs(&mut d);
            match s(&r, "type") {
                "user" => {
                    let text = s(&d, "text");
                    let (role, cleaned) = crate::adapters::claude::classify_claude_text(text, &d);
                    let machine = role != "prompt" || d["synthetic"] == true;
                    let mut event = Event::new("prompt", text, ts);
                    event.user_turn =
                        Some((if machine { text.to_owned() } else { cleaned }, machine));
                    out.push(event);
                }
                "assistant" => {
                    let model = opt_s(&d["model"], "id");
                    // OpenCode 2.x keeps an assistant message's parts in `session_part`
                    // and leaves `data.content` empty; older stores held them inline.
                    match parts.get(s(&r, "id")) {
                        Some(list) => {
                            for (raw, part_ts) in list {
                                match serde_json::from_str::<Value>(raw) {
                                    Ok(mut b) => {
                                        let omitted = crate::scrub::omit_blobs(&mut b);
                                        let start = out.len();
                                        block_events(&b, part_ts.or(ts), &model, &mut out);
                                        for event in &mut out[start..] {
                                            event.blob_omitted = omitted;
                                        }
                                    }
                                    Err(e) => ctx.diagnostic(
                                        "malformed_record",
                                        Some("opencode"),
                                        Some(&path),
                                        e.to_string(),
                                    ),
                                }
                            }
                        }
                        None => {
                            for b in d["content"].as_array().into_iter().flatten() {
                                block_events(b, ts, &model, &mut out);
                            }
                        }
                    }
                }
                "compaction" => out.push(Event::new("system", "[compacted]", ts)),
                "synthetic" | "system" => out.push(Event::new("notice", s(&d, "text"), ts)),
                _ => {}
            }
            let native_id = opt_s(&r, "id").unwrap_or_else(|| r["seq"].to_string());
            let skills = skills(&d["skills"]);
            if first == out.len() && (omitted || !skills.is_empty()) {
                out.push(Event::new("notice", "", ts));
            }
            for event in &mut out[first..] {
                event.native_id = Some(native_id.clone());
                event.blob_omitted |= omitted;
            }
            if let Some(event) = out.get_mut(first) {
                event.skills = skills;
                event.input_tokens = d["tokens"]["input"].as_u64().unwrap_or(0);
                event.output_tokens = d["tokens"]["output"].as_u64().unwrap_or(0);
            }
        }
        Ok(Box::new(out.into_iter()))
    }
    fn children(&self, ctx: &Context, row: &Session) -> Result<Vec<Session>> {
        self.query(ctx, "where parent_id = ?", &[row["id"].clone()])
    }
    fn where_info(&self, ctx: &Context) -> Result<Vec<Value>> {
        let path = Self::path(ctx);
        if !path.exists() {
            return Ok(vec![]);
        }
        let counts = db::read(
            ctx,
            "opencode",
            &path,
            "select count(*) as n,max(time_updated) as newest from session_v2",
            &[],
        )
        .unwrap_or_default();
        let r = counts.first().cloned().unwrap_or(Value::Null);
        Ok(vec![
            json!({"harness":"opencode","path":ctx.tilde(&path),"sessions":r["n"],"newest":parse_ts(&r["newest"]),"index":"session_v2 + session_message + session_part (not the storage/ json tree, not v1 tables)","notes":""}),
        ])
    }
}

/// Each message's `session_part` rows in ordinal order, keyed by message id, with the
/// part's own creation time. Empty when the store predates the table.
type Parts = HashMap<String, Vec<(String, Option<DateTime<Utc>>)>>;
fn message_parts(con: &rusqlite::Connection, session: &Value) -> Result<Parts> {
    let mut parts = Parts::new();
    if !db::table_exists(con, "session_part")? {
        return Ok(parts);
    }
    for p in db::query(
        con,
        "select message_id,data,time_created from session_part where session_id=? order by message_id,ordinal",
        std::slice::from_ref(session),
    )? {
        parts
            .entry(s(&p, "message_id").to_owned())
            .or_default()
            .push((s(&p, "data").to_owned(), parse_ts(&p["time_created"])));
    }
    Ok(parts)
}

/// Events for one assistant content block or part: `text`, and `tool` as a call then
/// its result or error. Reasoning and other part types carry no event.
fn block_events(
    b: &Value,
    ts: Option<DateTime<Utc>>,
    model: &Option<String>,
    out: &mut Vec<Event>,
) {
    match s(b, "type") {
        "text" if !s(b, "text").trim().is_empty() => {
            let mut e = Event::new("assistant", s(b, "text"), ts);
            e.model = model.clone();
            out.push(e)
        }
        "tool" => {
            let state = &b["state"];
            let mut e = Event::new("tool", "", ts);
            e.name = opt_s(b, "name").or_else(|| opt_s(b, "tool"));
            e.input = Some(state["input"].clone());
            e.id = opt_s(b, "id").or_else(|| opt_s(b, "callID"));
            if let Some(files) = state["metadata"]["files"].as_array() {
                e.files = files
                    .iter()
                    .filter_map(|file| {
                        Some((
                            file.as_str()
                                .map(str::to_owned)
                                .or_else(|| opt_s(file, "path"))?,
                            opt_s(file, "op").unwrap_or_else(|| "change".to_owned()),
                        ))
                    })
                    .collect();
            }
            out.push(e);
            let mut body = state["content"].clone();
            if let Some(arr) = body.as_array() {
                body = json!(
                    arr.iter()
                        .filter(|v| v.is_object())
                        .map(|v| s(v, "text"))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }
            // OpenCode 2.x writes a failed call's error as `{type, message}`.
            let error = match &state["error"] {
                Value::Object(o) if o.contains_key("message") => o["message"].clone(),
                other => other.clone(),
            };
            if truth(&body) || truth(&error) {
                let body = db::or(&body, &error);
                let text = value_text(&body);
                // A 2.x part records when the call finished; the result is stamped then,
                // not when the call started.
                let done = parse_ts(&b["time"]["completed"]).or(ts);
                let mut e = Event::new("result", text, done);
                e.tool_use_id = opt_s(b, "id").or_else(|| opt_s(b, "callID"));
                e.name = opt_s(b, "name").or_else(|| opt_s(b, "tool"));
                e.exit_code = state["metadata"]["exit_code"]
                    .as_i64()
                    .or_else(|| state["metadata"]["exit"].as_i64());
                e.duration_ms = parse_ts(&b["time"]["completed"])
                    .zip(parse_ts(&b["time"]["start"]))
                    .map(|(end, start)| (end - start).num_milliseconds());
                e.incomplete = matches!(
                    s(state, "status"),
                    "running" | "in_progress" | "pending" | "queued" | "starting" | "waiting"
                );
                e.error = s(state, "status") == "error"
                    || truth(&error)
                    || e.exit_code.is_some_and(|code| code != 0);
                out.push(e);
            }
        }
        _ => {}
    }
}

fn skills(value: &Value) -> Vec<(String, Option<String>)> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                Some((
                    item.as_str()
                        .map(str::to_owned)
                        .or_else(|| opt_s(item, "name"))?,
                    opt_s(item, "path"),
                ))
            })
            .collect(),
        Value::Object(items) => items
            .iter()
            .map(|(name, item)| {
                (
                    name.clone(),
                    item.as_str()
                        .map(str::to_owned)
                        .or_else(|| opt_s(item, "path")),
                )
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opencode_uses_v2_parent_filter_and_expands_tool_results() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        // The host's XDG_DATA_HOME would point at its live store, so give this fixture its own
        // data home and assert against it instead of skipping.
        let data_home = dir.path().join("fixture-xdg");
        let path = data_home.join("opencode").join("opencode.db");
        ctx.data_home = Some(data_home);
        assert_eq!(
            OpenCode::path(&ctx),
            path,
            "read the fixture's XDG data home"
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let con = rusqlite::Connection::open(&path).unwrap();
        con.execute_batch("PRAGMA journal_mode=WAL;CREATE TABLE session_v2(id TEXT,parent_id TEXT,directory TEXT,title TEXT,model TEXT,agent TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);CREATE TABLE session_message(session_id TEXT,type TEXT,data TEXT,time_created INTEGER,seq INTEGER);
INSERT INTO session_v2 VALUES('main',NULL,'/repo','Title','{\"id\":\"m\"}','agent',1700000000000,1700000001000,NULL);
INSERT INTO session_v2 VALUES('child','main','/repo','Child',NULL,'agent',1700000000000,1700000001000,NULL);").unwrap();
        let data = json!({"content":[{"type":"tool","name":"read","id":"call","state":{"input":{"path":"a"},"content":[{"text":"broken"}],"status":"error"}}]});
        con.execute(
            "INSERT INTO session_message VALUES('main','assistant',?,1700000001000,1)",
            [data.to_string()],
        )
        .unwrap();
        let rows = OpenCode.sessions(&ctx, None, false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["model"], "m");
        assert_eq!(OpenCode.children(&ctx, &rows[0]).unwrap()[0]["id"], "child");
        let events = OpenCode
            .events(&ctx, &rows[0], None)
            .unwrap()
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].name.as_deref(), Some("read"));
        assert_eq!(events[1].text, "broken");
        assert!(events[1].error);
        // The result carries its call's id, so `show --full` can pair them.
        assert_eq!(events[0].id.as_deref(), Some("call"));
        assert_eq!(events[1].tool_use_id.as_deref(), Some("call"));
    }

    #[test]
    fn opencode_reads_launch_stamp_from_first_user_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        let data_home = dir.path().join("fixture-xdg");
        let path = data_home.join("opencode").join("opencode.db");
        ctx.data_home = Some(data_home);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let con = rusqlite::Connection::open(&path).unwrap();
        con.execute_batch(
            "PRAGMA journal_mode=WAL;CREATE TABLE session_v2(id TEXT,parent_id TEXT,directory TEXT,title TEXT,model TEXT,agent TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);
CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);
INSERT INTO session_v2 VALUES('stamped',NULL,'/repo','T',NULL,'build',1700000000000,1700000009000,NULL);
INSERT INTO session_v2 VALUES('plain',NULL,'/repo','T',NULL,'build',1700000000000,1700000009000,NULL);
INSERT INTO session_message VALUES('a2','stamped','user',7,1700000002000,1700000002000,'{\"text\":\"[harbor-launch v1 surface=labs subject=charter:other launcher=t3-workflow]\\nlater\"}');
INSERT INTO session_message VALUES('a0','stamped','system',1,1700000000000,1700000000000,'{\"text\":\"[harbor-launch v1 surface=wrong subject=charter:wrong]\"}');
INSERT INTO session_message VALUES('a1','stamped','user',5,1700000001000,1700000001000,'{\"text\":\"[harbor-launch v1 surface=labs subject=charter:labs-exploration launcher=t3-workflow]\\nSwarm lane: d1\"}');
INSERT INTO session_message VALUES('b1','plain','user',1,1700000001000,1700000001000,'{\"text\":\"run it\"}');",
        )
        .unwrap();
        let stamped = &OpenCode.resolve(&ctx, "stamped").unwrap()[0];
        assert_eq!(stamped["launch_surface"], "labs");
        assert_eq!(stamped["launch_subject"], "charter:labs-exploration");
        assert_eq!(stamped["launch_launcher"], "t3-workflow");
        assert!(stamped["launch_parent"].is_null());
        let plain = &OpenCode.resolve(&ctx, "plain").unwrap()[0];
        assert!(plain["launch_subject"].is_null());
        let legacy = crate::core::legacy_row(stamped);
        assert_eq!(legacy["launch_subject"], "charter:labs-exploration");
    }

    /// OpenCode 2.x (seen on 2.4.5) leaves `session_message.data.content` empty and writes
    /// each assistant part to `session_part`. Until 0.4.24 `show` printed only the prompt.
    #[test]
    fn opencode_reads_assistant_parts_from_session_part() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        let data_home = dir.path().join("fixture-xdg");
        let path = data_home.join("opencode").join("opencode.db");
        ctx.data_home = Some(data_home);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let con = rusqlite::Connection::open(&path).unwrap();
        con.execute_batch(
            "PRAGMA journal_mode=WAL;CREATE TABLE session_v2(id TEXT,parent_id TEXT,directory TEXT,title TEXT,model TEXT,agent TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);
CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);
CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,call_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
INSERT INTO session_v2 VALUES('ses',NULL,'/repo','T',NULL,'build',1700000000000,1700000009000,NULL);
INSERT INTO session_message VALUES('m1','ses','user',1,1700000000000,1700000000000,'{\"text\":\"run it\"}');
INSERT INTO session_message VALUES('m2','ses','assistant',2,1700000001000,1700000001000,'{\"model\":{\"id\":\"mdl\"},\"content\":[]}');
INSERT INTO session_message VALUES('m3','ses','assistant',3,1700000005000,1700000005000,'{\"model\":{\"id\":\"mdl\"},\"content\":[]}');",
        )
        .unwrap();
        let part = |msg: &str, ord: i64, t: i64, data: Value| {
            con.execute(
                "INSERT INTO session_part VALUES(?1,'ses',?2,?3,NULL,?4,?4,?5)",
                rusqlite::params![msg, ord, s(&data, "type"), t, data.to_string()],
            )
            .unwrap();
        };
        // Inserted out of order: ordinal, then message seq, decide the order.
        part("m3", 0, 1700000006000, json!({"type":"text","text":"done"}));
        part(
            "m2",
            2,
            1700000004000,
            json!({"type":"tool","id":"c2","name":"shell","state":{"status":"error","input":{"command":"y"},"content":[],"error":{"type":"aborted","message":"interrupted"}}}),
        );
        part(
            "m2",
            1,
            1700000003000,
            json!({"type":"tool","id":"c1","name":"shell","state":{"status":"completed","input":{"command":"x"},"content":[{"type":"text","text":"probe=part"}]},"time":{"created":1700000003000i64,"completed":1700000003500i64}}),
        );
        part(
            "m2",
            0,
            1700000002000,
            json!({"type":"reasoning","text":"thinking"}),
        );
        let rows = OpenCode.resolve(&ctx, "ses").unwrap();
        let events = OpenCode
            .events(&ctx, &rows[0], None)
            .unwrap()
            .collect::<Vec<_>>();
        let kinds = events
            .iter()
            .map(|e| (e.role.as_str(), e.text.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                ("prompt", "run it"),
                ("tool", ""),
                ("result", "probe=part"),
                ("tool", ""),
                ("result", "interrupted"),
                ("assistant", "done"),
            ]
        );
        assert_eq!(events[1].input, Some(json!({"command":"x"})));
        assert_eq!(events[2].tool_use_id.as_deref(), Some("c1"));
        assert!(!events[2].error);
        assert!(events[4].error);
        assert_eq!(events[5].model.as_deref(), Some("mdl"));
        // Each part keeps its own time, not its message's; a result is stamped when its
        // call completed, and falls back to the part's time when the part has none.
        assert_eq!(events[1].ts, parse_ts(&json!(1700000003000i64)));
        assert_eq!(events[2].ts, parse_ts(&json!(1700000003500i64)));
        assert_eq!(events[4].ts, parse_ts(&json!(1700000004000i64)));
    }
}
