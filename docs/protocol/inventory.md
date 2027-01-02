# Provider inventory and model selection

Discover providers, read their model catalogs and request CLI installation.

## Model catalog extensions

- A core advertising `model_catalog` accepts `include_models: true` on `list_providers`
  for run inventory.
- This defaults an omitted operation to `run`.
- Auth and interactive inventory ignore the flag.
- Each provider entry in a requested inventory carries either `models` (possibly empty)
  or `model_catalog_error`.
- A core advertising `model_names` accepts `model_names: true` beside `include_models`.
  The core never sends the members of this shape without it.

| Request | Members of a model entry |
| --- | --- |
| `model_names: true` | `id`, `display_name`, `effort_levels`, `context_window`, `family`, `is_latest`, `is_default` |
| Without it, kept for SDKs up to 0.18 | `id`, `model`, `display_name`, `effort_levels`, `context_window`, `aliases` |

With `model_names`:

- `id` launches the model and each ID is listed once, in the CLI's order. For Codex
  it is the row's `model`.
- `family` comes from the shape of the ID after `gpt-` or `claude-`:
  - One lower-case word is the family.
  - Numbers of one or two digits are the version.
  - Eight digits are a date.
  - Any other ID has a null `family` and keeps the CLI's own name.
- `is_latest` marks the model that the family name selects.
- `is_default` marks the CLI's default. A hidden Codex default marks nothing.
- Claude's `default` row is not listed. Its resolved ID marks that model, and lists
  it where no other row does. Without a resolved ID no model is marked.

Without `model_names` every row is listed as the CLI sent it, Claude's `default` row
included.

- A Codex `run` may carry `"model_literal": false` beside `model`; the core then reads a lower-case word as a family. Without the member, and with `true`, `model` is an ID.
- A core advertising `codex_model_aliases` accepts a Codex run with `"model_selector": {"family": "luna"}` in place of `model`.
- The two fields are mutually exclusive.
- Without `model_literal`, `model` is a literal.
- A core advertising `chat_model_names` takes `"model_literal": false` on a Codex `open_session` too. It resolves the word once per open or resume.
- Catalog refusal codes are carried in the terminal run error. A session error has the code `unsupported_setting` and the refusal code as `reason`.
- The optional `resolved_model` reports the selected family ID or the supplied literal.
- An omitted field is valid for older cores and unresolved selections.

## Provider inventory

An inventory has no events. `finished.providers` always holds two entries,
`codex` then `claude`, each with its own `error`, `limits` and
`usage_status`. `resets_at` is an RFC 3339 UTC time or null.

```jsonl
{"type":"list_providers","include_usage":true,"deadline_seconds":15,"executables":{"codex":["/opt/tools/codex"]}}
{"type":"finished","providers":[{"provider":"codex","executable":"/opt/tools/codex","version":"codex-cli 0.171.0","compatible":true,"auth_status":"signed_in","auth_source":"subscription","plan":"plus","limits":[{"kind":"session","used_percent":0.0,"resets_at":"2026-11-07T02:40:00+00:00","window_minutes":300}],"usage_status":"available","error":null},{"provider":"claude","executable":null,"version":null,"compatible":false,"auth_status":"unknown","plan":null,"limits":[],"usage_status":"unavailable","error":{"code":"cli_missing","message":"Install the requested official provider CLI."}}]}
```

- The `auth_source` hello feature advertises an optional `auth_source` member on
  provider entries, one-shot run results and session results.
- The only values are `"subscription"` and `"api_key"`.
- Omission means there is no verified category.
- Older SDKs ignore the member.
- No request option is required.

### Executable overrides

- `run.executable` and `list_providers.executables` keep the semantics of the Python
  `executables` option: an absolute executable path, optionally followed by fixed
  launcher arguments, as a list.
- The core passes the list directly to the OS, never through a shell, and appends the
  provider arguments.
- On Windows the executable must be a native `.exe`.
- Without an override the core runs discovery on its own trusted environment.

### Install CLI

- A core that advertises `install_cli` in hello accepts one `install_cli` request with
  `operation_id`, `provider`, `deadline_seconds` and optional `custom_executable`.
- SDKs set `custom_executable` when the caller configured an override.
- SDKs set `windows_install` when hello lists that feature. Without it a Windows core answers `unqualified_platform`.
- A request grants consent to execute the fixed installer recipe.
- The SDK may send `cancel` while the operation runs.

- The core returns one `finished.install_cli` result with the same identity.
- An `installed` result includes the verified `destination` and the matching `selected`
  path and version.
- An `error` result includes a typed error.
- `installer_selection_mismatch` carries a verified destination and, when one could be
  selected, ordinary discovery's path and version.
- `installer_unavailable` includes the official setup URL and a remedy.
- The installer result carries no subprocess output.

### Check and update

- A core that advertises `cli_update` in hello accepts one `cli_update` request with
  `operation_id`, `provider`, `action`, `deadline_seconds` and optional `custom_executable`.
- `action` is `check` or `update`. An `update` request grants consent to run the CLI's updater.
- A core that advertises `cli_version_check` accepts `version_check`. The result of a finished
  update then carries `check` with `status` `ok`, `unfit` or `unproven`, and `code` and `message`
  unless it is `ok`. With `unfit`, `after` can be absent.
- Without `version_check`, a new version
  that names no version is `installer_verification_failed`, as before.
- The core returns one `finished.cli_update` result with the same identity and `action`.
- A request the core cannot read gets `invalid_request` without `action`.
- `cancelled` and `timeout` outrank the error of the stage they interrupt. One exception:
  `installer_execution_failed` wins when an updater process may still be running.
- The schema lists the members of every outcome. Other combinations are invalid.

[Update schema](../../src/protocol/schema/cli-update.schema.json)

### Self test

- A core that advertises `self_test` accepts one `self_test` request with `operation_id`,
  `provider`, `features`, `max_prompts`, `deadline_seconds` and optional model, effort and
  `executable`.
- The core returns one `finished.self_test` result with the same identity. Its prompts
  run as ordinary runs and send no events.
- With `outcome` `error`, `error` says why the test did not run to its end.

```jsonl
{"type":"finished","self_test":{"operation_id":"op-1","provider":"claude","outcome":"tested","local_only":false,"system":"linux","version":"1.2.3 (Claude Code)","model":"claude-haiku-synthetic","check":{"status":"ok"},"planned_prompts":1,"sent_prompts":1,"results":[{"feature":"prompt_only","status":"works"}]}}
```

[Self test schema](../../src/protocol/schema/self-test.schema.json) ·
[What the rows mean](../reference/self-test.md)

### Saved chats

- A core that advertises `chat_change` accepts one `chat_change` request with `operation_id`,
  `provider`, `action` (`delete` or `archive`), `session_id`, `cwd`, `deadline_seconds` and
  optional `executable`.
- The core returns one `finished.chat_change` result with the same identity.
- With `outcome` `error`, `error` has `code`, `message` and, where known, `remaining`: the
  IDs of the call's own chats that are still stored or not archived.

```jsonl
{"type":"finished","chat_change":{"operation_id":"op-1","provider":"codex","outcome":"deleted"}}
```

[Chat change schema](../../src/protocol/schema/chat-change.schema.json) ·
[Delete and archive](../reference/delete-chats.md)

Negotiated auth inventory may include `operation_facts_v1.install_cli`
with the bootstrap source, setup URL, unavailability reason and remedy.
The Windows sources appear only when the request also carried `windows_install`.
Installer availability is independent of the installed CLI's status.
[Installer schema](../../src/protocol/schema/install-cli.schema.json)
