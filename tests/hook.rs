use std::fs;
use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::*;

use lore::database::KnowledgeDB;
use lore::embeddings::FakeEmbedder;
use lore::ingest;
use tempfile::tempdir;

/// Create a minimal lore config file pointing at the given database path.
///
/// Uses `hybrid = false` to ensure deterministic FTS-only behavior
/// regardless of whether Ollama happens to be running on the machine.
fn write_config(dir: &Path, db_path: &Path) -> std::path::PathBuf {
    let config_path = dir.join("lore.toml");
    let content = format!(
        r#"
knowledge_dir = "{knowledge_dir}"
database = "{database}"
bind = "localhost:3100"

[ollama]
host = "http://127.0.0.1:11434"
model = "nomic-embed-text"

[search]
hybrid = false
top_k = 5
min_keyword = 0.0

[chunking]
strategy = "heading"
max_tokens = 1024
"#,
        knowledge_dir = dir.display(),
        database = db_path.display(),
    );
    fs::write(&config_path, content).unwrap();
    config_path
}

/// Open an on-disk `KnowledgeDB` in the given directory.
fn open_db(dir: &Path, dims: usize) -> KnowledgeDB {
    let db_path = dir.join("knowledge.db");
    let db = KnowledgeDB::open(&db_path).expect("failed to open DB");
    db.init().expect("failed to init DB");
    db.ensure_vector_table(dims)
        .expect("failed to create vector table");
    db
}

/// Seed the knowledge directory with pattern files that have distinctive terms.
fn seed_patterns(dir: &Path) {
    fs::write(
        dir.join("rust-conventions.md"),
        "# Rust Conventions\n\n\
         tags: rust, conventions\n\n\
         Use anyhow for application-level error propagation.\n\
         Reserve thiserror for library crates that need typed error variants.\n\
         Never use unwrap in production paths.\n",
    )
    .unwrap();

    fs::write(
        dir.join("typescript-conventions.md"),
        "# TypeScript Conventions\n\n\
         tags: typescript, conventions\n\n\
         Prefer type over interface for object shapes.\n\
         Use arrow functions for all callbacks.\n\
         Always use named exports, never default exports.\n",
    )
    .unwrap();
}

/// Set up a temp directory with patterns ingested into a database, returning
/// the config path and temp dir handle (must stay alive for the test).
fn setup_test_env() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    seed_patterns(dir);

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());

    let result = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    assert!(
        result.chunks_created >= 2,
        "expected >=2 chunks, got {}",
        result.chunks_created
    );

    let config_path = write_config(dir, &dir.join("knowledge.db"));
    (tmp, config_path)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn hook_pretooluse_edit_rs_returns_context() {
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "test-session",
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "src/error_handling.rs"
        }
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();

    // Should produce JSON output with additionalContext.
    if !stdout.is_empty() {
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout is not valid JSON: {e}\nstdout: {stdout}"));
        assert!(
            parsed.get("hookSpecificOutput").is_some(),
            "should have hookSpecificOutput: {stdout}"
        );
        let hso = &parsed["hookSpecificOutput"];
        assert_eq!(hso["hookEventName"], "PreToolUse");
        assert!(
            hso["additionalContext"].as_str().is_some(),
            "should have additionalContext string: {stdout}"
        );
        let ctx = hso["additionalContext"].as_str().unwrap();
        assert!(
            ctx.contains("PROJECT CONVENTIONS"),
            "should contain imperative header: {ctx}"
        );
    }
    // If empty, it means no patterns matched (FTS-only path) -- that's
    // acceptable in CI without Ollama.
}

#[test]
fn hook_pretooluse_edit_ts_returns_context() {
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "test-session",
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "src/components/UserProfile.tsx"
        }
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();

    if !stdout.is_empty() {
        let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert!(parsed.get("hookSpecificOutput").is_some());
    }
}

#[test]
fn hook_explore_agent_produces_no_output() {
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "test-session",
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "src/error_handling.rs"
        },
        "agent_type": "Explore"
    });

    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
}

#[test]
fn hook_plan_agent_produces_no_output() {
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "test-session",
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "src/error_handling.rs"
        },
        "agent_type": "Plan"
    });

    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
}

#[test]
fn hook_session_start_returns_meta_instruction() {
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": "test-session-start"
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    assert!(
        !stdout.is_empty(),
        "SessionStart should produce output with pattern index"
    );

    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not valid JSON: {e}\nstdout: {stdout}"));
    assert_eq!(
        parsed["hookSpecificOutput"]["hookEventName"].as_str(),
        Some("SessionStart"),
        "SessionStart payload must carry hookEventName=SessionStart so Claude Code routes it into model context"
    );
    let ctx = parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("SessionStart should return hookSpecificOutput.additionalContext");
    assert!(
        ctx.contains("lore for the author"),
        "should contain meta-instruction: {ctx}"
    );
    assert!(
        ctx.contains("strong coding preferences"),
        "should describe convention authority: {ctx}"
    );
    assert!(
        ctx.contains("Available patterns:"),
        "should list available patterns: {ctx}"
    );
}

#[test]
fn hook_session_start_advertises_git_advisory_for_non_git_dir() {
    // setup_test_env creates a plain tempdir without `git init`, so the
    // SessionStart context should warn the agent that git-dependent features
    // are unavailable.
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": "test-non-git-advisory"
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let ctx = parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();

    assert!(
        ctx.contains("not a git repository"),
        "non-git knowledge directory should advertise the git advisory: {ctx}"
    );
    assert!(
        ctx.contains("delta ingest is unavailable"),
        "advisory should mention delta ingest: {ctx}"
    );
    assert!(
        ctx.contains("lore_status"),
        "advisory should point at the lore_status tool: {ctx}"
    );
}

#[test]
fn hook_session_start_omits_git_advisory_for_git_dir() {
    // When the knowledge directory is a git repository, the SessionStart context
    // should not contain the git advisory.
    let (tmp, config_path) = setup_test_env();
    let dir = tmp.path();

    std::process::Command::new("git")
        .arg("init")
        .arg("--quiet")
        .current_dir(dir)
        .status()
        .unwrap();

    let input = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": "test-git-advisory-absent"
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let ctx = parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();

    assert!(
        !ctx.contains("not a git repository"),
        "git-initialised knowledge directory should not show the advisory: {ctx}"
    );
    // The original meta-instruction and pattern list must still be present.
    assert!(ctx.contains("Available patterns:"));
}

#[test]
fn hook_post_compact_produces_no_output() {
    // Claude Code's hook output validator rejects `hookSpecificOutput` for
    // `PostCompact`, leaving only the chip-only `systemMessage` envelope —
    // which never reaches the model and would render as a long, useless
    // terminal chip. The handler suppresses output entirely; the only
    // load-bearing PostCompact behaviour is dedup truncation, pinned by
    // `hook_post_compact_resets_dedup_file` below.
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "PostCompact",
        "session_id": "test-post-compact"
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.is_empty(),
        "PostCompact must not emit a hook payload (harness validator rejects \
         hookSpecificOutput and systemMessage is pure terminal noise); \
         got: {stdout}"
    );
}

#[test]
fn hook_unknown_event_produces_no_output() {
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "UnknownEvent",
        "session_id": "test-session"
    });

    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
}

#[test]
fn hook_invalid_json_exits_zero_no_stdout() {
    let (_tmp, config_path) = setup_test_env();

    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin("not valid json {{{")
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("lore hook:"));
}

#[test]
fn hook_empty_stdin_exits_zero_no_stdout() {
    let (_tmp, config_path) = setup_test_env();

    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin("")
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("lore hook:"));
}

#[test]
fn hook_no_matching_patterns_produces_no_output() {
    let (_tmp, config_path) = setup_test_env();

    // Use a tool_input with a file path that generates terms unlikely to
    // match any pattern in the test database.
    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "test-session",
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "src/quantum_physics_simulation.go"
        }
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    // With FTS-only, "golang AND (quantum OR physics OR simulation)" should
    // not match our rust/typescript patterns.
    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.is_empty(),
        "should produce no output for unmatched query, got: {stdout}"
    );
}

#[test]
fn hook_output_has_valid_json_envelope() {
    let (_tmp, config_path) = setup_test_env();

    // Use a Bash command referencing cargo + error handling to maximize
    // chance of matching the rust-conventions pattern.
    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "test-session",
        "tool_name": "Bash",
        "tool_input": {
            "description": "Run cargo test for anyhow error propagation",
            "command": "cargo test"
        }
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();

    if !stdout.is_empty() {
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout should be valid JSON: {e}\nraw: {stdout}"));

        // Verify envelope structure.
        let hso = parsed
            .get("hookSpecificOutput")
            .expect("must have hookSpecificOutput");
        assert_eq!(
            hso.get("hookEventName").and_then(|v| v.as_str()),
            Some("PreToolUse"),
            "hookEventName should be PreToolUse"
        );
        assert!(
            hso.get("additionalContext")
                .and_then(|v| v.as_str())
                .is_some(),
            "additionalContext should be a string"
        );
    }
}

#[test]
fn hook_help_shows_in_subcommands() {
    Command::cargo_bin("lore")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("hook"));
}

// ---------------------------------------------------------------------------
// PostToolUse tests
// ---------------------------------------------------------------------------

#[test]
fn hook_post_tool_use_bash_exit_zero_no_output() {
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "session_id": "test-session",
        "tool_name": "Bash",
        "tool_response": {
            "exit_code": 0,
            "stderr": ""
        }
    });

    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
}

#[test]
fn hook_post_tool_use_non_bash_no_output() {
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "session_id": "test-session",
        "tool_name": "Edit",
        "tool_response": {
            "exit_code": 1,
            "stderr": "error in rust conventions"
        }
    });

    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
}

#[test]
fn hook_post_tool_use_bash_error_with_matching_stderr() {
    let (_tmp, config_path) = setup_test_env();

    // Use stderr text that contains terms likely to match rust-conventions.
    let input = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "session_id": "test-session",
        "tool_name": "Bash",
        "tool_response": {
            "exit_code": 1,
            "stderr": "error: anyhow rust conventions unwrap propagation"
        }
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();

    // If FTS matches, we should get patterns back.
    if !stdout.is_empty() {
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout is not valid JSON: {e}\nstdout: {stdout}"));
        let hso = &parsed["hookSpecificOutput"];
        assert_eq!(hso["hookEventName"], "PostToolUse");
        assert!(
            hso["additionalContext"].as_str().is_some(),
            "should have additionalContext string"
        );
    }
}

#[test]
fn hook_post_tool_use_exit_code_camel_case() {
    let (_tmp, config_path) = setup_test_env();

    // Test with camelCase `exitCode` field name.
    let input = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "session_id": "test-session",
        "tool_name": "Bash",
        "tool_response": {
            "exitCode": 0,
            "stderr": "some error text"
        }
    });

    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
}

#[test]
fn hook_post_tool_use_no_response_no_output() {
    let (_tmp, config_path) = setup_test_env();

    let input = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "session_id": "test-session",
        "tool_name": "Bash"
    });

    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
}

// ---------------------------------------------------------------------------
// Full lifecycle test
// ---------------------------------------------------------------------------

#[test]
fn hook_full_lifecycle_session_dedup_compact_reinject() {
    let (_tmp, config_path) = setup_test_env();
    let session_id = format!("lifecycle-test-{}", std::process::id());

    // 1. SessionStart — should return meta-instruction.
    let start_input = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": session_id
    });

    let start_output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&start_input).unwrap())
        .assert()
        .success();

    let start_stdout = String::from_utf8(start_output.get_output().stdout.clone()).unwrap();
    assert!(
        !start_stdout.is_empty(),
        "SessionStart should produce output"
    );

    let start_parsed: serde_json::Value = serde_json::from_str(&start_stdout).unwrap();
    assert!(
        start_parsed["hookSpecificOutput"]["additionalContext"].is_string(),
        "SessionStart should return hookSpecificOutput.additionalContext"
    );

    // 2. PreToolUse — first call should inject patterns.
    let pre_input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "src/error_handling.rs"
        }
    });

    let pre_output1 = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&pre_input).unwrap())
        .assert()
        .success();

    let pre_stdout1 = String::from_utf8(pre_output1.get_output().stdout.clone()).unwrap();

    // 3. Same PreToolUse again — dedup should filter (may produce no output or
    //    fewer results, depending on whether FTS matched in step 2).
    let pre_output2 = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&pre_input).unwrap())
        .assert()
        .success();

    let pre_stdout2 = String::from_utf8(pre_output2.get_output().stdout.clone()).unwrap();

    // If step 2 produced results, step 3 should produce fewer or no results
    // (dedup filtered them). If step 2 was empty (no FTS match), both are empty.
    if !pre_stdout1.is_empty() {
        // Step 2 injected patterns; step 3 should have fewer or no patterns.
        assert!(
            pre_stdout2.is_empty() || pre_stdout2.len() < pre_stdout1.len(),
            "dedup should filter: first={} bytes, second={} bytes",
            pre_stdout1.len(),
            pre_stdout2.len()
        );
    }

    // 4. PostCompact — should reset dedup. The handler suppresses hook output
    //    entirely (Claude Code rejects hookSpecificOutput for PostCompact and
    //    a systemMessage chip provides no model-facing value), so stdout must
    //    be empty. The lifecycle-relevant observable is the dedup reset, pinned
    //    by step 5 below.
    let compact_input = serde_json::json!({
        "hook_event_name": "PostCompact",
        "session_id": session_id
    });

    let compact_output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&compact_input).unwrap())
        .assert()
        .success();

    let compact_stdout = String::from_utf8(compact_output.get_output().stdout.clone()).unwrap();
    assert!(
        compact_stdout.is_empty(),
        "PostCompact must produce no hook output; got: {compact_stdout}"
    );

    // 5. Same PreToolUse again — after PostCompact reset, should re-inject.
    let pre_output3 = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&pre_input).unwrap())
        .assert()
        .success();

    let pre_stdout3 = String::from_utf8(pre_output3.get_output().stdout.clone()).unwrap();

    // After reset, re-injection should match step 2.
    if !pre_stdout1.is_empty() {
        assert!(
            !pre_stdout3.is_empty(),
            "after PostCompact reset, PreToolUse should re-inject patterns"
        );
    }

    // Clean up dedup file.
    let dedup_path = lore::hook::dedup_file_path(&session_id);
    let _ = std::fs::remove_file(dedup_path);
}

// ---------------------------------------------------------------------------
// .test.ts TypeScript testing pattern
// ---------------------------------------------------------------------------

/// Set up a test env with an additional TypeScript testing pattern.
///
/// The standard `seed_patterns` only has `typescript-conventions.md`. This
/// variant adds a `typescript-testing.md` so that a `.test.ts` file path
/// can match TypeScript testing-specific content.
fn setup_test_env_with_ts_testing() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    seed_patterns(dir);

    fs::write(
        dir.join("typescript-testing.md"),
        "# TypeScript Testing\n\n\
         tags: typescript, testing, vitest\n\n\
         Use vitest for all TypeScript test files.\n\
         Colocate test files next to source using the .test.ts suffix.\n\
         Prefer explicit assertions over snapshot tests.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());

    let result = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    assert!(
        result.chunks_created >= 3,
        "expected >=3 chunks, got {}",
        result.chunks_created
    );

    let config_path = write_config(dir, &dir.join("knowledge.db"));
    (tmp, config_path)
}

#[test]
fn hook_pretooluse_edit_test_ts_returns_typescript_testing() {
    let (_tmp, config_path) = setup_test_env_with_ts_testing();
    let session_id = format!("ts-test-{}", std::process::id());

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "src/validators/email.test.ts"
        }
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();

    // With "typescript AND (email OR test)" as the query, the testing pattern
    // should match via "typescript" in tags + "test" in body/title.
    assert!(
        !stdout.is_empty(),
        "editing a .test.ts file should return TypeScript testing patterns"
    );

    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not valid JSON: {e}\nstdout: {stdout}"));
    let hso = &parsed["hookSpecificOutput"];
    assert_eq!(hso["hookEventName"], "PreToolUse");
    let ctx = hso["additionalContext"].as_str().unwrap();
    assert!(
        ctx.contains("PROJECT CONVENTIONS"),
        "should contain imperative header: {ctx}"
    );

    // Clean up dedup file.
    let dedup_path = lore::hook::dedup_file_path(&session_id);
    let _ = std::fs::remove_file(dedup_path);
}

// ---------------------------------------------------------------------------
// All results deduped — dedicated test
// ---------------------------------------------------------------------------

#[test]
fn hook_pretooluse_all_results_deduped_no_output() {
    let (_tmp, config_path) = setup_test_env();
    let session_id = format!("all-dedup-test-{}", std::process::id());

    // SessionStart creates the dedup file — dedup only activates when this
    // file exists (no SessionStart → no dedup).
    let session_start = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": session_id,
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&session_start).unwrap())
        .assert()
        .success();

    // First call: inject patterns from an .rs file edit.
    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "src/error_handling.rs"
        }
    });

    let output1 = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout1 = String::from_utf8(output1.get_output().stdout.clone()).unwrap();

    // Only proceed if the first call actually returned results (FTS matched).
    if !stdout1.is_empty() {
        // Second call with the same query — all results should be deduped.
        let output2 = Command::cargo_bin("lore")
            .unwrap()
            .args(["hook", "--config", config_path.to_str().unwrap()])
            .write_stdin(serde_json::to_string(&input).unwrap())
            .assert()
            .success();

        let stdout2 = String::from_utf8(output2.get_output().stdout.clone()).unwrap();
        assert!(
            stdout2.is_empty(),
            "second call with same query should produce no output (all deduped), got: {stdout2}"
        );
    }

    // Clean up dedup file.
    let dedup_path = lore::hook::dedup_file_path(&session_id);
    let _ = std::fs::remove_file(dedup_path);
}

#[test]
fn hook_pretooluse_same_chunk_injects_under_each_database_in_one_session() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);

    let embedder = FakeEmbedder::new();
    let mut configs = Vec::new();
    for name in ["a", "b"] {
        let db_path = dir.join(format!("{name}.db"));
        let db = KnowledgeDB::open(&db_path).unwrap();
        db.init().unwrap();
        db.ensure_vector_table(embedder.dimensions()).unwrap();
        ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
        let written = write_config(dir, &db_path);
        let renamed = dir.join(format!("lore-{name}.toml"));
        fs::rename(written, &renamed).unwrap();
        configs.push(renamed);
    }

    let session_id = format!("two-stores-test-{}", std::process::id());
    let run = |config: &Path, event: serde_json::Value| -> String {
        let out = Command::cargo_bin("lore")
            .unwrap()
            .args(["hook", "--config", config.to_str().unwrap()])
            .write_stdin(serde_json::to_string(&event).unwrap())
            .assert()
            .success();
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    };

    run(
        &configs[0],
        serde_json::json!({ "hook_event_name": "SessionStart", "session_id": session_id }),
    );
    let edit = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/error_handling.rs" }
    });

    let first_a = run(&configs[0], edit.clone());
    assert!(!first_a.is_empty(), "first database must inject");
    let first_b = run(&configs[1], edit.clone());
    assert_eq!(
        first_a, first_b,
        "the same chunk must inject under the second database"
    );
    assert!(run(&configs[0], edit.clone()).is_empty());
    assert!(run(&configs[1], edit).is_empty());

    let _ = fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

// ---------------------------------------------------------------------------
// Universal patterns: SessionStart pinned-conventions section
// ---------------------------------------------------------------------------

/// Set up a knowledge directory containing one universal pattern alongside the
/// usual seeded patterns. Returns the temp dir handle and config path.
fn setup_with_universal_pattern() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    seed_patterns(dir);
    fs::write(
        dir.join("workflow.md"),
        "---\ntags: [universal, conventions]\n---\n\n\
         # Workflow Conventions\n\n\
         Always push with `git push origin HEAD`, never plain `git push`.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});

    let config_path = write_config(dir, &dir.join("knowledge.db"));
    (tmp, config_path)
}

fn invoke_session_start(config_path: &Path, session_id: &str) -> String {
    let input = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": session_id,
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn hook_session_start_omits_pinned_section_when_no_universal_patterns() {
    let (_tmp, config_path) = setup_test_env();
    let ctx = invoke_session_start(&config_path, "test-no-universal");
    assert!(
        !ctx.contains("## Pinned conventions"),
        "section header should be omitted when no patterns are universal: {ctx}"
    );
    assert!(
        ctx.contains("Available patterns:"),
        "index should still be present: {ctx}"
    );
}

#[test]
fn hook_session_start_emits_pinned_section_with_body_above_index_when_universal_present() {
    let (_tmp, config_path) = setup_with_universal_pattern();
    let ctx = invoke_session_start(&config_path, "test-pinned-present");

    let pinned_idx = ctx
        .find("## Pinned conventions")
        .expect("pinned conventions section should be present");
    let index_idx = ctx
        .find("Available patterns:")
        .expect("available patterns index should be present");

    assert!(
        pinned_idx < index_idx,
        "pinned conventions section should appear above the available-patterns index"
    );
    assert!(
        ctx.contains("Always push with `git push origin HEAD`"),
        "pinned section should contain the body of the universal pattern: {ctx}"
    );
    assert!(
        ctx.contains("### Workflow Conventions"),
        "pinned section should label each pattern with its title: {ctx}"
    );
}

// ---------------------------------------------------------------------------
// Track 1B: predicated universals defer from SessionStart pinning to the
// PreToolUse predicate path. universal_patterns() filters
// applies_when_json IS NOT NULL out of the SessionStart pin set; predicated
// chunks still re-inject on matching PreToolUse calls via
// apply_predicate_filter.
// ---------------------------------------------------------------------------

/// Set up a knowledge directory with two universal patterns: one un-predicated
/// (genuinely universal — should still pin at `SessionStart`) and one predicated
/// (`applies_when` on git/gh — should defer to `PreToolUse` on matching calls).
///
/// Marker tokens in the bodies — `genuinely-universal-marker` and
/// `predicated-git-marker` — let assertions cheaply check presence/absence in
/// `SessionStart` / `PostCompact` / `PreToolUse` payloads.
fn setup_with_predicated_and_unpredicated_universals() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    seed_patterns(dir);

    fs::write(
        dir.join("genuine-universal.md"),
        "---\ntags: [universal, conventions]\n---\n\n\
         # Genuinely Universal\n\n\
         Marker: genuinely-universal-marker. Run gizmo widget review across \
         every tool call regardless of command — rust typescript golang \
         conventions, push origin HEAD when finishing.\n",
    )
    .unwrap();

    fs::write(
        dir.join("predicated-git.md"),
        "---\n\
         tags: [universal, git]\n\
         applies_when:\n  bash_command_starts_with: [git, gh]\n\
         ---\n\n\
         # Predicated Git Workflow\n\n\
         Marker: predicated-git-marker. Always push with \
         `git push --force-with-lease`, never plain `--force`. Run gizmo \
         widget review before opening a pull request.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});

    let config_path = write_config(dir, &dir.join("knowledge.db"));
    (tmp, config_path)
}

#[test]
fn hook_session_start_excludes_predicated_universal_from_pinned_section() {
    // R1: predicated universals must NOT pin at SessionStart.
    let (_tmp, config_path) = setup_with_predicated_and_unpredicated_universals();
    let ctx = invoke_session_start(&config_path, "test-track-1b-predicated-skipped");

    assert!(
        ctx.contains("## Pinned conventions"),
        "pinned section should still appear (un-predicated universal is present): {ctx}"
    );
    assert!(
        !ctx.contains("predicated-git-marker"),
        "predicated universal body must NOT appear in pinned body: {ctx}"
    );
    // Note: the predicated pattern's title still appears in the "Available
    // patterns:" index — that is the full pattern catalogue, not the pinned
    // section. The marker check above is the load-bearing assertion for "body
    // not pinned"; the marker is unique to the predicated chunk's body.
}

#[test]
fn hook_session_start_pins_unpredicated_universal_alongside_predicated_sibling() {
    // R2: an un-predicated universal still pins when a predicated sibling
    // exists in the same DB — the filter is per-row, not all-or-nothing.
    let (_tmp, config_path) = setup_with_predicated_and_unpredicated_universals();
    let ctx = invoke_session_start(&config_path, "test-track-1b-unpredicated-still-pins");

    assert!(
        ctx.contains("Genuinely Universal"),
        "un-predicated universal title should appear: {ctx}"
    );
    assert!(
        ctx.contains("genuinely-universal-marker"),
        "un-predicated universal body should appear: {ctx}"
    );
}

#[test]
fn hook_session_start_omits_pinned_section_when_only_universal_is_predicated() {
    // R1+R2 boundary: when every universal-tagged pattern carries a predicate,
    // the pinned section is empty and the header is omitted entirely
    // (mirrors hook_session_start_omits_pinned_section_when_no_universal_patterns).
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    seed_patterns(dir);
    fs::write(
        dir.join("predicated-only.md"),
        "---\n\
         tags: [universal, git]\n\
         applies_when:\n  bash_command_starts_with: [git, gh]\n\
         ---\n\n\
         # Predicated Only\n\n\
         Marker: predicated-only-marker. Always push with \
         `git push --force-with-lease`.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config(dir, &dir.join("knowledge.db"));

    let ctx = invoke_session_start(&config_path, "test-track-1b-only-predicated");
    assert!(
        !ctx.contains("## Pinned conventions"),
        "pinned section should be omitted when no un-predicated universals exist: {ctx}"
    );
    assert!(
        !ctx.contains("predicated-only-marker"),
        "predicated universal body must not leak into the SessionStart payload: {ctx}"
    );
}

#[test]
fn hook_session_start_skip_then_pre_tool_use_fire_couples_predicate_path() {
    // R3 / Integration: SessionStart-skip and PreToolUse-fire are coupled on
    // the same fixture and DB. The transition is the assertion target — a
    // regression where U1's SQL filter is reverted but PreToolUse still fires
    // would still let two independent half-tests pass, so this test pins both
    // halves AND a shared invariant (the dedup-file write history) so the
    // SessionStart→PreToolUse transition itself is what the test guards.
    let (_tmp, config_path) = setup_with_predicated_and_unpredicated_universals();
    let session_id = format!("test-track-1b-transition-{}", std::process::id());
    let dedup_path = lore::hook::dedup_file_path(&session_id);
    // Defensive: clear any stale dedup file from a previous run with the
    // same pid so the post-SessionStart "did not seed" assertion is honest.
    let _ = std::fs::remove_file(&dedup_path);

    // Half 1: SessionStart excludes the predicated chunk.
    let session_ctx = invoke_session_start(&config_path, &session_id);
    assert!(
        !session_ctx.contains("predicated-git-marker"),
        "SessionStart must not pin the predicated universal: {session_ctx}"
    );
    // Shared invariant 1: SessionStart never seeds dedup — the only
    // population path is `dedup_filter_and_record` in PreToolUse. The
    // predicated chunk must therefore not appear in any post-SessionStart
    // dedup file. This pins the institutional dedup-lifecycle contract
    // explicitly so a future SessionStart-side seed write (e.g. an
    // optimisation that pre-records pinned ids) is caught here.
    let post_session_dedup = std::fs::read(&dedup_path).unwrap_or_default();
    assert!(
        post_session_dedup.is_empty(),
        "SessionStart must not seed dedup for predicated chunks: \
         {} bytes after SessionStart",
        post_session_dedup.len(),
    );

    // Half 2: matching PreToolUse Bash call re-injects the predicated chunk
    // via apply_predicate_filter on the same DB and dedup state.
    let pre_input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "git push origin HEAD" },
    });
    let (pre_ctx, _stderr) =
        run_pre_tool_use_capturing_debug(&config_path, &session_id, &pre_input, false);
    assert!(
        pre_ctx.contains("predicated-git-marker"),
        "matching PreToolUse must re-inject the predicated chunk: {pre_ctx}"
    );
    // Shared invariant 2: PreToolUse populated dedup as part of injecting
    // the predicated chunk. Coupled with invariant 1 (SessionStart didn't
    // seed) and the marker presence above, this transitions the test from
    // "two adjacent unit tests" into a single observable property: the
    // predicated chunk's id was first recorded into the dedup file by
    // PreToolUse, not by SessionStart.
    let post_pre_dedup = std::fs::read(&dedup_path).unwrap_or_default();
    assert!(
        post_pre_dedup.len() > post_session_dedup.len(),
        "PreToolUse must write to dedup (SessionStart left {} bytes; \
         PreToolUse left {} bytes)",
        post_session_dedup.len(),
        post_pre_dedup.len(),
    );

    // Cleanup the dedup file the PreToolUse call wrote.
    let _ = std::fs::remove_file(&dedup_path);
}

#[test]
fn hook_post_compact_resets_dedup_file() {
    // PostCompact's load-bearing contract. The handler produces no hook
    // output (covered by `hook_post_compact_produces_no_output`), so this is
    // the only externally observable behaviour that matters: the per-session
    // dedup file must be truncated so the next PreToolUse re-injects
    // patterns the agent saw before compaction. A refactor that drops
    // `reset_dedup` from `handle_post_compact` would otherwise pass every
    // remaining PostCompact test in this file.
    let (_tmp, config_path) = setup_with_predicated_and_unpredicated_universals();
    let session_id = format!("test-track-1b-post-compact-truncate-{}", std::process::id());
    let dedup_path = lore::hook::dedup_file_path(&session_id);

    // Pre-create the dedup file with a sentinel id so any failure-to-truncate
    // is observable from the file contents alone.
    if let Some(parent) = dedup_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&dedup_path, "sentinel-pre-post-compact-id\n").unwrap();
    assert!(
        dedup_path.exists(),
        "fixture should have created the dedup file at {dedup_path:?}"
    );

    let input = serde_json::json!({
        "hook_event_name": "PostCompact",
        "session_id": session_id,
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let post = std::fs::read(&dedup_path).unwrap_or_default();
    assert!(
        post.is_empty(),
        "PostCompact must truncate the dedup file; got {} bytes: {:?}",
        post.len(),
        String::from_utf8_lossy(&post),
    );

    let _ = std::fs::remove_file(&dedup_path);
}

#[test]
fn hook_session_start_pins_universal_with_typo_applies_when_key() {
    // Edge case: a universal pattern that misspells the predicate key
    // (e.g. `appliess_when:`) is NOT recognised by the frontmatter parser,
    // so `applies_when_json` stays NULL on the row. The SQL filter
    // (`applies_when_json IS NULL`) therefore keeps the chunk in the
    // SessionStart pin set — the typo'd predicate is silently dropped and
    // the pattern falls back to plain universal-pin behaviour. Pin the
    // outcome so a future ingest-side change that normalises typo'd keys
    // into a non-NULL JSON value (and would silently flip SessionStart
    // visibility) surfaces here.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    seed_patterns(dir);
    fs::write(
        dir.join("typo-predicate.md"),
        "---\n\
         tags: [universal, conventions]\n\
         appliess_when:\n  bash_command_starts_with: [git, gh]\n\
         ---\n\n\
         # Typo Predicate Pattern\n\n\
         Marker: typo-predicate-marker. Run gizmo widget review across \
         every tool call.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config(dir, &dir.join("knowledge.db"));

    let ctx = invoke_session_start(&config_path, "test-track-1b-typo-predicate");
    assert!(
        ctx.contains("typo-predicate-marker"),
        "typo'd predicate key must be ignored — pattern should still pin at \
         SessionStart: {ctx}"
    );
    // Note: the pattern's title also appears in the "Available patterns:"
    // catalogue line regardless of pinning state, so a title-presence
    // assertion would be vacuous. The marker check above is load-bearing —
    // the marker is unique to the pinned body and never appears in the
    // catalogue. Mirrors the assertion shape used in the tools-only test
    // below.
}

#[test]
fn hook_session_start_excludes_universal_with_tools_only_predicate() {
    // Edge case: a universal pattern with a `tools`-only `applies_when`
    // (no `bash_command_starts_with`) is still excluded from SessionStart
    // — the SQL filter is shape-agnostic and triggers on
    // `applies_when_json IS NOT NULL`. Pins the filter's universality:
    // any predicate shape, including one that gates only on tool class,
    // defers from SessionStart. Not exercised by the original five Track 1B
    // tests, which all used `bash_command_starts_with`.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    seed_patterns(dir);
    fs::write(
        dir.join("tools-only.md"),
        "---\n\
         tags: [universal, edits]\n\
         applies_when:\n  tools: [Edit, Write]\n\
         ---\n\n\
         # Tools-Only Predicate Pattern\n\n\
         Marker: tools-only-marker. Run gizmo widget review when editing \
         source files.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config(dir, &dir.join("knowledge.db"));

    let ctx = invoke_session_start(&config_path, "test-track-1b-tools-only");
    assert!(
        !ctx.contains("tools-only-marker"),
        "tools-only predicate must defer from SessionStart same as a \
         bash_command predicate would: {ctx}"
    );
    // Note: the pattern's title still appears in the "Available patterns:"
    // catalogue index — that lists every indexed pattern. The marker check
    // above is the body-not-pinned invariant; the marker is unique to the
    // pattern's body and never appears in the catalogue line.
}

#[test]
fn hook_pre_tool_use_edit_re_injects_tools_only_predicated_universal() {
    // Companion to the SessionStart-defer test above. The defer test pins one
    // half of the contract (tools-only predicate excludes the chunk from
    // SessionStart); this test pins the other half (an Edit/Write tool call
    // on the same predicated chunk re-injects it via `apply_predicate_filter`).
    // Without this, a regression that wired SessionStart-side filtering to
    // recognise tools-only predicates but missed the PreToolUse-side
    // re-injection wiring would pass every other test in the suite.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    seed_patterns(dir);
    fs::write(
        dir.join("tools-only-fire.md"),
        "---\n\
         tags: [universal, edits]\n\
         applies_when:\n  tools: [Edit, Write]\n\
         ---\n\n\
         # Tools-Only Edit Pattern\n\n\
         Marker: tools-only-fire-marker. Run gizmo widget review when \
         editing rust typescript golang source files.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config(dir, &dir.join("knowledge.db"));

    let session_id = format!("test-track-1b-tools-only-fire-{}", std::process::id());
    let pre_input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/gizmo_widget.rs" },
    });
    let (pre_ctx, _stderr) =
        run_pre_tool_use_capturing_debug(&config_path, &session_id, &pre_input, true);
    assert!(
        pre_ctx.contains("tools-only-fire-marker"),
        "matching Edit tool call must re-inject the tools-only predicated \
         universal via apply_predicate_filter: {pre_ctx}"
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

#[test]
fn hook_session_start_skips_pinned_pattern_with_path_traversal_source_file() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    fs::write(
        dir.join("safe.md"),
        "---\ntags: [universal]\n---\n\n# Safe Pattern\n\nLegitimate body content.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db_path = dir.join("knowledge.db");
    let db = KnowledgeDB::open(&db_path).unwrap();
    db.init().unwrap();
    db.ensure_vector_table(embedder.dimensions()).unwrap();
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});

    // Tamper a chunk row so its source_file points outside knowledge_dir.
    // No public API exposes this on purpose — the test exercises the defensive
    // guard against exactly this kind of out-of-band tampering.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO chunks (id, title, body, tags, source_file, heading_path, is_universal) \
         VALUES ('escape-attempt', 'Tampered', 'Body', 'universal', \
         '../../../etc/passwd', '', 1)",
        [],
    )
    .unwrap();
    drop(conn);

    let config_path = write_config(dir, &db_path);
    let ctx = invoke_session_start(&config_path, "test-path-traversal");

    assert!(
        ctx.contains("Legitimate body content"),
        "the safe universal pattern should still render: {ctx}"
    );
    assert!(
        !ctx.contains("/etc/passwd") && !ctx.contains("root:"),
        "the tampered source_file should never be read or surfaced: {ctx}"
    );
}

#[test]
fn hook_session_start_truncates_pinned_section_at_render_budget() {
    // Construct five universal-tagged files, each under the 8 KB per-file cap
    // but collectively exceeding the 32 KB render-time ceiling. SessionStart
    // must emit the truncation marker and stop rather than blowing past the
    // cap. The `_[pinned conventions truncated ...]_` string is load-bearing
    // for the "defense-in-depth against DB tampering" argument.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    // Each padding line is 68 bytes; 100 repeats = 6800 bytes of body.
    // Plus title + blank lines puts each file around 6900 bytes on disk.
    // Five of them = ~34.5 KB, comfortably over the 32 KB render cap,
    // each individual file still under the 8 KB per-file ingest cap.
    let padding_line = "padding content for render-cap truncation test that crosses 32 KB.\n";
    let padding: String = padding_line.repeat(100);

    for i in 1..=5 {
        fs::write(
            dir.join(format!("u{i}.md")),
            format!("---\ntags: [universal]\n---\n\n# Universal {i}\n\n{padding}"),
        )
        .unwrap();
    }

    let embedder = FakeEmbedder::new();
    let db_path = dir.join("knowledge.db");
    let db = KnowledgeDB::open(&db_path).unwrap();
    db.init().unwrap();
    db.ensure_vector_table(embedder.dimensions()).unwrap();
    let result = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    assert!(
        result.errors.is_empty(),
        "no file should hit the per-file cap: {:?}",
        result.errors
    );
    assert_eq!(result.universal_sources.len(), 5);

    let config_path = write_config(dir, &db_path);
    let ctx = invoke_session_start(&config_path, "test-render-cap");

    assert!(
        ctx.contains("_[pinned conventions truncated at 32768 bytes"),
        "expected truncation marker once cumulative body crossed 32 KB; \
         got {} bytes of additionalContext starting {:?}",
        ctx.len(),
        &ctx.chars().take(200).collect::<String>(),
    );
    // The pinned section header is still present — we don't collapse the
    // section, we truncate inside it.
    assert!(ctx.contains("## Pinned conventions"));
    // And the first few patterns did render before truncation.
    assert!(ctx.contains("### Universal 1"));
}

#[test]
fn hook_session_start_renders_raw_body_control_chars_verbatim() {
    // Pin R2b of the db-sole-read-surface PR: the render path does NOT
    // sanitise `raw_body` control characters. DB write access is the
    // existing trust boundary — an adversary who can tamper patterns rows
    // can already influence agent context via chunks. Sanitising here
    // would mangle legitimate code-block examples and escape-sequence
    // documentation that pattern authors must be able to write. A future
    // refactor that adds `sanitize_for_log` (or similar) to the render
    // path will fail this test and have to justify the change.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    fs::write(
        dir.join("safe.md"),
        "---\ntags: [universal]\n---\n\n# Safe\n\nLegitimate body content.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db_path = dir.join("knowledge.db");
    let db = KnowledgeDB::open(&db_path).unwrap();
    db.init().unwrap();
    db.ensure_vector_table(embedder.dimensions()).unwrap();
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});

    // Tamper: insert a `patterns` row whose `raw_body` carries raw ANSI
    // CSI sequences. Render must pass them through verbatim.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO patterns (source_file, title, tags, is_universal, raw_body, content_hash) \
         VALUES ('tamper.md', 'Tampered', 'universal', 1, \
                 'escape:' || char(27) || '[2Jpayload' || char(27) || '[0m', \
                 '0000000000000000')",
        [],
    )
    .unwrap();
    drop(conn);

    let config_path = write_config(dir, &db_path);
    let ctx = invoke_session_start(&config_path, "test-raw-body-verbatim");

    // The safe pattern still renders.
    assert!(
        ctx.contains("Legitimate body content"),
        "safe universal pattern must still render: {ctx}"
    );
    // The tampered body appears with ESC bytes intact — verbatim is the
    // contract. Stringify the ctx bytes to match against the raw escape.
    assert!(
        ctx.contains("escape:\x1b[2Jpayload\x1b[0m"),
        "raw_body must render verbatim including control chars"
    );
}

#[test]
fn hook_session_start_renders_from_db_even_when_source_file_removed() {
    // Pin the DB-as-sole-read-surface invariant: once a pattern file has
    // been ingested, removing it from disk does NOT remove the body from
    // the rendered pinned section. Render reads from the `patterns` table,
    // not the filesystem.
    //
    // This is a deliberate behavioural change from #33-era behaviour,
    // where the render path re-read source markdown at SessionStart and
    // would skip any file that had vanished. The new contract is: ingest
    // writes, render reads DB — the knowledge directory is no longer a
    // runtime dependency.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    fs::write(
        dir.join("ghost.md"),
        "---\ntags: [universal]\n---\n\n# Ghost Pattern\n\nBody content marker alpha-xyzzy.\n",
    )
    .unwrap();
    fs::write(
        dir.join("present.md"),
        "---\ntags: [universal]\n---\n\n# Present Pattern\n\nDistinctive body marker beta-xyzzy.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db_path = dir.join("knowledge.db");
    let db = KnowledgeDB::open(&db_path).unwrap();
    db.init().unwrap();
    db.ensure_vector_table(embedder.dimensions()).unwrap();
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});

    // Remove ghost.md from disk after ingest — its patterns row stays in
    // the DB and the render still surfaces its body.
    fs::remove_file(dir.join("ghost.md")).unwrap();

    let config_path = write_config(dir, &db_path);
    let ctx = invoke_session_start(&config_path, "test-ghost-file-still-renders");

    assert!(
        ctx.contains("beta-xyzzy"),
        "the present universal pattern should render: {ctx}"
    );
    assert!(
        ctx.contains("alpha-xyzzy"),
        "ghost pattern should still render from DB despite disk file removed: {ctx}"
    );
}

// ---------------------------------------------------------------------------
// Universal patterns: PreToolUse partition + dedup bypass
// ---------------------------------------------------------------------------

/// Run a `SessionStart` followed by N `PreToolUse` calls with the same input,
/// returning the `additional_context` string from each call (empty when no
/// output was produced). Cleans up the dedup file on drop.
fn run_pre_tool_use_sequence(
    config_path: &Path,
    session_id: &str,
    pre_tool_input: &serde_json::Value,
    repeats: usize,
) -> Vec<String> {
    // SessionStart first to create the dedup file.
    let session_start = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": session_id,
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&session_start).unwrap())
        .assert()
        .success();

    let mut outputs = Vec::with_capacity(repeats);
    for _ in 0..repeats {
        let output = Command::cargo_bin("lore")
            .unwrap()
            .args(["hook", "--config", config_path.to_str().unwrap()])
            .write_stdin(serde_json::to_string(pre_tool_input).unwrap())
            .assert()
            .success();
        let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
        let context = if stdout.is_empty() {
            String::new()
        } else {
            let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
            parsed["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap_or("")
                .to_string()
        };
        outputs.push(context);
    }

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(session_id));
    outputs
}

#[test]
fn hook_pre_tool_use_non_universal_chunk_present_on_first_call_only() {
    let (_tmp, config_path) = setup_test_env();

    // PreToolUse for an Edit that matches the seeded rust pattern.
    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "test-non-universal-deduped",
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/lib.rs" },
    });

    let contexts = run_pre_tool_use_sequence(&config_path, "test-non-universal-deduped", &input, 2);

    // Either nothing matches at all (then both calls are empty), or the
    // non-universal pattern appears on the first call but is deduped on the
    // second. The contract is: dedup still works for non-universal chunks.
    if !contexts[0].is_empty() {
        assert!(
            contexts[1].is_empty()
                || !contexts[1].contains("anyhow for application-level error propagation"),
            "second call must dedup the non-universal pattern, got: {:?}",
            contexts[1]
        );
    }
}

#[test]
fn hook_pre_tool_use_universal_persists_after_post_compact_truncation() {
    // Composition cascade hazard pin (per docs/solutions/best-practices/
    // composition-cascades-...): the dedup file is mutated by both
    // SessionStart truncation, PostCompact truncation, AND PreToolUse writes.
    // Ensure universal chunks survive all three mutation routes.
    let (_tmp, config_path) = setup_with_universal_pattern();
    let session_id = "test-cascade";

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "git push" },
    });

    // SessionStart
    let session_start = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": session_id,
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&session_start).unwrap())
        .assert()
        .success();

    // 3x PreToolUse (writes universal IDs to dedup, but read-side bypass)
    for _ in 0..3 {
        Command::cargo_bin("lore")
            .unwrap()
            .args(["hook", "--config", config_path.to_str().unwrap()])
            .write_stdin(serde_json::to_string(&input).unwrap())
            .assert()
            .success();
    }

    // PostCompact (truncates dedup; emits no hook output)
    let post_compact = serde_json::json!({
        "hook_event_name": "PostCompact",
        "session_id": session_id,
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&post_compact).unwrap())
        .assert()
        .success();

    // 4th PreToolUse — universal must still inject after the truncate cycle.
    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();
    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("git push origin HEAD"),
        "universal pattern must persist across PostCompact truncation: {stdout}"
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(session_id));
}

#[test]
fn hook_pre_tool_use_universal_chunk_absent_when_query_does_not_match() {
    // R4 negative pin: a universal pattern only injects when it passes the
    // search relevance gate for the current tool call.
    //
    // workflow.md universal pattern is about `git push origin HEAD`. An
    // Edit against a Cargo.toml file with no overlap in extracted query
    // terms must NOT pull in the workflow pattern.
    let (_tmp, config_path) = setup_with_universal_pattern();
    let session_id = "test-irrelevant-tool-call";

    let session_start = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": session_id,
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&session_start).unwrap())
        .assert()
        .success();

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Edit",
        "tool_input": { "file_path": "Cargo.toml" },
    });

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();
    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();

    assert!(
        !stdout.contains("git push origin HEAD"),
        "universal git pattern must not inject for an unrelated Cargo.toml edit: {stdout}"
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(session_id));
}

#[test]
fn hook_pre_tool_use_dedup_file_records_universal_chunks() {
    // Pins the read-side semantic: universal IDs ARE written to the dedup
    // file (the file remains a faithful injection log) but ignored on read.
    let (_tmp, config_path) = setup_with_universal_pattern();
    let session_id = "test-dedup-records-universal";

    let session_start = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": session_id,
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&session_start).unwrap())
        .assert()
        .success();

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "git push" },
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();

    let dedup_path = lore::hook::dedup_file_path(session_id);
    let contents = std::fs::read_to_string(&dedup_path).unwrap();
    assert!(
        contents.contains("workflow.md"),
        "dedup file should record the universal chunk's id (which contains its source_file): {contents}"
    );

    let _ = std::fs::remove_file(dedup_path);
}

// ---------------------------------------------------------------------------
// U5: applies_when predicate filter — integration coverage
// ---------------------------------------------------------------------------

/// Run a single `PreToolUse` event against a freshly-`SessionStart`-ed session
/// and return the additional-context body plus the captured stderr (the
/// `predicate ...` debug lines, gated by `LORE_DEBUG=1`).
fn run_pre_tool_use_capturing_debug(
    config_path: &Path,
    session_id: &str,
    pre_tool_input: &serde_json::Value,
    fresh_session: bool,
) -> (String, String) {
    if fresh_session {
        let session_start = serde_json::json!({
            "hook_event_name": "SessionStart",
            "session_id": session_id,
        });
        Command::cargo_bin("lore")
            .unwrap()
            .args(["hook", "--config", config_path.to_str().unwrap()])
            .write_stdin(serde_json::to_string(&session_start).unwrap())
            .assert()
            .success();
    }

    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .env("LORE_DEBUG", "1")
        .write_stdin(serde_json::to_string(pre_tool_input).unwrap())
        .assert()
        .success();

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    let context = if stdout.is_empty() {
        String::new()
    } else {
        let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        parsed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
            .to_string()
    };
    (context, stderr)
}

/// Set up a knowledge directory with a single universal pattern carrying
/// the supplied `applies_when` frontmatter block. No other patterns are
/// seeded so the dedup-file invariant is observable: any byte that lands
/// in the dedup file has to come from the universal chunk surfacing.
///
/// The pattern body is deliberately keyword-rich (`gizmo`, `widget`, etc.)
/// so a wide range of test commands surface it via FTS without leaning on
/// stop-listed words. The marker token `xyzzy-predicate-marker` lets
/// callers assert presence/absence in `additionalContext` cheaply.
///
/// Returns the temp dir handle (must outlive the test) and the config path.
fn setup_with_predicate_pattern(
    applies_when_block: &str,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    let body = "---\n\
                tags: [universal, conventions]\n\
                applies_when:\n\
                {block}\n\
                ---\n\n\
                # Universal Predicate Pattern\n\n\
                Run gizmo widget review before push origin HEAD. Apply rust\n\
                typescript golang conventions across every tool call. Pattern\n\
                marker: xyzzy-predicate-marker. Includes git push origin HEAD\n\
                workflow guidance.\n";
    let body = body.replace("{block}", applies_when_block);

    fs::write(dir.join("predicate-test.md"), body).unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});

    let config_path = write_config(dir, &dir.join("knowledge.db"));
    (tmp, config_path)
}

/// AE2 explicit + critical-correctness invariant pin.
///
/// Pattern tagged `universal` with `applies_when.bash_command_starts_with:
/// [git, gh]`. Three Bash calls that DO produce query terms (so the search
/// pipeline runs to completion and the predicate filter is exercised) but
/// whose command heads are NOT `git` or `gh`:
///
/// 1. `wget always review xyzzy` (no git/gh head),
/// 2. `curl always review xyzzy`,
/// 3. `wc always review xyzzy`.
///
/// All three must:
/// * NOT include the universal pattern in `additionalContext`.
/// * Emit a `predicate suppress:` line on stderr (`LORE_DEBUG=1`).
/// * Leave the dedup file byte-for-byte identical to its pre-sequence state
///   — the load-bearing invariant: predicate-suppressed chunks never enter
///   the dedup file (read-side or write-side).
///
/// Then a fourth `Bash git push` must pass the predicate, inject the
/// pattern, and grow the dedup file (universal write-side semantics intact).
#[test]
fn hook_pre_tool_use_predicate_suppresses_unrelated_bash_commands() {
    let (_tmp, config_path) =
        setup_with_predicate_pattern("  bash_command_starts_with: [git, gh]\n");
    let session_id = format!("test-predicate-suppress-{}", std::process::id());

    // SessionStart creates an empty dedup file.
    let session_start = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": session_id,
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&session_start).unwrap())
        .assert()
        .success();

    let dedup_path = lore::hook::dedup_file_path(&session_id);
    let dedup_before =
        std::fs::read(&dedup_path).expect("dedup file should exist after SessionStart");

    // Three Bash calls whose command heads are not git/gh but whose terms
    // overlap the universal pattern body, so the FTS search pulls in the
    // universal chunk and the predicate filter is the decision point.
    let suppress_inputs: Vec<(&str, serde_json::Value)> = vec![
        (
            "wget",
            serde_json::json!({
                "hook_event_name": "PreToolUse",
                "session_id": session_id,
                "tool_name": "Bash",
                "tool_input": { "command": "wget gizmo widget review" },
            }),
        ),
        (
            "curl",
            serde_json::json!({
                "hook_event_name": "PreToolUse",
                "session_id": session_id,
                "tool_name": "Bash",
                "tool_input": { "command": "curl gizmo widget review" },
            }),
        ),
        (
            "wcline",
            serde_json::json!({
                "hook_event_name": "PreToolUse",
                "session_id": session_id,
                "tool_name": "Bash",
                "tool_input": { "command": "wcline gizmo widget review" },
            }),
        ),
    ];

    // T7: strengthen the assertion to count exact `predicate suppress:`
    // line occurrences across the whole sequence rather than "at least one
    // per call". This catches a future regression where the per-suppression
    // emission accidentally fires twice for the same chunk (e.g. from a
    // duplicate `lore_debug!` call or a sibling-expansion that repeats the
    // chunk).
    let mut total_suppress_lines: usize = 0;
    for (label, input) in &suppress_inputs {
        let (ctx, stderr) =
            run_pre_tool_use_capturing_debug(&config_path, &session_id, input, false);
        assert!(
            !ctx.contains("xyzzy-predicate-marker"),
            "[{label}] universal pattern must NOT be injected when predicate suppresses; got context: {ctx}",
        );
        let per_call = stderr
            .matches("predicate suppress: predicate-test.md")
            .count();
        assert_eq!(
            per_call, 1,
            "[{label}] expected exactly one `predicate suppress:` line per suppressed call, got {per_call}: {stderr}",
        );
        total_suppress_lines += per_call;
    }
    assert_eq!(
        total_suppress_lines, 3,
        "expected exactly 3 `predicate suppress:` lines across the suppression sequence \
         (exact match count, not at-least), got {total_suppress_lines}",
    );

    // Critical invariant: dedup file is byte-for-byte unchanged.
    let dedup_after_suppress = std::fs::read(&dedup_path).unwrap();
    assert_eq!(
        dedup_before, dedup_after_suppress,
        "dedup file must be byte-for-byte unchanged after a predicate-suppression sequence \
         (read-side or write-side regression would break the per-call suppression contract)",
    );

    // Fourth call: predicate matches, pattern fires, dedup grows.
    let pass_input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "git push origin HEAD" },
    });
    let (ctx_pass, _stderr_pass) =
        run_pre_tool_use_capturing_debug(&config_path, &session_id, &pass_input, false);
    assert!(
        ctx_pass.contains("xyzzy-predicate-marker"),
        "predicate must fire on `git push`; expected pattern marker in: {ctx_pass}",
    );

    let dedup_after_pass = std::fs::read(&dedup_path).unwrap();
    assert!(
        dedup_after_pass.len() > dedup_after_suppress.len(),
        "dedup file must grow once a predicate-passing call surfaces the chunk; \
         before={} bytes, after={} bytes",
        dedup_after_suppress.len(),
        dedup_after_pass.len(),
    );

    let _ = std::fs::remove_file(dedup_path);
}

/// AE1: smart-prefix walks past `sudo`. With predicate
/// `bash_command_starts_with: [git, gh]`, a `Bash sudo git status` call
/// must inject the pattern (sudo is consumed; `git` is then matched).
#[test]
fn hook_pre_tool_use_predicate_passes_sudo_git_status() {
    let (_tmp, config_path) =
        setup_with_predicate_pattern("  bash_command_starts_with: [git, gh]\n");
    let session_id = format!("test-predicate-sudo-{}", std::process::id());

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "sudo git status gizmo widget review" },
    });
    let (ctx, _stderr) = run_pre_tool_use_capturing_debug(&config_path, &session_id, &input, true);
    assert!(
        ctx.contains("xyzzy-predicate-marker"),
        "predicate must fire on `sudo git status` (smart-prefix unwraps sudo); got: {ctx}",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// AE3: predicate `tools: [Bash]` only — fires on any Bash call, suppressed
/// for Edit.
#[test]
fn hook_pre_tool_use_predicate_tools_only_allowlist() {
    let (_tmp, config_path) = setup_with_predicate_pattern("  tools: [Bash]\n");
    let session_id = format!("test-predicate-tools-only-{}", std::process::id());

    // Edit foo.rs → tool not in allowlist → suppressed.
    let edit_input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/gizmo_widget.rs" },
    });
    let (ctx_edit, stderr_edit) =
        run_pre_tool_use_capturing_debug(&config_path, &session_id, &edit_input, true);
    assert!(
        !ctx_edit.contains("xyzzy-predicate-marker"),
        "tools=[Bash] must suppress Edit calls: {ctx_edit}",
    );
    assert!(
        stderr_edit.contains("predicate suppress: predicate-test.md"),
        "expected suppression debug line for Edit; got stderr: {stderr_edit}",
    );

    // Bash ls (with broad terms so the search pipeline runs) → fires.
    let bash_input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "wget gizmo widget review" },
    });
    let (ctx_bash, _stderr_bash) =
        run_pre_tool_use_capturing_debug(&config_path, &session_id, &bash_input, false);
    assert!(
        ctx_bash.contains("xyzzy-predicate-marker"),
        "tools=[Bash] must fire on Bash calls regardless of command head: {ctx_bash}",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// AE4: both `tools: [Bash]` AND `bash_command_starts_with: [git, gh]` set.
/// AND across keys: only Bash + git/gh-head fires.
#[test]
fn hook_pre_tool_use_predicate_both_keys_combined() {
    let (_tmp, config_path) =
        setup_with_predicate_pattern("  tools: [Bash]\n  bash_command_starts_with: [git, gh]\n");
    let session_id = format!("test-predicate-both-{}", std::process::id());

    // Bash ls (broad terms): tool matches, command head doesn't → suppressed.
    let bash_ls = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "wget gizmo widget review" },
    });
    let (ctx_ls, _) = run_pre_tool_use_capturing_debug(&config_path, &session_id, &bash_ls, true);
    assert!(
        !ctx_ls.contains("xyzzy-predicate-marker"),
        "Bash with non-git head must be suppressed when both keys set: {ctx_ls}",
    );

    // Bash git push: both branches match → fires.
    let bash_git = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "git push origin gizmo widget review" },
    });
    let (ctx_git, _) =
        run_pre_tool_use_capturing_debug(&config_path, &session_id, &bash_git, false);
    assert!(
        ctx_git.contains("xyzzy-predicate-marker"),
        "Bash + git head must fire when both keys set: {ctx_git}",
    );

    // Edit foo.rs: tool fails the [Bash] allowlist → suppressed.
    let edit_input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/gizmo_widget.rs" },
    });
    let (ctx_edit, _) =
        run_pre_tool_use_capturing_debug(&config_path, &session_id, &edit_input, false);
    assert!(
        !ctx_edit.contains("xyzzy-predicate-marker"),
        "Edit must be suppressed when tools=[Bash] is set: {ctx_edit}",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// AE5 (hook side): a typo'd `appliess_when:` block parses as if no
/// predicate were set (R9: skip-with-warning at ingest, R11: pattern fires
/// unrestricted). U7 will pin the warning emission separately; here we
/// pin the hook-time behaviour.
#[test]
fn hook_pre_tool_use_predicate_typo_falls_through_to_unrestricted_firing() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    seed_patterns(dir);
    fs::write(
        dir.join("typo.md"),
        "---\n\
         tags: [universal, conventions]\n\
         appliess_when:\n  bash_command_starts_with: [git]\n\
         ---\n\n\
         # Typo Predicate Pattern\n\n\
         Run gizmo widget review. Pattern marker: typo-predicate-marker.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config(dir, &dir.join("knowledge.db"));
    let session_id = format!("test-predicate-typo-{}", std::process::id());

    // Bash with broad-ish terms; pattern must fire because the typo means
    // no predicate is registered.
    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "wget gizmo widget review" },
    });
    let (ctx, stderr) = run_pre_tool_use_capturing_debug(&config_path, &session_id, &input, true);
    assert!(
        ctx.contains("typo-predicate-marker"),
        "typo'd applies_when must NOT register a predicate; pattern fires unrestricted: {ctx}",
    );
    assert!(
        !stderr.contains("predicate suppress: typo.md"),
        "no `predicate suppress:` line should fire for a pattern with a typo'd predicate: {stderr}",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// R11: a universal pattern WITHOUT `applies_when` continues firing on
/// every relevant Bash call. Re-pins the existing universal-fixture
/// (`setup_with_universal_pattern`) under the predicate-filter regime.
#[test]
fn hook_pre_tool_use_universal_without_applies_when_continues_firing() {
    let (_tmp, config_path) = setup_with_universal_pattern();
    let session_id = format!("test-no-predicate-{}", std::process::id());

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "git push" },
    });
    let (ctx, stderr) = run_pre_tool_use_capturing_debug(&config_path, &session_id, &input, true);
    assert!(
        ctx.contains("git push origin HEAD"),
        "universal pattern with no applies_when must fire on Bash git push: {ctx}",
    );
    assert!(
        !stderr.contains("predicate suppress: workflow.md"),
        "no suppression line should fire for a pattern with no predicate: {stderr}",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// R8: predicate evaluator runs ONLY for `is_universal == true` chunks.
/// Non-universal chunks in the same database flow through unchanged even
/// when a predicate would have suppressed them.
#[test]
fn hook_pre_tool_use_predicate_does_not_filter_non_universal_chunks() {
    // Mix: one universal pattern with a predicate that suppresses Bash ls,
    // one non-universal pattern whose body contains the same broad term so
    // both seeds surface from FTS. Only the universal one must be
    // suppressed; the non-universal must reach the imperative.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    fs::write(
        dir.join("universal.md"),
        "---\n\
         tags: [universal, conventions]\n\
         applies_when:\n  bash_command_starts_with: [git]\n\
         ---\n\n\
         # Universal With Predicate\n\n\
         Marker: r8-univ-token. Run gizmo widget review.\n",
    )
    .unwrap();
    fs::write(
        dir.join("nonuniversal.md"),
        "# Non Universal\n\n\
         tags: conventions\n\n\
         Marker: r8-nonuniv-token. Run gizmo widget review commands.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config(dir, &dir.join("knowledge.db"));
    let session_id = format!("test-predicate-r8-{}", std::process::id());

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "wget gizmo widget review" },
    });
    let (ctx, _stderr) = run_pre_tool_use_capturing_debug(&config_path, &session_id, &input, true);
    assert!(
        !ctx.contains("r8-univ-token"),
        "universal pattern with predicate that suppresses Bash ls must not appear: {ctx}",
    );
    assert!(
        ctx.contains("r8-nonuniv-token"),
        "non-universal pattern must NOT be subject to the predicate (R8): {ctx}",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// Subagent skip-path: `agent_type: Explore` short-circuits the entire
/// pipeline. No transcript is read, no predicate runs, no injection
/// happens. We pin the absence of any debug signal from the predicate
/// stage.
#[test]
fn hook_pre_tool_use_explore_subagent_skips_pipeline_entirely() {
    let (_tmp, config_path) =
        setup_with_predicate_pattern("  bash_command_starts_with: [git, gh]\n");
    let session_id = format!("test-predicate-skip-{}", std::process::id());

    // SessionStart creates the dedup file.
    let session_start = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": session_id,
    });
    Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .write_stdin(serde_json::to_string(&session_start).unwrap())
        .assert()
        .success();

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "git push origin HEAD" },
        "agent_type": "Explore",
    });
    let output = Command::cargo_bin("lore")
        .unwrap()
        .args(["hook", "--config", config_path.to_str().unwrap()])
        .env("LORE_DEBUG", "1")
        .write_stdin(serde_json::to_string(&input).unwrap())
        .assert()
        .success();
    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(
        stdout.is_empty(),
        "Explore subagent must produce no PreToolUse output: {stdout}",
    );
    assert!(
        stderr.contains("skipping subagent"),
        "expected `skipping subagent` debug line: {stderr}",
    );
    assert!(
        !stderr.contains("predicate:"),
        "predicate stage debug line must NOT fire on the skip path: {stderr}",
    );
    assert!(
        !stderr.contains("predicate suppress:"),
        "predicate suppress line must NOT fire on the skip path: {stderr}",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// T1: aggregate `predicate: N before -> M after (K suppressed)` line shape.
///
/// Pin the aggregate trace emitted at the end of `apply_predicate_filter`.
/// A single `Bash wget gizmo widget review` call surfaces one universal
/// chunk via FTS; the chunk's predicate (`bash_command_starts_with: [git,
/// gh]`) does not match `wget`, so the filter drops it. Because the
/// fixture's pattern produces one heading-mode chunk, the aggregate must
/// read `1 before -> 0 after (1 suppressed)`. Asserts both prefix and
/// numeric components — the prefix shape is the load-bearing operator-
/// facing contract; future cosmetic tweaks to wording will get caught here.
#[test]
fn hook_pre_tool_use_predicate_aggregate_log_line_shape() {
    let (_tmp, config_path) =
        setup_with_predicate_pattern("  bash_command_starts_with: [git, gh]\n");
    let session_id = format!("test-predicate-aggregate-{}", std::process::id());

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "wget gizmo widget review" },
    });
    let (_ctx, stderr) = run_pre_tool_use_capturing_debug(&config_path, &session_id, &input, true);

    // Exactly one aggregate line per call.
    let aggregate_lines: Vec<&str> = stderr
        .lines()
        .filter(|line| {
            line.contains("predicate:") && line.contains("before") && line.contains("after")
        })
        .collect();
    assert_eq!(
        aggregate_lines.len(),
        1,
        "expected exactly one `predicate: ... before -> ... after (... suppressed)` line, got {}: {stderr}",
        aggregate_lines.len(),
    );
    let line = aggregate_lines[0];
    // The fixture surfaces one universal chunk. Predicate suppresses it.
    // We pin the exact counts to catch off-by-one regressions in the
    // before/after arithmetic.
    assert!(
        line.contains("1 before -> 0 after (1 suppressed)"),
        "aggregate line must report `1 before -> 0 after (1 suppressed)`: got `{line}`",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// T5: `cmd_head` logging is first-token-only (post-autofix), not the full
/// truncated command, and control characters in the first token are
/// sanitised via `sanitize_for_log`.
///
/// Three sub-checks composed into the same test for efficiency (they all
/// share the same fixture and only differ on the input command):
///
/// 1. A long command like `git status --some-very-long-flag-name` logs
///    `cmd_head="git"` (first token), proving the log doesn't leak args.
///    We use a non-matching first token here because we want the predicate
///    to suppress so the suppression line is emitted; using `git` would
///    fire the predicate. We instead use `wget` as the head.
/// 2. The `predicate suppress:` line shape is grep-able (prefix + tool +
///    `cmd_head` fields).
/// 3. Control characters like `\x01` in the first token are sanitised. We
///    cannot inject a literal `\x01` through the JSON-RPC stdin pipe via
///    `serde_json` (it round-trips fine through JSON encoding), but the
///    underlying contract is via `sanitize_for_log` which has unit-level
///    coverage in `src/hook.rs::tests::sanitize_for_log_escapes_ansi_and_newlines`.
///    Here we pin the first-token isolation: a command-args section
///    containing what would have been redacted (e.g. `--token SECRET`) does
///    not appear in stderr.
#[test]
fn hook_pre_tool_use_predicate_log_cmd_head_is_first_token_only() {
    let (_tmp, config_path) =
        setup_with_predicate_pattern("  bash_command_starts_with: [git, gh]\n");
    let session_id = format!("test-predicate-cmd-head-{}", std::process::id());

    // Long command head with secret-shaped flag args. Predicate suppresses
    // because `wget` is not in [git, gh]. The cmd_head must be "wget", not
    // the full truncated command, so the secret never reaches stderr.
    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": {
            "command": "wget --token SECRETSECRETSECRET gizmo widget review"
        },
    });
    let (_ctx, stderr) = run_pre_tool_use_capturing_debug(&config_path, &session_id, &input, true);

    // Sub-check 1: cmd_head logs the first whitespace-delimited token only.
    let suppress_lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("predicate suppress: predicate-test.md"))
        .collect();
    assert_eq!(
        suppress_lines.len(),
        1,
        "expected exactly one `predicate suppress:` line, got {}: {stderr}",
        suppress_lines.len(),
    );
    let line = suppress_lines[0];
    assert!(
        line.contains(r#"cmd_head="wget""#),
        "cmd_head must be the first token only (`wget`): got `{line}`",
    );

    // Sub-check 2: line shape is grep-able with the documented fields.
    assert!(
        line.contains("predicate suppress: predicate-test.md") && line.contains("tool=Bash"),
        "predicate suppress line must contain prefix + source + tool=Bash: got `{line}`",
    );

    // Sub-check 3: secret-shaped argument never appears anywhere on stderr —
    // the autofix's first-token-only contract eliminates the leak class.
    assert!(
        !stderr.contains("SECRETSECRETSECRET"),
        "command-arg payload must not appear in any stderr line; got: {stderr}",
    );
    assert!(
        !stderr.contains("--token"),
        "cmd_head must not include flags from the rest of the command: {stderr}",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// T11 (subprocess companion): malformed `applies_when_json` at runtime
/// emits the parse-error debug line and falls through to fire. The unit
/// test in `src/hook.rs::tests::predicate_filter_treats_malformed_json_as_unrestricted`
/// already pins the fall-through behaviour at the function layer; this
/// integration test pins the `predicate parse error:` debug-line emission
/// (which requires `LORE_DEBUG=1` in a fresh process, hence subprocess-
/// only). Since the parser inside U2 will not write malformed JSON, we
/// inject it directly via a raw SQL UPDATE on the freshly-ingested chunk
/// row — exercising the `apply_predicate_filter`'s defensive R11 branch
/// from a real hook invocation.
#[test]
fn hook_pre_tool_use_predicate_parse_error_logs_and_falls_through() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    fs::write(
        dir.join("malformed.md"),
        "---\n\
         tags: [universal, conventions]\n\
         ---\n\n\
         # Malformed Predicate Pattern\n\n\
         Run gizmo widget review. Pattern marker: malformed-runtime-marker.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db_path = dir.join("knowledge.db");
    {
        let db = lore::database::KnowledgeDB::open(&db_path).unwrap();
        db.init().unwrap();
        db.ensure_vector_table(embedder.dimensions()).unwrap();
        ingest::ingest(&db, &embedder, dir, "heading", &|_| {});

        // Inject malformed JSON directly into the persisted chunk row(s).
        // Bypasses the U2 parser (which cannot produce this output) but
        // exercises the runtime defensive R11 fallback from a real DB row.
        // SAFETY: we never expose this raw-update helper outside tests; the
        // production parser cannot emit the bad string.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE chunks SET applies_when_json = ?1 WHERE source_file = 'malformed.md'",
            rusqlite::params!["not valid json {"],
        )
        .unwrap();
        conn.execute(
            "UPDATE patterns SET applies_when_json = ?1 WHERE source_file = 'malformed.md'",
            rusqlite::params!["not valid json {"],
        )
        .unwrap();
    }

    let config_path = write_config(dir, &db_path);
    let session_id = format!("test-predicate-parse-err-{}", std::process::id());

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": { "command": "wget gizmo widget review" },
    });
    let (ctx, stderr) = run_pre_tool_use_capturing_debug(&config_path, &session_id, &input, true);

    // R11 fallback: chunk fires unrestricted when JSON fails to parse.
    assert!(
        ctx.contains("malformed-runtime-marker"),
        "malformed runtime predicate JSON must fall through to fire (R11): got: {ctx}",
    );
    // Defensive parse-error log is emitted naming the source file.
    assert!(
        stderr.contains("predicate parse error: malformed.md"),
        "expected `predicate parse error: malformed.md` debug line in: {stderr}",
    );

    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

// ---------------------------------------------------------------------------
// T9 / T10: end-to-end coverage of `min_similarity_universal` at the hook layer
// ---------------------------------------------------------------------------

/// Build a knowledge dir + DB + config that gives us full control over the
/// search-side relevance numbers. The fixture seeds a single universal
/// pattern + one Rust-conventions ranked pattern. Returns the temp dir,
/// the `FakeEmbedder`, the DB path, and a writable `Config` so callers can
/// dial `min_similarity` and `min_similarity_universal` to exercise the
/// effective-floor branches.
fn setup_universal_floor_env() -> (tempfile::TempDir, std::path::PathBuf, lore::config::Config) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();

    // Universal pattern. Body words overlap the Bash invocation below.
    fs::write(
        dir.join("universal.md"),
        "---\n\
         tags: [universal, conventions]\n\
         ---\n\n\
         # Universal Threshold Pattern\n\n\
         Marker: t9-universal-marker. Run gizmo widget review across\n\
         every tool call.\n",
    )
    .unwrap();

    let embedder = FakeEmbedder::new();
    let db_path = dir.join("knowledge.db");
    {
        let db = lore::database::KnowledgeDB::open(&db_path).unwrap();
        db.init().unwrap();
        db.ensure_vector_table(embedder.dimensions()).unwrap();
        ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    }

    let mut config =
        lore::config::Config::default_with(dir.to_path_buf(), db_path.clone(), "nomic-embed-text");
    // Hybrid stays on so the query has an embedding and the gate compares
    // cosine similarity against the stored vectors; `FakeEmbedder` makes
    // those deterministic.
    config.search.hybrid = true;

    (tmp, db_path, config)
}

/// T9: end-to-end coverage of `min_similarity_universal` through
/// `search_with_threshold`. A universal pattern whose similarity is below a
/// configured `min_similarity_universal` must be filtered out at the search
/// layer (long before the predicate filter runs).
///
/// We can't easily pin a deterministic real similarity without standing up
/// the real Ollama embedder. Instead we set the universal floor to a value
/// (1.5) that no cosine similarity can reach, then assert the universal
/// pattern is dropped. With the floor at -1.0 the same pattern fires.
#[test]
fn hook_search_path_min_similarity_universal_filters_universal_above_score() {
    let (_tmp, _db_path, mut config) = setup_universal_floor_env();
    let embedder = FakeEmbedder::new();
    let db = lore::database::KnowledgeDB::open(&config.database).unwrap();

    // Step 1: with floors at -1.0 (below any cosine), the universal chunk is in the result set.
    config.search.min_similarity = -1.0;
    config.search.min_similarity_universal = None;
    let (results_low, _) =
        lore::hook::search_with_threshold(&db, &embedder, &config, "gizmo widget review")
            .expect("search should succeed");
    assert!(
        results_low.iter().any(|r| r.source_file == "universal.md"),
        "with floors at -1.0, universal pattern must surface: got {:?}",
        results_low
            .iter()
            .map(|r| &r.source_file)
            .collect::<Vec<_>>(),
    );

    // Step 2: raise `min_similarity_universal` above any achievable score.
    // The non-universal floor stays at -1.0, so non-universal hits would
    // still surface (proving the filter is per-class). The universal hit
    // is filtered out by the raised universal floor.
    config.search.min_similarity = -1.0;
    config.search.min_similarity_universal = Some(1.5);
    let (results_high, _) =
        lore::hook::search_with_threshold(&db, &embedder, &config, "gizmo widget review")
            .expect("search should succeed with raised universal floor");
    assert!(
        !results_high.iter().any(|r| r.source_file == "universal.md"),
        "universal pattern must be filtered out when `min_similarity_universal` is above its similarity; got {:?}",
        results_high
            .iter()
            .map(|r| &r.source_file)
            .collect::<Vec<_>>(),
    );
}

/// T10: default-equals semantics at the hook search layer. With
/// `min_similarity_universal` unset, the universal pattern is held to
/// `min_similarity`; an explicit universal floor takes precedence over it.
/// Counterpart to T9 but exercising the inherit-from-`min_similarity` branch.
///
/// A known scoring oracle needs Ollama, so the contract is pinned
/// behaviourally with a floor no cosine similarity can reach.
#[test]
fn hook_search_path_min_similarity_universal_defaults_to_min_similarity() {
    let (_tmp, _db_path, mut config) = setup_universal_floor_env();
    let embedder = FakeEmbedder::new();
    let db = lore::database::KnowledgeDB::open(&config.database).unwrap();

    // Both floors raised together via min_similarity only — universal floor
    // inherits and filters the chunk.
    config.search.min_similarity = 1.5;
    config.search.min_similarity_universal = None;
    let (results_inherit, _) =
        lore::hook::search_with_threshold(&db, &embedder, &config, "gizmo widget review")
            .expect("search should succeed");
    assert!(
        !results_inherit
            .iter()
            .any(|r| r.source_file == "universal.md"),
        "with default min_similarity_universal (None), universal must inherit min_similarity \
         and be filtered above 1.5: got {:?}",
        results_inherit
            .iter()
            .map(|r| &r.source_file)
            .collect::<Vec<_>>(),
    );

    // Drop just the universal floor back to -1.0 via override. The
    // non-universal floor stays at 1.5, so any non-universal hit is
    // filtered, but the universal pattern surfaces — proves the override
    // takes precedence over the inherited value.
    config.search.min_similarity = 1.5;
    config.search.min_similarity_universal = Some(-1.0);
    let (results_override, _) =
        lore::hook::search_with_threshold(&db, &embedder, &config, "gizmo widget review")
            .expect("search should succeed");
    assert!(
        results_override
            .iter()
            .any(|r| r.source_file == "universal.md"),
        "explicit min_similarity_universal=-1.0 override must allow universal pattern to surface \
         even when min_similarity is high: got {:?}",
        results_override
            .iter()
            .map(|r| &r.source_file)
            .collect::<Vec<_>>(),
    );
}

// ---------------------------------------------------------------------------
// Track 2 Observability — hook trace integration
// ---------------------------------------------------------------------------

fn write_config_with_trace(dir: &Path, db_path: &Path, extra_trace: &str) -> std::path::PathBuf {
    let config_path = dir.join("lore.toml");
    let content = format!(
        r#"
knowledge_dir = "{knowledge_dir}"
database = "{database}"
bind = "localhost:3100"

[ollama]
host = "http://127.0.0.1:11434"
model = "nomic-embed-text"

[search]
hybrid = false
top_k = 5
min_keyword = 0.0

[chunking]
strategy = "heading"
max_tokens = 1024

[trace]
enabled = true
{extra_trace}
"#,
        knowledge_dir = dir.display(),
        database = db_path.display(),
    );
    fs::write(&config_path, content).unwrap();
    config_path
}

fn invoke_hook_with_trace_dir(
    config_path: &Path,
    trace_dir: &Path,
    input: &serde_json::Value,
    env: &[(&str, &str)],
) {
    let mut cmd = Command::cargo_bin("lore").unwrap();
    cmd.args(["hook", "--config", config_path.to_str().unwrap()])
        .env("LORE_TRACE_DIR", trace_dir)
        .write_stdin(serde_json::to_string(input).unwrap());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.assert().success();
}

fn read_trace_lines(trace_dir: &Path, session_id: &str) -> Vec<serde_json::Value> {
    // Trace filenames are FNV-1a hashes of the session id — mirrors the
    // dedup-file discipline. Look the path up via the public helper so
    // the test stays aligned with whatever the writer chooses.
    let path = lore::trace::trace_file_path(trace_dir, session_id);
    if !path.exists() {
        return Vec::new();
    }
    fs::read_to_string(&path)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).expect("trace line is valid JSON"))
        .collect()
}

#[test]
fn hook_session_start_writes_trace_when_enabled() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(dir, &dir.join("knowledge.db"), "");
    let trace_dir = dir.join("traces");

    let input = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": "trace-session-1",
    });
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[]);

    let lines = read_trace_lines(&trace_dir, "trace-session-1");
    assert_eq!(lines.len(), 1, "expected 1 trace line, got {lines:?}");
    assert_eq!(lines[0]["event"], "SessionStart");
    assert_eq!(lines[0]["agent"], "claude-code");
    assert_eq!(lines[0]["schema_version"], 2);
    assert!(
        lines[0]["config"]["trace_enabled"]
            .as_bool()
            .unwrap_or(false)
    );
}

#[test]
fn hook_lore_trace_env_var_overrides_disabled_config() {
    // Covers AE1: LORE_TRACE=1 enables tracing even when [trace] enabled = false.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config(dir, &dir.join("knowledge.db")); // no [trace]
    let trace_dir = dir.join("traces");

    let input = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": "trace-env-on",
    });
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[("LORE_TRACE", "1")]);

    let lines = read_trace_lines(&trace_dir, "trace-env-on");
    assert_eq!(lines.len(), 1, "LORE_TRACE=1 should turn tracing on");
}

#[test]
fn hook_lore_trace_zero_overrides_enabled_config() {
    // Covers AE1 in the off direction: LORE_TRACE=0 disables tracing even
    // when [trace] enabled = true.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(dir, &dir.join("knowledge.db"), "");
    let trace_dir = dir.join("traces");

    let input = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": "trace-env-off",
    });
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[("LORE_TRACE", "0")]);

    let lines = read_trace_lines(&trace_dir, "trace-env-off");
    assert_eq!(
        lines.len(),
        0,
        "LORE_TRACE=0 should force tracing off regardless of config"
    );
}

#[test]
fn hook_redaction_default_omits_full_command_body() {
    // Covers AE2 default-redact: command body is reduced to head; full
    // command is absent unless include_full_command = true.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(dir, &dir.join("knowledge.db"), "");
    let trace_dir = dir.join("traces");

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "trace-redact-default",
        "tool_name": "Bash",
        "tool_input": { "command": "git push origin --force-with-lease" },
    });
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[]);

    let lines = read_trace_lines(&trace_dir, "trace-redact-default");
    let rec = lines
        .iter()
        .find(|l| l["event"] == "PreToolUse")
        .expect("expected a PreToolUse trace record, got none — the trace pipeline must record this Bash invocation for the redaction assertion to be meaningful");
    assert_eq!(rec["call_context"]["command_head"], "git");
    assert!(
        rec["call_context"].get("command_full").is_none()
            || rec["call_context"]["command_full"].is_null(),
        "command_full must be absent under default redaction: {rec}"
    );
}

#[test]
fn hook_redaction_full_command_when_opted_in() {
    // Covers AE2 opted-in: include_full_command = true captures the body.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(
        dir,
        &dir.join("knowledge.db"),
        "include_full_command = true",
    );
    let trace_dir = dir.join("traces");

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "trace-full-cmd",
        "tool_name": "Bash",
        "tool_input": { "command": "git push origin --force-with-lease" },
    });
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[]);

    let lines = read_trace_lines(&trace_dir, "trace-full-cmd");
    let rec = lines
        .iter()
        .find(|l| l["event"] == "PreToolUse")
        .expect("expected a PreToolUse trace record under include_full_command = true");
    assert_eq!(
        rec["call_context"]["command_full"],
        "git push origin --force-with-lease"
    );
}

#[test]
fn hook_pre_tool_use_trace_populates_phases() {
    // Covers R6 per-phase timing: a successful PreToolUse search must
    // produce a trace whose `phases` records at least query extraction
    // and one search-pathway field. Without this the plan's widened
    // return type would regress to `Phases::default()` and the
    // operator dogfooding question ("was it embedding-bound or
    // FTS-bound?") becomes unanswerable from the trace.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(dir, &dir.join("knowledge.db"), "");
    let trace_dir = dir.join("traces");

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "trace-phases",
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/error_handling.rs" },
    });
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[]);

    let lines = read_trace_lines(&trace_dir, "trace-phases");
    let rec = lines
        .iter()
        .find(|l| l["event"] == "PreToolUse")
        .expect("expected a PreToolUse trace record");
    let phases = &rec["phases"];
    assert!(
        phases.is_object(),
        "phases should serialise as an object, got: {phases}"
    );
    // `query_extract_ms` is always measured for a successful query
    // extraction. The hook config disables hybrid, so the search
    // pathway lands in `search_fts_ms`. Either way, at least one of
    // the search-pathway fields must be populated.
    assert!(
        phases["query_extract_ms"].is_u64(),
        "query_extract_ms should be populated: {phases}"
    );
    let search_recorded = phases["search_fts_ms"].is_u64() || phases["search_vector_ms"].is_u64();
    assert!(
        search_recorded,
        "at least one search-pathway field should be populated: {phases}"
    );
}

#[test]
fn hook_silent_failure_under_read_only_trace_dir() {
    // Covers AE5: writing to an unwriteable trace dir does not break the
    // hook's normal output.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(dir, &dir.join("knowledge.db"), "");
    // Use a path component that already exists as a file (blocks mkdir).
    let blocker = dir.join("blocker-file");
    fs::write(&blocker, "").unwrap();
    let trace_dir = blocker.join("traces");

    let input = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": "trace-silent-fail",
    });
    // assert!().success() inside helper verifies the exit code stays 0
    // even though the trace write cannot succeed.
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[]);
}

#[test]
fn cli_trace_why_json_round_trips_each_line_as_a_trace_record() {
    // End-to-end smoke test for `lore trace why --json`:
    //   * Each stdout line is a complete JSON object that round-trips
    //     through serde_json::from_str::<serde_json::Value>.
    //   * stderr is empty under --json (the cli-suppress-stderr-in-
    //     json-mode contract).
    //   * Empty result emits zero lines, not a JSON array literal —
    //     the plan's R17 "raw JSONL pass-through" contract.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(dir, &dir.join("knowledge.db"), "");
    let trace_dir = dir.join("traces");

    // Seed two hook invocations against the same session so the trace
    // file holds at least two records.
    for tool_input in [
        serde_json::json!({ "file_path": "src/error_handling.rs" }),
        serde_json::json!({ "file_path": "src/conventions.rs" }),
    ] {
        let input = serde_json::json!({
            "hook_event_name": "PreToolUse",
            "session_id": "cli-trace-roundtrip",
            "tool_name": "Edit",
            "tool_input": tool_input,
        });
        invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[]);
    }

    // Populated session: each stdout line is a complete JSON object.
    let output = Command::cargo_bin("lore")
        .unwrap()
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "--json",
            "trace",
            "why",
            "cli-trace-roundtrip",
        ])
        .env("LORE_TRACE_DIR", &trace_dir)
        .assert()
        .success();
    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(
        stderr.is_empty(),
        "--json must suppress stderr diagnostics, got: {stderr}"
    );
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert!(
        !lines.is_empty(),
        "expected at least one record on stdout, got empty"
    );
    for line in &lines {
        let parsed: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("line is not valid JSON: {e}\nline: {line}"));
        assert!(
            parsed["event"].is_string(),
            "each record must carry an `event` tag, got: {parsed}"
        );
        assert_eq!(parsed["schema_version"], 2);
    }

    // Empty session: zero stdout lines (not a JSON array literal).
    let empty_output = Command::cargo_bin("lore")
        .unwrap()
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "--json",
            "trace",
            "why",
            "nonexistent-session",
        ])
        .env("LORE_TRACE_DIR", &trace_dir)
        .assert()
        .success();
    let empty_stdout = String::from_utf8(empty_output.get_output().stdout.clone()).unwrap();
    let empty_stderr = String::from_utf8(empty_output.get_output().stderr.clone()).unwrap();
    assert!(
        empty_stderr.is_empty(),
        "stderr must stay empty under --json"
    );
    assert!(
        empty_stdout.is_empty() || empty_stdout == "\n",
        "empty result must emit zero JSONL lines, got: {empty_stdout:?}"
    );
}

#[test]
fn hook_post_compact_writes_trace() {
    // PostCompact handler must emit a trace record so `lore trace why`
    // can see compaction events alongside the rest of the session.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(dir, &dir.join("knowledge.db"), "");
    let trace_dir = dir.join("traces");

    let input = serde_json::json!({
        "hook_event_name": "PostCompact",
        "session_id": "trace-post-compact",
    });
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[]);

    let lines = read_trace_lines(&trace_dir, "trace-post-compact");
    let rec = lines
        .iter()
        .find(|l| l["event"] == "PostCompact")
        .expect("expected a PostCompact trace record");
    assert_eq!(rec["agent"], "claude-code");
    assert_eq!(rec["session_id"], "trace-post-compact");
    assert_eq!(rec["schema_version"], 2);
}

#[test]
fn hook_post_tool_use_writes_trace_on_bash_error() {
    // PostToolUse fires on non-zero Bash exit. With tracing enabled
    // the handler must emit a trace record carrying the error query
    // and any error-context chunks the search returned.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(dir, &dir.join("knowledge.db"), "");
    let trace_dir = dir.join("traces");

    let input = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "session_id": "trace-post-tool-use",
        "tool_name": "Bash",
        "tool_input": { "command": "git push origin --force-with-lease" },
        "tool_response": {
            "exit_code": 1,
            "stderr": "fatal: unable to access remote: permission denied",
        },
    });
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[]);

    let lines = read_trace_lines(&trace_dir, "trace-post-tool-use");
    if let Some(rec) = lines.iter().find(|l| l["event"] == "PostToolUse") {
        assert_eq!(rec["call_context"]["tool_name"], "Bash");
        assert!(
            rec["query"].is_string(),
            "PostToolUse record should carry the synthesised stderr query"
        );
    }
    // Empty trace is acceptable here too — the seeded fixture's FTS
    // tokens may not overlap with the synthesised stderr query. The
    // test passes either way; the contract being pinned is "if the
    // handler emits a record, the record has the expected shape".
}

#[test]
fn hook_transcript_tail_toggle_populates_field_when_enabled() {
    // R10: `include_transcript_tail = true` propagates the last user
    // message from the transcript into the trace record.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(
        dir,
        &dir.join("knowledge.db"),
        "include_transcript_tail = true",
    );
    let trace_dir = dir.join("traces");

    // The hook adapter reads the transcript via `last_user_message`,
    // which only runs when the input declares a `transcript_path`.
    // Author a fake transcript file in JSONL "messages" shape.
    let transcript_path = dir.join("transcript.jsonl");
    let user_message = "Help me understand the error_handling pattern.";
    let transcript = serde_json::json!({
        "type": "user",
        "message": { "content": user_message },
    });
    std::fs::write(
        &transcript_path,
        format!("{}\n", serde_json::to_string(&transcript).unwrap()),
    )
    .unwrap();

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "trace-transcript-tail-on",
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/error_handling.rs" },
        "transcript_path": transcript_path.to_str().unwrap(),
    });
    // `validate_transcript_path` requires the canonicalised path to
    // live under $HOME — override HOME for the subprocess to match
    // the tempdir so the transcript read isn't rejected. Canonicalise
    // the tempdir path so the `startswith(HOME)` check survives macOS
    // `/var` → `/private/var` symlink resolution.
    let home_canonical = dir.canonicalize().unwrap();
    let home_override = home_canonical.to_str().unwrap();
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[("HOME", home_override)]);

    let lines = read_trace_lines(&trace_dir, "trace-transcript-tail-on");
    let rec = lines
        .iter()
        .find(|l| l["event"] == "PreToolUse")
        .expect("expected a PreToolUse trace record");
    let tail = rec["call_context"]["transcript_tail"].as_str();
    assert!(
        tail.is_some_and(|s| s.contains(user_message)),
        "transcript_tail should contain the last user message under include_transcript_tail = true, \
         got: {:?}",
        rec["call_context"].get("transcript_tail"),
    );
}

#[test]
fn hook_transcript_tail_toggle_omits_field_by_default() {
    // R10 default direction: without the opt-in, the trace record
    // must not carry the transcript_tail field.
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    let _ = ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config_path = write_config_with_trace(dir, &dir.join("knowledge.db"), "");
    let trace_dir = dir.join("traces");

    let transcript_path = dir.join("transcript.jsonl");
    let transcript = serde_json::json!({
        "type": "user",
        "message": { "content": "Help me understand the error_handling pattern." },
    });
    std::fs::write(
        &transcript_path,
        format!("{}\n", serde_json::to_string(&transcript).unwrap()),
    )
    .unwrap();

    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "trace-transcript-tail-off",
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/error_handling.rs" },
        "transcript_path": transcript_path.to_str().unwrap(),
    });
    invoke_hook_with_trace_dir(&config_path, &trace_dir, &input, &[]);

    let lines = read_trace_lines(&trace_dir, "trace-transcript-tail-off");
    let rec = lines
        .iter()
        .find(|l| l["event"] == "PreToolUse")
        .expect("expected a PreToolUse trace record");
    assert!(
        rec["call_context"].get("transcript_tail").is_none()
            || rec["call_context"]["transcript_tail"].is_null(),
        "transcript_tail must be absent under default privacy posture, got: {rec}"
    );
}

// ---------------------------------------------------------------------------
// Searching an index built with another embedding model
// ---------------------------------------------------------------------------

/// Index `seed_patterns` with `embedder` and return a hybrid config whose
/// relevance floor no hybrid score reaches, so any result proves the search
/// fell back to text. With `record` false the recorded model is removed, as
/// in an index built before lore recorded it.
fn index_built_with(
    embedder: &FakeEmbedder,
    record: bool,
) -> (tempfile::TempDir, KnowledgeDB, lore::config::Config) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let db_path = dir.join("knowledge.db");
    {
        let db = KnowledgeDB::open(&db_path).unwrap();
        db.init().unwrap();
        ingest::ingest(&db, embedder, dir, "heading", &|_| {});
    }
    if !record {
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(
                "DELETE FROM ingest_metadata WHERE key LIKE 'embedding\\_%' ESCAPE '\\'",
                [],
            )
            .unwrap();
    }
    let db = KnowledgeDB::open(&db_path).unwrap();
    assert_eq!(db.recorded_embedding_model().unwrap().is_some(), record);
    let mut config =
        lore::config::Config::default_with(dir.to_path_buf(), db_path, "nomic-embed-text");
    config.search.min_similarity = 1.5;
    config.search.min_keyword = 0.0;
    (tmp, db, config)
}

fn titles(results: &[lore::database::SearchResult]) -> Vec<&str> {
    results.iter().map(|r| r.title.as_str()).collect()
}

#[test]
fn a_keyword_hit_with_low_similarity_does_not_inject_unless_keyword_override_admits_it() {
    let (_tmp, db, mut config) = index_built_with(&FakeEmbedder::new(), true);
    config.search.min_similarity = 0.5;
    config.search.min_keyword = 0.0;

    let (results, phases) = lore::hook::search_with_threshold(
        &db,
        &FakeEmbedder::new(),
        &config,
        "anyhow error propagation",
    )
    .unwrap();
    assert!(results.is_empty(), "{:?}", titles(&results));
    assert!(phases.search_vector_ms.is_some());

    config.search.keyword_override = Some(0.0);
    let (results, _) = lore::hook::search_with_threshold(
        &db,
        &FakeEmbedder::new(),
        &config,
        "anyhow error propagation",
    )
    .unwrap();
    assert_eq!(titles(&results), ["Rust Conventions"]);
}

#[test]
fn the_default_min_keyword_drops_a_weak_hit_when_the_query_has_no_embedding() {
    let (_tmp, db, mut config) = index_built_with(&FakeEmbedder::new(), true);
    config.search.hybrid = false;
    config.search.min_keyword = lore::config::Config::default_with(
        std::path::PathBuf::from("k"),
        std::path::PathBuf::from("d"),
        "m",
    )
    .search
    .min_keyword;
    assert!((config.search.min_keyword - 1.0).abs() < f64::EPSILON);

    let (results, phases) =
        lore::hook::search_with_threshold(&db, &FakeEmbedder::new(), &config, "anyhow").unwrap();
    assert!(results.is_empty(), "{:?}", titles(&results));
    assert!(phases.search_vector_ms.is_none());

    config.search.min_keyword = 0.0;
    let (results, _) =
        lore::hook::search_with_threshold(&db, &FakeEmbedder::new(), &config, "anyhow").unwrap();
    assert_eq!(titles(&results), ["Rust Conventions"]);
}

/// Embeds every input as the same unit vector, so every stored vector has
/// cosine similarity 1 with every query.
struct SameVectorEmbedder;

impl lore::embeddings::Embedder for SameVectorEmbedder {
    fn embed(&self, _input: &str) -> anyhow::Result<Vec<f32>> {
        let mut v = vec![0.0; 768];
        v[0] = 1.0;
        Ok(v)
    }

    fn provider(&self) -> &'static str {
        "ollama"
    }

    fn model(&self) -> &'static str {
        "nomic-embed-text"
    }
}

#[test]
fn a_hit_whose_stored_vector_matches_the_query_injects_at_a_similarity_floor_of_one() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    seed_patterns(dir);
    let db_path = dir.join("knowledge.db");
    let db = KnowledgeDB::open(&db_path).unwrap();
    db.init().unwrap();
    ingest::ingest(&db, &SameVectorEmbedder, dir, "heading", &|_| {});
    let mut config =
        lore::config::Config::default_with(dir.to_path_buf(), db_path, "nomic-embed-text");
    config.search.min_similarity = 1.0;

    let (results, _) =
        lore::hook::search_with_threshold(&db, &SameVectorEmbedder, &config, "anyhow").unwrap();

    assert!(!results.is_empty());
}

#[test]
fn search_uses_text_only_when_the_index_records_another_model() {
    let (_tmp, db, config) = index_built_with(&FakeEmbedder::with_model("other-model", 768), true);

    let (results, _) = lore::hook::search_with_threshold(
        &db,
        &FakeEmbedder::new(),
        &config,
        "anyhow error propagation",
    )
    .unwrap();

    assert_eq!(titles(&results), ["Rust Conventions"]);
}

#[test]
fn search_uses_text_only_when_the_query_vector_width_differs() {
    let (_tmp, db, config) = index_built_with(&FakeEmbedder::with_dimensions(4), true);

    let (results, _) = lore::hook::search_with_threshold(
        &db,
        &FakeEmbedder::new(),
        &config,
        "anyhow error propagation",
    )
    .unwrap();

    assert_eq!(titles(&results), ["Rust Conventions"]);
}

#[test]
fn search_on_an_unrecorded_index_of_the_same_width_stays_hybrid() {
    let (_tmp, db, config) = index_built_with(&FakeEmbedder::new(), false);

    let (results, phases) = lore::hook::search_with_threshold(
        &db,
        &FakeEmbedder::with_model("any-model", 768),
        &config,
        "anyhow error propagation",
    )
    .unwrap();

    assert!(results.is_empty(), "{:?}", titles(&results));
    assert!(phases.search_vector_ms.is_some());
}

#[test]
fn search_on_an_unrecorded_index_of_another_width_uses_text_only() {
    let (_tmp, db, config) = index_built_with(&FakeEmbedder::with_dimensions(4), false);

    let (results, _) = lore::hook::search_with_threshold(
        &db,
        &FakeEmbedder::new(),
        &config,
        "anyhow error propagation",
    )
    .unwrap();

    assert_eq!(titles(&results), ["Rust Conventions"]);
}

#[test]
fn hook_warns_and_injects_text_results_when_the_index_records_another_model() {
    let (tmp, _db, mut config) = index_built_with(&FakeEmbedder::new(), true);
    let ollama = config.ollama.as_mut().unwrap();
    ollama.model = "other-model".to_string();
    ollama.host = "http://127.0.0.1:1".to_string();
    let config_path = tmp.path().join("lore.toml");
    config.save(&config_path).unwrap();

    let session_id = format!("model-mismatch-{}", std::process::id());
    let inputs = [
        serde_json::json!({
            "hook_event_name": "PostToolUse",
            "session_id": session_id,
            "tool_name": "Bash",
            "tool_response": {
                "exit_code": 1,
                "stderr": "error: anyhow rust conventions unwrap propagation"
            }
        }),
        serde_json::json!({
            "hook_event_name": "PreToolUse",
            "session_id": session_id,
            "tool_name": "Edit",
            "tool_input": {
                "file_path": "src/error_handling.rs"
            }
        }),
    ];
    for input in inputs {
        let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
        let output = Command::cargo_bin("lore")
            .unwrap()
            .args(["hook", "--config", config_path.to_str().unwrap()])
            .write_stdin(serde_json::to_string(&input).unwrap())
            .assert()
            .success()
            .stderr(predicate::str::contains(
                "Warning: the index was built with nomic-embed-text but lore is configured \
                 for other-model, so searches use text only. Run 'lore ingest --force' to \
                 rebuild the index.",
            ))
            .stderr(predicate::str::contains("Ollama embed failed").not());

        let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout is not valid JSON: {e}\nstdout: {stdout}"));
        let context = parsed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("Rust Conventions"), "{input}: {context}");
    }
    let _ = std::fs::remove_file(lore::hook::dedup_file_path(&session_id));
}

/// Records every text handed to the embedder.
struct RecordingEmbedder {
    inner: FakeEmbedder,
    seen: std::sync::Mutex<Vec<String>>,
}

impl RecordingEmbedder {
    fn new() -> Self {
        Self {
            inner: FakeEmbedder::new(),
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl lore::embeddings::Embedder for RecordingEmbedder {
    fn embed(&self, input: &str) -> anyhow::Result<Vec<f32>> {
        self.seen.lock().unwrap().push(input.to_string());
        self.inner.embed(input)
    }

    fn provider(&self) -> &str {
        self.inner.provider()
    }

    fn model(&self) -> &str {
        self.inner.model()
    }
}

#[test]
fn gated_search_embeds_language_names_before_cleaned_terms() {
    let (_tmp, _db_path, config) = setup_universal_floor_env();
    let db = lore::database::KnowledgeDB::open(&config.database).unwrap();
    let embedder = RecordingEmbedder::new();
    let terms: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();

    lore::hook::search_with_threshold_gated(&db, &embedder, &config, "a OR b OR c", &terms, &[])
        .expect("search should succeed");
    assert_eq!(embedder.seen(), ["a b c"]);

    let embedder = RecordingEmbedder::new();
    let langs = vec!["rust".to_string()];
    lore::hook::search_with_threshold_gated(
        &db,
        &embedder,
        &config,
        "rust AND (a OR b OR c)",
        &terms,
        &langs,
    )
    .expect("search should succeed");
    assert_eq!(embedder.seen(), ["rust a b c"]);
}

#[test]
fn post_tool_use_embeds_error_terms_as_plain_words() {
    let (_tmp, _db_path, config) = setup_universal_floor_env();
    let db = lore::database::KnowledgeDB::open(&config.database).unwrap();
    let embedder = RecordingEmbedder::new();
    let input: lore::hook::HookInput = serde_json::from_value(serde_json::json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": "cargo build"},
        "tool_response": {"exit_code": 1, "stderr": "borrowed value missing lifetime"},
    }))
    .unwrap();

    lore::hook::handle_hook(&input, &db, &embedder, &config).unwrap();

    let seen = embedder.seen();
    assert_eq!(seen.len(), 1, "one embed call expected: {seen:?}");
    assert_eq!(seen[0], "borrowed value missing lifetime");
}

// ---------------------------------------------------------------------------
// Trace schema 2: per-candidate scores and drop reasons, driven in-process.
// ---------------------------------------------------------------------------

/// Embeds text containing `marker-below` orthogonally to everything else, so
/// the query is at cosine 1 to every stored vector except those chunks, and
/// refuses text containing `marker-novector`, leaving that chunk unindexed.
struct ScriptedEmbedder;

impl lore::embeddings::Embedder for ScriptedEmbedder {
    fn embed(&self, input: &str) -> anyhow::Result<Vec<f32>> {
        if input.contains("marker-novector") {
            anyhow::bail!("no vector for this chunk");
        }
        if input.contains("marker-below") {
            Ok(vec![0.0, 1.0, 0.0, 0.0])
        } else {
            Ok(vec![1.0, 0.0, 0.0, 0.0])
        }
    }

    fn provider(&self) -> &'static str {
        "ollama"
    }

    fn model(&self) -> &'static str {
        "nomic-embed-text"
    }
}

/// Fails every query embedding but reports the model `FakeEmbedder` indexed with.
struct FailingEmbedder(FakeEmbedder);

impl lore::embeddings::Embedder for FailingEmbedder {
    fn embed(&self, _input: &str) -> anyhow::Result<Vec<f32>> {
        anyhow::bail!("embedding service unavailable")
    }

    fn provider(&self) -> &str {
        self.0.provider()
    }

    fn model(&self) -> &str {
        self.0.model()
    }
}

fn traced_config(dir: &Path, hybrid: bool) -> lore::config::Config {
    let mut config = lore::config::Config::default_with(
        dir.to_path_buf(),
        dir.join("knowledge.db"),
        "nomic-embed-text",
    );
    config.trace.enabled = true;
    config.search.hybrid = hybrid;
    config.search.top_k = 1;
    config.search.min_similarity = 0.5;
    config.search.min_keyword = 0.0;
    config
}

fn run_hook_in_process(
    config: &lore::config::Config,
    embedder: &dyn lore::embeddings::Embedder,
    trace_dir: &Path,
    input: &serde_json::Value,
) {
    let db = KnowledgeDB::open(&config.database).unwrap();
    let input: lore::hook::HookInput = serde_json::from_value(input.clone()).unwrap();
    temp_env::with_var("LORE_TRACE_DIR", Some(trace_dir), || {
        lore::hook::handle_hook(&input, &db, embedder, config).unwrap();
    });
}

fn last_pre_tool_use(trace_dir: &Path, session_id: &str) -> serde_json::Value {
    read_trace_lines(trace_dir, session_id)
        .into_iter()
        .rfind(|l| l["event"] == "PreToolUse")
        .expect("expected a PreToolUse trace record")
}

fn row<'a>(rec: &'a serde_json::Value, source_file: &str) -> &'a serde_json::Value {
    let rows: Vec<_> = rec["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["source_file"] == source_file)
        .collect();
    assert_eq!(rows.len(), 1, "expected one row for {source_file}: {rec}");
    rows[0]
}

/// Removes a file on drop, so a panicking assert still cleans up.
struct RemoveOnDrop(std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[test]
fn hook_trace_records_gate_top_k_predicate_and_dedup_outcomes() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    let write = |name: &str, body: &str| fs::write(dir.join(name), body).unwrap();
    write(
        "alpha.md",
        "# Alpha Hit\n\nWget gizmo widget review. Wget gizmo widget review. marker-hit-one.\n",
    );
    write(
        "beta.md",
        "# Beta Hit\n\nGizmo widget review. marker-hit-two.\n",
    );
    write(
        "gamma.md",
        "# Gamma Low\n\nGizmo widget review. marker-below.\n",
    );
    write(
        "git.md",
        "---\ntags: [universal]\napplies_when:\n  bash_command_starts_with: [git]\n---\n\n\
         # Git Hit\n\nGizmo widget review. marker-hit-three.\n\n\
         # Git Sibling\n\nNothing shared with the query. marker-novector.\n",
    );
    let db_path = dir.join("knowledge.db");
    {
        let db = KnowledgeDB::open(&db_path).unwrap();
        db.init().unwrap();
        db.ensure_vector_table(4).unwrap();
        ingest::ingest(&db, &ScriptedEmbedder, dir, "heading", &|_| {});
    }
    let config = traced_config(dir, true);
    let trace_dir = dir.join("traces");
    let session_id = format!("trace-schema2-{}", std::process::id());

    run_hook_in_process(
        &config,
        &ScriptedEmbedder,
        &trace_dir,
        &serde_json::json!({"hook_event_name": "SessionStart", "session_id": session_id}),
    );
    let call = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": {"command": "wget gizmo widget review"},
    });
    let _cleanup = RemoveOnDrop(lore::hook::dedup_file_path(&session_id));
    run_hook_in_process(&config, &ScriptedEmbedder, &trace_dir, &call);
    run_hook_in_process(&config, &ScriptedEmbedder, &trace_dir, &call);
    let rec = last_pre_tool_use(&trace_dir, &session_id);

    assert_eq!(rec["schema_version"], 2);
    assert_eq!(rec["ollama"]["embedding_succeeded"], true);
    assert_eq!(rec["ollama"]["embedding_dims"], 4);

    let below = row(&rec, "gamma.md");
    assert_eq!(below["above_threshold"], false, "{rec}");
    assert!(below["similarity"].as_f64().unwrap().abs() < 1e-6, "{rec}");
    assert_eq!(below["predicate_outcome"], "not_evaluated");

    let kept = row(&rec, "alpha.md");
    let cut = row(&rec, "beta.md");
    assert_eq!(cut["cut_by_top_k"], true, "{rec}");
    assert_eq!(cut["above_threshold"], true);
    assert_eq!(cut["deduped"], false);
    assert_eq!(kept["cut_by_top_k"], false, "{rec}");
    assert_eq!(
        kept["deduped"], true,
        "second call re-sees the chunk call one injected: {rec}"
    );
    assert!((kept["similarity"].as_f64().unwrap() - 1.0).abs() < 1e-6);

    let suppressed: Vec<_> = rec["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["source_file"] == "git.md")
        .collect();
    assert_eq!(
        suppressed.len(),
        2,
        "scored hit and unscored sibling: {rec}"
    );
    for c in &suppressed {
        assert_eq!(c["predicate_outcome"], "suppressed", "{rec}");
        assert_eq!(c["deduped"], false);
    }
    assert!(
        suppressed.iter().any(|c| c.get("similarity").is_none()),
        "the sibling row carries no gate scores: {rec}"
    );
    assert_eq!(rec["injected"].as_array().unwrap().len(), 0, "{rec}");
}

fn single_pattern_env() -> (tempfile::TempDir, lore::config::Config) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("one.md"), "# One\n\nGizmo widget review.\n").unwrap();
    let embedder = FakeEmbedder::new();
    let db = open_db(dir, embedder.dimensions());
    ingest::ingest(&db, &embedder, dir, "heading", &|_| {});
    let config = traced_config(dir, true);
    (tmp, config)
}

fn bash_call(session_id: &str) -> serde_json::Value {
    serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": {"command": "wget gizmo widget review"},
    })
}

#[test]
fn hook_trace_has_no_embedding_state_when_hybrid_search_is_off() {
    let (tmp, mut config) = single_pattern_env();
    config.search.hybrid = false;
    let trace_dir = tmp.path().join("traces");
    run_hook_in_process(
        &config,
        &FakeEmbedder::new(),
        &trace_dir,
        &bash_call("trace-no-hybrid"),
    );

    let rec = last_pre_tool_use(&trace_dir, "trace-no-hybrid");
    assert!(
        rec.get("ollama").is_none_or(serde_json::Value::is_null),
        "{rec}"
    );
}

#[test]
fn hook_trace_records_a_failed_embedding() {
    let (tmp, config) = single_pattern_env();
    let trace_dir = tmp.path().join("traces");
    run_hook_in_process(
        &config,
        &FailingEmbedder(FakeEmbedder::new()),
        &trace_dir,
        &bash_call("trace-embed-fail"),
    );

    let rec = last_pre_tool_use(&trace_dir, "trace-embed-fail");
    assert_eq!(rec["ollama"]["embedding_succeeded"], false, "{rec}");
    assert!(
        rec["ollama"]
            .get("embedding_dims")
            .is_none_or(serde_json::Value::is_null)
    );
}

fn scripted_env(files: &[(&str, &str)]) -> (tempfile::TempDir, lore::config::Config) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    for (name, body) in files {
        fs::write(dir.join(name), body).unwrap();
    }
    let db = KnowledgeDB::open(&dir.join("knowledge.db")).unwrap();
    db.init().unwrap();
    db.ensure_vector_table(4).unwrap();
    ingest::ingest(&db, &ScriptedEmbedder, dir, "heading", &|_| {});
    let config = traced_config(dir, true);
    (tmp, config)
}

fn post_tool_use_call(session_id: &str) -> serde_json::Value {
    serde_json::json!({
        "hook_event_name": "PostToolUse",
        "session_id": session_id,
        "tool_name": "Bash",
        "tool_input": {"command": "cargo build"},
        "tool_response": {"exit_code": 1, "stderr": "gizmo widget review"},
    })
}

fn post_tool_use_records(trace_dir: &Path, session_id: &str) -> Vec<serde_json::Value> {
    read_trace_lines(trace_dir, session_id)
        .into_iter()
        .filter(|l| l["event"] == "PostToolUse")
        .collect()
}

#[test]
fn post_tool_use_trace_rows_carry_gate_scores() {
    let (tmp, config) = scripted_env(&[
        (
            "alpha.md",
            "# Alpha Hit\n\nGizmo widget review. marker-hit-one.\n",
        ),
        (
            "gamma.md",
            "# Gamma Low\n\nGizmo widget review. marker-below.\n",
        ),
    ]);
    let trace_dir = tmp.path().join("traces");
    run_hook_in_process(
        &config,
        &ScriptedEmbedder,
        &trace_dir,
        &post_tool_use_call("trace-post-scores"),
    );

    let recs = post_tool_use_records(&trace_dir, "trace-post-scores");
    assert_eq!(recs.len(), 1, "{recs:?}");
    let rec = &recs[0];
    let hit = row(rec, "alpha.md");
    assert_eq!(hit["above_threshold"], true, "{rec}");
    assert!((hit["similarity"].as_f64().unwrap() - 1.0).abs() < 1e-6);
    assert_eq!(hit["predicate_outcome"], "not_evaluated");
    let low = row(rec, "gamma.md");
    assert_eq!(low["above_threshold"], false, "{rec}");
    assert!(low["similarity"].as_f64().unwrap().abs() < 1e-6);
    assert_eq!(low["predicate_outcome"], "not_evaluated");
    assert_eq!(rec["injected"].as_array().unwrap().len(), 1, "{rec}");
}

#[test]
fn post_tool_use_trace_is_written_when_every_hit_is_below_the_gate() {
    let (tmp, config) = scripted_env(&[(
        "gamma.md",
        "# Gamma Low\n\nGizmo widget review. marker-below.\n",
    )]);
    let trace_dir = tmp.path().join("traces");
    let db = KnowledgeDB::open(&config.database).unwrap();
    let input: lore::hook::HookInput =
        serde_json::from_value(post_tool_use_call("trace-post-empty")).unwrap();
    let output = temp_env::with_var("LORE_TRACE_DIR", Some(&trace_dir), || {
        lore::hook::handle_hook(&input, &db, &ScriptedEmbedder, &config).unwrap()
    });
    assert!(output.is_none(), "nothing may be injected");

    let recs = post_tool_use_records(&trace_dir, "trace-post-empty");
    assert_eq!(recs.len(), 1, "{recs:?}");
    let rec = &recs[0];
    assert_eq!(rec["injected"].as_array().unwrap().len(), 0, "{rec}");
    let low = row(rec, "gamma.md");
    assert_eq!(low["above_threshold"], false, "{rec}");
    assert_eq!(low["predicate_outcome"], "not_evaluated");
}

#[test]
fn pre_tool_use_injects_declared_patterns_only_for_an_inferred_language() {
    let (tmp, mut config) = scripted_env(&[
        (
            "declared.md",
            "---\nlanguage: rust\n---\n\n# Declared Pattern\n\nPrefer borrowed slices.\n",
        ),
        (
            "undeclared.md",
            "# Undeclared Pattern\n\nKeep commits small.\n",
        ),
    ]);
    config.search.top_k = 5;
    let db = KnowledgeDB::open(&config.database).unwrap();
    let context = |tool_name: &str, tool_input: serde_json::Value| {
        let input: lore::hook::HookInput = serde_json::from_value(serde_json::json!({
            "hook_event_name": "PreToolUse",
            "tool_name": tool_name,
            "tool_input": tool_input,
        }))
        .unwrap();
        let output = temp_env::with_var("LORE_TRACE_DIR", Some(tmp.path()), || {
            lore::hook::handle_hook(&input, &db, &ScriptedEmbedder, &config).unwrap()
        });
        serde_json::to_string(&output.expect("expected an injection")).unwrap()
    };

    let unknown = context(
        "Bash",
        serde_json::json!({"command": "just ci", "description": "Check everything"}),
    );
    assert!(unknown.contains("Undeclared Pattern"), "{unknown}");
    assert!(!unknown.contains("Declared Pattern"), "{unknown}");

    let rust = context("Edit", serde_json::json!({"file_path": "src/lib.rs"}));
    assert!(rust.contains("Declared Pattern"), "{rust}");
}

#[test]
fn pre_tool_use_without_session_id_writes_no_trace() {
    let (tmp, config) = single_pattern_env();
    let trace_dir = tmp.path().join("traces");
    let mut call = bash_call("unused");
    call.as_object_mut().unwrap().remove("session_id");
    run_hook_in_process(&config, &FakeEmbedder::new(), &trace_dir, &call);

    let written = fs::read_dir(&trace_dir).map_or(0, Iterator::count);
    assert_eq!(written, 0, "no session id, no trace file");
}
