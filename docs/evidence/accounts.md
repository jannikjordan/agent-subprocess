# Accounts evidence

| Date | OS | CLI version | Result |
| --- | --- | --- | --- |
| 2026-12-25 | Windows x64 | Claude 2.1.358, Codex 0.180.0 | [SDK installer](#windows-sdk-installer-runs) installed both; Claude over an older version needed `update_cli` |
| 2026-12-23 | macOS arm64, Linux x64, Windows x64 | Codex 0.180.0, Claude 2.1.357 | Authentication source rows passed |
| 2026-12-19 | Linux x64 | Versions not stated | Fresh installs passed; Codex upgrade passed; Claude upgrade no change |
| 2026-12-19 | macOS | Claude 2.1.353 | Auth status differed with explicit config directory |
| 2026-12-21 | macOS arm64 | Claude 2.1.353, Codex 0.179.0 | Bootstrap passed; SDK installer still unqualified |
| 2026-12-22 | macOS arm64 | Claude 2.1.354, Codex 0.179.0 | SDK installer passed fresh, repeat and update |
| 2026-12-18 | Linux, macOS | Codex, version not stated | Device sign-in passed; sign-out passed on macOS, failed on Linux without a Secret Service keyring; Windows unverified |
| 2026-12-18 | Linux | Claude, version not stated | Terminal sign-in, status and sign-out passed; macOS and Windows sign-in and logout unverified |
| 2026-12-19 | Linux, Windows | Claude 2.1.353 | GUI sign-in and cancellation passed; headless login needed harness stop |
| 2026-12-20 | macOS 26.6.1 arm64 | Claude 2.1.352 | GUI sign-in and cancellation passed; SSH refused before launch |
| Not stated | Windows | Not stated | Installer scripts blocked; automated installation unavailable |
| Not stated | Linux and Windows | Codex, version not stated | Linux sign-out with working keyring, live cancellation and effect of logout on other sessions unverified |
| 2026-12-22 | macOS arm64 | Codex 0.179.0 | Two earlier fresh installs timed out; five stable-network attempts passed |
| 2026-12-23 | macOS arm64, Linux x64, Windows x64 | Claude 2.1.357, Codex 0.180.0 | API-key accounts, account changes and late contradictions tested only with fake CLIs; Claude chat category absent |
| Not stated | macOS | Claude, version not stated | Local sandbox denied /dev/tty; positive PTY cases require separate host |

## CLI update lab runs

On December 25, 2026, the vendor commands ran on Linux, macOS and Windows. Claude Code went from
2.1.352 to 2.1.358 and Codex from 0.179.0 to 0.180.0. These first rows ran the vendor commands
alone; the [library runs](#library-runs) followed the same day.

Approximations:

- The process tree was a script with null stdin and no terminal. Windows used a hidden console and `taskkill /T`, without a job object.
- An open chat was a CLI held open without a prompt or sign-in.
- macOS and Windows used disposable home folders, not new accounts.
- The proxy rows did not block the direct route.

| Case | Result |
| --- | --- |
| Update and repeat | Passed on all three systems; the repeat changed nothing |
| Update with a CLI held open | Passed; the held process kept answering |
| Kill during download or unpack, then retry | Old version stayed, the retry updated; temporary folders stayed |
| `CODEX_EXEC_SERVER_URL=none` with a background server | Same server process kept running the old version |
| Windows `codex update` behind a proxy | `HTTPS_PROXY` ignored |

Windows left one `claude.exe.old.*` file of about 310 MB per update. A Codex background server
could not be started elevated there. The longest update took 215 seconds.

### Library runs

`check_cli_update` and `update_cli` then ran through the library with the same CLI versions
(Claude Code stable 2.1.352), in disposable home folders, without sign-in or inference. The hosts
ran macOS 26.6.1 arm64, Debian 13.8 x86-64 and Windows 11 build 26300 x86-64 (medium integrity,
curl 8.23.0).

| Case | Result |
| --- | --- |
| Check, update, repeat update | Passed on all three systems; the repeat reported `unchanged` |
| Second update while one runs | `installer_busy`, the first one updated |
| Cancel during an update, then update again | The old version started and the retry updated |
| Custom executable, other layout, no CLI | Refused with a typed error; nothing ran |
| Windows check before the line-ending fix | `update_check_failed`: curl writes `\r\n`. Fixed, then passed |
| One Claude Code update on Windows | `unchanged`: 2.1.358 was downloaded but the launcher stayed on 2.1.352. The repeats updated; cause unknown |

Seen once in about 15 Claude Code updates on Windows. On Windows the installer claim is one per
account, so a Claude Code and a Codex update block each other.

## Authentication source qualification

`tests/live/test_live_auth_source.py` checks the reported category on a machine
that is signed in with subscriptions. It uses Haiku and `gpt-6-luna` at low
effort and prints only statuses and categories. The chat and configured rows
need a scratch workspace that both CLIs already trust.

```sh
AGENT_SUBPROCESS_CORE_PATH="$PWD/src/core/target/debug/agent-subprocess-core" \
AGENT_SUBPROCESS_LIVE_AUTH_SOURCE=1 \
AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE=/path/to/trusted/workspace \
PYTHONPATH=src/sdks/python/src:tests/live python3 -m unittest -v test_live_auth_source
```

All rows passed on December 23, 2026 on macOS arm64, Linux x86-64 and Windows
x64 with a debug core, Claude Code 2.1.357 and Codex CLI 0.180.0. The Windows
rows ran in a desktop session.

| Row | Claude | Codex |
| --- | --- | --- |
| Inventory | `subscription` | `subscription` |
| Restricted `prompt_only` run | `subscription` | `subscription` |
| Configured run | `subscription` | `subscription` |
| App-only run | `subscription` | Not available |
| Ephemeral app-only session, one turn | `subscription` | Not available |
| Ephemeral chat, one turn | `None`, as documented | `subscription` |

On the same day on macOS, Claude Code 2.1.357 started with a synthetic
`ANTHROPIC_AUTH_TOKEN` and no prompt. Its `initialize` reply still described the
stored subscription and named no token source. Claude chat therefore reports no
category.

API-key accounts, account changes and late contradictions are covered with fake CLIs only.

## Official installer qualification

On December 19, 2026, disposable non-admin x86-64 Linux accounts verified
fresh installs through both bootstrap recipes and an upgrade through the
Codex recipe. The Claude Code upgrade exited zero but left the launcher
pointing to the previous binary. The SDK reports `installer_no_change` for
that outcome. Both Linux recipes used an HTTPS proxy during qualification.

On Windows, the default Restricted policy blocked script files and the
downloader omitted the Internet origin marker. With the marker present,
RemoteSigned also blocked the tested scripts. The PowerShell download steps
ignored `HTTPS_PROXY`. Automated Windows installation was unavailable at that time.

On December 21, 2026, both vendor bootstraps installed successfully on a
lab macOS host (26.6.1 arm64). A non-admin test account started with a clean
login environment, a system-only PATH and neither CLI on PATH. The recipes
used the documented HTTPS bootstrap URLs and redirect allowlists, ran with
null stdin and used the provider's default release channel.

| Provider | Fresh install | Repeat | Recipe cancellation |
| --- | --- | --- | --- |
| Claude Code | Exit zero, native launcher target under the expected versions directory, CLI 2.1.353 | Exit zero, identical binary content | SIGTERM during an active bootstrap, zero group members after 15 ms, installed binary unchanged |
| Codex | Exit zero, native launcher target under the expected standalone releases directory, CLI 0.179.0 | Exit zero, identical binary content | SIGTERM during an active bootstrap, zero group members after 15 ms, installed binary unchanged |

Both SDK calls returned `installer_unavailable` with
`unqualified_platform`. At the time, the core implemented only the Linux
x86-64 recipes. SDK installation remained unqualified on macOS.
The test account stayed signed out and its installer-created files were
removed.

On December 21, 2026, a repeat as the same account with a system-only PATH
confirmed that `list_providers` reported `unqualified_platform` for both
providers and `install_cli` returned `installer_unavailable`, before the
macOS backend was enabled.

### macOS arm64 SDK installer qualification

On December 22, 2026, both providers passed on macOS 26.6.1 arm64 using
candidate `c4e1c5a3` (integrated into dev as `2948137b`). The tests used a
disposable non-admin, signed-out account with a system-only PATH. The
candidate was built with
`AGENT_SUBPROCESS_BUILD_TEST_MACOS_INSTALL=1 cargo build --manifest-path src/core/Cargo.toml -p agent-subprocess-core`.
The passing receipts enable both providers in regular arm64 builds. A regular
release build of the enabling change passed the fresh and repeat rows for
both providers on the same host.

```sh
PYTHONPATH=src/sdks/python/src python3 tests/live/live_install_macos.py fresh \
  --provider claude --core src/core/target/debug/agent-subprocess-core \
  --disposable-account REPLACE_WITH_DISPOSABLE_ACCOUNT
```

Run `fresh` for each provider on a clean account. Use `repeat` for the
same release and confirm `installer_no_change`. Run `update` with an earlier
standalone install in the disposable account after a newer release becomes
available on the default channel. It must change the installed binary,
select it through ordinary discovery and detect the signed-out state. The
Codex row also checks which executable a new login shell selects from a
system-only starting PATH.
Record the candidate revision and version pairs as evidence. Dispose of the
test account after recording the results.

| Provider | Fresh install | No change | Update | Sign-in detection | New login shell |
| --- | --- | --- | --- | --- | --- |
| Claude Code | `installed`, 2.1.354 | `installer_no_change` | `installed`, 2.1.353 to 2.1.354 | `signed_out` in every row | Not applicable |
| Codex | `installed`, 0.179.0 | `installer_no_change` | `installed`, 0.178.0 to 0.179.0 | `signed_out` in every row | Selected the installed Codex in every row |

With the host's Homebrew and npm copies visible, the core reported
`package_managed_installation` for both providers. For the rows above, a
`sandbox-exec` profile hid only those copies and the Codex desktop app
bundle from the test process.

Codex fresh installs succeeded in all five attempts on a stable network,
taking about 21 seconds each. Two earlier fresh attempts returned the typed
`timeout` and left no CLI behind. One coincided with a measured network
outage. The cause of the other is unconfirmed.

The fake installer tests cover download failures, invalid payloads, refused
destinations, deadlines, cancellation and cleanup.

### Windows SDK installer runs

On December 25, 2026, `install_cli` ran on Windows 11 build 26300 x86-64 with PowerShell 5.1 and curl 8.23.0.
The runs used a release core at medium integrity, disposable home folders, and no sign-in or inference. Versions were
Claude Code 2.1.358 and Codex 0.180.0; older installs were 2.1.352 and 0.179.0.

| Case | Result |
| --- | --- |
| Fresh install | Both installed |
| Repeat install (earlier commit) | Both `installer_no_change` |
| Install over the older version | Codex installed. Claude Code: `installer_no_change`, then `update_cli` updated |
| Older copy first in discovery (Codex: earlier commit) | Both `installer_selection_mismatch` with `use_verified_executable` |
| Older CLI held open | Both installed; the held process stayed alive |
| Cancel during download, then install again | Both installed |
| Late cancel over the older version, then install again | Codex installed. Claude Code: `installer_no_change`, then `update_cli` updated |
| Elevated process (earlier commit) | Both `elevated_context`; no process started |
| New sign-in (approximated from the registry) | Claude Code added no `PATH` entry. Codex added its `bin` folder and `where` found it |
| Check and update afterwards | Passed; Codex needed `CODEX_HOME` set for the redirected `USERPROFILE` |

## Host authentication qualification

The offline SDK auth matrix covers missing executables, old and malformed
versions, absent Codex help or RPC responses, fallback from PATH to a
user-local native binary, and explicit overrides. The wire cases exercise
legacy inventory and negotiated facts, including missing, malformed and
unsolicited facts.

S1 verified the installed Codex 0.178.0 App Server schema against the tagged
source. The schema covers the stable handshake, `account/login/start`
for both ChatGPT variants, the matching completion notification,
`account/read` without refresh, `account/login/cancel` with `canceled` and
`notFound`, and `account/logout` without parameters and with an empty
result. Tagged source establishes the approved HTTPS issuer and paths and the
browser callback ports. The browser route stays unavailable because the
provider can cancel another login on the same host when the port is occupied.
[App Server reference](https://learn.chatgpt.com/docs/app-server)
[Tagged account types](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs)
[Tagged callback implementation](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/login/src/server.rs)

Codex 0.179.0 retains the parameterless `account/logout` request and empty
object result. The handler then emits `account/updated` with a null plan
and, when signed out, a null auth mode. The normal logout path can return
success when there is no stored account to remove. The core confirms sign-out
with `account/read`. Fake App Server tests cover immediate and delayed
status updates, an already signed-out profile, invalid replies and a stalled
status read.
[Tagged request](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/common.rs)
[Tagged account types](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs)
[Tagged logout handler](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server/src/request_processors/account_processor.rs)

On 2026-12-18, Codex device sign-in passed live on Linux and macOS, and
sign-out passed on macOS. Codex logout failed on the tested Linux profile
without a Secret Service keyring. The library returned a fixed explanation
for the provider's recognized failure reason.

Live checks from a Linux GUI host covered successful Codex device sign-in
and a sign-in attempt that reached its deadline.

Windows device sign-in and sign-out, successful Linux sign-out with a
working Secret Service keyring, cancellation during a live device sign-in,
and the effect of logout on other signed-in sessions remain unverified.
Use a disposable account and an isolated credential backend or OS identity
for those checks. Use a second session to check the scope of logout.

## Claude host authentication

Local fake-CLI checks cover restricted status, malformed post-logout
status, logout with null handles, and idempotent logout. The Windows and
Linux launchers cross-compile from macOS. Their native tests check direct
handles, terminal restoration, cancellation during launch, and descendant
cleanup. The macOS and Linux tests use a PTY and a fake descendant that
calls `setsid()`. macOS also has an independent process-enumeration test
that runs without a controlling terminal. The Windows tests use an
isolated console for Ctrl+C delivery. The local macOS sandbox denies
opening `/dev/tty`, so the positive PTY cases require a separate host.
Terminal sign-in, account status and sign-out passed live on Linux on
2026-12-18. Live terminal sign-in and logout on macOS and Windows remain
unverified.


### Claude GUI sign-in

On 2026-12-19, the native CLI 2.1.353 completed `claude auth login` with
null standard handles on Linux and Windows. The CLI opened the browser
and exited zero after about 107 seconds on Linux and 136 seconds on
Windows. Fresh status reported an eligible Pro account on both platforms.
Cancellation settled the login child and its observed descendants.
In headless tests the CLI stayed active until the harness stopped it.

The Python SDK passed live GUI sign-in and cancellation checks on Linux and
Windows. No visible console window appeared during the live Windows GUI check.

On 2026-12-20, Claude CLI 2.1.352 completed terminal-free sign-in from an
Aqua session on macOS 26.6.1 arm64 in 15.4 seconds. The default browser
opened and the isolated account passed the status check. Cancellation in
a separate attempt stopped the login process group and closed its callback
listener.

The public Python SDK passed live checks on revision `4643135` with
macOS 26.6.1 arm64 and Claude CLI 2.1.352. The desktop checks used an
administrator's Aqua session and an isolated `CLAUDE_CONFIG_DIR`.

- In Aqua, `gui_sign_in` was available with browser and callback checks
  deferred. In plain SSH, inventory reported `desktop_unavailable`.
  Starting GUI sign-in from SSH emitted a failed `AuthFinished` with
  `auth_terminal_required` after 1.0 seconds, without launching a login
  process.
- GUI sign-in emitted `AuthStarted`, `AuthGuiStarted` and `AuthFinished`
  and returned `succeeded` with `signed_in_eligible`. The isolated
  configuration used a separate Keychain service and no login process
  survived.
- Cancelling immediately after `AuthGuiStarted` returned `cancelled`
  with `signed_out`. The login process group went from one process to zero.
- A Haiku turn through the SDK succeeded using the default store.

The fake CLI cases use synthetic status and do not open a browser.
[Host auth tests](../../tests/sdks/python/test_host_auth.py)

### CLI installation

Live Linux checks covered fresh install, no-change, upgrade, proxy use and
cancellation. Live macOS arm64 SDK checks covered fresh install, no-change,
upgrade and signed-out inventory for both providers. Windows x86-64 has
[live SDK runs](#windows-sdk-installer-runs). Intel macOS uses the `manual_install` remedy.
Explicit executable overrides use `update_override`.
[Installer qualification](#official-installer-qualification)

### Restricted Claude runs on Windows

Live runs from Windows administrator accounts passed with a shared temporary
base that granted write access to other accounts. The checks still reject
grants that allow replacing entries or changing permissions.
[Windows setup](../reference/discovery-and-versions.md#windows-setup)


### Claude auth status and `CLAUDE_CONFIG_DIR`

On December 19, 2026, on macOS with Claude Code 2.1.353, `claude auth status
--json` reported `loggedIn: true` when `CLAUDE_CONFIG_DIR` was unset and
`loggedIn: false` when it was set to `~/.claude`. The native response includes
`configDirectory`, which resolved to `~/.claude`. Claude auth operations
therefore export `CLAUDE_CONFIG_DIR` only for a user-configured store and still
verify the reported `configDirectory`. The fake CLI tests model this
behavior with `result_if_env_set`.

## Authentication route observations

- The recorded live checks cover Codex device sign-in on Linux and macOS, including
  success and timeout from a Linux GUI host.
- Codex sign-out passed on macOS.
- Claude terminal sign-in, status and sign-out passed on Linux.
- Claude GUI sign-in and cancellation passed live on Linux and Windows and in a macOS
  Aqua session.
- An SSH caller on macOS received the terminal sign-in remedy before launch.
- Codex logout failed on the tested Linux profile without a Secret Service keyring.
- The library returned a fixed explanation for the provider's recognized failure reason.
