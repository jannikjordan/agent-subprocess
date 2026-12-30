# Chat events

Send turns, read events and answer approval requests.

## Turns and approvals

- Use one `events()` iterator for the entire session.
- Wait for your turn's `TurnFinished` before sending the next message.
- Use `TurnStarted.command_id` and `turn_id` to associate updates with an accepted send.
- The answer can include deltas followed by a snapshot of the completed message.
- Tool, plan and usage updates depend on what the provider reports.
- Claude plan updates from TodoWrite and task tools have fake-CLI coverage only.
- Codex plan notifications have fake-CLI coverage and await live verification.

```mermaid
sequenceDiagram
    participant App
    participant Session
    App->>Session: send(prompt)
    Session-->>App: CommandResult, TurnStarted
    Session-->>App: answer and activity events
    opt provider requests approval
        Session-->>App: ApprovalRequest
        App->>Session: reply(request_id, decision)
        Session-->>App: CommandResult, ApprovalResolved
    end
    Session-->>App: TurnFinished
```

A pending approval can also resolve by withdrawal, expiry or cancellation.

### Sub-agents

The CLI can start sub-agents on its own. Their approval requests reach the chat.

- `ApprovalRequest.agent_id` and `ApprovalResolved.agent_id` name the sub-agent. The main agent has none.
- A request and its resolution can arrive before or after `TurnFinished`. Answer it with `reply` as usual.
- An unanswered request makes the sub-agent wait. `approval_timeout_seconds` denies it.
- `interrupt` stops the running turn and every sub-agent, also between turns. `close` ends the session and its agents.
- Claude: `/clear` stops the sub-agents of the old session. A new turn waits for the stops. If Claude does not confirm a stop, the chat ends with `provider_error`.
- Claude: after `/clear`, a late result of an old background shell ends the turn that the CLI started itself as `interrupted`, also when it answered in full. It never answers or ends your turn.
- Claude: `/clear` ends the chat with `unsupported_setting` once it had more than 4,096 task runs, counting tasks in the foreground and in the background.
- ⚠️ Claude: the stopped prompt stays in the conversation. Claude can still act on it in the next turn, under that turn's approval mode. With `accept_edits` it can then write the file without asking.
- ⚠️ Codex: a shell command that was already approved can still finish after `interrupt`, for the main agent too. Whether `close` ends it was not tested.
- ⚠️ Claude: you stop a turn after a sub-agent has finished, and a later turn resumes that agent. If it then starts its own sub-agent, the library stops both and shows no request.
  - Start a new sub-agent instead of resuming the old one.
  - Without the stop, the request appears and can be allowed. Its `turn_id` is `t0`, which is no turn.
- Only the main agent can leave plan mode. A sub-agent's request to do so is refused with a notice.
- A Claude agent without a start record, such as a workflow agent, asks like the main agent, without `agent_id`.
- When a request ends, what an automatic policy may grant and what a stop covers: [sub-agent requests](../protocol/approvals.md#sub-agent-requests).

#### Watching sub-agents

`SessionRequest.sub_agents` decides what a chat shows of them.

```python
SessionRequest(..., sub_agents=SubAgents())  # show them
SessionRequest(..., sub_agents=False)        # switch them off
```

- With `SubAgents`, their text and tool calls arrive as the usual events with
  `agent_id` and `execution`. The main answer is what has no `agent_id`, so
  filter on it before you join text.
- `AgentUpdate` reports when an agent starts a task and when it ends, with the
  name, task and result where the CLI gives them. Codex reports no task text.
- `SubAgents(max_active=3, max_starts=12, max_depth=1)` shows the defaults.
  `max_active` counts the tasks that run at once, `max_starts` the tasks one
  turn of yours starts (a resumed agent counts again) and `max_depth` how far
  below the main agent an agent may be.
- Over a limit, the whole tree of the session is stopped. Every turn the stop
  interrupts fails with `agent_limit`.
- With no turn open, you get one `SessionNotice` with reason `agent_limit`, the
  agents end as `stopped` and `AgentsFinished.complete` is `False`.
- If the session fails before such a turn ends, the turn carries that failure and
  the limit comes as the notice. `complete` then only says whether every end is known.
- A turn the CLI starts by itself can join its agents to those of an earlier turn
  and so break a limit. This is reported during `interrupt` or `close` too.
- A session also keeps places for the ends of 32 tasks and 8 turns with agents
  at once; past that it stops the same way.
- `AgentsFinished` follows `TurnFinished` once, only for a turn that had agents.
- By then every one of its tasks has ended, each with exactly one end, also
  when the session closes or fails.
- After a background Claude agent, Claude usually answers in a turn of its own.
  The tree waits 30 seconds without a running turn for it, at most 5 minutes;
  then `complete` is `False`.
- `turn_deadline_seconds` holds until the tree is final, also when only an
  agent still runs. `idle_close_seconds` counts only while no agent runs.
- A slow reader loses deltas per agent and task: the `stream_truncated` notice
  then names `agent_id` and `execution`. Ends are never dropped, and an agent
  never shortens the main answer.
- A Codex chat reads each shown agent once. An agent on another model provider
  than OpenAI ends the chat; a failed read is only a notice.
- `feature_status(operation="interactive", selected=("sub_agents",))` on a
  `ProviderInfo` says whether a chat can have this view.
- `False` switches sub-agents off. If one starts anyway, the turn fails with
  `unsupported_setting`.
- `None`, the default, leaves them to the CLI and shows no more than their
  approval requests.
- A chat with app tools cannot use `sub_agents`.

### Turns Claude starts by itself

After a background agent or shell command ended, Claude can write a new answer without a message from you.

- `TurnStarted.command_id` is `None` for such a turn. Match `TurnFinished` by `turn_id`, not by order.
- `TurnFinished.follows_turn_id` names the turn whose background work caused it, so the answer can sit under its question. It can be `None`.
- Your own turn may run at the same time, and its events come in between.
- When the CLI does not say whose answer it is, you see it as a turn of its own. If it never says, your turn fails with reason `answer_unassigned`: the text is on the screen but not marked as the answer.

### Context use and compaction

A chat reports how full it is and when the CLI compacts it. Nothing has to be set.

`ContextUpdate` carries `used_tokens` and `window_tokens`. A number the CLI did not report is `None`, and an unchanged reading is not repeated. It belongs to no turn (`turn_id` is `None`).

| Provider | When it arrives |
| --- | --- |
| Codex | During a turn, on each change. After a resume, from the replayed usage, but with your own `context_window` only from the first turn on |
| Claude | After a turn, often after `TurnFinished`. Nothing before the first turn |

- `TurnFinished` never waits for a reading.
- A newer reading can replace one that has not arrived yet, so you may not see every change.
- Claude: if the CLI answers the request with an error, this process is not asked again.
- After `/clear`, the next reading follows the turn after it.

`CompactionUpdate` has `status`, `trigger` and `message`.

- `status` is `started`, `completed`, `failed` or `interrupted`. Every `started` has exactly one end, before the turn's `TurnFinished`.
- `trigger` is `requested`, `automatic` or `None`. When you send a text that starts with `/` to Claude, `started` has `None` and the end names it.
- `message` is the CLI's own sentence for a failure, at most 4096 bytes. It can quote your content, so keep it out of logs.
- A `failed` end does not end the chat. A turn you interrupt can still report `failed` first, when the compaction had already failed.
- Codex: your message is kept even when a compaction before the turn fails or is interrupted. Do not send it again.
- A sub-agent's own compaction is not shown.

`feature_status(operation="interactive", selected=("context_usage",))` on a `ProviderInfo` says whether a chat reports both. Runs and image runs do not, and an image run still fails on a compaction.

### Compact now

`await session.compact()` asks the CLI to shorten its own context, in a turn of its own.

```python
receipt = await session.compact()
if receipt.outcome == "accepted":
    ...  # TurnStarted, CompactionUpdate, TurnFinished
```

- It works only while no turn runs, yours or one the CLI started by itself. Otherwise it is rejected with `turn_active`.
- The turn has no answer and no `usage_summary`. `CompactionUpdate.trigger` is `requested`.
- It succeeds only when the CLI says so for this turn and the turn itself does not fail. Else `TurnFinished` is `failed` and `CompactionUpdate` carries the CLI's sentence, if it gave one.
- If Codex leaves it unclear which turn runs the compaction, the chat ends with `protocol_error`.
- In a fresh chat Claude fails it ("Not enough messages to compact.") and the chat stays usable. Codex completes it.
- `interrupt()` ends it as `interrupted`. Claude can still finish a compaction that was stopped at its start, and the turn then ends as `completed`.
- After a failed or interrupted compaction the chat stays usable. Codex keeps your messages, so do not send them again.
- Claude needs its own `/compact` command. If your settings, a skill or a plugin take that name, it is rejected with `unsupported_operation`, as in a chat with app tools.
- If Claude starts a compaction and the turn ends without its result, later `compact()` calls in that chat fail with `unsupported_operation`. Close it and resume the session.
- After `/clear`, the new session has to list `/compact` again. Claude names a command's origin only when the chat starts, so a project command named `compact` that you add later is not refused: its turn ends `failed`.
- Check `feature_status(operation="interactive", selected=("compact",))`.

### Context window

`SessionRequest(context_window=200_000)` makes the CLI work as if the window had that many tokens. When it compacts by itself follows from that size and is up to the CLI.

- It applies to every start and resume of the chat. `None`, the default, leaves it to the CLI.
- Claude takes at least 100,000 and receives `--autocompact`. A Claude CLI that does not list the flag is refused.
- If `CLAUDE_CODE_AUTO_COMPACT_WINDOW` reaches Claude, for example through `env_passthrough`, it wins over `context_window`.
- Codex receives `model_context_window`.
- Check `feature_status(operation="interactive", selected=("context_window",))`.
- The CLI may raise or cap the value. `ContextUpdate.window_tokens` shows what it uses.
- A value refused by the library ends the chat on its event stream with `invalid_request` or `unsupported_setting`, before the CLI starts a session.
- If Codex refuses it when the chat opens, the code is `unsupported_setting` when its error names the setting, else `provider_error`. Claude's refusals at start are `provider_error`.

### Command receipts

- Each command returns a `CommandResult`, also present in the event stream.
- Check `outcome` and `error` before proceeding.
- A command that fails locally or loses the core before it can receive a receipt raises
  `SessionError` with a `code` and possible `reason`.
- Opening the handle does not imply the provider is ready.
- `SessionState` reports readiness and attestation, and `SessionFinished.result` is the
  authoritative terminal outcome.
- After `/clear` in a Claude chat, a new `SessionState` carries the new
  `native_session_id`.
- Handle `SessionError` around commands that may race startup or settlement.

### Command admission

- Python waits asynchronously for command admission, then registers each command before
  scheduling its write.
- A bounded dispatcher serializes writes and consumes receipts before putting them in
  `events()`.
- Admission waits are cancellable; close or terminal loss settles callers still waiting
  for admission.
- Python negotiates an event window before opening the session.
- Awaiting `reply()` inside iteration can then settle even when lossless events fill the
  window.
- Receipts have their own bounded storage and are decoded continuously.
- Cancellation of a command waiter leaves its submitted command and public result in
  flight.

### Event credit and limits

- The negotiated FIFO holds at most 512 events and 34,603,008 encoded bytes, including
  each line feed.
- Every non-droppable event except a command receipt uses credit.
- Consuming an event returns its credit.
- Optional deltas and tool updates use unused capacity and may be evicted with one
  `stream_truncated` notice after the affected turn ends.
- Snapshots remain distinct finished messages and are never coalesced.
- Up to 16,385 public command receipts, each at most 2,048 encoded bytes, have
  independent storage.
- Public iteration merges receipts and events in wire sequence order.

### Terminal drain

- The core sends a `commands_done` barrier after cleanup and every admitted command's
  receipt.
- Python then settles unadmitted command waiters and stops submitting decisions.
- Remaining lossless events drain in order before the terminal result, with bounded
  reader backpressure.
- An abandoned consumer can still fail with `consumer_stalled` after 30 seconds without
  progress.
- Explicit close and cancellation use counted draining and report discarded events.
- Provider failures, withdrawn approvals and the core's event backlog bound still apply.
- Always check command outcomes and the terminal result, and clear pending approval
  cards on terminal loss.
- Automatic policies fail closed if credit pressure persists for 30 seconds; they never
  grant an action to free capacity.

### Older cores

- Without feature advertisement or an event window, both peers use the legacy path and
  send no extension frames.
- The legacy SDK queue and control reserve are each bounded by 256 frames, and the
  reserve also has a byte cap.
- If an iterator awaits a reply behind a larger lossless burst, the reader cannot reach
  the receipt.
- After 30 seconds without progress it reports `consumer_stalled`.
- With an older peer, consume events concurrently with the reply, then inspect its
  result from a separate task.

### Manual approval cards

- Show the exact `ApprovalRequest.action` and the offered `decisions`.
- Send the user's choice through `reply` with that request's ID only while it is
  pending.
- Incomplete previews offer refusal decisions.

#### Claude decisions

- Claude tool requests can offer `allow`, `deny` and `cancel`.
- For a question, send `answer` and the selected `answers` mapping, or `deny`.
- In a persistent Claude chat, accept a plan exit with `accept` and an offered
  `next_mode`.
- The core ends the plan turn as `plan_accepted` and reopens in the selected mode before
  the next turn.
- In an ephemeral chat, offer only `deny` even if `decisions` includes `accept`.
- If `accept` is absent from `decisions`, the core rejects it first with
  `invalid_request` and reason `decision_not_offered`.
- An otherwise valid `accept` in an ephemeral chat returns `unsupported_operation`.

#### Resolution

- `ApprovalResolved` marks the request as no longer pending.
- Automated review completions, when a provider emits them, are observations.
- Their `review_id` cannot be used with `reply`.

#### Codex decisions

- Codex command approvals use the decisions offered on the request.
- A complete command preview may offer a single-use `accept`.
- When the core cannot verify that the request exposes all of its permission scope, it
  offers refusal decisions.
- Use `decline` when offered and `cancel` to interrupt the turn.
- File approvals include the authoritative patch.
- A non-null `grant_root` requests permission to write beneath that root for the rest of
  the native process.
- Show this scope alongside the patch before asking for `accept`.
- The core omits `accept_for_session` for this request.
- Permission grants, when offered, cover the displayed permissions for the current turn.

#### Patch locations

- Codex 0.181 adds `pathUri` and `movePathUri` to file changes.
- The core compares them with the displayed paths and does not forward them.
- If one names another environment or another file, only refusal is offered.
- A missing or null value means Codex does not state the location, and the patch can be
  accepted.
- The core ignores other new fields of a change, because path, kind and diff are still
  shown in full.
- An unknown field in the kind of a change or in the request itself leaves only refusal:
  it could add a target or widen what accepting grants.

### Decision scope

- The core retains the normalized decision scope independently of the queued reply and
  checks it again at each native write attempt.
- Reusing an ID or changing a queued decision, reply fields or permission scope cannot
  authorize a different action.
- Withdrawal, turn completion and cancellation invalidate pending grants before they
  reach provider stdin.

### Refusal deadlines

- A native refusal can be sent even when the displayed choices contain only acceptance
  or cancellation.
- This does not add a choice to the card or authorize an unoffered cancellation.
- Refusal writes have a 30-second control budget.
- If the write stalls, the core cancels it and closes the exchange within the
  five-second close grace period, then stops the provider.
- An expired approval retains its shorter, one-second refusal-write budget.
- These bounds apply even when `approval_timeout_seconds` is omitted; manual chat still
  waits for the caller's decision until another lifecycle limit ends the wait.
