# Interactive console chat

[sidebar.py](sidebar.py) opens one persistent Codex session and accepts multiple
messages. It streams answers and shows tool calls, file diffs, plans and
the session title. By default it uses a fake App Server in a temporary
workspace and needs no provider account.

## Run offline

Install the v0.15.0 platform wheel or follow the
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
[Workspace and mode contract](../../../docs/reference/chat-modes.md#workspace-and-modes)

```sh
python examples/python/assistant_sidebar/sidebar.py chat --live --cwd /path/to/workspace --workspace-trusted
```

Use the [embedding guide](../../../docs/guides/chat.md#embed-an-interactive-chat)
to adapt the request and event loop to an app, including Claude Code. The
[session contract](../../../docs/reference/chat-sessions.md#interactive-sessions)
describes the other permission modes and ephemeral chat in the Python SDK.

## Tests

With the package and core available, run:

```sh
python -m unittest discover -s examples/python/assistant_sidebar
```

The example checks use the fake App Server. They verify native approval
replies, resume, withdrawal and reporting provider exit while stdin stays
open. The POSIX Ctrl-C test checks for a native decline and provider exit.

## Drive a sign-in dialog

The [Codex GUI sign-in guide](../../../docs/guides/sign-in.md#codex-device-sign-in-from-a-gui)
uses [device_sign_in.py](device_sign_in.py) for the dialog's async lifecycle.
The example suite exercises it with fake events for success, disabled device
authorization, timeout and dismissal. It needs no browser or provider account.

## Show cards from a configured run

Use `run` for one configured turn instead of a persistent chat:

```sh
python examples/python/assistant_sidebar/sidebar.py run
python examples/python/assistant_sidebar/sidebar.py run --handle-approvals
```

Both commands print actual static feature eligibility and use a labelled
in-memory fixture for the cards and receipts. The fixture runs without a CLI
or the SDK transport and leaves the previewed file untouched.

Without a handler the card is denied immediately. With `--handle-approvals`,
type the displayed positive decision exactly to approve that action. Enter,
EOF or no answer within 30 seconds means deny. Incomplete previews, questions
and cards with lasting grant roots are refused. A card without a refusal
choice cancels the run.

The console distinguishes the approval resolution from the reply receipt.
A receipt saying `accepted` means the reply command was accepted. The same
receipt also appears on the stream. A rejected reply cancels the run.

To request a real configured turn, choose a workspace Codex already trusts
and acknowledge its CLI setup:

```sh
python examples/python/assistant_sidebar/sidebar.py run --live --cwd /path/to/workspace --workspace-trusted --handle-approvals --prompt "Suggest a notes update"
```

Discovery prints unavailable features and their remedies, then exits if the
selection cannot launch. It does not silently switch permissions. See
[configured runs](../../../docs/guides/configured-runs.md) for the API and consent, and [configured run checks](../../../docs/maintain/configured-run-checks.md)
for qualification requirements. Automatic approval policies remain unset.

The configured console tests cover the offline command, exact approval input,
empty input, EOF, no handler, both receipt displays and missing live consent.
