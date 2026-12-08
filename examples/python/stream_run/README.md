# Stream one run

[stream.py](stream.py) sends one prompt through the library, prints each
event as it arrives and then prints the typed result. By default it talks to
the fake CLI of the [ticket-count example](../analysis_job/README.md), so it
runs without a provider account or inference.

## Set up

Install the library and a core as for the other example: a
[release wheel](../../../docs/versioning.md#install-a-release-wheel), or a
[checkout with `AGENT_SUBPROCESS_CORE_PATH`](../analysis_job/README.md#set-up-a-checkout).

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

Press Ctrl-C during a run to stop it. The library cancels the run and cleans
up the provider processes, the script prints `status: cancelled` and exits
with code 130.

## Use an installed provider

With the official CLI installed and signed in on a trusted host, `--live`
sends the prompt to that provider under its existing account. See
[personal use](../../../README.md#personal-use). Use Haiku for live Claude
tests.

```sh
python examples/python/stream_run/stream.py --live --model haiku
```

```powershell
.\.venv\Scripts\python.exe examples/python/stream_run/stream.py --live --model haiku
```

## Test

```sh
python -m unittest discover -s examples/python/stream_run
```

```powershell
.\.venv\Scripts\python.exe -m unittest discover -s examples/python/stream_run
```
