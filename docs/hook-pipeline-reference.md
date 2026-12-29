# Hook Pipeline and Plugin Reference

Lore integrates with Claude Code through two mechanisms. **Hooks** inject pattern context at key
moments during a session, and a **Model Context Protocol (MCP) server** exposes search and pattern
management as callable tools. The MCP server works with any MCP-compatible client, but the hook
integration is specific to Claude Code.

This document explains the hook lifecycle, the plugin structure, and how to tune injection
behaviour. For the full search pipeline internals, see the
[Search Mechanics Reference](search-mechanics.md). For configuration options, see the
[Configuration Reference](configuration.md).

## Hook Lifecycle

Hooks fire at four points during an agent session. Each hook invokes `lore hook`, which reads the
event payload from stdin and writes structured JSON to stdout.

| Event        | Output field        | Matcher             | Purpose                                                                     |
| ------------ | ------------------- | ------------------- | --------------------------------------------------------------------------- |
| SessionStart | `additionalContext` | All tools           | Primes the session with a pattern index and meta-instruction                |
| PreToolUse   | `additionalContext` | `Edit\|Write\|Bash` | Searches for relevant patterns and injects them before the tool runs        |
| PostToolUse  | `additionalContext` | `Bash`              | Searches for patterns related to Bash errors (non-zero exit code only)      |
| PostCompact  | _(none)_            | All tools           | Resets the per-session deduplication file; emits no hook output (see below) |

> **Why `additionalContext` for the first three events?** Claude Code routes
> `hookSpecificOutput.additionalContext` into the model's conversation as a system reminder. The
> alternate `systemMessage` envelope renders as a transient terminal chip and never reaches the
> model. SessionStart, PreToolUse, and PostToolUse all use `additionalContext` so their payloads
> seed or augment the agent's context.
>
> **Why does PostCompact emit nothing?** Claude Code rejects hook output for it, and the only
> alternative would be terminal noise the model never sees. See [PostCompact](#postcompact).

### SessionStart

Fires once at the beginning of every session. The hook creates (or truncates) the session
deduplication file, then returns an `additionalContext` payload containing:

- A meta-instruction telling the agent that patterns are injected automatically and should be
  followed as default conventions
- A `## Pinned conventions` section with the full body of every pattern tagged `universal` (omitted
  when no universal pattern qualifies). Patterns with an `applies_when` predicate are left out and
  inject on their first matching tool call instead. Bodies come from the index, not from disk
- A compact index listing every pattern by title and tags

This gives the agent awareness of the knowledge directory, full content for the always-on tier, and
title-only awareness for everything else.

### PreToolUse

Fires before every Edit, Write, or Bash tool invocation. This is the primary injection point. The
hook:

1. Extracts search terms from the tool input (file path, bash command, transcript context). It then
   infers the applicable language set from file extensions, marker filenames, directory hints, and
   bash command keywords
2. Searches the knowledge directory for matching patterns through three independently-ranked
   branches. A Full-Text Search (FTS) fallback covers patterns without a `language:` declaration. An
   FTS structural branch covers patterns whose declared `language:` intersects the inferred set. A
   vector branch oversample-and-filters by the same membership predicate. The three lists fuse via
   Reciprocal Rank Fusion (RRF) before partitioning the result into universal (uncapped, additive)
   and ranked (capped at `top_k`) slices. See
   [Structural Language Gate](search-mechanics.md#structural-language-gate) for the algorithmic
   detail.
3. Expands each slice independently to include sibling chunks from matched source files
4. **Predicate filter.** For every universal chunk that carries an `applies_when` predicate, the
   filter evaluates the predicate against the current call. Suppressed chunks are dropped before
   deduplication runs. They bypass the deduplication file entirely on both the read and the write
   side. A later call whose tool/command does match the predicate still injects the pattern.
   Universal chunks without a predicate, and all non-universal chunks, pass through unchanged. See
   [`applies_when`](pattern-authoring-guide.md#toolcommand-predicate-applies_when) in the pattern
   authoring guide for the predicate's authoring surface and semantics.
5. Routes the surviving slice through deduplication. Universal chunks without a predicate skip the
   deduplication check so they re-inject on every relevant tool call. Predicated universal chunks
   and non-universal chunks are filtered against the current store's entries. Every surfaced chunk
   is appended to the deduplication file so it remains a faithful injection log.
6. **Trace write.** The hook writes a trace record when tracing is enabled (either
   `[trace] enabled = true` in `lore.toml`, or `LORE_TRACE=1` in the environment). It appends one
   JSON Lines record to a per-session file under `$XDG_STATE_HOME/lore/traces/`. The record captures
   the call context, query, candidate set with scores, injected ids, and total duration. The
   candidate set covers every hit the relevance gate scored, including those it dropped, with their
   cosine similarity and keyword strength. A failed write is reported on stderr only with
   `LORE_DEBUG` set, and the hook returns its normal payload. `SessionStart`, `PostToolUse`, and
   `PostCompact` use the same slot (after their main decision, before return). Inspect the records
   with `lore trace why`.
7. Formats the results as imperative directives and returns them in `additionalContext`

The output format groups chunks by source file:

```
PROJECT CONVENTIONS (source: error-handling.md)
Apply these patterns when writing this code:

[full body text of each chunk from that source file]
```

### PostToolUse

Fires after Bash commands that exit with a non-zero status code. The hook extracts terms from the
stderr output and searches for patterns that might address the error. This is how lore surfaces
relevant conventions after a failure. For example, if a Bash command is blocked by permission
settings, lore can inject the pattern explaining the correct approach.

PostToolUse does not fire for successful commands or for non-Bash tools.

### PostCompact

Fires when the agent's context window is compressed (a natural event during long sessions). The hook
truncates the per-session deduplication file so subsequent PreToolUse calls re-inject patterns the
agent saw before compaction.

The handler produces no hook output. Claude Code's validator rejects `hookSpecificOutput` for
PostCompact, and the alternate `systemMessage` envelope would render as a long terminal chip that
never reaches the model. That is pure noise with no audience. Suppressing the output keeps the
terminal clean and is honest about the harness limitation.

The always-on pinned-conventions tier cannot be re-seeded after compaction with the channels
currently available. On-demand injection via PreToolUse continues to work.

The handler stays registered so it can emit output if Claude Code accepts `additionalContext` for
PostCompact.

## Engine and Adapter

The hook code is split between an agent-agnostic **engine** and a Claude-Code-specific **adapter**.
The split keeps query extraction, predicate evaluation, and pure-string helpers reusable for future
agent integrations (Cursor, opencode). It works without dragging Claude Code's `HookInput` shape
across the boundary.

- **`src/engine/`**: agent-agnostic engine module. Owns the `CallContext` struct (the minimal,
  pre-extracted view of a tool call: `tool_name`, `command`, `file_path`, `description`,
  `transcript_tail`) and the `applies_when` predicate evaluator. It also owns the smart-prefix
  matcher, `extract_query`, and the pure-string helpers (`language_from_bash`,
  `language_from_extension`, `filename_terms`, `clean_terms`, `split_into_words`, `truncate_str`).
  The engine performs no filesystem I/O. `tests/invariants.rs` enforces this with a static grep.
- **`src/hook.rs`**: Claude-Code-specific adapter. Owns `HookInput` deserialisation, the
  `HookInput::to_call_context()` conversion, the PreToolUse / SessionStart / PostCompact /
  PostToolUse handlers, the deduplication-file lifecycle, and the imperative-format output assembly.
  Filesystem I/O lives here, including the `validate_within_dir` containment check on
  `transcript_path` and the bounded transcript-tail read.

A future agent integration writes its own adapter (mapping its native event format into
`CallContext`), and calls the same engine functions unchanged.

### Eager transcript-tail read

`HookInput::to_call_context()` reads the transcript tail up front. When `transcript_path` is present
and validates against `$HOME`, the adapter reads up to the documented byte cap and stores the result
on the `CallContext`. The engine's `extract_query` then reads `cc.transcript_tail` directly without
touching the filesystem.

The `skip_agent` short-circuit for Explore and Plan subagents runs _before_ `to_call_context`, so
read-only subagents bypass the transcript read entirely. The eager read only fires on tool calls
that would otherwise reach the search pipeline.

## The One-Tool-Call Delay

Patterns injected via `additionalContext` in PreToolUse enter the agent's transcript alongside the
result of the tool execution. This happens after the agent has already decided its approach for that
tool call. This creates a one-call delay. The first Edit, Write, or Bash in a session executes
without the benefit of injected patterns, because the agent has not yet seen them.

From the second tool call onward, the patterns injected by the first hook are visible in the
transcript, and the agent follows them. This delay occurs once per session (and again after
PostCompact resets context). It is an architectural property of how `additionalContext` works in
Claude Code, not a bug.

## Subagent Behaviour

All agent types receive the pattern index from SessionStart. They know which patterns exist and
their tags. However, PreToolUse injection is skipped for Explore and Plan subagents because they are
read-only and do not edit files.

Sometimes a subagent needs to consult specific patterns, for example a Plan subagent drafting an
implementation approach. Prompt it to use the `search_patterns` MCP tool directly. The tool is
available to all agent types regardless of hook filtering.

## Session Deduplication

Lore tracks which patterns have already been injected within a session to avoid redundant injections
that waste context window space.

**Lifecycle:**

1. **SessionStart** creates or truncates the deduplication file at
   `lore-session-{fnv1a_hash(session_id)}` in the system temporary directory (`$TMPDIR` on macOS,
   typically `/tmp` on Linux)
2. **PreToolUse** reads the file to check which chunk IDs have been injected for the current store
   (each entry is a store hash and a chunk ID), filters them from the current results, then appends
   the entries injected in this call. Universal chunks without a predicate are never filtered
3. **PostCompact** truncates the file, allowing all patterns to be re-injected after context
   compression

The read-filter-write sequence is protected by an exclusive advisory file lock to prevent concurrent
hook invocations from losing writes.

**Important:** Deduplication is gated on file existence. If no SessionStart has run, for example
during manual `lore hook` invocations from the command line, the deduplication file does not exist.
Deduplication is skipped entirely in that case.

## Error Contract

The hook must never break the agent. `lore hook` catches all errors, logs them to stderr, and exits
with status code 0 regardless. If the search engine fails, if the knowledge directory is
unavailable, or if the deduplication file is locked, the hook exits without surfacing an error. The
agent continues unimpeded.

## Plugin Structure

The Claude Code plugin lives at `integrations/claude-code/` with this structure:

```
integrations/claude-code/
├── .claude-plugin/
│   └── plugin.json          # Plugin manifest: name, version, skill/MCP paths
├── hooks/
│   └── hooks.json           # Hook definitions for all four lifecycle events
├── mcp.json                 # MCP server configuration (stdio transport)
└── skills/
    ├── search/
    │   └── SKILL.md         # Manual search skill (user-invocable)
    └── coverage-check/
        └── SKILL.md         # Pattern vocabulary coverage audit (user-invocable)
```

### Plugin Manifest

`plugin.json` declares the plugin's identity and points to the skills directory and MCP
configuration:

```json
{
  "name": "lore",
  "version": "0.1.0",
  "description": "Deterministic coding convention injection via a searchable knowledge base",
  "skills": "./skills/",
  "mcpServers": "./mcp.json"
}
```

### Hook Configuration

Hooks are auto-loaded from `hooks/hooks.json` by convention. Do not reference them in `plugin.json`.
Doing so causes duplicate registration.

Each hook definition specifies the command, timeout, and an optional matcher:

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Edit|Write|Bash",
        "hooks": [
          {
            "type": "command",
            "command": "lore hook",
            "timeout": 10
          }
        ]
      }
    ]
  }
}
```

Hooks fork a fresh process for every event, so they always use the latest `lore` binary on `PATH`.
If you run `just install` to update the binary, hooks pick up the new version immediately. No
session restart is required.

### MCP Server

`mcp.json` configures the MCP server for stdio transport:

```json
{
  "lore": {
    "command": "lore",
    "args": ["serve"],
    "type": "stdio"
  }
}
```

Unlike hooks, the MCP server is a long-running process started when the session begins. After
updating the `lore` binary, the MCP server continues running the old version until the session is
restarted. If you run `just install`, you must exit and relaunch the agent session for MCP tools to
use the updated binary.

As of Claude Code 2.1.92, the `/reload-plugins` command refreshes hooks but does not restart MCP
server processes.

### Skills

Both skills are configured with `disable-model-invocation: true` because hooks already handle
automatic injection. Skills exist for explicit, user-initiated work only.

The `search` skill provides a user-invocable search command (`/search`) for manual pattern lookups.

The `coverage-check` skill (`/coverage-check <pattern-file-path>`) audits a draft pattern's
vocabulary coverage by automating the manual Vocabulary Coverage Technique from
`docs/pattern-authoring-guide.md`. It infers 3-6 synthetic tool calls an agent would plausibly issue
when the pattern applies. It pipes each call through the `lore extract-queries` subcommand to
materialise the exact FTS5 query the PreToolUse hook would inject.

It then runs those queries through `search_patterns` in parallel, and iterates on edit suggestions
until the surfaced query set is stable. The subcommand `lore extract-queries` is a thin wrapper
around the same `extract_query` logic the hook uses. As a result, the candidate queries are
byte-for-byte identical to what the runtime hook would synthesise for the same tool calls.

## Query Extraction from the Agent's Perspective

The hook reads different signals depending on the tool type:

| Tool        | Primary signal                              | Language detection                                  | Additional signals |
| ----------- | ------------------------------------------- | --------------------------------------------------- | ------------------ |
| Edit, Write | `file_path` → extension + filename terms    | From file extension                                 | Transcript tail    |
| Bash        | Selected `command` words plus `description` | From the full text of both fields (cargo, npm, pip) | Transcript tail    |
| Read        | `file_path`                                 | From file extension                                 | Transcript tail    |

The transcript tail (last user message, up to 200 bytes) provides supplementary context. It helps
when the tool input alone does not produce enough terms, for example when a Bash command contains
only short or stop-word terms.

Some messages in the transcript come from Claude Code rather than from you, such as the notice that
a background task has finished. Their words say nothing about the work in hand, so they are left
out. This covers messages that start, leading space aside, with `<task-notification`,
`<local-command`, `<system-reminder`, `Another Claude session` or `[Image:`. The hook does not look
for an earlier message instead.

A slash command contributes only the text you typed after it. For example, `/review error handling`
gives "error" and "handling".

### Words from a Shell Command

A command often names folders, files and values that say little about the task. The hook therefore
takes only the words that say what the command does:

1. A line continued with `\` is joined to the next one, unless it ends in a comment.
2. Heredoc bodies are left out. When the closing delimiter line is missing, the text is kept.
3. The rest is split into parts at `;`, `|`, `&`, newlines, parentheses and backticks. Quotes are
   not honoured, so a separator inside a quoted argument also starts a new part.
4. In each part, leading upper-case `KEY=value` settings are skipped. A part that then starts with
   `cd` gives nothing.
5. Each remaining part gives its program name without the path, its first two plain words and the
   names of its `--options`. A plain word contains only the letters `a` to `z` and `-`, and does not
   start with `-`.

Short options and all other words are ignored. For example,
`cd /srv/app && gh pr create --draft --body-file /tmp/notes.md` gives "gh", "pr", "create", "draft",
"body" and "file".

For the full details of term extraction, cleaning, and query assembly, see the
[Search Mechanics Reference](search-mechanics.md).

## Tuning Injection Behaviour

These settings control how aggressively lore injects patterns. Most live in `lore.toml` under the
`[search]` section; one is a CLI flag for rebuilding the index.

### Relevance Gate (`search.min_similarity` and related keys)

The gate also filters `lore search` and MCP `search_patterns`, which return up to three closest
candidates, marked as closest matches, when none passes. It scores each candidate twice. Similarity
is the cosine between the query vector and the chunk's stored vector. Keyword strength is the
negated BM25 score, where higher is stronger.

A chunk is injected when its similarity reaches `min_similarity` (default `0.61`). Universal chunks
use `min_similarity_universal`, which inherits `min_similarity`. A chunk whose keyword strength
reaches `keyword_override` (default `12.0`) is also injected, however low its similarity. Set it
above any keyword score, such as `1000`, to leave similarity as the only way in.

Without a query embedding, only keyword strength counts. This covers `hybrid = false` and an index
built with another model. A chunk then needs at least `min_keyword` (default `1.0`), universal
chunks included.

- **Raise** `min_similarity` to reduce noise; **lower** it to increase recall
- **Raise** `min_keyword` when text-only search injects on one generic word
- **Raise** `min_similarity_universal` to quiet universal patterns without touching ranked ones. It
  complements the [`applies_when`](pattern-authoring-guide.md#toolcommand-predicate-applies_when)
  predicate, which gates universals by tool and command

`LORE_DEBUG=1` prints one `gate:` line per candidate.

### Result Count (`search.top_k`)

Default: `5`. Controls the count of top results considered before sibling expansion and
deduplication.

More results mean more context injected per tool call. That increases the chance of surfacing a
relevant pattern but also consumes more of the agent's context window.

### Search Mode (`search.hybrid`)

Default: `true`. When enabled, lore combines FTS5 lexical search with vector search using Reciprocal
Rank Fusion. The vectors come from the embedding server.

Set to `false` to use FTS5 only. This is faster (no embedding server round-trip at query time) but
loses semantic matching. Patterns are found only through keyword overlap, not meaning.

### Force Re-Ingest (`lore ingest --force`)

After upgrading to a release that changes the index, or after changing the embedding model, run a
force re-ingest to rebuild the index from scratch:

```sh
lore ingest --force
```

This drops and recreates the FTS5 virtual table and embeds every file again. Without `--force`,
delta ingest processes files that have changed since the last ingestion and embeds chunks still
missing a vector. It does not recreate the table.

## Troubleshooting

### Patterns Are Not Surfacing

1. **Check the search engine directly:**

   ```sh
   lore search "your expected query terms" --top-k 5
   ```

   If the pattern does not appear, the issue is vocabulary coverage. See the
   [Pattern Authoring Guide](pattern-authoring-guide.md).

2. **Inspect the trace for that session:**

   ```sh
   lore trace why <session-id>
   lore trace why --recent 20 --event PreToolUse        # across all sessions
   lore trace why <session-id> --tool Edit --json | jq  # filter + structured
   ```

   Tracing must be enabled: either set `[trace] enabled = true` in `lore.toml` or run with
   `LORE_TRACE=1` in the environment. Each record captures the call context, extracted query, scored
   candidates (dropped ones included), the final injected set, and per-phase timings. Records
   persist across sessions and can be filtered with `--event`, `--tool`, `--agent`, and `--recent`.
   See [Per-Hook Trace Logging](configuration.md#per-hook-trace-logging) in the Configuration
   Reference for the full setup.

   This is the primary diagnostic for the question of why a pattern did not surface. It answers that
   question across an entire session, not only the call you happen to be watching live. The trace
   shows whether deduplication filtered the pattern, the relevance gate dropped it, or
   `applies_when` suppressed it. It also shows when nothing matched the query.

3. **Single-invocation real-time debug:**

   ```sh
   LORE_DEBUG=1 claude
   ```

   `LORE_DEBUG` writes ephemeral stderr output (prefixed `[lore debug]`). It is useful when you want
   to watch one hook fire in real time, but not for cross-session investigation. Reach for it when
   the trace output above is missing because tracing was not enabled at the time. It is also useful
   when you want to see live diagnostics from the hook adapter that do not land in trace records.

4. **Check deduplication:** If the pattern was injected earlier in the session, deduplication
   prevents re-injection. PostCompact resets deduplication, so patterns become available again after
   context compression. The trace record's `injected` array tells you exactly which chunks fired on
   each prior call.

### MCP Tools Are Stale After Binary Update

The MCP server is a long-running process. After `just install`, exit and relaunch the agent session.
As of Claude Code 2.1.92, `/reload-plugins` alone is not sufficient. It refreshes hooks but does not
restart MCP servers.

### Hook Errors

Hooks never surface errors to the agent. If something goes wrong, the hook exits with status 0
without noise. Check stderr output with `LORE_DEBUG=1` to diagnose hook failures.
