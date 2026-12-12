//! Credential scrubber ported from Lore. See NOTICE for attribution.
use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use regex::Regex;
use serde_json::{Map, Value};
use std::{borrow::Cow, collections::HashSet, sync::LazyLock};

const SECRET: &str = "[LORE-REDACTED:secret]";
const ENCODED_SECRET: &str = r#""[LORE-REDACTED:secret]""#;
const MAX_EMBEDDED_DEPTH: usize = 8;

struct Pattern {
    kind: &'static str,
    regex: Regex,
    prefix: bool,
    needles: &'static [&'static str],
}

static PATTERNS: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    [
        (
            "private-key",
            r#"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----"#,
            false,
            &["-----BEGIN "][..],
        ),
        (
            "private-key",
            r#"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:\s|\\[rn])*[A-Za-z0-9+/=]{16,}[\s\S]*"#,
            false,
            &["-----BEGIN "][..],
        ),
        (
            "db-url-password",
            r#"([a-zA-Z][a-zA-Z0-9+.\-]*://[^:/@\s"]+:)[^@/\s"]+(@)"#,
            true,
            &["://"][..],
        ),
        (
            "anthropic",
            r#"sk-ant-[A-Za-z0-9_-]{20,}"#,
            false,
            &["sk-ant-"][..],
        ),
        ("openai", r#"sk-[A-Za-z0-9_-]{20,}"#, false, &["sk-"][..]),
        (
            "github",
            r#"(?:gh[pousr]_[A-Za-z0-9_]{30,}|github_pat_[A-Za-z0-9_]{22,})"#,
            false,
            &["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"][..],
        ),
        (
            "aws-secret",
            r#"((?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}[\s,:|"']{1,8})[A-Za-z0-9/+=]{40,}"#,
            true,
            &["AKIA", "ASIA", "ABIA", "ACCA"][..],
        ),
        (
            "aws",
            r#"(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16,}"#,
            false,
            &["AKIA", "ASIA", "ABIA", "ACCA"][..],
        ),
        (
            "authorization",
            r#"(?i)(authorization\s*[:=]\s*(?:bearer|basic|token)\s+)[A-Za-z0-9._~+/=-]+"#,
            true,
            &["authorization"][..],
        ),
        (
            "bearer",
            r#"(?i)(bearer\s+)[A-Za-z0-9._~+/=-]{16,}"#,
            false,
            &["bearer"][..],
        ),
        (
            "slack",
            r#"xox[bpoasr]-[A-Za-z0-9-]{10,}"#,
            false,
            &["xox"][..],
        ),
        (
            "gitlab",
            r#"glpat-[A-Za-z0-9_-]{20,}"#,
            false,
            &["glpat-"][..],
        ),
        (
            "stripe",
            r#"[rs]k_(?:live|test)_[A-Za-z0-9_-]{16,}"#,
            false,
            &["k_live_", "k_test_"][..],
        ),
        ("google", r#"AIza[A-Za-z0-9_-]{35,}"#, false, &["AIza"][..]),
        ("npm", r#"npm_[A-Za-z0-9_-]{36,}"#, false, &["npm_"][..]),
        (
            "huggingface",
            r#"hf_[A-Za-z0-9_-]{30,}"#,
            false,
            &["hf_"][..],
        ),
        (
            "beacon",
            r#"bcn_(?:api|device|mcprt|mcp|enfdev|cli|code|client|exchange)_[A-Za-z0-9_-]{8,}"#,
            false,
            &["bcn_"][..],
        ),
        (
            "jwt",
            r#"eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}"#,
            false,
            &["eyJ"][..],
        ),
        (
            "evm-private-key",
            r#"0x[0-9a-fA-F]{64}"#,
            false,
            &["0x"][..],
        ),
    ]
    .into_iter()
    .map(|(kind, expression, prefix, needles)| Pattern {
        kind,
        regex: Regex::new(expression).expect("valid credential regex"),
        prefix,
        needles,
    })
    .collect()
});

struct NeedlePrefilter {
    ac: AhoCorasick,
    masks: Vec<u32>,
}

static PREFILTER: LazyLock<NeedlePrefilter> = LazyLock::new(|| {
    let mut needles: Vec<String> = Vec::new();
    let mut masks: Vec<u32> = Vec::new();
    for (index, rule) in PATTERNS.iter().enumerate() {
        let bit = 1u32 << index;
        for &raw in rule.needles {
            let needle = if raw == "sk-ant-" {
                "sk-".to_owned()
            } else {
                raw.to_ascii_lowercase()
            };
            if let Some(pos) = needles.iter().position(|existing| existing == &needle) {
                masks[pos] |= bit;
            } else {
                needles.push(needle);
                masks.push(bit);
            }
        }
    }
    let ac = AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .build(&needles)
        .expect("credential needle prefilter");
    NeedlePrefilter { ac, masks }
});

fn marker(kind: &str) -> String {
    format!("[LORE-REDACTED:{kind}]")
}

fn known_marker(text: &str) -> bool {
    text.strip_prefix("[LORE-REDACTED:")
        .and_then(|tail| tail.strip_suffix(']'))
        .is_some_and(|kind| kind == "secret" || PATTERNS.iter().any(|p| p.kind == kind))
}

fn ends_with_ci(bytes: &[u8], suffix: &[u8]) -> bool {
    bytes.len() >= suffix.len() && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

fn secret_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 5 {
        return false;
    }
    let candidates: &[&[u8]] = match bytes[bytes.len() - 1].to_ascii_lowercase() {
        b'y' => &[
            b"apikey",
            b"api_key",
            b"api-key",
            b"accesskey",
            b"access_key",
            b"access-key",
            b"secretkey",
            b"secret_key",
            b"secret-key",
            b"privatekey",
            b"private_key",
            b"private-key",
        ],
        b'n' => &[b"token", b"authorization"],
        b't' => &[b"secret"],
        b'd' => &[b"password", b"passwd"],
        b'e' => &[b"passphrase", b"cookie"],
        b'l' => &[b"credential"],
        b's' => &[b"credentials"],
        _ => return false,
    };
    candidates.iter().any(|suffix| ends_with_ci(bytes, suffix))
}

#[derive(Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
    kind: &'static str,
}

fn patterns(text: &str) -> Vec<Span> {
    let pre = &*PREFILTER;
    let mut mask = 0u32;
    for hit in pre.ac.find_overlapping_iter(text) {
        mask |= pre.masks[hit.pattern().as_usize()];
    }
    if mask == 0 {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut pem = Vec::new();
    let mut headers = HashSet::new();
    for (index, rule) in PATTERNS.iter().enumerate() {
        if mask & (1u32 << index) == 0 {
            continue;
        }
        if !matches!(rule.kind, "authorization" | "bearer")
            && !rule.needles.iter().any(|needle| text.contains(needle))
        {
            continue;
        }
        let mut apply = |start: usize, end: usize| {
            for captures in rule.regex.captures_iter(&text[start..end]) {
                let matched = captures.get(0).unwrap();
                let mut left = start + matched.start();
                let mut right = start + matched.end();
                if rule.prefix {
                    left = start + captures.get(1).unwrap().end();
                    if let Some(suffix) = captures.get(2) {
                        right = start + suffix.start();
                    }
                }
                if rule.kind == "authorization" {
                    headers.insert(left);
                } else if rule.kind == "bearer" {
                    let credential = start + captures.get(1).unwrap().end();
                    if headers.contains(&credential) {
                        left = credential;
                    }
                }
                if !known_marker(&text[left..right]) {
                    spans.push(Span {
                        start: left,
                        end: right,
                        kind: rule.kind,
                    });
                }
            }
        };
        if index == 1 {
            let mut last = 0;
            for &Span { start, end, .. } in &pem {
                apply(last, start);
                last = end;
            }
            apply(last, text.len());
        } else {
            apply(0, text.len());
            if index == 0 {
                pem.clone_from(&spans);
            }
        }
    }
    spans
}

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_.-".contains(&b)
}

const SPACE: &[u8] = b" \t\r\n";
const INDENT: &[u8] = b" \t";

fn skip(bytes: &[u8], mut i: usize, allowed: &[u8]) -> usize {
    while bytes.get(i).is_some_and(|b| allowed.contains(b)) {
        i += 1;
    }
    i
}

fn quoted_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == bytes[start] {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn value_end(text: &str, start: usize, comma_delimited: bool) -> (usize, usize) {
    let b = text.as_bytes();
    let Some(&first) = b.get(start) else {
        return (start, start);
    };
    if first == b'\\' && b.get(start + 1).is_some_and(|b| b"\"'".contains(b)) {
        let mut i = start + 2;
        while i + 1 < b.len() {
            if b[i] == b'\\' {
                let end = skip(b, i, b"\\");
                if end == i + 1 && b.get(end) == Some(&b[start + 1]) {
                    return (start + 2, i);
                }
                i = end;
            } else {
                i += 1;
            }
        }
        return (start + 2, b.len());
    }
    if b"\"'`".contains(&first) {
        let end = quoted_end(b, start);
        return (
            start + 1,
            end - usize::from(end > start + 1 && b[end - 1] == first),
        );
    }
    let mut end = start;
    while end < b.len() && !b" \t\r\n;\"'`".contains(&b[end]) {
        if b[end] == b',' {
            let n = end + 1 + b[end + 1..].iter().take_while(|b| name_byte(**b)).count();
            if comma_delimited || n > end + 1 && b.get(n) == Some(&b'=') {
                break;
            }
        }
        end += 1;
    }
    (start, end)
}

struct Line {
    start: usize,
    end: usize,
    indent: usize,
    key: usize,
}

fn text_lines(text: &str) -> Vec<Line> {
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut lines = Vec::new();
    while start < bytes.len() {
        let end = start
            + bytes[start..]
                .iter()
                .take_while(|&&b| b != b'\r' && b != b'\n')
                .count();
        let mut key = skip(&bytes[..end], start, INDENT);
        let indent = key - start;
        while key + 1 < end && bytes[key] == b'-' && INDENT.contains(&bytes[key + 1]) {
            key = skip(&bytes[..end], key + 1, INDENT);
        }
        lines.push(Line {
            start,
            end,
            indent,
            key,
        });
        start = end + usize::from(bytes.get(end) == Some(&b'\r'));
        start += usize::from(bytes.get(start) == Some(&b'\n'));
    }
    lines
}

fn block_indicator(text: &str) -> bool {
    let bytes = text.as_bytes();
    if !bytes.first().is_some_and(|b| b"|>".contains(b)) {
        return false;
    }
    let (mut chomp, mut digit) = (false, false);
    let mut i = 1;
    while let Some(&b) = bytes.get(i) {
        match b {
            b'+' | b'-' if !chomp => chomp = true,
            b'1'..=b'9' if !digit => digit = true,
            _ => break,
        }
        i += 1;
    }
    let next = skip(bytes, i, INDENT);
    i == bytes.len() || next > i && (next == bytes.len() || bytes[next] == b'#')
}

fn yaml_entry(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if b"-?:".contains(&first) && bytes.get(1).is_none_or(|b| INDENT.contains(b)) {
        return true;
    }
    if first == b'#' {
        return false;
    }
    if b"\"'".contains(&first) {
        let mut i = 1;
        while i < bytes.len() {
            if first == b'"' && bytes[i] == b'\\'
                || first == b'\'' && bytes.get(i..i + 2) == Some(b"''")
            {
                i += 2;
            } else if bytes[i] == first {
                let sep = skip(bytes, i + 1, INDENT);
                return bytes.get(sep) == Some(&b':')
                    && bytes.get(sep + 1).is_none_or(|b| INDENT.contains(b));
            } else {
                i += 1;
            }
        }
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'#' if i > 0 && INDENT.contains(&bytes[i - 1]) => return false,
            b':' if bytes.get(i + 1).is_none_or(|b| INDENT.contains(b)) => return true,
            _ => {}
        }
    }
    false
}

fn assignment_end(
    text: &str,
    key: usize,
    name_end: usize,
    start: usize,
    lines: &[Line],
    line: usize,
) -> (usize, usize) {
    let b = text.as_bytes();
    let previous = key.checked_sub(1).map(|i| b[i]);
    if previous.is_some_and(|b| b"?&".contains(&b)) {
        let end = start
            + b[start..]
                .iter()
                .take_while(|b| !b"&# \t\r\n\"'".contains(b))
                .count();
        return (start, end);
    }
    let name = &text[key..name_end];
    let prefix = text[key..start].to_ascii_lowercase();
    let auth = prefix.contains("authorization");
    let cookie = name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("set-cookie");
    let colon = prefix.find(':');
    if !auth && colon.is_none() {
        return value_end(text, start, previous.is_some_and(|b| b"([{,".contains(&b)));
    }
    let value_line = line + lines[line..].partition_point(|line| line.start <= start) - 1;
    let mut end = lines[value_line].end;
    if start >= end {
        return (start, start);
    }
    let quoted = b"\"'".contains(&b[start])
        || b[start] == b'\\' && b.get(start + 1).is_some_and(|b| b"\"'".contains(b));
    if auth || cookie {
        if auth {
            for scheme in ["Bearer", "Basic", "Token"] {
                let next = start + scheme.len();
                if b.get(start..next)
                    .is_some_and(|s| s.eq_ignore_ascii_case(scheme.as_bytes()))
                    && b.get(next).is_some_and(|b| INDENT.contains(b))
                {
                    return value_end(text, skip(b, next, INDENT), false);
                }
            }
        }
        if quoted {
            return value_end(&text[..end], start, false);
        }
        if let Some(quote) = previous.filter(|q| b"\"'".contains(q) && b.get(name_end) != Some(q)) {
            let mut i = start;
            while i < end {
                if b[i] == b'\\' && quote != b'\'' {
                    i += 2;
                    continue;
                }
                if b[i] == quote {
                    return (start, i);
                }
                i += 1;
            }
        }
        return (start, end);
    }
    let separator = key + colon.unwrap();
    let quoted_key = previous.is_some_and(|q| b"\"'".contains(&q) && b.get(name_end) == Some(&q));
    let yaml = lines[line].key == key - usize::from(quoted_key)
        && b.get(separator + 1).is_none_or(|b| SPACE.contains(b));
    if !yaml {
        if quoted || b[start] == b'`' {
            return value_end(text, start, false);
        }
        let mut end = start;
        if text[start..].starts_with("[LORE-REDACTED:")
            && let Some(close) = b[start..].iter().take(64).position(|b| *b == b']')
            && known_marker(&text[start..=start + close])
        {
            end += close + 1;
        }
        end += b[end..]
            .iter()
            .take_while(|b| !b" \t\r\n,;})]\"'`".contains(b))
            .count();
        return (start, end);
    }
    if b[start] == b'\'' {
        let mut i = start + 1;
        while i < b.len() {
            if b[i] == b'\'' {
                if b.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                return (start + 1, i);
            }
            i += 1;
        }
        return (start + 1, b.len());
    }
    if b[start] == b'"' || b[start] == b'\\' {
        return value_end(text, start, false);
    }
    if block_indicator(&text[start..end]) {
        for entry in &lines[value_line + 1..] {
            if entry.start + entry.indent != entry.end && entry.indent <= lines[line].indent {
                break;
            }
            if entry.indent <= lines[line].key - lines[line].start
                && yaml_entry(&text[entry.start + entry.indent..entry.end])
            {
                break;
            }
            end = entry.end;
        }
    } else {
        if let Some(i) = (start + 1..end).find(|&i| b[i] == b'#' && INDENT.contains(&b[i - 1])) {
            end = i;
        }
        end = start + text[start..end].trim_end_matches([' ', '\t']).len();
    }
    (start, end)
}

fn assignments(text: &str) -> Vec<(usize, usize, Span)> {
    let bytes = text.as_bytes();
    let mut lines: Option<Vec<Line>> = None;
    let (mut i, mut line) = (0, 0);
    let mut found = Vec::new();
    while i < bytes.len() {
        if !name_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let key = i;
        i += bytes[i..].iter().take_while(|b| name_byte(**b)).count();
        let len = i - key;
        if len < 3 {
            continue;
        }
        let name = &text[key..i];
        let matched = if len == 3 {
            name.eq_ignore_ascii_case("PWD")
                && text[..key].trim_end_matches([' ', '\t']).ends_with(';')
        } else {
            secret_name(name)
        };
        if !matched {
            continue;
        }
        let flag = name.starts_with('-') && (key == 0 || SPACE.contains(&bytes[key - 1]));
        let mut j = i;
        if bytes[j..].starts_with(b"\\\"") || bytes[j..].starts_with(b"\\'") {
            j += 1;
        }
        if bytes.get(j).is_some_and(|b| b"\"'".contains(b)) {
            j += 1;
        }
        let before_space = j;
        j = skip(bytes, j, SPACE);
        if bytes.get(j).is_some_and(|b| b":=".contains(b)) {
            let line_only = bytes[j] == b':'
                || name.eq_ignore_ascii_case("cookie")
                || name.eq_ignore_ascii_case("set-cookie");
            j = skip(bytes, j + 1, if line_only { INDENT } else { SPACE });
        } else if !flag || j == before_space {
            continue;
        }
        let lines_ref = lines.get_or_insert_with(|| text_lines(text));
        while line + 1 < lines_ref.len() && lines_ref[line + 1].start <= key {
            line += 1;
        }
        let (start, end) = assignment_end(text, key, i, j, lines_ref, line);
        found.push((
            key,
            i,
            Span {
                start,
                end,
                kind: "secret",
            },
        ));
        i = i.max(end);
    }
    found
}

#[derive(Default)]
pub struct CopySet {
    values: HashSet<String>,
}

impl CopySet {
    fn add(&mut self, value: &str) {
        let length = value.chars().count();
        if length < 8 || known_marker(value) || value == ENCODED_SECRET {
            return;
        }
        if length < 12
            && (value.chars().all(char::is_lowercase) || value.chars().all(char::is_uppercase))
        {
            return;
        }
        self.values.insert(value.to_owned());
    }

    fn collect_text(&mut self, text: &str) {
        for (key, _, span) in assignments(text) {
            let value = &text[span.start..span.end];
            self.add(value);
            if value.ends_with(',') && text[key..span.start].trim().ends_with('=') {
                self.add(value.trim_end_matches(','));
            }
        }
        for span in patterns(text) {
            let matched = &text[span.start..span.end];
            self.add(matched);
            if span.kind == "bearer"
                && let Some((_, token)) = matched.split_once(char::is_whitespace)
            {
                self.add(token.trim_start());
            }
        }
    }

    pub fn collect(&mut self, text: &str) {
        if valid_json(text) {
            JsonScan::collect(text, 0, false, self);
        } else {
            self.collect_text(text);
        }
    }

    pub(crate) fn collect_json(&mut self, json: &str) {
        JsonScan::collect(json, 0, false, self);
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        self.values.extend(other.values.iter().cloned());
    }

    pub fn scrub_all(&mut self, fields: &[&str]) -> Vec<String> {
        for field in fields {
            self.collect(field);
        }
        let matcher = self.matcher();
        fields.iter().map(|field| matcher.scrub(field)).collect()
    }

    pub(crate) fn matcher(&self) -> Matcher<'_> {
        Matcher {
            copies: self,
            // Reverse the automaton's input to keep the longest match at each
            // start, even when multiple copies overlap.
            aho: (!self.values.is_empty()).then(|| {
                AhoCorasick::new(
                    self.values
                        .iter()
                        .map(|s| s.bytes().rev().collect::<Vec<_>>()),
                )
                .expect("credential copy automaton")
            }),
        }
    }

    /// Remove a known credential's prefix at a retention boundary.
    pub fn redact_truncated_tail(&self, text: &str) -> String {
        let mut longest = 0;
        for value in &self.values {
            let length = text.len().min(value.len() - 1);
            if length < 8 || length <= longest {
                continue;
            }
            let prefix = &value.as_bytes()[..length];
            let mut failure = vec![0; length];
            let mut matched = 0;
            for i in 1..length {
                while matched > 0 && prefix[i] != prefix[matched] {
                    matched = failure[matched - 1];
                }
                matched += usize::from(prefix[i] == prefix[matched]);
                failure[i] = matched;
            }
            matched = 0;
            for &byte in &text.as_bytes()[text.len() - length..] {
                while matched > 0 && byte != prefix[matched] {
                    matched = failure[matched - 1];
                }
                matched += usize::from(byte == prefix[matched]);
            }
            longest = longest.max(matched);
        }
        let left = text.len() - longest;
        if longest >= 8 && text.is_char_boundary(left) {
            format!("{}{SECRET}", &text[..left])
        } else {
            text.to_owned()
        }
    }
}

pub(crate) struct Matcher<'a> {
    copies: &'a CopySet,
    aho: Option<AhoCorasick>,
}

impl Matcher<'_> {
    pub(crate) fn scrub(&self, text: &str) -> String {
        self.scrub_cow(text).into_owned()
    }

    pub(crate) fn scrub_cow<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if valid_json(text) {
            JsonScan::replace(text, 0, self)
        } else {
            self.text(text, false)
        }
    }

    pub(crate) fn replace_json<'a>(&self, json: &'a str) -> Cow<'a, str> {
        JsonScan::replace(json, 0, self)
    }

    fn text<'a>(&self, text: &'a str, protect_copy: bool) -> Cow<'a, str> {
        let mut spans = patterns(text);
        for (key, _, span) in assignments(text) {
            let value = &text[span.start..span.end];
            let just_scheme = ["bearer", "basic", "token"]
                .iter()
                .any(|s| value.eq_ignore_ascii_case(s))
                && text[key..span.start]
                    .to_ascii_lowercase()
                    .contains("authorization");
            if !value.is_empty() && !known_marker(value) && !just_scheme {
                spans.push(span);
            }
        }
        if !protect_copy && let Some(aho) = &self.aho {
            let mut left = 0;
            for (start, tail) in text.match_indices("[LORE-REDACTED:") {
                if let Some(close) = text.as_bytes()[start + tail.len()..]
                    .iter()
                    .take(48)
                    .position(|b| *b == b']')
                {
                    let end = start + tail.len() + close + 1;
                    if known_marker(&text[start..end]) {
                        Self::copy_spans(aho, text, left, start, &mut spans);
                        left = end;
                    }
                }
            }
            Self::copy_spans(aho, text, left, text.len(), &mut spans);
        }
        if spans.is_empty() {
            return Cow::Borrowed(text);
        }
        spans.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        let mut remaining = spans.into_iter().peekable();
        while let Some(mut span) = remaining.next() {
            while remaining.peek().is_some_and(|next| next.start <= span.end) {
                span.end = span.end.max(remaining.next().unwrap().end);
            }
            out.push_str(&text[last..span.start]);
            out.push_str(&marker(span.kind));
            last = span.end;
        }
        out.push_str(&text[last..]);
        Cow::Owned(out)
    }

    fn copy_spans(aho: &AhoCorasick, text: &str, left: usize, right: usize, spans: &mut Vec<Span>) {
        let reversed: Vec<_> = text.as_bytes()[left..right].iter().rev().copied().collect();
        let mut last_end = None;
        for hit in aho.find_overlapping_iter(&reversed) {
            if last_end == Some(hit.end()) {
                continue;
            }
            // Aho-Corasick emits the longest match first at each end.
            last_end = Some(hit.end());
            spans.push(Span {
                start: right - hit.end(),
                end: right - hit.start(),
                kind: "secret",
            });
        }
    }

    pub(crate) fn value(&self, value: &Value) -> Value {
        let encoded = value.to_string();
        match self.replace_json(&encoded) {
            Cow::Borrowed(_) => value.clone(),
            Cow::Owned(clean) => serde_json::from_str(&clean).unwrap_or(Value::Null),
        }
    }

    pub(crate) fn scrub_json(&self, json: &str) -> Value {
        serde_json::from_str(&self.replace_json(json)).unwrap_or(Value::Null)
    }

    pub(crate) fn scrub_json_value(&self, json: &str, original: Value) -> Value {
        match self.replace_json(json) {
            Cow::Borrowed(_) => original,
            Cow::Owned(clean) => serde_json::from_str(&clean).unwrap_or(Value::Null),
        }
    }
}

fn valid_json(text: &str) -> bool {
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    matches!(
        trimmed.as_bytes().first(),
        Some(b'{' | b'[' | b'"' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n')
    ) && serde_json::from_str::<crate::storage::jsonl::Validated>(text).is_ok()
}

fn embedded(text: &str) -> bool {
    text.trim_start().starts_with(['{', '[']) && valid_json(text)
}

fn aws_id(value: &str) -> bool {
    value.len() == 20
        && value
            .get(..4)
            .is_some_and(|s| ["AKIA", "ASIA", "ABIA", "ACCA"].contains(&s))
        && value.as_bytes()[4..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn aws_secret(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/+=".contains(&b))
}

enum JsonPass<'a> {
    Collect(&'a mut CopySet),
    Replace(&'a Matcher<'a>),
}

// Scan validated JSON tokens rather than normalizing through a map. Duplicate
// credential keys, whitespace and numeric precision survive or redact separately.
struct JsonScan<'a, 'b> {
    text: &'a str,
    pos: usize,
    depth: usize,
    pass: JsonPass<'b>,
    edits: Vec<(usize, usize, String)>,
}

impl<'a, 'b> JsonScan<'a, 'b> {
    fn collect(text: &'a str, depth: usize, all_leaves: bool, copies: &'b mut CopySet) {
        let mut scan = Self {
            text,
            pos: 0,
            depth,
            pass: JsonPass::Collect(copies),
            edits: Vec::new(),
        };
        scan.value(false, all_leaves, &mut false);
    }

    fn replace(text: &'a str, depth: usize, matcher: &'b Matcher<'b>) -> Cow<'a, str> {
        let mut scan = Self {
            text,
            pos: 0,
            depth,
            pass: JsonPass::Replace(matcher),
            edits: Vec::new(),
        };
        scan.value(false, false, &mut false);
        if scan.edits.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len());
        let mut pos = 0;
        for (start, end, replacement) in scan.edits {
            out.push_str(&text[pos..start]);
            out.push_str(&serde_json::to_string(&replacement).unwrap());
            pos = end;
        }
        out.push_str(&text[pos..]);
        Cow::Owned(out)
    }

    fn whitespace(&mut self) {
        self.pos = skip(self.text.as_bytes(), self.pos, SPACE);
    }

    fn string(&mut self) -> (usize, Cow<'a, str>) {
        let start = self.pos;
        let bytes = self.text.as_bytes();
        self.pos = quoted_end(bytes, start);
        let inner = &self.text[start + 1..self.pos.saturating_sub(1)];
        if !inner.as_bytes().contains(&b'\\') {
            return (start, Cow::Borrowed(inner));
        }
        (
            start,
            Cow::Owned(serde_json::from_str(&self.text[start..self.pos]).unwrap_or_default()),
        )
    }

    fn token(
        &mut self,
        start: usize,
        text: &str,
        key: bool,
        secret: bool,
        all_leaves: bool,
        aws: bool,
    ) {
        let nested = embedded(text);
        match &mut self.pass {
            JsonPass::Collect(copies) => {
                if (secret || all_leaves || aws) && (!key || aws) {
                    copies.add(text);
                }
                if nested && !key {
                    if self.depth < MAX_EMBEDDED_DEPTH {
                        JsonScan::collect(text, self.depth + 1, all_leaves || secret, copies);
                    }
                } else if !nested {
                    copies.collect_text(text);
                }
            }
            JsonPass::Replace(matcher) => {
                let schema_key = key
                    && text.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                    && text
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
                let replacement: Option<String> = if nested && self.depth >= MAX_EMBEDDED_DEPTH {
                    Some(ENCODED_SECRET.to_owned())
                } else if aws {
                    Some(marker("aws-secret"))
                } else if nested && (secret || matcher.copies.values.contains(text)) {
                    Some(ENCODED_SECRET.to_owned())
                } else if nested && !key {
                    match JsonScan::replace(text, self.depth + 1, matcher) {
                        Cow::Borrowed(_) => None,
                        Cow::Owned(clean) => Some(clean),
                    }
                } else {
                    match matcher.text(text, schema_key) {
                        Cow::Borrowed(orig) => {
                            if secret && !known_marker(orig) && orig != ENCODED_SECRET {
                                Some(SECRET.to_owned())
                            } else {
                                None
                            }
                        }
                        Cow::Owned(clean) => {
                            if secret && !known_marker(&clean) && text != ENCODED_SECRET {
                                Some(SECRET.to_owned())
                            } else if clean != text {
                                Some(clean)
                            } else {
                                None
                            }
                        }
                    }
                };
                if let Some(clean) = replacement
                    && clean != text
                {
                    self.edits.push((start, self.pos, clean));
                }
            }
        }
    }

    fn value(&mut self, secret: bool, all_leaves: bool, pending_aws: &mut bool) {
        self.whitespace();
        let start = self.pos;
        let bytes = self.text.as_bytes();
        match bytes[start] {
            b'"' => {
                let (_, text) = self.string();
                let aws = *pending_aws && aws_secret(&text);
                *pending_aws = aws_id(&text);
                self.token(start, &text, false, secret, all_leaves, aws);
            }
            kind @ (b'{' | b'[') => {
                let first_edit = self.edits.len();
                let mut pending_aws = false;
                self.pos += 1;
                self.whitespace();
                while !b"}]".contains(&bytes[self.pos]) {
                    let mut labeled = false;
                    if kind == b'{' {
                        let (start, key) = self.string();
                        labeled = secret_name(&key);
                        self.token(start, &key, true, false, false, false);
                        self.whitespace();
                        self.pos += 1;
                    }
                    self.value(labeled, secret || all_leaves, &mut pending_aws);
                    self.whitespace();
                    if bytes[self.pos] != b',' {
                        break;
                    }
                    self.pos += 1;
                    self.whitespace();
                }
                self.pos += 1;
                if secret && matches!(self.pass, JsonPass::Replace(_)) {
                    self.edits.truncate(first_edit);
                    self.edits.push((start, self.pos, SECRET.to_owned()));
                }
            }
            _ => {
                self.pos += bytes[start..]
                    .iter()
                    .take_while(|b| !b" \r\t\n,}]".contains(b))
                    .count();
                let value = &self.text[start..self.pos];
                if matches!(value, "true" | "false" | "null") {
                    return;
                }
                match &mut self.pass {
                    JsonPass::Collect(copies) if secret || all_leaves => copies.add(value),
                    JsonPass::Replace(matcher)
                        if secret || matcher.copies.values.contains(value) =>
                    {
                        self.edits.push((start, self.pos, SECRET.to_owned()))
                    }
                    _ => {}
                }
            }
        }
    }
}

pub fn scrub(text: &str) -> String {
    let mut copies = CopySet::default();
    copies.collect(text);
    copies.matcher().scrub(text)
}

fn decoded_len(text: &str) -> usize {
    let chars = text.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    chars.saturating_sub(
        text.trim_end()
            .bytes()
            .rev()
            .take_while(|b| *b == b'=')
            .count(),
    ) * 3
        / 4
}

fn image(mime: &str, data: &str) -> String {
    let mime = if mime.starts_with("image/")
        && mime
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/+.-".contains(&b))
    {
        mime
    } else {
        "image/unknown"
    };
    format!("[image {mime} {}B]", decoded_len(data))
}

fn image_url(text: &str) -> Option<String> {
    let (header, data) = text.strip_prefix("data:image/")?.split_once(',')?;
    header
        .strip_suffix(";base64")
        .map(|mime| image(&format!("image/{mime}"), data))
}

/// Replace blobs before an adapter selects or flattens fields. Blob contents
/// never enter credential propagation, FTS, or a fingerprint.
pub(crate) fn omit_blobs(value: &mut Value) -> bool {
    omit_blobs_at(value, 0)
}

fn omit_blobs_at(value: &mut Value, depth: usize) -> bool {
    match value {
        Value::Object(map) => {
            let kind = map.get("type").and_then(Value::as_str).unwrap_or_default();
            let source = map.get("source").unwrap_or(&Value::Null);
            let url = map
                .get("image_url")
                .or_else(|| map.get("url"))
                .unwrap_or(&Value::Null);
            let image_block =
                matches!(kind, "image" | "input_image" | "image_url" | "output_image");
            let placeholder = if kind == "redacted_thinking" {
                Some("[omitted:thinking]".to_owned())
            } else if image_block {
                url.as_str()
                    .or_else(|| url["url"].as_str())
                    .and_then(image_url)
                    .or_else(|| {
                        source["data"]
                            .as_str()
                            .or_else(|| map.get("data").and_then(Value::as_str))
                            .map(|data| {
                                image(
                                    source["media_type"]
                                        .as_str()
                                        .or_else(|| map.get("mime_type").and_then(Value::as_str))
                                        .unwrap_or_default(),
                                    data,
                                )
                            })
                    })
            } else {
                None
            };
            if let Some(placeholder) = placeholder {
                *map = Map::from_iter([
                    ("type".into(), Value::from("text")),
                    ("text".into(), Value::from(placeholder)),
                ]);
                return true;
            }
            let mut omitted = false;
            let thinking = kind == "thinking";
            for (key, value) in map {
                if !value.is_null()
                    && (key == "encrypted_content"
                        || key == "thinking_signature"
                        || key == "signature" && thinking)
                {
                    let kind = if key == "encrypted_content" {
                        "encrypted_content"
                    } else {
                        "thinking-signature"
                    };
                    *value = Value::from(format!("[omitted:{kind}]"));
                    omitted = true;
                } else {
                    omitted |= omit_blobs_at(value, depth);
                }
            }
            omitted
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |found, item| omit_blobs_at(item, depth) | found),
        Value::String(text) => {
            if let Some(clean) = image_url(text) {
                *text = clean;
                true
            } else if text.trim_start().starts_with(['{', '['])
                && let Ok(mut inner) = serde_json::from_str::<Value>(text)
            {
                if depth >= MAX_EMBEDDED_DEPTH {
                    *text = ENCODED_SECRET.to_owned();
                    return true;
                }
                let omitted = omit_blobs_at(&mut inner, depth + 1);
                if omitted {
                    *text = inner.to_string();
                }
                omitted
            } else {
                false
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pem(kind: &str, payload: &str, complete: bool) -> String {
        let mut text = format!("-----BEGIN {kind}-----\n{payload}");
        if complete {
            text.push_str(&format!("\n-----END {kind}-----"));
        }
        text
    }

    #[test]
    fn omit_blobs_writes_back_the_embedded_depth_limit() {
        let blob = "U0VRUkVU";
        let mut value = json!({"type":"image","source":{"media_type":"image/png","data":blob}});
        for _ in 0..=MAX_EMBEDDED_DEPTH {
            value = Value::String(json!({"embedded": value}).to_string());
        }

        assert!(omit_blobs(&mut value));
        assert!(!value.to_string().contains(blob));
        for _ in 0..MAX_EMBEDDED_DEPTH {
            let embedded: Value = serde_json::from_str(value.as_str().unwrap()).unwrap();
            value = embedded["embedded"].clone();
        }
        assert_eq!(value, ENCODED_SECRET);
    }

    #[test]
    fn lore_provider_golden() {
        // Build credentials from conspicuously synthetic components. The
        // repository contains no usable or inline credential-shaped values.
        let letters = "abcdefghijklmnopqrstuvwxyz";
        let serial = format!("{letters}0123456789");
        let aws_id = format!("AKIA{}", "ABCDEFGHIJKLMNOP");
        let segment = format!("eyJ{}", &letters[..12]);
        let cases = [
            (pem("PRIVATE KEY", &"A".repeat(20), true), "private-key"),
            (
                pem("RSA PRIVATE KEY", &"B".repeat(20), false),
                "private-key",
            ),
            (
                "postgres://sample:generated-password@localhost/db".into(),
                "db-url-password",
            ),
            (format!("sk-ant-{letters}"), "anthropic"),
            (format!("sk-{letters}"), "openai"),
            (format!("ghp_{serial}"), "github"),
            (aws_id.clone(), "aws"),
            (
                "Authorization: Bearer TinySynthetics".into(),
                "authorization",
            ),
            ("Bearer ThisIsASyntheticBearer".into(), "bearer"),
            (format!("xoxb-{}-synthetic", "0123456789"), "slack"),
            (format!("glpat-{letters}"), "gitlab"),
            (format!("sk_test_{letters}"), "stripe"),
            (format!("AIza{serial}"), "google"),
            (format!("npm_{serial}"), "npm"),
            (format!("hf_{serial}"), "huggingface"),
            (format!("bcn_device_{}", "synthetic123"), "beacon"),
            (format!("{segment}.{segment}.{}", &letters[..12]), "jwt"),
            (
                format!("0x{}", "0123456789abcdef".repeat(4)),
                "evm-private-key",
            ),
        ];
        for (raw, kind) in cases {
            let clean = scrub(&raw);
            assert!(clean.contains(&marker(kind)), "{kind}: {clean}");
            assert_eq!(scrub(&clean), clean);
        }
        let aws_secret = format!("{serial}ABCD");
        let aws = scrub(&format!("{aws_id}:{aws_secret}"));
        assert_eq!(aws, "[LORE-REDACTED:aws]:[LORE-REDACTED:aws-secret]");
    }

    #[test]
    fn lore_copies_embedded_depth_and_truncated_tails() {
        let mut copies = CopySet::default();
        let fields = copies.scrub_all(&[
            "echo liveCheckKey-3333 accepted",
            r#"{"API_KEY":"liveCheckKey-3333"}"#,
            r#"{"output":"liveCheckKey-3333","input_tokens":48}"#,
        ]);
        assert_eq!(
            fields,
            [
                "echo [LORE-REDACTED:secret] accepted",
                r#"{"API_KEY":"[LORE-REDACTED:secret]"}"#,
                r#"{"output":"[LORE-REDACTED:secret]","input_tokens":48}"#,
            ]
        );
        assert_eq!(copies.redact_truncated_tail("safe liveChe"), "safe liveChe");
        assert_eq!(
            copies.redact_truncated_tail("safe liveChec"),
            format!("safe {SECRET}")
        );
        copies.collect(&format!("API_KEY={}", "aB3c".repeat(5000)));
        assert_eq!(
            copies.redact_truncated_tail(&format!("safe {}", "aB3c".repeat(3000))),
            format!("safe {SECRET}")
        );
        for depth in [8, 9] {
            let mut nested = r#"{"credentials":["synthetic-depth"]}"#.to_owned();
            for _ in 1..depth {
                nested = json!([nested]).to_string();
            }
            let input = json!({"arguments":nested,"output":"synthetic-depth"}).to_string();
            let decoded: Value = serde_json::from_str(&scrub(&input)).unwrap();
            assert_eq!(decoded["output"] == SECRET, depth == 8, "depth {depth}");
        }
        let duplicate =
            r#"{"token":"abcdef123456","token":"ijklmn789012","other":12345678901234567890}"#;
        assert_eq!(
            scrub(duplicate),
            r#"{"token":"[LORE-REDACTED:secret]","token":"[LORE-REDACTED:secret]","other":12345678901234567890}"#
        );
    }

    #[test]
    fn lore_label_and_schema_preservation() {
        let raw = r#"{"transcript_path":"/safe/trace.jsonl","nested":"{\"transcript_path\":\"transcript_path\"}","API_KEY":"transcript_path"}"#;
        let out = CopySet::default().scrub_all(&[raw]);
        assert_eq!(
            out[0],
            r#"{"transcript_path":"/safe/trace.jsonl","nested":"{\"transcript_path\":\"[LORE-REDACTED:secret]\"}","API_KEY":"[LORE-REDACTED:secret]"}"#
        );
        assert_eq!(
            scrub("input_tokens=48 token_type=ordinary"),
            "input_tokens=48 token_type=ordinary"
        );
        assert_eq!(
            scrub("- password: |\n    synthetic token words\n  repo: sample"),
            "- password: [LORE-REDACTED:secret]\n  repo: sample"
        );
        let raw = pem("PRIVATE KEY", "ABCDEFGHIJKLMNOPQRST", true) + "\nKeep this";
        assert_eq!(scrub(&raw), "[LORE-REDACTED:private-key]\nKeep this");
        let overlap = format!(
            "authorizatio{}npm_{}",
            "", "abcdefghijklmnopqrstuvwxyz0123456789"
        );
        assert_eq!(scrub(&overlap), "authorizatio[LORE-REDACTED:npm]");
        let nbsp = "\u{00a0}{\"password\":\"synthetic-secret-123\"}";
        assert!(!scrub(nbsp).contains("synthetic-secret-123"));
    }
}
