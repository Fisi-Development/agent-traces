use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Legacy records retain absent versus null adapter fields; v1 uses an explicit projection.
pub type Session = Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Event {
    #[serde(skip)]
    pub user_turn: Option<(String, bool)>,
    pub role: String,
    pub text: String,
    pub ts: Option<DateTime<Utc>>,
    pub name: Option<String>,
    pub input: Option<Value>,
    pub id: Option<String>,
    pub error: bool,
    pub phase: Option<String>,
    pub tool_use_id: Option<String>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<Value>,
    #[serde(skip)]
    pub exit_code: Option<i64>,
    #[serde(skip)]
    pub incomplete: bool,
    #[serde(skip)]
    pub completed: bool,
    #[serde(skip)]
    pub duration_ms: Option<i64>,
    #[serde(skip)]
    pub blob_omitted: bool,
    #[serde(skip)]
    pub native_id: Option<String>,
    #[serde(skip)]
    pub files: Vec<(String, String)>,
    #[serde(skip)]
    pub skills: Vec<(String, Option<String>)>,
    #[serde(skip)]
    pub input_tokens: u64,
    #[serde(skip)]
    pub output_tokens: u64,
}
impl Event {
    pub fn new(role: &str, text: impl Into<String>, ts: Option<DateTime<Utc>>) -> Self {
        Self {
            role: role.into(),
            text: text.into(),
            ts,
            ..Self::default()
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub severity: String,
    pub harness: Option<String>,
    pub store_id: Option<String>,
    pub message: String,
    pub retryable: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Coverage {
    pub harness: String,
    pub store_id: Option<String>,
    pub capability: String,
    pub status: String,
    pub reason: Option<String>,
}
