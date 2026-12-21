// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::{Path, PathBuf};
use std::process;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

use lore::config::{
    Config, Dimensions, EmbeddingConfig, EmbeddingTable, OPENAI_COMPATIBLE, default_config_path,
    default_database_path,
};
use lore::database::KnowledgeDB;
use lore::embeddings::{
    Embedder, EmbeddingBackend, EmbeddingIdentity, VectorMismatch, render_failure, same_model,
};
use lore::hook;
use lore::lockfile::{WriteLock, lock_path_for};
use lore::lore_debug;
use lore::openai_compatible::{KeyVariable, redact_url};
use lore::provision::ProbeOutcome;
use lore::status::format_languages_line;
use lore::{git, ingest, provision, server};

#[derive(Parser)]
#[command(
    name = "lore",
    about = "Local semantic search for your software patterns",
    version
)]
struct Cli {
    /// Path to config file [default: ~/.config/lore/lore.toml]
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Output results as JSON (for search and list commands)
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Set up lore: write the config, check the embedding model, run the first ingest
    ///
    /// An existing config file is used as it is and never rewritten. A flag
    /// that disagrees with it is an error; edit the file, or remove it to
    /// start fresh.
    Init {
        /// Path to your markdown knowledge directory (git repo)
        #[arg(long)]
        repo: PathBuf,

        /// Embedding server for a new config [default: ollama]
        #[arg(long, value_enum)]
        provider: Option<Provider>,

        /// Base URL of the OpenAI-compatible embedding server, usually ending in /v1
        #[arg(
            long,
            required_if_eq("provider", "openai-compatible"),
            requires = "provider"
        )]
        url: Option<String>,

        /// Embedding model to use [default with Ollama: nomic-embed-text]
        #[arg(long, required_if_eq("provider", "openai-compatible"))]
        model: Option<String>,

        /// Environment variable that holds the embedding server's API key
        #[arg(long, value_name = "NAME", requires = "provider")]
        api_key_environment_variable_name: Option<String>,

        /// MCP server bind address [default: localhost:3100]
        #[arg(long)]
        bind: Option<String>,

        /// Path to database file [default: ~/.local/share/lore/knowledge.db]
        #[arg(long)]
        database: Option<PathBuf>,
    },

    /// Re-index the knowledge directory from markdown files
    #[command(after_help = "EXAMPLES:
  lore ingest                          Delta ingest (only changed files since the last commit)
  lore ingest --force                  Full re-index of the whole knowledge directory
  lore ingest --file patterns/foo.md   Index one file without a git commit
  lore ingest --file patterns/foo.md --force
                                       Index one file, overriding .loreignore

EXIT CODES:
  0  Success. Delta and full ingest may list per-file errors on stderr and still exit 0.
     An effectively empty knowledge directory (no .md files, or every file excluded by
     .loreignore) prints a warning to stderr and still exits 0 — the empty state is legal.
  1  Single-file ingest failed (atomic), or an unrecoverable error (config, database,
     embedding service). Relative paths are resolved against the current working directory,
     not the knowledge directory. Also exits 1, writing nothing, when the index was built
     with another embedding model than the configured one; `lore ingest --force` rebuilds it.
     Also exits 1, writing nothing, when the model returns another number of dimensions
     than `dimensions` in `[ollama]` or `[embedding]`; change the setting or the model.

NOTES:
  - `--file` takes one path per invocation; globs are not expanded.
  - Single-file ingest does not update delta-ingest state, so a subsequent
    `lore ingest` still sees real git changes.")]
    Ingest {
        /// Force a full re-index instead of delta. When combined with
        /// `--file`, overrides `.loreignore` for that single file.
        #[arg(long)]
        force: bool,

        /// Index a single markdown file without requiring a git commit.
        /// Respects `.loreignore` unless `--force` is also passed. Does not
        /// touch delta-ingest state, so the next `lore ingest` still sees
        /// real git changes. Relative paths are resolved against the current
        /// working directory, not the knowledge directory.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },

    /// Start the MCP server (stdio transport for Claude Code).
    ///
    /// On startup, prints a one-shot warning to stderr if the knowledge
    /// directory is effectively empty (no `.md` files, or every file
    /// excluded by `.loreignore`). The server proceeds to serve regardless
    /// — the empty state is legal so agents can still introspect via
    /// `lore_status`.
    Serve,

    /// Search the knowledge directory from the command line
    Search {
        /// Search query
        query: Vec<String>,

        /// Override the number of results to return
        #[arg(long)]
        top_k: Option<usize>,
    },

    /// Process a Claude Code lifecycle hook (reads JSON from stdin)
    Hook,

    /// Simulate hook query extraction for a synthetic tool call.
    ///
    /// Reads a JSON object with `tool_name` and `tool_input` from stdin and
    /// prints the FTS5 query the hook would derive for it (or nothing if no
    /// meaningful terms survive). Used by the coverage-check skill to
    /// materialize production-realistic queries from inferred tool calls.
    #[command(after_help = "EXAMPLES:
  echo '{\"tool_name\":\"Edit\",\"tool_input\":{\"file_path\":\"src/lib.rs\"}}' \\
    | lore extract-queries

  echo '{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"cargo deny check\"}}' \\
    | lore extract-queries

EXIT CODES:
  0  Success. Stdout carries the query, or is empty when no terms survived.
  1  Malformed JSON on stdin.")]
    ExtractQueries,

    /// List all patterns in the knowledge directory
    List,

    /// Check health of all components
    Status {
        /// Run a deeper check that asks the embedding server for a vector,
        /// not just whether it answers. On Ollama, this catches "manifest
        /// present but runner broken" cases (e.g. the current Homebrew bottle
        /// bug).
        ///
        /// Adds 3–15 s of cold-load latency on first invocation; subsequent
        /// invocations may be faster if the server still has the model
        /// resident from a recent call.
        #[arg(long)]
        full: bool,
    },

    /// Inspect or maintain per-hook trace files.
    Trace {
        #[command(subcommand)]
        action: TraceAction,
    },
}

/// The embedding server `lore init --provider` sets up.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Provider {
    Ollama,
    #[value(name = "openai-compatible")]
    OpenAiCompatible,
}

impl Provider {
    /// The name `--provider` takes and an error message prints.
    fn name(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::OpenAiCompatible => OPENAI_COMPATIBLE,
        }
    }
}

/// The embedding server flags of `lore init`.
struct ServerFlags<'a> {
    provider: Option<Provider>,
    url: Option<&'a str>,
    model: Option<&'a str>,
    api_key_variable: Option<&'a str>,
}

impl ServerFlags<'_> {
    /// The `[embedding]` table a new config holds, when the flags name an
    /// OpenAI-compatible embedding server.
    fn embedding_table(&self) -> Option<EmbeddingConfig> {
        (self.provider == Some(Provider::OpenAiCompatible)).then(|| EmbeddingConfig {
            provider: OPENAI_COMPATIBLE.to_string(),
            url: self
                .url
                .expect("clap requires --url with --provider openai-compatible")
                .to_string(),
            model: self
                .model
                .expect("clap requires --model with --provider openai-compatible")
                .to_string(),
            api_key_environment_variable_name: self.api_key_variable.map(str::to_string),
            dimensions: Dimensions::Auto,
        })
    }
}

#[derive(Subcommand)]
enum TraceAction {
    /// Explain lore's injection decisions for a session by reading its
    /// trace file. Defaults to pretty-print; `--json` emits raw JSONL.
    #[command(after_help = "EXAMPLES:
  lore trace why <session-id>             Pretty-print every record for a session
  lore trace why <session-id> --json      Raw JSONL pass-through
  lore trace why --recent 20              Most recent 20 records across all sessions
  lore trace why <id> --event PreToolUse  Filter by canonical event name
  lore trace why <id> --tool Bash         Filter by tool name")]
    Why {
        /// Session id to inspect. Optional when `--recent` is used.
        session: Option<String>,

        /// Walk the trace directory newest-first and return the latest N
        /// records across all sessions.
        #[arg(long)]
        recent: Option<usize>,

        /// Filter to records with this canonical event name.
        #[arg(long)]
        event: Option<String>,

        /// Filter to records with this `call_context.tool_name`.
        #[arg(long)]
        tool: Option<String>,

        /// Filter to records with this agent identifier.
        #[arg(long)]
        agent: Option<String>,
    },

    /// Run an unbounded maintenance pass: compress files older than the
    /// configured gzip horizon and delete files older than `retain_days`.
    /// Bumps the throttle state file so subsequent lazy passes back off
    /// for 24 hours.
    Prune,
}

fn main() {
    let cli = Cli::parse();

    let user_provided_config = cli.config.is_some();
    let config_path = match cli.config {
        Some(p) => std::path::absolute(p).map_err(anyhow::Error::from),
        None => default_config_path(),
    };

    let config_path = match config_path {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Error: {e}");
            process::exit(1);
        }
    };

    let json = cli.json;

    let result = match cli.command {
        Commands::Init {
            repo,
            provider,
            url,
            model,
            api_key_environment_variable_name,
            bind,
            database,
        } => {
            if provider == Some(Provider::Ollama)
                && (url.is_some() || api_key_environment_variable_name.is_some())
            {
                Cli::command()
                    .error(
                        ErrorKind::ArgumentConflict,
                        "--url and --api-key-environment-variable-name apply only with \
                         --provider openai-compatible",
                    )
                    .exit();
            }
            cmd_init(
                &config_path,
                user_provided_config,
                database.as_deref(),
                &repo,
                &ServerFlags {
                    provider,
                    url: url.as_deref(),
                    model: model.as_deref(),
                    api_key_variable: api_key_environment_variable_name.as_deref(),
                },
                bind.as_deref(),
            )
        }
        Commands::Ingest { force, file } => cmd_ingest(&config_path, force, file.as_deref()),
        Commands::Serve => cmd_serve(&config_path),
        Commands::Search { query, top_k } => {
            cmd_search(&config_path, &query.join(" "), top_k, json)
        }
        Commands::Hook => cmd_hook(&config_path),
        Commands::ExtractQueries => cmd_extract_queries(),
        Commands::List => cmd_list(&config_path, json),
        Commands::Status { full } => cmd_status(&config_path, full),
        Commands::Trace { action } => cmd_trace(&config_path, action, json),
    };

    if let Err(e) = result {
        eprintln!("Error: {e}");
        process::exit(1);
    }
}

fn cmd_init(
    config_path: &Path,
    user_provided_config: bool,
    database_override: Option<&Path>,
    repo: &Path,
    server: &ServerFlags,
    bind: Option<&str>,
) -> anyhow::Result<()> {
    eprintln!("=== lore init ===\n");

    let knowledge_dir = std::fs::canonicalize(repo)
        .map_err(|_| anyhow::anyhow!("Directory not found: {}", repo.display()))?;

    if !knowledge_dir.is_dir() {
        anyhow::bail!("{} is not a directory", knowledge_dir.display());
    }

    if !git::is_git_repo(&knowledge_dir) {
        eprintln!("Note: {} is not a git repository.", knowledge_dir.display());
        eprintln!("  Lore will work, but delta ingest, the inbox branch workflow, and version");
        eprintln!("  history will be unavailable. Run `git init` in this directory to enable");
        eprintln!("  them. See docs/configuration.md#git-integration for details.\n");
    }

    let (config, existing) =
        init_config(config_path, knowledge_dir, database_override, server, bind)?;

    // Create parent directories for config and database
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = config.database.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if !existing {
        config.save(config_path)?;
    }
    // Canonicalize after save so the output path is clean (no ".." hops).
    let config_path =
        std::fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    if existing {
        eprintln!("Using existing config at {}\n", config_path.display());
        if let Some(warning) = config.both_tables_warning(&config_path) {
            eprintln!("{warning}\n");
        }
    } else {
        eprintln!("Config written to {}\n", config_path.display());
    }

    let remove_hint = (!existing && config.embedding.is_some()).then(|| {
        format!(
            "Fix the server or the flags, then remove {} before you run 'lore init' again.",
            config_path.display()
        )
    });
    // The flags have met none of the checks every later command makes when
    // it loads this file.
    if let Some(hint) = &remove_hint
        && let Err(e) = Config::load(&config_path)
    {
        anyhow::bail!("{e}\n{hint}");
    }

    let embedder = EmbeddingBackend::from_config(&config);
    prepare_embedding_server(&embedder, &config, remove_hint.as_deref());

    // run initial ingestion
    eprintln!("\n--- Ingesting knowledge directory ---\n");

    let db = KnowledgeDB::open(&config.database)?;
    db.init()?;

    let ingest_result = init_ingest(&db, &embedder, &config)?;

    eprintln!("\n--- Done ---");
    eprintln!("  Files: {}", ingest_result.files_processed);
    eprintln!("  Chunks: {}", ingest_result.chunks_created);
    if !ingest_result.errors.is_empty() {
        eprintln!("  Errors: {}", ingest_result.errors.len());
        for failure in &ingest_result.server_failures {
            eprintln!("  ✗ {failure}");
        }
    }
    if let Ok(dimensions) = db.vector_dimensions() {
        let has_vectors = dimensions.is_some();
        eprintln!(
            "  Search mode: {}",
            search_mode(config.search.hybrid, has_vectors)
        );
        if let Some(note) = text_only_note(config.search.hybrid, has_vectors, &ingest_result.mode) {
            eprintln!("{note}");
        }
    }

    // Claude Code plugin instructions
    eprintln!("\nTo use with Claude Code, install the lore plugin:\n");
    eprintln!("  claude --plugin-dir <lore-repo>/integrations/claude-code/\n");
    eprintln!("Replace <lore-repo> with the path to your lore source checkout.");
    eprintln!("This includes the MCP server, lifecycle hooks, and the /search skill.");

    if user_provided_config {
        eprintln!();
        eprintln!(
            "Note: you are using a custom config at {}",
            config_path.display()
        );
        eprintln!("The plugin's mcp.json uses the default config. Either:");
        eprintln!(
            "  1. Edit integrations/claude-code/mcp.json to add: \"--config\", \"{}\"",
            config_path.display()
        );
        eprintln!("  2. Or add the MCP server manually (without hooks or skills):\n");
        eprintln!("     claude mcp add --scope user --transport stdio lore -- \\");
        eprintln!("       lore serve --config {}", config_path.display());
    }

    Ok(())
}

/// Bring up Ollama, or check the OpenAI-compatible embedding server, before
/// `lore init` ingests. Exits 1 when the embedding server cannot be used,
/// after `remove_hint` when the check of the OpenAI-compatible server fails.
fn prepare_embedding_server(
    embedder: &EmbeddingBackend,
    config: &Config,
    remove_hint: Option<&str>,
) {
    match embedder {
        EmbeddingBackend::Ollama(client) => {
            eprintln!("--- Provisioning ---\n");
            let result = provision::provision(
                config.embedding_table().url(),
                client.model_name(),
                &|msg| {
                    eprintln!("{msg}");
                },
            );

            if !result.errors.is_empty() {
                eprintln!("\nProvisioning errors:");
                for err in &result.errors {
                    eprintln!("  ✗ {err}");
                }
                process::exit(1);
            }

            if !result.actions.is_empty() {
                eprintln!("\nActions taken:");
                for action in &result.actions {
                    eprintln!("  ✓ {action}");
                }
            }
        }
        EmbeddingBackend::OpenAiCompatible(client) => {
            eprintln!("--- Checking the embedding server ---\n");
            eprintln!(
                "Checking {} with model '{}'...",
                client.url(),
                client.model()
            );
            match client.probe() {
                Ok(dimensions) => {
                    eprintln!("  ✓ The server returned a {dimensions}-dimension vector");
                }
                Err(e) => {
                    eprintln!("\nEmbedding server check failed:");
                    eprintln!("  ✗ {}", e.error_line());
                    eprintln!("  {}", e.action_line());
                    if let Some(hint) = remove_hint {
                        eprintln!("\n{hint}");
                    }
                    process::exit(1);
                }
            }
        }
    }
}

/// The config `lore init` runs with, and whether it already existed. An
/// existing file is returned as it is, so `cmd_init` must not save it.
fn init_config(
    config_path: &Path,
    knowledge_dir: PathBuf,
    database: Option<&Path>,
    server: &ServerFlags,
    bind: Option<&str>,
) -> anyhow::Result<(Config, bool)> {
    let exists = config_path.try_exists().map_err(|e| {
        anyhow::anyhow!(
            "Cannot check for a config at {}: {e}",
            config_path.display()
        )
    })?;
    if !exists {
        let db_path = match database {
            Some(p) => std::path::absolute(p)?,
            None => default_database_path()?,
        };
        let mut config = Config::default_with(
            knowledge_dir,
            db_path,
            server.model.unwrap_or("nomic-embed-text"),
        );
        if let Some(embedding) = server.embedding_table() {
            config.ollama = None;
            config.embedding = Some(embedding);
        }
        if let Some(bind) = bind {
            config.bind = bind.to_string();
        }
        return Ok((config, false));
    }
    let config = Config::load(config_path).map_err(|e| {
        anyhow::anyhow!(
            "The existing config could not be loaded and was left untouched. \
             Fix it, or remove it to start fresh.\n{e}"
        )
    })?;

    let mut conflicts = Vec::new();
    if resolved(&config.knowledge_dir) != knowledge_dir {
        conflicts.push(format!(
            "knowledge_dir is \"{}\" in the file, \"{}\" from --repo",
            config.knowledge_dir.display(),
            knowledge_dir.display()
        ));
    }
    if let Some(database) = database
        && resolved(&config.database) != resolved(database)
    {
        conflicts.push(format!(
            "database is \"{}\" in the file, \"{}\" from --database",
            config.database.display(),
            database.display()
        ));
    }
    let table = config.embedding_table();
    let provider = match table {
        EmbeddingTable::Ollama(_) => Provider::Ollama,
        EmbeddingTable::OpenAiCompatible(_) => Provider::OpenAiCompatible,
    };
    if let Some(flag) = server.provider
        && flag != provider
    {
        conflicts.push(format!(
            "provider is \"{}\" in the file, \"{}\" from --provider",
            provider.name(),
            flag.name()
        ));
    }
    if let EmbeddingTable::OpenAiCompatible(embedding) = table {
        conflicts.extend(embedding_conflicts(embedding, server));
    }
    if let Some(model) = server.model
        && !same_model(provider.name(), table.model(), model)
    {
        conflicts.push(format!(
            "{} model is \"{}\" in the file, \"{model}\" from --model",
            table.name(),
            table.model()
        ));
    }
    if let Some(bind) = bind
        && bind != config.bind
    {
        conflicts.push(format!(
            "bind is \"{}\" in the file, \"{bind}\" from --bind",
            config.bind
        ));
    }
    if !conflicts.is_empty() {
        anyhow::bail!(
            "The existing config at {} disagrees with the flags given:\n  {}\n\
             Edit the file to change a setting, or remove it to start fresh.",
            config_path.display(),
            conflicts.join("\n  ")
        );
    }
    Ok((config, true))
}

/// Where an existing `[embedding]` table disagrees with `--url` and
/// `--api-key-environment-variable-name`.
fn embedding_conflicts(embedding: &EmbeddingConfig, server: &ServerFlags) -> Vec<String> {
    let mut conflicts = Vec::new();
    if let Some(url) = server.url
        && url.trim_end_matches('/') != embedding.url.trim_end_matches('/')
    {
        // Nothing refuses a query in the flag before this message, and a
        // query may hold a key.
        let shown = &url[..url.find(['?', '#']).unwrap_or(url.len())];
        conflicts.push(format!(
            "[embedding] url is \"{}\" in the file, \"{}\" from --url",
            redact_url(&embedding.url),
            redact_url(shown)
        ));
    }
    if let Some(name) = server.api_key_variable
        && embedding.api_key_environment_variable_name.as_deref() != Some(name)
    {
        conflicts.push(match &embedding.api_key_environment_variable_name {
            Some(file) => format!(
                "[embedding] api_key_environment_variable_name is \"{file}\" in the file, \
                 \"{name}\" from --api-key-environment-variable-name"
            ),
            None => format!(
                "[embedding] api_key_environment_variable_name is not in the file, \
                 \"{name}\" from --api-key-environment-variable-name"
            ),
        });
    }
    conflicts
}

fn resolved(path: &Path) -> PathBuf {
    if let Ok(path) = std::fs::canonicalize(path) {
        return path;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = std::fs::canonicalize(parent)
    {
        return parent.join(name);
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Build the index `lore init` ends with. A refused ingest is an error, so
/// init never reports success over an index it did not build.
fn init_ingest(
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
) -> anyhow::Result<ingest::IngestResult> {
    let mut write_lock = WriteLock::open(&lock_path_for(&config.database))?;
    let _lock_guard = write_lock.acquire()?;

    // Mirror the tier-2 effective-empty warning that `ingest()` emits at its
    // entry point. `lore init` calls `full_ingest` directly, skipping the
    // delta/full probe, so the warning would not fire otherwise. See project
    // memory `project_cli_behaviour_ladder.md`.
    if let Some(msg) = ingest::empty_warning_message(&config.knowledge_dir) {
        eprintln!("{msg}");
    }

    let result = ingest::full_ingest(
        db,
        embedder,
        &config.knowledge_dir,
        &config.chunking.strategy,
        &|msg| {
            eprintln!("{msg}");
        },
    );
    if let Some(reason) = &result.refused {
        anyhow::bail!("{reason}");
    }
    Ok(result)
}

fn cmd_ingest(config_path: &Path, force: bool, file: Option<&Path>) -> anyhow::Result<()> {
    let config = Config::load(config_path)?;
    if let Some(warning) = config.both_tables_warning(config_path) {
        eprintln!("{warning}");
    }
    let mode_label = match (file.is_some(), force) {
        (true, true) => "single-file (force override .loreignore)",
        (true, false) => "single-file",
        (false, true) => "full",
        (false, false) => "delta",
    };
    lore_debug!(
        "ingest: dir={} mode={} strategy={}",
        config.knowledge_dir.display(),
        mode_label,
        config.chunking.strategy,
    );

    let embedder = EmbeddingBackend::from_config(&config);
    // `lore ingest --force` (without `--file`) is the documented remedy when
    // the schema-compatibility probe bails. It drops and recreates the
    // tables via `clear_all`, so the probe must not run first — otherwise
    // the very advisory it emits would never be actionable.
    let db = if should_skip_schema_probe(force, file) {
        KnowledgeDB::open_skipping_schema_check(&config.database)?
    } else {
        KnowledgeDB::open(&config.database)?
    };
    db.init()?;

    let on_progress = &|msg: &str| {
        eprintln!("{msg}");
    };

    let mut write_lock = WriteLock::open(&lock_path_for(&config.database))?;
    let _lock_guard = write_lock.acquire()?;

    let result = dispatch_ingest(&db, &embedder, &config, force, file, on_progress)?;
    if let Some(reason) = &result.refused {
        anyhow::bail!("{reason}");
    }

    lore_debug!(
        "ingest: processed={} chunks_created={} errors={}",
        result.files_processed,
        result.chunks_created,
        result.errors.len(),
    );

    print_ingest_summary(&result);

    // Persist the universal-pattern advisories so the `lore_status` MCP tool
    // can surface them to agents (who don't see stderr). Failure here is a
    // cosmetic issue, never a reason to fail the ingest.
    if let Err(e) = ingest::persist_universal_advisories(&db, &result) {
        lore_debug!("failed to persist universal advisories: {e}");
    }

    if !result.errors.is_empty() {
        eprintln!("Errors: {}", result.errors.len());
        for err in &result.errors {
            eprintln!("  ✗ {err}");
        }
        for failure in &result.server_failures {
            eprintln!("  ✗ {failure}");
        }
        // Any single-file error exits non-zero. Delta and full ingests may
        // collect per-file errors while still making progress on the rest.
        // `files_processed` is 1 only when the file's text landed, so its
        // errors are embedding failures.
        if let ingest::IngestMode::SingleFile { path } = &result.mode {
            if result.files_processed == 1 {
                let recorded = db.recorded_probe_mismatch().ok().flatten();
                let remedy = match VectorMismatch::of_recorded_probe(&embedder, recorded) {
                    Some(mismatch) => format!("{mismatch}."),
                    None => "Run 'lore ingest' once the embedding model answers to add them."
                        .to_string(),
                };
                let ignored = if force {
                    " If .loreignore excludes the file, that ingest may remove it instead."
                } else {
                    ""
                };
                anyhow::bail!(
                    "single-file ingest saved the text of {path} but not all of its vectors. \
                     {remedy}{ignored}"
                );
            }
            anyhow::bail!("single-file ingest failed");
        }
    }

    if let Ok(dimensions) = db.vector_dimensions()
        && let Some(note) = text_only_note(config.search.hybrid, dimensions.is_some(), &result.mode)
    {
        eprintln!("{note}");
    }

    Ok(())
}

/// What searches use, as `lore init` reports it.
fn search_mode(hybrid: bool, has_vectors: bool) -> &'static str {
    if hybrid && has_vectors {
        "hybrid (FTS5 + vector)"
    } else {
        "text only (FTS5)"
    }
}

/// The note that the index has no vectors, when searches would use them.
fn text_only_note(hybrid: bool, has_vectors: bool, mode: &ingest::IngestMode) -> Option<String> {
    if !hybrid || has_vectors {
        return None;
    }
    let text_only = match mode {
        ingest::IngestMode::SingleFile { path } => format!("{path} is searchable by text only"),
        _ => "searches use text only".to_string(),
    };
    Some(format!(
        "Note: the index has no vectors, so {text_only}. \
         Run 'lore ingest' once the embedding model answers to add them."
    ))
}

/// Route the ingest request to the right library entry point based on the
/// flags passed to `cmd_ingest`.
fn dispatch_ingest(
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
    force: bool,
    file: Option<&Path>,
    on_progress: &dyn Fn(&str),
) -> anyhow::Result<ingest::IngestResult> {
    if let Some(path) = file {
        // Resolve relative paths against the current working directory so
        // `lore ingest --file ./patterns/foo.md` works from anywhere.
        // ingest_single_file canonicalises again internally, enforces the
        // knowledge-directory containment check, and emits its own
        // "Single-file ingest: {rel_path}" progress line via on_progress —
        // so no banner is needed here.
        let resolved = std::path::absolute(path)
            .map_err(|e| anyhow::anyhow!("Cannot resolve path {}: {e}", path.display()))?;
        return Ok(ingest::ingest_single_file(
            db,
            embedder,
            &config.knowledge_dir,
            &resolved,
            &config.chunking.strategy,
            force,
            on_progress,
        ));
    }

    if force {
        eprintln!("Full ingest (--force)...\n");
        // Mirror the tier-2 warning that `ingest()` emits — `--force`
        // bypasses `ingest()` to skip the delta/full state probe, so the
        // warning would not fire otherwise.
        if let Some(msg) = ingest::empty_warning_message(&config.knowledge_dir) {
            on_progress(&msg);
        }
        Ok(ingest::full_ingest(
            db,
            embedder,
            &config.knowledge_dir,
            &config.chunking.strategy,
            on_progress,
        ))
    } else {
        eprintln!("Ingesting knowledge directory...\n");
        Ok(ingest::ingest(
            db,
            embedder,
            &config.knowledge_dir,
            &config.chunking.strategy,
            on_progress,
        ))
    }
}

/// Print the one-line summary for a completed ingest, shaped by mode.
fn print_ingest_summary(result: &ingest::IngestResult) {
    match &result.mode {
        ingest::IngestMode::Full => {
            eprintln!(
                "\nDone (full): {} files → {} chunks",
                result.files_processed, result.chunks_created
            );
        }
        ingest::IngestMode::SingleFile { path } => {
            // Skip the "Done" line when the single-file ingest failed —
            // otherwise stderr reads `Done (single-file): … → 0 chunks`
            // immediately followed by the error list, which is contradictory.
            // The error loop below still prints the details, and cmd_ingest
            // bails with exit 1, so silence here is not silent.
            if result.errors.is_empty() {
                eprintln!(
                    "\nDone (single-file): {path} → {chunks} chunks",
                    chunks = result.chunks_created
                );
            }
        }
        ingest::IngestMode::Delta { unchanged } => {
            lore_debug!("ingest delta: unchanged={unchanged}");
            let removed = result.reconciled_removed;
            let added = result.reconciled_added;
            let processed = result.files_processed;
            let reconcile_summary = match (removed, added) {
                (0, 0) => String::new(),
                (r, 0) => format!("{r} reconciled (removed)"),
                (0, a) => format!("{a} reconciled (re-indexed)"),
                (r, a) => format!("{r} reconciled (removed), {a} reconciled (re-indexed)"),
            };

            match (processed, reconcile_summary.is_empty()) {
                (0, true) => eprintln!("\nAlready up to date."),
                (0, false) => {
                    eprintln!("\nDone (delta): {reconcile_summary}, no other changes");
                }
                (changed, true) => {
                    eprintln!("\nDone (delta): {changed} files changed, {unchanged} unchanged");
                }
                (changed, false) => eprintln!(
                    "\nDone (delta): {changed} files changed, {reconcile_summary}, {unchanged} unchanged"
                ),
            }
        }
    }

    print_universal_advisories(result);
}

/// Emit the always-on `Universal patterns: N` summary line plus the three
/// optional advisories (>3 patterns, oversized body, near-miss spelling).
///
/// Suppressed for single-file ingest failures so stderr does not interleave
/// "Universal patterns: 0" with the error list.
fn print_universal_advisories(result: &ingest::IngestResult) {
    if matches!(result.mode, ingest::IngestMode::SingleFile { .. }) && !result.errors.is_empty() {
        return;
    }

    eprintln!("Universal patterns: {}", result.universal_sources.len());

    if result.universal_sources.len() > 3 {
        eprintln!(
            "Note: {} patterns tagged `universal`. Consider whether all of them need always-on visibility:",
            result.universal_sources.len()
        );
        for source in &result.universal_sources {
            eprintln!("  - {}", hook::sanitize_for_log(source));
        }
    }

    for source in &result.oversized_universal_bodies {
        eprintln!(
            "Note: universal pattern `{}` has a body larger than 1KB. \
             Universal patterns re-inject on every relevant tool call; consider trimming.",
            hook::sanitize_for_log(source),
        );
    }

    for entry in &result.near_miss_universal_tags {
        eprintln!(
            "Note: tag `{}` looks like a misspelling of `universal` (case-sensitive exact match required).",
            hook::sanitize_for_log(entry),
        );
    }
}

fn cmd_serve(config_path: &Path) -> anyhow::Result<()> {
    let config = Config::load(config_path)?;
    let embedder = EmbeddingBackend::from_config(&config);
    server::start_mcp_server(&config, &embedder)
}

fn cmd_search(
    config_path: &Path,
    query: &str,
    top_k: Option<usize>,
    json: bool,
) -> anyhow::Result<()> {
    if query.is_empty() {
        anyhow::bail!("Usage: lore search <query>");
    }

    let mut config = Config::load(config_path)?;
    if let Some(k) = top_k {
        config.search.top_k = k;
    }

    lore_debug!(
        "search: query={query:?} top_k={} hybrid={} min_similarity={:.4} min_keyword={:.4}",
        config.search.top_k,
        config.search.hybrid,
        config.search.min_similarity,
        config.search.min_keyword,
    );

    let embedder = EmbeddingBackend::from_config(&config);
    let db = KnowledgeDB::open(&config.database)?;
    db.init()?;

    let (answer, _phases) =
        hook::search_with_closest_fallback(&db, &embedder, &config, query, !json)?;
    let closest = answer.closest_match;
    let results = answer.results;
    lore_debug!(
        "search: {} results (closest match: {closest})",
        results.len()
    );

    if json {
        let rows = results
            .iter()
            .map(|r| {
                let mut row = serde_json::to_value(r)?;
                row["closest_match"] = closest.into();
                Ok(row)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        println!("{}", serde_json::to_string(&rows)?);
    } else if results.is_empty() {
        eprintln!("No results found.");
    } else {
        if closest {
            eprintln!("No strong matches. Closest matches:");
        }
        for (i, r) in results.iter().enumerate() {
            println!("\n{}", "─".repeat(60));
            let marker = if closest { " (closest match)" } else { "" };
            println!("[{}] {}{marker}", i + 1, r.title);
            println!("    source: {}", r.source_file);
            if !r.heading_path.is_empty() {
                println!("    path:   {}", r.heading_path);
            }
            if !r.tags.is_empty() {
                println!("    tags:   {}", r.tags);
            }
            println!("    score:  {:.4}", r.score);
            println!();
            let body = if r.body.len() > 500 {
                let truncate_at = floor_char_boundary(&r.body, 500);
                format!("{}...", &r.body[..truncate_at])
            } else {
                r.body.clone()
            };
            println!("{body}");
        }
    }

    Ok(())
}

/// Decide whether `cmd_ingest` should bypass the schema-compatibility probe.
///
/// Only `--force` without `--file` rebuilds the schema (via `clear_all` →
/// drop-and-recreate); that's the single path where the probe's advisory
/// would be strictly counter-productive. Every other combination — plain
/// delta ingest, single-file ingest with or without `--force` overriding
/// `.loreignore` — must still honour the probe so users with an old schema
/// get the friendly "run `lore ingest --force`" error instead of a
/// `no such column` stacktrace.
///
/// Extracted as a testable helper because the four-cell truth table is
/// load-bearing for the upgrade UX: flipping any cell silently would leave
/// a class of user unable to reach the remedy.
fn should_skip_schema_probe(force: bool, file: Option<&Path>) -> bool {
    force && file.is_none()
}

/// Find the largest byte index at or before `index` that is a valid UTF-8
/// char boundary. Equivalent to `str::floor_char_boundary` (stabilized in
/// Rust 1.86) but works on Rust 1.85.
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Process a Claude Code lifecycle hook.
///
/// **Error handling contract**: Unlike all other `cmd_*` functions, this one
/// catches ALL errors and exits 0 regardless. Hooks must never break Claude
/// Code. On any error, a diagnostic is logged to stderr and no stdout output
/// is produced.
#[allow(clippy::unnecessary_wraps)]
fn cmd_hook(config_path: &Path) -> anyhow::Result<()> {
    if let Err(e) = cmd_hook_inner(config_path) {
        eprintln!("lore hook: {e}");
        lore_debug!("hook pipeline error (swallowed): {e:#}");
    }
    Ok(())
}

fn cmd_hook_inner(config_path: &Path) -> anyhow::Result<()> {
    let input = hook::read_input()?;
    lore_debug!(
        "hook stdin: event={} tool={}",
        input.hook_event_name,
        input.tool_name.as_deref().unwrap_or("none"),
    );

    let config = match Config::load(config_path) {
        Ok(config) => config,
        Err(e) => {
            if input.hook_event_name == "SessionStart" && config_path.exists() {
                let output = hook::HookOutput::config_error(&input.hook_event_name, &e.to_string());
                println!("{}", serde_json::to_string(&output)?);
            }
            return Err(e);
        }
    };
    let embedder = EmbeddingBackend::from_config(&config);
    let db = KnowledgeDB::open(&config.database)?;
    db.init()?;

    if let Some(output) = hook::handle_hook(&input, &db, &embedder, &config)? {
        let json = serde_json::to_string(&output)?;
        println!("{json}");
    }

    Ok(())
}

/// Simulate the hook's FTS5 query extraction for a synthetic tool call.
///
/// Reads a thin JSON envelope (`tool_name` + `tool_input`) from stdin, wraps
/// it into a `PreToolUse` `HookInput`, and runs the same `extract_query`
/// logic the hook uses. Prints the resulting query to stdout (no trailing
/// output when extraction yields nothing).
fn cmd_extract_queries() -> anyhow::Result<()> {
    use std::io::Read;

    #[derive(serde::Deserialize)]
    struct Envelope {
        tool_name: Option<String>,
        tool_input: Option<serde_json::Value>,
    }

    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| anyhow::anyhow!("failed to read stdin: {e}"))?;

    let envelope: Envelope =
        serde_json::from_str(&buf).map_err(|e| anyhow::anyhow!("invalid JSON on stdin: {e}"))?;

    let input = hook::HookInput {
        hook_event_name: "PreToolUse".to_string(),
        session_id: None,
        tool_name: envelope.tool_name,
        tool_input: envelope.tool_input,
        agent_type: None,
        transcript_path: None,
        tool_response: None,
    };

    if let Some(query) = hook::extract_query(&input) {
        println!("{query}");
    }
    Ok(())
}

fn cmd_list(config_path: &Path, json: bool) -> anyhow::Result<()> {
    let config = Config::load(config_path)?;
    let db = KnowledgeDB::open(&config.database)?;
    db.init()?;

    let patterns = db.list_patterns()?;

    if json {
        println!("{}", serde_json::to_string(&patterns)?);
    } else {
        for p in &patterns {
            let suffix = lore::server::pattern_pinning_suffix(p.is_universal, p.has_predicate);
            if p.tags.is_empty() {
                println!("{}{suffix}", p.title);
            } else {
                println!("{} [{}]{suffix}", p.title, p.tags);
            }
        }
    }

    Ok(())
}

/// Render the `Runtime:` status line from a `ProbeOutcome`.
///
/// - `NotChecked` → discoverability hint (default `lore status` path).
/// - `Skipped` → only renders when `full` is true (user explicitly asked
///   for a runtime check and deserves an acknowledgement that the probe
///   was skipped because the prerequisite — the model manifest — wasn't
///   available). Silent under default mode where Skipped should never
///   occur anyway.
/// - `Ok` → green check.
/// - `Failed` → ✗ plus a variant-specific message from `render_failure`.
///
/// Hint emits unconditionally even when preceding lines are ✗; the slight
/// redundancy is accepted over branching complexity, and reminds the user the
/// deeper check exists once upstream problems are fixed.
fn render_runtime_line(outcome: &ProbeOutcome, full: bool) {
    match outcome {
        ProbeOutcome::Ok => eprintln!("  Runtime:      ✓ inference OK"),
        ProbeOutcome::NotChecked => {
            eprintln!("  Runtime:      —  (run 'lore status --full' to verify inference)");
        }
        ProbeOutcome::Skipped => {
            if full {
                eprintln!("  Runtime:      — (skipped: model not available)");
            }
        }
        ProbeOutcome::Failed(err) => {
            let rendered = render_failure(err);
            eprintln!("  Runtime:      ✗ {}", rendered.status_line);
        }
        ProbeOutcome::ServerFailed(err) => eprintln!("  Runtime:      ✗ {}", err.status_line()),
        // `ProbeOutcome` is `#[non_exhaustive]`; future variants render as
        // a neutral em-dash until the renderer is updated.
        _ => eprintln!("  Runtime:      —"),
    }
}

/// Print the status lines of the configured embedding server and, under
/// `full`, probe it.
fn print_embedding_server_status(
    embedder: &EmbeddingBackend,
    config: &Config,
    full: bool,
) -> ProbeOutcome {
    match embedder {
        EmbeddingBackend::Ollama(client) => {
            // Run the cheap checks first (no probe) so these lines print
            // before any potentially-multi-second probe call. Without this, a
            // `lore status --full` invocation against a slow or hung Ollama
            // would show a frozen terminal for up to 30 s.
            let status =
                provision::check_status(config.embedding_table().url(), client.model_name(), false);
            eprintln!(
                "  Ollama:       {}",
                if status.ollama_installed {
                    "✓ installed"
                } else {
                    "✗ not found"
                }
            );
            eprintln!(
                "  Ollama svc:   {}",
                if status.ollama_running {
                    "✓ running"
                } else {
                    "✗ not running"
                }
            );
            eprintln!(
                "  Model:        {} {}",
                if status.model_available { "✓" } else { "✗" },
                client.model_name()
            );

            // Now run the probe under --full, with a visible "checking" line
            // so the multi-second wait is not a frozen terminal. The probe
            // sends a 30-second keep_alive in its request body.
            if !full {
                return status.runtime;
            }
            if !status.model_available {
                return ProbeOutcome::Skipped;
            }
            eprintln!("  Verifying inference runtime (may take a few seconds)…");
            match client.probe(Some(30)) {
                Ok(()) => ProbeOutcome::Ok,
                Err(err) => ProbeOutcome::Failed(err),
            }
        }
        EmbeddingBackend::OpenAiCompatible(client) => {
            eprintln!("  Embedding:    OpenAI-compatible server");
            match client.reachability() {
                Ok(()) => eprintln!("  Server:       ✓ answers at {}", client.url()),
                Err(e) => eprintln!("  Server:       ✗ {}", e.reachability_line()),
            }
            eprintln!("  Model:        {}", client.model());
            match client.key_variable() {
                KeyVariable::Set(var) => eprintln!("  API key:      {var} is set"),
                KeyVariable::Unset(var) => eprintln!("  API key:      ✗ {var} is not set"),
                KeyVariable::Unnamed => eprintln!("  API key:      none"),
            }
            if !full {
                return ProbeOutcome::NotChecked;
            }
            eprintln!("  Verifying inference runtime (may take a few seconds)…");
            match client.probe() {
                Ok(_) => ProbeOutcome::Ok,
                Err(err) => ProbeOutcome::ServerFailed(err),
            }
        }
    }
}

#[allow(clippy::unnecessary_wraps, clippy::too_many_lines)]
fn cmd_status(config_path: &Path, full: bool) -> anyhow::Result<()> {
    let config = match Config::load(config_path) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("✗ {e}");
            process::exit(1);
        }
    };

    if let Some(warning) = config.both_tables_warning(config_path) {
        eprintln!("{warning}");
    }
    let embedder = EmbeddingBackend::from_config(&config);

    eprintln!("=== lore status ===\n");
    eprintln!("  Config:       {}", config_path.display());
    eprintln!("  Knowledge:    {}", config.knowledge_dir.display());
    let scan_state = match ingest::knowledge_dir_status_label(&config.knowledge_dir) {
        "missing" => "✗ missing (path not found or not a directory)",
        "empty" => "✗ empty (no .md files, or .loreignore excludes them all)",
        _ => "✓ populated",
    };
    eprintln!("  Scan set:     {scan_state}");
    eprintln!("  Database:     {}", config.database.display());
    eprintln!("  Bind:         {}", config.bind);
    eprintln!();
    let runtime = print_embedding_server_status(&embedder, &config, full);
    render_runtime_line(&runtime, full);
    eprintln!("  sqlite-vec:   ✓ bundled");

    if let Ok(db) = KnowledgeDB::open(&config.database)
        && db.init().is_ok()
        && let Ok(stats) = db.stats()
    {
        eprintln!();
        eprintln!("  Chunks:       {}", stats.chunks);
        eprintln!("  Sources:      {}", stats.sources);

        // Surface query failures inline rather than silently suppressing
        // the Languages line — a sub-query error would otherwise look
        // identical to a genuinely empty database, blinding the operator
        // to the very state `lore status` exists to diagnose.
        match db.language_counts() {
            Ok(counts) => {
                if let Some(line) = format_languages_line(&counts) {
                    eprintln!("  Languages:    {line}");
                }
            }
            Err(e) => {
                eprintln!("  Languages:    ✗ query failed: {e}");
            }
        }

        if let Ok(Some(sha)) = db.get_metadata("last_ingested_commit") {
            let short = git::short_sha(&config.knowledge_dir, &sha);
            eprintln!("  Last commit:  {short}");
        }
        let model_answers = matches!(runtime, ProbeOutcome::Ok);
        if let Some(line) = index_model_line(&db, &embedder, model_answers) {
            eprintln!("  Index model:  ✗ {line}");
        }
        eprintln!();
    }

    if config.trace_enabled()
        && let Ok(trace_dir) = resolve_trace_dir()
    {
        let trace_info = lore::trace::TraceStats::compute(&trace_dir, &config);
        eprintln!("Trace:");
        eprintln!("  Directory:    {}", trace_info.directory.display());
        eprintln!("  Sessions:     {}", trace_info.session_count);
        eprintln!("  Total:        {} bytes", trace_info.total_bytes);
        if let Some(o) = trace_info.oldest {
            eprintln!("  Oldest:       {}", lore::trace::format_rfc3339_millis(o));
        }
        if let Some(n) = trace_info.newest {
            eprintln!("  Newest:       {}", lore::trace::format_rfc3339_millis(n));
        }
        match trace_info.last_pruned_at {
            Some(t) => eprintln!("  Last pruned:  {}", lore::trace::format_rfc3339_millis(t)),
            None => eprintln!("  Last pruned:  never"),
        }
        if trace_info.capture.warnings.is_empty() {
            eprintln!("  Capture:      default redaction (command head only, transcript tail off)");
        } else {
            if config.trace.include_full_command {
                eprintln!(
                    "  Capture:      FULL COMMAND BODY  (privacy-sensitive — \
                     [trace] include_full_command = true)"
                );
            }
            if config.trace.include_transcript_tail {
                eprintln!(
                    "                TRANSCRIPT TAIL     (privacy-sensitive — \
                     [trace] include_transcript_tail = true)"
                );
            }
        }
        eprintln!();
    }

    Ok(())
}

/// The `Index model:` status line, naming every mismatch an ingest refuses
/// over, else a probe mismatch an earlier write recorded. Only a model that
/// answered is probed; without a probe the recorded name alone is compared.
fn index_model_line(
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    model_answers: bool,
) -> Option<String> {
    let probe = model_answers
        .then(|| EmbeddingIdentity::measure(embedder).ok())
        .flatten();
    let mismatch = match ingest::vector_write_mismatch(db, embedder, probe.as_ref()) {
        Ok(Some(mismatch)) => mismatch,
        Ok(None) => {
            let recorded = db.recorded_probe_mismatch().ok().flatten();
            let mismatch = VectorMismatch::of_recorded_probe(embedder, recorded)?;
            if probe.is_none() {
                return Some(format!("{mismatch}."));
            }
            return Some(format!(
                "an earlier write found another model under the name {}, but it now answers as \
                 the model that built the index; searches use text only until that record \
                 clears. Run 'lore ingest' to clear it.",
                embedder.model()
            ));
        }
        Err(e) => VectorMismatch::unreadable(&e),
    };
    Some(match mismatch {
        VectorMismatch::Model { .. } | VectorMismatch::Width { .. } => format!("{mismatch}."),
        _ => format!(
            "{}, so 'lore ingest' refuses to write. {}.",
            mismatch.cause(),
            mismatch.remedy()
        ),
    })
}

fn resolve_trace_dir() -> anyhow::Result<PathBuf> {
    lore::config::resolve_trace_dir()
}

fn cmd_trace(config_path: &Path, action: TraceAction, json: bool) -> anyhow::Result<()> {
    let config = Config::load(config_path)?;
    let trace_dir = resolve_trace_dir()?;
    match action {
        TraceAction::Prune => {
            cmd_trace_prune(&trace_dir, &config);
            Ok(())
        }
        TraceAction::Why {
            session,
            recent,
            event,
            tool,
            agent,
        } => cmd_trace_why(
            &trace_dir,
            session.as_deref(),
            recent,
            event.as_deref(),
            tool.as_deref(),
            agent.as_deref(),
            json,
        ),
    }
}

fn cmd_trace_prune(trace_dir: &Path, config: &Config) {
    eprintln!("Pruning trace directory: {}", trace_dir.display());
    let summary = lore::trace::maintenance::run_manual(
        trace_dir,
        config.trace.retain_days,
        config.trace.gzip_older_than_days,
    );
    eprintln!(
        "Compressed: {}, deleted: {}, errors: {}",
        summary.compressed, summary.deleted, summary.errors,
    );
}

#[allow(clippy::too_many_arguments)]
fn cmd_trace_why(
    trace_dir: &Path,
    session: Option<&str>,
    recent: Option<usize>,
    event: Option<&str>,
    tool: Option<&str>,
    agent: Option<&str>,
    json: bool,
) -> anyhow::Result<()> {
    // `--json` mode suppresses stderr diagnostics per the
    // cli-suppress-stderr-in-json-mode convention; the reader runs
    // silent and emits raw JSONL on stdout (zero lines on empty,
    // not a JSON array — matches R17's "raw JSONL pass-through").
    let records = lore::trace::query::collect_with_diagnostics(
        trace_dir, session, recent, event, tool, agent, !json,
    )?;
    if json {
        for rec in &records {
            println!("{}", serde_json::to_string(rec)?);
        }
        return Ok(());
    }
    if records.is_empty() {
        eprintln!("No traces found for the given filters.");
        return Ok(());
    }
    let mut stdout = std::io::stdout().lock();
    lore::trace::query::pretty_print(&mut stdout, &records)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- should_skip_schema_probe -------------------------------------------

    #[test]
    fn skip_probe_true_for_force_without_file() {
        // The one cell where the probe must step aside: `lore ingest --force`
        // drops and recreates the schema, so the probe would block its own
        // advisory from landing.
        assert!(should_skip_schema_probe(true, None));
    }

    #[test]
    fn skip_probe_false_for_force_with_file() {
        // Single-file ingest — even with `--force` overriding `.loreignore` —
        // does NOT rebuild the schema. Skipping the probe here would let an
        // old-schema DB reach `insert_chunk` and fail with the confusing
        // `no such column` error.
        let path = Path::new("draft.md");
        assert!(!should_skip_schema_probe(true, Some(path)));
    }

    #[test]
    fn skip_probe_false_for_delta_ingest() {
        // Plain `lore ingest` is delta mode; never rebuilds schema.
        assert!(!should_skip_schema_probe(false, None));
    }

    #[test]
    fn skip_probe_false_for_single_file_ingest() {
        // `lore ingest --file path` without `--force`; orthogonal to schema.
        let path = Path::new("draft.md");
        assert!(!should_skip_schema_probe(false, Some(path)));
    }

    // -- init_ingest ----------------------------------------------------------

    #[test]
    fn init_refuses_when_the_pinned_width_contradicts_the_model() {
        let tmp = tempfile::tempdir().unwrap();
        let knowledge_dir = tmp.path().join("knowledge");
        std::fs::create_dir_all(&knowledge_dir).unwrap();
        std::fs::write(
            knowledge_dir.join("logging.md"),
            "# Logging\n\nLog to stderr.\n",
        )
        .unwrap();
        let config = Config::default_with(
            knowledge_dir,
            tmp.path().join("knowledge.db"),
            "nomic-embed-text",
        );
        let db = KnowledgeDB::open(&config.database).unwrap();
        db.init().unwrap();
        let wider = lore::embeddings::FakeEmbedder::with_dimensions(1024).configured_for(768);

        let err = init_ingest(&db, &wider, &config).unwrap_err().to_string();

        assert!(
            err.contains("returns 1024-dimension vectors but [ollama] dimensions is 768"),
            "{err}"
        );
        assert!(db.search_fts("stderr", 10).unwrap().is_empty());
        assert_eq!(db.vector_dimensions().unwrap(), None);
    }

    // -- init_config ----------------------------------------------------------

    #[test]
    fn a_new_config_without_an_openai_compatible_provider_is_the_ollama_default() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("lore.toml");
        let database = tmp.path().join("knowledge.db");
        let knowledge_dir = tmp.path().to_path_buf();
        let flags = |provider, model| ServerFlags {
            provider,
            url: None,
            model,
            api_key_variable: None,
        };

        for (provider, model, expected_model) in [
            (None, None, "nomic-embed-text"),
            (Some(Provider::Ollama), None, "nomic-embed-text"),
            (Some(Provider::Ollama), Some("all-minilm"), "all-minilm"),
        ] {
            let (config, existing) = init_config(
                &config_path,
                knowledge_dir.clone(),
                Some(&database),
                &flags(provider, model),
                None,
            )
            .unwrap();
            assert!(!existing);
            assert_eq!(
                config,
                Config::default_with(knowledge_dir.clone(), database.clone(), expected_model)
            );
        }
    }

    // -- search mode ------------------------------------------------------------

    #[test]
    fn search_mode_and_note_follow_the_hybrid_setting() {
        let full = ingest::IngestMode::Full;
        assert_eq!(search_mode(true, true), "hybrid (FTS5 + vector)");
        assert_eq!(search_mode(true, false), "text only (FTS5)");
        assert_eq!(search_mode(false, true), "text only (FTS5)");
        assert_eq!(search_mode(false, false), "text only (FTS5)");
        assert_eq!(text_only_note(true, true, &full), None);
        assert_eq!(text_only_note(false, false, &full), None);
        assert_eq!(
            text_only_note(true, false, &full).as_deref(),
            Some(
                "Note: the index has no vectors, so searches use text only. Run 'lore ingest' \
                 once the embedding model answers to add them."
            )
        );
    }

    // -- index_model_line -------------------------------------------------------

    use lore::embeddings::FakeEmbedder;

    fn index_of(embedder: &FakeEmbedder) -> KnowledgeDB {
        let db = KnowledgeDB::open(Path::new(":memory:")).unwrap();
        db.init().unwrap();
        let identity = EmbeddingIdentity::measure(embedder).unwrap();
        db.clear_all(Some(&identity)).unwrap();
        db
    }

    const FORCE: &str = "Run 'lore ingest --force' to rebuild the index.";

    #[test]
    fn status_names_a_model_of_another_name_without_probing() {
        let db = index_of(&FakeEmbedder::with_model("other-model", 768));

        assert_eq!(
            index_model_line(&db, &FakeEmbedder::new(), false).unwrap(),
            format!(
                "the index was built with other-model but lore is configured for \
                 nomic-embed-text, so searches use text only. {FORCE}"
            )
        );
    }

    #[test]
    fn status_names_a_model_of_another_width_once_it_answers() {
        let db = index_of(&FakeEmbedder::with_dimensions(4));

        assert_eq!(index_model_line(&db, &FakeEmbedder::new(), false), None);
        assert_eq!(
            index_model_line(&db, &FakeEmbedder::new(), true).unwrap(),
            format!(
                "the index holds 4-dimension vectors from nomic-embed-text but \
                 nomic-embed-text returns 768 dimensions, so searches use text only. {FORCE}"
            )
        );
    }

    #[test]
    fn status_names_another_model_behind_the_recorded_name_once_it_answers() {
        let db = index_of(&FakeEmbedder::new());
        let probe = EmbeddingIdentity::measure(&FakeEmbedder::new())
            .unwrap()
            .probe_vector;
        let negated: Vec<f32> = probe.iter().map(|x| -x).collect();
        db.set_metadata(
            "embedding_probe_vector",
            &serde_json::to_string(&negated).unwrap(),
        )
        .unwrap();

        assert_eq!(index_model_line(&db, &FakeEmbedder::new(), false), None);
        assert_eq!(
            index_model_line(&db, &FakeEmbedder::new(), true).unwrap(),
            format!(
                "nomic-embed-text is not the model that built the index under that name: its \
                 vectors match the recorded ones at cosine similarity -1.000, below 0.99, so \
                 'lore ingest' refuses to write. {FORCE}"
            )
        );
    }

    #[test]
    fn status_names_a_probe_mismatch_a_write_recorded_without_calling_the_model() {
        let db = index_of(&FakeEmbedder::new());
        db.set_probe_mismatch(Some(-1.0)).unwrap();

        let silent = lore::embeddings::FailingEmbedder::new(768);
        assert_eq!(
            index_model_line(&db, &silent, false).unwrap(),
            format!(
                "nomic-embed-text is not the model that built the index under that name: its \
                 vectors match the recorded ones at cosine similarity -1.000, below 0.99, so \
                 searches use text only. {FORCE}"
            )
        );
        assert_eq!(db.recorded_probe_mismatch().unwrap(), Some(-1.0));
    }

    #[test]
    fn status_says_a_model_that_answers_as_recorded_again_needs_only_a_plain_ingest() {
        let db = index_of(&FakeEmbedder::new());
        db.set_probe_mismatch(Some(-1.0)).unwrap();

        assert_eq!(
            index_model_line(&db, &FakeEmbedder::new(), true).unwrap(),
            "an earlier write found another model under the name nomic-embed-text, but it now \
             answers as the model that built the index; searches use text only until that \
             record clears. Run 'lore ingest' to clear it."
        );
        assert_eq!(db.recorded_probe_mismatch().unwrap(), Some(-1.0));
    }

    #[test]
    fn status_names_an_unreadable_recorded_identity() {
        let db = index_of(&FakeEmbedder::new());
        db.set_metadata("embedding_probe_vector", "[0.5,").unwrap();

        let line = index_model_line(&db, &FakeEmbedder::new(), true).unwrap();

        assert!(
            line.starts_with("cannot read the index's embedding model (malformed"),
            "{line}"
        );
        assert!(
            line.ends_with(&format!("so 'lore ingest' refuses to write. {FORCE}")),
            "{line}"
        );
    }

    #[test]
    fn status_names_the_width_setting_the_model_contradicts() {
        let db = index_of(&FakeEmbedder::new());

        assert_eq!(
            index_model_line(&db, &FakeEmbedder::new().configured_for(1024), true).unwrap(),
            "nomic-embed-text returns 768-dimension vectors but [ollama] dimensions is 1024, \
             so 'lore ingest' refuses to write. Set [ollama] dimensions to 768 or \"auto\", or \
             configure a model that returns 1024-dimension vectors."
        );
    }

    #[test]
    fn status_is_silent_when_the_model_matches_the_index() {
        let db = index_of(&FakeEmbedder::new());

        assert_eq!(index_model_line(&db, &FakeEmbedder::new(), true), None);
    }
}
