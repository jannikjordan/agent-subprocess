# Feature checks

Check static and operation-specific eligibility before starting a provider.

## Static run feature checks

- Use `ProviderInfo.feature_status()` for schema, task report and explicit delta eligibility by permission profile,
  session mode and resume selection.
- It shares the preflight rules and performs no CLI probes.
- A positive result still defers installation, help, account, workspace and runtime
  checks to launch.
- Codex reports also defer the `developer_instructions` key check.
- The flat `features` tuple continues to report only the inventory's positive capability
  identifiers.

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

- Default `list_providers()` keeps the existing probe sequence and results.
- Pass `operation="run"` or `operation="interactive"` to collect facts for that
  operation.
- This opt-in can launch extra help probes, or a version probe for a distinct chat
  fallback.
- Replies are cached per inventory and candidate: one version reply and one help reply
  per needed surface.
- No inference runs.

- `feature_status()` stays synchronous and never starts a process.
- An explicit query for an unprobed operation returns unavailable, explains that the
  surface was not probed, and names `list_providers(operation=...)` as the remedy.
- Omitting `operation` from `feature_status()` preserves the static schema, report and delta checks
  described above.
- Explicit queries return immutable records in stable order for text, permission
  profiles, schemas, reports, explicit deltas, retention, approvals, timeout and interactive controls and modes.
- Use `selected=("output_schema",)` to check each option together with that selection.
- Run selectors default to `prompt_only` and fresh ephemeral; interactive queries
  default to `user_cli`, fresh persistent and `ask`, matching `SessionRequest`.
- Pass `session="ephemeral"` explicitly for ephemeral chat checks.
- Those checks require the ephemeral hello bit and minimum CLI version.
- `set_mode` and `set_title` require `session="persistent"`.
- Profile and retention capability checks use the same launch requirements as execution.

- `available=True` means eligible to request from that operation's recorded candidate.
- Check `deferred_checks` for account, workspace, credentials and runtime requirements.
- Chat also defers workspace trust and RPC checks.
- Discovery does not grant trust or authorize execution.
- Codex reports remain absent from the flat `features` tuple because their instruction
  key is checked at launch; an eligible report record lists `developer_instructions` as
  deferred.

- Base fields describe the run candidate.
- A chat fallback uses its own facts.
- Execution rechecks its selected candidate.
- Explicit executables never fall back.

- Missing worker bits return `core_error`, for example: `Codex reports needs a worker
  advertising reports. Upgrade the SDK and bundled core together.` Missing installations
  return `cli_missing` with installation guidance.
- An ephemeral chat check can expose `minimum_version="0.177.4"` for Codex or
  `"2.1.346"` for Claude; its refusal names the detected stable version or says it could
  not be verified.
- Older cores keep ordinary inventory and static checks.
- Unknown optional facts are ignored; malformed known facts fail decoding.

- Configured one-shot runs (`operation="run", permissions="user_cli"`), native deltas
  and `auto_deny` are enabled for both providers on macOS, Linux and Windows.
- Claude configured `auto_approve` is enabled on those OS, qualified with Claude Code
  2.1.351 and Haiku.
- It grants one-use `Read`, `Write` and `Edit` for regular workspace files using
  absolute native paths.
- New files require `Write` and an existing workspace directory.
- Other tools (including Bash, WebFetch, NotebookEdit and MCP), outside-workspace paths,
  nonregular or protected targets, multiply linked modification targets, Windows special
  path forms and unknown request or input fields are refused, as are changes below
  `.git`, `.agents`, `.codex`, `.aws` or `.claude` in the workspace.
- Fresh ephemeral interactive `ask` sessions qualify `auto_deny` separately.
- See the [interactive qualification
  procedure](../evidence/approvals.md#interactive-approval-policy-qualification).

- These checks assume a trusted stable workspace.
- Static file-type and identity exclusions apply independently of concurrency;
  rechecking identities before the CLI reopens a path provides no isolation against
  concurrent filesystem changes.
- Tools already allowed by the user's setup execute without a card and never reach the
  policy.
- See the [complete file-tool scope](auto-approve-scope.md#optional-approval-policies).

- Codex configured `auto_approve` accepts patches that only add files or edit existing
  ones inside the workspace, once per request.
- Requests for shell commands, deletes and moves are always refused, and many models
  write files with shell commands: tell the model in the prompt to use `apply_patch`.
- Commands that Codex or the user's own rules allow without asking run without a card
  and never reach the policy.
- See the [limits](auto-approve-scope.md#optional-approval-policies) and the [complete
  scope](approval-policies.md#optional-approval-policies).
- The `approval_policy` hello bit declares vocabulary only.
- A cell needs its own operation, provider, OS, mode, retention and policy receipt; chat
  evidence cannot qualify a run.
- Run policies also need a configured manual route.

The private [ordinary-source screening fixtures](configuration-screening.md)
cover Claude settings. They do not qualify or enable configured runs.

- The configured one-turn lifecycle is enabled on qualified routes and also exercised
  through typed Rust test fixtures.
- It reuses the session driver for approvals, interruption and drain, screens Claude and
  Codex settings before adapter preparation, and checks configuration stability until
  cleanup completes.
- No provider, feature bit or evidence cell is enabled by these fixtures.
- Public activation and qualification remain separate for each provider.
