# Fake core

Script protocol responses to test an SDK without launching a provider.

- The second binary in `core/crates/fake-cli`, `fake-core`, stands in for `agent-subprocess-core`, so an SDK's side of protocol 1 can be tested without a real core or
  a provider: the handshake, the frame codec, the watchdog, settling and cancellation.
- It is a test tool and is not part of any release asset.
- An SDK starts the core by path alone, so a runner copies `fake-core` next to its
  scenario and names the scenario in the sidecar `<executable>.scenario.json`; `fake-core <scenario.json>` works for direct use.
- The schema is [`fake-core-scenario.schema.json`](../../protocol/schema/fake-core-scenario.schema.json).

The fake runs `steps` in order and then exits with code 0. It shares the
fake CLI's `emit`, `stdout`, `stderr`, `sleep_ms`, `touch`, `wait_for_file` and `exit` steps (a delayed `hello` is `sleep_ms` before `emit`) and adds:

| Step | Effect |
| --- | --- |
| `close_stdout` | Closes stdout while the process keeps running. Closing twice is harmless, and the descriptor stays occupied so later files cannot receive output. |

#### `stdout_hex`

**Effect**

Raw bytes from hex digits, for invalid UTF-8. A line without LF is a `stdout` step; a line longer than one step's 16 MiB limit is several `stdout` steps.

#### `flood`

**Effect**

Whole copies of one frame until a byte count (at most 1 GiB) is out; blocks while nobody drains stdout, then records `flood_done` (or `flood_stopped` when the reader went away).

#### `read_stdin`

**Effect**

- With `bytes` (`"stdin": "on_demand"` only): lets the reader take exactly that many
  bytes, waits until they are logged, fails when stdin ends first, and records
  `prefix_read` with the bytes still pending in the pipe.
- With `lines` (same condition, at least 1): reads one byte at a time until that many
  line feeds were read, so it ends right after the last one, and fails when stdin ends
  first.
- Without either: reads to EOF.

#### `check_frame`

**Effect**

- Validates the first complete line read (kept only in a scenario with this step, at
  most 8 MiB) against the message schema and records `frame_checked` (`valid`,
  `errors`).
- The registry and validator options come from `fake_cli::schemas`, which the Rust
  schema tests use too, over the schema files built into the binary.
- Fails when no complete line was read.

#### `spawn`

**Effect**

- Starts a child that inherits stdout and stderr and keeps them open until the `release`
  file exists or `hold_ms` has passed, and creates the `ready` file once it holds them,
  so stdout stays open after the fake exits.
- With `acknowledge` it writes one line to that stdout after it saw the release file,
  never after a timeout.
- With `done` it then closes stdout and stderr and creates the `done` file, so a fixture
  knows the pipes are free without watching the process.

## Control number parsing

- Control numbers (counts, durations, exit codes, `$repeat` counts) are read as integers
  whatever their spelling (`5.0` is 5).
- A value that is present but not a fitting non-negative integer, an exit code outside
  32 bits, or a whole number at or above 2^53 (a float cannot hold it exactly) fails the
  step; it never behaves like an omitted field.
- Numbers inside emitted payloads are copied as parsed, so `1e2` stays valid there.
- The scenario is parsed as ordinary JSON, so a literal such as `5.0000000000000001`
  reads as 5; that is acceptable for a test fixture.

## Stdin reader

- The reader thread starts at the first step that writes stdout or reads stdin
  (`"stdin": "continuous"`, the default, takes every byte as it arrives; `"on_demand"`
  takes only what `read_stdin` steps allow, so a scenario without them never reads).
- The reader uses no buffer, so bytes beyond an allowed prefix stay in the pipe.
- It takes input only when stdin has data or ended. Shutdown never waits on an open pipe: the fake stops the reader after the current read is logged.
- On Windows, a console, socket or another device besides the null device gives no such signal. A console read waits for Enter.
- The reader records `stdin_unsupported` and stops before its first read. Output-only runs continue; `read_stdin` fails at once.
- A pipe that cannot be peeked fails the run.
- Every inbound chunk is a `read` record with its bytes in `hex`.

## Write ordering evidence

No fake can catch every early write. Three records make one visible (a fourth, `write_failed`, is below):

- `checkpoint` is a diagnostic snapshot taken before the reader starts: its `pending` is
  the number of bytes already in the stdin pipe (`null` when stdin is not a pipe, for
  example the null device, so output-only scenarios need no pipe).
  - Above 0 means the SDK wrote before it saw any output.
  - It cannot see bytes sent after the snapshot.
- `first_output` is writer-side evidence: it is recorded after the first step whose
  output was flushed to the pipe successfully and nonempty (`bytes` says how much; a raw
  step can end mid-frame, so no complete frame is claimed), with the `pending` count at
  that moment.
  - An empty write, or one whose reader is gone, records nothing.
  - With `"stdin": "on_demand"` and no read step running, it holds every byte the SDK
    sent so far, so a write between the checkpoint and `hello` shows here.
  - The SDK may already have read the output and replied by then, so a positive count is
    a lead to weigh against the `read` records, not proof alone.
  - An SDK runner must record its own first stdin write against receipt of the complete
    `hello`.
- `write_failed` records the first stdout step whose pipe refused the
  output, with the `error_kind` (`BrokenPipe` once the SDK closed its read
  end), so a late reply nobody reads is visible.
- `seq` numbers the records in the order they were appended to the file; it
  says nothing about when bytes crossed the pipe. Each stdout-writing step
  records a `write` first, so a `read` with a lower `seq` than the first
  `write` is early input too.

Not detectable: with a running reader, bytes that arrive after the `write`
record and before the frame is flushed look like a reply to the frame's
first bytes.

- Other records: `eof`, `stdin_unsupported`, `closed_stdout`, `spawned` (`child_pid`),
  `flood_done`, `flood_stopped`, `assertion_failed`, and `exit` (with `code` and `unread`, the bytes still in the pipe).
- Everything the reader took is logged before `exit`, so `read` bytes plus `unread`
  account for everything sent.
- A failure to write observations or to read stdin fails the run with exit code 99 and a
  message on stderr.
- Scenario paths must stay inside the scenario directory after symbolic links and
  junctions are resolved.
- That check guards against fixture mistakes in the test-owned temporary directory the
  fake runs in; it is not a defence against someone racing the file system, and it does
  not re-check a path between validation and use.
