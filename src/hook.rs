// SPDX-License-Identifier: MIT OR Apache-2.0

//! Hook pipeline for Claude Code lifecycle events.
//!
//! Reads JSON from stdin, dispatches on `hook_event_name`, and handles:
//! - `SessionStart`: creates a dedup file, returns meta-instruction + pattern index
//! - `PreToolUse`: extracts a search query, searches, dedup-filters, formats imperatives
//! - `PostToolUse`: on Bash errors, searches with stderr, returns relevant patterns
//! - `PostCompact`: resets dedup, re-emits `SessionStart` content

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::chunking::AppliesWhen;
use crate::config::{self, Config};
use crate::database::{KnowledgeDB, SearchResult};
use crate::embeddings::{Embedder, ProbeError, VectorMismatch, render_failure};
use crate::engine::{self, CallContext};
use crate::lore_debug;
use crate::openai_compatible::{ServerError, redact_url};
use crate::trace;

/// Per-process state for the FTS-fallback warning rate limit.
///
/// Each `lore hook` invocation is typically its own process, so the in-memory
/// state here only dedupes warnings within a single process — multiple embed
/// calls in one hook (rare in current code, possible if the hook shape
/// changes). Cross-process dedup would require persisted state and a TTL,
/// deliberately deferred per the plan.
static LAST_EMITTED_FAILURE_CLASS: Mutex<Option<String>> = Mutex::new(None);

/// Emit the FTS-fallback warning, classifying the error via `ProbeError` and
/// rate-limiting by failure class so the same class within a process does not
/// repeat the warning.
///
/// If the embed error is a `ProbeError` (the common case after U1 wired
/// `Embedder::embed` through `classify_embed_response`), the warning's short
/// reason comes from `render_failure`. Other `anyhow::Error` shapes (kept as a
/// defensive fallback) map to `"unreachable"`.
fn emit_embed_failure_warning(err: &anyhow::Error) {
    let server_error = err.downcast_ref::<ServerError>();
    let short_reason = match server_error {
        Some(e) => e.short(),
        None => err.downcast_ref::<ProbeError>().map_or_else(
            || "unreachable".to_string(),
            |p| render_failure(p).short_reason,
        ),
    };

    let mut last = match LAST_EMITTED_FAILURE_CLASS.lock() {
        Ok(guard) => guard,
        // Lock poisoning here only matters if another thread panicked while
        // holding it — we still want to emit the warning, so recover.
        Err(poisoned) => poisoned.into_inner(),
    };
    if last.as_deref() == Some(short_reason.as_str()) {
        // Suppressed because the previous warning had the same class.
        // Leave a debug breadcrumb so an operator wondering "why didn't I
        // see the warning?" has a thread to pull via `LORE_DEBUG=1`.
        lore_debug!("hook: suppressed repeat Ollama-embed warning (class: {short_reason})");
        return;
    }
    *last = Some(short_reason.clone());
    drop(last);

    if server_error.is_some() {
        eprintln!(
            "Warning: the embedding server failed ({short_reason}), so this search uses text \
             only. Run 'lore status --full' for details."
        );
        return;
    }
    eprintln!(
        "Warning: Ollama embed failed ({short_reason}); falling back to text search. \
         Run 'lore status --full' for details."
    );
}

/// Maximum bytes of a Bash command echoed in `predicate suppress:` debug
/// lines. Predicate-suppression logs name the offending pattern source plus
/// the first ~60 bytes of the command so operators can correlate without
/// flooding the terminal with long pipelines.
const PREDICATE_LOG_CMD_HEAD_BYTES: usize = 60;

// ---------------------------------------------------------------------------
// Input / output types
// ---------------------------------------------------------------------------

/// Deserialized from stdin JSON. All fields optional except `hook_event_name`.
#[derive(Debug, Deserialize)]
pub struct HookInput {
    pub hook_event_name: String,
    pub session_id: Option<String>,
    pub tool_name: Option<String>,
    pub tool_input: Option<serde_json::Value>,
    pub agent_type: Option<String>,
    pub transcript_path: Option<String>,
    pub tool_response: Option<serde_json::Value>,
}

/// Written to stdout as JSON.
///
/// Every emitting hook event uses the `hookSpecificOutput.additionalContext`
/// envelope so the payload lands in the model's conversation as a system
/// reminder. `PostCompact` is the one event that suppresses output entirely
/// (Claude Code's validator rejects `hookSpecificOutput` there and the
/// chip-only `systemMessage` envelope never reaches the model — see
/// `docs/hook-pipeline-reference.md`).
#[derive(Debug, Serialize)]
pub struct HookOutput {
    #[serde(rename = "hookSpecificOutput")]
    pub hook_specific_output: HookSpecificOutput,
    /// A line Claude Code shows the user and keeps out of the model's context.
    #[serde(rename = "systemMessage", skip_serializing_if = "Option::is_none")]
    pub system_message: Option<String>,
}

impl HookOutput {
    /// Build the `additionalContext` envelope for the given event.
    ///
    // The event name is a `&str` for now because there are only four valid
    // values and all call sites use string literals. If a fifth event or a
    // re-prime workaround lands, tighten this to a typed `HookEventName` enum
    // to remove the typo class at compile time.
    pub fn additional_context(hook_event_name: &str, additional_context: String) -> Self {
        Self {
            hook_specific_output: HookSpecificOutput {
                hook_event_name: hook_event_name.to_string(),
                additional_context,
            },
            system_message: None,
        }
    }

    /// The envelope for a configuration that failed to load: one line for the
    /// user, the full `error` for the agent.
    pub fn config_error(hook_event_name: &str, error: &str) -> Self {
        Self {
            system_message: Some(
                "lore is not running: its configuration did not load. Run `lore status` for details."
                    .to_string(),
            ),
            ..Self::additional_context(
                hook_event_name,
                format!("lore is not running, so no patterns are injected. {error}"),
            )
        }
    }
}

/// The payload nested inside `HookOutput`.
#[derive(Debug, Serialize)]
pub struct HookSpecificOutput {
    #[serde(rename = "hookEventName")]
    pub hook_event_name: String,
    #[serde(rename = "additionalContext")]
    pub additional_context: String,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Read stdin and parse as `HookInput`.
pub fn read_input() -> anyhow::Result<HookInput> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    let input: HookInput = serde_json::from_str(&buf)?;
    Ok(input)
}

/// Main dispatcher. Returns `Some(HookOutput)` when context should be
/// injected, or `None` when the hook should produce no output.
pub fn handle_hook(
    input: &HookInput,
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
) -> anyhow::Result<Option<HookOutput>> {
    lore_debug!(
        "hook event={} session={} tool={}",
        input.hook_event_name,
        input.session_id.as_deref().unwrap_or("none"),
        input.tool_name.as_deref().unwrap_or("none"),
    );

    let result = match input.hook_event_name.as_str() {
        "SessionStart" => handle_session_start(input, db, config),
        "PreToolUse" => handle_pre_tool_use(input, db, embedder, config),
        "PostToolUse" => handle_post_tool_use(input, db, embedder, config),
        "PostCompact" => handle_post_compact(input, db, config),
        _ => {
            lore_debug!("unknown event, producing no output");
            Ok(None)
        }
    };

    match &result {
        Ok(Some(_)) => lore_debug!("hook producing output"),
        Ok(None) => lore_debug!("hook producing no output"),
        Err(e) => lore_debug!("hook error: {e}"),
    }

    result
}

// ---------------------------------------------------------------------------
// Event handlers
// ---------------------------------------------------------------------------

/// Handle `SessionStart`: create dedup file, return meta-instruction + pattern index.
fn handle_session_start(
    input: &HookInput,
    db: &KnowledgeDB,
    config: &Config,
) -> anyhow::Result<Option<HookOutput>> {
    let start = std::time::Instant::now();
    let dedup_path = session_dedup_path(input);
    if let Some(ref path) = dedup_path
        && let Err(e) = reset_dedup(path)
    {
        eprintln!("lore hook: failed to create dedup file: {e}");
        lore_debug!("SessionStart dedup reset error: {e}");
    }

    let context = format_session_context(db, &config.knowledge_dir)?;

    if config.trace_enabled()
        && let Some(session_id) = input.session_id.as_deref()
    {
        emit_session_start_trace(config, session_id, start);
        // Lazy maintenance: 24h-throttled compress + prune. Fire-and-forget;
        // failures degrade to `LORE_DEBUG` diagnostics inside the maintenance
        // module.
        if let Some(trace_dir) = resolve_trace_dir() {
            let _ = trace::maintenance::run_lazy(
                &trace_dir,
                config.trace.retain_days,
                config.trace.gzip_older_than_days,
            );
        }
    }

    Ok(Some(HookOutput::additional_context(
        "SessionStart",
        context,
    )))
}

/// Handle `PreToolUse`: extract query, search, predicate-filter, dedup-filter,
/// format imperatives.
///
/// Ordering matters and is load-bearing for invariants tested elsewhere:
///
/// 1. **`skip_agent` runs FIRST** — Explore / Plan subagents short-circuit
///    before the eager transcript-tail read in `to_call_context`. Preserves
///    the existing zero-I/O guarantee for read-only subagent calls.
/// 2. Build the [`CallContext`] once via [`HookInput::to_call_context`]
///    (eager transcript-tail read happens here for non-skip paths).
/// 3. Engine [`engine::extract_query`] for the FTS query string.
/// 4. [`search_with_threshold`] for seeds.
/// 5. [`expand_to_siblings`] to pull every chunk of each matched source.
/// 6. **Predicate filter** (Track 1, R8): for each universal chunk with a
///    non-`None` `applies_when_json`, deserialise to [`AppliesWhen`] and
///    call [`engine::evaluate_applies_when`]. Suppressed chunks are dropped
///    from the local `Vec<SearchResult>` BEFORE the dedup call, so the
///    dedup file never records their ids — neither read-side nor write-side
///    (per the dedup-bypass-on-suppression invariant; pinned by the
///    `predicate_filter_byte_for_byte_dedup_file_unchanged_on_suppression`
///    integration test).
/// 7. [`dedup_filter_and_record`] on the surviving chunks.
/// 8. [`format_imperative`] + emit `additionalContext`.
#[allow(clippy::too_many_lines)]
fn handle_pre_tool_use(
    input: &HookInput,
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
) -> anyhow::Result<Option<HookOutput>> {
    let start = std::time::Instant::now();
    // 1. skip_agent FIRST — before the eager transcript-tail read so
    //    Explore/Plan subagents never trigger filesystem I/O.
    if skip_agent(input) {
        lore_debug!("skipping subagent");
        return Ok(None);
    }

    // 2. Build the CallContext once. The eager transcript-tail read with
    //    `$HOME` validation happens inside `to_call_context` — adapter-only
    //    filesystem responsibility (engine remains disk-I/O-free, see
    //    `tests/invariants.rs`).
    let cc = input.to_call_context();

    // 3. Engine query extraction. The components shape — (inferred
    //    languages, cleaned enrichment terms) — feeds the U5 structural
    //    retrieval gate directly; we still assemble a legacy FTS string
    //    that feeds the keyword search and the debug log, never the embedder.
    let t_query = std::time::Instant::now();
    let extracted = engine::extract_query(&cc);
    let query_extract_ms = elapsed_ms(t_query);
    let Some((inferred_langs, cleaned_terms)) = extracted else {
        lore_debug!("no query extracted from tool input");
        return Ok(None);
    };
    let query = engine::assemble_fts_query(&inferred_langs, &cleaned_terms).unwrap_or_default();

    lore_debug!("extracted query: {query} inferred={inferred_langs:?}");

    // 4. Hybrid / FTS search with the configured relevance floor and
    //    the structural language gate. `search_gated_traced`
    //    returns (results, search-side phases, scored candidates). The hook scope layers
    //    in the query-extract / predicate / dedup phases as they run.
    let (seeds, mut phases, search_trace) = search_gated_traced(
        db,
        embedder,
        config,
        &query,
        &cleaned_terms,
        &inferred_langs,
        config.trace_enabled() && input.session_id.is_some(),
    )?;
    phases.query_extract_ms = Some(query_extract_ms);

    // 5. Sibling expansion + 6. predicate filter + 7. dedup. Each step
    //    can collapse the candidate set to empty; the trace write at
    //    step 8 must still see the final state (possibly empty) so
    //    `lore trace why` can explain "we searched, nothing survived".
    let mut post_search =
        PostSearchTrace::new(config.trace_enabled() && input.session_id.is_some());
    let combined = if seeds.is_empty() {
        lore_debug!("search returned no results");
        Vec::new()
    } else {
        let seed_universal = seeds.iter().filter(|r| r.is_universal).count();
        let expanded = expand_to_siblings(db, &seeds);
        post_search.after_expansion(&search_trace.candidates, &expanded);
        lore_debug!(
            "expand: {} seeds -> {} after sibling expansion ({} universal seeds)",
            seeds.len(),
            expanded.len(),
            seed_universal,
        );
        let t_predicate = std::time::Instant::now();
        let after_predicate = apply_predicate_filter(expanded, &cc);
        phases.predicate_filter_ms = Some(elapsed_ms(t_predicate));
        post_search.after_predicate(&after_predicate);
        if after_predicate.is_empty() {
            lore_debug!("nothing to inject after predicate filter");
            Vec::new()
        } else {
            let dedup_path = session_dedup_path(input);
            let t_dedup = std::time::Instant::now();
            let merged = if let Some(ref path) = dedup_path
                && path.exists()
            {
                let pre_count = after_predicate.len();
                match dedup_filter_and_record(path, &store_id(config), &after_predicate) {
                    Ok(filtered) => {
                        let kept_universal = filtered
                            .iter()
                            .filter(|r| r.is_universal && r.applies_when_json.is_none())
                            .count();
                        lore_debug!(
                            "dedup: {} before -> {} after ({} universal kept by read-bypass) ({})",
                            pre_count,
                            filtered.len(),
                            kept_universal,
                            path.display()
                        );
                        filtered
                    }
                    Err(e) => {
                        eprintln!("lore hook: dedup filter error: {e}");
                        lore_debug!("dedup filter error (continuing without dedup): {e}");
                        after_predicate
                    }
                }
            } else {
                lore_debug!("dedup inactive (no session file)");
                after_predicate
            };
            phases.dedup_ms = Some(elapsed_ms(t_dedup));
            post_search.after_dedup(&merged);
            if merged.is_empty() {
                lore_debug!("nothing to inject after expansion + dedup");
            } else {
                let kept_universal = merged.iter().filter(|r| r.is_universal).count();
                let kept_ranked = merged.len() - kept_universal;
                let sources: HashSet<&str> =
                    merged.iter().map(|r| r.source_file.as_str()).collect();
                lore_debug!(
                    "injecting {} chunks ({} universal + {} ranked) from {} sources",
                    merged.len(),
                    kept_universal,
                    kept_ranked,
                    sources.len()
                );
            }
            merged
        }
    };

    // 8. Trace write (Track 2 Observability). Fire-and-forget; gated by
    //    `Config::trace_enabled()`. Slot is post-dedup, pre-format so the
    //    record reflects the actually-injected chunk set. The record is
    //    written on EVERY invocation that produced a usable query —
    //    including the "search returned nothing" case — so `lore trace
    //    why` can explain why a tool call wasn't enriched.
    if config.trace_enabled()
        && let Some(session_id) = input.session_id.as_deref()
    {
        emit_pre_tool_use_trace(
            config,
            session_id,
            &cc,
            Some(query.clone()),
            &inferred_langs,
            &combined,
            search_trace,
            post_search,
            phases,
            start,
        );
    }

    if combined.is_empty() {
        return Ok(None);
    }

    // 9. Format and emit.
    let context = format_imperative(&combined);

    Ok(Some(HookOutput::additional_context("PreToolUse", context)))
}

/// Apply the universal-pattern predicate filter to a list of expanded chunks.
///
/// For each chunk where `is_universal == true` AND `applies_when_json` is
/// `Some`, deserialise to [`AppliesWhen`] and call
/// [`engine::evaluate_applies_when`]. Suppressed chunks are dropped from the
/// returned `Vec`. Universal chunks without `applies_when_json` (or whose
/// JSON fails to deserialise — defensive R11 fallback) pass through
/// unchanged. Non-universal chunks are NOT subject to the predicate (Track 1
/// scope per R8).
///
/// Emits two `LORE_DEBUG`-gated trace shapes:
///
/// * Per-suppression: `predicate suppress: <pattern> tool=<tool>
///   cmd_head="<cmd>"` — pattern source and command head are passed through
///   [`sanitize_for_log`]; command head is byte-truncated at
///   [`PREDICATE_LOG_CMD_HEAD_BYTES`] via [`engine::truncate_str`].
/// * Aggregate: `predicate: N before -> M after (K suppressed)` once at the
///   end.
fn apply_predicate_filter(chunks: Vec<SearchResult>, cc: &CallContext) -> Vec<SearchResult> {
    let before = chunks.len();
    let mut suppressed: usize = 0;

    let kept: Vec<SearchResult> = chunks
        .into_iter()
        .filter(|r| {
            // Non-universal chunks bypass the predicate entirely (R8).
            if !r.is_universal {
                return true;
            }
            // Universal chunks with no predicate fire as today (R11).
            let Some(json) = r.applies_when_json.as_deref() else {
                return true;
            };
            // Defensive: a runtime parse failure should be impossible after
            // U2's parser produces the JSON, but if it ever happens we
            // treat the chunk as if no predicate were set (R11 fallback)
            // rather than silently suppressing it.
            let aw: AppliesWhen = match serde_json::from_str(json) {
                Ok(aw) => aw,
                Err(e) => {
                    lore_debug!(
                        "predicate parse error: {} ({}); firing unrestricted",
                        sanitize_for_log(&r.source_file),
                        sanitize_for_log(&e.to_string()),
                    );
                    return true;
                }
            };
            if engine::evaluate_applies_when(&aw, cc) {
                return true;
            }
            // Suppressed — emit per-suppression debug line and drop.
            // Log only the first whitespace-delimited token so secrets in
            // command args (e.g. `gh auth login --token XXX`) do not leak
            // through `LORE_DEBUG=1`. Operators still see the command class
            // (e.g. `gh`, `sudo`); the rest stays out of stderr.
            suppressed += 1;
            let cmd_head = cc
                .command
                .as_deref()
                .and_then(|c| c.split_whitespace().next())
                .map_or("", |first| {
                    engine::truncate_str(first, PREDICATE_LOG_CMD_HEAD_BYTES)
                });
            lore_debug!(
                "predicate suppress: {} tool={} cmd_head=\"{}\"",
                sanitize_for_log(&r.source_file),
                cc.tool_name.as_deref().unwrap_or(""),
                sanitize_for_log(cmd_head),
            );
            false
        })
        .collect();

    lore_debug!(
        "predicate: {} before -> {} after ({} suppressed)",
        before,
        kept.len(),
        suppressed,
    );

    kept
}

/// Expand a result slice to include all sibling chunks from the matched
/// source files (e.g. if Error Handling matched, also inject Functions and
/// Naming from the same document). Falls back to the original slice when
/// the database query fails.
fn expand_to_siblings(db: &KnowledgeDB, seeds: &[SearchResult]) -> Vec<SearchResult> {
    if seeds.is_empty() {
        return Vec::new();
    }
    let source_files: Vec<&str> = {
        let mut seen = HashSet::new();
        seeds
            .iter()
            .filter_map(|r| {
                if seen.insert(r.source_file.as_str()) {
                    Some(r.source_file.as_str())
                } else {
                    None
                }
            })
            .collect()
    };
    db.chunks_by_sources(&source_files)
        .unwrap_or_else(|_| seeds.to_vec())
}

/// Handle `PostCompact`: truncate the per-session dedup file so the next
/// `PreToolUse` re-injects relevant patterns on demand. Produces no hook
/// output.
///
/// Claude Code's hook output validator rejects `hookSpecificOutput` for the
/// `PostCompact` event, leaving only the chip-only `systemMessage` envelope
/// — which renders as a transient terminal notification and never enters the
/// model's context. Rather than emit a noisy, useless chip on every
/// compaction, we suppress the output entirely. The handler is retained (and
/// still receives `db` / `config`) so future iterations can layer cleverer
/// re-prime mechanisms here when an envelope arrives. The roadmap tracks
/// candidate workarounds.
#[allow(clippy::unnecessary_wraps)] // returns Result to keep the handler signature uniform with peers
fn handle_post_compact(
    input: &HookInput,
    _db: &KnowledgeDB,
    config: &Config,
) -> anyhow::Result<Option<HookOutput>> {
    let start = std::time::Instant::now();
    let dedup_path = session_dedup_path(input);
    if let Some(ref path) = dedup_path
        && let Err(e) = reset_dedup(path)
    {
        eprintln!("lore hook: failed to truncate dedup file: {e}");
        lore_debug!("PostCompact dedup reset error: {e}");
    }

    if config.trace_enabled()
        && let Some(session_id) = input.session_id.as_deref()
    {
        emit_post_compact_trace(session_id, start);
    }

    Ok(None)
}

/// Handle `PostToolUse`: on Bash errors, search with stderr and return patterns.
fn handle_post_tool_use(
    input: &HookInput,
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
) -> anyhow::Result<Option<HookOutput>> {
    let start = std::time::Instant::now();
    // Only handle Bash tool errors.
    if input.tool_name.as_deref() != Some("Bash") {
        return Ok(None);
    }

    let Some(ref response) = input.tool_response else {
        return Ok(None);
    };

    // Check for non-zero exit code. Handle both `exit_code` and `exitCode`.
    let exit_code = response
        .get("exit_code")
        .or_else(|| response.get("exitCode"))
        .and_then(serde_json::Value::as_i64);

    match exit_code {
        Some(0) | None => return Ok(None),
        Some(_) => {} // non-zero — proceed
    }

    // Extract stderr. Try top-level `stderr`, then nested under `result`.
    let stderr = response
        .get("stderr")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            response
                .get("result")
                .and_then(|r| r.get("stderr"))
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or("");

    if stderr.is_empty() {
        lore_debug!("PostToolUse: empty stderr, skipping");
        return Ok(None);
    }

    // Use stderr as a search query (clean it into terms).
    let terms = engine::split_into_words(stderr);
    let cleaned = engine::clean_terms(&terms);
    if cleaned.is_empty() {
        return Ok(None);
    }

    let query = cleaned.join(" OR ");
    let embed_text = cleaned.join(" ");
    lore_debug!("PostToolUse: error query: {query}");
    let session_id = input
        .session_id
        .as_deref()
        .filter(|_| config.trace_enabled());
    let (results, phases, search_trace) = search_pipeline_traced(
        db,
        embedder,
        config,
        &query,
        &embed_text,
        &[],
        &[],
        true,
        session_id.is_some(),
        false,
    )?;

    if let Some(session_id) = session_id {
        let cc = input.to_call_context();
        emit_post_tool_use_trace(
            config,
            session_id,
            &cc,
            Some(query.clone()),
            &results,
            search_trace,
            phases,
            start,
        );
    }

    if results.is_empty() {
        lore_debug!("PostToolUse: no results for error query");
        return Ok(None);
    }

    lore_debug!(
        "PostToolUse: injecting {} error-context chunks",
        results.len()
    );

    let context = format_imperative(&results);
    Ok(Some(HookOutput::additional_context("PostToolUse", context)))
}

/// The relevance gate's decision for one candidate.
///
/// With a query embedding a chunk passes when its cosine similarity reaches
/// the floor for its class (`min_similarity_universal` for universal chunks)
/// or, when `keyword_override` is set, when its keyword strength reaches
/// that. Without one it passes only on keyword strength reaching
/// `min_keyword`, universal chunks included. Every bound is inclusive.
///
/// Pure so unit tests can exercise each branch without a database.
fn gate_passes(
    search: &config::SearchConfig,
    is_universal: bool,
    similarity: Option<f64>,
    keyword: Option<f64>,
    embedded: bool,
) -> bool {
    if !embedded {
        return keyword.is_some_and(|k| k >= search.min_keyword);
    }
    let floor = if is_universal {
        search.effective_min_similarity_universal()
    } else {
        search.min_similarity
    };
    similarity.is_some_and(|s| s >= floor)
        || search
            .keyword_override
            .is_some_and(|o| keyword.is_some_and(|k| k >= o))
}

/// Keyword strength of a candidate: the negated BM25 score of the FTS branch
/// that found it, or `None` when no FTS branch did.
fn keyword_strength(r: &SearchResult) -> Option<f64> {
    match (r.score_fts_fallback, r.score_fts_structural) {
        (Some(a), Some(b)) => Some((-a).max(-b)),
        (Some(s), None) | (None, Some(s)) => Some(-s),
        (None, None) => None,
    }
}

/// The relevance gate's verdict on one candidate, with the two scores it read.
struct GateDecision {
    result: SearchResult,
    similarity: Option<f64>,
    keyword: Option<f64>,
    passed: bool,
}

/// Run the relevance gate over `results`, logging one line per candidate.
/// Returns every candidate in candidate order, passed or not.
fn apply_relevance_gate(
    db: &KnowledgeDB,
    search: &config::SearchConfig,
    query_embedding: Option<&[f32]>,
    results: Vec<SearchResult>,
) -> Vec<GateDecision> {
    let embedded = query_embedding.is_some();
    let mut decisions = Vec::new();
    for r in results {
        let similarity = query_embedding.and_then(|q| match db.chunk_embedding(&r.id) {
            Ok(stored) => stored.map(|v| crate::embeddings::cosine_similarity(q, &v)),
            Err(e) => {
                lore_debug!("gate: cannot read the stored vector of {}: {e}", r.id);
                None
            }
        });
        let keyword = keyword_strength(&r);
        let pass = gate_passes(search, r.is_universal, similarity, keyword, embedded);
        lore_debug!(
            "gate: cos={} kw={} universal={} pass={pass} source={} title={}",
            similarity.map_or_else(|| "-".to_string(), |s| format!("{s:.4}")),
            keyword.map_or_else(|| "-".to_string(), |k| format!("{k:.4}")),
            r.is_universal,
            sanitize_for_log(&r.source_file),
            sanitize_for_log(&r.title),
        );
        decisions.push(GateDecision {
            result: r,
            similarity,
            keyword,
            passed: pass,
        });
    }
    decisions
}

/// How many candidates answer a search that no candidate passed the gate for.
const CLOSEST_MATCH_COUNT: usize = 3;

/// The answer to an interactive search: the candidates that passed the gate,
/// or, when none did, the closest few, marked as such. Never both.
#[derive(Debug)]
pub struct SearchAnswer {
    pub results: Vec<SearchResult>,
    pub closest_match: bool,
}

/// Turn the gate's decisions into an answer. Passing candidates go universal
/// first, then ranked ones capped at `top_k`. When none passed and
/// `closest_fallback` is set, the first `min(3, top_k)` candidates in
/// search order stand in, whatever the gate said of them.
///
/// The hook never sets `closest_fallback`; `lore search` and MCP
/// `search_patterns` always do. Pure so the decision is testable without a
/// database.
fn select_answer(
    decisions: Vec<GateDecision>,
    top_k: usize,
    closest_fallback: bool,
) -> SearchAnswer {
    if closest_fallback && !decisions.iter().any(|d| d.passed) {
        let results: Vec<SearchResult> = decisions
            .into_iter()
            .take(CLOSEST_MATCH_COUNT.min(top_k))
            .map(|d| d.result)
            .collect();
        lore_debug!(
            "search: no candidate passed the gate, {} closest matches",
            results.len()
        );
        return SearchAnswer {
            results,
            closest_match: true,
        };
    }

    // Partition to apply `top_k` to ranked non-universal rows only — universal
    // rows remain uncapped — then flatten with universal ordered first.
    let (mut universal, mut ranked): (Vec<_>, Vec<_>) = decisions
        .into_iter()
        .filter(|d| d.passed)
        .map(|d| d.result)
        .partition(|r| r.is_universal);
    ranked.truncate(top_k);

    lore_debug!(
        "search: {} universal + {} ranked (top_k={top_k})",
        universal.len(),
        ranked.len(),
    );

    universal.append(&mut ranked);
    SearchAnswer {
        results: universal,
        closest_match: false,
    }
}

/// Gate `results` for an interactive search and decide between the strong
/// matches and the closest-match fallback. `query_embedding` is the vector the
/// results were searched with, or `None` for a text-only search.
pub(crate) fn gate_or_closest(
    db: &KnowledgeDB,
    search: &config::SearchConfig,
    query_embedding: Option<&[f32]>,
    results: Vec<SearchResult>,
) -> SearchAnswer {
    let decisions = apply_relevance_gate(db, search, query_embedding, results);
    select_answer(decisions, search.top_k, true)
}

/// What the search pipeline saw before sibling expansion, kept for the trace.
#[derive(Default)]
struct SearchTrace {
    /// `true` when the answer is the closest-match fallback.
    closest_match: bool,
    /// One row per hit the gate scored, in search order.
    candidates: Vec<trace::CandidateRecord>,
    /// `None` when the pipeline made no attempt to embed the query.
    embedding: Option<trace::OllamaState>,
}

/// What sibling expansion, the predicate filter and dedup did to the scored
/// hits, kept for the trace. Inert when tracing is off.
#[derive(Default)]
struct PostSearchTrace {
    enabled: bool,
    /// Rows for expanded chunks the gate never scored.
    unscored: Vec<trace::CandidateRecord>,
    predicate_evaluated: HashSet<String>,
    predicate_suppressed: HashSet<String>,
    deduped: HashSet<String>,
}

impl PostSearchTrace {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    fn after_expansion(&mut self, scored: &[trace::CandidateRecord], expanded: &[SearchResult]) {
        if !self.enabled {
            return;
        }
        let scored: HashSet<&str> = scored.iter().map(|c| c.chunk_id.as_str()).collect();
        self.unscored = expanded
            .iter()
            .filter(|r| !scored.contains(r.id.as_str()))
            .map(candidate_row)
            .collect();
        self.predicate_evaluated = id_set(expanded);
    }

    fn after_predicate(&mut self, kept: &[SearchResult]) {
        if !self.enabled {
            return;
        }
        let kept = id_set(kept);
        self.predicate_suppressed = self
            .predicate_evaluated
            .difference(&kept)
            .cloned()
            .collect();
    }

    fn after_dedup(&mut self, injected: &[SearchResult]) {
        if !self.enabled {
            return;
        }
        let injected = id_set(injected);
        self.deduped = self
            .predicate_evaluated
            .iter()
            .filter(|id| !self.predicate_suppressed.contains(*id) && !injected.contains(*id))
            .cloned()
            .collect();
    }
}

fn id_set(results: &[SearchResult]) -> HashSet<String> {
    results.iter().map(|r| r.id.clone()).collect()
}

/// One trace row per gate decision, carrying the gate's scores and verdict.
fn scored_rows(decisions: &[GateDecision]) -> Vec<trace::CandidateRecord> {
    decisions
        .iter()
        .map(|d| {
            let mut row = candidate_row(&d.result);
            row.similarity = d.similarity;
            row.keyword_strength = d.keyword;
            row.above_threshold = d.passed;
            row
        })
        .collect()
}

/// Flag the rows of `ranked` hits that fall beyond `top_k`.
fn mark_cut_by_top_k(rows: &mut [trace::CandidateRecord], ranked: &[SearchResult], top_k: usize) {
    if ranked.len() <= top_k {
        return;
    }
    let cut: HashSet<&str> = ranked[top_k..].iter().map(|r| r.id.as_str()).collect();
    for row in rows {
        row.cut_by_top_k = cut.contains(row.chunk_id.as_str());
    }
}

/// Shared search pipeline: embed, hybrid search, threshold filter,
/// partition-and-cap, then flatten into a single `Vec<SearchResult>` with
/// universal chunks ordered first, followed by ranked non-universal chunks
/// capped at `config.search.top_k`.
///
/// Universal chunks are additive beyond `top_k` — they are re-injected on
/// every relevant `PreToolUse` call regardless of cap. Non-universal chunks
/// respect `top_k`. Every returned row carries `is_universal` so callers
/// that need to treat the two classes differently (e.g. `dedup_filter_and_record`)
/// can read the flag directly.
///
/// Called by `cmd_search`, the `PreToolUse` handler, and the `PostToolUse`
/// handler so all three share the same pipeline and cannot drift.
pub fn search_with_threshold(
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
    query: &str,
) -> anyhow::Result<(Vec<SearchResult>, trace::Phases)> {
    search_pipeline_traced(
        db,
        embedder,
        config,
        query,
        query,
        &[],
        &[],
        true,
        false,
        false,
    )
    .map(|(results, phases, _)| (results, phases))
}

/// [`search_with_threshold`] for `lore search`: when no candidate passes the
/// gate, the answer is the closest few, marked. `warn` prints the mismatch and
/// embedding-failure warnings on stderr; `lore search --json` leaves it off.
pub fn search_with_closest_fallback(
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
    query: &str,
    warn: bool,
) -> anyhow::Result<(SearchAnswer, trace::Phases)> {
    search_pipeline_traced(
        db,
        embedder,
        config,
        query,
        query,
        &[],
        &[],
        warn,
        false,
        true,
    )
    .map(|(results, phases, trace)| {
        (
            SearchAnswer {
                results,
                closest_match: trace.closest_match,
            },
            phases,
        )
    })
}

/// U5-aware variant of [`search_with_threshold`] that passes an
/// inferred-language set and a cleaned enrichment-term list to the
/// structural retrieval gate. The bare [`search_with_threshold`]
/// wrapper above retains the pre-U5 shape (FTS string only) for
/// surfaces that have not yet learned about the structural gate.
///
/// When `inferred_langs` is empty the structural FTS branch is
/// skipped and the vector path admits only undeclared chunks. The `query` argument
/// is the pre-assembled FTS5 query string (used for the unrestricted hybrid
/// path; the embedder gets `inferred_langs` then `cleaned_terms`, joined by
/// spaces), while `cleaned_terms` is the matching term list the structural
/// branches consume directly.
#[allow(clippy::too_many_arguments)]
pub fn search_with_threshold_gated(
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
    query: &str,
    cleaned_terms: &[String],
    inferred_langs: &[String],
) -> anyhow::Result<(Vec<SearchResult>, trace::Phases)> {
    search_gated_traced(
        db,
        embedder,
        config,
        query,
        cleaned_terms,
        inferred_langs,
        false,
    )
    .map(|(results, phases, _)| (results, phases))
}

/// [`search_with_threshold_gated`] that also returns what the gate scored.
fn search_gated_traced(
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
    query: &str,
    cleaned_terms: &[String],
    inferred_langs: &[String],
    trace: bool,
) -> anyhow::Result<(Vec<SearchResult>, trace::Phases, SearchTrace)> {
    let embed_text = inferred_langs
        .iter()
        .chain(cleaned_terms)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let embed_text = if embed_text.is_empty() {
        query
    } else {
        &embed_text
    };
    search_pipeline_traced(
        db,
        embedder,
        config,
        query,
        embed_text,
        cleaned_terms,
        inferred_langs,
        true,
        trace,
        false,
    )
}

/// The vector for the hybrid half of a search, or `None` when the search
/// must use text only: the index has no vector table, records another model
/// than the embedder's or a probe mismatch a write found, the embedding
/// fails, or the vector's width differs from the index's. `warn_on_mismatch`
/// prints a model, probe or width mismatch, or the embedding failure, on
/// stderr.
fn query_vector(
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    embed_text: &str,
    warn_on_mismatch: bool,
    phases: &mut trace::Phases,
    embedding: &mut Option<trace::OllamaState>,
) -> Option<Vec<f32>> {
    let fallback = |mismatch: VectorMismatch| {
        if warn_on_mismatch {
            eprintln!("Warning: {mismatch}.");
        }
        lore_debug!("search: {mismatch}");
    };

    let vector_width = db.vector_dimensions();
    if matches!(vector_width, Ok(None)) {
        lore_debug!("search: index has no vector table, text search only");
        return None;
    }
    let recorded = db.recorded_embedding_model().ok().flatten();
    if let Some(mismatch) = VectorMismatch::of_model(recorded.as_ref(), embedder).or_else(|| {
        VectorMismatch::of_recorded_probe(embedder, db.recorded_probe_mismatch().ok().flatten())
    }) {
        fallback(mismatch);
        return None;
    }

    lore_debug!("search: embed text={embed_text:?}");
    let t_embed = std::time::Instant::now();
    let outcome = embedder.embed(embed_text);
    phases.embedding_ms = Some(elapsed_ms(t_embed));
    let v = match outcome {
        Ok(v) => v,
        Err(e) => {
            *embedding = Some(trace::OllamaState {
                embedding_succeeded: false,
                embedding_dims: None,
            });
            if warn_on_mismatch {
                emit_embed_failure_warning(&e);
            }
            lore_debug!("search: embedding failed: {e}");
            return None;
        }
    };
    lore_debug!("search: embedding succeeded ({} dims)", v.len());
    if let Ok(Some(width)) = vector_width
        && let Some(mismatch) =
            VectorMismatch::of_width(recorded.as_ref(), embedder, width, v.len())
    {
        *embedding = Some(trace::OllamaState {
            embedding_succeeded: false,
            embedding_dims: Some(v.len()),
        });
        fallback(mismatch);
        return None;
    }
    *embedding = Some(trace::OllamaState {
        embedding_succeeded: true,
        embedding_dims: Some(v.len()),
    });
    Some(v)
}

#[allow(clippy::too_many_arguments)]
fn search_pipeline_traced(
    db: &KnowledgeDB,
    embedder: &dyn Embedder,
    config: &Config,
    query: &str,
    embed_text: &str,
    cleaned_terms: &[String],
    inferred_langs: &[String],
    warn_on_mismatch: bool,
    tracing: bool,
    closest_fallback: bool,
) -> anyhow::Result<(Vec<SearchResult>, trace::Phases, SearchTrace)> {
    lore_debug!(
        "search: query={query:?} inferred={:?} hybrid={} top_k={}",
        inferred_langs,
        config.search.hybrid,
        config.search.top_k,
    );

    let mut phases = trace::Phases::default();
    let mut embedding = None;
    let query_embedding = if config.search.hybrid {
        query_vector(
            db,
            embedder,
            embed_text,
            warn_on_mismatch,
            &mut phases,
            &mut embedding,
        )
    } else {
        None
    };

    // Over-fetch by 10× so universal chunks scattered in the ranking still
    // surface — the additive promise only works if search sees the universal
    // rows. `saturating_mul` bounds the cost when `top_k` is already large.
    let overfetch_limit = config.search.top_k.saturating_mul(10);
    let t_search = std::time::Instant::now();
    let results = if cleaned_terms.is_empty() && inferred_langs.is_empty() {
        // Caller didn't supply the structured shape (CLI `lore search`
        // path): fall back to the pre-U5 unrestricted hybrid search so
        // user-typed natural-language queries don't lose results.
        db.search_hybrid(query, query_embedding.as_deref(), overfetch_limit)?
    } else {
        db.search_hybrid_gated(
            cleaned_terms,
            inferred_langs,
            query_embedding.as_deref(),
            overfetch_limit,
        )?
    };
    let search_ms = elapsed_ms(t_search);
    // Attribute the database time to whichever pathway dominated.
    // The DB layer doesn't expose a per-branch breakdown — splitting
    // properly would mean threading timers through search_hybrid_n.
    // For now, "did we have a vector branch?" determines attribution:
    // it tells operators whether their slow tool calls are vector-bound
    // or FTS-only, which is the question the dogfooding workstream
    // needs answered.
    if query_embedding.is_some() {
        phases.search_vector_ms = Some(search_ms);
    } else {
        phases.search_fts_ms = Some(search_ms);
    }
    lore_debug!("search: {} raw results", results.len());

    let before = results.len();
    let decisions = apply_relevance_gate(db, &config.search, query_embedding.as_deref(), results);
    let passed = decisions.iter().filter(|d| d.passed).count();
    lore_debug!(
        "search: gate min_similarity={:.4} min_similarity_universal={:.4} min_keyword={:.4} \
         keyword_override={} embedded={} filtered {} -> {}",
        config.search.min_similarity,
        config.search.effective_min_similarity_universal(),
        config.search.min_keyword,
        config
            .search
            .keyword_override
            .map_or_else(|| "none".to_string(), |o| format!("{o:.4}")),
        query_embedding.is_some(),
        before,
        passed,
    );
    if query_embedding.is_some() {
        for d in decisions.iter().filter(|d| d.passed) {
            if let Some(s) = d.similarity {
                lore_debug!("  {s:.4} {}", sanitize_for_log(&d.result.title));
            }
        }
    }
    let candidates = if tracing {
        let mut rows = scored_rows(&decisions);
        let ranked: Vec<SearchResult> = decisions
            .iter()
            .filter(|d| d.passed && !d.result.is_universal)
            .map(|d| d.result.clone())
            .collect();
        mark_cut_by_top_k(&mut rows, &ranked, config.search.top_k);
        rows
    } else {
        Vec::new()
    };
    let answer = select_answer(decisions, config.search.top_k, closest_fallback);
    Ok((
        answer.results,
        phases,
        SearchTrace {
            closest_match: answer.closest_match,
            candidates,
            embedding,
        },
    ))
}

// ---------------------------------------------------------------------------
// Session context formatting
// ---------------------------------------------------------------------------

/// Format the meta-instruction + compact pattern index returned at session
/// start and after compaction.
///
/// Invokes `git rev-parse` against `knowledge_dir` (via [`crate::git::is_git_repo`])
/// to decide whether to inject the git advisory paragraph. `SessionStart` and
/// `PostCompact` are infrequent events, so the per-call subprocess cost is
/// acceptable.
fn format_session_context(db: &KnowledgeDB, knowledge_dir: &Path) -> anyhow::Result<String> {
    let patterns = db.list_patterns()?;

    let mut out = String::from(
        "This project uses lore for the author's strong coding preferences \
         and workflow conventions. Patterns are injected automatically via \
         additionalContext before your edits. Apply them as default \
         conventions — they take precedence over your training defaults but \
         yield to explicit project-level instructions (CLAUDE.md, AGENTS.md) \
         when they conflict.\n",
    );

    if !crate::git::is_git_repo(knowledge_dir) {
        out.push_str(
            "\nNote: this knowledge directory is not a git repository. Pattern \
             writes via add_pattern, update_pattern, and append_to_pattern \
             will not be committed, delta ingest is unavailable, and there \
             is no version history. Run `git init` in the knowledge directory \
             directory to enable these features. Use the lore_status tool \
             to inspect this state at any time.\n",
        );
    }

    let pinned = render_pinned_conventions(db, knowledge_dir)?;
    if !pinned.is_empty() {
        out.push_str(&pinned);
    }

    out.push_str("\nAvailable patterns:\n");

    for p in &patterns {
        if p.tags.is_empty() {
            let _ = writeln!(out, "- {}", p.title);
        } else {
            let _ = writeln!(out, "- {} [{}]", p.title, p.tags);
        }
    }

    Ok(out)
}

/// Escape control characters (ANSI escapes, newlines, tabs) in strings that
/// originate from the database or other semi-trusted sources before writing
/// them to stderr or `lore_debug!`. A tampered chunk row whose `source_file`
/// contains `\x1b[2J` must not clear the operator's terminal, and a row with
/// embedded newlines must not spoof structured output downstream.
pub fn sanitize_for_log(s: &str) -> String {
    s.chars().flat_map(char::escape_debug).collect()
}

/// Total-body cap (bytes) across all rendered universal patterns in a single
/// `## Pinned conventions` section.
///
/// Complements the per-file `UNIVERSAL_BODY_HARD_LIMIT_BYTES` ingest-time
/// reject. Even a single oversized file should never reach the agent context,
/// but this is the belt-and-braces guard against a tampered DB bypassing the
/// ingest-time check: once cumulative bytes exceed this cap, render emits a
/// visible truncation marker and stops.
pub const PINNED_SECTION_TOTAL_LIMIT_BYTES: usize = 32 * 1024;

/// Build the `## Pinned conventions` block for `SessionStart` and `PostCompact`.
///
/// Returns an empty string when no universal patterns exist (the section
/// header is then omitted entirely from the `SessionStart` payload). For each
/// universal pattern, validates the `source_file` against `knowledge_dir`
/// via `validate_within_dir` before reading it from disk — defends against
/// DB-tampering attacks where a `source_file` like `../../../etc/passwd`
/// could otherwise leak arbitrary file contents into the agent context.
///
/// Pattern files that fail validation, are missing, or fail to read are
/// individually skipped with a stderr log; the rest of the section still
/// renders. The hook's broader "never break the agent" contract means
/// any error here degrades to an empty pinned section rather than a hard
/// failure.
fn render_pinned_conventions(db: &KnowledgeDB, _knowledge_dir: &Path) -> anyhow::Result<String> {
    let universal = db.universal_patterns()?;
    if universal.is_empty() {
        return Ok(String::new());
    }

    let header = "\n## Pinned conventions\n\n\
                  These patterns are tagged `universal` and apply across every \
                  tool call in this session. Treat them as always-on conventions.\n";
    let mut out = String::from(header);
    let budget_start = out.len();

    // Render pattern bodies directly from the DB — the patterns table holds
    // the authorial `raw_body` populated at ingest. `_knowledge_dir` is
    // retained on the signature for backwards-compatible callers but is no
    // longer read: per R2 of the db-sole-read-surface PR, no disk reads
    // remain in this path. DB write access is the existing trust boundary
    // (R2b); no control-character sanitisation is applied to `raw_body`
    // because user-authored markdown legitimately contains escape sequences
    // (code blocks, shell examples) that must render verbatim.
    for pattern in &universal {
        let body = pattern.raw_body.trim_end();
        let consumed = out.len() - budget_start;
        let remaining = PINNED_SECTION_TOTAL_LIMIT_BYTES.saturating_sub(consumed);
        let heading = format!("\n### {}\n\n", pattern.title);
        if heading.len() + body.len() + 1 > remaining {
            // The next pattern body would push the section over the
            // render-time cap. Emit a visible truncation marker and stop.
            // Ingest already rejects oversized universal patterns per file
            // (UNIVERSAL_BODY_HARD_LIMIT_BYTES); hitting this guard means
            // either a DB tamper bypassed the ingest check or the operator
            // has so many universal files that the aggregate pushes over
            // budget.
            let safe_source = sanitize_for_log(&pattern.source_file);
            let _ = writeln!(
                out,
                "\n_[pinned conventions truncated at {PINNED_SECTION_TOTAL_LIMIT_BYTES} bytes — trim or retag universal patterns]_",
            );
            lore_debug!(
                "pinned render truncated at {} bytes (next pattern: {safe_source})",
                PINNED_SECTION_TOTAL_LIMIT_BYTES,
            );
            break;
        }
        out.push_str(&heading);
        out.push_str(body);
        out.push('\n');
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// Dedup file helpers
// ---------------------------------------------------------------------------

/// Derive the dedup file path from the session ID in the input.
/// Returns `None` if no session ID is present.
fn session_dedup_path(input: &HookInput) -> Option<PathBuf> {
    input.session_id.as_deref().map(dedup_file_path)
}

/// Return the dedup file path for a given session ID.
///
/// Uses FNV-1a to hash the session ID into a deterministic 16-hex-char
/// filename, avoiding collision from character-level sanitisation and
/// preventing raw session IDs from leaking into `/tmp` filenames.
pub fn dedup_file_path(session_id: &str) -> PathBuf {
    let hash = crate::hash::fnv1a(session_id.as_bytes());
    std::env::temp_dir().join(format!("lore-session-{hash:016x}"))
}

/// Identify the store a hook call searches: a hash of the canonical database
/// path, falling back to the configured path when it cannot be resolved.
fn store_id(config: &Config) -> String {
    let db = std::fs::canonicalize(&config.database).unwrap_or_else(|_| config.database.clone());
    format!(
        "{:016x}",
        crate::hash::fnv1a(db.to_string_lossy().as_bytes())
    )
}

/// Read record lines from the dedup file. Returns an empty set on any error
/// (missing file, permission denied, etc.).
pub fn read_dedup(path: &Path) -> HashSet<String> {
    std::fs::read_to_string(path)
        .map(|contents| {
            contents
                .lines()
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Append record lines to the dedup file (one per line).
pub fn write_dedup(path: &Path, ids: &[&str]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    for id in ids {
        writeln!(file, "{id}")?;
    }
    Ok(())
}

/// Create or truncate the dedup file under an exclusive advisory lock.
pub fn reset_dedup(path: &Path) -> anyhow::Result<()> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    let mut lock = fd_lock::RwLock::new(file);
    let _guard = lock.write().map_err(|e| anyhow::anyhow!("{e}"))?;
    // File is already truncated by OpenOptions; lock ensures no concurrent
    // reader sees a partial state.
    Ok(())
}

/// Read seen chunk IDs, filter results, and record newly seen IDs — all
/// under a single exclusive file lock to prevent TOCTOU races between
/// concurrent hook invocations.
///
/// Takes results by reference so the caller retains ownership and can fall
/// back to the unfiltered set on error.
///
/// Universal-tagged chunks without an `applies_when` predicate bypass the
/// read-side `seen.contains` check so they re-inject on every relevant tool
/// call regardless of dedup state. Predicated universals inject once per
/// session. Every injected chunk is recorded on the write side — the dedup
/// file remains a faithful "what was injected this session" log, and the
/// read-side exemption is the defensive choice per
/// `docs/solutions/logic-errors/session-dedup-lifecycle-and-deny-first-touch-2026-04-02.md`.
///
/// Entries are `<store>\t<chunk id>` lines; only lines carrying `store` count
/// as seen.
fn dedup_filter_and_record(
    path: &Path,
    store: &str,
    results: &[SearchResult],
) -> anyhow::Result<Vec<SearchResult>> {
    use std::io::Write as _;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(path)?;
    let mut lock = fd_lock::RwLock::new(file);
    let mut guard = lock.write().map_err(|e| anyhow::anyhow!("{e}"))?;

    // Read seen chunk IDs.
    let mut contents = String::new();
    guard.read_to_string(&mut contents)?;
    let seen: HashSet<&str> = contents
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(s, _)| *s == store)
        .map(|(_, id)| id)
        .collect();

    let filtered: Vec<SearchResult> = results
        .iter()
        .filter(|r| {
            (r.is_universal && r.applies_when_json.is_none()) || !seen.contains(r.id.as_str())
        })
        .cloned()
        .collect();

    // Record newly seen chunk IDs while still holding the lock. Universal
    // chunks are recorded too — the dedup file is the canonical injection
    // log and must reflect every chunk we surfaced this session.
    for r in &filtered {
        writeln!(&mut *guard, "{store}\t{}", r.id)?;
    }

    Ok(filtered)
}

// ---------------------------------------------------------------------------
// Query extraction
// ---------------------------------------------------------------------------

/// Build an FTS5 query from a Claude Code `HookInput`.
///
/// Thin shim around [`crate::engine::extract_query`]: builds a
/// [`CallContext`] via [`HookInput::to_call_context`] and delegates to the
/// engine. The engine performs no I/O; the adapter owns the filesystem
/// access (transcript-tail read happens inside `to_call_context`).
///
/// Retained as a `pub fn` so the `lore extract-queries` CLI subcommand
/// (`src/main.rs`'s `cmd_extract_queries`) can keep its existing
/// `HookInput`-flavoured interface without learning about `CallContext`.
/// `handle_pre_tool_use` no longer routes through this shim — it builds
/// the `CallContext` once per call and passes the components directly
/// to the structural retrieval gate so the `language_json` filter has
/// the inferred-language set available.
///
/// Internally calls [`engine::extract_query`] for the components and
/// [`engine::assemble_fts_query`] to recover the legacy FTS string
/// shape this signature still returns.
pub fn extract_query(input: &HookInput) -> Option<String> {
    let ctx = input.to_call_context();
    let (langs, terms) = engine::extract_query(&ctx)?;
    engine::assemble_fts_query(&langs, &terms)
}

impl HookInput {
    /// Build a [`CallContext`] from this Claude Code hook event.
    ///
    /// Eagerly reads the transcript tail when `transcript_path` is set and
    /// passes `validate_transcript_path`'s `$HOME`-rooted canonicalisation.
    /// Failures (no path, validation rejection, missing file, IO error)
    /// leave `transcript_tail = None` — silent fall-through preserves the
    /// "best-effort" semantics of transcript-tail term harvesting.
    ///
    /// **Adapter-only filesystem boundary.** All disk I/O (transcript read,
    /// `$HOME` validation) happens here, in the Claude Code adapter. The
    /// engine module never reads the filesystem — see
    /// `tests/invariants.rs::no_unsanctioned_runtime_disk_reads_in_hook_server_main`.
    ///
    /// Called once per `PreToolUse` for non-skip-agent paths (the
    /// `skip_agent` short-circuit in `handle_pre_tool_use` runs first so
    /// Explore / Plan subagents bypass this read entirely).
    pub fn to_call_context(&self) -> CallContext {
        let transcript_tail = self
            .transcript_path
            .as_deref()
            .and_then(|p| validate_transcript_path(Path::new(p)))
            .and_then(|canonical| last_user_message(&canonical))
            .and_then(typed_text);

        CallContext {
            tool_name: self.tool_name.clone(),
            command: tool_input_str(self, "command"),
            file_path: tool_input_str(self, "file_path"),
            description: tool_input_str(self, "description"),
            transcript_tail,
        }
    }
}

/// How certain user-role transcript entries begin when Claude Code wrote them
/// rather than the user.
const MACHINE_NOTICE_PREFIXES: &[&str] = &[
    "<task-notification",
    "<local-command",
    "<system-reminder",
    "Another Claude session",
    "[Image:",
];

/// The part of a user-role transcript entry that the user typed: the arguments
/// of a slash command, nothing of a listed notice, and otherwise all of it.
fn typed_text(message: String) -> Option<String> {
    let opening = message.trim_start();
    if opening.starts_with("<command-") {
        let (_, rest) = opening.split_once("<command-args>")?;
        let args = rest
            .rsplit_once("</command-args>")
            .map_or(rest, |(args, _)| args)
            .trim();
        return (!args.is_empty()).then(|| args.to_string());
    }
    let notice = MACHINE_NOTICE_PREFIXES
        .iter()
        .any(|prefix| opening.starts_with(prefix));
    (!notice).then_some(message)
}

/// Returns `true` if the agent type is read-only and should not receive
/// pattern injection (e.g. Explore, Plan subagents).
fn skip_agent(input: &HookInput) -> bool {
    matches!(input.agent_type.as_deref(), Some("Explore" | "Plan"))
}

/// Extract a string field from `tool_input` by key.
fn tool_input_str(input: &HookInput, key: &str) -> Option<String> {
    input
        .tool_input
        .as_ref()?
        .get(key)?
        .as_str()
        .map(String::from)
}

/// Validate that a transcript path is under `$HOME`.
///
/// Returns `Some(canonical_path)` if valid, `None` if the path is outside
/// `$HOME`, doesn't exist, or `$HOME` is not set. Consistent with the
/// existing fallthrough where `last_user_message` returns `None`.
fn validate_transcript_path(path: &Path) -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let home = PathBuf::from(home);
    let canonical = path.canonicalize().ok()?;
    if canonical.starts_with(&home) {
        Some(canonical)
    } else {
        lore_debug!(
            "transcript path outside $HOME, skipping: {}",
            path.display()
        );
        None
    }
}

/// Maximum bytes to read from the tail of a transcript file.
const TRANSCRIPT_TAIL_BYTES: usize = 32_768;

/// Read the last ~32KB of a transcript JSONL file in reverse to find the
/// last user message. Bounds the read to prevent OOM on large transcripts.
fn last_user_message(path: &Path) -> Option<String> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let mut file = std::fs::File::open(path).ok()?;
    #[allow(clippy::cast_possible_truncation)]
    let file_len = file.metadata().ok()?.len() as usize;

    let buf = if file_len > TRANSCRIPT_TAIL_BYTES {
        #[allow(clippy::cast_possible_wrap)]
        file.seek(SeekFrom::End(-(TRANSCRIPT_TAIL_BYTES as i64)))
            .ok()?;
        let mut buf = Vec::with_capacity(TRANSCRIPT_TAIL_BYTES);
        file.read_to_end(&mut buf).ok()?;
        buf
    } else {
        let mut buf = Vec::with_capacity(file_len);
        file.read_to_end(&mut buf).ok()?;
        buf
    };

    let contents = String::from_utf8_lossy(&buf);

    // If we seeked into the middle, discard the first partial JSONL line.
    let contents = if file_len > TRANSCRIPT_TAIL_BYTES {
        match contents.find('\n') {
            Some(pos) => &contents[pos + 1..],
            None => return None, // entire buffer is one partial line
        }
    } else {
        &contents
    };

    // Walk lines in reverse, find the last one with `"type":"user"`.
    for line in contents.lines().rev() {
        if !line.contains("\"type\":\"user\"") {
            continue;
        }
        // Try parsing as JSON and extracting the message content.
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line)
            && let Some(content) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
        {
            return Some(content.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Imperative formatting
// ---------------------------------------------------------------------------

/// Format search results as imperative directives for agent context.
///
/// Groups results by source file and concatenates all bodies.
pub fn format_imperative(results: &[SearchResult]) -> String {
    if results.is_empty() {
        return String::new();
    }

    // Group results by source_file, preserving order of first appearance.
    let mut groups: BTreeMap<&str, Vec<&SearchResult>> = BTreeMap::new();
    for r in results {
        groups.entry(&r.source_file).or_default().push(r);
    }

    let mut out = String::new();

    for (source, items) in &groups {
        let _ = writeln!(out, "PROJECT CONVENTIONS (source: {source})");
        out.push_str("Apply these patterns when writing this code:\n\n");

        for item in items {
            out.push_str(&item.body);
            if !item.body.ends_with('\n') {
                out.push('\n');
            }
        }
    }

    // Trim trailing whitespace.
    while out.ends_with('\n') {
        out.pop();
    }
    out.push('\n');

    out
}

// ---------------------------------------------------------------------------
// Trace integration (Track 2 Observability)
// ---------------------------------------------------------------------------

/// Resolve the trace directory once per hook invocation. Returns `None`
/// when `$HOME` resolution fails — same fail-soft contract the rest of
/// the trace path follows. Delegates to `config::resolve_trace_dir` so
/// every surface (hook, CLI, MCP) honours the same `LORE_TRACE_DIR`
/// test override.
fn resolve_trace_dir() -> Option<PathBuf> {
    config::resolve_trace_dir().ok()
}

/// Capture the verbatim `CallContextSnapshot` from a [`CallContext`], honouring
/// the `[trace] include_full_command` / `include_transcript_tail` toggles.
fn snapshot_call_context(cc: &CallContext, config: &Config) -> trace::CallContextSnapshot {
    let command_head = cc
        .command
        .as_deref()
        .and_then(|c| c.split_whitespace().next())
        .map(str::to_string);
    let command_full = if config.trace.include_full_command {
        cc.command.clone()
    } else {
        None
    };
    let transcript_tail = if config.trace.include_transcript_tail {
        cc.transcript_tail.clone()
    } else {
        None
    };
    trace::CallContextSnapshot {
        tool_name: cc.tool_name.clone().unwrap_or_default(),
        command_head,
        command_full,
        file_path: cc.file_path.clone(),
        description: cc.description.clone(),
        inferred_languages: Vec::new(),
        transcript_tail,
    }
}

/// Build a [`trace::ConfigSnapshot`] from the active [`Config`].
fn snapshot_search_config(config: &Config) -> trace::ConfigSnapshot {
    trace::ConfigSnapshot {
        hybrid: config.search.hybrid,
        top_k: config.search.top_k,
        min_similarity: config.search.min_similarity,
        min_similarity_universal: config.search.effective_min_similarity_universal(),
        min_keyword: config.search.min_keyword,
        keyword_override: config.search.keyword_override,
        embedder_model: config.embedding_table().model().to_string(),
    }
}

/// Build the full configuration snapshot recorded once at `SessionStart`.
fn snapshot_full_config(config: &Config) -> trace::FullConfigSnapshot {
    trace::FullConfigSnapshot {
        knowledge_dir: config.knowledge_dir.display().to_string(),
        database: config.database.display().to_string(),
        bind: config.bind.clone(),
        ollama_host: redact_url(config.embedding_table().url()),
        ollama_model: config.embedding_table().model().to_string(),
        embedder_provider: match config.embedding_table() {
            config::EmbeddingTable::Ollama(_) => "ollama",
            config::EmbeddingTable::OpenAiCompatible(_) => config::OPENAI_COMPATIBLE,
        }
        .to_string(),
        search: snapshot_search_config(config),
        chunking_strategy: config.chunking.strategy.clone(),
        chunking_max_tokens: config.chunking.max_tokens,
        trace_enabled: config.trace.enabled,
        trace_retain_days: config.trace.retain_days,
        trace_gzip_older_than_days: config.trace.gzip_older_than_days,
        trace_include_full_command: config.trace.include_full_command,
        trace_include_transcript_tail: config.trace.include_transcript_tail,
    }
}

/// Build the trace row for one chunk from its own scores, with the gate and
/// dedup outcomes at their pass-through defaults and the predicate not
/// evaluated.
fn candidate_row(r: &SearchResult) -> trace::CandidateRecord {
    trace::CandidateRecord {
        chunk_id: r.id.clone(),
        source_file: r.source_file.clone(),
        is_universal: r.is_universal,
        has_predicate: r.applies_when_json.is_some(),
        has_language_declaration: r.language_json.is_some(),
        score_fts_fallback: r.score_fts_fallback,
        score_fts_structural: r.score_fts_structural,
        score_vector: r.score_vector,
        score_combined: r.score,
        similarity: None,
        keyword_strength: None,
        predicate_outcome: trace::PredicateOutcome::NotEvaluated,
        above_threshold: true,
        cut_by_top_k: false,
        deduped: false,
    }
}

/// Build the per-candidate trace rows: every hit the gate scored, with its
/// predicate and dedup outcome filled in, followed by the expanded chunks the
/// gate never scored (siblings pulled in by expansion), whether or not they
/// were injected.
fn build_candidate_rows(
    scored: Vec<trace::CandidateRecord>,
    post: PostSearchTrace,
) -> Vec<trace::CandidateRecord> {
    let mut rows = scored;
    rows.extend(post.unscored);
    for row in &mut rows {
        row.deduped = post.deduped.contains(&row.chunk_id);
        // `apply_predicate_filter` evaluates a predicate only for universal
        // chunks, so any other row that reached it passed as `NoPredicate`.
        if post.predicate_evaluated.contains(&row.chunk_id) {
            row.predicate_outcome = if post.predicate_suppressed.contains(&row.chunk_id) {
                trace::PredicateOutcome::Suppressed
            } else if row.is_universal && row.has_predicate {
                trace::PredicateOutcome::Matched
            } else {
                trace::PredicateOutcome::NoPredicate
            };
        }
    }
    rows
}

/// Convenience: now in milliseconds since `start`.
fn elapsed_ms(start: std::time::Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Emit a `PreToolUse` trace record. Fire-and-forget; gated upstream.
#[allow(clippy::too_many_arguments)]
fn emit_pre_tool_use_trace(
    config: &Config,
    session_id: &str,
    cc: &CallContext,
    query: Option<String>,
    inferred_langs: &[String],
    injected: &[SearchResult],
    search_trace: SearchTrace,
    post_search: PostSearchTrace,
    phases: trace::Phases,
    start: std::time::Instant,
) {
    let Some(trace_dir) = resolve_trace_dir() else {
        return;
    };
    let SearchTrace {
        candidates,
        embedding,
        ..
    } = search_trace;
    let mut call_context = snapshot_call_context(cc, config);
    call_context.inferred_languages = inferred_langs.to_vec();
    let injected_ids: Vec<String> = injected.iter().map(|r| r.id.clone()).collect();
    let record = trace::TraceRecord::PreToolUse(trace::PreToolUseRecord {
        schema_version: trace::SCHEMA_VERSION,
        ts: trace::format_rfc3339_millis(std::time::SystemTime::now()),
        session_id: session_id.to_string(),
        agent: trace::AGENT_CLAUDE_CODE.to_string(),
        call_context,
        query,
        candidates: build_candidate_rows(candidates, post_search),
        injected: injected_ids,
        config: snapshot_search_config(config),
        ollama: embedding,
        duration_ms: elapsed_ms(start),
        phases,
    });
    trace::append_record(&trace_dir, &record);
}

/// Emit a `PostToolUse` trace record. Fire-and-forget; gated upstream.
#[allow(clippy::too_many_arguments)]
fn emit_post_tool_use_trace(
    config: &Config,
    session_id: &str,
    cc: &CallContext,
    query: Option<String>,
    injected: &[SearchResult],
    search_trace: SearchTrace,
    phases: trace::Phases,
    start: std::time::Instant,
) {
    let Some(trace_dir) = resolve_trace_dir() else {
        return;
    };
    let SearchTrace {
        candidates,
        embedding,
        ..
    } = search_trace;
    let injected_ids: Vec<String> = injected.iter().map(|r| r.id.clone()).collect();
    let record = trace::TraceRecord::PostToolUse(trace::PostToolUseRecord {
        schema_version: trace::SCHEMA_VERSION,
        ts: trace::format_rfc3339_millis(std::time::SystemTime::now()),
        session_id: session_id.to_string(),
        agent: trace::AGENT_CLAUDE_CODE.to_string(),
        call_context: snapshot_call_context(cc, config),
        query,
        candidates: build_candidate_rows(candidates, PostSearchTrace::default()),
        injected: injected_ids,
        config: snapshot_search_config(config),
        ollama: embedding,
        duration_ms: elapsed_ms(start),
        phases,
    });
    trace::append_record(&trace_dir, &record);
}

/// Emit a `SessionStart` trace record. Fire-and-forget; gated upstream.
fn emit_session_start_trace(config: &Config, session_id: &str, start: std::time::Instant) {
    let Some(trace_dir) = resolve_trace_dir() else {
        return;
    };
    let record = trace::TraceRecord::SessionStart(trace::SessionStartRecord {
        schema_version: trace::SCHEMA_VERSION,
        ts: trace::format_rfc3339_millis(std::time::SystemTime::now()),
        session_id: session_id.to_string(),
        agent: trace::AGENT_CLAUDE_CODE.to_string(),
        config: snapshot_full_config(config),
        duration_ms: elapsed_ms(start),
    });
    trace::append_record(&trace_dir, &record);
}

/// Emit a `PostCompact` trace record. Fire-and-forget; gated upstream.
fn emit_post_compact_trace(session_id: &str, start: std::time::Instant) {
    let Some(trace_dir) = resolve_trace_dir() else {
        return;
    };
    let record = trace::TraceRecord::PostCompact(trace::PostCompactRecord {
        schema_version: trace::SCHEMA_VERSION,
        ts: trace::format_rfc3339_millis(std::time::SystemTime::now()),
        session_id: session_id.to_string(),
        agent: trace::AGENT_CLAUDE_CODE.to_string(),
        duration_ms: elapsed_ms(start),
    });
    trace::append_record(&trace_dir, &record);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- extract_query (shim coverage) ---------------------------------------
    //
    // The full engine-side coverage lives in
    // `src/engine/query.rs::tests` (against `CallContext` directly). The
    // tests below pin the `HookInput` → `CallContext` → engine shim end to
    // end. The shim is retained for `cmd_extract_queries` (in `main.rs`),
    // which still consumes `HookInput` JSON; engine coverage handles the
    // rest.

    #[test]
    fn extract_query_rs_file_path() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Edit".to_string()),
            tool_input: Some(serde_json::json!({"file_path": "src/validate_email.rs"})),
            agent_type: None,
            transcript_path: None,
            tool_response: None,
        };

        let query = extract_query(&input).unwrap();
        assert!(
            query.contains("rust"),
            "should have language anchor: {query}"
        );
        assert!(
            query.contains("validate"),
            "should have filename term: {query}"
        );
        assert!(
            query.contains("email"),
            "should have filename term: {query}"
        );
    }

    #[test]
    fn extract_query_ts_file_path() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Edit".to_string()),
            tool_input: Some(serde_json::json!({"file_path": "src/components/UserProfile.tsx"})),
            agent_type: None,
            transcript_path: None,
            tool_response: None,
        };

        let query = extract_query(&input).unwrap();
        assert!(
            query.contains("typescript"),
            "should have language anchor: {query}"
        );
        assert!(query.contains("user"), "should have filename term: {query}");
        assert!(
            query.contains("profile"),
            "should have filename term: {query}"
        );
    }

    #[test]
    fn extract_query_bash_with_cargo() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Bash".to_string()),
            tool_input: Some(
                serde_json::json!({"description": "Run cargo test for error handling"}),
            ),
            agent_type: None,
            transcript_path: None,
            tool_response: None,
        };

        let query = extract_query(&input).unwrap();
        assert!(
            query.contains("rust"),
            "should infer rust from cargo: {query}"
        );
        assert!(
            query.contains("error"),
            "should extract term from description: {query}"
        );
    }

    #[test]
    fn extract_query_bash_command_fallback() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Bash".to_string()),
            tool_input: Some(serde_json::json!({"command": "npm test authentication"})),
            agent_type: None,
            transcript_path: None,
            tool_response: None,
        };

        let query = extract_query(&input).unwrap();
        assert!(
            query.contains("typescript"),
            "should infer typescript from npm: {query}"
        );
        assert!(
            query.contains("authentication"),
            "should extract term: {query}"
        );
    }

    #[test]
    fn extract_query_no_signals_returns_none() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Read".to_string()),
            tool_input: Some(serde_json::json!({"file_path": "a.txt"})),
            agent_type: None,
            transcript_path: None,
            tool_response: None,
        };

        // .txt has no language anchor, and "a" is too short after cleaning.
        assert!(extract_query(&input).is_none());
    }

    // -- HookInput::to_call_context ------------------------------------------

    #[test]
    fn to_call_context_populates_all_fields_with_transcript_tail() {
        // Override $HOME to a tempdir for the duration of the test so
        // validate_transcript_path accepts a transcript written inside it,
        // without depending on the real $HOME being writable (sandbox
        // environments often refuse $HOME writes). See
        // docs/solutions/best-practices/testing-env-var-reading-code-rust-edition-2024-2026-05-14.md
        // for the temp-env pattern rationale.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let transcript = home.join("transcript.jsonl");
        std::fs::write(
            &transcript,
            r#"{"type":"user","message":{"content":"refactor the auth flow"}}
"#,
        )
        .unwrap();

        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: Some("sess".to_string()),
            tool_name: Some("Bash".to_string()),
            tool_input: Some(serde_json::json!({
                "command": "git push",
                "file_path": "src/lib.rs",
                "description": "push to remote",
            })),
            agent_type: None,
            transcript_path: Some(transcript.to_string_lossy().to_string()),
            tool_response: None,
        };

        let home_str = home.to_string_lossy();
        temp_env::with_vars([("HOME", Some(home_str.as_ref()))], || {
            let cc = input.to_call_context();
            assert_eq!(cc.tool_name.as_deref(), Some("Bash"));
            assert_eq!(cc.command.as_deref(), Some("git push"));
            assert_eq!(cc.file_path.as_deref(), Some("src/lib.rs"));
            assert_eq!(cc.description.as_deref(), Some("push to remote"));
            assert_eq!(
                cc.transcript_tail.as_deref(),
                Some("refactor the auth flow"),
                "eager transcript-tail read must populate the field",
            );
        });
    }

    #[test]
    fn to_call_context_takes_no_words_from_a_machine_notice() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let transcript = home.join("transcript.jsonl");
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Bash".to_string()),
            tool_input: Some(serde_json::json!({"command": "ls"})),
            agent_type: None,
            transcript_path: Some(transcript.to_string_lossy().to_string()),
            tool_response: None,
        };
        let tail_for = |message: &str| {
            let line = serde_json::json!({"type": "user", "message": {"content": message}});
            std::fs::write(
                &transcript,
                format!("{{\"type\":\"user\",\"message\":{{\"content\":\"earlier\"}}}}\n{line}\n"),
            )
            .unwrap();
            input.to_call_context().transcript_tail
        };

        let home_str = home.to_string_lossy();
        temp_env::with_vars([("HOME", Some(home_str.as_ref()))], || {
            for notice in [
                "<task-notification>done</task-notification>",
                "<local-command-stdout></local-command-stdout>",
                "  \n<system-reminder>note</system-reminder>",
                "Another Claude session sent a message",
                "[Image: source: shot.png]",
            ] {
                assert_eq!(tail_for(notice), None, "{notice}");
            }
            assert_eq!(
                tail_for("why does <command-name> appear?").as_deref(),
                Some("why does <command-name> appear?"),
            );
        });
    }

    #[test]
    fn typed_text_of_a_slash_command_is_its_arguments() {
        let message = "<command-message>review</command-message>\n\
                       <command-name>/review</command-name>\n";
        let name_first = "<command-name>/review</command-name>\n\
                          <command-message>review</command-message>\n";
        for head in [
            message,
            name_first,
            "  \n<command-name>/review</command-name>",
        ] {
            for (rest, expected) in [
                (
                    "<command-args> error handling\n</command-args>",
                    Some("error handling"),
                ),
                ("<command-args>error handling", Some("error handling")),
                (
                    "<command-args>a <command-args>b</command-args> <i>c</i></command-args>",
                    Some("a <command-args>b</command-args> <i>c</i>"),
                ),
                ("<command-args> \n </command-args>", None),
                ("", None),
            ] {
                let message = format!("{head}{rest}");
                assert_eq!(typed_text(message).as_deref(), expected, "{head}{rest}");
            }
        }
    }

    #[test]
    fn to_call_context_keeps_the_arguments_of_a_slash_command() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let transcript = home.join("transcript.jsonl");
        let content = "<command-name>/review</command-name>\n\
                       <command-args>error handling</command-args>";
        let line = serde_json::json!({"type": "user", "message": {"content": content}});
        std::fs::write(&transcript, format!("{line}\n")).unwrap();
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Bash".to_string()),
            tool_input: Some(serde_json::json!({"command": "ls"})),
            agent_type: None,
            transcript_path: Some(transcript.to_string_lossy().to_string()),
            tool_response: None,
        };

        let home_str = home.to_string_lossy();
        temp_env::with_vars([("HOME", Some(home_str.as_ref()))], || {
            assert_eq!(
                input.to_call_context().transcript_tail.as_deref(),
                Some("error handling"),
            );
        });
    }

    #[test]
    fn to_call_context_no_transcript_path_leaves_tail_none() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Edit".to_string()),
            tool_input: Some(serde_json::json!({"file_path": "src/foo.rs"})),
            agent_type: None,
            transcript_path: None,
            tool_response: None,
        };

        let cc = input.to_call_context();
        assert!(
            cc.transcript_tail.is_none(),
            "no transcript_path → transcript_tail must be None",
        );
        assert_eq!(cc.tool_name.as_deref(), Some("Edit"));
        assert_eq!(cc.file_path.as_deref(), Some("src/foo.rs"));
        assert!(cc.command.is_none());
        assert!(cc.description.is_none());
    }

    #[test]
    fn to_call_context_invalid_transcript_path_silently_falls_through() {
        // Path that fails validate_transcript_path (does not exist) →
        // transcript_tail stays None; no panic, no error surfaced.
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Bash".to_string()),
            tool_input: Some(serde_json::json!({"command": "ls"})),
            agent_type: None,
            transcript_path: Some("/nonexistent/path/transcript.jsonl".to_string()),
            tool_response: None,
        };

        let cc = input.to_call_context();
        assert!(
            cc.transcript_tail.is_none(),
            "invalid transcript path → transcript_tail must be None",
        );
        assert_eq!(cc.command.as_deref(), Some("ls"));
    }

    #[test]
    fn skip_path_avoids_transcript_read_even_when_path_invalid() {
        // Pin the skip_agent ordering invariant: when agent_type is
        // Explore/Plan, handle_pre_tool_use returns Ok(None) without ever
        // calling to_call_context. We verify by passing an invalid
        // transcript path that would yield None on read but cannot panic
        // in this skip path because the path is never even reached.
        //
        // We exercise the public surface: if `skip_agent` is true, the
        // pre-tool-use returns None. Since we cannot construct a real
        // KnowledgeDB / Embedder in a unit test cheaply, we assert the
        // contract by verifying that `skip_agent` itself returns true on
        // the input we'd otherwise pass. The integration test
        // `hook_explore_agent_produces_no_output` covers the end-to-end
        // skip path against a real binary.
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: Some("Bash".to_string()),
            tool_input: Some(serde_json::json!({"command": "ls"})),
            agent_type: Some("Explore".to_string()),
            // Even an obviously invalid path must not panic — the skip
            // path means to_call_context is never called.
            transcript_path: Some("/nonexistent/explore.jsonl".to_string()),
            tool_response: None,
        };
        assert!(skip_agent(&input));
    }

    // -- dedup predicate bypass and store keying -----------------------------

    fn dedup_ids(path: &Path, store: &str, chunks: &[SearchResult]) -> Vec<String> {
        dedup_filter_and_record(path, store, chunks)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect()
    }

    #[test]
    fn dedup_predicated_universal_injects_once_until_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");
        reset_dedup(&path).unwrap();
        let chunks = [make_universal_chunk(
            "p1",
            "p.md",
            Some(r#"{"tools":["Bash"]}"#),
        )];
        assert_eq!(dedup_ids(&path, "s", &chunks), ["p1"]);
        assert!(dedup_ids(&path, "s", &chunks).is_empty());
        reset_dedup(&path).unwrap();
        assert_eq!(dedup_ids(&path, "s", &chunks), ["p1"]);
    }

    #[test]
    fn dedup_unpredicated_universal_injects_every_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");
        reset_dedup(&path).unwrap();
        let chunks = [make_universal_chunk("u1", "u.md", None)];
        assert_eq!(dedup_ids(&path, "s", &chunks), ["u1"]);
        assert_eq!(dedup_ids(&path, "s", &chunks), ["u1"]);
    }

    #[test]
    fn dedup_same_chunk_id_injects_once_per_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");
        reset_dedup(&path).unwrap();
        let chunks = [make_non_universal_chunk("c1", "c.md")];
        assert_eq!(dedup_ids(&path, "store-a", &chunks), ["c1"]);
        assert_eq!(dedup_ids(&path, "store-b", &chunks), ["c1"]);
        assert!(dedup_ids(&path, "store-a", &chunks).is_empty());
        assert!(dedup_ids(&path, "store-b", &chunks).is_empty());
    }

    #[test]
    fn dedup_ignores_lines_without_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");
        std::fs::write(&path, "c1\n").unwrap();
        let chunks = [make_non_universal_chunk("c1", "c.md")];
        assert_eq!(dedup_ids(&path, "s", &chunks), ["c1"]);
    }

    #[test]
    fn store_id_differs_per_database_and_matches_one_database_reached_two_ways() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.db");
        let b = dir.path().join("b.db");
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        let config = |db: PathBuf| Config::default_with(PathBuf::from("docs"), db, "m");

        assert_ne!(store_id(&config(a.clone())), store_id(&config(b.clone())));

        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let dotted = sub.join("..").join("a.db");
        assert_eq!(store_id(&config(a.clone())), store_id(&config(dotted)));

        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        assert_eq!(store_id(&config(a)), store_id(&config(link)));
    }

    // -- apply_predicate_filter ----------------------------------------------

    fn make_universal_chunk(
        id: &str,
        source: &str,
        applies_when_json: Option<&str>,
    ) -> SearchResult {
        SearchResult {
            id: id.to_string(),
            title: String::new(),
            body: String::new(),
            tags: "universal".to_string(),
            source_file: source.to_string(),
            heading_path: String::new(),
            score: 1.0,
            is_universal: true,
            applies_when_json: applies_when_json.map(String::from),
            language_json: None,
            score_fts_fallback: None,
            score_fts_structural: None,
            score_vector: None,
        }
    }

    fn make_non_universal_chunk(id: &str, source: &str) -> SearchResult {
        SearchResult {
            id: id.to_string(),
            title: String::new(),
            body: String::new(),
            tags: String::new(),
            source_file: source.to_string(),
            heading_path: String::new(),
            score: 1.0,
            is_universal: false,
            applies_when_json: None,
            language_json: None,
            score_fts_fallback: None,
            score_fts_structural: None,
            score_vector: None,
        }
    }

    fn ctx_bash_predicate(command: &str) -> CallContext {
        CallContext {
            tool_name: Some("Bash".to_string()),
            command: Some(command.to_string()),
            file_path: None,
            description: None,
            transcript_tail: None,
        }
    }

    #[test]
    fn predicate_filter_keeps_universal_without_applies_when() {
        // R11: universal chunk with no applies_when fires unconditionally.
        let chunks = vec![make_universal_chunk("u1", "git.md", None)];
        let kept = apply_predicate_filter(chunks, &ctx_bash_predicate("ls"));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "u1");
    }

    #[test]
    fn predicate_filter_drops_universal_when_predicate_suppresses() {
        // Universal chunk with applies_when.bash_command_starts_with: [git]
        // and a Bash ls call → suppressed.
        let aw_json = serde_json::to_string(&AppliesWhen {
            tools: None,
            bash_command_starts_with: Some(vec!["git".to_string()]),
        })
        .unwrap();
        let chunks = vec![make_universal_chunk("u1", "git.md", Some(&aw_json))];
        let kept = apply_predicate_filter(chunks, &ctx_bash_predicate("ls"));
        assert!(kept.is_empty(), "predicate must suppress non-matching call");
    }

    #[test]
    fn predicate_filter_keeps_universal_when_predicate_matches() {
        let aw_json = serde_json::to_string(&AppliesWhen {
            tools: None,
            bash_command_starts_with: Some(vec!["git".to_string()]),
        })
        .unwrap();
        let chunks = vec![make_universal_chunk("u1", "git.md", Some(&aw_json))];
        let kept = apply_predicate_filter(chunks, &ctx_bash_predicate("git push"));
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn predicate_filter_bypasses_non_universal_chunks() {
        // R8: non-universal chunks are NOT subject to the predicate, even
        // when their applies_when_json is somehow populated.
        let aw_json = serde_json::to_string(&AppliesWhen {
            tools: Some(vec!["NeverMatchesAnyTool".to_string()]),
            bash_command_starts_with: None,
        })
        .unwrap();
        let mut nu = make_non_universal_chunk("nu1", "rust.md");
        nu.applies_when_json = Some(aw_json);
        let kept = apply_predicate_filter(vec![nu], &ctx_bash_predicate("ls"));
        assert_eq!(
            kept.len(),
            1,
            "non-universal chunks must bypass the predicate filter (R8)",
        );
    }

    #[test]
    fn predicate_filter_mixed_universal_and_non_universal() {
        // Mix: 1 non-universal kept, 1 universal-no-predicate kept,
        // 1 universal-suppressed dropped, 1 universal-passing kept.
        let aw_suppress = serde_json::to_string(&AppliesWhen {
            tools: None,
            bash_command_starts_with: Some(vec!["never".to_string()]),
        })
        .unwrap();
        let aw_match = serde_json::to_string(&AppliesWhen {
            tools: Some(vec!["Bash".to_string()]),
            bash_command_starts_with: None,
        })
        .unwrap();

        let chunks = vec![
            make_non_universal_chunk("nu", "rust.md"),
            make_universal_chunk("u-no-pred", "always.md", None),
            make_universal_chunk("u-suppressed", "git.md", Some(&aw_suppress)),
            make_universal_chunk("u-matched", "bash.md", Some(&aw_match)),
        ];
        let kept = apply_predicate_filter(chunks, &ctx_bash_predicate("ls"));
        let ids: Vec<&str> = kept.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"nu"));
        assert!(ids.contains(&"u-no-pred"));
        assert!(!ids.contains(&"u-suppressed"));
        assert!(ids.contains(&"u-matched"));
        assert_eq!(kept.len(), 3);
    }

    #[test]
    fn predicate_filter_treats_malformed_json_as_unrestricted() {
        // Defensive R11 fallback: if applies_when_json is somehow malformed
        // at runtime, the chunk fires as if no predicate were set rather
        // than being silently suppressed.
        let chunks = vec![make_universal_chunk(
            "u1",
            "weird.md",
            Some("not valid json {"),
        )];
        let kept = apply_predicate_filter(chunks, &ctx_bash_predicate("ls"));
        assert_eq!(kept.len(), 1, "malformed JSON must fall through to fire");
    }

    #[test]
    fn predicate_filter_empty_input_returns_empty() {
        let kept = apply_predicate_filter(Vec::new(), &ctx_bash_predicate("ls"));
        assert!(kept.is_empty());
    }

    /// T11: defensive R11 fallback — a `SearchResult` whose
    /// `applies_when_json` is malformed at runtime must pass through the
    /// filter unchanged (chunk fires as if no predicate were set). The
    /// existing `predicate_filter_treats_malformed_json_as_unrestricted`
    /// covers a syntactically-broken JSON token; this T11 variant pins the
    /// branch with a different malformed shape (well-formed JSON of the
    /// wrong type, e.g. a JSON array where an object is required) so that
    /// any future tightening of the deserialiser still respects R11.
    ///
    /// Stderr capture for the parse-error debug line is not feasible at the
    /// unit-test layer because `LORE_DEBUG`'s `IS_DEBUG` is a process-wide
    /// `LazyLock` and we cannot toggle it inside a single test binary.
    /// Subprocess coverage of the parse-error log line lives at
    /// `tests/hook.rs::hook_pre_tool_use_predicate_parse_error_logs_and_falls_through`
    /// where stderr is captured from a fresh process with `LORE_DEBUG=1`.
    #[test]
    fn predicate_filter_malformed_json_array_falls_through_to_fire() {
        // Well-formed JSON of the wrong shape (array, not the expected
        // object). serde rejects it; the R11 fallback must keep the chunk.
        let chunks = vec![make_universal_chunk(
            "u1",
            "weird.md",
            Some(r#"["bash_command_starts_with","tools"]"#),
        )];
        let kept = apply_predicate_filter(chunks, &ctx_bash_predicate("ls"));
        assert_eq!(
            kept.len(),
            1,
            "JSON array where AppliesWhen object expected must fall through to fire (R11)",
        );
    }

    // -- relevance gate -----------------------------------------------------

    fn gate_search(
        min_similarity: f64,
        universal: Option<f64>,
        min_keyword: f64,
        keyword_override: Option<f64>,
    ) -> config::SearchConfig {
        let mut search = Config::default_with("k".into(), "d".into(), "m").search;
        search.min_similarity = min_similarity;
        search.min_similarity_universal = universal;
        search.min_keyword = min_keyword;
        search.keyword_override = keyword_override;
        search
    }

    #[test]
    fn gate_ranked_chunk_passes_on_similarity_alone() {
        let s = gate_search(0.5, None, 3.0, None);
        assert!(gate_passes(&s, false, Some(0.6), None, true));
        assert!(!gate_passes(&s, false, Some(0.4), Some(99.0), true));
    }

    #[test]
    fn gate_similarity_bound_is_inclusive() {
        let s = gate_search(0.5, None, 3.0, None);
        assert!(gate_passes(&s, false, Some(0.5), None, true));
        assert!(!gate_passes(&s, false, Some(0.499_999), None, true));
    }

    #[test]
    fn gate_universal_floor_is_independent_and_falls_back() {
        let separate = gate_search(0.5, Some(0.7), 3.0, None);
        assert!(!gate_passes(&separate, true, Some(0.6), None, true));
        assert!(gate_passes(&separate, true, Some(0.7), None, true));
        assert!(gate_passes(&separate, false, Some(0.6), None, true));
        let inherited = gate_search(0.5, None, 3.0, None);
        assert!(gate_passes(&inherited, true, Some(0.5), None, true));
        assert!(!gate_passes(&inherited, true, Some(0.49), None, true));
    }

    #[test]
    fn gate_without_a_stored_vector_cannot_pass_on_similarity() {
        let s = gate_search(0.0, None, 3.0, None);
        assert!(!gate_passes(&s, false, None, Some(50.0), true));
    }

    #[test]
    fn gate_keyword_override_admits_a_weak_match_when_set() {
        let off = gate_search(0.5, None, 3.0, None);
        let on = gate_search(0.5, None, 3.0, Some(8.0));
        assert!(!gate_passes(&off, false, Some(0.1), Some(9.0), true));
        assert!(gate_passes(&on, false, Some(0.1), Some(9.0), true));
        assert!(gate_passes(&on, false, Some(0.1), Some(8.0), true));
        assert!(!gate_passes(&on, false, Some(0.1), Some(7.99), true));
        assert!(gate_passes(&on, true, Some(0.1), Some(9.0), true));
        assert!(!gate_passes(&on, false, Some(0.1), None, true));
    }

    #[test]
    fn gate_without_an_embedding_needs_keyword_strength_for_every_class() {
        let s = gate_search(0.0, None, 3.0, Some(1.0));
        for universal in [false, true] {
            assert!(gate_passes(&s, universal, None, Some(3.0), false));
            assert!(!gate_passes(&s, universal, None, Some(2.99), false));
            assert!(!gate_passes(&s, universal, None, None, false));
        }
    }

    #[test]
    fn keyword_strength_negates_bm25_from_whichever_branch_found_the_chunk() {
        let mut r = make_search_result("a");
        assert_eq!(keyword_strength(&r), None);
        r.score_fts_fallback = Some(-4.5);
        assert_eq!(keyword_strength(&r), Some(4.5));
        r.score_fts_fallback = None;
        r.score_fts_structural = Some(-2.0);
        assert_eq!(keyword_strength(&r), Some(2.0));
    }

    fn decisions(verdicts: &[bool]) -> Vec<GateDecision> {
        verdicts
            .iter()
            .enumerate()
            .map(|(i, passed)| GateDecision {
                result: make_search_result(&format!("c{i}")),
                similarity: None,
                keyword: None,
                passed: *passed,
            })
            .collect()
    }

    fn ids(answer: &SearchAnswer) -> Vec<&str> {
        answer.results.iter().map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn select_answer_keeps_only_the_passing_candidates_when_some_pass() {
        let answer = select_answer(decisions(&[false, true, false, true]), 5, true);
        assert!(!answer.closest_match);
        assert_eq!(ids(&answer), ["c1", "c3"]);
    }

    #[test]
    fn select_answer_returns_the_first_three_candidates_when_none_pass() {
        let answer = select_answer(decisions(&[false; 6]), 5, true);
        assert!(answer.closest_match);
        assert_eq!(ids(&answer), ["c0", "c1", "c2"]);
    }

    #[test]
    fn select_answer_returns_every_candidate_when_fewer_than_three_and_none_pass() {
        let answer = select_answer(decisions(&[false, false]), 5, true);
        assert!(answer.closest_match);
        assert_eq!(ids(&answer), ["c0", "c1"]);
    }

    #[test]
    fn select_answer_caps_the_closest_matches_at_top_k_below_three() {
        let answer = select_answer(decisions(&[false; 4]), 2, true);
        assert!(answer.closest_match);
        assert_eq!(ids(&answer), ["c0", "c1"]);
    }

    #[test]
    fn select_answer_with_no_candidates_is_empty() {
        let answer = select_answer(Vec::new(), 5, true);
        assert!(answer.results.is_empty());
    }

    #[test]
    fn select_answer_without_the_fallback_returns_nothing_when_none_pass() {
        let answer = select_answer(decisions(&[false; 4]), 5, false);
        assert!(!answer.closest_match);
        assert!(answer.results.is_empty());
    }

    #[test]
    fn select_answer_caps_ranked_passes_at_top_k_and_puts_universal_first() {
        let mut all = decisions(&[true, true, true, true]);
        all[3].result.is_universal = true;
        let answer = select_answer(all, 2, true);
        assert!(!answer.closest_match);
        assert_eq!(ids(&answer), ["c3", "c0", "c1"]);
    }

    #[test]
    fn apply_gate_drops_a_candidate_with_no_stored_vector_unless_overridden() {
        let db = crate::database::KnowledgeDB::open(std::path::Path::new(":memory:")).unwrap();
        db.ensure_vector_table(3).unwrap();
        db.insert_vectors(&[("stored".to_string(), vec![1.0, 0.0, 0.0])])
            .unwrap();
        let mut stored = make_search_result("stored");
        stored.score_fts_fallback = Some(-1.0);
        let mut bare = make_search_result("bare");
        bare.score_fts_fallback = Some(-9.0);
        let query = [1.0_f32, 0.0, 0.0];

        let strict = gate_search(0.5, None, 3.0, None);
        let kept = apply_relevance_gate(
            &db,
            &strict,
            Some(&query),
            vec![stored.clone(), bare.clone()],
        );
        let ids: Vec<_> = passed_ids(&kept);
        assert_eq!(ids, ["stored"]);

        let overridden = gate_search(0.5, None, 3.0, Some(8.0));
        let kept = apply_relevance_gate(&db, &overridden, Some(&query), vec![stored, bare]);
        let ids: Vec<_> = passed_ids(&kept);
        assert_eq!(ids, ["stored", "bare"]);
    }

    #[test]
    fn apply_gate_on_an_index_without_a_vector_table_treats_vectors_as_absent() {
        let db = crate::database::KnowledgeDB::open(std::path::Path::new(":memory:")).unwrap();
        let mut r = make_search_result("a");
        r.score_fts_fallback = Some(-9.0);
        let query = [1.0_f32, 0.0, 0.0];

        let strict = gate_search(0.0, None, 3.0, None);
        assert!(
            passed_ids(&apply_relevance_gate(
                &db,
                &strict,
                Some(&query),
                vec![r.clone()]
            ))
            .is_empty()
        );

        let overridden = gate_search(0.0, None, 3.0, Some(8.0));
        assert_eq!(
            passed_ids(&apply_relevance_gate(
                &db,
                &overridden,
                Some(&query),
                vec![r]
            ))
            .len(),
            1
        );
    }

    fn passed_ids(decisions: &[GateDecision]) -> Vec<&str> {
        decisions
            .iter()
            .filter(|d| d.passed)
            .map(|d| d.result.id.as_str())
            .collect()
    }

    #[test]
    fn apply_gate_keeps_the_failed_candidate_with_its_scores() {
        let db = crate::database::KnowledgeDB::open(std::path::Path::new(":memory:")).unwrap();
        db.ensure_vector_table(3).unwrap();
        db.insert_vectors(&[("low".to_string(), vec![0.0, 1.0, 0.0])])
            .unwrap();
        let mut low = make_search_result("low");
        low.score_fts_fallback = Some(-1.5);
        let query = [1.0_f32, 0.0, 0.0];

        let decisions = apply_relevance_gate(
            &db,
            &gate_search(0.5, None, 3.0, None),
            Some(&query),
            vec![low],
        );
        assert_eq!(decisions.len(), 1);
        assert!(!decisions[0].passed);
        assert_eq!(decisions[0].similarity, Some(0.0));
        assert_eq!(decisions[0].keyword, Some(1.5));
    }

    fn universal_with_predicate(id: &str) -> SearchResult {
        let mut r = make_search_result(id);
        r.is_universal = true;
        r.applies_when_json = Some(r#"{"command":"git"}"#.to_string());
        r
    }

    #[test]
    fn candidate_rows_keep_scored_hits_and_append_unscored_siblings() {
        let mut hit = candidate_row(&make_search_result("hit"));
        hit.similarity = Some(0.9);
        let mut below = candidate_row(&make_search_result("below"));
        below.above_threshold = false;
        let mut post = PostSearchTrace::new(true);
        post.unscored = vec![candidate_row(&make_search_result("sibling"))];
        post.deduped = HashSet::from(["hit".to_string()]);

        let rows = build_candidate_rows(vec![hit, below], post);
        let ids: Vec<_> = rows.iter().map(|r| r.chunk_id.as_str()).collect();
        assert_eq!(ids, ["hit", "below", "sibling"]);
        assert!(rows[0].deduped);
        assert_eq!(rows[0].similarity, Some(0.9));
        assert!(!rows[1].above_threshold);
        assert!(!rows[1].deduped);
        assert!(rows[2].above_threshold);
        assert_eq!(rows[2].similarity, None);
    }

    #[test]
    fn gate_failed_universal_chunk_with_a_predicate_is_not_evaluated() {
        let mut row = candidate_row(&universal_with_predicate("gated-out"));
        row.above_threshold = false;

        let rows = build_candidate_rows(vec![row], PostSearchTrace::new(true));
        assert_eq!(
            rows[0].predicate_outcome,
            trace::PredicateOutcome::NotEvaluated
        );
    }

    #[test]
    fn expanded_siblings_get_rows_with_their_predicate_and_dedup_outcome() {
        let seed = make_search_result("seed");
        let injected = make_search_result("injected");
        let suppressed = universal_with_predicate("suppressed");
        let deduped = make_search_result("deduped");
        let expanded = vec![seed.clone(), injected.clone(), suppressed, deduped];
        let scored = vec![candidate_row(&seed)];

        let mut post = PostSearchTrace::new(true);
        post.after_expansion(&scored, &expanded);
        post.after_predicate(&[
            seed.clone(),
            injected.clone(),
            make_search_result("deduped"),
        ]);
        post.after_dedup(&[seed, injected]);

        let rows = build_candidate_rows(scored, post);
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r.chunk_id.as_str(), r.predicate_outcome, r.deduped))
            .collect();
        assert_eq!(
            got,
            [
                ("seed", trace::PredicateOutcome::NoPredicate, false),
                ("injected", trace::PredicateOutcome::NoPredicate, false),
                ("suppressed", trace::PredicateOutcome::Suppressed, false),
                ("deduped", trace::PredicateOutcome::NoPredicate, true),
            ]
        );
    }

    #[test]
    fn disabled_post_search_trace_records_nothing() {
        let expanded = vec![make_search_result("a")];
        let mut post = PostSearchTrace::new(false);
        post.after_expansion(&[], &expanded);
        post.after_predicate(&[]);
        post.after_dedup(&[]);
        assert!(post.unscored.is_empty());
        assert!(post.predicate_evaluated.is_empty());
        assert!(post.predicate_suppressed.is_empty());
        assert!(post.deduped.is_empty());
    }

    fn embedding_state_for(
        index_width: usize,
        embedder_width: usize,
    ) -> (bool, Option<trace::OllamaState>) {
        let db = crate::database::KnowledgeDB::open(std::path::Path::new(":memory:")).unwrap();
        db.ensure_vector_table(index_width).unwrap();
        let embedder = crate::embeddings::FakeEmbedder::with_dimensions(embedder_width);
        let mut phases = trace::Phases::default();
        let mut embedding = None;
        let vector = query_vector(&db, &embedder, "query", false, &mut phases, &mut embedding);
        (vector.is_some(), embedding)
    }

    #[test]
    fn query_vector_records_success_when_the_width_matches() {
        let (used, state) = embedding_state_for(4, 4);
        let state = state.unwrap();
        assert!(used);
        assert!(state.embedding_succeeded);
        assert_eq!(state.embedding_dims, Some(4));
    }

    #[test]
    fn query_vector_records_failure_when_the_width_mismatches() {
        let (used, state) = embedding_state_for(3, 4);
        let state = state.unwrap();
        assert!(!used);
        assert!(!state.embedding_succeeded);
        assert_eq!(state.embedding_dims, Some(4));
    }

    // -- skip_agent ----------------------------------------------------------

    #[test]
    fn skip_agent_explore() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: None,
            tool_input: None,
            agent_type: Some("Explore".to_string()),
            transcript_path: None,
            tool_response: None,
        };
        assert!(skip_agent(&input));
    }

    #[test]
    fn skip_agent_plan() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: None,
            tool_input: None,
            agent_type: Some("Plan".to_string()),
            transcript_path: None,
            tool_response: None,
        };
        assert!(skip_agent(&input));
    }

    #[test]
    fn skip_agent_normal() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: None,
            tool_input: None,
            agent_type: Some("Main".to_string()),
            transcript_path: None,
            tool_response: None,
        };
        assert!(!skip_agent(&input));
    }

    #[test]
    fn skip_agent_none() {
        let input = HookInput {
            hook_event_name: "PreToolUse".to_string(),
            session_id: None,
            tool_name: None,
            tool_input: None,
            agent_type: None,
            transcript_path: None,
            tool_response: None,
        };
        assert!(!skip_agent(&input));
    }

    // -- format_imperative ---------------------------------------------------

    #[test]
    fn format_imperative_single_source() {
        let results = vec![SearchResult {
            id: "c1".into(),
            title: "Error Handling".into(),
            body: "Use anyhow for errors.".into(),
            tags: String::new(),
            source_file: "errors.md".into(),
            heading_path: String::new(),
            score: 0.8,
            is_universal: false,
            applies_when_json: None,
            language_json: None,
            score_fts_fallback: None,
            score_fts_structural: None,
            score_vector: None,
        }];

        let formatted = format_imperative(&results);
        assert!(formatted.contains("PROJECT CONVENTIONS (source: errors.md)"));
        assert!(formatted.contains("Apply these patterns"));
        assert!(formatted.contains("Use anyhow for errors."));
    }

    #[test]
    fn format_imperative_multiple_sources() {
        let results = vec![
            SearchResult {
                id: "c1".into(),
                title: "Error Handling".into(),
                body: "Use anyhow for errors.".into(),
                tags: String::new(),
                source_file: "errors.md".into(),
                heading_path: String::new(),
                score: 0.8,
                is_universal: false,
                applies_when_json: None,
                language_json: None,
                score_fts_fallback: None,
                score_fts_structural: None,
                score_vector: None,
            },
            SearchResult {
                id: "c2".into(),
                title: "Naming".into(),
                body: "Use snake_case.".into(),
                tags: String::new(),
                source_file: "naming.md".into(),
                heading_path: String::new(),
                score: 0.7,
                is_universal: false,
                applies_when_json: None,
                language_json: None,
                score_fts_fallback: None,
                score_fts_structural: None,
                score_vector: None,
            },
        ];

        let formatted = format_imperative(&results);
        assert!(formatted.contains("PROJECT CONVENTIONS (source: errors.md)"));
        assert!(formatted.contains("PROJECT CONVENTIONS (source: naming.md)"));
    }

    #[test]
    fn format_imperative_empty_results() {
        let formatted = format_imperative(&[]);
        assert!(formatted.is_empty());
    }

    // -- transcript_path ---------------------------------------------------

    #[test]
    fn last_user_message_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(
            &path,
            r#"{"type":"assistant","message":{"content":"hello"}}
{"type":"user","message":{"content":"fix the error handling"}}
{"type":"assistant","message":{"content":"done"}}
"#,
        )
        .unwrap();

        let msg = last_user_message(&path).unwrap();
        assert_eq!(msg, "fix the error handling");
    }

    #[test]
    fn last_user_message_missing_file() {
        let path = std::env::temp_dir().join("lore-nonexistent-transcript.jsonl");
        assert!(last_user_message(&path).is_none());
    }

    #[test]
    fn last_user_message_bounded_read_small_file() {
        // A file smaller than 32KB should be read in full.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.jsonl");
        std::fs::write(
            &path,
            r#"{"type":"user","message":{"content":"first"}}
{"type":"user","message":{"content":"second"}}
"#,
        )
        .unwrap();

        let msg = last_user_message(&path).unwrap();
        assert_eq!(msg, "second");
    }

    #[test]
    fn last_user_message_bounded_read_large_file() {
        // A file larger than 32KB should only read the tail.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.jsonl");

        let mut content = String::new();
        // Write enough filler lines to exceed 32KB.
        for i in 0..500 {
            use std::fmt::Write as _;
            let _ = writeln!(
                content,
                "{{\"type\":\"assistant\",\"message\":{{\"content\":\"filler line {i} {}\"}}}}",
                "x".repeat(100)
            );
        }
        // The last user message should be near the end.
        content.push_str("{\"type\":\"user\",\"message\":{\"content\":\"the real query\"}}\n");
        content.push_str("{\"type\":\"assistant\",\"message\":{\"content\":\"response\"}}\n");

        assert!(content.len() > 32_768, "test file should exceed 32KB");
        std::fs::write(&path, &content).unwrap();

        let msg = last_user_message(&path).unwrap();
        assert_eq!(msg, "the real query");
    }

    #[test]
    fn last_user_message_discards_partial_first_line() {
        // When seeking into the middle of a file, the first partial line
        // should be discarded rather than causing a parse error.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.jsonl");

        let mut content = String::new();
        // Write enough data to exceed 32KB.
        for _ in 0..400 {
            content.push_str(
                "{\"type\":\"assistant\",\"message\":{\"content\":\"padding padding padding padding padding padding padding padding\"}}\n",
            );
        }
        content.push_str("{\"type\":\"user\",\"message\":{\"content\":\"query after padding\"}}\n");

        assert!(content.len() > 32_768);
        std::fs::write(&path, &content).unwrap();

        let msg = last_user_message(&path).unwrap();
        assert_eq!(msg, "query after padding");
    }

    #[test]
    fn last_user_message_no_user_messages_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-user.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"assistant\",\"message\":{\"content\":\"hello\"}}\n",
        )
        .unwrap();

        assert!(last_user_message(&path).is_none());
    }

    // -- validate_transcript_path ---------------------------------------------

    #[test]
    fn validate_transcript_path_under_home() {
        // Override $HOME to a tempdir so the transcript created inside it
        // canonicalises under the configured home prefix, without
        // depending on the real $HOME being writable.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let path = home.join("transcript.jsonl");
        std::fs::write(&path, "").unwrap();

        let home_str = home.to_string_lossy();
        temp_env::with_vars([("HOME", Some(home_str.as_ref()))], || {
            assert!(
                validate_transcript_path(&path).is_some(),
                "path under $HOME should be valid"
            );
        });
    }

    #[test]
    fn validate_transcript_path_outside_home() {
        // A file outside $HOME should fail validation.
        // /tmp is typically NOT under $HOME.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evil.jsonl");
        std::fs::write(&path, "").unwrap();

        let home = std::env::var("HOME").unwrap();
        if !dir.path().starts_with(&home) {
            assert!(
                validate_transcript_path(&path).is_none(),
                "path outside $HOME should be rejected"
            );
        }
        // If tmp IS under $HOME (unusual), skip this assertion.
    }

    #[test]
    fn validate_transcript_path_nonexistent() {
        let path = PathBuf::from("/nonexistent/path/transcript.jsonl");
        assert!(
            validate_transcript_path(&path).is_none(),
            "nonexistent path should return None"
        );
    }

    // -- dedup_file_path ------------------------------------------------------

    #[test]
    fn dedup_file_path_returns_deterministic_hash() {
        let path = dedup_file_path("60de87ba-e944-42c0-91f5-3cd3c38938de");
        let filename = path.file_name().unwrap().to_str().unwrap();
        assert!(filename.starts_with("lore-session-"));
        // 16 hex chars after the prefix.
        let hash_part = filename.strip_prefix("lore-session-").unwrap();
        assert_eq!(hash_part.len(), 16, "hash should be 16 hex chars");
        assert!(
            hash_part.chars().all(|c| c.is_ascii_hexdigit()),
            "hash should be hex: {hash_part}"
        );
        assert!(path.starts_with(std::env::temp_dir()));

        // Same input always produces the same hash.
        let path2 = dedup_file_path("60de87ba-e944-42c0-91f5-3cd3c38938de");
        assert_eq!(path, path2, "same session ID must produce same path");
    }

    #[test]
    fn dedup_file_path_similar_ids_produce_different_hashes() {
        // These IDs would have collided under character-level sanitisation
        // (both would become "abc-123") but should differ under hashing.
        let path_a = dedup_file_path("abc:123");
        let path_b = dedup_file_path("abc/123");
        assert_ne!(path_a, path_b, "similar IDs must hash to different paths");
    }

    #[test]
    fn dedup_file_path_empty_session_id() {
        let path = dedup_file_path("");
        let filename = path.file_name().unwrap().to_str().unwrap();
        assert!(
            filename.starts_with("lore-session-"),
            "empty ID should still produce a valid filename"
        );
        let hash_part = filename.strip_prefix("lore-session-").unwrap();
        assert_eq!(hash_part.len(), 16);
    }

    // -- read_dedup / write_dedup / reset_dedup --------------------------------

    #[test]
    fn read_dedup_missing_file_returns_empty() {
        let path = std::env::temp_dir().join("lore-nonexistent-dedup-file");
        let set = read_dedup(&path);
        assert!(set.is_empty());
    }

    #[test]
    fn write_dedup_read_dedup_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");

        write_dedup(&path, &["c1", "c2", "c3"]).unwrap();
        let ids = read_dedup(&path);
        assert_eq!(ids.len(), 3);
        assert!(ids.contains("c1"));
        assert!(ids.contains("c2"));
        assert!(ids.contains("c3"));
    }

    #[test]
    fn write_dedup_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");

        write_dedup(&path, &["c1"]).unwrap();
        write_dedup(&path, &["c2"]).unwrap();
        let ids = read_dedup(&path);
        assert_eq!(ids.len(), 2);
        assert!(ids.contains("c1"));
        assert!(ids.contains("c2"));
    }

    #[test]
    fn reset_dedup_clears_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");

        write_dedup(&path, &["c1", "c2"]).unwrap();
        reset_dedup(&path).unwrap();
        let ids = read_dedup(&path);
        assert!(ids.is_empty(), "should be empty after reset");
    }

    #[test]
    fn reset_dedup_creates_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");

        reset_dedup(&path).unwrap();
        assert!(path.exists());
        let ids = read_dedup(&path);
        assert!(ids.is_empty());
    }

    #[test]
    fn reset_dedup_truncates_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");

        write_dedup(&path, &["c1"]).unwrap();
        reset_dedup(&path).unwrap();
        let ids = read_dedup(&path);
        assert!(ids.is_empty(), "reset should truncate existing content");
    }

    // -- sanitize_for_log ----------------------------------------------------

    #[test]
    fn sanitize_for_log_escapes_ansi_and_newlines() {
        // ANSI CSI sequence must be rendered as visible escapes so a tampered
        // DB row cannot clear or recolour the operator's terminal.
        let payload = "\x1b[2J\x1b[31malert\x1b[0m\nnext";
        let sanitized = sanitize_for_log(payload);
        assert!(
            !sanitized.contains('\x1b'),
            "raw ESC must not leak through: {sanitized}"
        );
        assert!(
            !sanitized.contains('\n'),
            "raw newline must not leak through: {sanitized}"
        );
        assert!(
            sanitized.contains("alert"),
            "visible content should survive sanitisation: {sanitized}"
        );
    }

    #[test]
    fn sanitize_for_log_passes_through_printable_ascii() {
        let payload = "patterns/git-branch-pr.md";
        assert_eq!(sanitize_for_log(payload), payload);
    }

    // -- dedup_filter_and_record -----------------------------------------------

    fn make_search_result(id: &str) -> crate::database::SearchResult {
        crate::database::SearchResult {
            id: id.to_string(),
            title: String::new(),
            body: String::new(),
            tags: String::new(),
            source_file: "test.md".to_string(),
            heading_path: String::new(),
            score: 1.0,
            is_universal: false,
            applies_when_json: None,
            language_json: None,
            score_fts_fallback: None,
            score_fts_structural: None,
            score_vector: None,
        }
    }

    #[test]
    fn dedup_filter_and_record_filters_seen_and_records_new() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");

        // Seed the dedup file with one existing ID.
        write_dedup(&path, &["s\tc1"]).unwrap();

        let results = vec![
            make_search_result("c1"),
            make_search_result("c2"),
            make_search_result("c3"),
        ];

        let filtered = dedup_filter_and_record(&path, "s", &results).unwrap();
        assert_eq!(filtered.len(), 2, "c1 should be filtered out");
        assert!(filtered.iter().all(|r| r.id != "c1"));

        // Verify that c2 and c3 were recorded.
        let seen = read_dedup(&path);
        assert!(seen.contains("s\tc1"));
        assert!(seen.contains("s\tc2"));
        assert!(seen.contains("s\tc3"));
    }

    #[test]
    fn dedup_filter_and_record_sequential_accumulates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");

        // Create the file.
        reset_dedup(&path).unwrap();

        // First invocation records c1.
        let r1 = vec![make_search_result("c1")];
        let filtered1 = dedup_filter_and_record(&path, "s", &r1).unwrap();
        assert_eq!(filtered1.len(), 1);

        // Second invocation should filter c1, keep c2.
        let r2 = vec![make_search_result("c1"), make_search_result("c2")];
        let filtered2 = dedup_filter_and_record(&path, "s", &r2).unwrap();
        assert_eq!(filtered2.len(), 1);
        assert_eq!(filtered2[0].id, "c2");

        // Both should now be recorded.
        let seen = read_dedup(&path);
        assert_eq!(seen.len(), 2);
        assert!(seen.contains("s\tc1"));
        assert!(seen.contains("s\tc2"));
    }

    #[test]
    fn reset_dedup_clears_under_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup");

        write_dedup(&path, &["c1", "c2"]).unwrap();
        reset_dedup(&path).unwrap();

        // After reset, filter_and_record should see no prior IDs.
        let results = vec![make_search_result("c1")];
        let filtered = dedup_filter_and_record(&path, "s", &results).unwrap();
        assert_eq!(filtered.len(), 1, "c1 should pass after reset");
    }

    #[test]
    fn the_session_start_snapshot_names_the_provider_and_hides_userinfo() {
        let mut config = Config::default_with(
            PathBuf::from("docs"),
            PathBuf::from("lore.db"),
            "nomic-embed-text",
        );
        config.ollama.as_mut().unwrap().host = "http://user:secret@127.0.0.1:11434".to_string();
        let snapshot = snapshot_full_config(&config);
        assert_eq!(snapshot.embedder_provider, "ollama");
        assert_eq!(snapshot.ollama_host, "http://127.0.0.1:11434");

        config.embedding = Some(config::EmbeddingConfig {
            provider: config::OPENAI_COMPATIBLE.to_string(),
            url: "http://user:secret@127.0.0.1:8080/v1".to_string(),
            model: "nomic-embed-text-v1.5".to_string(),
            api_key_environment_variable_name: None,
            dimensions: config::Dimensions::Auto,
        });
        let snapshot = snapshot_full_config(&config);
        assert_eq!(snapshot.embedder_provider, "openai-compatible");
        assert_eq!(snapshot.ollama_host, "http://127.0.0.1:8080/v1");
        assert_eq!(snapshot.ollama_model, "nomic-embed-text-v1.5");
    }
}
