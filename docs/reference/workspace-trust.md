# Native trust stores

Look up native trust qualification, store paths and file replacement rules.

## Qualification

| Check | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Codex and Claude native grant/revoke | ✅ | ✅ | ✅ |
| Claude configured deny, allow, deny | ✅ | ✅ | Unverified |

Windows checks covered elevated and filtered tokens. The native CLI confirmed that
a linked checkout inherited and lost trust.
[Trust verification](../verification.md#follow-up-trust-checks-2026-12-18)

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

Run Claude once in this profile so the cache is current. Close it before opening
the maintenance window. The library only sees server policy already delivered
to that cache. The cache file can be absent when the profile receives no
server-managed policy.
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

On Windows, the library uses Claude's forward-slash project key and preserves its case.
It refuses paths whose Unicode spelling would change under Claude's NFC normalization.
Inspect ignores legacy backslash trust entries. Revoke removes trust from the exact
legacy backslash entry.

## Store access and replacement

The process account needs OS access to read the store and acquire the
sidecar lock. The CLI or adapter needs OS access to apply changes.
The adapter follows profile and store symlinks and checks that they still
resolve to the same target before writing. A missing store represents empty
trust state. A confirmed change initializes it through the provider's
writer. Preview and inspection leave the store file absent.

Claude replaces the store in three steps.

1. Stage a file beside the resolved store.
2. Flush its contents.
3. Rename it into place.

On Unix, staging starts with the existing read, write and execute bits, subject to
the umask, or `0600` for a new store. After writing, the adapter reapplies the full
existing mode, including special bits. If `fchmod` returns `ENOTSUP`, `EOPNOTSUPP`, `ENOSYS`, `EINVAL`
or `EPERM`, the replacement retains its creation permissions. Other mode
errors stop the atomic write. The OS assigns ownership, ACLs and labels.
Windows assigns the replacement's owner and permissions. Preview refuses
read-only or delete-locked stores. Windows checks staging and rename access
during apply. The adapter refuses alternate data streams because replacement
would discard them.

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

The private directory for Claude's version check can be under the user's
home, including the default Windows temporary directory. If the selected
temporary directory is inside the workspace or Claude's settings
directory, the operation refuses and identifies the overlap. The version
check also refuses a temporary directory with checkout or Claude project
configuration in its ancestry.
