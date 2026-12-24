# Installers

Supported official CLI installation routes.

## Official CLI installers

- The SDK installation recipes run on Linux x86-64 and macOS arm64.
- Claude Code uses Bash and starts from `https://claude.ai/install.sh` with redirects
  limited to `claude.ai` and `downloads.claude.ai`.
- Codex uses sh and starts from `https://chatgpt.com/codex/install.sh` with redirects
  limited to `chatgpt.com` and `releases.openai.com`.
- Each hop uses HTTPS certificate and hostname validation.
- The core downloads the complete bootstrap to a private directory under the verified
  account home.
- The core checks that the script still has the identity it had at download before
  launching it.
- The recipes use provider checksums for their downstream artifacts.
- Downstream requests run under provider code and the account's authority.

- The core needs a non-elevated user, an account home matching `HOME`, and system copies
  of the interpreter, `curl` and the checksum utility (`sha256sum` on Linux, `shasum` on
  macOS).
- Linux requires curl 8.4 or newer for unknown-length download limits.
- The core passes `http_proxy`, `https_proxy`, `all_proxy`, `no_proxy` and their
  uppercase spellings in the child environment.
- Curl ignores uppercase `HTTP_PROXY` and prefers lowercase when both forms are present.
- Qualification observed `HTTPS_PROXY` on both Linux recipes.
- The installer receives a system PATH and runs with null stdin.
- On macOS, the core passes the account's login shell as `SHELL`.
- The Codex installer may add a PATH entry to `~/.zprofile` for zsh or the startup file
  it uses for the account's other shell.

- The core verifies the native binary reached by the launcher in `~/.local/bin`.
- Claude Code resolves under `~/.local/share/claude/versions` and Codex under
  `~/.codex/packages/standalone/releases`.
- Verification compares binary content and reuses sign-in candidate qualification
  without starting a login.
- Ordinary discovery runs again with the worker's own PATH.

- Windows and Intel macOS offer manual setup.
- Windows qualification found that preserving Internet origin metadata and honoring the
  tested execution policies blocked unattended execution.
- The PowerShell bootstrap steps also failed to use the configured proxy.
- The macOS arm64 backend bounds bootstrap writes through the system Bash.
- When auth discovery selects a package manager installation, inventory and installation
  report `package_managed_installation` with the `manual_install` remedy and setup URL.
- Detection recognizes Homebrew and npm layouts, known pnpm and Volta directories, and
  launchers under `PNPM_HOME` or `VOLTA_HOME/bin`.
- Shims outside those paths may be indistinguishable from ordinary launchers.
- A lower-priority package copy does not block a selected standalone CLI from updating.

- On macOS, the core waits for observed descendants that leave the installer process
  group and refuses to verify the result if they remain live after the cleanup deadline.
- A descendant that reparents before the first observation may evade detection.
- The SDK route requires a passing macOS receipt for each provider.
- [Installer verification](../evidence/accounts.md#official-installer-qualification)
  [Claude Code setup](https://code.claude.com/docs/en/setup) · [Codex CLI
  setup](https://developers.openai.com/codex/cli/)
