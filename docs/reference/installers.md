# Installers

Supported official CLI installation and update routes.

## Check and update a CLI

```python
check = await client.check_cli_update("codex")    # deadline_seconds=30
if check.update_available and user_agreed:
    result = await client.update_cli("codex")     # deadline_seconds=600
```

Both calls work on macOS, Linux and Windows. Nothing checks or updates on its own.

| CLI | Official layout: the resolved executable lies here |
| --- | --- |
| Claude Code native, macOS and Linux | Under `~/.local/share/claude/versions` |
| Claude Code native, Windows | `%USERPROFILE%\.local\bin\claude.exe` |
| Codex standalone | Under `packages/standalone/releases` in `CODEX_HOME`, by default `~/.codex` |

- The first CLI in discovery order that reports a version is used, compatible or signed in or not.
- Every other layout gets `package_managed_installation`, `manual_install` and the setup URL.
  A link from the official place to anywhere else counts as another layout.
- A relative `CODEX_HOME` or `CLAUDE_CONFIG_DIR` counts from the working directory of your app.
- Custom executables are never checked or changed.
- There is no architecture gate.
- ⚠️ The library's two calls were tested with fake CLIs only. The vendor commands ran in a lab on all three systems.

### Available version

| CLI | Source |
| --- | --- |
| Claude Code | `https://downloads.claude.ai/claude-code-releases/<channel>` |
| Codex | `https://releases.openai.com/codex/channels/latest` |

The core sends one `curl` request without redirects, with a 256 KB limit.

Linux and Windows need curl 8.4 or newer. The request gets 30 seconds, inside the call's deadline. A failed or unusable
answer is `update_check_failed`.

The Claude channel is `autoUpdatesChannel` from managed settings, then from `settings.json` in
`CLAUDE_CONFIG_DIR`. Unset means `latest`.

An empty, dangling or unreadable source, or disagreeing managed sources, give
`update_channel_unknown`. All sources together have one limit of 256 files and 8 MB.

A missing file sets nothing. WSL also gives it, because Windows policy
cannot be read there. `update_cli` still works.

### Running the update

The core runs `update` on the file it checked, not on the launcher path. It gives null input,
a private directory and the contained process tree, and sets `DO_NOT_TRACK=1`.

If the launcher no longer reaches the same binary just before the start, nothing runs and the
result is `installer_verification_failed` with `before` only. A later switch does not change
what runs.

⚠️ On macOS, a process the updater starts can leave the process tree before the core sees it.
Such a process may outlive the call.

- Codex also gets `CODEX_NON_INTERACTIVE=1` and `CODEX_EXEC_SERVER_URL`, for that process only.
- With `CODEX_EXEC_SERVER_URL=none`, a running Codex background server keeps running its old version.
- ⚠️ On Windows, `codex update` runs PowerShell with `-ExecutionPolicy Bypass`.
- Its command is `irm https://chatgpt.com/codex/install.ps1 | iex`. The flag covers that process only.
- The library changes no Windows setting. Administrator policies still win.
- What the PowerShell command downloads after its first request is the vendor's responsibility.
- ⚠️ On Windows, `codex update` ignores `HTTPS_PROXY`.

| Result | Meaning |
| --- | --- |
| `updated` | The version changed. It is not proven to be the newest, and `stable` can go down |
| `unchanged` | Current, held back by a setting such as `DISABLE_UPDATES`, or another update was running. The CLI's updater can also finish without switching to the new version (seen once with Claude Code on Windows): call `check_cli_update` again and retry |
| `installer_selection_mismatch` | Discovery now finds another copy |
| `installer_busy` | Another install or update of this library runs for the account |

The vendor's own updaters do not take the library's claim.

One claim covers both CLIs: per home on Linux and macOS, per account on Windows. A second install
or update gets `installer_busy`, so run Claude Code and Codex updates one after the other.

### Interrupted update

Cancel, a deadline or a crash can stop the vendor's updater at any point. The library repairs
nothing by itself.

In [lab kills](../evidence/accounts.md#cli-update-lab-runs) during a download or unpack, the old
version kept starting and a retry worked. Call `check_cli_update` afterwards.

| Stopped during | What can remain | Recovery |
| --- | --- | --- |
| Download | The old version works; partial files | Call `update_cli` again |
| Codex unpacking | The old version works; a `.staging.*` folder | The next installer run removes it |
| File or junction switch | A missing launcher; on Windows `claude.exe.old.*` | `cli_missing`: install again |
| After the switch | The new version works; old files | Nothing to do |

- On Windows, Claude Code leaves a `claude.exe.old.*` file of about 310 MB per update.
- A killed update can leave temporary folders that no retry removes.

On Windows, `install_cli` is not available. Use the official setup page to install again.

## Official CLI installers

The SDK installation recipes run on Linux x86-64 and macOS arm64. Claude Code uses Bash and starts from `https://claude.ai/install.sh` with redirects limited to `claude.ai` and `downloads.claude.ai`.

Codex uses sh and starts from `https://chatgpt.com/codex/install.sh` with redirects limited to `chatgpt.com` and `releases.openai.com`.

Each hop uses HTTPS certificate and hostname validation.

The core downloads the complete bootstrap to a private directory under the verified account
home. The core checks that the script still has the identity it had at download before
launching it.

The recipes use provider checksums for their downstream artifacts. Downstream requests run
under provider code and the account's authority.

The core needs a non-elevated user, an account home matching `HOME`, and system copies of the interpreter, `curl` and the checksum utility (`sha256sum` on Linux, `shasum` on macOS). Linux requires curl 8.4 or newer for unknown-length download limits.

The core passes `http_proxy`, `https_proxy`, `all_proxy`, `no_proxy` and their uppercase spellings in the child environment. Curl ignores uppercase `HTTP_PROXY` and prefers lowercase when both forms are present.

Qualification observed `HTTPS_PROXY` on both Linux recipes. The installer receives a system PATH and runs with null stdin.

On macOS, the core passes the account's login shell as `SHELL`. The Codex installer may add a PATH entry to `~/.zprofile` for zsh or the startup file it uses for the account's other shell.

The core verifies the native binary reached by the launcher in `~/.local/bin`. Claude Code resolves under `~/.local/share/claude/versions` and Codex under `~/.codex/packages/standalone/releases`.

Verification compares binary content and reuses sign-in candidate qualification without
starting a login. Ordinary discovery runs again with the worker's own PATH.

Windows and Intel macOS offer manual setup. Windows qualification found that preserving
Internet origin metadata and honoring the tested execution policies blocked unattended
execution.

The PowerShell bootstrap steps also failed to use the configured proxy.

The macOS arm64 backend bounds bootstrap writes through the system Bash.

When auth discovery selects a package manager installation, inventory and installation report `package_managed_installation` with the `manual_install` remedy and setup URL. Detection recognizes Homebrew and npm layouts, known pnpm and Volta directories, and launchers under `PNPM_HOME` or `VOLTA_HOME/bin`.

Shims outside those paths may be indistinguishable from ordinary launchers. A lower-priority
package copy does not block a selected standalone CLI from updating.

On macOS, the core waits for observed descendants that leave the installer process group and
refuses to verify the result if they remain live after the cleanup deadline. A descendant
that reparents before the first observation may evade detection.

The SDK route requires a passing macOS receipt for each provider.

- [Installer verification](../evidence/accounts.md#official-installer-qualification)
  [Claude Code setup](https://code.claude.com/docs/en/setup) · [Codex CLI
  setup](https://developers.openai.com/codex/cli/)
