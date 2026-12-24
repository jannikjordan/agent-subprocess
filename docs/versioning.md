# Versions and issues

## Pin a version

Pick a published tag from
[GitHub Releases](https://github.com/jannikjordan/agent-subprocess/releases).
From `v0.4.0` on, pin the [release wheel](#install-a-release-wheel) of that
tag.

`v0.3.0` is the rollback pin. It is pure Python, needs no core and installs
from its Git tag. It is also the first release with the `agent-subprocess`
distribution and the `agent_subprocess` import.

```sh
python -m pip install "git+https://github.com/jannikjordan/agent-subprocess.git@v0.3.0"
```

## Install from source

Use a checkout of a release tag (`v0.4.0` or later) or of a full commit SHA
you have reviewed, which also covers changes awaiting a release. Install the
SDK and build the core from that same checkout with a
[Rust toolchain](https://rustup.rs/).

```sh
git clone https://github.com/jannikjordan/agent-subprocess.git
cd agent-subprocess
git checkout v0.15.0
python -m pip install ./sdks/python
cargo build --release --locked --manifest-path core/Cargo.toml -p agent-subprocess-core
```

Set `AGENT_SUBPROCESS_CORE_PATH` to the absolute path of the built
`core/target/release/agent-subprocess-core` (`.exe` on Windows). A source,
Git or sdist install has no core: until you provide one, operations that need
it return `core_error`. Invalid requests keep their
[documented errors](session-contract.md).

To declare the SDK as a Git dependency, use a URL like the one below.
Revisions that contain `sdks/python/pyproject.toml` need
`#subdirectory=sdks/python` at its end. The core still has to be built from a
checkout of the same revision.

```sh
python -m pip install "git+https://github.com/jannikjordan/agent-subprocess.git@<sha>#subdirectory=sdks/python"
```

## Install a release wheel

Releases from `v0.4.0` on attach one Python wheel per platform. Each wheel
bundles the `agent-subprocess-core` executable for its platform as package
data at `agent_subprocess/_core/`, and the Python SDK starts it for every
operation. Download the wheel for your platform, check it against the
release's `SHA256SUMS` and install the file:

```sh
python -m pip install ./agent_subprocess-X.Y.Z-py3-none-macosx_11_0_arm64.whl
```

| Platform | Wheel platform tag |
| --- | --- |
| macOS Apple Silicon (11.0 or later) | `macosx_11_0_arm64` |
| Linux x64, glibc or musl | `manylinux_2_17_x86_64.manylinux2014_x86_64.musllinux_1_1_x86_64` |
| Linux arm64, glibc or musl | `manylinux_2_17_aarch64.manylinux2014_aarch64.musllinux_1_1_aarch64` |
| Windows x64 | `win_amd64` |
| Windows arm64 | `win_arm64` |

From 0.5.1, macOS release assets are Apple Silicon only. CI and release
smoke tests run on macOS 26. The macOS core targets 11.0. Older macOS
versions starting at 11.0 may work without test coverage.

The Linux core is a static musl executable, so one wheel serves glibc and
musl hosts. Each release also attaches the sdist, which has no core, and the
bare core executables as `agent-subprocess-core-X.Y.Z-<rust target>[.exe]`.
A downloaded bare core has no executable bit on macOS and Linux; set it after
checking the file against `SHA256SUMS`:

```sh
chmod +x agent-subprocess-core-X.Y.Z-aarch64-apple-darwin
```

The binaries carry no developer signature (see the
[architecture plan](architecture.md#trust-boundary)). On macOS, Gatekeeper can
block a core that carries the quarantine attribute; check with
`xattr -p com.apple.quarantine <path>`. Windows Smart App Control can block
unsigned executables.

To roll back, install `v0.3.0` as shown in [pin a version](#pin-a-version).

The package version in `sdks/python/pyproject.toml` covers the Python API
and the core, which release together. The library checks options against
installed CLI help. Ephemeral chat also requires a stable CLI version at
or above the [provider minimum](session-contract.md#interactive-sessions).
The [provider guide](providers.md#compatibility-checks) records
compatibility checks.

## Report bugs and request changes

If you are an agent integrating this library and need a feature, want to
extend its public API or encounter a bug, search the existing issues and choose
the feature or bug template. Link it from your consuming project so both
projects can track the work. Keep credentials, account identifiers and private
prompts out of issues. [Open an issue](https://github.com/jannikjordan/agent-subprocess/issues/new/choose)

## Release notes

- Add one fragment per PR, or use the `no-changelog` label if the PR has no
  release note. Name the fragment
  `changes/<issue-or-slug>.<group>.md`, using lowercase letters, digits,
  and hyphens for the issue or slug. Groups are `upgrade`, `added`, `fixed`,
  `changed`, `security`, and `maintenance`. Write one short line of Markdown
  without a bullet marker. An issue link is optional. Record verification in the
  relevant docs or PR checks. Run `python scripts/release.py changelog --dry-run`
  from the repository root to preview the pending notes.
- Add an `upgrade` fragment in the same PR for every change a consuming
  project must make. It is required for removed or renamed public API, changed
  defaults, new errors and new minimum versions. Write an instruction: what to
  remove, add or catch, and what happens otherwise. Use one fragment, with its
  own slug, per change. The release shows them first, as "Upgrade notes".
- Choose the next version in `sdks/python/pyproject.toml` in the
  release PR. During `0.x`, use a minor version for new API behavior or
  breaking changes and a patch for compatible fixes.
- Check that the `upgrade` fragments are complete before cutting the release.
  Collection and the release checks fail without one. If nothing has to be
  adapted, add one that says "No changes needed in consuming projects."
- Cut a short-lived release branch from tested `dev`. After bumping the
  version, run `python scripts/release.py changelog` from the repository
  root. Commit the new [changelog](../CHANGELOG.md) section and the consumed
  fragment deletions with the version bump. Release checks compare the result
  with the fragments at the release branch's shared ancestor with `dev`.
  Only `release/*` PRs into `main` can collect fragments. PRs without a
  version bump must leave `CHANGELOG.md` byte-identical apart from CRLF
  normalization. The one exception adds an "Upgrade notes" list as the first
  group of a released section that has none.
  Add or edit release notes in `changes/`. Fragment deletions
  from a release reach `dev` through the verified sync workflow.
  If collection is interrupted,
  restore the changelog and fragments from the pre-collection revision
  before retrying. Before opening the release PR into `main`, check
  `README.md`, the status sections of
  `VISION.md`, the docs in `docs/`, the example READMEs and
  `sdks/python/README.md` against the new version's changelog entry. Update
  anything stale. The release reviewer checks the same files against the
  entry before approval.
- Before the first staged release, a maintainer creates the shared
  `ci/bot-pr-base` branch at a common ancestor of `main` and `dev` that
  precedes the release head. Keep this branch available as a temporary
  destination for draft PRs. Creating a bot PR or staging a new sync head
  requires this branch. An existing ready release PR can be reused while
  the staging branch is absent.

  ```sh
  git fetch origin main dev
  staging_commit=$(git merge-base origin/main origin/dev)
  git push origin "$staging_commit:refs/heads/ci/bot-pr-base"
  ```

- Run **Open release PR** with the existing `release/*` branch. The bot
  opens a draft against `ci/bot-pr-base`, changes the base to `main`,
  marks the PR ready and dispatches **Release checks** for its head.
  GitHub requests the code owner when the PR is marked ready. On reuse,
  the bot restores the request if the owner has neither a pending request
  nor an approval on the current head.
  Wait for `ci-ok (main)` on the final head before asking the owner to
  approve it. The dispatched run also posts it as a commit status, because
  GitHub does not count a dispatched run's checks toward a pull request.

  The command runs the workflow file from the release branch. If that
  branch predates staged PR opening, merge current `dev` into it or
  recut it from `dev` before running the command.

  ```sh
  gh workflow run open-release-pr.yml --ref release/X.Y.Z -f branch=release/X.Y.Z
  ```

- **Release** waits for successful checks on the approved head and merges
  with a merge commit. If the workflow token cannot merge, the owner can
  merge manually when the branch requirements pass. A manual merge starts
  **Release** on push. Pushes and approval runs both reconcile the latest
  version on main and sync main into dev, even after a refused approval merge.
- The core version in `core/crates/core/Cargo.toml` must equal the package
  version; the wheel build stops otherwise. Update `core/Cargo.lock` in the
  same change (`cargo update --manifest-path core/Cargo.toml --workspace`),
  because CI builds with `--locked`.
- **Publish release** pins the current first-parent tip of `main` when it
  starts. It skips a version that equals the highest published release and
  fails if the package version is lower. It builds, tags and publishes
  an unpublished newer version. It uses the generated lines from the pinned
  changelog and links to the full version entry. A later run can catch up if
  Actions replaces a pending run or if a version-neutral merge follows a
  bump. A tag without a completed release still needs publication.
- Run **Publish release** manually on any branch to rehearse a release. It
  checks the assets and prints the notes and asset list with a read-only token.
  Rehearsals use pending fragments when present, including before collection
  on a release branch.

## Branch checks

GitHub requires `ci-ok (dev)` on dev and `ci-ok (main)` on main. The main
ruleset also requires a code owner approval, dismisses stale reviews and
requires the branch to be up to date. GitHub Actions app 15368 supplies both
checks. Any repository workflow can emit a check from that app, so the
repository trusts its collaborators and reviews their automation changes.
GitHub applies the live target branch rules when merging.

The verdict checks all six fixture jobs and requires the artifact builds
and packaged smoke tests for main, sync PRs and dev changes that require
packaging. The base revision's classifier decides whether a dev change
needs packaging.

Changing a PR's base dispatches CI for its new target. Title and body edits
leave the suite alone. CI deduplicates runs for the same event, PR, head and base.
Each sync dispatch runs independently so it can finish alongside a manual run.
If a fork or its token prevents routing, a maintainer can dispatch from a
same-repo ref at the exact PR head. Send `pr` and include `base` if that
ref's workflow declares it. If the workflow lacks a `pr` input, the router
asks for a push so CI can start on the new base.

GitHub requires approval for matching PR runs created by `GITHUB_TOKEN`
on opening, synchronizing or reopening a PR. The branch filters apply to
the base, so the bot opens drafts against `ci/bot-pr-base` and retargets
them before marking them ready. The bot dispatches checks on the final
head. A maintainer push to an open release PR triggers normal PR checks.
The release approval workflow ignores legacy PR runs started by
`github-actions[bot]`.
[GitHub token rules](https://docs.github.com/en/actions/concepts/security/github_token#when-github_token-triggers-workflow-runs),
[Branch filters](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow#using-filters-to-target-specific-branches-for-pull-request-events)

A dispatched run for the bot's release PR into main posts the `ci-ok (main)`
commit status on the head: `pending` at the start, then `success` or
`failure`, also when the run cannot resolve its candidate. A cancelled run
leaves it pending. A sync dispatch posts only a verified `ci-ok (dev)`
success. When the newest verdict comes from a
dispatched run, **Release** also requires the successful status of that run
and fails after its wait without it. A verdict from a maintainer's PR event
needs no status, but a pending or failed status left on the same head still
blocks the merge. Run **Open release PR** again for a fresh dispatch.

A Dependabot PR gets no status. If only dispatched runs verified its head,
for example after a retarget to main, **Release** stops. Close and reopen
the PR for a PR run, then approve again if needed.

Only maintainers start reruns. Release waits for active checks for the
approved PR into main and reads the verdict from its latest eligible suite.
For older runs that lack the PR and base in their name, Release requires the
GitHub API to associate the run with that PR, base and head SHA. If that
association is unavailable, push a commit to the PR branch to start
fresh CI, then approve the new head.

A cancelled first attempt without a verdict blocks approval. A cancelled
rerun without a replacement verdict can use an earlier verdict from the
same run on the same SHA. Not so for a dispatched bot release run once the
rerun has posted `pending`: that status keeps blocking. Run **Open release PR** again.

If the bot PR is open and its head has no check, dispatch **Release checks**
from that release branch with the PR number and target branch.

```sh
gh workflow run release-checks.yml --ref release/X.Y.Z -f pr=NUMBER -f base=main
```

## Recover a failed release

Rerun the failed **Release** run to reconcile publication after an
interrupted merge. If the approved head has already merged into main, the
merge step is skipped and reconciliation still runs. When reconciliation
fails after an eligible owner review, a recovery workflow dispatches
**Release** on main. A maintainer can also dispatch **Release** on main
to publish and sync. Use **Publish release** for a write-free rehearsal.
Scheduled sync recovery runs separately and only syncs dev, by the same
fast-forward or sync PR.

After main advances past the sync workflow update, recover a **Release**
run started before that update by dispatching a fresh run on main. The old
workflow calls `sync-dev` without `--output` and has no `finish-sync` job.

```sh
gh workflow run release.yml --ref main
```

For an interrupted upload, use **Re-run failed jobs** while the original
`release-plan` and `release-assets` artifacts are retained. The job uses
the pinned main commit and the same bundle, resumes its own draft and
uploads missing files. Each uploaded asset must match its SHA-256 digest
before the draft goes public.

**Re-run all jobs** selects the current main tip. If the tag or draft points
to an older snapshot, use the original run. Even at the same commit, a
rebuild can produce different bytes. Publication stops if an uploaded
asset differs from the bundle.

When the job stops on a draft (different bytes, an unexpected asset, a draft
it did not create for this commit, or several releases for the tag), delete
the draft and rerun. Deleting a draft keeps the tag. Never move or delete the tag.

```sh
gh api repos/jannikjordan/agent-subprocess/releases --jq '.[] | [.id, .draft, .tag_name, .author.login] | @tsv'
```

Confirm that the ID you pick is a draft (`true` in the second column) of the
intended tag. Then enter it and delete that draft:

```sh
read -r draft_id
```

```sh
gh api --method DELETE "repos/jannikjordan/agent-subprocess/releases/$draft_id"
```

A published release that the job rejects stays as it is. Fix forward with a
new patch version. Do the same after GitHub's 30 day rerun window, which is
also how long the build artifacts are kept; delete a leftover draft first.

## Release assets

**Build artifacts** (`.github/workflows/build-artifacts.yml`) is a reusable
workflow with no trigger of its own. **Release checks** calls it for every
PR into `main` and for PRs into `dev` whose changes set `packaging` in
`scripts/ci_changes.py`. The flag covers `.github/`, the classifier,
packaging scripts, `core/Cargo.*`, and SDK packaging files. A failed
classification fails the verdict.
**Publish release** calls it before it publishes:

1. Build the core, the fake CLI and the conformance harness for each Rust
   target on a native GitHub-hosted runner, with the `release` profile
   (`panic = "abort"`, LTO, stripped). `scripts/package.py stage` checks
   each core's format, architecture, minimum macOS version and static
   linking, that no test hook text remains in it, and that it refuses a
   command line before `hello`. The check hides the fixed provider discovery
   roots on macOS and Linux. Linux staging requires PRoot and checks that a
   fake at `/usr/local/bin/codex` is visible in a control filesystem and
   absent in the filesystem used to run the core. Staging checks the fake
   CLI for static linking and verifies that a normal `--version` invocation
   records itself in that filesystem before launching the core.

   The Linux runners verify the SHA-256 of the
   [PRoot v5.5.0 source archive](https://codeload.github.com/proot-me/proot/tar.gz/25dc6a3134891f98a79f57ce1c2c1b23ff15cad1)
   before building it. The source commit is
   `25dc6a3134891f98a79f57ce1c2c1b23ff15cad1` and the archive SHA-256 is
   `6adb0d808dad47d66f503d6d5a699b455ac1a0a519b905378be4ffc0af92f40e`.
   PRoot is used solely for Linux staging in CI and is licensed under
   [GPL-2.0-or-later](https://github.com/proot-me/proot/blob/v5.5.0/README.rst#license).
2. Build the sdist with the pinned setuptools in
   `scripts/build-requirements.txt`, then repack the pure wheel once per
   target with the core and the platform tags (`scripts/package.py wheels`).
   The sdist holds no repository tests (`sdks/python/MANIFEST.in`), and
   `scripts/package.py check-sdist` installs it into a fresh venv and checks
   that it fails with `core_error`.
3. On a clean runner of each OS and architecture, remove the preinstalled
   Rust toolchain, install the matching wheel from the built files into a
   fresh venv and run `scripts/package.py smoke`: the library and example
   suites, then the conformance cases against the installed core. The
   cases that need the debug core are deselected and listed by name, and
   the release conformance run must skip exactly the cases recorded in
   `release-skips.txt` by `cargo test --release` on the build runner; a
   missing record fails the smoke. Every conformance run also fails on a
   skip that is neither a host exclusion nor the release rule. The Linux
   jobs also install the wheel and launch the core in a glibc 2.17
   (`manylinux2014`) and an Alpine (musl) container.

**Publish release** collects the five cores, five wheels and the sdist with
`scripts/package.py assets`, writes `SHA256SUMS`, and `scripts/release.py`
requires exactly that set for the version and checks every file against it
before the upload.

### Build backend advisory

The pinned setuptools 84.2.1 is covered by
[CVE-2026-145817](https://osv.dev/vulnerability/CVE-2026-145817): exclusion
patterns can miss file names that differ in Unicode normalization. It lists
every release up to 84.2.1, and no later release existed on 2026-12-08. It
does not apply to this build: `sdks/python/pyproject.toml` sets no `exclude` or
`exclude-package-data` patterns, and the one `sdks/python/MANIFEST.in` rule and all
package file names are ASCII. Bump the pin in `sdks/python/pyproject.toml` and
`scripts/build-requirements.txt` once a fixed release exists, and check this
again before adding an exclusion pattern.

| Target | Runner |
| --- | --- |
| `aarch64-apple-darwin` | `macos-26` |
| `x86_64-unknown-linux-musl` | `ubuntu-24.04` |
| `aarch64-unknown-linux-musl` | `ubuntu-24.04-arm` |
| `x86_64-pc-windows-msvc` | `windows-2025` |
| `aarch64-pc-windows-msvc` | `windows-11-arm` |

## Dependency updates

Dependabot (`.github/dependabot.yml`) checks Cargo (`core/`), the Python
build backend (`sdks/python`, `scripts`) and GitHub Actions every week.

- Version updates target `dev`. Minor and patch updates form one pull
  request per ecosystem. Each major update is its own pull request. The
  setuptools pin in `sdks/python/pyproject.toml` and
  `scripts/build-requirements.txt` always updates together, majors included.
- Security updates target `main`, the default branch, by GitHub design.
- Green `ci-ok (dev)` qualifies all Dependabot version updates for
  auto-merge, including majors and action pins. Changes under `.github/`
  run the full suite. Keep the legacy dev auto-merge workflow until the
  completion consumer is live on main. The Orchestrator checks open green
  Dependabot PRs once at the switch and arms merge where needed.
- On main the bot comments once per green head and asks the owner to
  approve. A changed head needs fresh CI and a new approval. If the
  approval workflow lacks write access, the owner merges manually after
  approval and checks pass.
- **Release** first tries to fast-forward dev to the selected main commit,
  without a PR. That needs all of this: dev is an ancestor of the commit, the
  commit merged a release head that contained the previous main tip, both
  have the same tree, and the release PR's `ci-ok (main)` verdict verifies as
  for an approval. The job then posts `ci-ok (dev)` on the main commit and
  pushes it to dev without force, so GitHub rejects the push if dev diverged.
  If dev does not take the commit, the job turns that status to `failure`,
  also on a later run. An open sync PR whose main commit is already in dev is
  closed. The job log names the path and the reason.
- Otherwise, or if GitHub refuses the push (the workflow token may lack the
  right to push workflow file changes), the sync goes through a PR.
  That PR can still show approval prompts.
  **Release** opens or updates the bot's draft sync PR against
  `ci/bot-pr-base`, sets the base to dev and marks it ready. The PR head
  is a child of the selected main commit with the same tree. Release
  dispatches checks at that exact head. The dispatch verifies the full CI
  inventory, including packaging, even if the sampled dev diff would skip
  it. It rechecks the live PR before publishing the `ci-ok (dev)` status
  for that head and destination branch.
- After preparation of a PR, a job keyed to the sync PR recreates the expected
  child of the selected main snapshot and verifies its SHA. It uses a
  verified passing dispatch or waits for an active dispatch for that PR
  and head, even if a newer dispatch was cancelled. It retries once after a
  terminal failure or if a passing dispatch yields no status. It waits up
  to 95 minutes per attempt and leaves overdue runs active.
- Twice an hour, scheduled recovery checks whether dev contains the
  current main tip. If dev still needs main, recovery uses the same
  preparation lock as **Release** to create a missing sync PR or finish
  preparing an existing one. The same observer then picks up the checks
  and merges the PR without an owner review or manual merge. If a
  retargeted sync PR was closed or merged elsewhere, recovery opens a
  fresh PR for the current main tip.
- The merge request pins the tested head SHA and GitHub applies dev's
  branch rules. GitHub's merge API has no atomic destination precondition.
  A maintainer can retarget the PR in the short window between the final
  dev base check and the merge. On main, branch rules require owner
  approval and `ci-ok (main)`, which a sync dispatch cannot provide.
  The workflow rechecks the PR immediately after the request and fails
  with the observed base if it changed.
- If sync conflicts, **Release** comments and leaves the PR open. The
  Orchestrator checks open sync PRs daily for conflicts that appear later.
- The `OSV scan` workflow scans `core/Cargo.lock` and
  `scripts/build-requirements.txt` against osv.dev every day. A finding fails
  the run and appears under code scanning.
