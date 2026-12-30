# CI and dependencies

Review the required checks, artifact builds, dependency updates and sync.

## Branch checks

- GitHub requires `ci-ok (dev)` on dev and `ci-ok (main)` on main.
- The main ruleset also requires a code owner approval, dismisses stale reviews and requires the branch to be up to date.
- GitHub Actions app 15368 supplies both checks.
- Any repository workflow can emit a check from that app, so the repository trusts its collaborators and reviews their automation changes.
- GitHub applies the live target branch rules when merging.

The verdict checks three core test jobs and all six fixture jobs.
The core test jobs run the Rust suite, one per system.

It also requires the artifact builds and packaged smoke tests for main,
sync merges and dev changes that require packaging. The base revision's classifier decides whether a dev change
needs packaging.

### When CI runs

- Changing a PR's base dispatches CI for its new target.
- Title and body edits leave the suite alone.
- CI deduplicates runs for the same event, PR, head and base.
- Each sync dispatch runs independently so it can finish alongside a manual run.
- If a fork or its token prevents routing, a maintainer can dispatch from a same-repo ref at the exact PR head.
- Send `pr` and include `base` if that ref's workflow declares it.
- If the workflow lacks a `pr` input, the router asks for a push so CI can start on the new base.

### Bot PRs

- GitHub requires approval for matching PR runs created by `GITHUB_TOKEN` on opening, synchronizing or reopening a PR.
- The branch filters apply to the base, so the bot opens drafts against `ci/bot-pr-base` and retargets them before marking them ready.
- The bot dispatches checks on the final head.
- A maintainer push to an open release PR triggers normal PR checks.
- The release approval workflow ignores legacy PR runs started by `github-actions[bot]`. [GitHub token rules](https://docs.github.com/en/actions/concepts/security/github_token#when-github_token-triggers-workflow-runs), [Branch filters](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow#using-filters-to-target-specific-branches-for-pull-request-events)

### Commit status

- A dispatched run for the bot's release PR into main posts the `ci-ok (main)` commit status on the head: `pending` at the start, then `success` or `failure`, also when the run cannot resolve its candidate.
- A cancelled run leaves it pending.
- A sync dispatch posts only a verified `ci-ok (dev)` success.
- When the newest verdict comes from a dispatched run, **Release** also requires the successful status of that run and fails after its wait without it.
- A verdict from a maintainer's PR event needs no status, but a pending or failed status left on the same head still blocks the merge. Run **Open release PR** again for a fresh dispatch.

A Dependabot PR gets no status. If only dispatched runs verified its head,
for example after a retarget to main, **Release** stops. Close and reopen
the PR for a PR run, then approve again if needed.

### Reruns

- Only maintainers start reruns.
- Release waits for active checks for the approved PR into main and reads the verdict from its latest eligible suite.
- For older runs that lack the PR and base in their name, Release requires the GitHub API to associate the run with that PR, base and head SHA.
- If that association is unavailable, push a commit to the PR branch to start fresh CI, then approve the new head.

- A cancelled first attempt without a verdict blocks approval.
- A cancelled rerun without a replacement verdict can use an earlier verdict from the same run on the same SHA.
- A dispatched bot release rerun that posts `pending` keeps blocking the merge. Run **Open release PR** again.

If the bot PR is open and its head has no check, dispatch **Release checks**
from that release branch with the PR number and target branch.

```sh
gh workflow run release-checks.yml --ref release/X.Y.Z -f pr=NUMBER -f base=main
```

## Release assets

- **Build artifacts** (`.github/workflows/build-artifacts.yml`) is a reusable workflow with no trigger of its own.
- **Release checks** calls it for every PR into `main` and for PRs into `dev` whose changes set `packaging` in `scripts/ci/ci_changes.py`.
- The flag covers `.github/`, the classifier, packaging scripts, `src/core/Cargo.*`, and SDK packaging files.
- A failed classification fails the verdict.
- **Publish release** calls it before it publishes:

1. Build the core, fake CLI and conformance harness for each Rust target on a native GitHub-hosted runner.
   Use the `release` profile (`panic = "abort"`, LTO, stripped).

   | Staging check | Required behavior |
   | --- | --- |
   | `scripts/release/package.py stage` | Check core format, architecture, minimum macOS version, static linking, absence of test hook text and refusal of command line before `hello`. |
   | macOS and Linux | Hide fixed provider discovery roots. |
   | Linux (PRoot required) | Verify fake `/usr/local/bin/codex` is visible in the control filesystem and absent in the filesystem running the core. |
   | Linux fake CLI | Verify static linking and a normal `--version` invocation records itself in that filesystem before launching the core. |

   Linux runners verify SHA-256 before building the
   [PRoot v5.5.0 source archive](https://codeload.github.com/proot-me/proot/tar.gz/25dc6a3134891f98a79f57ce1c2c1b23ff15cad1).

   | Field | Value |
   | --- | --- |
   | Source commit | `25dc6a3134891f98a79f57ce1c2c1b23ff15cad1` |
   | Archive SHA-256 | `6adb0d808dad47d66f503d6d5a699b455ac1a0a519b905378be4ffc0af92f40e` |
   | Usage | Linux staging in CI only |
   | License | [GPL-2.0-or-later](https://github.com/proot-me/proot/blob/v5.5.0/README.rst#license) |

2. Build the sdist with the pinned setuptools in `scripts/release/build-requirements.txt`.
   Repack the pure wheel once per target with core and platform tags using `scripts/release/package.py wheels`.
   - `src/sdks/python/MANIFEST.in` excludes repository tests from the sdist.
   - `scripts/release/package.py check-sdist` installs the sdist in a fresh venv and checks that it fails with `core_error`.

3. On a clean runner of each OS and architecture, remove the preinstalled Rust toolchain.
   Install the matching wheel from the built files into a fresh venv and run `scripts/release/package.py smoke`.
   - Run library and example suites, then conformance against the installed core.
   - Deselect cases needing a debug core and list them by name.
   - Release conformance must skip exactly the cases recorded in `release-skips.txt` by `cargo test --release` on the build runner. Missing record fails smoke.
   - Every conformance run fails on any skip outside the host exclusions or release rule.
   - Linux jobs also install the wheel and launch the core in a glibc 2.17 (`manylinux2014`) and an Alpine (musl) container.

**Publish release** collects the five cores, five wheels and the sdist with
`scripts/release/package.py assets`, writes `SHA256SUMS`, and `scripts/release/release.py`
requires exactly that set for the version and checks every file against it
before the upload.

### Build backend advisory

- The pinned setuptools 84.2.1 is covered by [CVE-2026-145817](https://osv.dev/vulnerability/CVE-2026-145817): exclusion patterns can miss file names that differ in Unicode normalization.
- It lists every release up to 84.2.1, and no later release existed on 2026-12-08.
- It does not apply to this build: `src/sdks/python/pyproject.toml` sets no `exclude` or `exclude-package-data` patterns, and the one `src/sdks/python/MANIFEST.in` rule and all package file names are ASCII.
- Bump the pin in `src/sdks/python/pyproject.toml` and `scripts/release/build-requirements.txt` once a fixed release exists, and check this again before adding an exclusion pattern.

| Target | Runner |
| --- | --- |
| `aarch64-apple-darwin` | `macos-26` |
| `x86_64-unknown-linux-musl` | `ubuntu-24.04` |
| `aarch64-unknown-linux-musl` | `ubuntu-24.04-arm` |
| `x86_64-pc-windows-msvc` | `windows-2025` |
| `aarch64-pc-windows-msvc` | `windows-11-arm` |

## Dependency updates

Dependabot (`.github/dependabot.yml`) checks Cargo (`src/core/`), the Python
build backend (`src/sdks/python`, `scripts/release`) and GitHub Actions every week.

| Update | Target and grouping |
| --- | --- |
| Minor and patch versions | `dev`, one pull request per ecosystem |
| Major versions | `dev`, one pull request per update |
| setuptools pin | `src/sdks/python/pyproject.toml` and `scripts/release/build-requirements.txt` always update together, majors included |

- Security updates target `main`, the default branch, by GitHub design.

- Green `ci-ok (dev)` qualifies all Dependabot version updates for auto-merge, including majors and action pins.
  - Changes under `.github/` run the full suite.
  - Keep the legacy dev auto-merge workflow until the completion consumer is live on main.
  - The Orchestrator checks open green Dependabot PRs once at the switch and arms merge where needed.

- On main the bot comments once per green head and asks the owner to approve.
  - A changed head needs fresh CI and a new approval.
  - If the approval workflow lacks write access, the owner merges manually after approval and checks pass.

## Sync main into dev

After a release, **Release** brings main back into dev without a PR, so nobody is asked for a review.

### Fast-forward

**Release** first tries to fast-forward dev to the selected main commit.

All four conditions must hold:

- dev is an ancestor of the commit.
- The commit merged a release head containing the previous main tip.
- The commit and release head have the same tree.
- The release PR's `ci-ok (main)` verdict verifies as for an approval.

After those checks:

1. Post `ci-ok (dev)` on the main commit and push to dev without force.
   GitHub rejects the push if dev diverged.
2. If dev does not take the commit, set that status to `failure`, including on a later run.

The job log names the path and reason.

### Tested merge

If the conditions fail, usually because dev moved during the release, sync tests a merge and then moves dev to it.

1. Merge main into the dev tip and push that commit to the bot's `sync/main` branch.
2. Dispatch **Release checks** there with `sync_head`, without a PR.
   - The run recreates the merge from history.
   - It verifies the full CI inventory, including packaging.
3. Publish `ci-ok (dev)` on that head if `sync/main` still holds it.
4. Fast-forward dev with a plain push, only while dev is still the merge's first parent.

dev requires that status for a push as for a merge.
[Required status checks](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches#require-status-checks-before-merging)

If dev moved on, the job prepares and tests one new merge. Later moves wait for the next start.
The finishing job observes for at most three hours in total.

| Dispatch state | Observer action |
| --- | --- |
| Verified pass | Fast-forward dev |
| Active for the same head | Wait, even if a newer dispatch was cancelled |
| Refused dispatch, no listed run after five minutes, terminal failure or pass without status | Retry once, then stop |
| Still active at the time limit | End the job and leave the run to the next start |

Preparation and finishing share one concurrency group, so only one of them writes `sync/main` at a time.

### When sync stops

Each problem gets one comment on the main commit. It names the owner, links the run, and the run ends green.

| Situation | Action |
| --- | --- |
| main conflicts with dev | Merge main into dev in a reviewed PR |
| Both attempts failed | Fix dev, or start **Release** by hand for the same merge |
| GitHub refuses the dev push | Resolve the rule named in the run log |
| The push to `sync/main` fails | Read the run log |
| `sync/main` holds other work | Delete the branch once its commits are not needed |

The bot's comment carries the merge commit and the reason in a hidden marker.
Failed checks and a refused dev push are separate problems with one comment each.

- After either of them, scheduled recovery leaves that merge alone, including jobs already queued.
- A new dev or main tip, or a manual **Release** run, starts again.
- Comments by others have no effect.

```sh
gh workflow run release.yml --ref main
```

⚠️ GitHub can refuse the workflow token a workflow file that no branch already holds.
If main and dev both changed the same workflow file, merge main into dev in a reviewed PR.
[Workflow files](https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/scopes-for-oauth-apps#available-scopes)

### Scheduled recovery

- Twice an hour, scheduled recovery checks whether dev contains the current main tip.
- If dev still needs main, it uses the same preparation as **Release** and the same observer.
- A stopped observation resumes: the same dev and main give the same head, so finished or active checks are reused.

## Dependency advisories

- The `OSV scan` workflow scans `src/core/Cargo.lock` and
  `scripts/release/build-requirements.txt` against osv.dev every day. A finding fails
  the run and appears under code scanning.
