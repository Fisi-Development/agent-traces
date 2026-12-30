use crate::{
    adapters::StoreAdapter,
    context::Context,
    model::{Event, Session},
    storage::sqlite as db,
    traces_db::table_columns,
    util::{one_line, parse_ts, s, truth},
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

enum MessageScope {
    Transcript,
    Prompts,
    PromptsWithPrevious,
}

pub struct T3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct T3StoreTables {
    pub projects: bool,
    pub threads: bool,
    pub messages: bool,
}

impl T3StoreTables {
    pub fn is_v2(&self) -> bool {
        self.projects || self.threads
    }
}

pub(crate) fn t3_store_tables(con: &rusqlite::Connection) -> Result<T3StoreTables> {
    let mut stmt = con.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('projection_projects','orchestration_v2_projection_threads','orchestration_v2_projection_messages')",
    )?;
    let mut tables = T3StoreTables {
        projects: false,
        threads: false,
        messages: false,
    };
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for name in rows {
        match name?.as_str() {
            "projection_projects" => tables.projects = true,
            "orchestration_v2_projection_threads" => tables.threads = true,
            "orchestration_v2_projection_messages" => tables.messages = true,
            _ => {}
        }
    }
    Ok(tables)
}

pub(crate) struct ResolveMemo {
    native_threads: Vec<(String, String)>,
    rows: Vec<Session>,
}

enum Threads<'a> {
    Metadata,
    All,
    Lookup(&'a str, &'a HashSet<&'a str>),
}

fn thread_matches(thread: &str, id: &str, native_matches: &HashSet<&str>) -> bool {
    thread.starts_with(id)
        || crate::core::bare_thread_id(thread).starts_with(id)
        || native_matches.contains(thread)
}

fn matches_v2(row: &Session, id: &str, native_matches: &HashSet<&str>) -> bool {
    thread_matches(s(row, "id"), id, native_matches) || s(row, "provider_id").starts_with(id)
}

impl T3 {
    /// Only the narrow projections needed to attach a provider transcript or
    /// a child thread. The normalized sync never opens a T3 message projection.
    pub(crate) fn normalized_sessions(ctx: &Context) -> Result<Vec<Session>> {
        match Self::open_v2(ctx)? {
            Some(con) => Self.merged(ctx, &con, Threads::Metadata),
            None => Self.query_v1(ctx, "", &[]),
        }
    }

    pub(crate) fn normalized_links(ctx: &Context) -> Result<(Vec<Value>, Vec<Value>)> {
        let Some(con) = Self::open_v2(ctx)? else {
            return Ok((Vec::new(), Vec::new()));
        };
        con.execute_batch("BEGIN")?;
        let aliases = if db::table_exists(&con, "orchestration_v2_projection_provider_threads")? {
            db::query(&con,
                "select thread_id,driver as provider,cast(json_extract(payload_json,'$.nativeThreadRef.nativeId') as text) as native_session_id
                from orchestration_v2_projection_provider_threads where json_valid(payload_json)", &[])?
        } else {
            Vec::new()
        };
        let table = "orchestration_v2_projection_subagents";
        let edges = if db::table_exists(&con, table)? {
            let fields = table_columns(&con, table)?;
            let has = |name: &str| fields.contains(name);
            let get = |name: &str| db::projection(&fields, &[name], "s");
            let child = if has("payload_json") {
                let column = if has("child_thread_id") {
                    "child_thread_id"
                } else {
                    "null"
                };
                format!("coalesce({column},case when json_valid(payload_json) then
                    coalesce(json_extract(payload_json,'$.childThreadId'),json_extract(payload_json,'$.child.threadId'))
                    end) as child_thread_id")
            } else {
                get("child_thread_id")
            };
            db::query(
                &con,
                &format!(
                    "select thread_id as parent_t3_thread_id,{child},{},{},{} from {table} s order by updated_at,thread_id",
                    get("provider"),
                    get("status"),
                    get("updated_at")
                ),
                &[],
            )?
        } else {
            Vec::new()
        };
        Ok((aliases, edges))
    }

    pub(crate) fn prompt_links(ctx: &Context) -> Result<Vec<Value>> {
        let Some(con) = Self::open_v2(ctx)? else {
            return Ok(vec![]);
        };
        db::query(
            &con,
            "select thread_id,driver,json_extract(payload_json,'$.nativeThreadRef.nativeId') as native_id from orchestration_v2_projection_provider_threads",
            &[],
        )
    }

    pub(crate) fn prompt_messages(
        ctx: &Context,
        row: &Session,
        with_previous: bool,
    ) -> Result<Vec<Event>> {
        let v2 = s(row, "path").starts_with(&format!("{}#thread=", ctx.tilde(&Self::path_v2(ctx))));
        let path = if v2 {
            Self::path_v2(ctx)
        } else {
            Self::path(ctx)
        };
        let con = db::open(ctx, "t3", &path)?;
        let scope = if with_previous {
            MessageScope::PromptsWithPrevious
        } else {
            MessageScope::Prompts
        };
        Ok(Self::message_events(ctx, &con, row, v2, scope)?
            .into_iter()
            .map(|(_, event)| event)
            .collect())
    }

    fn message_events(
        ctx: &Context,
        con: &rusqlite::Connection,
        row: &Session,
        v2: bool,
        scope: MessageScope,
    ) -> Result<Vec<(String, Event)>> {
        let path = if v2 {
            Self::path_v2(ctx)
        } else {
            Self::path(ctx)
        };
        let query = if v2 {
            "select role,created_at,payload_json from orchestration_v2_projection_messages where thread_id=?"
        } else {
            "select role,text,created_at from projection_thread_messages where thread_id=?"
        };
        let suffix = match scope {
            MessageScope::Transcript if v2 => " and role in ('user','assistant')",
            MessageScope::Transcript => "",
            MessageScope::Prompts => " and role='user' order by created_at,rowid",
            MessageScope::PromptsWithPrevious => {
                " and role in ('user','assistant') order by created_at,rowid"
            }
        };
        db::query(con, &format!("{query}{suffix}"), &[row["id"].clone()])?
            .into_iter()
            .map(|m| {
                let user = s(&m, "role") == "user";
                let prompt = user && !matches!(scope, MessageScope::Transcript);
                let payload: Value = if v2 {
                    let raw = s(&m, "payload_json");
                    // A prompt the caller asked for must fail loudly when it is
                    // unreadable; a transcript row only reports and carries on.
                    if prompt {
                        serde_json::from_str(raw)?
                    } else {
                        Self::payload(ctx, &path, s(row, "id"), "payload_json", raw)
                    }
                } else {
                    Value::Null
                };
                let data = if v2 { &payload } else { &m };
                let mut event = Event::new(
                    if user { "prompt" } else { "assistant" },
                    s(data, "text"),
                    parse_ts(&m["created_at"]),
                );
                if prompt {
                    let typed = data["createdBy"] == "user"
                        && matches!(s(data, "creationSource"), "web" | "desktop" | "mobile");
                    event.user_turn = Some((event.text.clone(), !typed));
                }
                Ok((s(&m, "created_at").into(), event))
            })
            .collect()
    }

    /// Read all local threads and pending request kinds in one consistent snapshot.
    pub fn snapshot(ctx: &Context) -> Result<Value> {
        let con = Self::open_v2(ctx)?.ok_or_else(|| anyhow::anyhow!("T3 v2 store not found"))?;
        con.execute_batch("BEGIN")?;
        let rows = db::query(
            &con,
            "select t.thread_id,t.title,r.status,r.run_id as latest_run_id
             from orchestration_v2_projection_threads t
             left join orchestration_v2_projection_runs r on r.run_id=(
               select run_id from orchestration_v2_projection_runs where thread_id=t.thread_id
               order by ordinal desc,run_id desc limit 1)
             where t.deleted_at is null order by t.thread_id",
            &[],
        )?;
        let pending = db::query(&con,
            "select q.thread_id,q.kind from orchestration_v2_projection_runtime_requests q
             join orchestration_v2_projection_threads t on t.thread_id=q.thread_id
             where t.deleted_at is null and q.status='pending'
             union
             select i.thread_id,'user_input' as kind from orchestration_v2_projection_turn_items i
             join orchestration_v2_projection_runs r on r.run_id=i.run_id and r.thread_id=i.thread_id
             join orchestration_v2_projection_threads t on t.thread_id=i.thread_id
             where t.deleted_at is null and i.type='secret_request' and i.status='waiting'
               and r.status in ('preparing','queued','starting','running','waiting')
             order by 1,2", &[])?;
        let mut requests = serde_json::Map::new();
        for row in pending {
            requests
                .entry(s(&row, "thread_id").to_owned())
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .unwrap()
                .push(row["kind"].clone());
        }
        let threads: Vec<Value> = rows.into_iter().map(|row| {
            json!({"thread_id":row["thread_id"],"title":row["title"],
                "status":if row["status"].is_null() { json!("idle") } else { row["status"].clone() },
                "latest_run_id":row["latest_run_id"],
                "link":format!("t3-thread://v1/{}",s(&row,"thread_id"))})
        }).collect();
        Ok(json!({"threads":threads,"requests":requests}))
    }

    /// Export only the latest user/assistant text, redacted before bounding it.
    pub fn summary(ctx: &Context, thread: &str) -> Result<Value> {
        let con = Self::open_v2(ctx)?.ok_or_else(|| anyhow::anyhow!("T3 v2 store not found"))?;
        con.execute_batch("BEGIN")?;
        let rows = db::query(
            &con,
            "select thread_id from orchestration_v2_projection_threads where thread_id=? and deleted_at is null",
            &[json!(thread)],
        )?;
        anyhow::ensure!(!rows.is_empty(), "no T3 thread matches {thread:?}");
        let message = db::query(
            &con,
            "select payload_json from orchestration_v2_projection_messages
             where thread_id=? and role in ('user','assistant')
             order by updated_at desc,message_id desc limit 1",
            &[json!(thread)],
        )?
        .pop();
        let text = match message {
            Some(row) => {
                let payload: Value = serde_json::from_str(s(&row, "payload_json"))?;
                let collapsed = s(&payload, "text")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                crate::util::redact(&collapsed)
                    .chars()
                    .take(500)
                    .collect::<String>()
            }
            None => String::new(),
        };
        Ok(json!({"thread_id":thread,"text":text}))
    }
    /// Inspect orchestration metadata without exporting message or file payloads.
    pub fn state(ctx: &Context, threads: &[String]) -> Result<Vec<Value>> {
        let con = Self::open_v2(ctx)?.ok_or_else(|| anyhow::anyhow!("T3 v2 store not found"))?;
        // All thread, run and checkpoint reads share one SQLite snapshot.
        con.execute_batch("BEGIN")?;
        let has_updated_at =
            table_columns(&con, "orchestration_v2_projection_threads")?.contains("updated_at");
        threads
            .iter()
            .map(|thread| Self::state_in_snapshot(&con, thread, has_updated_at))
            .collect()
    }

    fn state_in_snapshot(
        con: &rusqlite::Connection,
        thread: &str,
        has_updated_at: bool,
    ) -> Result<Value> {
        let (harness, id) = crate::core::split_address(thread)?;
        anyhow::ensure!(harness.is_none_or(|h| h == "t3"), "expected a T3 thread id");
        let columns = if has_updated_at { ",updated_at" } else { "" };
        let rows = db::query(con,
            &format!("select thread_id,title,payload_json{columns} from orchestration_v2_projection_threads
             where deleted_at is null and (thread_id=?1 or substr(thread_id,instr(thread_id,':')+1)=?1)"),
            &[json!(id)])?;
        anyhow::ensure!(!rows.is_empty(), "no T3 thread matches {thread:?}");
        anyhow::ensure!(
            rows.len() == 1,
            "ambiguous T3 thread {thread:?}; give its prefixed id"
        );
        let row = &rows[0];
        let payload: Value = serde_json::from_str(s(row, "payload_json"))?;
        let run = db::query(con,
            "select run_id,status from orchestration_v2_projection_runs where thread_id=? order by ordinal desc,run_id desc limit 1",
            &[row["thread_id"].clone()])?.pop().unwrap_or(Value::Null);
        let checkpoint = if db::table_exists(con, "orchestration_v2_projection_checkpoints")? {
            db::query(con,
                "select checkpoint_id,status,captured_at,payload_json from orchestration_v2_projection_checkpoints
                 where thread_id=? order by captured_at desc,checkpoint_id desc limit 1",
                &[row["thread_id"].clone()])?.pop()
                .map(|mut c| -> Result<Value> {
                    let payload: Value = serde_json::from_str(s(&c, "payload_json"))?;
                    c.as_object_mut().expect("query row is an object").remove("payload_json");
                    c["ref"] = payload["ref"].clone();
                    Ok(c)
                }).transpose()?.unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let mut state = json!({"thread_id":row["thread_id"],"title":row["title"],
            "branch":payload["branch"],"worktree_path":payload["worktreePath"]});
        if has_updated_at {
            state["updated_at"] = row["updated_at"].clone();
        }
        state["latest_run"] = run;
        state["latest_checkpoint"] = checkpoint;
        Ok(state)
    }
    pub(crate) fn running(&self, ctx: &Context) -> Result<Vec<Session>> {
        // A v1-only home keeps 0.1.0's query, so `live` output there is unchanged.
        if Self::open_v2(ctx)?.is_none() {
            return self.query_v1(ctx, "and r.status = 'running'", &[]);
        }
        Ok(self
            .sessions(ctx, None, false)?
            .into_iter()
            .filter(|r| s(r, "status") == "running")
            .collect())
    }
    fn path(ctx: &Context) -> PathBuf {
        ctx.home.join(".t3").join("userdata").join("state.sqlite")
    }
    fn path_v2(ctx: &Context) -> PathBuf {
        Self::path(ctx).with_file_name("statev2.sqlite")
    }
    pub(super) fn open_v2(ctx: &Context) -> Result<Option<rusqlite::Connection>> {
        let path = Self::path_v2(ctx);
        if !path.exists() {
            return Ok(None);
        }
        let con = db::open(ctx, "t3", &path)?;
        let tables = t3_store_tables(&con)?;
        if tables.is_v2() && tables.threads {
            Ok(Some(con))
        } else {
            Ok(None)
        }
    }
    /// Parse one T3 payload column.
    ///
    /// An empty column means the field was never written, which is normal, so it
    /// stays a silent null. Non-empty JSON that does not parse is reported as a
    /// `malformed_record` naming the thread, then reads as null. Use this rather
    /// than `serde_json::from_str(..).unwrap_or(Value::Null)`, which drops the
    /// branch, worktree, model or tool call a row carried with no diagnostic.
    fn payload(ctx: &Context, path: &Path, thread: &str, key: &str, raw: &str) -> Value {
        if raw.trim().is_empty() {
            return Value::Null;
        }
        match serde_json::from_str(raw) {
            Ok(value) => value,
            Err(error) => {
                ctx.malformed_row(
                    Some("t3"),
                    path,
                    &format!("{thread}:{key}"),
                    format!("thread {thread} {key}: {error}"),
                );
                Value::Null
            }
        }
    }
    fn sessions_sql(scope: &Threads, matches: usize) -> String {
        let (latest, messages, filter) = match scope {
            Threads::Metadata => ("null as latest_user_message_at", "", ""),
            Threads::Lookup(..) if matches > 1 => (
                "lm.latest_user_message_at",
                "left join (select thread_id, max(created_at) as latest_user_message_at
              from orchestration_v2_projection_messages where role='user'
                and thread_id in (select value from json_each(?1))
              group by thread_id) lm on lm.thread_id=t.thread_id",
                " and +t.thread_id in (select value from json_each(?1))",
            ),
            Threads::Lookup(..) => (
                "(select max(m.created_at) from orchestration_v2_projection_messages m
                  where m.thread_id=t.thread_id and m.role='user') as latest_user_message_at",
                "",
                " and t.thread_id in (select value from json_each(?1))",
            ),
            Threads::All => (
                "lm.latest_user_message_at",
                "left join (select thread_id, max(created_at) as latest_user_message_at
              from orchestration_v2_projection_messages where role='user'
              group by thread_id) lm on lm.thread_id=t.thread_id",
                "",
            ),
        };
        format!("
            select t.thread_id, t.title, t.created_at, t.updated_at, t.archived_at,
              t.provider_instance_id, t.payload_json, p.workspace_root,
              {latest},
              pt.driver, pt.payload_json as provider_payload,
              case when exists(select 1 from orchestration_v2_projection_runs
                where thread_id=t.thread_id and status in ('preparing','starting','running','waiting'))
                then 'running' else (select status from orchestration_v2_projection_runs
                where thread_id=t.thread_id order by ordinal desc limit 1) end as status
            from orchestration_v2_projection_threads t
            left join projection_projects p on p.project_id=t.project_id
            {messages}
            left join orchestration_v2_projection_provider_threads pt on pt.provider_thread_id=coalesce(
              (select provider_thread_id from orchestration_v2_projection_provider_threads
               where thread_id=t.thread_id and provider_thread_id=t.active_provider_thread_id),
              (select provider_thread_id from orchestration_v2_projection_provider_threads
               where thread_id=t.thread_id
                 and coalesce(json_extract(payload_json,'$.nativeThreadRef.nativeId'),'') <> ''
               order by updated_at desc limit 1))
            where t.deleted_at is null{filter}")
    }
    fn query_v2(
        ctx: &Context,
        con: &rusqlite::Connection,
        scope: Threads,
        ids: &HashSet<&str>,
    ) -> Result<Vec<Session>> {
        let path = Self::path_v2(ctx);
        let (sql, args) = if let Threads::Lookup(id, native) = scope {
            let selected: Vec<_> = ids
                .iter()
                .filter(|t| thread_matches(t, id, native))
                .collect();
            if selected.len() > 1 && selected.len() == ids.len() {
                (Self::sessions_sql(&Threads::All, 0), Vec::new())
            } else {
                (
                    Self::sessions_sql(&scope, selected.len()),
                    vec![json!(selected)],
                )
            }
        } else {
            (Self::sessions_sql(&scope, 0), Vec::new())
        };
        let rows = db::query(con, &sql, &args).inspect_err(|e| db::report(ctx, "t3", &path, e))?;
        ctx.cover("t3", Some(&path), "sessions", "read", None);
        Ok(rows.iter().map(|r| {
            let thread = s(r, "thread_id");
            let payload = Self::payload(ctx, &path, thread, "payload_json", s(r, "payload_json"));
            let provider_payload = Self::payload(ctx, &path, thread, "provider_payload", s(r, "provider_payload"));
            let driver = match s(r, "driver") { "claudeAgent" => "claude", v => v };
            json!({"harness":"t3", "home":ctx.tilde(path.parent().unwrap()),
                "id":r["thread_id"], "parent":null, "kind":"main",
                "cwd":db::or(&payload["worktreePath"], &r["workspace_root"]),
                "branch":payload["branch"], "title":r["title"], "first_prompt":null,
                "started":r["created_at"], "updated":db::or(&r["latest_user_message_at"], &r["updated_at"]),
                "model":payload["modelSelection"]["model"],
                "path":format!("{}#thread={}",ctx.tilde(&path),s(r,"thread_id")),
                "provider_instance":r["provider_instance_id"].as_str().map(|v| json!(v)).unwrap_or_else(|| payload["modelSelection"]["instanceId"].clone()),
                "provider":if driver.is_empty() {Value::Null} else {json!(driver)},
                "provider_id":provider_payload["nativeThreadRef"]["nativeId"],
                "status":r["status"], "archived":!r["archived_at"].is_null()})
        }).collect())
    }
    fn merged(
        &self,
        ctx: &Context,
        con: &rusqlite::Connection,
        scope: Threads,
    ) -> Result<Vec<Session>> {
        let ids = db::query(
            con,
            "select thread_id from orchestration_v2_projection_threads",
            &[],
        )?;
        let ids: HashSet<_> = ids.iter().map(|r| s(r, "thread_id")).collect();
        let mut rows = Self::query_v2(ctx, con, scope, &ids)?;
        rows.extend(
            self.query_v1(ctx, "", &[])?
                .into_iter()
                .filter(|r| !ids.contains(s(r, "id"))),
        );
        Ok(rows)
    }
    fn events_v2(ctx: &Context, row: &Session) -> Result<Vec<(String, Event)>> {
        let path = Self::path_v2(ctx);
        let con = db::open(ctx, "t3", &path)?;
        let result = (|| -> Result<Vec<(String, Event)>> {
            let mut events = Self::message_events(ctx, &con, row, true, MessageScope::Transcript)?;
            let items = db::query(
                &con,
                "select type,status,updated_at,payload_json from orchestration_v2_projection_turn_items where thread_id=? and (type='error' or (type in ('command_execution','dynamic_tool','file_change','file_search','web_search') and status in ('completed','failed')))",
                &[row["id"].clone()],
            )?;
            for item in items {
                let data = Self::payload(
                    ctx,
                    &path,
                    s(row, "id"),
                    "payload_json",
                    s(&item, "payload_json"),
                );
                let time = db::or(&data["completedAt"], &item["updated_at"]);
                let mut event = if s(&item, "type") == "error" {
                    Event::new(
                        "system",
                        format!("[runtime.error] {}", s(&data["failure"], "message")),
                        parse_ts(&time),
                    )
                } else {
                    let mut event = Event::new("tool", "", parse_ts(&time));
                    event.name = db::or(&data["toolName"], &data["title"])
                        .as_str()
                        .map(str::to_owned);
                    event.input = Some(if data["input"].is_null() {
                        data["title"].clone()
                    } else {
                        data["input"].clone()
                    });
                    event
                };
                event.error = s(&item, "type") == "error";
                events.push((time.as_str().unwrap_or("").into(), event));
            }
            Ok(events)
        })();
        result.inspect_err(|e| db::report(ctx, "t3", &path, e))
    }
    fn query_v1(&self, ctx: &Context, filter: &str, args: &[Value]) -> Result<Vec<Session>> {
        let path = Self::path(ctx);
        if !path.exists() {
            return Ok(vec![]);
        }
        let con = match db::open(ctx, "t3", &path) {
            Ok(c) => c,
            Err(_) => return Ok(vec![]),
        };
        let sql = format!(
            "select t.thread_id, t.title, t.branch, t.worktree_path, t.created_at, t.updated_at, t.latest_user_message_at, t.model_selection_json, t.archived_at, t.deleted_at, p.workspace_root, p.title as project, r.provider_name, r.provider_instance_id, r.resume_cursor_json, r.status from projection_threads t left join projection_projects p on p.project_id=t.project_id left join provider_session_runtime r on r.thread_id=t.thread_id where t.deleted_at is null {filter}"
        );
        let rows = match db::query(&con, &sql, args) {
            Ok(r) => r,
            Err(e) => {
                db::report(ctx, "t3", &path, &e);
                return Ok(vec![]);
            }
        };
        ctx.cover("t3", Some(&path), "sessions", "read", None);
        let settings = ctx.t3_settings();
        Ok(rows.iter().map(|r|{
            let thread=s(r,"thread_id");
            let sel=Self::payload(ctx,&path,thread,"model_selection_json",s(r,"model_selection_json"));
            let inst=db::or(&r["provider_instance_id"],&sel["instanceId"]);
            let driver=db::or(&settings["providerInstances"][inst.as_str().unwrap_or("")]["driver"],&db::or(&r["provider_name"],&inst));
            let driver=driver.as_str().unwrap_or("");let provider=match driver{"claudeAgent"=>"claude",v=>v};
            json!({"harness":"t3","home":ctx.tilde(path.parent().unwrap()),"id":r["thread_id"],"parent":null,"kind":"main","cwd":db::or(&r["worktree_path"],&r["workspace_root"]),"branch":r["branch"],"title":r["title"],"first_prompt":null,"started":r["created_at"],"updated":db::or(&r["latest_user_message_at"],&r["updated_at"]),"model":sel["model"],"path":format!("{}#thread={}",ctx.tilde(&path),s(r,"thread_id")),"provider_instance":inst,"provider":if provider.is_empty(){Value::Null}else{json!(provider)},"provider_id":provider_id(ctx,&path,driver,s(r,"resume_cursor_json"),thread),"status":r["status"],"archived":truth(&r["archived_at"])})
        }).collect())
    }
}
/// A T3 row stays through `--since` when its last user message is in the
/// window, or when it names a provider session: a long unattended run keeps
/// writing its provider transcript after the last prompt, and `core::gather`
/// needs the T3 row to link that provider row. gather's own recheck after
/// `merge_t3` drops the T3 rows that linked to nothing in the window.
fn keep_since(row: &Session, since: DateTime<Utc>) -> bool {
    parse_ts(&row["updated"]).is_some_and(|t| t >= since) || truth(&row["provider_id"])
}
pub fn provider_id(ctx: &Context, path: &Path, driver: &str, cursor: &str, thread: &str) -> Value {
    let cur = T3::payload(ctx, path, thread, "resume_cursor_json", cursor);
    match driver {
        "claudeAgent" => cur["resume"].clone(),
        "codex" => cur["threadId"].clone(),
        _ => [
            "sessionId",
            "sessionID",
            "session_id",
            "conversationId",
            "resume",
            "threadId",
        ]
        .into_iter()
        .map(|k| cur[k].clone())
        .find(|v| truth(v) && v.as_str() != Some(thread))
        .unwrap_or(Value::Null),
    }
}
impl StoreAdapter for T3 {
    fn name(&self) -> &'static str {
        "t3"
    }
    fn display_name(&self) -> &'static str {
        "T3"
    }
    fn liveness(&self) -> bool {
        true
    }
    fn homes(&self, ctx: &Context) -> Vec<PathBuf> {
        let p = Self::path(ctx);
        if p.exists() || Self::path_v2(ctx).exists() {
            vec![p.parent().unwrap().into()]
        } else {
            vec![]
        }
    }
    fn sessions(
        &self,
        ctx: &Context,
        since: Option<DateTime<Utc>>,
        _subagents: bool,
    ) -> Result<Vec<Session>> {
        let mut rows = match Self::open_v2(ctx)? {
            Some(con) => self.merged(ctx, &con, Threads::All)?,
            None => self.query_v1(ctx, "", &[])?,
        };
        if let Some(since) = since {
            rows.retain(|r| keep_since(r, since));
        }
        Ok(rows)
    }
    fn resolve(&self, ctx: &Context, id: &str) -> Result<Vec<Session>> {
        if ctx.memo_stores.get() {
            let mut memo = ctx.t3_resolve.borrow_mut();
            if memo.is_none()
                && let Some(con) = Self::open_v2(ctx)?
            {
                // SQLite's substr treats native ids as text. Keep that coercion
                // when loading the pairs for in-memory prefix matching.
                let native_threads = db::query(
                    &con,
                    "select thread_id, cast(json_extract(payload_json,'$.nativeThreadRef.nativeId') as text) as native from orchestration_v2_projection_provider_threads",
                    &[],
                )?
                .into_iter()
                .filter_map(|row| {
                    Some((s(&row, "thread_id").to_owned(), row["native"].as_str()?.to_owned()))
                })
                .collect();
                *memo = Some(ResolveMemo {
                    native_threads,
                    rows: self.merged(ctx, &con, Threads::All)?,
                });
            }
            if let Some(memo) = memo.as_ref() {
                let ids = memo
                    .native_threads
                    .iter()
                    .filter(|(_, native)| native.starts_with(id))
                    .map(|(thread, _)| thread.as_str())
                    .collect();
                return Ok(memo
                    .rows
                    .iter()
                    .filter(|row| matches_v2(row, id, &ids))
                    .cloned()
                    .collect());
            }
        } else if let Some(con) = Self::open_v2(ctx)? {
            let matches = db::query(
                &con,
                "select distinct thread_id from orchestration_v2_projection_provider_threads where substr(json_extract(payload_json,'$.nativeThreadRef.nativeId'),1,length(?))=?",
                &[json!(id), json!(id)],
            )?;
            let ids: HashSet<_> = matches.iter().map(|r| s(r, "thread_id")).collect();
            let mut rows = self.merged(ctx, &con, Threads::Lookup(id, &ids))?;
            rows.retain(|r| matches_v2(r, id, &ids));
            return Ok(rows);
        }
        let mut rows = self.query_v1(
            ctx,
            "and (t.thread_id like ?1 or substr(t.thread_id,instr(t.thread_id,':')+1) like ?1)",
            &[json!(format!("{id}%"))],
        )?;
        rows.extend(
            self.query_v1(
                ctx,
                "and r.resume_cursor_json like ?",
                &[json!(format!("%{id}%"))],
            )?
            .into_iter()
            .filter(|r| truth(&r["provider_id"]) && s(r, "provider_id").starts_with(id)),
        );
        let mut seen = HashSet::new();
        rows.retain(|r| seen.insert(s(r, "id").to_owned()));
        Ok(rows)
    }
    fn events<'a>(
        &self,
        ctx: &'a Context,
        row: &'a Session,
        _needles: Option<&[String]>,
    ) -> Result<Box<dyn Iterator<Item = Event> + 'a>> {
        if s(row, "path").starts_with(&format!("{}#thread=", ctx.tilde(&Self::path_v2(ctx)))) {
            let mut items = Self::events_v2(ctx, row)?;
            items.sort_by(|a, b| a.0.cmp(&b.0));
            return Ok(Box::new(items.into_iter().map(|(_, e)| e)));
        }
        let path = Self::path(ctx);
        let con = db::open(ctx, "t3", &path)?;
        let result = (|| -> Result<Vec<(String, Event)>> {
            let mut events = Self::message_events(ctx, &con, row, false, MessageScope::Transcript)?;
            let acts = db::query(
                &con,
                "select kind,summary,payload_json,created_at from projection_thread_activities where thread_id=? and kind in ('tool.completed','runtime.error','tool.denied','context-compaction','runtime.warning')",
                &[row["id"].clone()],
            )?;
            for a in acts {
                let kind = s(&a, "kind");
                let ts = parse_ts(&a["created_at"]);
                let mut e = if kind == "tool.completed" {
                    let data = Self::payload(
                        ctx,
                        &path,
                        s(row, "id"),
                        "payload_json",
                        s(&a, "payload_json"),
                    );
                    let mut e = Event::new("tool", "", ts);
                    e.name = db::or(&data["data"]["toolName"], &a["summary"])
                        .as_str()
                        .map(str::to_owned);
                    e.input = Some(if data["data"]["input"].is_null() {
                        a["summary"].clone()
                    } else {
                        data["data"]["input"].clone()
                    });
                    e
                } else {
                    Event::new(
                        "system",
                        format!("[{kind}] {}", one_line(s(&a, "summary"), 200)),
                        ts,
                    )
                };
                e.error = matches!(kind, "runtime.error" | "tool.denied");
                events.push((s(&a, "created_at").into(), e));
            }
            Ok(events)
        })();
        let mut items = match result {
            Ok(v) => v,
            Err(e) => {
                db::report(ctx, "t3", &path, &e);
                return Err(e);
            }
        };
        items.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Box::new(items.into_iter().map(|(_, e)| e)))
    }
    fn children(&self, _ctx: &Context, _row: &Session) -> Result<Vec<Session>> {
        Ok(vec![])
    }
    fn where_info(&self, ctx: &Context) -> Result<Vec<Value>> {
        let path = Self::path(ctx);
        let mut stores = Vec::new();
        let v2 = Self::open_v2(ctx)?;
        if let Some(con) = &v2 {
            let counts = db::query(
                con,
                "select count(*) as n,max(updated_at) as newest from orchestration_v2_projection_threads where deleted_at is null",
                &[],
            )?;
            let r = &counts[0];
            stores.push(json!({"harness":"t3","path":ctx.tilde(&Self::path_v2(ctx)),"sessions":r["n"],"newest":parse_ts(&r["newest"]),"index":"orchestration_v2_projection_threads + orchestration_v2_projection_provider_threads", "notes":"Read v2 threads; v2 thread IDs take precedence over v1."}));
        }
        if !path.exists() {
            return Ok(stores);
        }
        let counts=db::read(ctx, "t3", &path, "select count(*) as n,max(updated_at) as newest from projection_threads where deleted_at is null", &[]).unwrap_or_default();
        let r = counts.first().cloned().unwrap_or(Value::Null);
        let settings = ctx.t3_settings();
        let insts = settings["providerInstances"]
            .as_object()
            .map(|o| {
                o.iter()
                    .map(|(k, v)| {
                        format!(
                            "{k}->{}",
                            if s(&v["config"], "homePath").is_empty() {
                                "default"
                            } else {
                                s(&v["config"], "homePath")
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        // A v1-only home keeps 0.1.0's `where` text.
        let mut notes = if v2.is_some() {
            format!("Read v1 threads whose IDs are absent from v2; provider instances: {insts}")
        } else {
            format!("provider instances: {insts}")
        };
        let stale = [".t3/userdata-v2", ".t3/dev"]
            .iter()
            .map(|p| ctx.home.join(p))
            .filter(|p| p.is_dir())
            .map(|p| ctx.tilde(&p))
            .collect::<Vec<_>>();
        if !stale.is_empty() {
            notes.push_str(&format!(
                "; ignore {} (dead or dev stores)",
                stale.join(", ")
            ));
        }
        stores.push(json!({"harness":"t3","path":ctx.tilde(&path),"sessions":r["n"],"newest":parse_ts(&r["newest"]),"index":"projection_threads + provider_session_runtime.resume_cursor_json","notes":notes}));
        Ok(stores)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_identity_respects_driver_and_skips_thread() {
        let ctx = Context::from_env();
        let path = T3::path(&ctx);
        assert_eq!(
            provider_id(
                &ctx,
                &path,
                "codex",
                r#"{"threadId":"upstream","resume":"other"}"#,
                "local"
            ),
            json!("upstream")
        );
        assert_eq!(
            provider_id(
                &ctx,
                &path,
                "grok",
                r#"{"sessionId":"local","sessionID":"upstream"}"#,
                "local"
            ),
            json!("upstream")
        );
        assert!(provider_id(&ctx, &path, "codex", "[]", "x").is_null());
    }
    #[test]
    fn payload_reports_malformed_json_and_leaves_empty_silent() {
        let ctx = Context::from_env();
        let path = Path::new("statev2.sqlite");
        let parsed = T3::payload(
            &ctx,
            path,
            "thread-ok",
            "payload_json",
            r#"{"branch":"feat"}"#,
        );
        assert_eq!(parsed["branch"], "feat");
        assert!(T3::payload(&ctx, path, "thread-empty", "payload_json", "").is_null());
        assert!(
            ctx.diagnostics.borrow().is_empty(),
            "empty is not malformed"
        );
        assert!(T3::payload(&ctx, path, "thread-bad", "payload_json", "{oops").is_null());
        T3::payload(&ctx, path, "thread-bad", "payload_json", "{oops");
        T3::payload(&ctx, path, "thread-worse", "payload_json", "nope");
        let diagnostics = ctx.diagnostics.borrow();
        assert_eq!(diagnostics.len(), 2, "one report per bad row");
        assert!(
            diagnostics
                .iter()
                .all(|d| d.code == "malformed_record" && d.harness.as_deref() == Some("t3"))
        );
        assert!(diagnostics[0].message.contains("thread-bad"));
        assert!(diagnostics[1].message.contains("thread-worse"));
    }
}

#[cfg(test)]
mod store_tables_tests {
    use super::*;

    #[test]
    fn t3_probe_reports_partial_schema_tables() {
        let cases = [
            ("", (false, false, false, false)),
            (
                "CREATE TABLE projection_projects (workspace_root TEXT)",
                (true, false, false, true),
            ),
            (
                "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT)",
                (false, true, false, true),
            ),
            (
                "CREATE TABLE orchestration_v2_projection_messages (thread_id TEXT)",
                (false, false, true, false),
            ),
            (
                "CREATE TABLE projection_projects (workspace_root TEXT); CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT); CREATE TABLE orchestration_v2_projection_messages (thread_id TEXT)",
                (true, true, true, true),
            ),
        ];
        for (sql, (projects, threads, messages, is_v2)) in cases {
            let con = rusqlite::Connection::open_in_memory().unwrap();
            if !sql.is_empty() {
                con.execute_batch(sql).unwrap();
            }
            let tables = t3_store_tables(&con).unwrap();
            assert_eq!(
                (
                    tables.projects,
                    tables.threads,
                    tables.messages,
                    tables.is_v2()
                ),
                (projects, threads, messages, is_v2),
                "{sql}"
            );
        }
    }
}

#[cfg(test)]
mod database_tests {
    use super::*;
    #[test]
    fn t3_resolves_provider_and_sorts_mixed_events() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = Context::from_env();
        ctx.home = dir.path().into();
        let path = T3::path(&ctx);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path.parent().unwrap().join("settings.json"),
            r#"{"providerInstances":{"custom":{"driver":"claudeAgent"}}}"#,
        )
        .unwrap();
        let con = rusqlite::Connection::open(&path).unwrap();
        con.execute_batch("PRAGMA journal_mode=WAL;
CREATE TABLE projection_threads(thread_id TEXT,title TEXT,branch TEXT,worktree_path TEXT,created_at TEXT,updated_at TEXT,latest_user_message_at TEXT,model_selection_json TEXT,archived_at TEXT,deleted_at TEXT,project_id TEXT);
CREATE TABLE projection_projects(project_id TEXT,workspace_root TEXT,title TEXT);
CREATE TABLE provider_session_runtime(thread_id TEXT,provider_name TEXT,provider_instance_id TEXT,resume_cursor_json TEXT,status TEXT);
CREATE TABLE projection_thread_messages(thread_id TEXT,role TEXT,text TEXT,created_at TEXT);
CREATE TABLE projection_thread_activities(thread_id TEXT,kind TEXT,summary TEXT,payload_json TEXT,created_at TEXT);
INSERT INTO projection_projects VALUES('p','/repo','Project');
INSERT INTO projection_threads VALUES('local','Title',NULL,NULL,'2026-01-01','2026-01-03','2026-01-02','{\"model\":\"m\"}',NULL,NULL,'p');
INSERT INTO provider_session_runtime VALUES('local','custom','custom','{\"resume\":\"remote-session\"}','running');
INSERT INTO projection_thread_messages VALUES('local','assistant','later','2026-01-02');
INSERT INTO projection_thread_activities VALUES('local','runtime.error','failure','{}','2026-01-01');").unwrap();
        let rows = T3.resolve(&ctx, "remote").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["provider"], "claude");
        assert_eq!(rows[0]["cwd"], "/repo");
        assert_eq!(rows[0]["updated"], "2026-01-02");
        let events = T3.events(&ctx, &rows[0], None).unwrap().collect::<Vec<_>>();
        assert_eq!(events.len(), 2);
        assert!(events[0].error);
        assert_eq!(events[1].text, "later");
    }
}

#[cfg(test)]
mod v2_tests {
    use super::*;
    use rusqlite::{Connection, params};

    struct Fixture {
        _dir: tempfile::TempDir,
        ctx: Context,
        con: Connection,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut ctx = Context::from_env();
            ctx.home = dir.path().into();
            let path = T3::path_v2(&ctx);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let con = Connection::open(path).unwrap();
            con.execute_batch("PRAGMA journal_mode=WAL;
CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT,project_id TEXT,title TEXT,active_provider_thread_id TEXT,created_at TEXT,updated_at TEXT,archived_at TEXT,deleted_at TEXT,payload_json TEXT,provider_instance_id TEXT);
CREATE TABLE projection_projects(project_id TEXT,workspace_root TEXT);
CREATE TABLE orchestration_v2_projection_provider_threads(provider_thread_id TEXT,thread_id TEXT,updated_at TEXT,payload_json TEXT,driver TEXT);
CREATE TABLE orchestration_v2_projection_runs(thread_id TEXT,ordinal INTEGER,status TEXT);
CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT,role TEXT,created_at TEXT,payload_json TEXT);
CREATE TABLE orchestration_v2_projection_turn_items(thread_id TEXT,type TEXT,status TEXT,updated_at TEXT,payload_json TEXT);
INSERT INTO projection_projects VALUES('project','/repo');").unwrap();
            Self {
                _dir: dir,
                ctx,
                con,
            }
        }
        fn thread(&self, id: &str) {
            self.con.execute("INSERT INTO orchestration_v2_projection_threads VALUES(?,'project','V2 title',NULL,'2026-01-01T00:00:00Z','2026-01-05T00:00:00Z',NULL,NULL,'{}',NULL)", [id]).unwrap();
        }
        fn provider(&self, id: &str, thread: &str, native: &str, driver: &str, updated: &str) {
            self.con
                .execute(
                    "INSERT INTO orchestration_v2_projection_provider_threads VALUES(?,?,?,?,?)",
                    params![
                        id,
                        thread,
                        updated,
                        json!({"nativeThreadRef":{"driver":driver,"nativeId":native}}).to_string(),
                        driver
                    ],
                )
                .unwrap();
        }
        fn message(&self, thread: &str, role: &str, text: &str, time: &str) {
            self.con
                .execute(
                    "INSERT INTO orchestration_v2_projection_messages VALUES(?,?,?,?)",
                    params![thread, role, time, json!({"text":text}).to_string()],
                )
                .unwrap();
        }
        fn item(&self, thread: &str, kind: &str, status: &str, time: &str, payload: Value) {
            self.con
                .execute(
                    "INSERT INTO orchestration_v2_projection_turn_items VALUES(?,?,?,?,?)",
                    params![thread, kind, status, time, payload.to_string()],
                )
                .unwrap();
        }
        fn v1(&self) -> Connection {
            let con = Connection::open(T3::path(&self.ctx)).unwrap();
            con.execute_batch("PRAGMA journal_mode=WAL;
CREATE TABLE projection_threads(thread_id TEXT,title TEXT,branch TEXT,worktree_path TEXT,created_at TEXT,updated_at TEXT,latest_user_message_at TEXT,model_selection_json TEXT,archived_at TEXT,deleted_at TEXT,project_id TEXT);
CREATE TABLE projection_projects(project_id TEXT,workspace_root TEXT,title TEXT);
CREATE TABLE provider_session_runtime(thread_id TEXT,provider_name TEXT,provider_instance_id TEXT,resume_cursor_json TEXT,status TEXT);
INSERT INTO projection_projects VALUES('project','/old','Old');
INSERT INTO projection_threads VALUES('legacy','V1 title',NULL,NULL,'2026-01-01','2026-01-05',NULL,'{}',NULL,NULL,'project');
INSERT INTO projection_threads VALUES('shadow','V1 shadow',NULL,NULL,'2026-01-01','2026-01-05',NULL,'{}',NULL,NULL,'project');").unwrap();
            con
        }
    }

    #[test]
    fn resolve_store_memo_is_opt_in_and_context_local() {
        let f = Fixture::new();
        let mut live = Context::from_env();
        live.home = f.ctx.home.clone();
        f.thread("first-thread");
        f.provider("old", "first-thread", "remote-old", "codex", "2026-01-02");
        f.provider(
            "current",
            "first-thread",
            "remote-current",
            "codex",
            "2026-01-03",
        );
        f.ctx.memo_stores.set(true);
        for ctx in [&live, &f.ctx] {
            let rows = T3.resolve(ctx, "remote-ol").unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["provider_id"], "remote-current");
            assert!(T3.resolve(ctx, "Remote-ol").unwrap().is_empty());
        }

        f.thread("second-thread");
        f.provider(
            "added",
            "first-thread",
            "remote-added",
            "codex",
            "2026-01-01",
        );
        for id in ["second-thread", "remote-added"] {
            assert!(T3.resolve(&f.ctx, id).unwrap().is_empty(), "{id}");
            assert_eq!(T3.resolve(&live, id).unwrap().len(), 1, "{id}");
        }
        let mut fresh = Context::from_env();
        fresh.home = f.ctx.home.clone();
        fresh.memo_stores.set(true);
        for id in ["second-thread", "remote-added"] {
            assert_eq!(T3.resolve(&fresh, id).unwrap().len(), 1, "{id}");
        }
    }

    #[test]
    fn v2_fields_active_provider_and_newest_native_fallback() {
        let f = Fixture::new();
        f.thread("active");
        f.thread("fallback");
        f.thread("none");
        f.con.execute("UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='selected', archived_at='', provider_instance_id='column-instance',payload_json=? WHERE thread_id='active'", [json!({"branch":"feat/test","worktreePath":"/worktree","modelSelection":{"model":"model","instanceId":"payload-instance"}}).to_string()]).unwrap();
        f.con.execute("UPDATE orchestration_v2_projection_threads SET payload_json=? WHERE thread_id='fallback'", [json!({"modelSelection":{"instanceId":"payload-instance"}}).to_string()]).unwrap();
        f.provider(
            "selected",
            "active",
            "claude-native",
            "claudeAgent",
            "2026-01-02",
        );
        f.provider("newer", "active", "codex-native", "codex", "2026-01-04");
        f.provider(
            "older",
            "fallback",
            "old-native",
            "claudeAgent",
            "2026-01-02",
        );
        f.provider("latest", "fallback", "new-native", "codex", "2026-01-03");
        f.provider("empty", "fallback", "", "codex", "2026-01-04");
        f.message("active", "user", "first", "2026-01-02T00:00:00Z");
        f.message("active", "user", "newest", "2026-01-03T00:00:00Z");
        f.message("active", "assistant", "later", "2026-01-04T00:00:00Z");
        let rows = T3.sessions(&f.ctx, None, false).unwrap();
        let row = rows.iter().find(|r| r["id"] == "active").unwrap();
        // Built with the platform's separator: Windows prints `~\.t3\userdata`.
        let userdata = f.ctx.home.join(".t3").join("userdata");
        let home = f.ctx.tilde(&userdata);
        let path = format!(
            "{}#thread=active",
            f.ctx.tilde(&userdata.join("statev2.sqlite"))
        );
        assert_eq!(
            *row,
            json!({"harness":"t3","home":home,"id":"active","parent":null,"kind":"main","cwd":"/worktree","branch":"feat/test","title":"V2 title","first_prompt":null,"started":"2026-01-01T00:00:00Z","updated":"2026-01-03T00:00:00Z","model":"model","path":path,"provider_instance":"column-instance","provider":"claude","provider_id":"claude-native","status":null,"archived":true})
        );
        let fallback = rows.iter().find(|r| r["id"] == "fallback").unwrap();
        assert_eq!(fallback["cwd"], "/repo");
        assert_eq!(fallback["provider_instance"], "payload-instance");
        assert_eq!(fallback["provider"], "codex");
        assert_eq!(fallback["provider_id"], "new-native");
        assert_eq!(fallback["updated"], "2026-01-05T00:00:00Z");
        let none = rows.iter().find(|r| r["id"] == "none").unwrap();
        assert!(none["provider_id"].is_null());
        assert!(none["provider"].is_null());
        assert_eq!(
            T3.homes(&f.ctx),
            vec![T3::path_v2(&f.ctx).parent().unwrap().to_path_buf()]
        );
    }

    #[test]
    fn v2_merges_v1_shadows_duplicate_and_skips_deleted() {
        let f = Fixture::new();
        let _v1 = f.v1();
        f.thread("shadow");
        f.thread("deleted");
        f.con.execute("UPDATE orchestration_v2_projection_threads SET deleted_at='2026-01-06' WHERE thread_id='deleted'", []).unwrap();
        let rows = T3.sessions(&f.ctx, None, false).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter().find(|r| r["id"] == "shadow").unwrap()["title"],
            "V2 title"
        );
        assert_eq!(
            rows.iter().find(|r| r["id"] == "legacy").unwrap()["title"],
            "V1 title"
        );
        f.con.execute("UPDATE orchestration_v2_projection_threads SET deleted_at='2026-01-06' WHERE thread_id='shadow'", []).unwrap();
        assert_eq!(T3.sessions(&f.ctx, None, false).unwrap().len(), 1);
        let stores = T3.where_info(&f.ctx).unwrap();
        assert_eq!(stores.len(), 2);
        let v2 = f.ctx.tilde(
            &f.ctx
                .home
                .join(".t3")
                .join("userdata")
                .join("statev2.sqlite"),
        );
        assert_eq!(stores[0]["path"], json!(v2));
        assert_eq!(stores[0]["sessions"], 0);
        assert_eq!(stores[1]["sessions"], 2);
    }

    #[test]
    fn v2_status_active_runs_and_last_ordinal() {
        let f = Fixture::new();
        for status in [
            "preparing",
            "starting",
            "running",
            "waiting",
            "queued",
            "completed",
            "interrupted",
            "failed",
            "cancelled",
            "rolled_back",
        ] {
            f.thread(status);
            f.con
                .execute(
                    "INSERT INTO orchestration_v2_projection_runs VALUES(?,1,?)",
                    params![status, status],
                )
                .unwrap();
            f.con
                .execute(
                    "INSERT INTO orchestration_v2_projection_runs VALUES(?,2,'completed')",
                    [status],
                )
                .unwrap();
        }
        f.thread("last");
        f.con.execute_batch("INSERT INTO orchestration_v2_projection_runs VALUES('last',9,'failed'); INSERT INTO orchestration_v2_projection_runs VALUES('last',3,'completed');").unwrap();
        f.thread("no-run");
        let rows = T3.sessions(&f.ctx, None, false).unwrap();
        for row in &rows {
            let expected = match s(row, "id") {
                "preparing" | "starting" | "running" | "waiting" => json!("running"),
                "last" => json!("failed"),
                "no-run" => Value::Null,
                _ => json!("completed"),
            };
            assert_eq!(row["status"], expected);
        }
        assert_eq!(T3.running(&f.ctx).unwrap().len(), 4);
        for status in [
            "queued",
            "completed",
            "interrupted",
            "failed",
            "cancelled",
            "rolled_back",
        ] {
            f.con
                .execute(
                    "DELETE FROM orchestration_v2_projection_runs WHERE thread_id=? AND ordinal=2",
                    [status],
                )
                .unwrap();
            assert_eq!(T3.resolve(&f.ctx, status).unwrap()[0]["status"], status);
        }
    }

    #[test]
    fn v2_since_uses_latest_user_message_and_filters_after_shadowing() {
        let f = Fixture::new();
        let _v1 = f.v1();
        f.thread("shadow");
        f.message("shadow", "user", "old prompt", "2026-01-02T00:00:00Z");
        f.thread("new");
        let since = parse_ts(&json!("2026-01-03T00:00:00Z")).unwrap();
        let rows = T3.sessions(&f.ctx, Some(since), false).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r["id"] != "shadow"));
        let since = parse_ts(&json!("2026-01-05T00:00:00Z")).unwrap();
        assert_eq!(T3.sessions(&f.ctx, Some(since), false).unwrap().len(), 2);
    }

    #[test]
    fn v2_lookup_matches_full_listing_across_aliases_and_store_versions() {
        let f = Fixture::new();
        let v1 = f.v1();
        v1.execute(
            "insert into provider_session_runtime values ('shadow','codex','local','{\"threadId\":\"only-in-v1\"}','idle')",
            [],
        )
        .unwrap();
        for name in [
            "mcp:zeta",
            "zeta",
            "thread:zeta-1",
            "M:ö_%",
            "4:zeta",
            "shadow",
        ] {
            f.thread(name);
        }
        f.con.execute(
            "update orchestration_v2_projection_threads set deleted_at='2026-01-01' where thread_id='shadow'",
            [],
        ).unwrap();
        f.provider("past", "mcp:zeta", "prior-1", "codex", "2026-01-01");
        f.provider("live", "mcp:zeta", "current", "codex", "2026-01-02");
        f.provider("other", "4:zeta", "zeta", "codex", "2026-01-02");
        f.message("mcp:zeta", "user", "test", "2026-01-06");
        f.message("mcp:zeta", "assistant", "answer", "2026-01-07");
        f.con.execute_batch(
            "create unique index by_id on orchestration_v2_projection_threads(thread_id);
             create index by_message on orchestration_v2_projection_messages(thread_id,created_at);",
        ).unwrap();
        let mut reference = Context::from_env();
        reference.home = f.ctx.home.clone();
        reference.memo_stores.set(true);
        for id in [
            "missing",
            "legacy",
            "only-in-v1",
            "shadow",
            "prior",
            "current",
            "M:",
            "ö_%",
            "ZETA",
            "zeta",
            "mcp:z",
            "thread:",
            "%",
            "",
        ] {
            assert_eq!(
                T3.resolve(&f.ctx, id).unwrap(),
                T3.resolve(&reference, id).unwrap(),
                "{id:?}"
            );
        }
        assert_eq!(
            T3.resolve(&f.ctx, "prior").unwrap()[0]["updated"],
            "2026-01-06"
        );
        assert!(T3.resolve(&f.ctx, "only-in-v1").unwrap().is_empty());
    }

    #[test]
    fn v2_lookup_works_without_a_rowid() {
        let f = Fixture::new();
        f.con.execute_batch(
            "alter table orchestration_v2_projection_threads rename to previous_threads;
             create table orchestration_v2_projection_threads(
                thread_id text primary key, project_id text, title text, active_provider_thread_id text,
                created_at text, updated_at text, archived_at text, deleted_at text,
                payload_json text, provider_instance_id text) without rowid;",
        ).unwrap();
        f.thread("match:b");
        f.thread("match:a");
        assert_eq!(T3.resolve(&f.ctx, "match:b").unwrap()[0]["id"], "match:b");
        assert_eq!(
            T3.resolve(&f.ctx, "match:").unwrap(),
            T3.sessions(&f.ctx, None, false).unwrap()
        );
        f.thread("unrelated");
        let expected: Vec<_> = T3
            .sessions(&f.ctx, None, false)
            .unwrap()
            .into_iter()
            .filter(|row| s(row, "id").starts_with("match:"))
            .collect();
        assert_eq!(T3.resolve(&f.ctx, "match:").unwrap(), expected);
    }

    #[test]
    fn v2_lookup_uses_a_message_index_for_each_match() {
        let f = Fixture::new();
        f.con.execute_batch(
            "create unique index by_id on orchestration_v2_projection_threads(thread_id);
             alter table orchestration_v2_projection_messages add column message_id text;
             create index by_message on orchestration_v2_projection_messages(thread_id,created_at,message_id);",
        ).unwrap();
        let sql = T3::sessions_sql(&Threads::Lookup("one", &HashSet::new()), 1);
        let plan = db::query(
            &f.con,
            &format!("explain query plan {sql}"),
            &[json!(["one"])],
        )
        .unwrap();
        let steps: Vec<_> = plan.iter().map(|r| s(r, "detail")).collect();
        assert!(
            steps
                .iter()
                .any(|s| s.starts_with("SEARCH m USING INDEX by_message (thread_id=?)")),
            "{steps:?}"
        );
        assert!(
            !steps
                .iter()
                .any(|s| s.starts_with("SCAN m ") || *s == "SCAN m"),
            "{steps:?}"
        );
    }

    #[test]
    fn v2_lookup_reports_only_the_thread_payloads_it_reads() {
        let f = Fixture::new();
        f.thread("intact");
        f.thread("damaged");
        f.con.execute("update orchestration_v2_projection_threads set payload_json='{' where thread_id='damaged'", []).unwrap();
        assert!(T3.resolve(&f.ctx, "missing").unwrap().is_empty());
        assert!(
            f.ctx
                .coverage
                .borrow()
                .iter()
                .any(|c| c.harness == "t3" && c.capability == "sessions" && c.status == "read")
        );
        assert_eq!(T3.resolve(&f.ctx, "intact").unwrap().len(), 1);
        assert!(f.ctx.diagnostics.borrow().is_empty());
        assert_eq!(T3.resolve(&f.ctx, "damaged").unwrap().len(), 1);
        assert_eq!(f.ctx.diagnostics.borrow()[0].code, "malformed_record");
    }

    #[test]
    fn v2_resolve_thread_and_historical_native_prefix_deduplicates() {
        let f = Fixture::new();
        f.thread("thread-123");
        f.con
            .execute(
                "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='active'",
                [],
            )
            .unwrap();
        f.provider("active", "thread-123", "current", "codex", "2026-01-05");
        f.provider(
            "old",
            "thread-123",
            "historical-native",
            "claudeAgent",
            "2026-01-02",
        );
        f.provider(
            "old-copy",
            "thread-123",
            "historical-native-copy",
            "claudeAgent",
            "2026-01-03",
        );
        assert_eq!(T3.resolve(&f.ctx, "thread-").unwrap().len(), 1);
        let rows = T3.resolve(&f.ctx, "historical").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "thread-123");
        assert_eq!(rows[0]["provider_id"], "current");
        assert!(T3.resolve(&f.ctx, "native").unwrap().is_empty());
        f.thread("mcp:301cb290-5744");
        let rows = T3.resolve(&f.ctx, "301cb290").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "mcp:301cb290-5744");
    }

    #[test]
    fn v2_events_messages_tools_errors_in_time_order() {
        let f = Fixture::new();
        f.thread("events");
        f.message("events", "assistant", "answer", "2026-01-04T00:00:00Z");
        f.message("events", "user", "prompt", "2026-01-01T00:00:00Z");
        f.message("events", "system", "ignored", "2026-01-01T00:00:00Z");
        f.item("events","dynamic_tool","completed","2026-01-09T00:00:00Z",json!({"toolName":"exec","title":"Command","input":{"cmd":"ls"},"completedAt":"2026-01-02T00:00:00Z"}));
        f.item(
            "events",
            "error",
            "failed",
            "2026-01-03T00:00:00Z",
            json!({"failure":{"message":"broken"}}),
        );
        f.item(
            "events",
            "command_execution",
            "failed",
            "2026-01-05T00:00:00Z",
            json!({"title":"Failed command"}),
        );
        for kind in ["file_change", "file_search", "web_search"] {
            f.item(
                "events",
                kind,
                "completed",
                "2026-01-06T00:00:00Z",
                json!({"title":kind}),
            );
        }
        f.item(
            "events",
            "dynamic_tool",
            "running",
            "2026-01-07T00:00:00Z",
            json!({"title":"ignored"}),
        );
        let row = T3.resolve(&f.ctx, "events").unwrap().remove(0);
        let events = T3.events(&f.ctx, &row, None).unwrap().collect::<Vec<_>>();
        assert_eq!(events.len(), 8);
        assert_eq!(events[0].role, "prompt");
        assert_eq!(events[0].text, "prompt");
        assert_eq!(events[1].name.as_deref(), Some("exec"));
        assert_eq!(events[1].input, Some(json!({"cmd":"ls"})));
        assert_eq!(events[1].ts, parse_ts(&json!("2026-01-02T00:00:00Z")));
        assert_eq!(events[2].role, "system");
        assert_eq!(events[2].text, "[runtime.error] broken");
        assert!(events[2].error);
        assert_eq!(events[3].role, "assistant");
        assert_eq!(events[3].text, "answer");
        assert_eq!(events[4].name.as_deref(), Some("Failed command"));
        assert_eq!(events[4].input, Some(json!("Failed command")));
        assert!(events.windows(2).all(|w| w[0].ts <= w[1].ts));
    }

    #[test]
    fn v2_file_without_thread_table_keeps_v1_behavior() {
        let f = Fixture::new();
        let _v1 = f.v1();
        f.con
            .execute("DROP TABLE orchestration_v2_projection_threads", [])
            .unwrap();
        let rows = T3.sessions(&f.ctx, None, false).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|r| s(r, "path").contains("state.sqlite#thread="))
        );
        assert_eq!(T3.where_info(&f.ctx).unwrap().len(), 1);
    }
}
