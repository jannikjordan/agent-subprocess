# Install and pin a version

Choose a release of the SDK and its matching core.

## Install a release wheel

1. Pick a tag from [GitHub Releases](https://github.com/jannikjordan/agent-subprocess/releases).
2. Download the wheel for your platform and check it against the release's `SHA256SUMS`.
3. Install the file:

```sh
python -m pip install ./agent_subprocess-X.Y.Z-py3-none-macosx_11_0_arm64.whl
```

From `v0.4.0` on, each release attaches one wheel per platform.
The wheel bundles the core in `agent_subprocess/_core/`.
The Python SDK starts it for every operation.

| Platform | Wheel platform tag |
| --- | --- |
| macOS Apple Silicon (11.0 or later) | `macosx_11_0_arm64` |
| Linux x64, glibc or musl | `manylinux_2_17_x86_64.manylinux2014_x86_64.musllinux_1_1_x86_64` |
| Linux arm64, glibc or musl | `manylinux_2_17_aarch64.manylinux2014_aarch64.musllinux_1_1_aarch64` |
| Windows x64 | `win_amd64` |
| Windows arm64 | `win_arm64` |

- From 0.5.1, macOS release assets are Apple Silicon only. CI and release smoke tests run on macOS 26.
- The macOS core targets 11.0. Older macOS versions starting at 11.0 may work without test coverage.
- The static Linux musl core serves both glibc and musl hosts.

Each release also attaches the sdist without a core and bare core executables
named `agent-subprocess-core-X.Y.Z-<rust target>[.exe]`.

On macOS and Linux, downloaded bare cores lack the executable bit.
Check the file against `SHA256SUMS`, then set the bit:

```sh
chmod +x agent-subprocess-core-X.Y.Z-aarch64-apple-darwin
```

⚠️ Binaries carry no developer signature. See the [trust boundary](../architecture/trust.md#trust-boundary).

| Platform | Possible block |
| --- | --- |
| macOS | Gatekeeper can block quarantined cores. Check with `xattr -p com.apple.quarantine <path>`. |
| Windows | Smart App Control can block unsigned executables. |

## Pin a version

Pin the published wheel of your chosen tag from `v0.4.0` onward.
The version in the SDK's `pyproject.toml` covers the Python API and core, released together.

The library checks options against installed CLI help.
Ephemeral chat also needs a stable CLI version at or above the
[provider minimum](../reference/chat-sessions.md#interactive-sessions).
See the [compatibility checks](../reference/discovery-and-versions.md#compatibility-checks).

To roll back, install `v0.3.0`. It is pure Python, needs no core and installs from its Git tag.
It was the first release with distribution `agent-subprocess` and import `agent_subprocess`.

```sh
python -m pip install "git+https://github.com/jannikjordan/agent-subprocess.git@v0.3.0"
```

## Install from source

1. Check out a release tag (`v0.4.0` or later) or a reviewed full commit SHA, including changes awaiting release.
2. Install the SDK and build the core from that checkout with a [Rust toolchain](https://rustup.rs/).
   The folders depend on the revision:

   | Revision | SDK folder | Core folder |
   | --- | --- | --- |
   | With `sdks/python/`, such as `v0.4.0` to `v0.17.0` | `sdks/python` | `core` |
   | With `src/sdks/python/`, all later releases | `src/sdks/python` | `src/core` |

   For example, with the older folders:

```sh
git clone https://github.com/jannikjordan/agent-subprocess.git
cd agent-subprocess
git checkout v0.17.0
python -m pip install ./sdks/python
cargo build --release --locked --manifest-path core/Cargo.toml -p agent-subprocess-core
```

3. Set `AGENT_SUBPROCESS_CORE_PATH` to the absolute path of
   `target/release/agent-subprocess-core` in the core folder (`.exe` on Windows).

Source, Git and sdist installs have no core.
Operations needing it return `core_error` until you provide one.
Invalid requests keep their [documented errors](../reference/errors.md).

Git dependencies need `#subdirectory=` with the SDK folder of the revision.
Build the core from the same revision.

```sh
python -m pip install "git+https://github.com/jannikjordan/agent-subprocess.git@<sha>#subdirectory=src/sdks/python"
```

## Report bugs and request changes

Integration agents requesting features, public API changes or bug fixes should:

1. Search existing issues and choose the feature or bug template.
2. Link the issue from the consuming project so both projects can track it.
3. Keep credentials, account identifiers and private prompts out of issues.

[Open an issue](https://github.com/jannikjordan/agent-subprocess/issues/new/choose)
