# Native trust stores

Look up native trust qualification, store paths and file replacement rules.

## Qualification

| Check | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Codex and Claude native grant/revoke | ✅ | ✅ | ✅ |
| Claude configured deny, allow, deny | ✅ | ✅ | Unverified |

Windows checks covered elevated and filtered tokens. The native CLI confirmed that
a linked checkout inherited and lost trust.
[Trust verification](../evidence/trust.md#follow-up-trust-checks-2026-12-18)

## Store paths

| Provider | Minimum version | Store |
| --- | --- | --- |
| Codex | 0.178.0 | `config.toml` in default profile or absolute `CODEX_HOME` |
| Claude Code | 2.1.351 | Home `.claude.json` or absolute `CLAUDE_CONFIG_DIR` |

Each eligible build must also pass runtime store, policy and readback checks.
Managed policy takes precedence.

### Claude policy

Claude trust maintenance checks these sources:

- System policy files.
- macOS managed preferences or Windows registry policy, where applicable.
- The profile's local server-managed settings cache.

1. Run Claude once in this profile to make the cache current.
2. Close it before opening the maintenance window.

The library sees only server policy already delivered to that cache.
The cache may be absent when no server-managed policy is received.

[Claude managed settings](https://code.claude.com/docs/en/managed-settings)

### Codex profile

- App Server startup may create ancillary files, even during preview or inspection.
- Trust-store verification covers `config.toml`. The host maintenance window covers
  the entire profile.
- Codex checks the parent and sibling directories for trust changes.
  Use a workspace parent with at most 128 entries and 31 sibling directories.

## Changes to store content

- Codex deletes project tables that contain only trust on revoke.
  Move comments attached to the trust entry or those tables before preview.
- Claude revoke removes the trust field and keeps the project entry, even if it becomes empty.
- When grant adds trust to an existing Claude project entry, revoke restores its original
  bytes if no other edits intervene.
- Trust edits preserve the order, whitespace and final newline of unrelated content.

### Windows project keys

| Path or operation | Rule |
| --- | --- |
| Native key | Claude forward slashes; preserve case |
| Unicode spelling changed by Claude NFC normalization | Refuse |
| Inspect legacy backslash key | Ignore |
| Revoke legacy backslash key | Remove trust from exact entry |

## Store access and replacement

| Actor | Required OS access |
| --- | --- |
| Process account | Read store and acquire sidecar lock |
| CLI or adapter | Apply changes |

The adapter follows profile and store symlinks. Before writing, it checks that the targets still resolve identically.

| Missing store | Effect |
| --- | --- |
| Inspect or preview | Empty trust state; file stays absent |
| Confirmed change | Initialize via provider writer |

Claude replaces the store in three steps.

1. Stage a file beside the resolved store.
2. Flush its contents.
3. Rename it into place.

| Unix replacement step | Permissions |
| --- | --- |
| Stage existing store | Existing read, write and execute bits, subject to umask |
| Stage new store | `0600` |
| After writing | Reapply full existing mode, including special bits |
| `fchmod`: `ENOTSUP`, `EOPNOTSUPP`, `ENOSYS`, `EINVAL`, `EPERM` | Retain creation permissions |
| Other mode errors | Stop atomic write |

The OS assigns ownership, ACLs and labels.

### Windows replacement

- Windows assigns replacement owner and permissions.
- Preview refuses read-only or delete-locked stores.
- Apply checks staging and rename access.
- The adapter refuses alternate data streams because replacement would discard them.

## Windows replacement evidence

Windows live qualification on dev revision `0d4f2c2` passed with elevated
and filtered tokens and covered an Administrators-owned store. Claude Code's
native trust check reported trusted after grant and untrusted after revoke.

[Claude Code 2.1.352 package](https://registry.npmjs.org/@anthropic-ai%2fclaude-code/2.1.352)
[Codex config writer](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/utils/path-utils/src/lib.rs#L86)

## Hard links

A replacement updates the selected store path. Other hard links retain the
previous file. The SDK sets `report.splits_hard_links` when a preview
proposes this split or a verified change completes it.

## Temporary directory

| Claude version-check temporary directory | Result |
| --- | --- |
| Under user home, including default Windows temp | Can be used |
| Inside workspace or Claude settings directory | Refuse and identify overlap |
| Checkout or Claude project configuration in ancestry | Refuse |

## Workspace trust operations

- The Python client exposes `inspect_workspace_trust()`, `grant_workspace_trust()`, and
  `revoke_workspace_trust()`.
- Each takes a provider, an absolute folder, and `maintenance_window=True`.
- The caller must enforce the maintenance window.
- For a grant or revoke, request a preview with `dry_run=True`.
- Applying the change requires explicit `consent=True` and the current preview token for
  that action and folder.

- A `WorkspaceTrustResult` reports the mutation state and helper state separately.
- On failure, `WorkspaceTrustError.result` carries those states.
- The core enables native trust operations for Codex and Claude Code on Linux, macOS and
  Windows.
- Preview reports can include `preview_note` with a limitation to show the user.
- `splits_hard_links` is true when a preview proposes or a verified change completes a
  replacement that leaves other hard links pointing at the old file.
- The report omits internal staging details.
- [Integration guide](../guides/workspace-trust.md#maintain-native-workspace-trust)
