# Configured-run screening

Check which ordinary configuration sources and settings a configured run accepts.

## What screening covers

| Route or component | Screening |
| --- | --- |
| Configured runs | Enabled on macOS, Linux, Windows |
| Clean and interactive | Unchanged |
| Python | Never reads settings |
| Tests | Private Rust fixtures |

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
A configured folder without links reaches the CLI in the
[spelling of sign-in](discovery-and-versions.md#account-folder).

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

| Ordinary settings | Screening behavior |
| --- | --- |
| Hooks, plugins, statusLine, permissions, editor, compaction, UI | Compatible |
| Non-sensitive sandbox/marketplace settings | Compatible |
| Unknown keys | Refused as `unverified_setting` because routing/auth effects are unverified. Never a malformed-file message |

- Managed masking cannot excuse ordinary refusals.
- Configured allowlist excludes ambient API credentials and `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`.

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

### Failure results

- `unsupported_setting` uses closed labels and fixed remedies.
- No private paths, values, parser excerpts or credentials are returned.
- Existing timeout or cancellation takes precedence.

Codex reuses this screening substrate. Native cross-platform qualification remains separate from private fixtures.

## Codex sources

Codex screening reads ordinary sources in this order:

1. System file:
   - Linux: `/etc/codex/config.toml`.
   - Darwin: `/private/etc/codex/config.toml`.
   - Windows: `OpenAI/Codex/config.toml` under the ProgramData known folder.
   - The `ProgramData` environment variable is not authoritative.
   - Each child gets the Windows drive as `SystemDrive`.
   - A run is refused unless the app's `SystemDrive` names that drive.
2. `CODEX_HOME/config.toml`, or account-home `.codex/config.toml`.
3. Each ancestor `.codex/config.toml`, from the filesystem root to canonical cwd.
4. Workspace `config.toml` and repository-root `.codex/config.toml`, deduplicated.

- Refuse relative roots, aliases, ambiguous Git pointers and missing known-folder resolution.
- Bind resolved store and environment through shared witnesses.

| Source | Screening |
| --- | --- |
| `managed_config.toml`, `requirements.toml`, MDM, enterprise cloud policy | Native managed; never opened, screened or rewritten here |
| Ordinary system `config.toml` | Screened even if managed policy masks values |

## Codex refused settings

Codex refuses the presence of these ordinary keys, even with false or empty values.

| Category | Keys |
| --- | --- |
| Routing | `model_provider`, entire `model_providers` subtree, `openai_base_url`, `chatgpt_base_url` |
| Catalog | `model_catalog_json` |
| Authentication | `cli_auth_credentials_store`, `forced_login_method` |
| Telemetry | `analytics`, `feedback`, `otel` |

### Profile and alias selectors

| Source | Behavior |
| --- | --- |
| Nonempty legacy `profile`/`profiles`, includes, alternate loaders | Refuse without following or enumerating home |
| Codex 0.179.0 legacy `profile` | Rejected at startup |
| Legacy `profiles` tables | No profile activation |
| Current Codex profiles | Separate config file selected with `--profile` |

[Codex configuration reference](https://developers.openai.com/codex/config-reference/)

### Model and effort settings

- Accept string defaults. Explicit caller selections override defaults and effective selections are checked.
- Refuse non-string values.
- Accept unused aliases only when the caller explicitly selects a model absent from every alias map.
- Source-local defaults cannot establish this because another layer can replace them.
- Refuse aliases affecting caller selection, nonempty maps without an explicit model, and malformed maps. Model/tier resolution is unqualified.
- Errors use fixed key labels and remedies, without source text or parser diagnostic.

## Codex parsing and launch

The Rust `toml` parser uses only `std` and `parse`, without serde.

| Phase | Limits |
| --- | --- |
| Bounded lexical pass | 16,384 tokens and punctuation entries; structural nesting including dotted paths and inherited arrays of tables |
| Decoded tree | Depth 32; 16,384 keys/nodes |

Conservative estimates may refuse otherwise valid large or deeply nested files.

The parser refuses:

- Invalid UTF-8 and BOMs
- Duplicate decoded keys
- Repeated or conflicting tables
- Dotted or quoted aliases that redefine keys

Parsing never uses recovery.

### Launch

Screening adds no CLI invocation, including `--print-startup-config`.

1. Bind the screened store.
2. Recheck sources immediately before App Server startup.
3. Launch `app-server --listen stdio:// --strict-config` without `--profile`.

Deprecated `-c` pins are the set qualified in stage A for Codex 0.178.0.
Older installations are refused before launch. Screening does not certify these pins.

[Providers](support-table.md#feature-support) · [Tagged Codex loader](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/config/src/loader/mod.rs).

## Ordinary preferences and validation

Darwin uses the fixed `/private/etc/codex` spelling after checking the root-owned
OS `/etc -> private/etc` mapping. User roots, child directories and files retain
all existing alias refusals. The macOS CI test reads the real system source path,
including its absent state, without creating system files.

### Claude settings

Claude retains the compatible-name registry and ordinary nested freedom.
Strict validation applies only to settings used by library guarantees:

| Setting | Validation |
| --- | --- |
| `env` | Exact allowlist below |
| `model` | Model checks |
| Top-level and per-model `effortLevel` | `low`, `medium`, `high`, `xhigh` |
| Top-level and per-model `maxEffortLevel` | Also `max` (no cap) |
| `permissions.defaultMode`, `switchModelsOnFlag` | Strict validation |
| Routing/auth | Existing refusals |

### Native settings and permission rules

- Native permission rules are trusted within the opted-in CLI setup.
- Library does not parse or screen `permissions.allow`, `ask` or `deny` syntax.
- ⚠️ Claude skips malformed rules, including malformed deny rules, during normal noninteractive use. A skipped rule provides no restriction.
- Native rule omission is no library guarantee.
- Hooks, UI settings, marketplaces and sandbox filesystem preferences keep native interpretation and validation, including omission of malformed entries.
- Missing native effort stays unknown, never an attested requested value.

[Noninteractive settings behavior](https://code.claude.com/docs/en/settings#broken-settings-in-a--p-run).

<a id="effort-caps"></a>

### Claude effort caps

An explicit Claude effort above an applicable ordinary cap refuses before launch.
The error names `maxEffortLevel` or `modelSettings.maxEffortLevel`.

| Cap or selector | Rule |
| --- | --- |
| Resolved per-model cap | Replaces source's global cap, including `max` exemption |
| Known distinct model family/version | Ignore cap |
| Plain word such as `sonnet` or a new one | Its own family; a word that starts the other one stays related |
| `default`, `best`, `opusplan` | Name no model: every cap applies |
| Ambiguous selection/matching version | Refuse |
| Canonical IDs, dated snapshots, suffixes such as `[1m]` | Match |
| Bare family alias | Cannot prove version-specific exemption |

- Check each source independently. An exemption cannot mask another source's cap.
- Check managed file caps too.
- Missing native effort cannot excuse a demonstrated cap conflict.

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

- Boolean spellings are case-insensitive: `1/0`, `true/false`, `yes/no`, `on/off`.
- Unknown keys, even empty values, refuse with a bounded escaped key name and no value.
- Endpoint, credential, permission, sandbox, proxy, loader and other telemetry variables remain refused.
- `CLAUDE_CODE_EFFORT_LEVEL` refuses because it can outrank explicit effort.

[Environment reference](https://code.claude.com/docs/en/env-vars).

### Run overlay

The core-owned Claude `--settings` overlay preserves main-run lifecycle and model checks without changing user settings files.

| Feature | Behavior |
| --- | --- |
| Agent teams | Disabled; init team tools refuse |
| Automatic main-model switching | Disabled |
| Ordinary permissions, hooks, native memory | Remain loaded |

Fully enabled agent teams require separate qualification.
Claude Code 2.1.348 received both disabled settings and exposed no team tools.

[Settings precedence](https://code.claude.com/docs/en/settings) · [Agent teams](https://code.claude.com/docs/en/agent-teams).

### Codex settings

| Preference or check | Behavior |
| --- | --- |
| `service_tier` | Accept string; use native account preferences |
| thread/start and turn/start | Omit tier override |
| Configured attestation | Accept null or bounded native tier string, while verifying subscription provider |
| Fast/ultrafast flags | Accept Booleans; pin false for run |

⚠️ Service tiers do not imply an included-only spending cap.

[Configuration reference](https://developers.openai.com/codex/config-reference/).
