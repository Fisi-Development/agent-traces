use crate::model::{Event, Session};
use anyhow::{Result, bail};
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
pub fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}
pub fn opt_s(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}
/// Python truthiness for a parsed JSON value, the rule the stores' field checks follow.
pub fn truth(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.),
    }
}
/// Session row first-prompt preview length, shared by every adapter.
pub const FIRST_PROMPT_CHARS: usize = 600;
/// Tool-result preview length.
pub const TOOL_PREVIEW_CHARS: usize = 400;
/// The first `FIRST_PROMPT_CHARS` characters, cut on a char boundary.
pub fn first_prompt(text: &str) -> String {
    text.chars().take(FIRST_PROMPT_CHARS).collect()
}
/// Fixed-width lowercase SHA-256 hex, the one spelling for event keys, watermarks and index tails.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn parse_ts(v: &Value) -> Option<DateTime<Utc>> {
    if v.is_null() {
        return None;
    }
    if let Some(mut n) = v.as_f64() {
        if n > 1e12 {
            n /= 1000.;
        }
        let mut sec = n.floor() as i64;
        let mut micros = ((n - n.floor()) * 1e6).round() as u32;
        if micros >= 1_000_000 {
            sec = sec.checked_add(1)?;
            micros = 0;
        }
        return Utc.timestamp_opt(sec, micros * 1000).single();
    }
    let text = v.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    if text.chars().all(|c| c.is_ascii_digit() || c == '.') && (10..=17).contains(&text.len()) {
        return text
            .parse::<f64>()
            .ok()
            .and_then(|n| parse_ts(&serde_json::json!(n)));
    }
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|d| d.with_timezone(&Utc))
        .or_else(|| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|d| d.and_utc())
        })
        .or_else(|| {
            NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc())
        })
}
pub fn micros_z(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}
pub fn iso(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(
        if dt.timestamp_subsec_micros() == 0 {
            chrono::SecondsFormat::Secs
        } else {
            chrono::SecondsFormat::Micros
        },
        false,
    )
}
pub fn parse_since(text: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    if text.len() > 1 {
        let (number, unit) = text.split_at(text.char_indices().last().map(|(i, _)| i).unwrap_or(0));
        if let Ok(n) = number.parse::<i64>() {
            let scale = match unit {
                "m" => 60,
                "h" => 3600,
                "d" => 86400,
                "w" => 604800,
                _ => 0,
            };
            if scale > 0 {
                return now
                    .checked_sub_signed(
                        chrono::Duration::try_seconds(
                            n.checked_mul(scale)
                                .ok_or_else(|| anyhow::anyhow!("time overflow"))?,
                        )
                        .ok_or_else(|| anyhow::anyhow!("time out of range"))?,
                    )
                    .ok_or_else(|| anyhow::anyhow!("time out of range"));
            }
        }
    }
    if text.len() == 10
        && let Ok(d) = NaiveDate::parse_from_str(text, "%Y-%m-%d")
    {
        if utc_requested() {
            return Ok(d.and_hms_opt(0, 0, 0).unwrap().and_utc());
        }
        if let Some(dt) = d
            .and_hms_opt(0, 0, 0)
            .and_then(|d| Local.from_local_datetime(&d).earliest())
        {
            return Ok(dt.with_timezone(&Utc));
        }
    }
    if let Some(d) = parse_ts(&Value::String(text.into())) {
        return Ok(d);
    }
    bail!("cannot parse time {text:?}; use 7d, 36h, 90m, or 2026-09-01")
}
pub fn one_line(text: &str, n: usize) -> String {
    // Windows tools that print UTF-16LE (`wsl -l -v`) reach transcripts with a NUL
    // after each character; dropping NULs leaves that text readable, and a NUL
    // cannot travel in a command-line argument anyway.
    let text = text.replace('\0', "");
    let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= n {
        t
    } else {
        format!(
            "{}…",
            t.chars().take(n.saturating_sub(1)).collect::<String>()
        )
    }
}
pub fn clip(text: &str, n: usize) -> String {
    let t = text.trim();
    let len = t.chars().count();
    if len <= n {
        t.into()
    } else {
        format!(
            "{}\n[… {} more chars]",
            t.chars().take(n).collect::<String>().trim_end(),
            len - n
        )
    }
}

pub fn clip_ellipsis(text: &str, max_chars: usize) -> String {
    if text.chars().count() > max_chars && max_chars > 0 {
        text.chars().take(max_chars - 1).collect::<String>() + "…"
    } else {
        text.chars().take(max_chars).collect()
    }
}
/// `a`, `b` and `c`: names as an English list.
pub fn and_list<S: AsRef<str>>(names: &[S]) -> String {
    let names = names.iter().map(AsRef::as_ref).collect::<Vec<&str>>();
    match names.as_slice() {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}
pub fn label(row: &Session) -> String {
    for k in ["t3_title", "title"] {
        if !s(row, k).is_empty() {
            return s(row, k).into();
        }
    }
    let prompt = s(row, "first_prompt");
    if prompt.is_empty() {
        "(untitled)".into()
    } else {
        one_line(prompt, 90)
    }
}
pub fn event_text(e: &Event) -> String {
    if e.role == "tool" {
        format!(
            "{} {}",
            e.name.as_deref().unwrap_or(""),
            e.input
                .as_ref()
                .map(|v| v
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| python_json(v)))
                .unwrap_or_else(|| "null".into())
        )
    } else {
        e.text.clone()
    }
}
pub fn python_json(v: &Value) -> String {
    // Python json.dumps separators, preserving insertion order.
    match v {
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!(
                    "{}: {}",
                    serde_json::to_string(k).unwrap_or_default(),
                    python_json(v)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(python_json).collect::<Vec<_>>().join(", ")
        ),
        _ => v.to_string(),
    }
}
/// Return a string value directly, or render non-string JSON with Python spacing.
pub fn value_text(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| python_json(v))
}
pub fn redact(text: &str) -> String {
    use std::sync::LazyLock;
    static P: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
        [
            r"sk-(?:ant-)?[A-Za-z0-9_\-]{20,}",
            r"gh[pousr]_[A-Za-z0-9]{30,}",
            r"glpat[-][A-Za-z0-9_\-]{20,}",
            r"xox[abprs]-[A-Za-z0-9\-]{10,}",
            r"AKIA[0-9A-Z]{16}",
            r"(?i)(bearer\s+)[A-Za-z0-9._\-]{20,}",
            r"eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}",
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
        ]
        .into_iter()
        .map(|p| regex::Regex::new(p).expect("static regex"))
        .collect()
    });
    let mut out = text.to_owned();
    for p in P.iter() {
        out = p
            .replace_all(&out, |c: &regex::Captures<'_>| {
                format!("{}<redacted>", c.get(1).map_or("", |m| m.as_str()))
            })
            .into_owned();
    }
    out
}

/// Recursively redacts a JSON value's strings in place. Object keys join only
/// when `redact_keys` is true: exported command output redacts keys, while the
/// T3 event payload projection passes false so persisted field names stay stable.
pub fn redact_value(value: &mut Value, redact_keys: bool) {
    match value {
        Value::String(text) => *text = redact(text),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| redact_value(item, redact_keys)),
        Value::Object(fields) => {
            let owned = std::mem::take(fields);
            *fields = owned
                .into_iter()
                .map(|(key, mut item)| {
                    redact_value(&mut item, redact_keys);
                    (if redact_keys { redact(&key) } else { key }, item)
                })
                .collect();
        }
        _ => {}
    }
}
pub fn utc_requested() -> bool {
    std::env::var("TZ").is_ok_and(|s| matches!(s.as_str(), "UTC" | "UTC0" | "GMT" | "GMT0"))
}
pub fn fmt_ts(dt: Option<DateTime<Utc>>) -> String {
    dt.map(|d| {
        if utc_requested() {
            d.format("%Y-%m-%d %H:%M").to_string()
        } else {
            d.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string()
        }
    })
    .unwrap_or_else(|| "????-??-?? ??:??".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_unicode_and_huge_relative_dates_return_errors() {
        let now = Utc::now();
        for text in ["昨日", "é", "99999999999999999d"] {
            assert!(parse_since(text, now).is_err());
        }
    }
    #[test]
    fn first_prompt_cuts_on_a_char_boundary() {
        assert_eq!(first_prompt("hi"), "hi");
        let text = "a".repeat(FIRST_PROMPT_CHARS - 1) + "🦀🦀🦀";
        let cut = first_prompt(&text);
        assert!(cut.is_char_boundary(cut.len()));
        assert_eq!(cut.chars().count(), FIRST_PROMPT_CHARS);
        assert_eq!(first_prompt("").chars().count(), 0);
    }
    #[test]
    fn epoch_milliseconds_round_to_python_microseconds() {
        let d = parse_ts(&serde_json::json!(1790330400172_i64)).unwrap();
        assert_eq!(d.timestamp_subsec_micros(), 172000);
    }
    #[test]
    fn value_text_passes_strings_through_and_renders_other_json_as_python() {
        assert_eq!(value_text(&serde_json::json!("plain")), "plain");
        assert_eq!(
            value_text(&serde_json::json!({"a": 1, "b": [true, null]})),
            "{\"a\": 1, \"b\": [true, null]}"
        );
        assert_eq!(value_text(&serde_json::json!(3)), "3");
    }
    #[test]
    fn clip_marks_overflow_with_a_counted_note_outside_the_budget() {
        assert_eq!(clip("  a  b  ", 80), "a  b");
        assert_eq!(clip("abcdef", 4), "abcd\n[… 2 more chars]");
    }
    #[test]
    fn clip_ellipsis_keeps_a_hard_budget_including_zero_without_trimming() {
        assert_eq!(clip_ellipsis("abcdef", 6), "abcdef");
        assert_eq!(clip_ellipsis("abcdef", 5), "abcd…");
        assert_eq!(clip_ellipsis("a  b", 80), "a  b");
        assert_eq!(clip_ellipsis("abcdef", 0), "");
    }
    #[test]
    fn sha256_hex_keeps_every_digest_fixed_width() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let leading_zero = sha256_hex(b"harbor-73");
        assert_eq!(
            leading_zero,
            "0045453fe5b03be70c4b1da54ac37ce89f0dbbec8e9a8c9482197d859ab88d89"
        );
        assert_eq!(leading_zero.len(), 64);
    }
    #[test]
    fn truth_follows_python_truthiness() {
        for v in [
            serde_json::json!(null),
            serde_json::json!(false),
            serde_json::json!(""),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!(0),
            serde_json::json!(0.0),
        ] {
            assert!(!truth(&v), "{v} should be false");
        }
        for v in [
            serde_json::json!(true),
            serde_json::json!("x"),
            serde_json::json!([0]),
            serde_json::json!({"a": null}),
            serde_json::json!(1),
            serde_json::json!(-0.5),
        ] {
            assert!(truth(&v), "{v} should be true");
        }
    }
    #[test]
    fn redact_value_redacts_nested_strings_and_keys_when_asked() {
        let secret = "sk-abcdefghijklmnopqrst";
        let mut value: Value = serde_json::from_str(&format!(
            r#"{{"{s}":["{s}",{{"deep":"{s}"}}]}}"#,
            s = secret
        ))
        .unwrap();
        redact_value(&mut value, true);
        assert_eq!(
            value,
            serde_json::json!({"<redacted>":["<redacted>",{"deep":"<redacted>"}]})
        );
    }
    #[test]
    fn redact_value_keeps_payload_field_names_without_the_key_flag() {
        let mut value: Value = serde_json::from_str(
            r#"{"title":"t sk-abcdefghijklmnopqrst","rows":["sk-abcdefghijklmnopqrst"]}"#,
        )
        .unwrap();
        redact_value(&mut value, false);
        assert_eq!(
            value,
            serde_json::json!({"title":"t <redacted>","rows":["<redacted>"]})
        );
    }
    #[test]
    fn redacted_key_collapses_colliding_entries_into_one() {
        let mut value: Value =
            serde_json::from_str(r#"{"sk-aaaaaaaaaaaaaaaaaaaa":1,"sk-ant-bbbbbbbbbbbbbbbb":2}"#)
                .unwrap();
        redact_value(&mut value, true);
        let fields = value.as_object().unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields["<redacted>"], serde_json::json!(2));
    }
}

#[cfg(test)]
mod one_line_tests {
    use super::one_line;

    #[test]
    fn utf16le_tool_output_loses_its_nuls() {
        let utf16: String = "NAME  STATE".chars().flat_map(|c| [c, '\0']).collect();
        assert_eq!(one_line(&utf16, 80), "NAME STATE");
    }
}
