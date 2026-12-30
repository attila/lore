use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Stage a file and commit with a generated message.
pub fn add_and_commit(repo_dir: &Path, file_path: &Path, message: &str) -> anyhow::Result<()> {
    let file_rel = file_path
        .strip_prefix(repo_dir)
        .unwrap_or(file_path)
        .to_string_lossy();

    let git = |args: &[&str]| -> anyhow::Result<()> {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo_dir)
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("git {} failed: {}", args.join(" "), stderr.trim());
        }
        Ok(())
    };

    git(&["add", &file_rel])?;
    git(&["commit", "-m", message])?;

    Ok(())
}

/// Check whether the given directory is inside a git repository.
pub fn is_git_repo(dir: &Path) -> bool {
    Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .current_dir(dir)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Return `true` iff `HEAD` is a symbolic ref to a branch that does not yet
/// have any commits (the unborn-branch state after `git init` with no commits).
///
/// Distinguishes the unborn-branch state from other `head_commit` failure modes:
/// detached HEAD (symbolic-ref fails), corrupted refs (symbolic-ref fails), and
/// missing git binary (both commands fail). Returns `false` in all of those
/// cases so callers route them through existing failure-mode wording rather
/// than the no-HEAD-specific path.
pub(crate) fn is_unborn_head(dir: &Path) -> bool {
    // `git symbolic-ref --quiet HEAD` exits 0 with stdout=target ref name
    // (e.g. `refs/heads/main`) when HEAD is symbolic, and non-zero on detached
    // HEAD or missing/corrupted HEAD.
    let Ok(output) = Command::new("git")
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .current_dir(dir)
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let target = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if target.is_empty() {
        return false;
    }

    // `git rev-parse --verify <ref>` exits non-zero when the target ref does
    // not yet resolve to an object — exactly the unborn-branch case.
    Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", &target])
        .current_dir(dir)
        .output()
        .is_ok_and(|o| !o.status.success())
}

/// Guard that removes a file on drop, ensuring cleanup on all code paths.
struct TempFileGuard<'a>(&'a Path);

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

/// Run a git command and return its trimmed stdout on success.
fn git_output(repo_dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_dir)
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run a git command, piping `input` to stdin, and return trimmed stdout.
fn git_stdin(repo_dir: &Path, args: &[&str], input: &[u8]) -> anyhow::Result<String> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(repo_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Some(ref mut stdin) = child.stdin {
        stdin.write_all(input)?;
    }
    // Drop stdin so the child sees EOF.
    drop(child.stdin.take());

    let output = child.wait_with_output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Generate a unique branch name by appending a numeric suffix when needed.
///
/// Tries `<prefix><slug>`, then `<prefix><slug>-2`, `-3`, etc. up to 100.
fn generate_branch_name(repo_dir: &Path, prefix: &str, slug: &str) -> anyhow::Result<String> {
    let base = format!("{prefix}{slug}");
    let ref_path = format!("refs/heads/{base}");

    let exists = Command::new("git")
        .args(["show-ref", "--verify", "--quiet", &ref_path])
        .current_dir(repo_dir)
        .output()?
        .status
        .success();

    if !exists {
        return Ok(base);
    }

    for n in 2..=100 {
        let candidate = format!("{base}-{n}");
        let candidate_ref = format!("refs/heads/{candidate}");
        let exists = Command::new("git")
            .args(["show-ref", "--verify", "--quiet", &candidate_ref])
            .current_dir(repo_dir)
            .output()?
            .status
            .success();
        if !exists {
            return Ok(candidate);
        }
    }

    anyhow::bail!("could not find an available branch name for {base} after 100 attempts");
}

/// Create a commit on a new branch forked from HEAD without touching
/// the working tree, index, or HEAD.
///
/// Returns the branch name that was created.
pub fn commit_to_new_branch(
    repo_dir: &Path,
    prefix: &str,
    slug: &str,
    file_path: &str,
    content: &str,
    message: &str,
) -> anyhow::Result<String> {
    // a. Generate unique branch name.
    let branch_name = generate_branch_name(repo_dir, prefix, slug)?;

    // b. Create blob from content.
    let blob_sha = git_stdin(
        repo_dir,
        &["hash-object", "-w", "--stdin"],
        content.as_bytes(),
    )?;

    // c. Resolve HEAD commit.
    let parent_sha = git_output(repo_dir, &["rev-parse", "HEAD"])?;

    // d. Build tree using a temporary index unique to this process.
    let tmp_index = repo_dir.join(format!(
        ".git/lore-tmp-index-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let tmp_index_str = tmp_index.to_string_lossy().to_string();

    // Guard ensures the temp index is cleaned up even on early return.
    let tree_sha = {
        let _guard = TempFileGuard(&tmp_index);

        let read_tree = Command::new("git")
            .args(["read-tree", "HEAD^{tree}"])
            .env("GIT_INDEX_FILE", &tmp_index_str)
            .current_dir(repo_dir)
            .output()?;
        if !read_tree.status.success() {
            let stderr = String::from_utf8_lossy(&read_tree.stderr);
            anyhow::bail!("git read-tree failed: {}", stderr.trim());
        }

        let cacheinfo = format!("100644,{blob_sha},{file_path}");
        let update_index = Command::new("git")
            .args(["update-index", "--add", "--cacheinfo", &cacheinfo])
            .env("GIT_INDEX_FILE", &tmp_index_str)
            .current_dir(repo_dir)
            .output()?;
        if !update_index.status.success() {
            let stderr = String::from_utf8_lossy(&update_index.stderr);
            anyhow::bail!("git update-index failed: {}", stderr.trim());
        }

        let write_tree = Command::new("git")
            .args(["write-tree"])
            .env("GIT_INDEX_FILE", &tmp_index_str)
            .current_dir(repo_dir)
            .output()?;
        if !write_tree.status.success() {
            let stderr = String::from_utf8_lossy(&write_tree.stderr);
            anyhow::bail!("git write-tree failed: {}", stderr.trim());
        }
        String::from_utf8_lossy(&write_tree.stdout)
            .trim()
            .to_string()
    }; // _guard drops here, removing the temp index file

    // e. Create the commit object.
    let commit_sha = git_output(
        repo_dir,
        &["commit-tree", &tree_sha, "-p", &parent_sha, "-m", message],
    )?;

    // f. Create the branch ref.
    let ref_name = format!("refs/heads/{branch_name}");
    git_output(repo_dir, &["update-ref", &ref_name, &commit_sha])?;

    Ok(branch_name)
}

/// Push a branch to the `origin` remote.
pub fn push_branch(repo_dir: &Path, branch: &str) -> anyhow::Result<()> {
    let output = Command::new("git")
        .args(["push", "origin", branch])
        .current_dir(repo_dir)
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git push origin {} failed: {}", branch, stderr.trim());
    }

    Ok(())
}

/// Check whether a path has a markdown extension (`.md` or `.markdown`).
fn is_markdown_path(path: &str) -> bool {
    let ext = Path::new(path).extension().and_then(|e| e.to_str());
    matches!(ext, Some("md" | "markdown"))
}

/// A file-level change detected by `git diff --name-status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChange {
    Added(String),
    Modified(String),
    Deleted(String),
    Renamed { from: String, to: String },
}

/// Return the full SHA of HEAD.
pub fn head_commit(repo_dir: &Path) -> anyhow::Result<String> {
    git_output(repo_dir, &["rev-parse", "HEAD"])
}

/// Abbreviate a SHA to git's default short form (respects `core.abbrev`).
///
/// Falls back to the first 7 characters if the git command fails.
pub fn short_sha(repo_dir: &Path, sha: &str) -> String {
    git_output(repo_dir, &["rev-parse", "--short", sha])
        .unwrap_or_else(|_| sha[..sha.len().min(7)].to_string())
}

/// Check whether a commit object exists in the repository.
pub fn commit_exists(repo_dir: &Path, sha: &str) -> bool {
    Command::new("git")
        .args(["cat-file", "-t", sha])
        .current_dir(repo_dir)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Run `git diff --name-status` between `from_commit` and HEAD, returning
/// only changes to markdown files (`.md` / `.markdown`).
pub fn diff_name_status(repo_dir: &Path, from_commit: &str) -> anyhow::Result<Vec<FileChange>> {
    let raw = git_output(
        repo_dir,
        &["diff", "--name-status", &format!("{from_commit}..HEAD")],
    )?;

    if raw.is_empty() {
        return Ok(Vec::new());
    }

    let mut changes = Vec::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.is_empty() {
            continue;
        }

        let status = parts[0];
        let change = if status == "A" && parts.len() >= 2 {
            Some(FileChange::Added(parts[1].to_string()))
        } else if status == "M" && parts.len() >= 2 {
            Some(FileChange::Modified(parts[1].to_string()))
        } else if status == "D" && parts.len() >= 2 {
            Some(FileChange::Deleted(parts[1].to_string()))
        } else if status.starts_with('R') && parts.len() >= 3 {
            Some(FileChange::Renamed {
                from: parts[1].to_string(),
                to: parts[2].to_string(),
            })
        } else {
            None // Ignore unknown status codes (C, T, U, X, etc.)
        };

        if let Some(c) = change {
            // Filter to markdown files only. For renames, check both sides:
            // .md → .md = Renamed, .md → .txt = Deleted, .txt → .md = Added.
            match &c {
                FileChange::Renamed { from, to } => {
                    let from_md = is_markdown_path(from);
                    let to_md = is_markdown_path(to);
                    if from_md && to_md {
                        changes.push(c);
                    } else if from_md {
                        changes.push(FileChange::Deleted(from.clone()));
                    } else if to_md {
                        changes.push(FileChange::Added(to.clone()));
                    }
                }
                FileChange::Added(p) | FileChange::Modified(p) | FileChange::Deleted(p) => {
                    if is_markdown_path(p) {
                        changes.push(c);
                    }
                }
            }
        }
    }

    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// Initialise a git repo in `dir` with a test user identity.
    fn git_init(dir: &Path) {
        Command::new("git")
            .args(["init"])
            .current_dir(dir)
            .output()
            .expect("git init failed");
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(dir)
            .output()
            .expect("git config user.email failed");
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(dir)
            .output()
            .expect("git config user.name failed");
        // Disable GPG signing for test repos so commits don't require a key.
        Command::new("git")
            .args(["config", "commit.gpgsign", "false"])
            .current_dir(dir)
            .output()
            .expect("git config commit.gpgsign failed");
    }

    /// Initialise a repo with a bare remote named `origin`.
    ///
    /// Creates an initial commit so HEAD exists, and pushes to the bare remote.
    /// Returns the `TempDir` holding the bare repo (must be kept alive).
    fn git_init_with_remote(dir: &Path) -> tempfile::TempDir {
        git_init(dir);

        // Create a bare repo as remote.
        let bare_tmp = tempdir().unwrap();
        Command::new("git")
            .args(["init", "--bare"])
            .current_dir(bare_tmp.path())
            .output()
            .expect("git init --bare failed");

        // Add it as origin.
        let bare_path = bare_tmp.path().to_string_lossy().to_string();
        Command::new("git")
            .args(["remote", "add", "origin", &bare_path])
            .current_dir(dir)
            .output()
            .expect("git remote add failed");

        // Create an initial commit so HEAD exists.
        let init_file = dir.join("README");
        fs::write(&init_file, "init").unwrap();
        Command::new("git")
            .args(["add", "README"])
            .current_dir(dir)
            .output()
            .expect("git add failed");
        Command::new("git")
            .args(["commit", "-m", "initial commit"])
            .current_dir(dir)
            .output()
            .expect("git commit failed");

        // Push to bare remote so it has the initial state.
        Command::new("git")
            .args(["push", "-u", "origin", "HEAD"])
            .current_dir(dir)
            .output()
            .expect("git push failed");

        bare_tmp
    }

    #[test]
    fn is_git_repo_true_for_initialised_dir() {
        let tmp = tempdir().unwrap();
        git_init(tmp.path());
        assert!(is_git_repo(tmp.path()));
    }

    #[test]
    fn is_git_repo_false_for_plain_dir() {
        let tmp = tempdir().unwrap();
        assert!(!is_git_repo(tmp.path()));
    }

    #[test]
    fn is_unborn_head_true_after_init_with_no_commits() {
        // git_init runs `git init` + config only — no post-init commit, so
        // HEAD is a symbolic ref pointing at an unborn branch.
        let tmp = tempdir().unwrap();
        git_init(tmp.path());
        assert!(is_unborn_head(tmp.path()));
    }

    #[test]
    fn is_unborn_head_false_after_first_commit() {
        let tmp = tempdir().unwrap();
        git_init(tmp.path());
        let file = tmp.path().join("rust.md");
        fs::write(&file, "# Rust\n\nBody.\n").unwrap();
        add_and_commit(tmp.path(), &file, "initial").unwrap();
        assert!(!is_unborn_head(tmp.path()));
    }

    #[test]
    fn is_unborn_head_false_for_plain_dir() {
        // Not a git repo at all: both git commands fail; helper returns false
        // so callers route through `is_git_repo` instead.
        let tmp = tempdir().unwrap();
        assert!(!is_unborn_head(tmp.path()));
    }

    #[test]
    fn is_unborn_head_false_when_head_is_detached() {
        // Detached HEAD pointing at a real commit: `symbolic-ref` exits
        // non-zero, helper short-circuits to false. The normal `head_commit`
        // happy path covers this state — the no-HEAD discriminator should
        // not fire.
        let tmp = tempdir().unwrap();
        git_init(tmp.path());
        let file = tmp.path().join("rust.md");
        fs::write(&file, "# Rust\n\nBody.\n").unwrap();
        add_and_commit(tmp.path(), &file, "initial").unwrap();
        // Detach HEAD by checking out the commit SHA directly.
        let sha = head_commit(tmp.path()).unwrap();
        let output = Command::new("git")
            .args(["checkout", "--detach", &sha])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "git checkout --detach failed");
        assert!(!is_unborn_head(tmp.path()));
    }

    #[test]
    fn add_and_commit_creates_commit() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let file = dir.join("hello.txt");
        fs::write(&file, "hello world").unwrap();

        add_and_commit(dir, &file, "initial commit").unwrap();

        let output = Command::new("git")
            .args(["log", "--oneline"])
            .current_dir(dir)
            .output()
            .unwrap();

        let log = String::from_utf8_lossy(&output.stdout);
        assert!(
            log.contains("initial commit"),
            "git log should contain the commit message, got: {log}"
        );
    }

    #[test]
    fn add_and_commit_fails_for_nonexistent_file() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let bogus = dir.join("does_not_exist.txt");
        let result = add_and_commit(dir, &bogus, "should fail");
        assert!(result.is_err());
    }

    #[test]
    fn commit_to_new_branch_creates_branch() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        let _bare = git_init_with_remote(dir);

        // Record HEAD before the operation.
        let head_before = git_output(dir, &["rev-parse", "HEAD"]).unwrap();

        let branch = commit_to_new_branch(
            dir,
            "test/",
            "hello",
            "hello.txt",
            "hello content",
            "add hello",
        )
        .unwrap();

        assert_eq!(branch, "test/hello");

        // The branch commit should contain the file.
        let show = git_output(dir, &["show", "test/hello:hello.txt"]).unwrap();
        assert_eq!(show, "hello content");

        // HEAD should be unchanged.
        let head_after = git_output(dir, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(head_before, head_after);

        // Working tree should not contain hello.txt.
        assert!(!dir.join("hello.txt").exists());
    }

    #[test]
    fn commit_to_new_branch_two_different_slugs() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        let _bare = git_init_with_remote(dir);

        let branch1 =
            commit_to_new_branch(dir, "test/", "alpha", "a.txt", "aaa", "add alpha").unwrap();

        let branch2 =
            commit_to_new_branch(dir, "test/", "beta", "b.txt", "bbb", "add beta").unwrap();

        assert_eq!(branch1, "test/alpha");
        assert_eq!(branch2, "test/beta");

        // Each branch should have its own file.
        let a = git_output(dir, &["show", "test/alpha:a.txt"]).unwrap();
        assert_eq!(a, "aaa");

        let b = git_output(dir, &["show", "test/beta:b.txt"]).unwrap();
        assert_eq!(b, "bbb");
    }

    #[test]
    fn branch_name_collision_disambiguates() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        let _bare = git_init_with_remote(dir);

        let branch1 =
            commit_to_new_branch(dir, "test/", "foo", "one.txt", "first", "first commit").unwrap();
        assert_eq!(branch1, "test/foo");

        let branch2 =
            commit_to_new_branch(dir, "test/", "foo", "two.txt", "second", "second commit")
                .unwrap();
        assert_eq!(branch2, "test/foo-2");
    }

    #[test]
    fn push_branch_to_bare_remote() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        let bare = git_init_with_remote(dir);

        let branch = commit_to_new_branch(
            dir,
            "test/",
            "pushed",
            "data.txt",
            "remote content",
            "push test",
        )
        .unwrap();

        // Neutralise inherited GIT_CONFIG_* env vars before pushing.
        // Sandboxes (e.g. nono) inject URL-rewrite entries via
        // GIT_CONFIG_COUNT; an empty-string `insteadOf` would rewrite
        // this local bare-repo URL to ssh://git@github.com/.
        temp_env::with_vars(
            [
                ("GIT_CONFIG_COUNT", Some("0")),
                ("GIT_CONFIG_GLOBAL", Some("/dev/null")),
            ],
            || {
                push_branch(dir, &branch).unwrap();
            },
        );

        // Verify content on the bare remote.
        let bare_dir = bare.path();
        let show_ref = format!("{branch}:data.txt");
        let output = Command::new("git")
            .args(["--git-dir", &bare_dir.to_string_lossy(), "show", &show_ref])
            .output()
            .unwrap();

        let content = String::from_utf8_lossy(&output.stdout);
        assert_eq!(content.trim(), "remote content");
    }

    #[test]
    fn push_branch_fails_without_remote() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        // Create an initial commit so HEAD exists.
        let init_file = dir.join("README");
        fs::write(&init_file, "init").unwrap();
        Command::new("git")
            .args(["add", "README"])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(dir)
            .output()
            .unwrap();

        let branch =
            commit_to_new_branch(dir, "test/", "nopush", "file.txt", "data", "no remote").unwrap();

        let result = push_branch(dir, &branch);
        assert!(result.is_err());
    }

    #[test]
    fn commit_to_new_branch_fails_on_non_git_dir() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();

        let result = commit_to_new_branch(dir, "test/", "nope", "file.txt", "data", "should fail");
        assert!(result.is_err());
    }

    #[test]
    fn head_commit_returns_sha() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let file = dir.join("seed.md");
        fs::write(&file, "# Seed\n").unwrap();
        add_and_commit(dir, &file, "initial").unwrap();

        let sha = head_commit(dir).unwrap();
        assert_eq!(sha.len(), 40, "expected 40-char SHA, got: {sha}");
    }

    #[test]
    fn commit_exists_true_for_valid_sha() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let file = dir.join("seed.md");
        fs::write(&file, "# Seed\n").unwrap();
        add_and_commit(dir, &file, "initial").unwrap();

        let sha = head_commit(dir).unwrap();
        assert!(commit_exists(dir, &sha));
    }

    #[test]
    fn commit_exists_false_for_bogus_sha() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let file = dir.join("seed.md");
        fs::write(&file, "# Seed\n").unwrap();
        add_and_commit(dir, &file, "initial").unwrap();

        assert!(!commit_exists(
            dir,
            "0000000000000000000000000000000000000000"
        ));
    }

    #[test]
    fn diff_name_status_added_file() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        // Initial commit.
        let seed = dir.join("seed.md");
        fs::write(&seed, "# Seed\n").unwrap();
        add_and_commit(dir, &seed, "initial").unwrap();
        let base = head_commit(dir).unwrap();

        // Add a new file.
        let new_file = dir.join("added.md");
        fs::write(&new_file, "# Added\n").unwrap();
        add_and_commit(dir, &new_file, "add file").unwrap();

        let changes = diff_name_status(dir, &base).unwrap();
        assert_eq!(changes, vec![FileChange::Added("added.md".to_string())]);
    }

    #[test]
    fn diff_name_status_modified_file() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let file = dir.join("doc.md");
        fs::write(&file, "# Original\n").unwrap();
        add_and_commit(dir, &file, "initial").unwrap();
        let base = head_commit(dir).unwrap();

        fs::write(&file, "# Modified\n").unwrap();
        add_and_commit(dir, &file, "modify").unwrap();

        let changes = diff_name_status(dir, &base).unwrap();
        assert_eq!(changes, vec![FileChange::Modified("doc.md".to_string())]);
    }

    #[test]
    fn diff_name_status_deleted_file() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let file = dir.join("doc.md");
        fs::write(&file, "# Doc\n").unwrap();
        add_and_commit(dir, &file, "initial").unwrap();
        let base = head_commit(dir).unwrap();

        fs::remove_file(&file).unwrap();
        Command::new("git")
            .args(["add", "-A"])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "delete file"])
            .current_dir(dir)
            .output()
            .unwrap();

        let changes = diff_name_status(dir, &base).unwrap();
        assert_eq!(changes, vec![FileChange::Deleted("doc.md".to_string())]);
    }

    #[test]
    fn diff_name_status_renamed_file() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let old = dir.join("old-name.md");
        fs::write(&old, "# Content that is long enough for git to detect rename\n\nThis body has enough content for similarity detection.\n").unwrap();
        add_and_commit(dir, &old, "initial").unwrap();
        let base = head_commit(dir).unwrap();

        Command::new("git")
            .args(["mv", "old-name.md", "new-name.md"])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "rename file"])
            .current_dir(dir)
            .output()
            .unwrap();

        let changes = diff_name_status(dir, &base).unwrap();
        assert_eq!(
            changes,
            vec![FileChange::Renamed {
                from: "old-name.md".to_string(),
                to: "new-name.md".to_string(),
            }]
        );
    }

    #[test]
    fn diff_name_status_no_changes() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let file = dir.join("doc.md");
        fs::write(&file, "# Doc\n").unwrap();
        add_and_commit(dir, &file, "initial").unwrap();
        let base = head_commit(dir).unwrap();

        let changes = diff_name_status(dir, &base).unwrap();
        assert_eq!(changes, [] as [FileChange; 0]);
    }

    #[test]
    fn diff_name_status_filters_non_markdown() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        git_init(dir);

        let seed = dir.join("seed.md");
        fs::write(&seed, "# Seed\n").unwrap();
        add_and_commit(dir, &seed, "initial").unwrap();
        let base = head_commit(dir).unwrap();

        // Add both markdown and non-markdown files.
        let md_file = dir.join("new.md");
        let txt_file = dir.join("notes.txt");
        fs::write(&md_file, "# New\n").unwrap();
        fs::write(&txt_file, "plain text\n").unwrap();
        Command::new("git")
            .args(["add", "-A"])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "add files"])
            .current_dir(dir)
            .output()
            .unwrap();

        let changes = diff_name_status(dir, &base).unwrap();
        assert_eq!(changes, vec![FileChange::Added("new.md".to_string())]);
    }
}
