# Configured-run screening (unavailable)

Configured runs stay disabled; private Rust fixtures exercise screening.
Python never reads settings; clean/interactive routes are unchanged. Use only a
trusted setup/workspace: hooks, plugins and MCP processes are unconfined consented code.
Plain marketplace download URLs (including aliases and inline archive URLs) are
allowed plugin sources: they route no prompts or credentials. Marketplace headers,
auth helpers, env and args remain refused.
They can write or send data during startup; denial or cancellation cannot undo it.
Native managed policy wins and is never read or refused by the ordinary scanner.
Admin telemetry is outside the library telemetry promise. Activation still needs
native qualification and subscription-only, no-extra-spend enforcement proof.

Screen in order, deduplicating canonical paths: user `CLAUDE_CONFIG_DIR/settings.json`
(or account-home `.claude/settings.json`), project workspace `.claude/settings.json`,
then local `.claude/settings.local.json` at workspace, Git root and main checkout.
Relative roots and ambiguous Git/worktree pointers refuse; no Git process starts.
First refuse federation selector presence without reading contents: account-home
`.config/anthropic/{active_config,configs/default.json}`, or `Anthropic` under the
account Roaming AppData known folder on Windows. Fixtures never inspect real home.

The ordered `REFUSED` registry covers auth/provider helpers, login controls,
model overrides, telemetry and `processWrapper`. `env` must be absent/an empty object;
`fastMode` absent/false. Profile/include/redirection keys use the unverified-source
remedy. Slash patterns match keys/array entries: `*` one, `**` any depth, `|` alternatives:

- `sandbox.credentials`: all credential masking/substitution settings.
- `sandbox.network.routing`: proxy ports and TLS termination, including CA keys.
- `pluginConfigs.*.options.*` and `pluginConfigs.*.mcpServers.*`: arbitrary plugin
  substitutions are unqualified, including endpoint, URL, token and helper options.
- `marketplace.auth`: headers, headersHelper, command, args or env anywhere in
  marketplace entries, including inline archives and canonical/alias source lists.
- `mcpServers.*.auth`: endpoint URLs, headers, auth helpers, env and OAuth fields.
- `ssh.*.routing`: SSH identity files, hosts and host-producing commands.

Hooks, plugins, statusLine, permissions, editor, compaction, UI and non-sensitive
sandbox/marketplace settings remain compatible. Unknown keys use `unverified_setting`
for unverified routing/auth effects, never malformed-file messages. Managed masking
cannot excuse ordinary refusals; the configured allowlist excludes ambient API
credentials and `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`.
[Reference](https://code.claude.com/docs/en/settings-reference), [precedence](https://code.claude.com/docs/en/settings)
and [environment](https://code.claude.com/docs/en/env-vars) checked 2026-12-16, with no provider launches.

Limits: 128 ancestors, 256 paths, 1 MiB/file, 8 MiB total, JSON depth 32, 16,384
nodes/keys and the deadline. Reject duplicate decoded keys, encoding/parse/type
errors, nonregular files, links/reparse points and unresolved directory aliases.
Bind handle identity, metadata, SHA-256, directories and absent paths. Recheck
before children, after attestation, before prompts and on a 100 ms watch, with
blocking workers, delayed missed ticks and explicit yields.
Observed file/root/environment drift stops the tree, awaits cleanup and refuses
without replay. This detects changes, not an atomic snapshot or isolation from a
malicious concurrent writer. Cloud/MDM changes need separate qualification.
Existing `unsupported_setting` results use closed labels and fixed remedies;
no private paths, values, parser excerpts or credentials are returned. Existing
timeout/cancellation takes precedence. Codex can reuse the substrate; its parser
and native cross-platform qualification remain outside this bundle.
