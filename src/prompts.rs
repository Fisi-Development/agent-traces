use crate::{
    adapters::t3::T3,
    context::Context,
    core::{self, Filters},
    util::{clip_ellipsis, micros_z, parse_ts, redact, s, truth},
};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

fn machine_prefix(text: &str) -> bool {
    let trimmed = text.trim_start();
    let trimmed = trimmed
        .strip_prefix("<user_request>")
        .map(|rest| rest.trim_start_matches([' ', '\t', '\r', '\n', '\x0c', '\x0b']))
        .unwrap_or(trimmed);
    let first = trimmed.lines().next().unwrap_or("");
    [
        "[telepathica]",
        "[agent-mailbox]",
        "[lookout-nudge]",
        "<task-notification>",
        "Delegated task \"",
        "Delegated task node:",
        "Delegated task thread:",
        "Delegated task finished. Read the result with task_status {",
        "Delegated tasks finished. Call task_status once per taskId in [",
        "<command-",
        "Base directory for this skill",
        "[harbor-launch v1 surface=",
        "[T3 Code: the agent in T3 thread ",
        "[T3 Code: this message came through T3 Code's tools",
        "[T3 Code: scheduled task ",
        "Note: the T3 server restarted, and this background work was cancelled",
        "Background command completed (exit ",
    ]
    .iter()
    .any(|prefix| first.starts_with(prefix))
        || t3_pull_request_watch(first)
}

fn t3_pull_request_watch(first: &str) -> bool {
    (first.starts_with("Update on pull request #") || first.starts_with("Pull request #"))
        && (first.contains("which T3 Code is watching for you")
            || first.contains("so T3 Code stopped watching it"))
}

// agent-guard runs its LLM classifier from this directory. On Windows it goes through the Codex
// app server, so the session carries no exec or SDK marker and only the cwd identifies it.
fn guard_classifier_cwd(cwd: &str) -> bool {
    cwd.replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .ends_with("/.agent-guard/llm-cwd")
}

fn redact_and_clip(text: &str, max_chars: usize) -> String {
    clip_ellipsis(&redact(text), max_chars)
}

const KEEP_END_GAP: &str = " […] ";

/// Clip like `redact_and_clip` but keep the end as well as the start: the question or options a
/// short reply answers usually close the agent turn. Head gets a third, tail the rest.
fn redact_and_clip_keeping_end(text: &str, max_chars: usize) -> String {
    let redacted = redact(text);
    let chars: Vec<char> = redacted.chars().collect();
    let gap = KEEP_END_GAP.chars().count();
    if chars.len() <= max_chars || max_chars < gap + 3 {
        return clip_ellipsis(&redacted, max_chars);
    }
    let head = (max_chars - gap) / 3;
    let tail = max_chars - gap - head;
    chars[..head].iter().collect::<String>()
        + KEEP_END_GAP
        + &chars[chars.len() - tail..].iter().collect::<String>()
}

pub fn collect(
    ctx: &Context,
    filters: &Filters,
    max_chars: usize,
    include_machine: bool,
    with_previous: bool,
) -> Result<Vec<Value>> {
    // Gather before filtering so a harness filter cannot hide its T3 provenance.
    core::gather(
        ctx,
        &Filters {
            since: filters.since,
            until: filters.until,
            subagents: include_machine,
            ..Default::default()
        },
    )?;
    let selected: Vec<_> = ctx
        .known_sessions
        .borrow()
        .iter()
        .filter(|row| {
            filters
                .harness
                .as_ref()
                .is_none_or(|hs| hs.split(',').any(|h| h == s(row, "harness")))
        })
        .filter(|row| {
            filters
                .since
                .is_none_or(|since| parse_ts(&row["updated"]).is_none_or(|t| t >= since))
        })
        .filter(|row| {
            filters
                .until
                .is_none_or(|until| parse_ts(&row["started"]).unwrap_or(ctx.now) <= until)
        })
        .cloned()
        .collect();
    let rows = if filters
        .harness
        .as_ref()
        .is_none_or(|hs| hs.split(',').any(|h| h == "t3"))
    {
        core::merge_t3(selected)
    } else {
        selected
    };
    let threads: HashMap<_, _> = ctx
        .known_sessions
        .borrow()
        .iter()
        .filter(|r| s(r, "harness") == "t3")
        .map(|r| (s(r, "id").to_owned(), r.clone()))
        .collect();
    let mut links = HashMap::new();
    for t in threads.values() {
        links.insert(
            (s(t, "provider").to_owned(), s(t, "provider_id").to_owned()),
            s(t, "id").to_owned(),
        );
    }
    for link in T3::prompt_links(ctx)? {
        let driver = match s(&link, "driver") {
            "claudeAgent" => "claude",
            d => d,
        };
        links.insert(
            (driver.to_owned(), s(&link, "native_id").to_owned()),
            s(&link, "thread_id").to_owned(),
        );
    }
    let mut seen_threads = HashSet::new();
    let mut output = vec![];
    for mut row in rows {
        let harness = s(&row, "harness").to_owned();
        if filters
            .harness
            .as_ref()
            .is_some_and(|hs| !hs.split(',').any(|h| h == harness))
            || filters
                .cwd
                .as_ref()
                .is_some_and(|cwd| !core::cwd_match(ctx, s(&row, "cwd"), cwd))
        {
            continue;
        }
        let thread_id = if harness == "t3" {
            Some(s(&row, "id").to_owned())
        } else {
            links
                .get(&(harness.clone(), s(&row, "id").to_owned()))
                .cloned()
        };
        let events = if let Some(id) = &thread_id {
            if !seen_threads.insert(id.clone()) {
                continue;
            }
            let Some(thread) = threads.get(id) else {
                continue;
            };
            row["t3_thread"] = json!(id);
            T3::prompt_messages(ctx, thread, with_previous)?
        } else {
            core::adapter(&harness)?.prompt_events(ctx, &row)?
        };
        let subagent = s(&row, "kind") == "subagent" || truth(&row["parent"]);
        let launched = s(&row, "kind") == "worker"
            || matches!(s(&row, "entrypoint"), "agent" | "delegate" | "telepathica")
            || matches!(s(&row, "originator"), "agent" | "delegate" | "telepathica");
        let classifier = guard_classifier_cwd(s(&row, "cwd"));
        let mut turn = 0;
        let mut previous = None;
        for event in events {
            if with_previous && event.role == "assistant" && !event.text.trim().is_empty() {
                previous = Some(event.text);
                continue;
            }
            let Some((text, excluded)) = event.user_turn else {
                continue;
            };
            let index = turn;
            turn += 1;
            let (classified, _) =
                crate::adapters::claude::classify_claude_text(&text, &Value::Null);
            let machine = excluded
                || (thread_id.is_none()
                    && (subagent
                        || classifier
                        || (index == 0 && launched)
                        || machine_prefix(&text)
                        || classified != "prompt"));
            if machine && !include_machine {
                continue;
            }
            let Some(time) = event.ts else {
                ctx.diagnostic(
                    "missing_prompt_time",
                    Some(&harness),
                    None,
                    format!("{} user turn {index} has no timestamp", core::address(&row)),
                );
                continue;
            };
            if filters.since.is_some_and(|since| time < since)
                || filters.until.is_some_and(|until| time > until)
            {
                continue;
            }
            let chars = text.chars().count();
            let clipped = redact_and_clip(&text, max_chars);
            let mut prompt = json!({"address":core::address(&row), "harness":harness, "host":core::local_host(),
                "time":micros_z(time), "cwd":row["cwd"],
                "t3_thread":thread_id, "turn":index, "origin":if machine { "machine" } else if thread_id.is_some() { "t3" } else { "heuristic" },
                "text":clipped,"chars":chars});
            if with_previous {
                prompt["previous"] = json!(
                    previous
                        .as_deref()
                        .map(|text| redact_and_clip_keeping_end(text, max_chars))
                );
            }
            output.push(prompt);
        }
    }
    output.sort_by(|a, b| {
        s(a, "time")
            .cmp(s(b, "time"))
            .then_with(|| s(a, "address").cmp(s(b, "address")))
            .then_with(|| a["turn"].as_u64().cmp(&b["turn"].as_u64()))
    });
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::guard_classifier_cwd;

    #[test]
    fn guard_classifier_cwd_matches_windows_and_unix_forms() {
        assert!(guard_classifier_cwd(r"\\?\C:\Users\u\.agent-guard\llm-cwd"));
        assert!(guard_classifier_cwd("/home/u/.agent-guard/llm-cwd/"));
        assert!(!guard_classifier_cwd("/home/u/git/agent-guard/llm-cwd"));
        assert!(!guard_classifier_cwd("/home/u/.agent-guard/llm-cwd/sub"));
        assert!(!guard_classifier_cwd(""));
    }
}
