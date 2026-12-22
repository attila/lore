# Release Process

How to cut a `lore` release. This runbook covers prerequisites, versioning, the cut procedure,
post-release verification, hotfixes, failure recovery, and yank/rollback.

## Overview

Releases are triggered by pushing a `v*` tag from `main`. The
[`release.yml`](../.github/workflows/release.yml) workflow runs the project quality gates
(`just ci`) and cross-compiles every target in its build matrix via `cargo-zigbuild`. Each archive
must hold an executable `lore`, which on x86_64 Linux must also report the tagged version. It then
publishes a GitHub Release with the archives, `SHA256SUMS` and the matching CHANGELOG section.

The publish step is gated by a `release` GitHub Environment that requires owner approval. Push
permission alone cannot ship a release.

## Prerequisites

One-time setup, performed by the repository owner:

1. **GitHub Environment**. The `release` Environment with a required-reviewers list and a deployment
   branches/tags policy is the security boundary that prevents push-only contributors from shipping
   a release. Both halves are required: reviewers gate the publish step, and the deployment policy
   gates which refs are allowed to request the gate at all.

   **Required reviewers**: Settings → Environments → New environment → name it `release` → enable
   "Required reviewers" → add the repository owner. The equivalent `gh` API call:

   ```sh
   USER_ID=$(gh api /users/<your-handle> --jq .id)
   gh api -X PUT /repos/<owner>/<repo>/environments/release \
     -F "reviewers[][type]=User" \
     -F "reviewers[][id]=$USER_ID"
   ```

   **Deployment branches and tags**: still in the `release` Environment, enable "Deployment branches
   and tags" → "Selected branches and tags". Add a rule with name `v*` and type `Tag`. Without this,
   the first tag push fails immediately with
   `Tag X is not allowed to deploy to
   release due to environment protection rules`. This happens
   because the GitHub default of "no rule" rejects tag-ref deployments. The default rule the UI
   suggests (`main` branch) does not apply: this project deploys from tag refs, not branches. The
   equivalent `gh` API calls:

   ```sh
   gh api -X PUT /repos/<owner>/<repo>/environments/release \
     -F "deployment_branch_policy[protected_branches]=false" \
     -F "deployment_branch_policy[custom_branch_policies]=true"
   gh api -X POST /repos/<owner>/<repo>/environments/release/deployment-branch-policies \
     -F "name=v*" \
     -F "type=tag"
   ```

   Verify both halves are in place:

   ```sh
   gh api /repos/<owner>/<repo>/environments/release \
     --jq '{reviewers: .protection_rules[] | select(.type=="required_reviewers").reviewers[].reviewer.login,
            deployment_policy: .deployment_branch_policy}'
   gh api /repos/<owner>/<repo>/environments/release/deployment-branch-policies \
     --jq '.branch_policies[] | {name, type}'
   ```

   Without reviewers, the publish job pauses indefinitely: configure them, then approve the pending
   deployment. Without the tag rule, it fails at the gate: add the rule, then run
   `gh run rerun <run-id> --failed`. Removing or emptying the reviewers list collapses the security
   boundary. Do not change without an explicit security review.
2. **Homebrew tap App**. The publish job bumps the formula in `attila/homebrew-tap`, which
   `GITHUB_TOKEN` cannot reach. Create a GitHub App with repository permission Contents: Read and
   write and nothing else, install it on `attila/homebrew-tap` only, and generate a private key. On
   the `release` Environment, add the App ID as the variable `TAP_APP_ID` and the key as the secret
   `TAP_APP_PRIVATE_KEY`:

   ```sh
   gh variable set TAP_APP_ID --env release --repo attila/lore --body <app-id>
   gh secret set TAP_APP_PRIVATE_KEY --env release --repo attila/lore < <key>.pem
   ```

   Without them, a stable release publishes but its tap step fails; see
   [The Homebrew formula](#the-homebrew-formula) for recovery.
3. **Local tooling**: `just`, `dprint`, `git-cliff`, and the GitHub CLI (`gh`) authenticated against
   the repository (`gh auth login`).
4. **Clean working tree** before starting any release procedure.

## Versioning rules pre-1.0

While the project is pre-1.0, semver constraints are intentionally loose.

| Version shape        | When to use                                                                   |
| -------------------- | ----------------------------------------------------------------------------- |
| `vX.Y.Z-alpha.N`     | Schema unstable, breaking changes expected. Default for early releases.       |
| `vX.Y.Z-beta.N`      | Feature-complete for the cycle, public testing welcome, no API guarantees.    |
| `vX.Y.Z-rc.N`        | No known blockers, last shake-out before stable.                              |
| `vX.Y.Z` (no suffix) | Stable release. Pre-1.0 still allows breaking changes between minor versions. |

**Bumping the minor (`v0.X.0`) vs the patch (`v0.0.Z`) pre-1.0:**

- **Minor** for any new user-facing capability or breaking schema change.
- **Patch** for fixes only.
- **Major** (`v1.0.0`) gates on a public stability commitment the project has not yet made.

**The first release**: cut as `v0.1.0-alpha.1` even though PRs #33 and #34 already added v2 schema
changes. Validating the pipeline against a low-stakes alpha tag is more valuable than matching the
version number to schema cardinality. The schema bumps still appear under `[0.1.0-alpha.1]` in the
CHANGELOG with their breaking notices intact.

## Cadence guidance

Solo-maintainer cadence: batch CHANGELOG entries to feature-completion boundaries, not per-PR. Avoid
a fixed seven-day cadence; release-noise pressure cuts against the "process maturity over user
demand" framing this project was built on. Cut a release when there is something worth releasing.

## Cutting a release

1. **Decide the version** per the table above.

2. **Curate `CHANGELOG.md`**. The `[Unreleased]` block accumulates entries from merged PRs.
   Hand-edit it before cutting:

   - Confirm the format matches existing entries (Keep a Changelog 1.1.0, see
     <https://keepachangelog.com/en/1.1.0/>).
   - Add or refine breaking notices, upgrade instructions, and `--force` advisories. The v2 schema
     entries from PRs #33 and #34 in `CHANGELOG.md` are the canonical examples.
   - **Do not run `just changelog`**: that recipe regenerates CHANGELOG from git-cliff and would
     clobber hand-curated breaking notices.

3. **Patch-vs-minor exception**: `release-prep` rotates the _entire_ `[Unreleased]` block. For a
   hotfix patch where `[Unreleased]` contains entries unrelated to the hotfix, run `release-prep`
   first. Then hand-edit the rotated CHANGELOG to move non-hotfix entries back into a fresh
   `[Unreleased]` block before committing. Concretely:

   ```sh
   just release-prep 0.1.1
   # CHANGELOG now has: [Unreleased] (empty) + [0.1.1] - <today> with everything inside.
   $EDITOR CHANGELOG.md
   # Move non-hotfix bullets from [0.1.1] back up to [Unreleased].
   ```

4. **Run `release-prep`**:

   ```sh
   just release-prep 0.1.0-alpha.1
   ```

   This bumps `Cargo.toml`, rotates the CHANGELOG, runs `dprint fmt`, and prints next-step
   instructions. Refuses on bad input (invalid semver, missing `[Unreleased]`, conflicting
   `[VERSION]`, or empty `[Unreleased]` block) before mutating any file.

5. **Open a release-prep PR**. Use the `chore:` conventional-commit type for the message. The
   branch-prefix allowlist (`workflows/git-branch-pr.md`, injected universal pattern) covers
   `feat/`, `fix/`, `refactor/`, `doc/`, `ci/`, `deps/`. `chore/` is not on the list, so name the
   branch with the `ci/` prefix (release plumbing is closest to CI):

   ```sh
   git checkout -b ci/release-v0.1.0-alpha.1
   git commit -am 'chore(release): cut v0.1.0-alpha.1'
   git push --set-upstream origin HEAD
   gh pr create --draft --title 'chore(release): cut v0.1.0-alpha.1' --body-file /tmp/pr-body.md
   ```

   Wait for CI green. Owner merges per the merge-ownership convention (also in
   `workflows/git-branch-pr.md`): only the repository owner merges PRs and cuts releases.

6. **Tag from `main` only**:

   ```sh
   git checkout main
   git pull origin main
   git tag -s v0.1.0-alpha.1 -m v0.1.0-alpha.1
   git push origin v0.1.0-alpha.1
   ```

   Tagging from any other branch is forbidden: see Failure Modes §1 for why.

7. **Approve the publish job**. The workflow runs `verify` and `build` automatically. When the
   matrix completes, `publish` pauses for owner approval at the `release` Environment gate. Open the
   workflow run in the GitHub Actions UI and click "Review deployments → Approve".

   The `gh` API equivalent (only members of the `release` Environment's required-reviewers list can
   use it: that is the security boundary):

   ```sh
   RUN_ID=<workflow-run-id>
   ENV_ID=$(gh api /repos/<owner>/<repo>/environments/release --jq .id)
   gh api -X POST "/repos/<owner>/<repo>/actions/runs/$RUN_ID/pending_deployments" \
     -F "environment_ids[]=$ENV_ID" \
     -F "state=approved" \
     -F "comment=approving v0.1.0-alpha.1"
   ```

## Post-release verification

After the workflow completes, verify the release end-to-end on at least one platform:

```sh
cd "$(mktemp -d)"
VERSION=X.Y.Z   # the release just published
case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) TARGET=x86_64-unknown-linux-gnu ;;
    Linux-aarch64) TARGET=aarch64-unknown-linux-musl ;;
    Darwin-arm64) TARGET=aarch64-apple-darwin ;;
    Darwin-x86_64) TARGET=x86_64-apple-darwin ;;
esac
curl -fLO "https://github.com/attila/lore/releases/download/v${VERSION}/lore-${VERSION}-${TARGET}.tar.gz"
curl -fLO "https://github.com/attila/lore/releases/download/v${VERSION}/SHA256SUMS"
shasum -a 256 -c SHA256SUMS --ignore-missing
tar xzf "lore-${VERSION}-${TARGET}.tar.gz"
./lore --version
./lore status   # against an existing knowledge directory
```

Expected: SHA256 verification passes, binary executes, version string matches the tag.

## The Homebrew formula

The publish job bumps `Formula/lore.rb` in `attila/homebrew-tap` as its last step, so a stable
release never leaves the tap on the previous version. Prereleases are skipped. The job runs
[`scripts/bump-tap-formula.sh`](../scripts/bump-tap-formula.sh).

It rewrites the tag and the version in every download URL and the checksum beside each. It then
commits through the GitHub API with the tap App's token. Its header says why neither `GITHUB_TOKEN`
nor a git push would do.

The script refuses rather than guesses. It fails on a missing checksum, an archive name without the
old version in it, or a URL left on the old version. It also fails on a checksum absent from the
release. Rerunning it on a current formula does nothing and exits cleanly.

If the bump step fails after the release is published, do not re-run the workflow (see failure mode
5). Fix the cause, then run the script by hand against the published release, with `GH_TOKEN` set to
an installation token for the tap App. Your own token does not work: GitHub signs an API commit only
for an App or a bot, and the tap rejects an unsigned one.

```sh
gh release download vX.Y.Z --repo attila/lore --pattern SHA256SUMS --dir /tmp/lore-sums
GH_TOKEN=<installation-token> VERSION=vX.Y.Z SUMS=/tmp/lore-sums/SHA256SUMS \
    scripts/bump-tap-formula.sh
```

Verify on a clean machine:

```sh
brew update
brew upgrade attila/tap/lore || brew install attila/tap/lore
lore --version
```

## Hotfix path

Hotfixes follow the same merge-then-tag flow as regular releases, with one constraint. The hotfix
branches off the _tagged commit_ (not the `HEAD` of main), then merges to main, then is tagged from
main.

```sh
git checkout v0.1.0
git checkout -b fix/critical-thing
# ... fix and commit ...
git push --set-upstream origin HEAD
gh pr create --draft --title 'fix: critical thing' --body-file /tmp/pr-body.md
# Owner reviews, merges to main.
git checkout main && git pull
just release-prep 0.1.1
# (move non-hotfix entries back to [Unreleased] per §3 above)
git commit -am 'chore(release): cut v0.1.1'
# ... PR + merge + tag from main as usual ...
```

Never tag directly from a hotfix branch: every released SHA must be reachable from `main`. If the
hotfix conflicts with the `HEAD` of main beyond a clean cherry-pick, escalate to a regular minor
bump rather than forcing a hotfix.

## Prerelease promotion

When stabilising an alpha/beta/rc into a stable release (e.g. `v0.1.0` after `v0.1.0-rc.2`):

- Do _not_ delete or demote the prior prerelease tags. They are the public record of the
  stabilisation arc.
- The `latest` pointer automatically jumps to the new stable release because GitHub filters
  prereleases out of `latest`.
- README install snippets continue to resolve.

## Failure modes

### 1. Tag pushed from a non-main commit

The workflow builds the tagged SHA, not `main`, so a wrong SHA ships the wrong tree. Before
publishing, cancel the run (`gh run cancel <run-id>`), delete the tag (§2) and tag the right commit:
that version was never public. Afterwards, withdraw it (§4).

### 2. `verify` fails on the tagged commit

Re-run a network fault, such as a tool download (§5). For a fault in the code, do _not_ retag the
same version. Open a fix PR against `main`, merge it, bump the patch (`vX.Y.Z+1`), and re-cut.
Cleanup commands:

```sh
git push origin :refs/tags/v0.1.0-alpha.1   # delete remote tag
git tag -d v0.1.0-alpha.1                    # delete local tag
```

### 3. One build target fails

Re-run a network fault (§5). A version that differs from the tag fails the x86_64 Linux builds:
re-cut (§5), do not drop them. For other faults:

- **Ship without the broken target**: edit the workflow `matrix.target` list on a follow-up commit
  to skip the broken target. Document the gap in CHANGELOG (e.g. "macOS arm64 binary not available
  for v0.1.0, see v0.1.1"), then bump to `vX.Y.Z+1` and re-cut. Affected users are steered to the
  next release.
- **Block the release until fixed**: delete the tag (§2), fix it in a PR and re-cut at the next
  patch.

**Decision rule**: block if the Homebrew formula installs the broken target. The tap bump would find
no checksum for it and leave the formula on the previous release. Otherwise shipping without it is
acceptable.

### 4. The publish job fails

`gh release create` publishes only after uploading, and deletes its draft on failure: re-run or
re-cut (§5).

A cancelled job can leave an invisible draft. Look first:

```sh
gh release view v0.1.0-alpha.1 --json isDraft
```

Delete only on `true`; `false` means public (§5):

```sh
gh release delete v0.1.0-alpha.1 --yes
```

Delete a public release only for a wrong commit; [yank](#yank--rollback) a defect. For a stable one,
first revert its formula commit in `attila/homebrew-tap`. Then delete it with its tag, bump and
re-cut.

```sh
gh release delete v0.1.0-alpha.1 --cleanup-tag --yes
```

**Never re-tag a version whose release was public.**

### 5. Workflow re-run vs. retag

A re-run uses the same tagged commit. It cannot fix a missing changelog section, a workflow bug or a
wrong `Cargo.toml` version. For those, delete the tag (§2), merge the fix to `main`, bump the patch
and re-cut.

Otherwise run `gh run rerun <run-id> --failed`. After 7 days the build artifacts are gone: omit
`--failed` to rebuild everything, within 30 days of the run.

Once public, never re-run: the create step refuses. If only the formula bump failed, run the script
by hand as in [The Homebrew formula](#the-homebrew-formula).

## Yank / rollback

A release is "yanked" when a defect is discovered after publication. The mechanic is
non-destructive: artefacts stay on the release page (preserving checksum audit trail) but GitHub's
`latest` pointer skips them.

```sh
# 1. Demote the bad release from `latest`. Prerelease is the lighter touch than draft,
#    artefacts remain visible, but `latest` skips it.
gh release edit v0.1.0 --prerelease

# 2. Append a yank notice to the bad release body, pointing at the replacement.
$EDITOR /tmp/yanked-notice.md   # explain the defect; link to the fix release
gh release edit v0.1.0 --notes-file /tmp/yanked-notice.md

# 3. Cut a replacement release at the next patch version with the fix included.
#    (Follow the standard cut procedure above.)
```

The README pins `VERSION=` and versioned URLs, so edit its version. Homebrew serves the yanked
version until the replacement bumps the formula, unless you revert the yanked formula commit in
`attila/homebrew-tap`.

Update `CHANGELOG.md` retroactively only if the defect introduced a security or data safety risk
(rare). Otherwise the yank notice on the release page is sufficient.

## Auditability

Release writes via `GITHUB_TOKEN` are logged in repository audit logs. A suspicious release can be
traced to the workflow run that created it by cross-referencing the run ID with the release creation
timestamp. The one write outside this repository is the formula bump, which lands in the tap's
history attributed to the tap App.

## Why these choices

Read these reasons before you change the workflow.

- **One Linux runner builds every target with `cargo-zigbuild`.** A per-platform matrix adds slower
  macOS runners and a second toolchain setup, and lore has no native dependency that needs one.
- **No GPG or Sigstore signing.** `SHA256SUMS` served over HTTPS from GitHub covers the current
  threat model. Signing adds key custody and rotation, and only helps against a compromised GitHub
  or release credential.
- **The release body comes from the hand-curated changelog, not from `git-cliff`.** Breaking notices
  and `--force` advisories must reach the release page word for word.
- **A retag fails.** The workflow refuses to overwrite a public release, so delete it and bump the
  version. That pause stops a hasty retag shipping broken binaries.
- **Publishing waits for the owner's approval.** The `publish` job runs in the `release`
  environment, so push access alone cannot ship a release.

## Known cross-compile workarounds

Two solution documents cover gotchas the release pipeline encountered. If a future maintainer hits
the same surface (locally or in CI), start here:

- [`solutions/build-errors/sqlite-vec-musl-cross-compile-u_int8_t-typedef-2026-05-01.md`](solutions/build-errors/sqlite-vec-musl-cross-compile-u_int8_t-typedef-2026-05-01.md):
  sqlite-vec 0.1.7 fails on `x86_64-unknown-linux-musl` because of BSD-style typedefs absent from
  musl libc. Workaround is encoded in `.cargo/config.toml [env]` and applies automatically; the
  document explains the why and the drop condition.
- [`solutions/build-errors/taiki-e-install-action-no-zig-tool-2026-05-01.md`](solutions/build-errors/taiki-e-install-action-no-zig-tool-2026-05-01.md):
  `taiki-e/install-action` does not ship `zig` itself; install via `mlugg/setup-zig`. Already
  applied in `release.yml` and `ci.yml`; the document explains the failure mode if anyone tries to
  combine the install steps later.
