# Interactive console chat

[sidebar.py](sidebar.py) opens one persistent Codex session and accepts multiple
messages. It streams answers and shows tool calls, file diffs, plans and
the session title. By default it uses a fake App Server in a temporary
workspace and needs no provider account.

## Run offline

Install the 0.7.0 platform wheel or follow the
[checkout setup](../analysis_job/README.md#set-up-a-checkout).
From the repository root, run:

```sh
python examples/python/assistant_sidebar/sidebar.py chat --title "Review notes"
```

At `You>`, enter a message such as `Suggest a notes update`. The fake
streams an answer, shows a plan and asks about a synthetic patch. The
approval preview includes the exact path and diff. This request also
includes a grant root, so accepting would allow writes under that path
for this provider process. Type `accept` to approve the displayed scope,
or press Enter to decline. The fake records the decision without applying
the patch. The console offers plain `accept` for complete action
previews and declines questions, permission grants and incomplete previews.

Send another message, type `/quit` to close, or press Ctrl-C to exit with
code 130. The async context settles the session on Ctrl-C and the core
declines pending approvals before ending the provider process.
The console still reads provider events while it waits for input. If an
approval expires or is withdrawn, press Enter to clear the old prompt.

After a turn completes, copy the printed session UUID into `--resume`:

```sh
python examples/python/assistant_sidebar/sidebar.py chat --resume 00000000-0000-4000-8000-000000000001
```

The fake recognizes this UUID and sends resume metadata. Each offline
launch uses a fresh fixture workspace. Live Codex resume uses its native
history with the same account, workspace and store.

## Use an installed Codex CLI

For personal use, select an existing workspace you trust and that Codex
already trusts. This starts Codex with your configuration and the
`ask` mode, which permits ordinary writes in the workspace.
[Workspace and mode contract](../../../docs/session-contract.md#workspace-and-modes)

```sh
python examples/python/assistant_sidebar/sidebar.py chat --live --cwd /path/to/workspace --workspace-trusted
```

Use the [embedding guide](../../../docs/integration.md#embed-an-interactive-chat)
to adapt the request and event loop to an app, including Claude Code. The
[session contract](../../../docs/session-contract.md#interactive-sessions)
describes the other permission modes and ephemeral chat in the Python SDK.

## Tests

With the package and core available, run:

```sh
python -m unittest discover -s examples/python/assistant_sidebar
```

The example checks use the fake App Server. They verify native approval
replies, resume, withdrawal and reporting provider exit while stdin stays
open. The POSIX Ctrl-C test checks for a native decline and provider exit.

## Show cards from a configured run

Use `run` for one configured turn instead of a persistent chat:

```sh
python examples/python/assistant_sidebar/sidebar.py run
python examples/python/assistant_sidebar/sidebar.py run --handle-approvals
```

Both commands print actual static feature eligibility and use a labelled
in-memory fixture for the cards and receipts. No provider starts and the
previewed file is never written. This demonstrates the console flow; it does
not test the SDK transport.
Real configured ordinary runs, deltas and `auto_deny` are enabled for both
providers on macOS, Linux and Windows. See the [configured-run support
matrix](../../../docs/configured-runs.md) for limits and workspace trust.

Without a handler the card is denied immediately. With `--handle-approvals`,
type the displayed positive decision exactly to approve that action. Enter,
EOF or no answer within 30 seconds means deny. Incomplete previews, questions
and cards with lasting grant roots are refused. A card without a refusal
choice cancels the run.

The console distinguishes the approval resolution from the reply receipt.
A receipt saying `accepted` means the reply command was accepted. The same
receipt also appears on the stream. A rejected reply cancels the run.

To request a real configured turn, acknowledge the workspace and CLI setup:

```sh
python examples/python/assistant_sidebar/sidebar.py run --live --cwd /path/to/workspace --workspace-trusted --handle-approvals --prompt "Suggest a notes update"
```

Discovery prints unavailable features and their remedies, then exits if the
selection cannot launch. It does not silently switch permissions. See
[configured runs](../../../docs/configured-runs.md) for the API, consent and
qualification requirements. Automatic approval policies remain unset.

The configured console tests cover the offline command, exact approval input,
empty input, EOF, no handler, both receipt displays and missing live consent.
