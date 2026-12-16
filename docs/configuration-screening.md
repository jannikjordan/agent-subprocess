# Configured-run screening (unavailable)

Configured one-shot runs stay disabled. Private Rust fixtures exercise screening;
Python does not read settings. Clean and interactive routes are unchanged.
Use only a setup and workspace you trust to run code as the worker. Hooks,
plugins and MCP processes are consented code the library does not confine.
They can write or send data during startup; denial or cancellation cannot undo it.
Native managed policy wins and is never read or refused by the ordinary scanner.
Admin telemetry is outside the library telemetry promise. Activation still needs
native qualification and subscription-only, no-extra-spend enforcement proof.

Screen separately, with canonical-path deduplication: (1) `CLAUDE_CONFIG_DIR/settings.json`,
otherwise account-home `.claude/settings.json` (`user`); (2) workspace
`.claude/settings.json` (`project`); (3) workspace, (4) resolved Git-root and
(5) main-checkout `.claude/settings.local.json` (`local`). Relative roots and
ambiguous Git/worktree pointers refuse. No Git process is started.
Before settings, refuse federation selector presence without reading contents:
account-home `.config/anthropic/active_config` and `configs/default.json`, or
`Anthropic` under the account Roaming AppData known folder on Windows.
Private fixtures supply resolved account folders and never inspect real home.

The ordered `REFUSED` registry in `screen/claude.rs` covers auth/provider helpers,
login controls, model overrides, telemetry and `processWrapper`. `env` must be
absent or an empty object; `fastMode` must be absent or literal false. Profile,
include and configuration-redirection keys have the unverified-source remedy.
Nested slash patterns explicitly match map keys and array entries: `*` is one
entry, `**` any depth and `|` alternatives. Their closed refusal labels cover:

- `sandbox.credentials`: all credential masking/substitution settings.
- `sandbox.network.routing`: proxy ports and TLS termination, including CA keys.
- `pluginConfigs.*.options.*` and `pluginConfigs.*.mcpServers.*`: arbitrary plugin
  substitutions are unqualified, including endpoint, URL, token and helper options.
- `marketplace.auth`: headers, headersHelper, command, args or env anywhere in
  marketplace entries, including inline archives and canonical/alias source lists.
- `mcpServers.*.auth`: endpoint URLs, headers, auth helpers, env and OAuth fields.
- `ssh.*.routing`: SSH identity files, hosts and host-producing commands.

Hooks, enabled/append/prepend plugins, statusLine, permissions, editor, compaction,
UI and non-sensitive sandbox/marketplace settings remain compatible. Unknown
settings use the constant `unverified_setting` remedy for unverified routing/auth
effects, never a malformed-file message. Managed masking cannot excuse an ordinary
refusal. The configured allowlist omits ambient API credentials and
`CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`, preserving managed authority.
[Settings reference](https://code.claude.com/docs/en/settings-reference),
[precedence](https://code.claude.com/docs/en/settings) and
[environment](https://code.claude.com/docs/en/env-vars) checked 2026-12-16;
no installed provider CLI was launched.

Limits: 128 ancestors, 256 candidate paths, 1 MiB/file, 8 MiB total, JSON depth 32,
16,384 parsed nodes/keys and the operation deadline. Reject duplicate decoded keys
at every depth, encoding/parse/type errors, nonregular files, links/reparse points
and unresolved directory aliases. Bind open-handle identity, metadata, SHA-256,
directory identities and absent paths. Recheck before each child, after attestation,
before the first prompt and on a 100 ms watch. Blocking workers perform watch I/O
and hashing; delayed missed ticks and explicit yields preserve lifecycle progress.
Observed file/root/environment drift stops the tree, awaits cleanup and refuses
without replay. This detects changes, not an atomic snapshot or isolation from a
malicious concurrent writer. Cloud/MDM changes need separate qualification.
Existing `unsupported_setting` results use closed labels and fixed remedies;
no private paths, values, parser excerpts or credentials are returned. Existing
timeout/cancellation takes precedence. Codex can reuse the substrate; its parser
and native cross-platform qualification remain outside this bundle.
