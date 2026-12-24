# Ticket-count analysis job

Start with [minimal.py](minimal.py). It reads synthetic ticket counts from
[task.md](task.md), runs a fake Codex CLI and prints the answer. The whole
example runs without a provider account or inference.

## Set up a checkout

The example needs the library and a core. A released platform wheel has
both: [install it](../../../docs/guides/install-and-pin.md#install-a-release-wheel) and
skip the build. From a checkout, install the package and build the core with
a [Rust toolchain](https://rustup.rs/). Run these from the repository root
on macOS or Linux.

```sh
python3 -m venv .venv
source .venv/bin/activate
python -m pip install ./sdks/python
cargo build --release --locked --manifest-path core/Cargo.toml -p agent-subprocess-core
export AGENT_SUBPROCESS_CORE_PATH="$PWD/core/target/release/agent-subprocess-core"
```

In Windows PowerShell:

```powershell
py -3 -m venv .venv
.\.venv\Scripts\python.exe -m pip install .\sdks\python
cargo build --release --locked --manifest-path core/Cargo.toml -p agent-subprocess-core
$env:AGENT_SUBPROCESS_CORE_PATH = "$PWD\core\target\release\agent-subprocess-core.exe"
```

## Start with one file

Run this from the repository root.

```sh
python examples/python/analysis_job/minimal.py
```

The result appears on stdout.

```text
18 tickets closed. Wednesday had the highest count with 9.
```

In the script, `Prompt.from_file()` loads the task and `Client.run()` waits
for the answer. The `executables` argument points the client to the
[fixture](fake_provider.py). For a live personal script, use `Client()`
with an installed, signed-in CLI and update the provider in your request.
See [personal use](../../../docs/guides/setup.md#personal-use).

## Try another provider or stream updates

The [full runner](analyze.py) can wait for the answer or print updates as
they arrive.

```sh
python examples/python/analysis_job/analyze.py run --provider codex
python examples/python/analysis_job/analyze.py stream --provider claude
```

In Windows PowerShell, use the virtual environment's Python directly.

```powershell
.\.venv\Scripts\python.exe examples/python/analysis_job/minimal.py
.\.venv\Scripts\python.exe examples/python/analysis_job/analyze.py run --provider codex
.\.venv\Scripts\python.exe examples/python/analysis_job/analyze.py stream --provider claude
```

Both commands print `18 tickets closed. Wednesday had the highest count
with 9.` on stdout. The `stream` command writes progress and available
answer updates to stderr, so other programs can still read the final answer
from stdout. The fixtures check that Python passes the contents of the
prompt file to the provider subprocess.

Run the smoke test to check both provider fixtures in both modes.

```sh
python -m unittest discover -s examples/python/analysis_job
```

## Use an installed provider

With the official CLI installed and signed in on a trusted host, add
`--live` to send the prompt to that provider under its existing account.
Use Haiku for live Claude smoke tests.

```sh
python examples/python/analysis_job/analyze.py stream --provider codex --live
python examples/python/analysis_job/analyze.py run --provider claude --live --model haiku --effort low
```

Use `--prompt-file` to send a different trusted file in live mode. Python
loads the file with the application's own permissions before invoking the
CLI under `prompt_only`. Use `--cwd` to set the process working directory.

To have the CLI open the file itself, add `--provider-read`. This requests
`workspace_read`, which is available on macOS with a compatible provider.
Linux and Windows refuse this mode ("Workspace reads require macOS.").
Choose a prompt file under `--cwd`. A relative `--prompt-file` in this mode
is resolved from that working directory.

```sh
python examples/python/analysis_job/analyze.py stream --provider claude --live --provider-read --model haiku --effort low
```

See the [session contract](../../../docs/reference/requests.md#request) and
[provider guide](../../../docs/reference/support-table.md#feature-support) for permission coverage.

## Validate a summary object

```sh
python examples/python/analysis_job/analyze.py run --provider claude --structured
```

The schema accepts any string in `action`. The application allows only
`action="display"` and prints the summary. A schema-valid `action="publish"`
is refused without printing its payload. Apply your own authorization
policy before acting on model output.

`--answer-deltas` sets `RunRequest.answer_deltas=True` to require native
live text. The default accepts snapshots too. Both commands catch
`RunSettingError` before a run starts; runtime failures remain in
`result.error`. Check static eligibility before presenting choices:

```python
from agent_subprocess import ProviderInfo

for status in ProviderInfo("claude").feature_status(selected=("output_schema",)):
    print(status.name, status.available, status.message)
```

Installation, account and runtime checks still happen at start. See the
[schema preflight](../../../docs/reference/structured-output.md#preflight),
[reports](../../../docs/reference/reports.md#task-reports) and
[answer deltas](../../../docs/reference/results-and-events.md#answer-deltas) for combinations and limits.
