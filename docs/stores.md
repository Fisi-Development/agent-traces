# Trace stores

`agent-traces t3 state THREAD --json` (0.2.10) reads the local
`.t3/userdata/statev2.sqlite` through the existing read-only WAL connection.
It selects an exact thread from `orchestration_v2_projection_threads`, reads
`branch` and `worktreePath` from its JSON payload, selects the highest-ordinal
run from `orchestration_v2_projection_runs`, and the latest `captured_at`
checkpoint from `orchestration_v2_projection_checkpoints`. The checkpoint
payload supplies `ref`; SQL columns supply status and identifiers. The three
queries share one snapshot. An absent checkpoint table or absent metadata
produces a null checkpoint; unsupported or unreadable stores are errors.
This command does not read messages, checkpoint file contents, or provider
credentials. It does not accept arbitrary SQL.

Surveyed 2026-09-23 on the author's machines; the counts and dates below come from that survey. `agent-traces where` shows the live state; this file records the formats and the traps. Open every SQLite store with `sqlite3 'file:/abs/path?mode=ro'` (sees WAL content, cannot write). A plain `cp` of a live db plus its `-wal` has produced a corrupt copy.

## Claude Code

- **Git operations.** A user record carrying a `tool_result` can also carry `toolUseResult.gitOperation`, written by Claude Code itself: `commit` (`sha`, an abbreviated 7-10 hex id; `kind`, `committed` or `amended`; optional `branch`), or `push`, `pr` or `branch`. Claude Code derives `commit` from the command's output (an echoed banner beside a `git commit` call yields one; `git commit -q` yields none), so it is evidence, not proof. `commit` reads it only from a record with exactly one `tool_result`; JSON of that shape pasted into transcript text is not this field (`docs/commit-evidence.md`).
- **Homes.** `CLAUDE_CONFIG_DIR` picks the home, so one machine can hold several (for example `~/.claude` plus a second home set by a wrapper launcher, or a T3 provider instance with its own home). When a home is split by copying `projects/`, the older sessions exist as byte-identical copies in both homes and later sessions are disjoint. The CLI lists each session once, from the fuller copy, and tags the other home.
- **Transcript.** `<home>/projects/<cwd-slug>/<session-uuid>.jsonl`. The slug replaces `/` and `.` with `-`, so it is lossy and starts with `-` (prefix paths with `./` or `--` in shell commands). The real `cwd` is on nearly every record.
- **Records.** `user`, `assistant` (one record per content block: `text`, `tool_use`, `thinking`), `system` (`compact_boundary`), `attachment` (hook output and delivered commands), `ai-title` / `custom-title`, `last-prompt` (`leafUuid`), `file-history-snapshot`, `cost-state`, `pr-link`, and more. There is no `summary` record type.
- **Mid-turn input.** `attachment.queued_command` carries the delivered `prompt`. Read it at the record timestamp, not at enqueue time. Queue operations are bookkeeping, not proof of delivery. Task notifications and peer messages are searchable notices, not human turns. File, skill and memory attachments are not prompts. `sync-db` marks Claude coverage partial for unreadable deliveries and unexpected prompt-bearing attachments. It keeps the count until the affected source is reparsed. Bump `PARSER_REVISION` when changing Claude event semantics so both local indexes replay unchanged transcripts without rotating event IDs.
- **Real prompts.** `promptSource` is `typed`, `sdk`, or `system` on newer records. Injected text arrives as user records: `<task-notification>`, `<local-command-*>`, `<system-reminder>` blocks, "Another Claude session sent a message", `isMeta`, `isCompactSummary`.
- **Subagents.** `<session-uuid>/subagents/agent-<agentId>.jsonl` plus `.meta.json` (`name`, `description`, `agentType`, `toolUseId`). Workflow-tool agents sit one level deeper in `subagents/workflows/wf_<id>/agent-<agentId>.jsonl` beside a `journal.jsonl`; together they outnumber top-level sessions. Records carry the parent's `sessionId` and `isSidechain: true`.
- **Compaction and resume.** Compaction writes `compact_boundary` plus an `isCompactSummary` user record in the same file; resume appends to the same file. Edits and resends create branches (several records sharing a `parentUuid`), so file order is not a single thread.
- **Liveness.** `<home>/sessions/<pid>.json` maps a running pid to `sessionId` and `cwd`.
- **Retention.** Claude Code deletes transcripts older than `cleanupPeriodDays`; raise it to keep history.
- **Traps.** `history.jsonl` logs only REPL-typed prompts (SDK, T3, and subagent prompts are absent) and its `paste-cache` pointers rot. `~/.claude.json` `projects[cwd].lastSessionId` gives the latest session for an exact cwd. Lone UTF-16 surrogates from truncated tool output can make a line unparseable; parse per line.

## Codex

- **Homes.** `CODEX_HOME` picks the home: `~/.codex` by default, plus any extra homes set by wrapper launchers or T3 provider instances. A home can be a symlink farm onto another, and a T3 instance's threads from before a `homePath` change stay in the old home.
- **Index of record.** `state_5.sqlite` table `threads`: `id`, `rollout_path`, `cwd`, `title` (the first user message unless renamed via `name`), `first_user_message`, `created_at`/`updated_at` (epoch seconds), `archived`, `source`, `thread_source`, `originator`, `model`, `git_branch`. Parent links: `thread_spawn_edges` for persona subagents; guardian and `agent_job` children only record `session_meta.payload.parent_thread_id` in their own rollout.
- **Rollout.** `sessions/YYYY/MM/DD/rollout-<ts>-<id>.jsonl` and flat `archived_sessions/` (archiving is not age-based; search both, or trust `threads.rollout_path`). Line 0 is `session_meta`. Content is `response_item` payloads: `message` (roles `user`, `assistant` with `phase` `commentary`/`final_answer`, `developer`), `function_call` / `custom_tool_call` (code mode: JavaScript calling `tools.exec_command({cmd: …})`, `tools.apply_patch`) and their `*_output`, `reasoning` (encrypted). `event_msg` carries `turn_aborted`; `compacted` marks compaction.
- **Compressed rollouts.** Codex may compress a rollout in place to `<name>.jsonl.zst`, a plain zstd stream with no dictionary, while `threads.rollout_path` keeps the `.jsonl` name. When the `.jsonl` is missing the CLI reads the `.zst` sibling, streaming every frame, so `show`, `find` and `tail` see the content; it also finds unindexed `.jsonl.zst` rollouts by id. Before 0.2.4 these sessions listed from the index but showed only a header.
- **Unindexed rollouts.** A rollout no home's `threads` table names (Codex never indexed it, or the home has no `state_5.sqlite`) lists as kind `unindexed`, with `updated` taken from the file's last write, so `ls` and `usage --since` see it as a lookup by id does. Its `parent_thread_id` makes it a subagent for `--subagents`. Before 0.4.11 listing read only the index.
- **Real prompts.** Every session injects boilerplate as `user` messages starting with `<` (`<environment_context>`, `<recommended_plugins>`, `<skill>`) or `# AGENTS.md instructions`; a raw grep for common words matches almost every rollout.
- **Workers.** `codex exec` delegated workers have `originator: codex_exec`, `source: exec`, usually a `worktrees/<slug>` cwd, one templated prompt, and a `=== FINAL REPORT ===` ending.
- **Traps.** `history.jsonl` stopped in April and `session_index.jsonl` lags by weeks. `thread_history_1.sqlite` `thread_items` is a camelCase cache of the same content (`userMessage`, `agentMessage`). `session_meta.payload.session_id` can name an earlier rollout. A forked subagent may carry its parent's history only inside a `compacted` record's `replacement_history`; the CLI does not search that copy.

## T3 Code

A single V2 lookup reads thread IDs and provider references first. It loads thread metadata and latest user message times only for matches. With several matches the query groups the selected messages once and keeps the same thread traversal as a listing. SQLite's unary `+` on the outer thread ID prevents the membership filter from reordering matches by index.

Since 0.5.32, a damaged V2 thread payload outside the lookup no longer makes `resolve --json --schema-version 1` report partial results (exit 3). With no other errors, the result can be a match (exit 0), no match (exit 1) or ambiguous (exit 4). List sessions to check unrelated payloads. A damaged provider reference can still affect any lookup because matching includes historical provider IDs. The V1 merge still reads all legacy sessions. The `usage` command with session IDs still loads the complete list once for the batch.

- **Stores.** Orchestrator v2 uses `~/.t3/userdata/statev2.sqlite`. If it contains `orchestration_v2_projection_threads`, the CLI reads v2 and adds threads from `state.sqlite` whose IDs are absent from v2. A v2 row takes precedence, including a deleted row. Otherwise the CLI reads v1 as before. `where` reports each file's undeleted thread count and newest `updated_at`. `~/.t3/userdata-v2` is an empty abandoned schema and `~/.t3/dev` a stale dev copy.
- **V2 tables.** `orchestration_v2_projection_threads` holds thread metadata, with `branch`, `worktreePath`, and `modelSelection` in `payload_json`. `projection_projects.workspace_root` supplies the cwd when there is no worktree. `orchestration_v2_projection_messages` holds user and assistant text in `payload_json.text`; the newest user message sets the session's update time. `orchestration_v2_projection_runs` supplies status: any preparing, starting, running, or waiting run means running; otherwise the highest-ordinal run supplies its status. `orchestration_v2_projection_turn_items` holds completed or failed tools and error items.
- **V2 provider mapping.** `orchestration_v2_projection_provider_threads.payload_json.nativeThreadRef.nativeId` is the provider session ID. The active provider thread supplies the ID and `driver`, with `claudeAgent` reported as `claude`. Without an active provider thread, the newest provider thread with a nonempty native ID supplies them. Resolution matches native ID prefixes across every provider thread the T3 thread has had.
- **V1 tables.** `projection_threads` (`thread_id`, `title`, `branch`, `worktree_path`, `model_selection_json.instanceId`), `projection_projects.workspace_root`, `projection_thread_messages` (full `text`, role `user`/`assistant`), `projection_thread_activities` (`tool.completed` payloads with tool input and result), `projection_turns` (checkpoint git refs `refs/t3/checkpoints/<base64 thread>/turn/<n>`).
- **V1 provider mapping.** `provider_session_runtime.resume_cursor_json`: Claude `resume`, Codex `threadId`, Grok and OpenCode `sessionId`. `projection_thread_sessions.provider_session_id` is always empty. The instance's home comes from `~/.t3/userdata/settings.json` `providerInstances.<id>.config.homePath` (empty means the provider default), and it has changed over time, so search every home by id.
- **Worktrees.** `~/.t3/worktrees/<repo>/<name>`; the provider records that path as its cwd, which changes the Claude slug.
- **Traps.** No sub-thread concept; subagents exist only inside the provider transcript. `clerk-tokens.json` and `cloud-auth-token.json` sit beside the db; name `state.sqlite` explicitly rather than globbing the directory.

## OpenCode

- **Store.** `~/.local/share/opencode/opencode.db`. `session_v2` (`id` `ses_…`, `parent_id`, `directory`, `title`, `model` JSON, `time_created`/`time_updated` epoch ms) and `session_message` (`session_id`, `seq`, `type` `user`/`assistant`/`synthetic`/`system`/`compaction`, `data` JSON). OpenCode 2.x (seen on 2.4.5) leaves assistant `data.content` empty and writes each part to `session_part` (`message_id` = `session_message.id`, `session_id`, `ordinal`, `type`, `call_id`, `time_created`, `data` JSON), ordered by message `seq` then `ordinal`. Older stores held the same blocks inline in `data.content`; the adapter reads parts when a message has them and the inline blocks otherwise. Block and part types: `text`, `reasoning`, `tool` (`id`, `name`, `state.input`, `state.content` as `[{type:"text",text}]`, `state.status` `completed`/`error`, `state.error` as `{type,message}` on 2.x).
- **Traps.** The `storage/` JSON tree stopped in April and the v1 `session`/`message`/`part` tables stopped on 2026-09-18; both are superseded (v1 sessions were migrated into `session_v2`). Skill text arrives under `data.skills`, separate from the prompt `data.text`.

## Grok Build

- **Store.** `~/.grok/sessions/<urlencoded cwd>/<session-id>/`: `summary.json` (`info.cwd`, `generated_title`, `current_model_id`, `head_branch`, `created_at`, `last_active_at`, `request_id` starting `t3-` when driven by T3) and `chat_history.jsonl` (`type` `system`/`user`/`assistant`/`tool_result`/`reasoning`). `prompt_history.jsonl` per cwd directory lists typed prompts.
- **Real prompts.** `type == "user"` with a non-null `prompt_index`; the text sits inside `<user_query>`. Other user records are injected rules, skills, and reminders.
- **Traps.** `session_search.sqlite` indexes a small stale fraction of sessions. Subagents run inline as `spawn_subagent` tool calls. `chat_history.jsonl` has no per-record timestamps; `events.jsonl` has timing.

## Antigravity

- **Homes.** Standalone CLI/IDE stores live at `~/.gemini/antigravity-cli` and `~/.gemini/antigravity`; T3 Code isolated profiles live at `~/.t3/userdata/providers/antigravity/<hash>/antigravity-acp`.
- **Metadata index.** `<home>/conversation_summaries.db` (WAL SQLite, read-only): table `conversation_summaries` (`conversation_id`, `title`, `preview`, `workspace_uris` as a JSON array of `file://` URIs, `last_modified_time`, `parent_conversation_id`, `status`).
- **Transcript.** `<home>/brain/<conversation_id>/.system_generated/logs/transcript.jsonl` (compact) alongside `transcript_full.jsonl` (untruncated). Records carry `step_index`, `source`, `type` (`USER_INPUT`, `PLANNER_RESPONSE`, `GENERIC`, `SYSTEM_MESSAGE`), `created_at`, `content`, `model`, `tool_calls`, `truncated_fields`, and token counts (`input_tokens`, `cache_read_tokens`, `output_tokens`, `thinking_tokens`). `find`, its index, and the `touched` prefilter prefer `transcript_full.jsonl` when present. `show` and `sync-db` expand truncated content and tool calls only when step index, type, source and creation time match. Sync replays the compact source when the full transcript appears, changes or disappears.
- **IDE coverage.** IDE conversations stored only in `<home>/conversations/*.pb` do not appear in session listings. `agent-traces where` reports how many `.pb` conversations lack a JSONL transcript.
- **Subagents.** Child conversations link to their parent via `parent_conversation_id` in `conversation_summaries`.
- **Freshness stamps.** The metadata cache and normalized sync share `traces_db::file_stamp`, `stamp_matches_clean`, and the two-second `racy_cutoff_ns` guard, so a recently written transcript is never treated as unchanged. Claude's formatted seconds-and-nanoseconds mtime string is a documented exception for its existing metadata cache format; changing that encoding would invalidate cached entries.

## Hermes

The CLI reads `$HERMES_HOME/state.db`, or `%LOCALAPPDATA%/hermes/state.db` on Windows and `~/.hermes/state.db` elsewhere. It probes `sessions` and `messages` for optional fields, including parent IDs, token totals, tool calls and result IDs. A session with `origin_json.imported_from` is represented by its source harness. Only the host storing a native Hermes transcript can return it.

## Stores without an adapter

- **Cursor** (last used May 2026). IDE chats: `~/Library/Application Support/Cursor/User/globalStorage/state.vscdb`, table `cursorDiskKV`, keys `composerData:<id>` (session) and `bubbleId:<id>:<bubble>` (messages); trust the embedded `createdAt`, not file mtimes. cursor-agent CLI: `~/.cursor/projects/*/agent-transcripts/*.jsonl`.
- **Gemini CLI** (last used May 2026). `~/.gemini/tmp/<slug-or-hash>/chats/session-*.json`; `~/.gemini/projects.json` maps registered cwds. Antigravity `.pb` files are undecoded.
- **Claude desktop.** `~/Library/Application Support/Claude/claude-code-sessions` and `local-agent-mode-sessions` hold metadata with a `cliSessionId` pointer into a Claude home; no message bodies.
- **context-mode.** `<home>/context-mode/sessions/*.db` per harness home: `session_meta`, `session_events` (`user_prompt` in full, `turn_end.last_assistant_message` truncated, decisions, findings). Session ids equal the harness ids; shard filenames are not unique across homes. The Codex sidecar stopped writing on 2026-09-03.
- **Empty or irrelevant.** Codex desktop app support dir (Chromium profile), Conductor (`session_messages` empty), CodexBar (quota only), Zed `threads.db` (empty), Warp (no local store).

## Find index

`find` over the `prompts` and `assistant` scopes reads `find-index-v4.sqlite` in
the cache directory (`AGENT_TRACES_CACHE`, default `~/.cache/agent-traces`)
instead of every indexed transcript. It is the tool's own file, safe to
delete. Table `files` records each transcript's path, harness, size, mtime in
nanoseconds, the byte offset after its last complete line, the SHA-256 of the
up to 4,096 bytes ending at that offset (`tail_hash`), a `mode`, and `issues`
(JSON pairs of record byte offset and diagnostic text). Invalid persisted
`issues` make a transcript stale: refresh rebuilds its rows, or the query scans
it raw when no refresh budget remains. When a
file's size or mtime changed, `append` mode reads only the new lines from the
offset if the file grew and the bytes ending at the offset still hash to
`tail_hash`; otherwise (same size with a new mtime, shrunk, a changed tail) the
file's rows are dropped and it is reindexed from byte 0, as is a compressed
(`.zst`) rollout, which is always `full`. An edit before the last 4 KB together
with growth goes undetected; transcripts are append-only. Every refresh also
drops the rows of stored transcripts whose file no longer exists. Older
databases and their SQLite sidecars are left intact so older binaries can keep
using them. V4 validates its sources independently and never imports older rows
as validated coverage. Table `events` is an FTS5 table with the
`trigram` tokenizer storing `body` (the lowercased event text), `path` and `role`
for `prompt`, `command` and `assistant` events. Every adapter turns a record into
events without carrying state across lines, so a tail parsed from an offset equals
the tail of a full parse; Claude's uuid dedup only removes duplicates and the
index keeps them, which a superset prefilter tolerates. Terms of three or more
characters match through the trigram index and shorter ones through `instr`.
Table `docs` (`id` equal to the `events` rowid, `path`, `ord` in file order,
`event` as the JSON of the adapter's event) is written and deleted in the same
transaction as `events`. A find scores a transcript the index holds current from
`docs`, without reading it, so corpus statistics cover every in-scope event.
`docs` also holds each row's `rec` (byte offset of its record) and `uuid`
(Claude only): reading a path keeps a row only if its uuid is empty or its `rec`
is the first one seen for that uuid, as the Claude adapter drops later records
with a seen uuid. `files.n_events` counts the stored events. The find falls back
to the transcript when the file's size or mtime differ from the stored ones, when
the `docs` rows read differ from `n_events`, or on any SQLite error. Hits are
ordered by BM25, so with the changed corpus statistics their order and the
`--hits N` cut can differ from the raw scan's; the set of hits does not, apart from the repeated-uuid case below, terms holding a character JSON escapes (a quote, a backslash, a newline), text that only lowercases to an ASCII term, and matches that exist only through the replacement character of an invalid UTF-8 byte. Case folding is
Unicode lowercasing in both paths. The raw scan's prefilters (`prefilter_candidates_multi`
in `src/search.rs`, `records` in `src/storage/jsonl.rs`) fold ASCII for an ASCII term; for a
term with a non-ASCII character the file prefilter keeps every file holding the term in any
simple case, its lowercase, its uppercase, a `\u` escape or U+0130 (the one character whose lowercase
expands), the line prefilter keeps lines holding a `\u` escape or whose lossily
decoded, Unicode-lowercased text contains the term, and the decoded event text decides the
hit. A term whose lowercase is ASCII stays on the byte prefilter, so non-ASCII text that
lowercases to ASCII (the Kelvin sign `K`) matches only through the index.
Claude records that repeat a uuid are deduplicated in both paths, keeping the first, but
not identically: the raw scan drops lines without a term before it checks uuids, so
which record claims a uuid depends on the query, and the index keeps the first stored
record whatever the query. The two differ only when records sharing a uuid differ in
content or kind (text, or `isMeta` and other records the index does not store);
copies from a resumed session are identical.

## Session usage

`usage ID...` reads full Claude and Codex transcripts and OpenCode token records without changing `ls` rows.
Claude assistant messages are deduplicated by `message.id` with the last record
winning, and synthetic messages are skipped. Usage includes input, cache reads,
cache creation and output tokens. Codex `event_msg` / `token_count` records supply
the last non-null `info.total_token_usage`; increases in its cumulative total
count API calls. Cached input is separated from input, and reasoning remains
part of output. A transcript with no usage records produces zero counts; a
missing transcript, an unsupported harness and a T3 thread without a provider
transcript report null counts with a note. Wall
time is the whole-second difference between the session row's start and update.

A Codex session can span several rollouts: a T3 restart continues it in
`rollout-<time>-<id>_<segment>.jsonl` and the index names only that file, and
archived or `.zst` copies can sit beside any of them. Usage, by id and over a
window, reads every rollout of the id in every home as one session and prints
one row for it, starting at its first rollout. Each file is parsed on its own;
a call is named by the cumulative `total_token_usage` after it together with
its `last_token_usage` (numbered within its file), so a copy, or a resumed file
that repeats a count under a new timestamp, adds nothing, and no copy has to be
chosen. A call whose record has no cumulative total is matched by its
`dedupe_key` alone. Before 0.5.22 `usage ID` read only the indexed rollout, and
a window read printed one row per rollout.

## Normalized database

`sync-db` writes scrubbed session metadata, events and their file, commit and skill references to `traces.sqlite` in the CLI cache. `--db PATH` selects another database. The first sync upgrades a version 1 store to version 2 and starts replaying available transcripts to recover skill loads. `--replay-budget-secs` limits replay per run (default 900 s). Once the budget expires, `sync-db` defers unchanged sources to later runs and reports their count as `replay_pending` per harness. New and changed sources still sync. `--full` ignores the budget. Watermarks and sessions are keyed by host: `AGENT_TRACES_HOST_ID` when set, else the machine name. On macOS that name is `scutil --get HostName`, else `<LocalHostName>.local`, so a network change does not fork the host and re-ingest every source. Only when both lookups fail does it fall back to the system hostname, which can be a network-assigned DHCP name. JSONL sources resume from a byte offset plus a SHA-256 of the preceding 4 KiB. A changed tail or changed mutable SQLite session replaces that source's rows in a transaction. T3 contributes thread metadata and relationships. Provider stores supply the transcript text.

The `source` column in `session_skills` distinguishes explicit skill calls (`tool`), adapter metadata (`adapter`), direct reads of a skill’s `SKILL.md` (`file_read`) and shell reads (`shell_read`). Reads attach to the successful result event. Explicit skill calls attach to the call event.

An external TOML file selected by `--scope-config PATH` or `AGENT_TRACES_SCOPE_CONFIG` supplies ordered `[[rule]]` tables. Each rule sets `scope` and can list case-insensitive regular expressions for `path`, `repo` and `branch`. The first rule with a match in any field wins. Without a configuration, the scope is `unknown`.

```toml
schema = 1
default = "unknown"

[[rule]]
scope = "personal"
path = ["^/work/sample/"]
```

`sql` accepts one read-only SELECT over the public projections. Use `mcp` and `traces_search` for FTS5 MATCH queries. The JSON SQL reply has `columns`, positional `rows` and `truncated`. The five MCP tool schemas are in [mcp-tools.json](../schemas/mcp-tools.json).

`export-delta` starts with a `header` record containing the wire schema version (1), starting cursor and local coverage. A `session_upsert` carries `session_id`, `session` and the host's `source_key`. Each `events_append` or `events_replace` carries `session_id`, `host` and `events`. Each event contains its file, commit and skill references. Each skill includes `source`. Older senders omit this field, which defaults to `tool`. Apply replacements to the given session and host in one transaction. Deduplicate replayed appends by `event_key`. Exported session IDs are harness-qualified. The final `cursor` record gives the next position. The cursor file advances after the output is written. Use one cursor per destination and keep the output until the consumer acknowledges it.

Relationship updates use `t3_alias` with a separately scoped `alias` object.
A single T3 thread can emit multiple `t3_alias` records.
Consumers upsert each alias by `(t3_thread_id, provider, native_session_id)`.
