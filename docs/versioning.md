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
git checkout v0.6.0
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
extend its public API or encounter a bug, search the existing issues and
open an issue in the library repository. Link it from your consuming
project so both projects can track the work. [Open an issue](https://github.com/jannikjordan/agent-subprocess/issues/new)

Include the package version or commit, provider CLI version, OS, installer,
expected behavior and a small reproduction using synthetic data. For feature
requests, describe the API behavior you need and the consuming workflow.
Share safe error codes. Keep credentials, account identifiers and private
prompts out of issues.

## Release notes

- Add public changes to the [changelog](../CHANGELOG.md) with the change.
  Use `Unreleased` between release preparations.
- Choose the next version in `sdks/python/pyproject.toml` and the changelog in the
  release PR. During `0.x`, use a minor version for new API behavior or
  breaking changes and a patch for compatible fixes. Call out changes that
  require a consuming project to adapt.
- Cut a short-lived release branch from tested `dev`. Before opening the
  release PR into `main`, check `README.md`, the status sections of
  `VISION.md`, the docs in `docs/`, the example READMEs and
  `sdks/python/README.md` against the new version's changelog entry. Update
  anything stale. The release reviewer checks the same files against the
  entry before approval.
- Open the release PR into `main`. It runs the three platform checks and
  the full **Build artifacts** matrix on every PR into `main`. Branch rules
  require only the platform checks, so confirm that every **Build artifacts** job
  passed on the final head before asking for approval. After
  the owner approves and merges it, the **Publish release** workflow builds
  the release assets again from the merged commit, tags it `vX.Y.Z` and
  publishes that version's changelog entry with the assets in GitHub
  Releases.
- The core version in `core/crates/core/Cargo.toml` must equal the package
  version; the wheel build stops otherwise. Update `core/Cargo.lock` in the
  same change (`cargo update --manifest-path core/Cargo.toml --workspace`),
  because CI builds with `--locked`.
- Each version publishes once. `scripts/release.py` uploads the assets to a
  draft release and publishes it only when every remote asset matches the
  verified bundle by SHA-256. A published asset is never replaced.
- Run **Publish release** manually on any branch to rehearse a release: it
  builds and checks every asset and prints what it would publish, without
  credentials to write. Only a push to `main` publishes.

## Recover a failed release

Use **Re-run failed jobs** on the failed run. It publishes the same
`release-assets` artifact, so the bytes match what is already uploaded. The
job reuses the tag at that commit and resumes the draft that the workflow
created: it replaces empty assets left by an interrupted upload and uploads
the missing ones.

**Re-run all jobs** also works while nothing is uploaded. It builds new
binaries, which can differ from the uploaded ones. The job then stops with
"differs from this build" and changes nothing.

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
pull request into `main`, for manual runs, and for pull requests into `dev`
whose changes set the `packaging` flag of `scripts/ci_changes.py` (the
packaging scripts and workflows, `core/Cargo.*` and each SDK's manifest and
`supported-features.json`); a failed classification builds nothing there.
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
- The `Dependabot auto-merge` workflow turns on auto-merge for every
  Dependabot pull request into `dev` or `main`, majors included. GitHub merges
  it with a merge commit once the required checks pass. A failing check
  leaves the pull request open for a maintainer.
- After a security pull request merges into `main`, the maintainers merge
  `main` back into `dev`.
- The `OSV scan` workflow scans `core/Cargo.lock` and
  `scripts/build-requirements.txt` against osv.dev every day. A finding fails
  the run and appears under code scanning.
