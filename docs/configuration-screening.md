# Configured-run screening (unavailable)

Configured one-shot runs remain disabled. The Rust test fixtures exercise
ordinary-source screening without changing interactive or clean runs. Python
does not read settings. These fixtures establish no live CLI qualification,
managed billing guarantee or permission expansion.

Use a configured setup only when you trust its instructions, settings, hooks,
plugins and MCP servers to run code as the worker. Startup can execute code
and send data before a prompt. Denial and cancellation cannot undo those effects.
Native managed policy takes precedence. Administrator-selected telemetry is
outside the library telemetry promise. Subscription-only inference and
no-extra-spend enforcement require separate proof before activation.

## Claude ordinary sources

Screen these separately, without merging, in this order:

1. `CLAUDE_CONFIG_DIR/settings.json`, otherwise the account home's
   `.claude/settings.json` (`user`). Relative roots are ambiguous.
2. Canonical workspace `.claude/settings.json` (`project`).
3. Workspace `.claude/settings.local.json` (`local`).
4. Resolved Git root `.claude/settings.local.json` (`local`).
5. Resolved main checkout `.claude/settings.local.json` (`local`).

Identical paths are checked once. Git roots and worktree pointers are resolved
without a Git process. Missing, malformed or inconsistent worktree administration
files refuse discovery. Before settings, check for federation selectors:
`<account-home>/.config/anthropic/active_config` and
`<account-home>/.config/anthropic/configs/default.json`. On Windows use the
account's resolved Roaming AppData known folder, under `Anthropic`, with the
same two relative files. Their presence refuses the run without reading contents.
The private entry accepts resolved account folders so tests never inspect home.

Refused keys, in registry order: `apiKeyHelper`, `awsAuthRefresh`,
`awsCredentialExport`, `gcpAuthRefresh`, `modelOverrides`, `forceLoginMethod`,
`forceLoginOrgUUID`, `fastMode` (except literal false), and `env` (except an
empty object). Masking a key with managed settings does not make it safe.
Auth/provider additions from the reference (`customHeadersHelper`,
`forceLoginGatewayUrl`, `allowedAdminConsoleOrgUUIDs`, `allowedProviders`,
`allowNestedModelAccessUnderForceLogin`, `enforceAnthropicSignIn`,
`gatewayInternalNetworks`, `inferenceIdpOidc`) and telemetry (`otelHeadersHelper`,
`attributionProject`, `attributionProjectPolicy`, `feedbackDrafts`, `feedbackSurveyRate`)
also refuse with their own constant key labels. Profile/include/redirection keys,
including `policyHelper`, use the unverified-source remedy. Other documented
settings are compatible, including editor, memory, compaction, model preferences,
permissions, UI, tools, automation, sandbox and plugin settings. The complete
classification lives in `screen/claude.rs`. Unknown top-level fields use the
`unverified_setting` remedy because future routing/auth effects remain unverified;
valid files never receive a malformed-file message for an unknown key. Hooks, plugins and MCP settings
are consented code, whose effects this check does not certify.

Managed settings are never read or refused by this ordinary-source scanner.
The configured environment uses the existing allowlist with no extra names,
keeps config roots and telemetry disables, and omits
`CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`. Managed model and routing authority must
be qualified natively before activation; file fixtures cannot establish it.
[Settings reference](https://code.claude.com/docs/en/settings-reference),
[settings precedence](https://code.claude.com/docs/en/settings) and
[environment behavior](https://code.claude.com/docs/en/env-vars) were checked
on 2026-12-16. No installed CLI was launched for this implementation.

## Bounds, stability and errors

Limits: 128 ancestors, 256 candidate file paths, 1 MiB per file, 8 MiB total,
JSON depth 32, 16,384 parsed nodes/keys and the remaining operation deadline.
The duplicate-aware serde visitor rejects repeated decoded keys at every depth,
including escaped spellings, before materializing an ordinary JSON object.
Invalid encoding, malformed JSON, non-object roots, nonregular files and
symlinks/reparse points refuse screening. Unresolved directory aliases refuse.

Witnesses bind open-handle identity, metadata, SHA-256 contents, directory
identities and absent paths. Recheck before each child, after attestation,
before the first prompt and on a 100 ms watch. Watch I/O and hashing run on
blocking workers. Missed ticks delay subsequent scans, and each scan yields. Observed file, root or environment
drift stops the process tree, awaits cleanup and refuses without replay.
This is change detection, not an atomic snapshot or isolation from a concurrent
malicious writer. Cloud and MDM policy changes require separate qualification.

Failures use existing `unsupported_setting` results with closed provider,
source and key labels. Risky-key messages name the key and scope and ask the
caller to remove it or use a clean run. Source, unsafe parsing, ambiguous
discovery and drift have separate fixed messages. No paths, values, parser
excerpts or credentials are returned. Existing timeout and cancellation take
precedence. Future Codex discovery can reuse the same budgets, witnesses,
root resolver, watch and failure registry; its parser is outside this change.
