# Answer chat approvals

Show the requested action and send the user’s decision.

## Ask for approval

Render the structured `ApprovalRequest.action` and its scope. Offer only
decisions in `ApprovalRequest.decisions`. When `preview_complete` is
false, show that the preview is incomplete and offer refusal only. Use
`reply(request_id, decision, ...)` with the opaque ID of that exact
request and check the returned command result. Let the event reader keep
running while the user decides. Remove the prompt when `ApprovalResolved`
arrives, including after withdrawal or expiry. The core rejects late
replies. Set `approval_timeout_seconds` if an unanswered prompt should expire.

| Request kind | Action and scope to show | Decisions when offered |
| --- | --- | --- |
| Claude `tool` | Tool name, full input and paths | `allow` for the displayed call, `deny`, or `cancel` to deny and interrupt |
| Claude or Codex `question` | Exact questions and options | `answer` with answers keyed as requested, or `deny` |
| Claude `plan_exit` | Plan text and proposed next mode | `deny`, or in a persistent chat, `accept` with `next_mode="ask"` or `"accept_edits"`. |
| Codex `command` | Command, working directory and action details, or the host and protocol of a network-only request | `accept` for this request, `decline` or `cancel`. Show the native process scope if `accept_for_session` is offered. |
| Codex `file_change` | Authoritative patch, paths and any `grant_root` | `accept`, `accept_for_session`, `decline` or `cancel`. With a grant root, `accept` grants writes under that root for the native process and `accept_for_session` is omitted. |
| Codex `permissions` | Requested filesystem and network permissions | `grant` for the exact displayed set for this turn, or `deny` |

In a persistent Claude chat, accepting a plan exit ends the turn and
reopens the session in the selected mode. In an ephemeral chat, offer only
`deny` even if `decisions` includes `accept`. If `accept` is absent from
`decisions`, the core rejects it first with `invalid_request` and reason
`decision_not_offered`. An otherwise valid `accept` in an ephemeral chat
returns `unsupported_operation`.

The core declines unsupported native requests, such as Codex MCP
elicitation, and emits a notice. A mode change reopens the provider
process, expiring outstanding approval IDs and process-scoped grants.
[Command and approval contract](../session-contract.md#turns-and-approvals)
