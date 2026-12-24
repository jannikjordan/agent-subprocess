# Session writer claims

Coordinate native session writers and recover from claim setup failures.

- The core claims a native session before launching a persistent resume.
- Interactive sessions use the same claim on resume and take it as soon as the provider
  has created the store and reported a fresh native ID.
- A resume of a missing store returns `session_not_found`.
- A conflicting library operation finishes with `session_busy`.
- The core releases the claim after provider cleanup and before it sends `finished`,
  even when the operation fails.

## Claim identity

- The key hashes the provider, the store directory's filesystem identity and the native
  ID.
- The core uses the device and inode on POSIX and the volume serial number and file
  index on Windows.
- The store comes from the effective launch environment.
- Claude uses `CLAUDE_CONFIG_DIR` or `.claude` in its default home.
- Codex uses `CODEX_HOME` or `.codex` in its default home.
- Restricted launches omit the store overrides and use the provider's default.
- Aliases that resolve to the same store compete for the same claim.

## Lock files

Empty lock files stay in the OS account's claim directory.

| OS | Directory |
| --- | --- |
| macOS | `Library/Application Support/agent-subprocess/claims` under account home |
| Linux | `.agent-subprocess/claims` under account home |
| Windows | `agent-subprocess\claims` under Local AppData known folder |

- The core takes an exclusive, non-blocking OS lock on the file.
- POSIX claim directories and files use modes 0700 and 0600.
- The core refuses symbolic links and writable ancestors outside the account's control.
- On macOS, extended ACLs may contain deny entries only.
- On Windows, the claim directory under Local AppData must be on a directly mounted
  local fixed drive.
- A substituted or remote drive returns `core_error` before the claim directory is
  opened or created.
- The core checks ancestry from the volume root, rejects reparse points and requires an
  owner-only lock file DACL.
- The default Windows system directories may grant permission to add a subdirectory,
  which does not permit replacing a verified child.
- A store resolution or writer claim setup failure returns `core_error`.

## Linux ownership and repair

- On Linux, the account home comes from the OS user database, ignoring `HOME` and XDG
  overrides.
- Ancestry is verified from `/`: directories must belong to root or the account and must
  not allow group/world writes, including the POSIX ACL mask.
- Both `.agent-subprocess` and `claims` must be account-owned 0700 directories; empty
  lock files must be account-owned 0600 regular files.
- Existing directories are never chmodded.
- A group-writable home or ancestor still fails.
- For `core_error`, stop library operations, then have the account owner or
  administrator repair ownership, permissions or symlinks.
- Do not remove or replace lock files while any library operation may be active.

## Linux upgrades and rollback

- Linux upgrade and rollback across this location change require stopping all library
  operations for the account, including fresh interactive sessions, and switching all
  callers together.
- Versions 0.5.0 and 0.5.1 use the old `.local/state/agent-subprocess/claims` location.
- The core does not inspect, copy, rename or delete legacy locks.
- Empty files need no transfer; provider stores and native session IDs are unchanged, so
  previous sessions can resume.
- Concurrent old and new cores do not coordinate.
- A rolling upgrade is unsupported.
- NFS homes assume trusted administration and working OS file locking (`flock`); there
  is no cross-host coordination guarantee.

Claims coordinate library processes running as the same OS user. Native
CLI writers and writers under other OS accounts are outside this lock.
