# Configuration Reference

Lore is configured through a TOML file, environment variables, and CLI flags. This document is the
complete reference for all available options.

To upgrade from 0.6.0, remove `min_relevance` and `min_relevance_universal` from the `[search]`
table, then run `lore ingest --force`. Lore refuses to load a configuration that still sets either
key and names it. On an index built by 0.6.0 it refuses to search and tells you to run
`lore ingest --force`.

For guidance on tuning search and injection behaviour, see the
[Hook Pipeline and Plugin Reference](hook-pipeline-reference.md).

## Configuration File

The configuration file is `lore.toml`, created by `lore init`. Its default location follows the XDG
Base Directory Specification (see [File Paths](#file-paths) below). `lore status` reports a
configuration file it cannot read or parse.

### Complete Example

```toml
knowledge_dir = "/path/to/your/patterns"
database = "/path/to/lore/knowledge.db"
bind = "localhost:3100"

[ollama]
host = "http://127.0.0.1:11434"
model = "nomic-embed-text"

[search]
hybrid = true
top_k = 5
min_similarity = 0.61
min_keyword = 1.0
keyword_override = 12.0

[chunking]
strategy = "heading"
max_tokens = 1024

[trace]
enabled = false
retain_days = 30
gzip_older_than_days = 7
include_full_command = false
include_transcript_tail = false

[git]
inbox_branch_prefix = "inbox/"
```

## Field Reference

### Top-Level Fields

| Field           | Type   | Required | Default            | Description                                                                                                                 |
| --------------- | ------ | -------- | ------------------ | --------------------------------------------------------------------------------------------------------------------------- |
| `knowledge_dir` | path   | Yes      | Set by `lore init` | Directory containing your markdown pattern files. A git repository is recommended; see [Git Integration](#git-integration). |
| `database`      | path   | Yes      | Set by `lore init` | Path to the SQLite database file. This is a derived artefact, safe to delete and rebuild with `lore ingest --force`.        |
| `bind`          | string | Yes      | `"localhost:3100"` | Bind address for a future TCP transport (not yet implemented; the Model Context Protocol (MCP) transport uses stdio).       |

Only files under `knowledge_dir` with a `.md` or `.markdown` extension are ingested. Other files
(`.txt`, `.mdx`, `.rst`, and similar) are skipped without a warning, so they do not appear in search
results. This filter applies to both full and delta (git-based) ingest. For delta ingest, renaming a
file across the extension boundary, such as `.md` renamed to `.txt`, is treated as a deletion.

### `[ollama]` Section

| Field        | Type                | Default                    | Description                                                                                                                                                                         |
| ------------ | ------------------- | -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `host`       | string              | `"http://127.0.0.1:11434"` | Ollama API endpoint. Change if Ollama runs on a different port or host. It holds no query or fragment.                                                                              |
| `model`      | string              | `"nomic-embed-text"`       | Embedding model name. Must be available in Ollama. Other options include `mxbai-embed-large` (1024 dimensions) and `snowflake-arctic-embed2` (1024 dimensions).                     |
| `dimensions` | `"auto"` or integer | `"auto"`                   | `"auto"` (omitted on save) takes the model's width. An integer is a check, never sent to Ollama: a model of another width stops ingest with exit 1, naming both widths and the fix. |

### `[embedding]` Section

This section points lore at an OpenAI-compatible embedding server, such as `llama-server`, in place
of Ollama. A configuration needs either an `[ollama]` or an `[embedding]` table. With both, lore
uses `[embedding]` and ignores `[ollama]`. [Embedding Servers](embedding-servers.md) sets one up.

| Field                               | Type                | Default  | Description                                                                                                                                                                                                                   |
| ----------------------------------- | ------------------- | -------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `provider`                          | string              | required | Must be `"openai-compatible"`.                                                                                                                                                                                                |
| `url`                               | string              | required | Base URL of the server's API, such as `"http://127.0.0.1:8080/v1"`. Lore sends `POST {url}/embeddings` and checks the server with `GET {url}/models`. It starts with `http://` or `https://`, and holds no query or fragment. |
| `model`                             | string              | required | Model name sent with each request.                                                                                                                                                                                            |
| `api_key_environment_variable_name` | string              | unset    | Name of the environment variable that holds the API key. Lore sends the key as `Authorization: Bearer <key>` when the variable is set and not empty.                                                                          |
| `dimensions`                        | `"auto"` or integer | `"auto"` | As in `[ollama]`: an integer is a check, never sent to the server. A model that returns another number of dimensions stops ingest with exit 1.                                                                                |

### `[search]` Section

| Field                      | Type           | Default | Description                                                                                                                                                                                      |
| -------------------------- | -------------- | ------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `hybrid`                   | bool           | `true`  | Enable hybrid search (FTS5 + vector via the embedding server). Set to `false` for FTS5-only search, which is faster but lacks semantic matching.                                                 |
| `top_k`                    | integer        | `5`     | Number of top results to consider before sibling expansion and deduplication. Higher values inject more context per tool call.                                                                   |
| `min_similarity`           | float          | `0.61`  | Gate: lowest cosine similarity between the query and a chunk's stored vector for the chunk to pass. The hook, `lore search` and MCP `search_patterns` share the gate.                            |
| `min_similarity_universal` | optional float | unset   | The same floor for universal chunks. Inherits `min_similarity`.                                                                                                                                  |
| `min_keyword`              | float          | `1.0`   | Hook gate without a query embedding: lowest keyword strength (negated BM25) a chunk needs, universal chunks included.                                                                            |
| `keyword_override`         | optional float | `12.0`  | With a query embedding, a chunk whose keyword strength reaches this is injected whatever its similarity. Set it above any keyword score, such as `1000`, to leave similarity as the only way in. |

### `[chunking]` Section

| Field        | Type    | Default     | Description                                                                                                                                                                                                                                                            |
| ------------ | ------- | ----------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `strategy`   | string  | `"heading"` | Chunking strategy. Only `"heading"` is implemented, which splits markdown files on headings (`#` through `######`).                                                                                                                                                    |
| `max_tokens` | integer | `1024`      | Lore does not split sections by tokens. An OpenAI-compatible embedding server gets at most `max_tokens × 3` characters of each section. If `llama-server` rejects that as too long, lore tries once more with `max_tokens × 2` characters. Ollama gets whole sections. |

### `[trace]` Section

Per-hook trace logging is disabled by default. Enable it persistently here, or per-process via the
`LORE_TRACE` environment variable. See [Per-Hook Trace Logging](#per-hook-trace-logging) below for
the wider feature context: privacy posture, maintenance behaviour, and the trace directory location.

| Field                     | Type    | Default | Description                                                                                                                                                                                                                                                                                                                                                                                                                |
| ------------------------- | ------- | ------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `enabled`                 | bool    | `false` | Master switch for per-hook trace logging. `LORE_TRACE=1` / `LORE_TRACE=0` overrides this value for a single process.                                                                                                                                                                                                                                                                                                       |
| `retain_days`             | integer | `30`    | Trace files older than this number of days are deleted on the next maintenance pass. Set to `0` to disable deletion entirely.                                                                                                                                                                                                                                                                                              |
| `gzip_older_than_days`    | integer | `7`     | Trace files older than this number of days are gzipped in place. Set to `0` to disable compression. Must be less than or equal to `retain_days` to be meaningful.                                                                                                                                                                                                                                                          |
| `include_full_command`    | bool    | `false` | When `true`, captures the full Bash command body in each trace record. Default redaction stores only the first whitespace-delimited head (e.g. `git` rather than `git push origin --force-with-lease`).                                                                                                                                                                                                                    |
| `include_transcript_tail` | bool    | `false` | When `true`, includes the last user message from the session transcript. Some messages that Claude Code writes itself are left out, and a slash command is reduced to the text typed after it. The [hook pipeline reference](hook-pipeline-reference.md#query-extraction-from-the-agents-perspective) describes both rules. Privacy-sensitive: surfaces in the `lore status` Trace block as an audit warning when enabled. |

### `[git]` Section (Optional)

This section is optional. When present, it enables the inbox branch workflow for pattern submissions
via MCP tools.

| Field                 | Type   | Default | Description                                                                                                                                                                      |
| --------------------- | ------ | ------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `inbox_branch_prefix` | string | unset   | Branch name prefix for per-submission branches created by `add_pattern`, `update_pattern`, and `append_to_pattern`. Each submission creates a branch like `inbox/pattern-title`. |

When the `[git]` section is absent, MCP write operations commit directly to the current branch. They
skip the commit entirely if the knowledge directory is not a git repository. See
[Git Integration](#git-integration) below for the full picture.

## Git Integration

Lore works with or without git, but several features depend on the knowledge directory being a git
repository. A git repository is strongly recommended, and is the assumed default throughout this
documentation.

### What works without git

- `lore init`: initialises the configuration and runs a full ingest against a plain directory
- `lore ingest`: runs a full re-index on every invocation and prints
  `Not a git repository — running full ingest`
- `lore search`: unaffected; searches the local database
- MCP write tools (`add_pattern`, `update_pattern`, `append_to_pattern`): files are written to disk
  and indexed in SQLite, but are not committed. The returned `WriteResult` reflects this.

### What degrades or breaks without git

- **Delta ingest is unavailable.** Every `lore ingest` re-reads and re-embeds every markdown file in
  the knowledge directory. On a large corpus this is slower and multiplies the number of embedding
  calls. Delta ingest uses `git diff` against the last ingested commit SHA. Without git, there is no
  baseline to diff against. `lore ingest --force` is the equivalent rebuild path inside a git
  repository when the database needs to be regenerated from scratch.
- **Inbox branch workflow breaks.** Setting `[git] inbox_branch_prefix` in `lore.toml` causes
  `add_pattern`, `update_pattern`, and `append_to_pattern` to fail, because these commands call
  `git` unconditionally to create and push per-submission branches. Omit the `[git]` section
  entirely when the knowledge directory is not a git repository.
- **No version history.** Without commits there is no `git log`, no `git blame`, and no way to roll
  back a bad edit. There is also no way to review a diff of what changed. Patterns exist only as the
  current file contents on disk.

### Recommended setup

Initialise the knowledge directory as a git repository before running `lore init`:

```sh
cd ~/my-patterns
git init
lore init --repo ~/my-patterns
```

This enables delta ingest from the first run and preserves a full history of every pattern change. A
remote is not required. Lore's ingest and search features work entirely against the local
repository. Add a remote later if you want the inbox branch workflow or off-machine backup.

## `.loreignore`

A `.loreignore` file at the root of your `knowledge_dir` specifies markdown files that should be
excluded from indexing. The syntax is identical to `.gitignore`:

```text
README.md
CONTRIBUTING.md
LICENSE
.github/
drafts/
**/*.draft.md
!drafts/important.md
```

### Supported pattern syntax

| Pattern         | Matches                                                              |
| --------------- | -------------------------------------------------------------------- |
| `README.md`     | A bare filename in any directory                                     |
| `docs/`         | A directory and everything inside it (trailing slash is significant) |
| `*.txt`         | All `.txt` files                                                     |
| `**/*.draft.md` | Recursive glob: matches in any subdirectory                          |
| `/top.md`       | Anchored: only matches at the repository root                        |
| `# comment`     | Comment line, ignored                                                |
| `!important.md` | Negation: un-ignores a file matched by an earlier pattern            |

Patterns without a slash match in any subdirectory; patterns with a slash are anchored to the
repository root.

### Behaviour

- **Opt-in:** Without a `.loreignore` file, every markdown file in the repository is indexed.
- **Root only:** Lore reads `.loreignore` from `knowledge_dir` only. Nested files in subdirectories
  are not supported.
- **Cumulative reconciliation:** When `.loreignore` changes, the next ingest detects the change via
  a content hash and reconciles the database in both directions. Files that now match an exclusion
  are removed; files that stop matching an exclusion are re-indexed automatically. Deleting
  `.loreignore` re-indexes every file that had been excluded.
- **Bounded read:** `.loreignore` is limited to 64 KiB. Files exceeding this limit are rejected with
  a warning to stderr, and no filtering is applied.
- **Malformed patterns:** Invalid glob syntax in a single line emits a warning to stderr; other
  valid patterns continue to apply.
- **All files excluded:** When every `.md` file under `knowledge_dir` matches a `.loreignore`
  pattern, `lore ingest` and `lore serve` print a warning to stderr. Both exit `0` with an empty
  index. The same effective-empty signal fires when `knowledge_dir` is itself empty or does not
  exist on disk. In those cases, the warning names the missing or empty path so the recovery action
  is unambiguous. `lore status` surfaces the same state on its `Scan set:` line, and the MCP
  `lore_status` tool reports `empty_knowledge_dir` and `knowledge_dir_status` (`"populated"`,
  `"empty"` or `"missing"`).

### Debug output

Set `LORE_DEBUG=1` to see which files are skipped, which patterns matched them, and the per-source
checks performed during reconciliation. Both removals and re-indexes are logged.

## Environment Variables

| Variable          | Purpose                                           | Values                                                          | Notes                                                                                                                                                                                                                                                                                                            |
| ----------------- | ------------------------------------------------- | --------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `LORE_DEBUG`      | Enable verbose debug logging                      | `1`, `true`, or `yes` to enable                                 | Output writes to stderr with `[lore debug]` prefix. The value is read once on first check and cached for the process lifetime.                                                                                                                                                                                   |
| `LORE_TRACE`      | Override the `[trace] enabled` configuration flag | `1` / `true` / `yes` to enable; `0` / `false` / `no` to disable | Per-process override for the persistent configuration flag. Parsing is case-sensitive and limited to the listed tokens; any other value (including the empty string) falls through without a warning to `[trace] enabled`. See [Per-Hook Trace Logging](#per-hook-trace-logging) for the full feature reference. |
| `XDG_CONFIG_HOME` | Override the configuration base directory         | Any absolute path                                               | Defaults to `$HOME/.config` when unset or empty.                                                                                                                                                                                                                                                                 |
| `XDG_DATA_HOME`   | Override the data base directory                  | Any absolute path                                               | Defaults to `$HOME/.local/share` when unset or empty.                                                                                                                                                                                                                                                            |
| `XDG_STATE_HOME`  | Override the state base directory                 | Any absolute path                                               | Defaults to `$HOME/.local/state` when unset or empty. Trace files land under `$XDG_STATE_HOME/lore/traces/`.                                                                                                                                                                                                     |
| `HOME`            | Home directory (fallback for XDG)                 | Set by the operating system                                     | Required when XDG variables are not set. If absent, lore reports an error suggesting `--config`.                                                                                                                                                                                                                 |

## File Paths

Lore follows the
[XDG Base Directory Specification](https://specifications.freedesktop.org/basedir-spec/latest/) for
default file locations.

### Resolution Order

For the configuration file:

1. If `--config <path>` is passed on the command line, use that path
2. If `$XDG_CONFIG_HOME` is set and non-empty, use `$XDG_CONFIG_HOME/lore/lore.toml`
3. Otherwise, use `$HOME/.config/lore/lore.toml`

For the database file:

1. The path in `lore.toml` (`database` field) is authoritative
2. `lore init` sets this to `$XDG_DATA_HOME/lore/knowledge.db` or
   `$HOME/.local/share/lore/knowledge.db` by default

For the trace directory:

1. If `$XDG_STATE_HOME` is set and non-empty, use `$XDG_STATE_HOME/lore/traces/`
2. Otherwise, use `$HOME/.local/state/lore/traces/`

The trace directory is intentionally not exposed as a `lore.toml` field. See the
[Trace Directory Location](#trace-directory-location) discussion below for the rationale.

### Default Paths

| File            | Default path                       |
| --------------- | ---------------------------------- |
| Configuration   | `~/.config/lore/lore.toml`         |
| Database        | `~/.local/share/lore/knowledge.db` |
| Trace directory | `~/.local/state/lore/traces/`      |

The `~` notation here represents `$HOME`. These are not valid TOML values. Use absolute paths in
`lore.toml`.

If `$HOME` is not set and no XDG variable is provided, lore exits with an error message:

> Cannot determine config directory: `$HOME` is not set. Use --config to specify a path.

## CLI Flags

### Global Flags

These flags apply to all commands:

| Flag              | Description                                                                                                           |
| ----------------- | --------------------------------------------------------------------------------------------------------------------- |
| `--config <path>` | Path to `lore.toml`. Overrides XDG resolution.                                                                        |
| `--json`          | Output structured JSON to stdout. Suppresses all stderr diagnostics. Available for `search`, `list`, and `trace why`. |

### Command-Specific Flags

| Command            | Flag                | Description                                                                                                                                                                                                                                                                                    |
| ------------------ | ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `lore init`        | `--repo <path>`     | Path to the knowledge directory. A git repository is recommended; see [Git Integration](#git-integration).                                                                                                                                                                                     |
| `lore init`        | `--provider <name>` | `ollama` (default) or `openai-compatible`.                                                                                                                                                                                                                                                     |
| `lore init`        | `--url <url>`       | Base URL, for `openai-compatible` only.                                                                                                                                                                                                                                                        |
| `lore init`        | `--model <name>`    | Embedding model name (Ollama default: `nomic-embed-text`).                                                                                                                                                                                                                                     |
| `lore init`        | `--bind <addr>`     | Bind address (default: `localhost:3100`).                                                                                                                                                                                                                                                      |
| `lore init`        | `--database <path>` | Database file path (overrides the XDG default).                                                                                                                                                                                                                                                |
| `lore ingest`      | `--force`           | Force full re-ingest: drops and recreates the FTS5 table, re-embeds all files. Required after schema changes such as tokeniser updates.                                                                                                                                                        |
| `lore ingest`      | `--file <path>`     | Index a single markdown file without a git commit. Respects `.loreignore` unless `--force` is also passed, which overrides it for that file. Relative paths resolve against the current working directory.                                                                                     |
| `lore search`      | `<query>`           | Search query (positional argument).                                                                                                                                                                                                                                                            |
| `lore search`      | `--top-k <n>`       | Number of results to return (overrides configuration).                                                                                                                                                                                                                                         |
| `lore trace why`   | `<session>`         | Session id to inspect (positional argument; optional when `--recent` is used). Reads from `$XDG_STATE_HOME/lore/traces/`; honours `--json` for raw JSONL pass-through.                                                                                                                         |
| `lore trace why`   | `--recent <n>`      | Walk the trace directory newest-first and return the latest `n` records across all sessions. Compose with `--event` / `--tool` / `--agent` to filter the result set.                                                                                                                           |
| `lore trace why`   | `--event <name>`    | Filter to records with this canonical event name (`PreToolUse`, `PostToolUse`, `SessionStart`, or `PostCompact`).                                                                                                                                                                              |
| `lore trace why`   | `--tool <name>`     | Filter to records whose `call_context.tool_name` matches (`Edit`, `Write`, `Bash`, …). Applies to PreToolUse and PostToolUse records only.                                                                                                                                                     |
| `lore trace why`   | `--agent <name>`    | Filter to records whose `agent` field matches. Every record carries `agent: "claude-code"`.                                                                                                                                                                                                    |
| `lore trace prune` | _(no flags)_        | Run an unbounded maintenance pass: compress files older than `gzip_older_than_days`, delete files older than `retain_days`, and bump the throttle state file. Honours the `[trace]` retention settings; no override flags. Reports per-file errors to stderr but exits `0` on partial success. |

`--api-key-environment-variable-name <name>`, also for `openai-compatible` only, names the API key's
environment variable. `openai-compatible` requires `--url` and `--model`. A missing or misplaced
flag exits 2.

`lore init` never rewrites an existing configuration file: a flag that disagrees exits 1, naming the
key and both values.

## MCP Tool Input Limits

The MCP server enforces maximum sizes on tool arguments to prevent resource exhaustion. Oversized
inputs are rejected with a `JSON-RPC` `-32000` error before any processing occurs.

| Field                   | Maximum size           |
| ----------------------- | ---------------------- |
| `query`                 | 1,024 bytes            |
| `title`                 | 512 bytes              |
| `source_file`           | 512 bytes              |
| `heading`               | 512 bytes              |
| `body`                  | 262,144 bytes (256 KB) |
| `tags` (serialised)     | 8,192 bytes (8 KB)     |
| `language` (serialised) | 8,192 bytes (8 KB)     |
| `top_k`                 | 100                    |

## Per-Hook Trace Logging

When tracing is enabled, every canonical hook event (PreToolUse, PostToolUse, SessionStart,
PostCompact) appends one JSON Lines record to a per-session file. The file lives under
`$XDG_STATE_HOME/lore/traces/` and takes its name from a hash of the session id. Inspect the records
with `lore trace why <session-id>` or pass through to `jq` via `lore trace why <session-id> --json`.

Tracing is _disabled by default_. Two opt-in surfaces share a single precedence: the `LORE_TRACE`
environment variable overrides the persistent `[trace] enabled` configuration flag whenever the env
value is recognised.

The individual configuration keys (`enabled`, `retain_days`, `gzip_older_than_days`,
`include_full_command`, `include_transcript_tail`) and their defaults are documented in
[`[trace]` Section](#trace-section) under the Field Reference above. The rest of this section covers
the operational surfaces that those knobs control.

### `LORE_TRACE` Parsing

Truthy values: `1`, `true`, `yes`. Falsy values: `0`, `false`, `no`. All parsing is
_case-sensitive_. Any other value, including the empty string, is treated as unset and falls through
without a warning to `[trace] enabled`, as `LORE_DEBUG` does.

### Maintenance

A lazy compress-then-prune pass runs on every SessionStart. It is throttled to at most once per 24
hours and capped at 100 files compressed plus 100 files deleted per run. Run `lore trace prune`
manually for an unbounded pass. Both writers bump the `.last_pruned_at` state file so the throttle
stays honest.

Lower `retain_days` to keep less trace data; raise it to keep more history for analysis.

### Privacy Posture

Default capture stores tool name, command head, file path, description, query, candidate ids with
their scores, and per-phase duration breakdown. `include_full_command` and `include_transcript_tail`
are explicit opt-ins that capture more sensitive content and surface as _privacy-sensitive_ warnings
in `lore status` and the MCP `lore_status` `trace.capture.warnings` array.

### Trace Directory Location

The trace directory follows XDG state resolution and is _not_ configurable via `lore.toml`:

1. `$XDG_STATE_HOME/lore/traces/`
2. `~/.local/state/lore/traces/`

On Unix, the directory is created mode `0o700` and individual trace files mode `0o600`. This means
operators on multi-user systems, shared CI runners, and containers with shared home volumes are not
surprised by world-readable trace content.

Trace files are appended without locking; the per-write atomicity guarantee relies on POSIX
`O_APPEND`. On NFS-mounted home directories and other filesystems that do not enforce `O_APPEND`
atomicity, two concurrent hook invocations can interleave bytes. The result is a torn JSON line.

The reader recovers: malformed lines are skipped with a `LORE_DEBUG`-gated warning, but the
corresponding record is lost. Point the trace directory at local storage when running lore on NFS or
SMB-backed home directories.
