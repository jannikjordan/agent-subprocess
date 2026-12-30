# Ticket-count analysis job

Start with [minimal.py](minimal.py). It reads synthetic ticket counts from
[task.md](task.md), runs a fake Codex CLI and prints the answer. The whole
example runs without a provider account or inference.

## Set up a checkout

The example needs the library and core.

| Install method | Setup |
| --- | --- |
| [Released platform wheel](../../../guides/install-and-pin.md#install-a-release-wheel) | Includes both, skip the build |
| Checkout | Install the package and build the core with a [Rust toolchain](https://rustup.rs/) |

From the repository root on macOS or Linux:

```sh
python3 -m venv .venv
source .venv/bin/activate
python -m pip install ./src/sdks/python
cargo build --release --locked --manifest-path src/core/Cargo.toml -p agent-subprocess-core
export AGENT_SUBPROCESS_CORE_PATH="$PWD/src/core/target/release/agent-subprocess-core"
```

In Windows PowerShell:

```powershell
py -3 -m venv .venv
.\.venv\Scripts\python.exe -m pip install .\src\sdks\python
cargo build --release --locked --manifest-path src/core/Cargo.toml -p agent-subprocess-core
$env:AGENT_SUBPROCESS_CORE_PATH = "$PWD\src\core\target\release\agent-subprocess-core.exe"
```

## Run the minimal example

Run this from the repository root.

```sh
python docs/examples/python/analysis_job/minimal.py
```

Expected output on stdout:

```text
18 tickets closed. Wednesday had the highest count with 9.
```

| Call | Purpose |
| --- | --- |
| `Prompt.from_file()` | Load the task |
| `Client.run()` | Wait for the answer |
| `executables` | Point the client to the [fixture](fake_provider.py) |

For a live personal script, use `Client()` with an installed, signed-in CLI
and update the provider in your request.
See [personal use](../../../guides/setup.md#personal-use).

## Try another provider or stream updates

The [full runner](analyze.py) can wait for the answer or print updates as
they arrive.

```sh
python docs/examples/python/analysis_job/analyze.py run --provider codex
python docs/examples/python/analysis_job/analyze.py stream --provider claude
```

In Windows PowerShell, use the virtual environment's Python directly.

```powershell
.\.venv\Scripts\python.exe docs/examples/python/analysis_job/minimal.py
.\.venv\Scripts\python.exe docs/examples/python/analysis_job/analyze.py run --provider codex
.\.venv\Scripts\python.exe docs/examples/python/analysis_job/analyze.py stream --provider claude
```

Both commands print the expected answer on stdout:

```text
18 tickets closed. Wednesday had the highest count with 9.
```

| Stream | Contents |
| --- | --- |
| stdout | Final answer, available to other programs |
| stderr (stream mode) | Progress and available answer updates |

The fixtures check that Python passes the prompt file contents to the provider subprocess.
Like the real CLIs, the fake reports which account folder it uses.

Run the smoke test to check both provider fixtures in both modes.

```sh
python -m unittest discover -s docs/examples/python/analysis_job
```

## Use an installed provider

With the official CLI installed and signed in on a trusted host, add
`--live` to send the prompt to that provider under its existing account.
Use Haiku for live Claude smoke tests.

```sh
python docs/examples/python/analysis_job/analyze.py stream --provider codex --live
python docs/examples/python/analysis_job/analyze.py run --provider claude --live --model haiku --effort low
```

| Option | Effect |
| --- | --- |
| `--prompt-file` | Send a different trusted file in live mode. Python loads it with application permissions before invoking the CLI under `prompt_only`. |
| `--cwd` | Set the working directory. |
| `--provider-read` | Ask the CLI to open the file itself. |

For `--provider-read` (`workspace_read`):

| Platform | Support |
| --- | --- |
| macOS | Compatible provider required |
| Linux and Windows | Refused ("Workspace reads require macOS.") |

Choose a prompt file under `--cwd`. With `--provider-read`, a relative `--prompt-file` resolves from `--cwd`.

```sh
python docs/examples/python/analysis_job/analyze.py stream --provider claude --live --provider-read --model haiku --effort low
```

See the [request contract](../../../reference/requests.md#request) and
[provider guide](../../../reference/support-table.md#feature-support) for permission coverage.

## Validate a summary object

```sh
python docs/examples/python/analysis_job/analyze.py run --provider claude --structured
```

The schema accepts any string in `action`. The app applies its own policy.

| Schema-valid action | App behavior |
| --- | --- |
| `display` | Print summary |
| `publish` | Refuse without printing payload |
| Other | Refuse |

Apply your own authorization policy before acting on model output.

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
[schema preflight](../../../reference/structured-output.md#preflight),
[reports](../../../reference/reports.md#task-reports) and
[answer deltas](../../../reference/results-and-events.md#answer-deltas) for combinations and limits.
