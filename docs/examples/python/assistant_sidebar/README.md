# Interactive console chat

[sidebar.py](sidebar.py) opens one persistent Codex session and accepts multiple
messages. It streams answers and shows tool calls, file diffs, plans and
the session title. By default it uses a fake App Server in a temporary
workspace and needs no provider account.

## Run offline

Install the v0.26.0 platform wheel or follow the
[checkout setup](../analysis_job/README.md#set-up-a-checkout).
From the repository root, run:

```sh
python docs/examples/python/assistant_sidebar/sidebar.py chat --title "Review notes"
```

## What you see

At `You>`, enter a message such as `Suggest a notes update`.
The fake streams an answer, shows a plan and asks about a synthetic patch.
The approval preview includes the exact path and diff.

⚠️ This request includes a grant root. Accepting would allow writes under that path for this provider process.
The fake records your decision without applying the patch.

| Input | Effect |
| --- | --- |
| `accept` | Approve the displayed scope for complete action previews. |
| Enter | Decline or clear an expired or withdrawn approval prompt. |
| Another message | Send the next turn. |
| `/quit` | Close the session. |
| Ctrl-C | Exit with code 130. |

The console declines questions, permission grants and incomplete previews.
It reads provider events while waiting for input.
On Ctrl-C the async context settles the session and the core declines pending approvals before ending the provider process.

It skips [context and compaction events](../../../reference/chat-events.md#context-use-and-compaction).

## Sub-agents

The chat asks to see sub-agents (`sub_agents=SubAgents()`).

- Each agent gets its own panel: a line when its task starts, then its state and report.
- Its text never joins the answer.
- `[Agents] finished` follows once every agent of the turn has ended.

See [watching sub-agents](../../../reference/chat-events.md#watching-sub-agents).

## Resume

After a turn completes, copy the printed session UUID into `--resume`:

```sh
python docs/examples/python/assistant_sidebar/sidebar.py chat --resume 00000000-0000-4000-8000-000000000001
```

The fake recognizes this UUID and sends resume metadata. Each offline
launch uses a fresh fixture workspace. Live Codex resume uses its native
history with the same account, workspace and store.

## Use an installed Codex CLI

For personal use, select an existing workspace you trust and that Codex
already trusts. This starts Codex with your configuration and the
`ask` mode, which permits ordinary writes in the workspace.
[Workspace and mode contract](../../../reference/chat-modes.md#workspace-and-modes)

```sh
python docs/examples/python/assistant_sidebar/sidebar.py chat --live --cwd /path/to/workspace --workspace-trusted
```

Use the [embedding guide](../../../guides/chat.md#embed-an-interactive-chat)
to adapt the request and event loop to an app, including Claude Code. The
[session contract](../../../reference/chat-sessions.md#interactive-sessions)
describes the other permission modes and ephemeral chat in the Python SDK.

## Tests

With the package and core available, run:

```sh
python -m unittest discover -s docs/examples/python/assistant_sidebar
```

The example checks use the fake App Server. They verify native approval
replies, resume, withdrawal and reporting provider exit while stdin stays
open. The POSIX Ctrl-C test checks for a native decline and provider exit.

## Drive a sign-in dialog

The [Codex GUI sign-in guide](../../../guides/sign-in.md#codex-device-sign-in-from-a-gui)
uses [device_sign_in.py](device_sign_in.py) for the dialog's async lifecycle.
The example suite exercises it with fake events for success, disabled device
authorization, timeout and dismissal. It needs no browser or provider account.

## Show cards from a configured run

Use `run` for one configured turn instead of a persistent chat:

```sh
python docs/examples/python/assistant_sidebar/sidebar.py run
python docs/examples/python/assistant_sidebar/sidebar.py run --handle-approvals
```

Both commands print actual static feature eligibility and use a labelled
in-memory fixture for the cards and receipts. The fixture runs without a CLI
or the SDK transport and leaves the previewed file untouched.

| Input or card | Behavior |
| --- | --- |
| No handler | Deny immediately |
| `--handle-approvals` | Type the displayed positive decision exactly to approve that action |
| Enter, EOF or no answer within 30 seconds | Deny |
| Incomplete preview, question or lasting grant root | Refuse |
| No refusal choice | Cancel the run |

The console distinguishes approval resolutions from reply receipts.

| Receipt | Meaning |
| --- | --- |
| `accepted` | Reply command accepted |
| Rejected | Cancel the run |

The same receipt appears on the stream.

To request a real configured turn, choose a workspace Codex already trusts
and acknowledge its CLI setup:

```sh
python docs/examples/python/assistant_sidebar/sidebar.py run --live --cwd /path/to/workspace --workspace-trusted --handle-approvals --prompt "Suggest a notes update"
```

Discovery prints unavailable features and remedies, then exits if the selection
cannot launch. It does not silently switch permissions.
Automatic approval policies remain unset.

- [Configured runs](../../../guides/configured-runs.md) covers API and consent.
- [Configured run checks](../../../maintain/configured-run-checks.md) covers qualification.

The configured console tests cover the offline command, exact approval input,
empty input, EOF, no handler, both receipt displays and missing live consent.
