//! Generated regressions against synthetic transcripts and output paths.
use agent_traces::{
    context::Context, core::ensure_output_path, model::Event, render::render_event,
};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const ID: &str = "render-property";
const START: &str = "2026-10-20T01:00:00Z";

fn session(home: &Path, records: &[Value]) {
    let dir = home.join(".claude/projects/synthetic");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{ID}.jsonl")),
        records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>(),
    )
    .unwrap();
}

fn cli(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-traces"));
    command
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGENT_TRACES_HOME", home)
        .env("AGENT_TRACES_CACHE", home.join("cache"))
        .env("AGENT_TRACES_OUT", home.join("out"))
        .env("AGENT_TRACES_NOW", "2026-10-20T01:05:00Z")
        .current_dir(home);
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command.output().unwrap()
}

fn prompt(text: &str) -> Value {
    json!({"type":"user", "timestamp":START, "cwd":"/synthetic", "message":{"content":text}})
}

fn body(size: usize, tail: &str) -> String {
    format!("{}\n{tail}", "x".repeat(size))
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 12,
        rng_seed: RngSeed::Fixed(403281),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    // Property: traces.render.full-results
    #[test]
    fn full_results_preserve_multiline_bodies(size in 301usize..700, error in any::<bool>()) {
        let text = body(size, "result-tail");
        let mut event = Event::new("result", text.clone(), None);
        event.error = error;
        prop_assert!(render_event(&event, true, true).contains(&text), "full result body was clipped");
        prop_assert!(!render_event(&event, false, true).contains("result-tail"));
    }

    // Property: traces.render.full-tool-input
    #[test]
    fn full_tool_inputs_preserve_multiline_commands(size in 401usize..800) {
        let text = body(size, "command-tail");
        let mut event = Event::new("tool", "", None);
        event.name = Some("Bash".to_owned());
        event.input = Some(json!({"command": text}));
        prop_assert!(render_event(&event, true, false).contains(&text), "full tool input was clipped");
        prop_assert!(!render_event(&event, false, false).contains("command-tail"));
    }

    // Property: traces.render.notice-context
    #[test]
    fn full_notices_preserve_original_context(size in 301usize..700, suffix in "[a-z]{1,12}") {
        let tail = format!("original user context {suffix}");
        let text = body(size, &tail);
        let event = Event::new("notice", text.clone(), None);
        prop_assert!(render_event(&event, true, false).contains(&text), "notice context absent");
        let compact = render_event(&event, false, false);
        prop_assert!(compact.contains("[notice]") && !compact.contains(&tail));
    }

    // Property: traces.render.scratch-output
    #[test]
    fn scratch_output_is_writable_but_neighboring_store_is_protected(task in "[a-z]{1,12}") {
        let temp = tempfile::tempdir().unwrap();
        let mut context = Context::from_env();
        context.home = temp.path().to_owned();
        let scratch = temp.path().join(".t3/scratch").join(&task);
        let store = temp.path().join(".t3/userdata").join(&task);
        fs::create_dir_all(&scratch).unwrap();
        fs::create_dir_all(&store).unwrap();
        let artifact = scratch.join("render.md");
        prop_assert!(ensure_output_path(&context, &artifact).is_ok(), "scratch output refused");
        prop_assert!(ensure_output_path(&context, &store.join("render.md")).is_err());
        context.protect_source(&scratch.join("source.jsonl"));
        prop_assert!(ensure_output_path(&context, &artifact).is_err());
    }

    // Property: traces.render.spill-last-line
    #[test]
    fn spilled_show_ends_with_a_readable_artifact_path(size in 20001usize..24000) {
        let home = tempfile::tempdir().unwrap();
        let text = body(size, "artifact-tail");
        session(home.path(), &[prompt(&text)]);
        let output = cli(home.path(), &["show", ID, "--full"]);
        prop_assert!(output.status.success(), "show failed: {}", String::from_utf8_lossy(&output.stderr));
        let stdout = String::from_utf8(output.stdout).unwrap();
        let last = stdout.trim_end().lines().last().unwrap_or_default();
        let Some((_, path)) = last.strip_prefix("Full render (").and_then(|line| line.split_once(" chars): ")) else {
            return Err(TestCaseError::fail("last stdout line did not identify the full render"));
        };
        let path = PathBuf::from(path);
        prop_assert!(path.starts_with(home.path().join("out")) || path.starts_with(fs::canonicalize(home.path().join("out")).unwrap()));
        prop_assert!(fs::read_to_string(path).unwrap().replace("\r\n", "\n").contains(&text));
    }

    // Property: traces.render.correction-punctuation
    #[test]
    fn corrections_with_typographic_punctuation_are_counted(suffix in "[a-z]{1,10}", kind in 0u8..2) {
        let home = tempfile::tempdir().unwrap();
        let text = if kind == 0 { format!("You’re ignoring the {suffix}") } else { format!("{suffix} still broken :(") };
        session(home.path(), &[prompt("Begin work"), prompt(&text), prompt("Did you pass the tests?")]);
        let output = cli(home.path(), &["failures", "--json", "--min", "0"]);
        prop_assert!(output.status.success(), "failures command failed: {}", String::from_utf8_lossy(&output.stderr));
        let stdout = String::from_utf8(output.stdout).unwrap();
        let row: Value = serde_json::from_str(stdout.lines().next().unwrap_or("null")).unwrap();
        prop_assert_eq!(row.get("corrections").and_then(Value::as_u64), Some(1), "expected one correction");
    }

    // Property: traces.render.session-usage
    #[test]
    fn session_usage_shows_observed_tokens_calls_and_elapsed_time(input in 1u64..100, output in 1u64..100, seconds in 1u64..60) {
        let home = tempfile::tempdir().unwrap();
        session(home.path(), &[prompt("Begin work"), json!({
            "type":"assistant", "timestamp":format!("2026-10-20T01:00:{seconds:02}Z"),
            "message":{"id":"msg-fixture", "model":"fixture-model",
                "content":[{"type":"tool_use", "id":"call-fixture", "name":"Read"}],
                "usage":{"input_tokens":input, "output_tokens":output}}
        })]);
        let rendered = cli(home.path(), &["usage", ID, "--json"]);
        prop_assert!(rendered.status.success(), "usage command failed: {}", String::from_utf8_lossy(&rendered.stderr));
        let row: Value = serde_json::from_slice(&rendered.stdout).unwrap();
        prop_assert_eq!(&row["input_tokens"], &json!(input));
        prop_assert_eq!(&row["output_tokens"], &json!(output));
        prop_assert_eq!(&row["total_tokens"], &json!(input + output));
        prop_assert_eq!(&row["calls"], &json!(1));
        prop_assert_eq!(&row["wall_s"], &json!(seconds));
    }
}
