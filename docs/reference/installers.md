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
- Both calls passed [lab runs](../evidence/accounts.md#library-runs) on macOS arm64, Linux x86-64 and Windows x86-64.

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

With [local calls only](local-only.md#updates), a set `DISABLE_UPDATES` gives
`updates_disabled` in `reason`, next to the available version.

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
| `unchanged` | Current, held back by a setting such as `DISABLE_UPDATES`, another update was running, or the updater did not switch. See the note below |
| `installer_selection_mismatch` | Discovery now finds another copy |
| `installer_busy` | Another install or update of this library runs for the account |

The CLI's updater can finish without switching to the new version, seen once with Claude Code on
Windows. Call `check_cli_update` again and retry.

The vendor's own updaters do not take the library's claim.

One claim covers both CLIs: per home on Linux and macOS, per account on Windows. A second install
or update gets `installer_busy`, so run Claude Code and Codex updates one after the other.
With [local calls only](local-only.md#updates), an update also gets `auth_busy` beside a sign-in.

### Check of the new version

After every update that the vendor's updater finished, `result.check` says whether the new
version starts and declares every option the library needs. No prompt is sent.

It is a check
before the first prompt and no proof that a run succeeds. The sign-in is not part of it.

| `check.status` | Meaning | What to do |
| --- | --- | --- |
| `ok` | It starts and fits | Go on |
| `unfit` | It does not start, reports no version, is gone or lacks a needed option | Leave this provider out and tell the user |
| `unproven` | It could not be checked, for example because the deadline or a probe ran out | Call `list_providers` later |

- `check.code` and `check.message` say why the status is not `ok`.
- With [local calls only](local-only.md#updates), Claude also shows without a prompt that it is
  closed. A contradiction is `unfit`, an account that cannot show it is `unproven`.
- `unfit` means a missing option, a contradiction of that proof, a launcher that is gone, or two
  starts that ended without a version while the version before had started.
- Where the old file is still there, it is asked again. If it is silent too, the status is `unproven`.
- The account, the network, a full disk, a missing permission or a stop never give `unfit`.
- A version probe that hangs gives `unproven`.
- A new version that the system refuses to start, or that the deadline cut off, has no
  version to report. The call then fails as it did before, without `check`.
- `after` is `None` when there is no version to name. `outcome` is still `updated`, or `unchanged` for the same file.
- `check` looks at the file that `after` names. A file that changes during the check, or a launcher
  that comes back while it is judged gone, gives `installer_verification_failed`.
- The library restores nothing. `before` names the version from before the update. The vendor may remove that file later.
- The check gets at most half of the time the call has left. A deadline that ends earlier gives `timeout`, as before.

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


## Official CLI installers

`install_cli` runs on Linux x86-64, macOS arm64 and Windows. Its default deadline is 600 seconds.

| Host | Claude Code | Codex |
| --- | --- | --- |
| Linux, macOS | `https://claude.ai/install.sh` run by Bash | `https://chatgpt.com/codex/install.sh` run by sh |
| Windows | `https://claude.ai/install.cmd` run by `cmd.exe` | OpenAI's PowerShell command, see [Windows](#windows-installers) |

On Linux and macOS, Claude redirects are limited to `claude.ai` and `downloads.claude.ai`, and Codex redirects to `chatgpt.com` and `releases.openai.com`.

Each hop of a core download uses HTTPS certificate and hostname validation.

The core downloads the complete bootstrap to a private directory. On Linux and macOS it lies under the verified account
home, and the core checks that the script still has the identity it had at download before
launching it.

The recipes use provider checksums for their downstream artifacts. Downstream requests run
under provider code and the account's authority.

On Linux and macOS, the core needs a non-elevated user, an account home matching `HOME`, and system copies of the interpreter, `curl` and the checksum utility (`sha256sum` on Linux, `shasum` on macOS). Linux requires curl 8.4 or newer for unknown-length download limits.

The core passes `http_proxy`, `https_proxy`, `all_proxy`, `no_proxy` and their uppercase spellings in the child environment. Curl ignores uppercase `HTTP_PROXY` and prefers lowercase when both forms are present.

Qualification observed `HTTPS_PROXY` on both Linux recipes. The installer receives a system PATH and runs with null stdin.

On macOS, the core passes the account's login shell as `SHELL`. The Codex installer may add a PATH entry to `~/.zprofile` for zsh or the startup file it uses for the account's other shell.

On Linux and macOS, the core verifies the native binary reached by the launcher in `~/.local/bin`. Claude Code resolves under `~/.local/share/claude/versions` and Codex under `~/.codex/packages/standalone/releases`.

Verification compares binary content and reuses sign-in candidate qualification without
starting a login. Ordinary discovery runs again with the worker's own PATH.

Intel macOS offers manual setup.

The macOS arm64 backend bounds bootstrap writes through the system Bash.

When auth discovery selects a package manager installation, inventory and installation report `package_managed_installation` with the `manual_install` remedy and setup URL. Detection recognizes Homebrew and npm layouts, known pnpm and Volta directories, and launchers under `PNPM_HOME` or `VOLTA_HOME/bin`.

Shims outside those paths may be indistinguishable from ordinary launchers. A lower-priority
package copy does not block a selected standalone CLI from updating.

On macOS, the core waits for observed descendants that leave the installer process group and
refuses to verify the result if they remain live after the cleanup deadline. A descendant
that reparents before the first observation may evade detection.

The SDK route requires a passing macOS receipt for each provider.

### Windows installers

| CLI | Command | Verified launcher |
| --- | --- | --- |
| Claude Code | `cmd.exe /d /c .\install.cmd`, after `curl.exe` downloaded it | `%USERPROFILE%\.local\bin\claude.exe` |
| Codex | `powershell.exe -NoProfile -ExecutionPolicy ByPass -c "irm https://chatgpt.com/codex/install.ps1 \| iex"` | `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin\codex.exe`, inside `.codex\packages\standalone\releases` |

- Both commands are constants from the system directory. Claude Code starts no PowerShell.
- ⚠️ `-ExecutionPolicy ByPass` applies to that one PowerShell process. The library changes no setting, and administrator policies still win.
- The library does not see the Codex script. What the command downloads after its first request is OpenAI's responsibility.
- Claude needs a non-elevated user, `curl.exe` 8.4 or newer, `cmd.exe` and `certutil.exe`. Codex needs PowerShell and `certutil.exe`.
- An elevated process gets `elevated_context`.
- The downloaded `install.cmd` must still be the file the core created. It is held until it has run, so nothing can change or replace it.
- PowerShell gets `PSModulePath` set to the system modules folder, so it adds no module folder of the user.
- A temporary folder on a network share is replaced by one under `%LOCALAPPDATA%`.
- Folders on the way must be plain folders. Only Codex's own `bin` and `current` junctions are accepted, and only into its releases.
- ⚠️ Codex ignores `HTTPS_PROXY` for `codex update`, and its install command may ignore it too. Claude Code honors the proxy variables.
- ⚠️ `install.cmd` installs `latest` and saves that channel, so a user of `stable` is switched.
- `install.cmd` can exit 0 while an older Claude Code stays active. The result is `installer_no_change`; `update_cli` worked in that state.
- After a late cancel of a Claude Code install over an older version, the retry can answer `installer_no_change`. In the live run, `update_cli` then installed the new version.
- A cancelled Codex install leaves a `%TEMP%\codex-install-*` folder.
- An app that redirects `USERPROFILE` must also set `CODEX_HOME`. Otherwise the update check looks in the real profile and answers `package_managed_installation`.
- OpenAI's installer adds its `bin` folder to the user `PATH` and rewrites it as plain text, so entries such as `%USERPROFILE%` keep their current value.
- Claude's installer adds no `PATH` entry. [Add it](../guides/setup.md#install-the-provider-cli) for terminal use.
- Both official scripts support Windows x86-64 and arm64. The library passed [live runs](../evidence/accounts.md#windows-sdk-installer-runs) on x86-64; arm64 has no test host.
- An SDK older than this core is told `unqualified_platform`, as before.

- [Installer verification](../evidence/accounts.md#official-installer-qualification)
  [Claude Code setup](https://code.claude.com/docs/en/setup) · [Codex CLI
  setup](https://developers.openai.com/codex/cli/)
