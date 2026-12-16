# Configured-run screening

Configured runs are enabled on Linux and Windows; macOS awaits a live run.
Private Rust fixtures exercise screening.
Python never reads settings; clean/interactive routes are unchanged. Use only a
trusted setup/workspace: hooks, plugins and MCP processes are unconfined consented code.
Plain marketplace download URLs (including aliases and inline archive URLs) are
allowed plugin sources: they route no prompts or credentials. Marketplace headers,
auth helpers, env and args remain refused.
They can write or send data during startup; denial or cancellation cannot undo it.
Native managed policy wins and is never read or refused by the ordinary scanner.
Admin telemetry is outside the library telemetry promise. Activation still needs native account, provider, model and tier qualification.
Account-configured overage and credits can incur charges, including mid-turn;
the library promises no included-only spending cap. API-key and other-provider
routes remain refused.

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
timeout/cancellation takes precedence. Codex reuses this substrate. Native cross-platform qualification remains
separate from these private fixtures.


Codex screening reads ordinary sources in this order:

1. Unix `/etc/codex/config.toml`, or `OpenAI/Codex/config.toml` under the Windows
   ProgramData known folder. The `ProgramData` environment variable is not authoritative.
2. `CODEX_HOME/config.toml`, or account-home `.codex/config.toml`.
3. Each ancestor `.codex/config.toml`, from the filesystem root to canonical cwd.
4. Workspace `config.toml` and repository-root `.codex/config.toml`, deduplicated.

Relative roots, aliases, ambiguous Git pointers and missing known-folder resolution
refuse. The resolved store and environment remain bound through the shared witnesses.
`managed_config.toml`, `requirements.toml`, MDM and enterprise cloud policy are
native managed sources and are never opened, screened or rewritten here. Ordinary
system `config.toml` is screened even when managed policy masks its values.

Codex refuses ordinary `model_provider`, `model_providers` (the whole subtree),
`openai_base_url`, `chatgpt_base_url`, `model_catalog_json`,
`cli_auth_credentials_store`, `forced_login_method`, `service_tier`, `analytics`,
`feedback`, `otel`, `features.fast_mode` and `features.ultrafast_mode`. Presence
is enough, including false or empty values. Nonempty `profile`/`profiles`, includes
and alternate loader selectors refuse without following them or enumerating home.
Model and effort defaults are allowed when compatible with the caller's explicit
selection; conflicting or non-string values refuse. Unused model aliases are
allowed only when the caller explicitly selects a model absent from every alias
map. Source-local defaults cannot establish this because another layer can replace
them. Aliases affecting the caller's selection, nonempty maps without an explicit
caller model, and malformed maps refuse because model/tier resolution is unqualified.
Errors use fixed key labels and remedies, never the source text or parser diagnostic.

The Rust `toml` parser uses only `std` and `parse`, without serde. Before parsing,
a bounded lexical pass charges tokens and punctuation against 16,384 entries and
limits structural nesting, including dotted paths and inherited arrays of tables.
These conservative estimates may refuse otherwise valid large or deeply nested
files. Decoded trees must also fit depth 32 and 16,384 keys/nodes. Invalid UTF-8,
BOMs, duplicate decoded keys, repeated/conflicting tables and dotted/quoted aliases
that redefine a key refuse. Parsing never uses recovery.

Screening adds no CLI invocation and never invokes `--print-startup-config`. The
private configured adapter launches `app-server --listen stdio:// --strict-config`
without `--profile`, binds the screened store and rechecks these sources right
before the App Server starts. Its deprecated `-c` pins are the set qualified in
stage A for Codex 0.178.0, so older installations are refused before launch;
screening does not certify those pins. See [providers](providers.md).
[Tagged Codex loader](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/config/src/loader/mod.rs).
