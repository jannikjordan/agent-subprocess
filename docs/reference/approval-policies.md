# Approval policies

Choose an approval policy and understand how decisions are enforced.

## Optional approval policies

### Policy availability

- Both request types accept keyword-only `approval_policy=None`, `"auto_approve"` or
  `"auto_deny"`.
- Omission preserves manual chat behavior.

### Configured run qualification

Configured ephemeral runs enable `auto_deny` for Claude and Codex on macOS, Linux and Windows. Claude configured `auto_approve` is enabled on these OS, qualified with Claude Code 2.1.351 and Haiku.

Interactive `auto_deny` is enabled for both providers on these OS with `approval_mode="ask"` and `session="ephemeral"`. Interactive sessions have no `auto_approve` for either provider. Manual cards are unaffected.

Configured runs use the provider-specific file scope in the [file approval reference](auto-approve-scope.md).

Disabled-cell errors and `ProviderInfo.feature_status()` use the same provider and OS
cell:

> auto_approve is unavailable for configured {provider} runs on {os}: {qualified_reason}. Omit approval_policy and handle approvals with events() and reply(), or use approval_policy="auto_deny" on a qualified worker.

### Unavailable policies

OS labels are `macOS`, `Linux` and `Windows`. A disabled Codex cell reports `file-change scope qualification incomplete`.

The [feature table](support-table.md#feature-support) shows the open cells per OS. A disabled cell raises `SessionError` at chat open or `RunSettingError` at run entry with `unsupported_setting`. The core decides this before the SDK sends the request, so no provider CLI starts.

`approval_timeout_seconds=None` is also present on run requests, with positive finite
overrides for configured runs, with or without a policy.

The core chooses the decision for each card and the SDK sends it. A card without
an offered decision cancels a configured run and interrupts a chat turn.

The `approval_policy` hello bit declares vocabulary, not qualification or permission.

### Qualification rules

Qualification is separate for each operation, provider, OS, approval mode, retention and policy value. Policies require `ask`, `accept_edits` or `plan`.

Opening an elevated mode with a policy, or switching an active policy into `auto_review` or `full_access`, is refused. No fallback removes the policy.

### Preflight example

Check availability before showing a policy option. This example keeps manual
approvals until the selected policy cell has evidence:

```python
checks = provider.feature_status(operation="interactive", approval_mode="ask", session="ephemeral")
auto_deny = next(item for item in checks if item.name == "auto_deny")
request = SessionRequest(
    "codex", workspace, workspace_trusted=True, approval_mode="ask", session="ephemeral",
    approval_timeout_seconds=30,
    approval_policy="auto_deny" if auto_deny.available else None,
)
```

### Permission boundary

Native allow rules, preauthorized tools, hooks and MCP can act without a host request.
Neither manual mode nor auto-deny confines them.

Workspace consent is still required. Tools already allowed by the user's setup run without a
card and never reach the policy.

### Decision enforcement

For a qualified policy, the SDK submits one ordinary reply and rejects competing manual
replies. It consumes receipts without a public iterator.

The core never creates a positive reply. It rechecks the offered decision, frozen policy,
unchanged action and scope at the native write boundary.

A positive automatic reply requires a complete current local preview, an offered refusal and
a one-use choice. Rust retains the native frame and typed evidence bound to the operation
instance, provider generation, thread, turn, request, item and action revision.

Missing proof prevents automatic approval. The same evaluator filters public choices,
validates SDK replies and authorizes the final native write.

Python selects an offered one-use choice or refusal without interpreting tools, commands or paths.

### Automatic refusal

With `auto_deny`, the app still receives `approval_request`, `approval_resolved` and the reply's `command_result`. A `deny` or `decline` lets the turn continue.

When `cancel` is the only refusal, it interrupts the turn and the session can accept the next prompt. If the provider offers no refusal choice, the adapter sends its native denial without publishing a card.

## File approval scope

See the [Claude scope](auto-approve-scope.md#claude-scope) and [protected folders](auto-approve-scope.md#protected-folders) for the complete file requirements and limits.

See the [Codex patch scope](auto-approve-scope.md#codex-scope) for the complete patch and command refusal rules.

### Refusal selection

Auto-deny and ineligible auto-approve choose offered `deny`, then `decline`, then `cancel`. Without an offered safe refusal, the core uses native denial or interrupts the exact turn under the existing control timeout, even without a chat approval timer.

A missing or rejected SDK policy reply cancels the exchange. Pending IDs are invalidated
when their action changes or the turn stops.

Configured ephemeral runs use the same policy evaluator and native scope checks. Their `ask` policy cells require separate qualification for each provider, OS and policy value, plus a qualified manual route.

The SDK consumes policy receipts without an iterator and rejects competing manual run replies. See [configured run policies](auto-approve-scope.md#optional-approval-policies) for request settings, bounds and mixed-version refusals.
