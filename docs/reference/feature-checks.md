# Feature checks

Check static and operation-specific eligibility before starting a provider.

## Static run feature checks

Use `ProviderInfo.feature_status()` to check schemas, task reports and explicit deltas for a permission profile, session mode and resume selection. The core answers with the preflight rules. No CLI is probed.

Installation, help, account, workspace and runtime checks remain deferred. Codex reports also defer the `developer_instructions` key check. The flat `features` tuple lists positive inventory capability identifiers.

## Operation-aware feature checks

```python
codex, claude = await client.list_providers(operation="run")
options = codex.feature_status(operation="run", permissions="prompt_only")
chat_codex, chat_claude = await client.list_providers(operation="interactive")
chat_options = chat_codex.feature_status(operation="interactive", approval_mode="ask")
for option in options:
    if not option.available:
        print(option.name, option.code, option.message)
```

Default `list_providers()` keeps its probe sequence and results. An explicit operation may need extra help probes or a version probe for a distinct chat fallback. No inference runs.

Replies are cached per inventory and candidate, with one version and help reply per needed surface.

`feature_status()` is synchronous. A question without `selected` or `native_tools` is answered from the inventory and starts no process.
Every other question, and every question about a `ProviderInfo` built by hand or changed with `dataclasses.replace`, blocks for one start of the core.

If that core is missing, silent, outdated or not the one of the inventory, every row is unavailable with `core_error`.
After a failed `list_providers()`, every row of its entries is unavailable with the error of the listing, and no core is asked.

| Query | Default selectors |
| --- | --- |
| `operation="run"` | `prompt_only`, fresh ephemeral |
| `operation="interactive"` | `user_cli`, fresh persistent, `ask` (as in `SessionRequest`) |
| Omit `operation` | Static schema, report and delta checks |
| `selected=("output_schema",)` | Check each option together with the selected feature |

Explicit queries return immutable records in stable order for text, permission profiles, schemas, reports, explicit deltas, retention, approvals, timeout and interactive controls and modes.

Where no core answers, the rows keep the names and order of an answer, and a selected name the answer would not list appears too. Look rows up by `name`.

An unprobed operation returns unavailable and identifies `list_providers(operation=...)` as the remedy. Profile and retention checks match execution requirements.

Pass `session="ephemeral"` explicitly for ephemeral chat checks. They require the ephemeral hello bit and minimum CLI version. `set_mode` and `set_title` require `session="persistent"`.

### Interpret availability

| Field or candidate | Meaning |
| --- | --- |
| `available=True` | Eligible to request from this operation's recorded candidate |
| `deferred_checks` | Account, workspace, credentials and runtime checks still required |
| Chat | Adds workspace trust and RPC checks |
| Base fields | Describe the run candidate |
| Chat fallback | Uses its own facts |

With local calls only on, an open row lists `local_only` in `deferred_checks`: the start checks the mode again.

Discovery grants no trust or execution authorization. Execution rechecks the selected candidate, and explicit executables never fall back.

Codex reports remain absent from the flat `features` tuple. An eligible report record lists `developer_instructions` as deferred until launch.

- Missing worker bits return `core_error`, for example: `Codex reports needs a worker
  advertising reports. Upgrade the SDK and bundled core together.` Missing installations
  return `cli_missing` with installation guidance.
- An ephemeral chat check can expose `minimum_version="0.177.4"` for Codex or
  `"2.1.346"` for Claude; its refusal names the detected stable version or says it could
  not be verified.
- A core older than the SDK fails the inventory with `core_error`.
- Unknown members of a provider entry are ignored. The core refuses facts that contradict each other, and every row is then unavailable.

## Configured runs and policies

Configured one-shot runs, native deltas and `auto_deny` are available on macOS, Linux and Windows for both providers. Claude and Codex configured `auto_approve` have separate file scopes.

- [Approval policies and scope](auto-approve-scope.md) covers automatic decisions, protected targets, manual routes and qualification by operation, OS, mode, retention and policy.
- [Configured adapters](../maintain/configured-adapters.md) describes screening and adapter checks.

The typed Rust fixtures reuse the session driver for approvals, interruption and drain. They screen settings before adapter preparation and check configuration stability through cleanup.

The ordinary-source screening fixtures cover Claude settings. Neither fixture set enables a provider, feature bit or evidence cell. Public activation and qualification remain separate per provider.

- [Interactive qualification](../evidence/approvals.md#interactive-approval-policy-qualification) covers fresh ephemeral `ask` with `auto_deny`.
