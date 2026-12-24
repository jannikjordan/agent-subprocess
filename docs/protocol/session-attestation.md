# Session attestation

Core checks for provider store location, effective mode and workspace.

## Codex store location

- Codex session open requires the SQLite directory to resolve within the claimed
  `CODEX_HOME`.
- The core checks managed requirements, the effective `sqlite_home` setting and the
  child environment before opening or resuming a thread.
- An external or unverifiable directory returns `unsupported_setting`.
- Keep the SQLite configuration stable while the App Server starts.
- Codex opens its thread store at launch, and its configuration RPCs read the current
  settings.

## Mode attestation

- The first `session` event reports the native session ID once known, the mode, model,
  workspace and title.
- `state` is `attested` once the core has checked the provider's mode and workspace.
- Codex reports these in the thread response.
- Claude sessions may start in `awaiting_attestation` until the first turn's
  `system/init`.

- The Claude adapter routes host prompts over stdio in both opt-in modes.
- `auto_review` requires `auto` and `full_access` requires `bypassPermissions` in
  `initialize.response.current_permission_mode` before the first user frame.
- Every explicit resume and mode-change reopen requires a matching initialize mode,
  including legacy modes.
- Claude may omit this field only on a fresh legacy session.
- The core checks mode, workspace and native ID in `system/init`.
- A valid pre-prompt report pins the ID and acquires the writer claim before any user
  frame.
- For resumes, reopens and opt-in modes, the core waits for the first turn's
  `system/init` before exposing approvals.
- It also checks mode reports in later `system/status` messages.
- On drift the core stops grants and turns, denies pending and arriving approvals while
  writable, and interrupts and drains to `unsupported_setting`.
- On mode drift, an active turn ends as `failed` with `unsupported_setting`.
- A startup hook or native tool may already have run by the time the core sees a
  mismatch.
- A later `session` event reports attestation or reopen.

