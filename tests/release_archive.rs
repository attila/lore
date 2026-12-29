//! Integration tests for `scripts/check-release-archive.sh`.
//!
//! Each test packs a stub `lore` shell script, or nothing, into a scratch
//! archive, invokes the script on it, and asserts on exit code and stderr.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use assert_cmd::Command;
use predicates::str::contains;
use tempfile::TempDir;

const STUB: &str = "#!/bin/sh\necho 'lore 1.2.3'\n";

fn script_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/check-release-archive.sh")
}

/// Pack a scratch archive holding `lore` with the given body and mode, or only
/// a licence file when there is none.
fn archive(dir: &TempDir, lore: Option<(&str, u32)>) -> PathBuf {
    let names: &[&str] = match lore {
        Some(_) => &["lore", "LICENSE-MIT"],
        None => &["LICENSE-MIT"],
    };
    archive_entries(dir, lore, names)
}

/// As `archive`, handing `tar` the given entries.
fn archive_entries(dir: &TempDir, lore: Option<(&str, u32)>, entries: &[&str]) -> PathBuf {
    let stage = dir.path().join("stage");
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join("LICENSE-MIT"), "licence\n").unwrap();
    if let Some((body, mode)) = lore {
        let binary = stage.join("lore");
        fs::write(&binary, body).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(mode)).unwrap();
    }

    let archive = dir.path().join("lore.tar.gz");
    Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&stage)
        .args(entries)
        .assert()
        .success();
    archive
}

fn check(archive: &PathBuf, version: Option<&str>) -> Command {
    let mut cmd = Command::new("bash");
    cmd.arg(script_path()).arg(archive).args(version);
    cmd
}

#[test]
fn accepts_good_archive_without_version() {
    let dir = TempDir::new().unwrap();
    let archive = archive(&dir, Some((STUB, 0o755)));

    check(&archive, None).assert().success();
}

#[test]
fn accepts_good_archive_with_matching_version() {
    let dir = TempDir::new().unwrap();
    let archive = archive(&dir, Some((STUB, 0o755)));

    check(&archive, Some("1.2.3")).assert().success();
}

#[test]
fn rejects_archive_packed_as_a_folder() {
    let dir = TempDir::new().unwrap();
    let archive = archive_entries(&dir, Some((STUB, 0o755)), &["."]);

    check(&archive, None)
        .assert()
        .code(1)
        .stderr(contains("an entry for its own top folder"));
}

#[test]
fn rejects_missing_binary() {
    let dir = TempDir::new().unwrap();
    let archive = archive(&dir, None);

    check(&archive, None)
        .assert()
        .code(1)
        .stderr(contains("lore is missing"));
}

#[test]
fn rejects_empty_binary() {
    let dir = TempDir::new().unwrap();
    let archive = archive(&dir, Some(("", 0o755)));

    check(&archive, None)
        .assert()
        .code(1)
        .stderr(contains("lore is empty"));
}

#[test]
fn rejects_binary_that_is_not_executable() {
    let dir = TempDir::new().unwrap();
    let archive = archive(&dir, Some((STUB, 0o644)));

    check(&archive, None)
        .assert()
        .code(1)
        .stderr(contains("lore is not executable"));
}

#[test]
fn rejects_wrong_version() {
    let dir = TempDir::new().unwrap();
    let archive = archive(&dir, Some((STUB, 0o755)));

    check(&archive, Some("1.2.4"))
        .assert()
        .code(1)
        .stderr(contains("expected 'lore 1.2.4', got 'lore 1.2.3'"));
}

#[test]
fn rejects_version_that_only_starts_with_the_expected_one() {
    let dir = TempDir::new().unwrap();
    let stub = "#!/bin/sh\necho 'lore 1.2.3-rc.1'\n";
    let archive = archive(&dir, Some((stub, 0o755)));

    check(&archive, Some("1.2.3"))
        .assert()
        .code(1)
        .stderr(contains("expected 'lore 1.2.3', got 'lore 1.2.3-rc.1'"));
}

#[test]
fn rejects_missing_archive_argument() {
    Command::new("bash")
        .arg(script_path())
        .assert()
        .code(2)
        .stderr(contains("Usage:"));
}
