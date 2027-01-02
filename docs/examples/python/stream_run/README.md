# Stream one run

[stream.py](stream.py) sends one prompt through the library, prints each
event as it arrives and then prints the typed result. By default it talks to
the fake CLI of the [ticket-count example](../analysis_job/README.md), so it
runs without a provider account or inference.

## Set up

Create a virtual environment and install a
[release wheel](../../../guides/install-and-pin.md#install-a-release-wheel), which
includes the core, with that environment's Python. Use the file name of the
wheel you downloaded. On macOS (Apple Silicon):

```sh
python3 -m venv .venv
source .venv/bin/activate
python -m pip install ./agent_subprocess-X.Y.Z-py3-none-macosx_11_0_arm64.whl
```

On Linux, use the same commands with the matching Linux wheel filename.

In Windows PowerShell:

```powershell
py -3 -m venv .venv
.\.venv\Scripts\python.exe -m pip install .\agent_subprocess-X.Y.Z-py3-none-win_amd64.whl
```

To work from a checkout instead, follow
[set up a checkout](../analysis_job/README.md#set-up-a-checkout), which builds
the core and sets `AGENT_SUBPROCESS_CORE_PATH`.

## Run it

From the repository root on macOS or Linux, with the virtual environment
active:

```sh
python docs/examples/python/stream_run/stream.py
```

In Windows PowerShell, use the virtual environment's Python directly.

```powershell
.\.venv\Scripts\python.exe docs/examples/python/stream_run/stream.py
```

## Expected output

The output lists events in order, ending with `finished`, followed by the result.

```text
status: succeeded
text: 18 tickets closed. Wednesday had the highest count with 9.
```

Press Ctrl-C to stop the run. The library cancels it, the script prints
the result and exits with code 130.

| Result | Meaning |
| --- | --- |
| `status: cancelled` | Normal cancellation, provider processes cleaned up |
| `core_error` | Core did not answer in time, cleanup may still be running |

[Watchdog behavior](../../../reference/run-lifecycle.md#run-and-cancellation)

## Use an installed provider

With the official CLI installed and signed in on a trusted host, `--live`
sends the prompt to that provider under its existing account. See
[personal use](../../../guides/setup.md#personal-use). Use Haiku for live Claude
tests.

```sh
python docs/examples/python/stream_run/stream.py --live --model haiku
```

```powershell
.\.venv\Scripts\python.exe docs/examples/python/stream_run/stream.py --live --model haiku
```

## Test

Run the full example suite:

```sh
python scripts/checks/check_examples.py --verbose
```

The runner resolves the schema validator through the SDK fixture helper,
using `AGENT_SUBPROCESS_FAKE_CORE` or building the fixtures offline with Rust.

For standalone tests:

1. Set `AGENT_SUBPROCESS_FAKE_CORE` to the built `fake-core` binary.
2. Run the command for your platform. Missing schema validation fails the suite.

```sh
python -m unittest discover -s docs/examples/python/stream_run
```

```powershell
.\.venv\Scripts\python.exe -m unittest discover -s docs/examples/python/stream_run
```

Windows runs the streaming tests and skips the console interrupt test.

If you add `output_schema` or `reports`, handle errors by phase:

| Phase | Handling |
| --- | --- |
| Context entry | Catch `RunSettingError` around the whole `client.start` block. An excluded selection has no handle or event. |
| After start | Inspect `result.error` for installation and runtime failures. |

`stream.py` catches the entry exception at its command boundary.

## Handle answer updates and reports

| Update | Display action |
| --- | --- |
| `answer_delta` | Append text |
| `answer_snapshot` | Replace the answer, including an empty snapshot |
| `result.text` | Use as the authoritative final answer |

| Selection | Behavior |
| --- | --- |
| Default | Accept snapshots too |
| `--answer-deltas` | Require native live text via `RunRequest.answer_deltas=True` |
| Clean Codex with delta requirement | `prompt_only` needs Codex CLI 0.180.0 or newer; `workspace_read` is refused |

Use the error's explanation to choose an eligible selection.
Do not silently widen access.

When a caller supplies `RunRequest.reports`, each report is printed as
`report (unverified)`. The example takes no action on reports, including
claims of approval. Verify each claim and apply your application's
authorization policy before acting on it.

Use `ProviderInfo.feature_status(selected=("reports",))` to check the static
eligibility of that selection. Availability does not establish installation,
authentication or runtime success. See the [task report contract](../../../reference/reports.md#task-reports) for report limits and excluded
feature combinations.

## Try configured runs

```sh
python docs/examples/python/stream_run/stream.py --configured
```

This prints the public `ProviderInfo.feature_status()` checks, then uses a
labelled in-memory fixture to show a card, `run.reply()`, its receipt and the
same receipt on the event stream. The fixture runs without a CLI or the
SDK transport and leaves the previewed file untouched.

This console has no approval handler, so it replies with the offered refusal.
The shared flow also refuses missing, late and unrecognized handler answers.
The sidebar example shows how to attach an input handler.

To request your own CLI setup, explicitly select live mode and acknowledge
an existing workspace and its configuration:

```sh
python docs/examples/python/stream_run/stream.py --configured --live --model haiku --cwd /path/to/workspace --workspace-trusted
```

With `--provider codex`, use a workspace Codex already trusts.

| Feature check | Behavior |
| --- | --- |
| Unavailable selection (including `--answer-deltas`) | Print reason and enabling settings |
| Unavailable live selection | Exit before starting the run, without retrying under another permission profile |
| Inventory | Can probe installed CLI without inference |

Eligibility never grants workspace consent.

See [configured runs](../../../guides/configured-runs.md) for the trust boundary, [configured run checks](../../../maintain/configured-run-checks.md)
for qualification, [manual approvals](../../../reference/auto-approve-scope.md#manual-approvals)
and [typed errors](../../../reference/configured-run-behavior.md#compatibility-and-refusals). The example uses ordinary
text with ephemeral retention and leaves automatic approval policies unset.
