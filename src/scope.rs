use crate::{context::Context, util::s};
use anyhow::{Context as _, Result, ensure};
use regex::{RegexSet, RegexSetBuilder};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema: u32,
    #[serde(default = "unknown")]
    default: String,
    #[serde(default)]
    rule: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    scope: String,
    #[serde(default, rename = "name")]
    _name: String,
    #[serde(default)]
    repo: Vec<String>,
    #[serde(default)]
    path: Vec<String>,
    #[serde(default)]
    branch: Vec<String>,
}

fn unknown() -> String {
    "unknown".into()
}

pub(crate) fn valid(scope: &str) -> bool {
    matches!(scope, "personal" | "company" | "fleet" | "unknown")
}

pub(crate) struct ScopeConfig {
    rules: Vec<(String, [RegexSet; 3])>,
    default: String,
    pub(crate) explicit: bool,
}

impl ScopeConfig {
    pub(crate) fn load(ctx: &Context, path: Option<&Path>) -> Result<Self> {
        let path = path
            .map(|path| ctx.expand(&path.to_string_lossy()))
            .or_else(|| {
                std::env::var_os("AGENT_TRACES_SCOPE_CONFIG")
                    .filter(|path| !path.is_empty())
                    .map(|path| ctx.expand(&path.to_string_lossy()))
            });
        let Some(path) = path else {
            return Ok(Self {
                rules: Vec::new(),
                default: unknown(),
                explicit: false,
            });
        };
        let raw = std::fs::read_to_string(&path).context("read scope configuration")?;
        let config: Config = toml::from_str(&raw).context("parse scope configuration")?;
        ensure!(config.schema == 1, "unsupported scope configuration schema");
        ensure!(
            valid(&config.default),
            "invalid scope configuration default"
        );
        let mut rules = Vec::new();
        for rule in config.rule {
            ensure!(valid(&rule.scope), "invalid scope in configuration");
            let compile = |patterns| {
                RegexSetBuilder::new(patterns)
                    .case_insensitive(true)
                    .build()
                    .context("invalid scope expression")
            };
            let fields = [
                compile(rule.repo)?,
                compile(rule.path)?,
                compile(rule.branch)?,
            ];
            rules.push((rule.scope, fields));
        }
        Ok(Self {
            rules,
            default: config.default,
            explicit: true,
        })
    }

    pub(crate) fn classify(&self, row: &Value) -> &str {
        let cwd = s(row, "cwd").replace('\\', "/");
        let fields = [s(row, "repo"), cwd.as_str(), s(row, "branch")];
        self.rules
            .iter()
            .find(|(_, patterns)| {
                fields
                    .iter()
                    .zip(patterns)
                    .any(|(field, pattern)| !field.is_empty() && pattern.is_match(field))
            })
            .map_or(&self.default, |(scope, _)| scope)
    }
}
