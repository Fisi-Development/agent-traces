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

const MAX_PATTERN_LEN: usize = 256;
const MAX_GROUP_DEPTH: usize = 16;
const MAX_REPEAT_BOUND: u32 = 32;
const MAX_REPEAT_DIGITS: usize = 2;
const MAX_REPEAT_PRODUCT: u64 = 100;
const MAX_PATTERN_EXPANDED: u64 = 1000;
const MAX_FIELD_EXPANDED: u64 = 2000;

fn is_allowed_literal_escape(ch: u8) -> bool {
    matches!(
        ch,
        b'^' | b'$'
            | b'.'
            | b'\\'
            | b'|'
            | b'?'
            | b'*'
            | b'+'
            | b'('
            | b')'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'/'
            | b'-'
            | b'f'
            | b'n'
            | b'r'
            | b't'
            | b'v'
    )
}

fn is_valid_group_name(name: &[u8]) -> bool {
    let Some((&first, rest)) = name.split_first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && rest.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn validate_shared_pattern(pattern: &str) -> Result<u64> {
    ensure!(
        pattern.is_ascii(),
        "scope pattern must be ASCII for cross-runtime parity"
    );
    ensure!(
        pattern.len() <= MAX_PATTERN_LEN,
        "scope pattern exceeds maximum length"
    );
    let bytes = pattern.as_bytes();
    let mut i = 0;
    let mut in_class = false;
    let mut class_start = 0;
    let mut can_quantify = false;
    let mut group_depth: usize = 0;
    let mut repeat_product: u64 = 1;
    let mut group_names = std::collections::HashSet::new();
    while i < bytes.len() {
        let ch = bytes[i];
        if ch == b'\\' {
            let Some(&following) = bytes.get(i + 1) else {
                anyhow::bail!("scope pattern ends with trailing backslash");
            };
            if following == b'x' {
                let hex = bytes
                    .get(i + 2..i + 4)
                    .and_then(|s| std::str::from_utf8(s).ok())
                    .and_then(|s| u8::from_str_radix(s, 16).ok());
                let Some(val) = hex else {
                    anyhow::bail!("scope pattern uses invalid \\x escape");
                };
                ensure!(val < 0x80, "scope pattern uses non-ASCII hex escape");
                i += 4;
                if !in_class {
                    can_quantify = true;
                }
                continue;
            }
            ensure!(
                is_allowed_literal_escape(following),
                "scope pattern uses unsupported escape \\{}",
                following as char
            );
            i += 2;
            if !in_class {
                can_quantify = true;
            }
            continue;
        }
        if in_class {
            let is_leading =
                i == class_start || (i == class_start + 1 && bytes.get(class_start) == Some(&b'^'));
            if ch == b'[' {
                anyhow::bail!("scope pattern uses unescaped [ inside character class");
            }
            if matches!(bytes.get(i..i + 2), Some(b"&&") | Some(b"--") | Some(b"~~")) {
                anyhow::bail!("scope pattern uses unsupported character-class set operator");
            }
            if ch == b']' && !is_leading {
                in_class = false;
                can_quantify = true;
            }
            i += 1;
            continue;
        }
        if ch == b'[' {
            in_class = true;
            class_start = i + 1;
            can_quantify = false;
            i += 1;
            continue;
        }
        if ch == b'{' {
            ensure!(
                can_quantify,
                "scope pattern uses invalid or stacked quantifier"
            );
            let mut j = i + 1;
            let min_start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            ensure!(
                j > min_start,
                "scope pattern uses divergent counted repetition syntax"
            );
            ensure!(
                j - min_start <= MAX_REPEAT_DIGITS,
                "scope pattern repeat bound exceeds digit limit"
            );
            let min_val: u32 = std::str::from_utf8(&bytes[min_start..j])
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|&v| v <= MAX_REPEAT_BOUND)
                .ok_or_else(|| anyhow::anyhow!("scope pattern repeat bound exceeds limit"))?;
            let mut factor = min_val.max(1) as u64;
            if bytes.get(j) == Some(&b',') {
                j += 1;
                let max_start = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > max_start {
                    ensure!(
                        j - max_start <= MAX_REPEAT_DIGITS,
                        "scope pattern repeat bound exceeds digit limit"
                    );
                    let max_val: u32 = std::str::from_utf8(&bytes[max_start..j])
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .filter(|&v| v <= MAX_REPEAT_BOUND)
                        .ok_or_else(|| {
                            anyhow::anyhow!("scope pattern repeat bound exceeds limit")
                        })?;
                    ensure!(min_val <= max_val, "scope pattern repeat range is inverted");
                    factor = max_val.max(1) as u64;
                }
            }
            repeat_product = repeat_product.saturating_mul(factor);
            ensure!(
                repeat_product <= MAX_REPEAT_PRODUCT,
                "scope pattern repeat complexity exceeds shared limit"
            );
            ensure!(
                bytes.get(j) == Some(&b'}'),
                "scope pattern uses divergent counted repetition syntax"
            );
            i = j + 1;
            if bytes.get(i) == Some(&b'?') {
                i += 1;
            }
            can_quantify = false;
            continue;
        }
        if matches!(ch, b'*' | b'+' | b'?') {
            ensure!(
                can_quantify,
                "scope pattern uses invalid or stacked quantifier"
            );
            i += 1;
            if bytes.get(i) == Some(&b'?') {
                i += 1;
            }
            can_quantify = false;
            continue;
        }
        if ch == b'(' && bytes.get(i + 1) == Some(&b'?') {
            if matches!(bytes.get(i + 2), Some(b'=') | Some(b'!') | Some(b'<')) {
                anyhow::bail!("scope pattern uses unsupported lookaround or named capture");
            }
            if bytes.get(i + 2) == Some(&b'P') {
                if bytes.get(i + 3) == Some(&b'<') {
                    let name_start = i + 4;
                    let Some(rel_close) = bytes[name_start..].iter().position(|&b| b == b'>')
                    else {
                        anyhow::bail!("scope pattern has unclosed named capture");
                    };
                    let name = &bytes[name_start..name_start + rel_close];
                    ensure!(
                        is_valid_group_name(name),
                        "scope pattern uses invalid capture group name"
                    );
                    ensure!(
                        group_names.insert(name.to_vec()),
                        "scope pattern uses duplicate capture group name"
                    );
                    group_depth += 1;
                    ensure!(
                        group_depth <= MAX_GROUP_DEPTH,
                        "scope pattern group nesting exceeds shared limit"
                    );
                    i = name_start + rel_close + 1;
                    can_quantify = false;
                    continue;
                }
                anyhow::bail!("scope pattern uses unsupported (?P...) group");
            }
            if matches!(bytes.get(i + 2), Some(b'>') | Some(b'(') | Some(b'#')) {
                anyhow::bail!("scope pattern uses unsupported group");
            }
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'-') {
                j += 1;
            }
            if j > i + 2 && matches!(bytes.get(j), Some(b':') | Some(b')')) {
                let flags = &bytes[i + 2..j];
                let is_scoped = bytes.get(j) == Some(&b':');
                if !is_scoped && (i != 0 || flags.contains(&b'-')) {
                    anyhow::bail!("scope pattern uses unscoped inline flag");
                }
                if flags.ends_with(b"-") {
                    anyhow::bail!("scope pattern uses empty negated inline flag");
                }
                let mut seen = 0u8;
                for &flag in flags {
                    let bit = match flag {
                        b'i' => 1,
                        b'm' => 2,
                        b's' => 4,
                        b'-' => 8,
                        _ => anyhow::bail!("scope pattern uses unsupported inline flag"),
                    };
                    ensure!(seen & bit == 0, "scope pattern uses duplicate inline flag");
                    seen |= bit;
                }
                if is_scoped {
                    group_depth += 1;
                    ensure!(
                        group_depth <= MAX_GROUP_DEPTH,
                        "scope pattern group nesting exceeds shared limit"
                    );
                }
                i = j + 1;
                can_quantify = false;
                continue;
            }
            ensure!(
                bytes.get(i + 2) == Some(&b':'),
                "scope pattern uses unsupported group"
            );
            group_depth += 1;
            ensure!(
                group_depth <= MAX_GROUP_DEPTH,
                "scope pattern group nesting exceeds shared limit"
            );
            i += 3;
            can_quantify = false;
            continue;
        }
        if ch == b'(' {
            group_depth += 1;
            ensure!(
                group_depth <= MAX_GROUP_DEPTH,
                "scope pattern group nesting exceeds shared limit"
            );
            can_quantify = false;
            i += 1;
            continue;
        }
        if ch == b')' {
            ensure!(group_depth > 0, "scope pattern has unmatched ')'");
            group_depth -= 1;
            can_quantify = true;
            i += 1;
            continue;
        }
        if matches!(ch, b'^' | b'$' | b'|') {
            can_quantify = false;
            i += 1;
            continue;
        }
        can_quantify = true;
        i += 1;
    }
    ensure!(group_depth == 0, "scope pattern has unclosed group");
    let expanded = (pattern.len() as u64).saturating_mul(repeat_product).max(1);
    ensure!(
        expanded <= MAX_PATTERN_EXPANDED,
        "scope pattern expanded complexity exceeds shared limit"
    );
    Ok(expanded)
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
        Self::from_toml(&raw)
    }

    fn from_toml(raw: &str) -> Result<Self> {
        let config: Config = toml::from_str(raw).context("parse scope configuration")?;
        ensure!(config.schema == 1, "unsupported scope configuration schema");
        ensure!(
            valid(&config.default),
            "invalid scope configuration default"
        );
        let mut rules = Vec::new();
        for rule in config.rule {
            ensure!(valid(&rule.scope), "invalid scope in configuration");
            let compile = |patterns: Vec<String>| {
                let mut total_expanded: u64 = 0;
                for pattern in &patterns {
                    let cost = validate_shared_pattern(pattern)?;
                    total_expanded = total_expanded.saturating_add(cost);
                    ensure!(
                        total_expanded <= MAX_FIELD_EXPANDED,
                        "scope rule field expanded complexity exceeds shared limit"
                    );
                }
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

    pub(crate) fn classify_fields(&self, repo: &str, cwd: &str, branch: &str) -> &str {
        if self.rules.is_empty() {
            return &self.default;
        }
        let repo = repo.trim_end_matches(['\r', '\n']);
        let cwd_norm: std::borrow::Cow<'_, str> = if cwd.contains('\\') {
            std::borrow::Cow::Owned(cwd.replace('\\', "/"))
        } else {
            std::borrow::Cow::Borrowed(cwd)
        };
        let cwd = cwd_norm.trim_end_matches(['\r', '\n']);
        let branch = branch.trim_end_matches(['\r', '\n']);
        let fields = [repo, cwd, branch];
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

    pub(crate) fn classify(&self, row: &Value) -> &str {
        self.classify_fields(s(row, "repo"), s(row, "cwd"), s(row, "branch"))
    }
}

#[cfg(test)]
mod tests {
    use super::ScopeConfig;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Cases {
        #[serde(default)]
        case: Vec<Case>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Case {
        name: String,
        #[serde(default)]
        repo: String,
        #[serde(default)]
        cwd: String,
        #[serde(default)]
        branch: String,
        scope: String,
    }

    #[test]
    fn production_patterns_classify_into_the_shared_expectations() {
        let required =
            std::env::var_os("HARBOR_REQUIRE_RUST_SCOPE_PARITY").is_some_and(|value| value == "1");
        let Some(root) = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent() else {
            assert!(
                !required,
                "HARBOR_REQUIRE_RUST_SCOPE_PARITY=1 but crate has no Harbor repo parent"
            );
            return;
        };
        let scope_path = root.join("ops/traces/scope.toml");
        let cases_path = root.join("ops/traces/scope-cases.toml");
        if !scope_path.is_file() || !cases_path.is_file() {
            assert!(
                !required,
                "HARBOR_REQUIRE_RUST_SCOPE_PARITY=1 but missing {} or {}",
                scope_path.display(),
                cases_path.display()
            );
            return;
        }
        let scope_toml = std::fs::read_to_string(&scope_path).expect("read ops/traces/scope.toml");
        let scope_cases =
            std::fs::read_to_string(&cases_path).expect("read ops/traces/scope-cases.toml");
        let config = ScopeConfig::from_toml(&scope_toml)
            .expect("ops/traces/scope.toml must compile with the Rust regex crate");
        let cases: Cases = toml::from_str(&scope_cases).expect("parse ops/traces/scope-cases.toml");
        assert!(!cases.case.is_empty(), "scope-cases.toml carries no cases");
        for case in cases.case {
            assert!(
                super::valid(&case.scope),
                "{}: unknown scope {}",
                case.name,
                case.scope
            );
            let row = json!({"repo": case.repo, "cwd": case.cwd, "branch": case.branch});
            assert_eq!(
                config.classify(&row),
                case.scope.as_str(),
                "case {}",
                case.name
            );
        }
    }

    #[test]
    fn wildcard_escape_and_named_group_patterns_compile_and_classify() {
        let raw = r#"
schema = 1
default = "unknown"
[[rule]]
scope = "company"
repo = ['^example/.$', '^other/[^/]+$', '^\x41cme/', '(?P<repo>NAMED)/', '^[A-z]$', '^demo/a{2}$', '^neg/[^I]$']
[[rule]]
scope = "personal"
repo = ['^(skills|harbor)$', '(?-i:^exact/[I]$)']
"#;
        let config =
            ScopeConfig::from_toml(raw).expect("wildcards, hex escapes, and named groups compile");
        assert_eq!(config.classify(&json!({"repo": "example/é"})), "company");
        assert_eq!(config.classify(&json!({"repo": "example/É"})), "company");
        assert_eq!(config.classify(&json!({"repo": "example/ab"})), "unknown");
        assert_eq!(config.classify(&json!({"repo": "OTHER/one"})), "company");
        assert_eq!(
            config.classify(&json!({"repo": "other/one/two"})),
            "unknown"
        );
        assert_eq!(config.classify(&json!({"repo": "Acme/project"})), "company");
        assert_eq!(config.classify(&json!({"repo": "acme/project"})), "company");
        assert_eq!(config.classify(&json!({"repo": "named/work"})), "company");
        assert_eq!(config.classify(&json!({"repo": "_"})), "company");
        assert_eq!(config.classify(&json!({"repo": "\u{017f}"})), "company");
        assert_eq!(config.classify(&json!({"repo": "\u{212a}"})), "company");
        assert_eq!(config.classify(&json!({"repo": "\u{0130}"})), "unknown");
        assert_eq!(config.classify(&json!({"repo": "\u{0131}"})), "unknown");
        assert_eq!(config.classify(&json!({"repo": "demo/aa"})), "company");
        assert_eq!(config.classify(&json!({"repo": "demo/a"})), "unknown");
        assert_eq!(config.classify(&json!({"repo": "neg/\u{0130}"})), "company");
        assert_eq!(config.classify(&json!({"repo": "neg/\u{0131}"})), "company");
        assert_eq!(config.classify(&json!({"repo": "neg/i"})), "unknown");
        assert_eq!(
            config.classify(&json!({"repo": "sk\u{0130}lls"})),
            "unknown"
        );
        assert_eq!(
            config.classify(&json!({"repo": "sk\u{0131}lls"})),
            "unknown"
        );
        assert_eq!(config.classify(&json!({"repo": "exact/I"})), "personal");
        assert_eq!(config.classify(&json!({"repo": "exact/i"})), "unknown");
        let two_dots = r#"
schema = 1
default = "unknown"
[[rule]]
scope = "company"
repo = ['^example/..$']
"#;
        let two_dots_cfg = ScopeConfig::from_toml(two_dots).expect("two-dot wildcard compiles");
        assert_eq!(
            two_dots_cfg.classify(&json!({"repo": "example/é"})),
            "unknown"
        );
        for rejected in [
            "(?x:^demo/[I ]x$)",
            "(?x)^[^IĀ - ſ]$",
            "^demo/[ab&&bc]$",
            "^demo/[^ab&&bc]$",
            "^demo/[[ab]&&[bc]]$",
            "^demo/[[a-z]--[i]]$",
            "^demo/[[a-z]~~[i]]$",
            "^demo/[a-z--i]$",
            "^demo/[a-z~~i]$",
            "^demo/a{ 2}$",
            "^demo/a{,2}$",
            r"^\p{Greek}$",
            "^demo/Ᲊ$",
            "^example/[é]$",
            r"^\x80$",
            r"^demo/[\111]$",
            r"^demo/[\141]$",
            "(?<repo>demo)/",
            "^demo/(?i)a$",
            "^/demo/.(?s)a$",
            "^demo/a**$",
            "^demo/a*{2}$",
            "^demo/a{2}{3}$",
            "^demo/a{2}?{3}$",
            "^demo/a*??$",
            "(?ii:^demo/a$)",
            "(?ii)^demo/a$",
            "(?i-i:^demo/a$)",
            "(?-:^demo/a$)",
            "(?i-:^demo/a$)",
            r"^demo/\<a\>$",
            r"^demo/\>a$",
            "^*demo$",
            "^demo$*",
            "(?P<a.b>demo)",
            "^demo/a{100000}$",
            "(?)",
            "^demo/a{0001}$",
            "(((((((((((((((((a)))))))))))))))))",
            "((a{20}){20}){20}",
            "((................){10}){100}",
            "((......................................................................................................................................................){10}){10}",
        ] {
            let bad = format!(
                "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"personal\"\nrepo = ['{rejected}']\n"
            );
            assert!(
                ScopeConfig::from_toml(&bad).is_err(),
                "expected Rust ScopeConfig to reject {rejected}"
            );
        }
        let field_budget_over = format!(
            "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"personal\"\nrepo = ['({d}){{9}}', '({d}){{9}}', '({d}){{9}}']\n",
            d = ".".repeat(100)
        );
        assert!(ScopeConfig::from_toml(&field_budget_over).is_err());
        let field_budget_at_limit = format!(
            "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"personal\"\nrepo = ['({d}){{10}}', '({d}){{10}}']\n",
            d = ".".repeat(90)
        );
        assert!(ScopeConfig::from_toml(&field_budget_at_limit).is_ok());
        let empty_at_limit = format!(
            "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"personal\"\nrepo = [{}]\n",
            vec!["\"\""; 2000].join(", ")
        );
        assert!(ScopeConfig::from_toml(&empty_at_limit).is_ok());
        let empty_over_limit = format!(
            "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"personal\"\nrepo = [{}]\n",
            vec!["\"\""; 2001].join(", ")
        );
        assert!(ScopeConfig::from_toml(&empty_over_limit).is_err());
        let lit_brace = ScopeConfig::from_toml(
            "schema = 1\ndefault = \"unknown\"\n[[rule]]\nscope = \"personal\"\nrepo = ['^demo/a}+$']\n",
        )
        .expect("literal closing brace repetition compiles");
        assert_eq!(lit_brace.classify(&json!({"repo": "demo/a}}"})), "personal");
    }
}
