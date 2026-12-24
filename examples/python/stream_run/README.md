# Stream one run

[stream.py](stream.py) sends one prompt through the library, prints each
event as it arrives and then prints the typed result. By default it talks to
the fake CLI of the [ticket-count example](../analysis_job/README.md), so it
runs without a provider account or inference.

## Set up

Create a virtual environment and install a
[release wheel](../../../docs/guides/install-and-pin.md#install-a-release-wheel), which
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
python examples/python/stream_run/stream.py
```

In Windows PowerShell, use the virtual environment's Python directly.

```powershell
.\.venv\Scripts\python.exe examples/python/stream_run/stream.py
```

The output lists the events in order, ending with `finished`, and then the
result.

```text
status: succeeded
text: 18 tickets closed. Wednesday had the highest count with 9.
```

Press Ctrl-C during a run to stop it. The library cancels the run, the
script prints the result and exits with code 130. Normally that is
`status: cancelled`, after the provider processes were cleaned up. If the core
does not answer in time, the result is `core_error` and cleanup may still be
running; see the
[watchdog behavior](../../../docs/reference/run-lifecycle.md#run-and-cancellation).

## Use an installed provider

With the official CLI installed and signed in on a trusted host, `--live`
sends the prompt to that provider under its existing account. See
[personal use](../../../docs/guides/setup.md#personal-use). Use Haiku for live Claude
tests.

```sh
python examples/python/stream_run/stream.py --live --model haiku
```

```powershell
.\.venv\Scripts\python.exe examples/python/stream_run/stream.py --live --model haiku
```

## Test

Run `python scripts/check_examples.py --verbose` for the full example suite.
The runner resolves the schema validator through the SDK fixture helper,
using `AGENT_SUBPROCESS_FAKE_CORE` or building the fixtures offline with Rust.
For the standalone commands below, set `AGENT_SUBPROCESS_FAKE_CORE` to the
built `fake-core` binary first. Missing schema validation fails the suite.

```sh
python -m unittest discover -s examples/python/stream_run
```

```powershell
.\.venv\Scripts\python.exe -m unittest discover -s examples/python/stream_run
```

Windows runs the streaming tests and skips the console interrupt test.

If you add `output_schema` or `reports`, catch `RunSettingError` around the
whole `client.start` block. An excluded selection raises at context entry,
so no handle or event exists. Once started, inspect `result.error` for
installation and runtime failures. `stream.py` catches the entry exception
at its command boundary.

## Handle answer updates and reports

The displayed answer accumulates `answer_delta` text. Each
`answer_snapshot` replaces that answer, including an empty snapshot.
The final `result.text` remains authoritative.

Add `--answer-deltas` to require native live text through
`RunRequest.answer_deltas=True`. The default accepts snapshots too.
A clean Codex run currently refuses the delta requirement; use the error's
explanation to choose an eligible selection. Do not silently widen access.

When a caller supplies `RunRequest.reports`, each report is printed as
`report (unverified)`. The example takes no action on reports, including
claims of approval. Verify each claim and apply your application's
authorization policy before acting on it.

Use `ProviderInfo.feature_status(selected=("reports",))` to check the static
eligibility of that selection. Availability does not establish installation,
authentication or runtime success. See the [report contract](../../../docs/reference/reports.md#task-reports) for report limits and excluded
feature combinations.

## Try configured runs

```sh
python examples/python/stream_run/stream.py --configured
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
python examples/python/stream_run/stream.py --configured --live --model haiku --cwd /path/to/workspace --workspace-trusted
```

With `--provider codex`, use a workspace Codex already trusts.

The feature checks print the reason and enabling settings when a selection
is unavailable, including `--answer-deltas`. Eligibility never grants workspace
consent. An unavailable live selection exits without starting the run and
without retrying under another permission profile. Inventory can probe the
installed CLI; it does not perform inference.

See [configured runs](../../../docs/guides/configured-runs.md) for the trust boundary, [configured run checks](../../../docs/maintain/configured-run-checks.md)
for qualification, [manual approvals](../../../docs/reference/auto-approve-scope.md#manual-approvals)
and [typed errors](../../../docs/reference/configured-run-behavior.md#compatibility-and-refusals). The example uses ordinary
text with ephemeral retention and leaves automatic approval policies unset.
