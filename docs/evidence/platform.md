# Platform evidence

| Date | OS | CLI version | Result |
| --- | --- | --- | --- |
| 2026-12-16 | macOS, Linux, Windows | Claude 2.1.348, Codex 0.178.0 | Configured ordinary, delta and auto-deny passed gate C; [file tools](approvals.md#claude-file-tool-auto-approve-qualification) recorded separately |
| Not stated | Windows | Fake CLI fixtures | Two configured Codex close tests exceeded old budget under load; isolated reruns passed; loaded Windows verification remains separate |

## Private configured one-turn lifecycle

The `session::one_turn` Rust unit fixtures enter through `serve` and reuse the
session approval and cleanup state machine. They launch a synthetic child with
one stdin prompt and preserve its exit status through cleanup. Cases cover
screening before adapter loading, consent and route refusals, prompt and answer
limits, native record limits, nonzero exit, blocked stdin, early EOF, descendants
holding pipes, deadline interruption, ordinary overflow, protected approvals,
accept-only native denial and extra input. File barriers hold the native child
alive during interruption, approvals and saturation, and until after an answer
is published before a nonzero exit. Cancellation uses the reader StopHandle and
asserts the exact status and error code. Every case counts terminal publication.
Clean/configured ordering tests use
the same workspace and verify separate child environments in both orders and during overlap.

The fixture injects trusted roots and a scripted adapter through task-local
Rust state. It has no wire switch or environment activation. The existing
protocol tests cover the 8 MiB inbound and 32 MiB outbound frame limits. Shared
session tests cover approval receipt ordering, expiry, stale grants and blocked
writes. Provider-specific startup and control checks complement these lifecycle
fixtures. The fixtures do not establish real-account behavior; live qualification
is recorded below.

### Private Claude configured adapter checks

The UC tests in `session/one_turn/tests.rs::claude_configured` pass requests
through `serve`, S1 screening and the actual Claude stream-json adapter with
fake CLI processes. Startup frames use auth status and system/init fields;
no account or selected-model fields are invented in initialize.

The cases cover managed file and fragment precedence, ignored files and keys,
exact model matching, zero-exec conflict and parse refusals, account and startup
contradictions, missing init, snapshots and excluded nested/hook output,
approval denial, quota at entry and mid-turn, credit continuation, completion,
nonzero exit, timeout, cancellation and live file/policy drift. Each run asserts
one terminal result through the existing U1 harness. A fixture-local claim
namespace keeps these checks independent of the worker account's claim store.

Configured ordinary, delta and auto-deny routes for both providers passed live
gate C on macOS, Linux and Windows on 2026-12-16 (Claude Code 2.1.348, codex-cli 0.178.0).
Claude auto-approve passed the [bounded file-tool checks](approvals.md#claude-file-tool-auto-approve-qualification) with Claude Code
2.1.351, Codex auto-approve the [file-change rows](approvals.md#codex-file-change-scope). See
[policy qualification](../reference/auto-approve-scope.md#optional-approval-policies). The managed-source
limitations are recorded in [the provider guide](../reference/configured-adapters.md#private-claude-configured-adapter).

### Private Codex configured adapter checks

The Codex configured adapter runs through the same fixtures with the scripted
App Server in `session/one_turn/tests/codex.rs`. Expected argv, RPC requests and
refusal messages are written as literals. Cases cover:

- screening before any CLI invocation and its recheck before the App Server spawn;
- the empty folders of Codex's Linux sandbox during a turn, and the same with a config
  file inside or a file in place of a folder;
- the version floor and the `--strict-config` declaration;
- the `thread/start` reply: 22 attested fields by JSON pointer, each mutated,
  omitted, duplicated with a decoy a last-key parser would accept, and null where
  null is not the attested value, plus extra and missing sandbox fields and the
  `thread/read` fallback, all with zero turns (the adopted thread ID may change);
- account, requirements and experimental API refusals; undecided, untrusted and
  changed trust; early settings drift;
- account changes after the proof (other mode, other plan, sign-out, a completed
  login) before the prompt, and sign-out during a pending approval, which is
  denied with no later grant;
- the final-item rule, turn outcomes, a missing completion and an answer that
  overtakes the start response;
- after a successful completion, a conflicting outcome or a changed or new
  assistant item fails while identical replays pass, both before and after stdin
  closes; after stdin closes, a request, sign-out, another account, invalid
  settings, a delayed end and an unfinished frame each fail even when the child
  then exits with zero, while unchanged reports pass; requests while an
  interrupted turn awaits its acknowledgement are refused natively;
- refused questions, permission requests, elicitations and unknown or early
  requests; command and file approvals forwarded with a manual reply; denial of a
  pending approval at turn end; drift interruption;
- limits classified from `codexErrorInfo` (named kinds and HTTP 429), a final
  `error` notification, the message text and a rejected `turn/start`, retried
  limits that still answer, and private provider text;
- after a valid answer, a nonzero exit, a stall with stdout open or closed and a
  lingering descendant holding stdout, each failing and each followed by a
  successful run on the same store.

Codex fixtures exercise automatic policy replies and native approval-scope
filtering. Configured delta fixtures cover both providers through the wire and
public Python iterator, including delivery before completion, final snapshots
and cancellation. These synthetic checks do not qualify live provider routes.

Configured one-turn runs for Claude and Codex implement the public wire and manual
approval API on macOS, Linux and Windows, including native deltas and auto-deny.
Claude auto-approve enables the bounded file-tool scope, Codex auto-approve
new files and edits inside the workspace. See
[configured runs](../guides/configured-runs.md) for consent and discovery,
[approvals](../reference/auto-approve-scope.md#manual-approvals) for receipts and
[refusals](../reference/configured-run-behavior.md#compatibility-and-refusals) for remedies.


## Windows teardown and loaded-host timing (#183)

Python public results can arrive before the core exits. Tests that stage a core
executable keep its directory alive until `CoreTransport.closed()` confirms exit
and closed handles. The shared `ScopedCoreTestMixin` tracks public run and session
transports; `case_directory()` drains them with an `AsyncExitStack` before deleting
the case files. Cleanup does not retry deletion.

The mixed-version test also closes its successful baseline core before removing
the observation log. Fake-core atomically publishes a new snapshot when recording
its exit. Deleting the log while that writer is still running can restore the
baseline's stdin reads in the refusal phase. The fixture delays exit after
`finished` to exercise this ordering.

The Claude missing-init/retry test formerly gave the entire operation 500 ms,
including version, help and authentication probes. Under load it could time out
before sending a user frame, failing its assertion that exactly one prompt was
sent. It now uses the fixture's normal ten-second operation deadline, starting
before probes. The fake's unreleased-file wait has its own ten-second timeout,
starting later when the script reaches that step. The test requires the operation
to time out and checks that the prompt was sent once.

Two configured Codex tests exceeded the former 250 ms post-answer close budget
under Windows load and passed when rerun alone (#193). One-turn close checks then
allowed two seconds, independently of the 250 ms cleanup and reader-idle grace.
This gave the provider eight times the scheduling allowance while staying below
the session's five-second close grace. Measuring from a provider close signal
would not bound a provider that never sends that signal.

Issue #354 increases the configured Codex close allowance to 15 seconds.
Codex shares that deadline across stdout EOF, zero exit and descendant settlement.
The session allows 20 seconds for close, reserving 2.5 seconds for the verdict.
If a configured Codex run has already failed when closing starts, Codex gets two seconds.
Claude keeps two seconds for exit and settlement after stdout drain.
The run deadline and cancellation still apply.
The Codex fixtures use stdin EOF to order late output and exit. One advances
the test clock past the former two-second bound before releasing late output.
Unreleased-file waits exercise stdout that stays open, including an unfinished
frame. The fixtures start the descendant that holds stdout before completing
the turn.
Cleanup still confirms the entire tree is gone before reporting a result.

The configured Codex experimental API check waits within the startup deadline
for the required response. A fake waits for a release marker while virtual time
passes the former one-second probe window. Stalled interruption tests advance
to the input cutoff and let the fake observe EOF on the real clock.

The loaded Windows lab run in #199 overlapped process-heavy suites. Tests that
exercise real deadlines still depend on the OS scheduling all participating
processes within those bounds. This includes provider startup in the lifecycle
and inventory deadline cases, native exit and cleanup after a turn, and the
panic cleanup watchdog. A run can legitimately expire before its fixture
reaches a marker under starvation. The standard Windows job runs the suites
without that competing load. Loaded Windows verification remains a separate
check.
