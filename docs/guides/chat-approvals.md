# Answer chat approvals

Show the requested action and send the user's decision.

## Ask for approval

1. Render structured `ApprovalRequest.action` and its scope.
2. Offer only `ApprovalRequest.decisions`. If `preview_complete` is false, show the incomplete preview and offer refusal only.
3. Keep the event reader running while the user decides.
4. Call `reply(request_id, decision, ...)` with the exact opaque request ID. Check the returned command result.
5. Remove the prompt on `ApprovalResolved`, including withdrawal or expiry.

```mermaid
sequenceDiagram
    participant App
    participant Session
    Session-->>App: ApprovalRequest
    alt User answers before expiry
        App->>Session: reply(request_id, decision)
        Session-->>App: CommandResult
    else Withdrawn or expired
        Note over Session: request closed without a reply
    end
    Session-->>App: ApprovalResolved
```

Set `approval_timeout_seconds` to expire unanswered prompts. The core rejects late replies.

| Request kind | Action and scope to show | Decisions when offered |
| --- | --- | --- |
| Claude `tool` | Tool name, full input and paths | `allow` for the displayed call, `deny`, or `cancel` to deny and interrupt |
| Claude or Codex `question` | Exact questions and options | `answer` with answers keyed as requested, or `deny` |
| Claude `plan_exit` | Plan text and proposed next mode | `deny`, or in a persistent chat, `accept` with `next_mode="ask"` or `"accept_edits"`. |
| Codex `command` | Command, working directory and action details, or the host and protocol of a network-only request | `accept` for this request, `decline` or `cancel`. Show the native process scope if `accept_for_session` is offered. |
| Codex `file_change` | Authoritative patch, paths and any `grant_root` | `accept`, `accept_for_session`, `decline` or `cancel`. With a grant root, `accept` grants writes under that root for the native process and `accept_for_session` is omitted. |
| Codex `permissions` | Requested filesystem and network permissions | `grant` for the exact displayed set for this turn, or `deny` |

### Claude plan exits

| Condition | Result |
| --- | --- |
| Persistent, accepted | Ends turn and reopens in selected mode |
| Ephemeral | Offer only `deny`, even if `accept` is offered |
| `accept` absent from decisions | `invalid_request`, reason `decision_not_offered`, checked first |
| Otherwise valid ephemeral `accept` | `unsupported_operation` |

### Requests that expire

The core declines unsupported native requests, such as Codex MCP
elicitation, and emits a notice. A mode change reopens the provider
process, expiring outstanding approval IDs and process-scoped grants.
[Command and approval contract](../reference/chat-events.md#turns-and-approvals)
