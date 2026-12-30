const EXPECTED_ROSTER: [&str; 7] = [
    "claude code",
    "codex",
    "t3 code",
    "opencode",
    "grok",
    "antigravity",
    "hermes",
];

fn parse_roster(label: &str, text: &str, start: &str, end: &str) -> Vec<String> {
    let list = text
        .split_once(start)
        .unwrap_or_else(|| panic!("{label}: missing adapter list"))
        .1
        .split_once(end)
        .unwrap_or_else(|| panic!("{label}: unterminated adapter list"))
        .0;
    let normalized = list
        .replace("\r\n", " ")
        .replace('\n', " ")
        .to_lowercase()
        .replace(" and ", ",");
    normalized
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn roster_errors(label: &str, parsed: &[String], expected: &[&str]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for name in parsed {
        if !seen.insert(name.as_str()) {
            errors.push(format!("{label}: duplicate harness {name}"));
        }
        if !expected.contains(&name.as_str()) {
            errors.push(format!("{label}: unknown harness {name}"));
        }
    }
    for name in expected {
        if !seen.contains(name) {
            errors.push(format!("{label}: omit expected harness {name}"));
        }
    }
    errors
}

#[test]
fn registered_adapters_are_covered_by_expected_roster() {
    let registered: std::collections::BTreeSet<String> = agent_traces::core::harnesses()
        .into_iter()
        .map(|harness| match harness {
            "t3" => "t3 code".to_owned(),
            other => agent_traces::core::display_name(other).to_lowercase(),
        })
        .collect();
    let expected: std::collections::BTreeSet<String> =
        EXPECTED_ROSTER.into_iter().map(str::to_owned).collect();
    assert_eq!(
        registered, expected,
        "expected roster must match registered adapter display names"
    );
}

#[test]
fn documented_harnesses_match_registered_adapters() {
    let docs = [
        (
            "docs/architecture.md",
            include_str!("../docs/architecture.md"),
            "adapters are ",
            ".",
        ),
        (
            "README.md",
            include_str!("../README.md"),
            "sessions across ",
            " with ",
        ),
    ];
    for (label, text, start, end) in docs {
        let parsed = parse_roster(label, text, start, end);
        let errors = roster_errors(label, &parsed, &EXPECTED_ROSTER);
        assert!(errors.is_empty(), "{}", errors.join("; "));
    }
}

#[test]
fn roster_check_rejects_stale_duplicate_and_missing_names() {
    let stale = parse_roster(
        "stale",
        "adapters are Claude Code, Codex, T3 Code, OpenCode, Grok, Antigravity, Hermes, and Windsurf.",
        "adapters are ",
        ".",
    );
    let stale_errors = roster_errors("stale", &stale, &EXPECTED_ROSTER);
    assert_eq!(stale_errors, vec!["stale: unknown harness windsurf"]);

    let duplicate = parse_roster(
        "duplicate",
        "adapters are Claude Code, Codex, Codex, T3 Code, OpenCode, Grok, Antigravity, Hermes.",
        "adapters are ",
        ".",
    );
    let duplicate_errors = roster_errors("duplicate", &duplicate, &EXPECTED_ROSTER);
    assert_eq!(duplicate_errors, vec!["duplicate: duplicate harness codex"]);

    let missing = parse_roster(
        "missing",
        "adapters are Claude Code, Codex, T3 Code, OpenCode, Grok, Antigravity.",
        "adapters are ",
        ".",
    );
    let missing_errors = roster_errors("missing", &missing, &EXPECTED_ROSTER);
    assert_eq!(
        missing_errors,
        vec!["missing: omit expected harness hermes"]
    );
}

#[test]
fn wrapped_roster_reads_the_same_with_lf_and_crlf() {
    let lf = "adapters are Claude Code, Codex, T3 Code,\nOpenCode, Grok, Antigravity, and\nHermes.";
    let crlf = lf.replace('\n', "\r\n");
    for (label, text) in [("lf", lf), ("crlf", crlf.as_str())] {
        let parsed = parse_roster(label, text, "adapters are ", ".");
        assert_eq!(parsed, EXPECTED_ROSTER, "{label}");
    }
}
