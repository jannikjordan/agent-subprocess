# Configured-run screening

Check which ordinary configuration sources and settings a configured run accepts.

## What screening covers

Configured runs are enabled on macOS, Linux and Windows. Private Rust fixtures
exercise screening. Python never reads settings. Clean and interactive routes
are unchanged.

- ⚠️ Use only a trusted setup and workspace. Hooks, plugins and MCP processes
  are unconfined consented code.
- They can write or send data during startup. Denial or cancellation cannot undo it.
- Native managed policy wins. The ordinary scanner never reads or refuses it.
- Admin telemetry is outside the library telemetry promise.
- Activation still requires native account, provider, model and tier qualification.
- Account-configured overage and credits can incur charges, including mid-turn.
  The library promises no included-only spending cap.
- API-key and other-provider routes remain refused.

Plain marketplace download URLs are allowed plugin sources, including aliases
and inline archive URLs. They route no prompts or credentials. Marketplace
headers, auth helpers, env and args remain refused.

## Claude sources

Screen in this order, deduplicating canonical paths.

| Order | Source |
| --- | --- |
| 1 | User `CLAUDE_CONFIG_DIR/settings.json` or account-home `.claude/settings.json` |
| 2 | Workspace `.claude/settings.json` |
| 3 | Local `.claude/settings.local.json` at workspace, Git root and main checkout |

Relative roots and ambiguous Git/worktree pointers refuse. No Git process starts.

Claude Code resolves `active_config` and `configs/<profile>.json` in its
Anthropic configuration directory. The scanner leaves those files unopened and
reports no selector contents. The allowlisted environment preserves
`ANTHROPIC_CONFIG_DIR`, `ANTHROPIC_PROFILE`, `XDG_CONFIG_HOME` and Windows `APPDATA`.

Restricted Claude runs use a private directory for automatic profile discovery.
The `workspace_read` tools can still read selector files inside the allowed workspace.
[Profile resolution](https://platform.claude.com/docs/en/manage-claude/wif-reference#profile-configuration-file)

## Claude refused settings

The ordered `REFUSED` registry covers auth/provider helpers, login controls,
model overrides, telemetry and `processWrapper`. `env` uses the exact allowlist below;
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

## Shared screening limits

| Resource | Limit |
| --- | --- |
| Ancestors | 128 |
| Paths | 256 |
| File size | 1 MiB |
| Total size | 8 MiB |
| JSON depth | 32 |
| Nodes/keys | 16,384 |
| Time | Run deadline |

Reject duplicate decoded keys, encoding/parse/type errors, nonregular files,
links/reparse points and unresolved directory aliases.

- Bind handle identity, metadata, SHA-256, directories and absent paths.
- Recheck before children, after attestation, before prompts and on a 100 ms watch.
  Use blocking workers, delayed missed ticks and explicit yields.
- Observed file, root or environment drift stops the tree. Await cleanup and refuse
  without replay.
- ⚠️ This detects changes. It provides no atomic snapshot or isolation from
  a malicious concurrent writer. Cloud/MDM changes need separate qualification.

### Linux Codex mount points

Configured Codex runs accept one change: an absent `.git` or source folder such
as `.codex` becomes a real, empty folder. Codex's sandbox creates these as mount
points during commands and removes them afterwards.

The first entry inside, a link or a file with that name still stops the run.
Removing a folder that existed at startup also stops the run, even an empty one.
See [configured runs](configured-run-behavior.md#codex-sandbox-folders-on-linux).

Existing `unsupported_setting` results use closed labels and fixed remedies.
They return no private paths, values, parser excerpts or credentials.
Existing timeout or cancellation takes precedence. Codex reuses this substrate.
Native cross-platform qualification remains separate from these private fixtures.

## Codex sources

Codex screening reads ordinary sources in this order:

1. Linux `/etc/codex/config.toml`, Darwin `/private/etc/codex/config.toml`, or `OpenAI/Codex/config.toml` under the Windows
   ProgramData known folder. The `ProgramData` environment variable is not authoritative.
2. `CODEX_HOME/config.toml`, or account-home `.codex/config.toml`.
3. Each ancestor `.codex/config.toml`, from the filesystem root to canonical cwd.
4. Workspace `config.toml` and repository-root `.codex/config.toml`, deduplicated.

Relative roots, aliases, ambiguous Git pointers and missing known-folder resolution
refuse. The resolved store and environment remain bound through the shared witnesses.
`managed_config.toml`, `requirements.toml`, MDM and enterprise cloud policy are
native managed sources and are never opened, screened or rewritten here. Ordinary
system `config.toml` is screened even when managed policy masks its values.

## Codex refused settings

Codex refuses the presence of these ordinary keys, even with false or empty values.

| Category | Keys |
| --- | --- |
| Routing | `model_provider`, entire `model_providers` subtree, `openai_base_url`, `chatgpt_base_url` |
| Catalog | `model_catalog_json` |
| Authentication | `cli_auth_credentials_store`, `forced_login_method` |
| Telemetry | `analytics`, `feedback`, `otel` |
 Nonempty legacy `profile`/`profiles`
entries, includes and alternate loader selectors refuse without following them
or enumerating home. Codex 0.179.0 rejects the legacy `profile` selector at
startup. Its legacy `profiles` tables do not activate a profile. Current Codex
profiles use a separate config file selected with `--profile`.
[Codex configuration reference](https://developers.openai.com/codex/config-reference/)
String model and effort defaults are accepted; explicit caller selections override
them and effective selections are checked. Non-string values refuse. Unused model aliases are
allowed only when the caller explicitly selects a model absent from every alias
map. Source-local defaults cannot establish this because another layer can replace
them. Aliases affecting the caller's selection, nonempty maps without an explicit
caller model, and malformed maps refuse because model/tier resolution is unqualified.
Errors use fixed key labels and remedies, never the source text or parser diagnostic.

## Codex parsing and launch

The Rust `toml` parser uses only `std` and `parse`, without serde. Before parsing,
a bounded lexical pass charges tokens and punctuation against 16,384 entries and
limits structural nesting, including dotted paths and inherited arrays of tables.
These conservative estimates may refuse otherwise valid large or deeply nested
files. Decoded trees must also fit depth 32 and 16,384 keys/nodes. Invalid UTF-8,
BOMs, duplicate decoded keys, repeated/conflicting tables and dotted/quoted aliases
that redefine a key refuse. Parsing never uses recovery.

Screening adds no CLI invocation and never invokes `--print-startup-config`. The
configured adapter launches `app-server --listen stdio:// --strict-config`
without `--profile`, binds the screened store and rechecks these sources right
before the App Server starts. Its deprecated `-c` pins are the set qualified in
stage A for Codex 0.178.0, so older installations are refused before launch;
screening does not certify those pins. See [providers](../providers.md).
[Tagged Codex loader](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/config/src/loader/mod.rs).

## Ordinary preferences and validation

Darwin uses the fixed `/private/etc/codex` spelling after checking the root-owned
OS `/etc -> private/etc` mapping. User roots, child directories and files retain
all existing alias refusals. The macOS CI test reads the real system source path,
including its absent state, without creating system files.

### Claude settings

Claude retains the compatible-name registry and its ordinary nested freedom.
Strict validation is limited to settings used by the library's guarantees:
`env`, `model`, top-level and per-model `effortLevel`/`maxEffortLevel`,
`permissions.defaultMode`, `switchModelsOnFlag` and the existing routing/auth
refusals. `effortLevel` accepts `low`, `medium`, `high` and `xhigh`;
`max` is accepted only for caps, where it means no cap.

Native permission rules are trusted as part of the opted-in CLI setup. The
library does not parse or screen `permissions.allow`, `ask` or `deny` rule syntax.
Claude skips malformed native rules, including malformed deny rules, as its
normal noninteractive behavior. Such a skipped rule does not provide a
restriction. Native rule omission is not a library guarantee. Hooks, UI settings,
marketplaces and sandbox filesystem preferences keep their native interpretation
and validation, including native omissions of malformed entries. See
[noninteractive settings behavior](https://code.claude.com/docs/en/settings#broken-settings-in-a--p-run).
Missing native effort remains unknown, never an attested requested value.

An explicit Claude effort above an applicable ordinary cap refuses before launch,
naming `maxEffortLevel` or `modelSettings.maxEffortLevel`. A resolved per-model
cap replaces that source's global cap, including a `max` exemption. Caps for a
known distinct model family or version are ignored. Alias resolution is
conservative only when the selected model or matching version is ambiguous.
Canonical IDs, dated snapshots and the documented `[1m]` suffix are matched;
a bare family alias cannot prove which version-specific exemption applies.
Each source is checked independently, so an exemption in one source cannot
mask another source's cap. Managed file caps are checked too. A missing native
effort field cannot excuse a demonstrated cap conflict.

### Claude environment

Claude `env` accepts only string values for these exact names:

| Name | Accepted value |
| --- | --- |
| CLAUDE_CODE_DISABLE_TERMINAL_TITLE | Boolean spelling |
| CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS | Boolean spelling, overridden to `0` |
| DO_NOT_TRACK | True Boolean spelling |
| DISABLE_TELEMETRY | Any nonempty string |
| DISABLE_ERROR_REPORTING | Any nonempty string |
| CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC | Any nonempty string |

Boolean spellings are case-insensitive `1/0`, `true/false`, `yes/no`, `on/off`.
Unknown env keys, including empty values, refuse with a bounded escaped key name
and no value. Endpoint, credential, permission, sandbox, proxy, loader and other
telemetry variables remain refused. `CLAUDE_CODE_EFFORT_LEVEL` refuses because
it can outrank the explicit effort flag. See the [environment reference](https://code.claude.com/docs/en/env-vars).

A core-owned Claude `--settings` overlay disables agent teams and automatic
main-model switching for this operation. Init team tools refuse. This preserves
main-run lifecycle and model checks without changing the user's settings files.
Fully enabled agent teams require separate qualification. Ordinary permissions,
hooks and native memory remain loaded. On Claude Code 2.1.348, the configured run received the overlay
(agent teams off, model switching off) and exposed no team tools. [Settings precedence](https://code.claude.com/docs/en/settings),
[agent teams](https://code.claude.com/docs/en/agent-teams).

### Codex settings

Codex accepts string `service_tier` preferences. Both thread/start and turn/start
omit a tier override, and configured attestation accepts null or a bounded native
tier string while still verifying the subscription provider. Fast/ultrafast
capability flags are accepted as Booleans but pinned false for the run. Service
tiers follow native account preferences and do not imply an included-only
spending cap. [Configuration reference](https://developers.openai.com/codex/config-reference/).
