use crate::{
    context::Context,
    model::{Event, Session},
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;
pub trait StoreAdapter {
    fn name(&self) -> &'static str;
    /// The name as prose reads it (`OpenCode`), for help and messages.
    fn display_name(&self) -> &'static str {
        self.name()
    }
    /// Whether `platform::live` can tell that a session of this harness is
    /// running. Claude has pid records and T3 has provider runtime rows; every
    /// other adapter is reported as unsupported there.
    fn liveness(&self) -> bool {
        false
    }
    fn homes(&self, ctx: &Context) -> Vec<std::path::PathBuf>;
    fn sessions(
        &self,
        ctx: &Context,
        since: Option<DateTime<Utc>>,
        subagents: bool,
    ) -> Result<Vec<Session>>;
    fn resolve(&self, ctx: &Context, ident: &str) -> Result<Vec<Session>>;
    fn events<'a>(
        &self,
        ctx: &'a Context,
        row: &'a Session,
        needles: Option<&[String]>,
    ) -> Result<Box<dyn Iterator<Item = Event> + 'a>>;
    fn prompt_events(&self, ctx: &Context, row: &Session) -> Result<Vec<Event>> {
        Ok(self.events(ctx, row, None)?.collect())
    }
    fn children(&self, ctx: &Context, row: &Session) -> Result<Vec<Session>> {
        let id = crate::util::s(row, "id");
        Ok(self
            .sessions(ctx, None, true)?
            .into_iter()
            .filter(|r| crate::util::s(r, "parent") == id)
            .collect())
    }
    fn where_info(&self, ctx: &Context) -> Result<Vec<Value>>;
}

pub(crate) fn parser_revision(harness: &str, expanded_antigravity: bool) -> &'static str {
    match harness {
        "claude" => claude::PARSER_REVISION,
        "antigravity" if expanded_antigravity => "expanded:",
        _ => "",
    }
}
// The parent adds module declarations and registry after parallel adapters land.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod grok;
pub mod hermes;
pub mod opencode;
pub mod t3;

pub mod t3_query;
