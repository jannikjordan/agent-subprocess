# Versions and issues

## Pin a version

Version `v0.3.0` is the first release with the `agent-subprocess`
distribution and the `agent_subprocess` import. Pick a published tag from
[GitHub Releases](https://github.com/jannikjordan/agent-subprocess/releases).

```sh
python -m pip install "git+https://github.com/jannikjordan/agent-subprocess.git@v0.3.0"
```

For changes awaiting a release, replace the tag with a full commit SHA
you have reviewed.

## Install a release wheel

Releases after `v0.3.0` attach one Python wheel per platform. Each wheel
bundles the `agent-subprocess-core` executable for its platform as package
data at `agent_subprocess/_core/`. Until the Python SDK switches to the
core, the package runs its pure Python runtime and does not start the
bundled core. Download the wheel for your platform, check it against the
release's `SHA256SUMS` and install the file:

```sh
python -m pip install ./agent_subprocess-X.Y.Z-py3-none-macosx_11_0_arm64.whl
```

| Platform | Wheel platform tag |
| --- | --- |
| macOS arm64 (11.0 or later) | `macosx_11_0_arm64` |
| macOS x64 (10.12 or later) | `macosx_10_12_x86_64` |
| Linux x64, glibc or musl | `manylinux_2_17_x86_64.manylinux2014_x86_64.musllinux_1_1_x86_64` |
| Linux arm64, glibc or musl | `manylinux_2_17_aarch64.manylinux2014_aarch64.musllinux_1_1_aarch64` |
| Windows x64 | `win_amd64` |
| Windows arm64 | `win_arm64` |

The Linux core is a static musl executable, so one wheel serves glibc and
musl hosts. Each release also attaches the sdist, which has no core, and the
bare core executables as `agent-subprocess-core-X.Y.Z-<rust target>[.exe]`.
The binaries carry no developer signature (see the
[architecture plan](architecture.md#trust-boundary)). On macOS, Gatekeeper can
block a core that carries the quarantine attribute; check with
`xattr -p com.apple.quarantine <path>`. Windows Smart App Control can block
unsigned executables.

`v0.3.0` stays the pure Python rollback pin: install it from its Git tag as
shown above.

The package version in `pyproject.toml` tracks the Python API. CLI
compatibility is a separate pin in the [provider guide](providers.md).
Check both when upgrading.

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
- Choose the next version in `pyproject.toml` and the changelog in the
  release PR. During `0.x`, use a minor version for new API behavior or
  breaking changes and a patch for compatible fixes. Call out changes that
  require a consuming project to adapt.
- Cut a short-lived release branch from tested `dev` and open a PR into
  `main`. It runs the three platform checks and **Build artifacts**. After
  the owner approves and merges it, the **Publish release** workflow builds
  the release assets again from the merged commit, tags it `vX.Y.Z` and
  publishes that version's changelog entry with the assets in GitHub
  Releases.
- The core version in `core/crates/core/Cargo.toml` must equal the package
  version; the wheel build stops otherwise.
- Each version publishes once. If publishing fails, inspect the run and
  rerun it on the same commit. The job can reuse a tag at that commit from
  a partial run and uploads only the assets a published release lacks. It
  stops if the tag points elsewhere or a draft release exists for the tag.
- Run **Publish release** manually on any branch to rehearse a release: it
  builds and checks every asset and prints what it would publish, without
  credentials to write. Only a push to `main` publishes.

## Release assets

**Build artifacts** (`.github/workflows/build-artifacts.yml`) runs on pull
requests into `main`, on manual dispatch and from **Publish release**:

1. Build the core, the fake CLI and the conformance harness for each Rust
   target on a native GitHub-hosted runner, with the `release` profile
   (`panic = "abort"`, LTO, stripped). `scripts/package.py stage` checks
   each core's format, architecture, minimum macOS version and static
   linking, and that no test hook text remains in it.
2. Build the sdist with the pinned setuptools in
   `scripts/build-requirements.txt`, then repack the pure wheel once per
   target with the core and the platform tags (`scripts/package.py wheels`).
3. On a clean runner of each OS and architecture, remove the preinstalled
   Rust toolchain, install the matching wheel from the built files into a
   fresh venv and run `scripts/package.py smoke`: the library and example
   suites, then the conformance cases against the installed core.

**Publish release** collects the six cores, six wheels and the sdist with
`scripts/package.py assets`, writes `SHA256SUMS`, and `scripts/release.py`
checks every asset against it before the upload.

| Target | Runner |
| --- | --- |
| `aarch64-apple-darwin` | `macos-15` |
| `x86_64-apple-darwin` | `macos-15-intel` |
| `x86_64-unknown-linux-musl` | `ubuntu-24.04` |
| `aarch64-unknown-linux-musl` | `ubuntu-24.04-arm` |
| `x86_64-pc-windows-msvc` | `windows-2025` |
| `aarch64-pc-windows-msvc` | `windows-11-arm` |
