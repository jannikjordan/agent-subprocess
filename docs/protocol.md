# Core protocol

Status: version 1. The Rust core implements it and the Python SDK speaks it
from 0.4. The [conformance suite](#conformance-suite) took its reference
behavior from the Python package 0.3, which ran the session logic in
process.

The JSON Schemas in [`protocol/schema`](../protocol/schema) are the
normative message definitions. This page explains how the messages fit
together. Where the two disagree, fix whichever is wrong in the same change.

## Model catalog extensions

A core advertising `model_catalog` accepts `include_models: true` on
`list_providers` for run inventory. This defaults an omitted operation to
`run`. Auth and interactive inventory ignore the flag. Each provider entry
in a requested inventory carries either `models` (possibly empty) or
`model_catalog_error`. Model entries include both picker `id` and launch
selector `model`.

A core advertising `codex_model_aliases` accepts a Codex run with
`"model_selector": {"family": "luna"}` in place of `model`. The two fields
are mutually exclusive. Plain `model` always selects a literal. Catalog
refusal codes are carried in the terminal run error. The optional
`resolved_model` reports the selected family ID or the supplied literal.
An omitted field is valid for older cores and unresolved selections.

## Overview

An SDK starts one core process per operation, by absolute path, with no
arguments. A release core started with any argument writes one line to
stderr and exits with status 2 before `hello`; it reads no stdin and starts
no provider. A debug build does the same for every command line except its
discovery probe (see Conformance suite). An operation is one run, one
provider inventory or one interactive session. The SDK and the core
exchange JSON lines over the core's stdin and stdout.

1. The core writes `hello`.
2. The SDK checks `hello`, then sends `run`, `list_providers` or
   `open_session`.
3. For a run, the core writes zero or more `event` frames. For an
   [interactive session](#interactive-sessions), the SDK sends commands
   and the core writes `session_event` frames.
4. The core writes one `finished` frame after provider cleanup and exits.
5. At any time after the operation message, the SDK can write `cancel` or
   close the core's stdin to request cancellation.

## Framing

- Each frame is one UTF-8 JSON object on one line, terminated by `\n`.
  Every frame has a string `type` field.
- The core writes only protocol frames to stdout. It writes diagnostics to
  stderr, which the SDK drains continuously and discards unless the caller
  enables a debug option. Diagnostics never contain prompt text, provider
  output or account data by default.
- Frame caps include the terminating newline:

  | Direction | Cap | Covers |
  | --- | --- | --- |
  | SDK to core | 8 MiB | A 1 MiB prompt after worst-case JSON escaping |
  | Core to SDK | 32 MiB | A 4 MiB answer snapshot after worst-case JSON escaping |

- A frame is invalid when it is over the cap, the final line is
  unterminated, it is not UTF-8 or not a JSON object, its `type` is unknown
  or out of order, or it does not match its schema.

### Frame errors

| Reader | When | Outcome |
| --- | --- | --- |
| SDK | Before a valid `hello` | `core_error`, or `timed_out` when the deadline ended the wait and `cancelled` when the caller cancelled first. No provider has started, so the SDK kills the core on every platform. |
| SDK | After `hello`, before a valid `finished` | The SDK discards that frame and every later byte, but keeps draining stdout until EOF so a blocked core write cannot stop the core from exiting. It closes the core's stdin, which requests cancellation and cleanup, and settles as described under [watchdog](#watchdog): `cancelled` if the caller had cancelled, `timed_out` if the deadline had passed, otherwise `failed` with `core_error`. |
| SDK | After a valid `finished` | Ignored. The result is already settled. |
| Core | The operation frame, attributable | A `run` frame with a valid `run_id` and `provider`, or any `list_providers` frame: the core writes a failed `finished` with `invalid_request` and starts no provider. For an inventory both entries carry `invalid_request`. |
| Core | The operation frame, not attributable | The core writes nothing more and exits with status 2. The SDK sees a core that exits without `finished` and reports `core_error`. |
| Core | After the operation frame, before `finished` | Not a cancellation. The core stops every provider process it started, waits for cleanup, and writes a failed `finished` with `invalid_request` (for an inventory, on both entries). This also holds while the core is still cleaning up after a `cancel`. |
| Core | After `finished` | Ignored. The core is exiting. |

An SDK that follows this page never sends an invalid frame, so the core
rows guard against SDK defects and protect the provider processes.

Run frames reject repeated recognized members before selector and mode
validation. Escaped keys with the same decoded spelling count as repeated.
Unknown members remain ignored. The Python encoder never emits repeated
run members.

## Versioning

- `hello.protocol` carries the protocol major version. This page and the
  schemas describe version 1. The schema IDs end in `/v1/`.
- Within a major version, changes only add optional fields. Readers ignore
  fields they do not know. Removing or retyping a field, or changing a
  rule on this page, needs a new major version. These rules apply from the
  first release of protocol version 1.
- The core, the protocol and every SDK release together under one version
  number, and each SDK pins the exact core version it bundles. A new error
  code or activity name is therefore a minor contract change: it is listed
  in the changelog, and an SDK only ever meets the values of its pinned core.
- `hello.core_version` is the core's release version.
- New request features are opt-in. The core lists the request features it
  implements on the wire in `hello.features`. The SDK sends an opt-in request field only when the
  core listed its feature (`resume_session_id` belongs to `session`), and
  the core sends an opt-in value only for a request that carried its field:
  the `report` event kind and the `report` member on any event (`reports`),
  `structured_output` and the `output_invalid` code (`output_schema`), and
  the `session_not_found` and `session_busy` codes (`resume_session_id`).
  An SDK treats an unsolicited opt-in value as a frame error. The core
  always sends `hello.features`. Inventory `features` needs no request
  opt-in. The core omits it when the entry has no verified features.
  Requests without opt-in fields see the same statuses, codes, events,
  result fields and provider arguments as before.
- The SDK adds `run_usage:true` to a run request when `hello.features`
  lists `run_usage`. The core then may send `event.kind="usage"` and
  `finished.result.usage_summary`. The usage event requires `usage_summary`
  and omits `text`, `activity` and `report`. Other event kinds cannot carry
  the summary. Both payloads use the same seven nullable unsigned 64-bit counts.
  Requests without the opt-in receive legacy frames.
- A positive `max_turns` integer requires `max_turns` in hello. The core
  accepts exact integral JSON numbers such as `1.0`. The number token uses
  the [shared exact decimal limits](#structured-output), including a 64-byte
  limit on its spelling. Omit the
  field by default. An older core receives no request when a cap is set.
  A core that refuses the cap sends `limit_unsupported` with a remedy.
  A verified cutoff sends `failed` with `limit_turns`, `limits_hit` set
  to `["max_turns"]` and `partial_text` set to the bounded answer earned
  before cutoff. Both fields are required for that outcome. The wire schema
  caps `partial_text` at 4,194,304 Unicode characters. The core enforces a
  4 MiB UTF-8 answer budget when building the text. These codes
  and fields require the request opt-in and do not change protocol major 1.
- `answer_deltas=true` requires the `answer_deltas` hello bit. SDKs omit false;
  the core treats an explicit false as absent and rejects non-booleans.
  This bit adds a run selector, with no new event kind. Default Claude
  `answer_delta` events remain valid without it. Wire support does not
  establish a verified provider route. [Delta contract](session-contract.md#answer-deltas)
- The interactive session is opt-in as a whole (feature `interactive`):
  the `open_session` frame, the commands, `session_event`, the session
  result of `finished` and the codes `turn_active`, `session_closing` and
  `unsupported_operation` appear only in a session the SDK opened.
  Configured runs and native tool requests can also carry an error `reason`.
  A run uses `run_error_code`, an inventory uses the shared codes
  except resume errors, and a session uses `session_error`. See
  [interactive sessions](#interactive-sessions).
- An SDK requires `interactive_permission_modes` in `hello.features` before
  requesting `auto_review` or `full_access`. Without it, the SDK returns
  `unsupported_setting` locally and sends no frame. Provider inventory lists
  `interactive_auto_review` and `interactive_full_access` only for verified
  provider modes. Version 0.5.1 advertises both features for compatible
  Claude Code and Codex installations. Version 0.5.0 omits both and returns
  `unsupported_setting` before launch or mode switch. The core adds no
  isolation in either elevated mode. Codex `auto_review` uses Codex's own
  `workspace-write` sandbox. Codex `full_access` disables Codex's sandbox.
  [Verification](verification.md#interactive-release-evidence)
- Version 0.5.1 adds `interactive_ephemeral` to `hello.features`. See
  [opening](#opening) for retention checks. The release does not implement
  `reports` or `output_schema`. Later cores list both; see
  [structured output](#structured-output) and [task reports](#task-reports).
- `turn_usage` advertises optional `usage_summary` on session `usage` and
  `turn_finished` event data. Both use the shared `run_usage` schema.
  A missing summary indicates unknown usage. The feature bit describes
  the wire fields, and interactive inventory carries route qualification.

A usage event replaces the previous reading. An all-null observation clears
it. The core retains accepted accounting before trying to enqueue the event
and omits the terminal summary if every count is unknown. A terminal result
from the core is authoritative, including when it omits the summary. If the
SDK must synthesize a terminal result, it uses the latest validated reading.
The SDK keeps received usage events through ordinary queue overflow.
A full usage reserve coalesces its newest pending event into the latest snapshot.
The terminal frame bypasses this reserve.
Discovery rows for `run_usage` and `live_usage` use the existing
`[feature, profile, retention]` shape and qualify default options.
Request tags are local to the SDK and have no wire representation.

## Starting the core

On macOS and Linux the core calls `setsid` when it starts, so an SDK can
start it as a plain child and no provider can open the host's terminal. If
the core already leads a process group or session, the call has no effect:

- An SDK that starts the core in a new session gets the same result.
- An SDK that starts it in a new process group only, or a launcher that
  does, leaves the core and its providers in the host's session with its
  terminal.

Until the core has made this call it is still in the host's process group,
so a terminal Ctrl-C can end it. The call is done before `hello`, and no
provider has started by then.

Terminal sign-in and the auth inventory need the caller's session. For
these two operations an SDK that starts the core as a plain child sets
`AGENT_SUBPROCESS_CORE_INHERIT_TERMINAL=1` in the core's environment. The
core then leaves only the host's process group. For every other operation
the SDK removes the variable from the core's environment, because a value
set in the host would give providers the terminal. The variable is internal
to SDKs: `env_passthrough` refuses it and no provider receives it. Windows
ignores it.

A core that cannot leave the host's session for any other reason exits
before `hello`.

## Handshake

The SDK sends nothing until it has read and checked `hello`. The handshake
counts against the caller's deadline, and the outcome depends on what ends
it:

- The deadline passes before `hello` arrives: `timed_out` with `timeout`.
- The caller cancels before `hello` arrives: `cancelled` with `cancelled`.
- Otherwise `core_error`: the first frame is malformed, oversized or not
  `hello`, `protocol` is not the major version the SDK implements,
  `features` does not list a feature the request opts into (a missing list
  is empty), or the core exits or closes stdout without writing `hello`.

No provider process starts before the operation message, so in each of
these cases the SDK kills the core on every platform and has made no write
attempt. Conformance cases assert both, and that no fake CLI was launched.

The first of these causes wins, in the order the SDK observed them; a
deadline that falls on the same clock tick as an observation counts first.
A cause does not interrupt a launch still in progress: the launch stays
pending, and a core that attaches after a cause is killed at once, on POSIX
too. Only watchdog expiry abandons a launch that never attaches. The result
settles once the core has exited. The first cause, or an earlier exit of
the core, arms the [watchdog](#watchdog): when the OS refuses the kill, or a
descendant keeps stdout open after the core exited, expiry settles the
operation as `failed` with `core_error`.

## Messages

| Direction | Frame | Schema | Content |
| --- | --- | --- | --- |
| core to SDK, first | `hello` | [hello](../protocol/schema/hello.schema.json) | `protocol`, `core_version`, `features` |
| SDK to core | `run` | [run](../protocol/schema/run.schema.json) | `run_id`, `provider`, `cwd`, `prompt`, `model`, `effort`, `permissions`, `deadline_seconds`, optional `executable`, opt-in `session`, `resume_session_id`, `output_schema`, `reports` |
| SDK to core | `list_providers` | [list-providers](../protocol/schema/list-providers.schema.json) | `include_usage`, `deadline_seconds`, optional `executables` per provider |
| SDK to core | `cancel` | [cancel](../protocol/schema/cancel.schema.json) | No fields |
| core to SDK | `event` | [event](../protocol/schema/event.schema.json) | `run_id`, `provider`, `sequence`, `kind`, `text`, `activity`, opt-in `report` |
| core to SDK, last | `finished` | [finished](../protocol/schema/finished.schema.json) | A run `result` and optional `truncated`, or the inventory `providers` |

The frames of an [interactive session](#interactive-sessions) are listed
there.

[`message.schema.json`](../protocol/schema/message.schema.json) accepts any
single frame. [`common.schema.json`](../protocol/schema/common.schema.json)
holds the shared types.

### Run

The SDK assigns the run ID before it starts the core, so it can route
events and cancellation from the first moment. The core echoes the ID in
every event and in the result. `prompt` is text: the SDK reads prompt files
(a regular file, at most 1 MiB plus one byte read, strict UTF-8) and the
core never opens them. `deadline_seconds` is the remaining budget when the
SDK writes the frame; the core counts it from its receipt of the complete
request frame (see [deadlines](#deadlines-and-cancellation)). An SDK rejects a deadline that is not a finite
number above zero with `invalid_request` before it starts the core, because
JSON cannot carry infinity or NaN.

The core validates the remaining values: the working directory must exist,
`model` and `effort` must be plain identifiers, the prompt must be nonempty
UTF-8 within 1 MiB and free of NUL, and the permission profile must be
supported on this host. Each failure is a `finished` result, never a
protocol error.

`session` (opt-in feature `session`) is `ephemeral`, the default, or
`persistent`. An ephemeral run keeps no native session (Claude
`--no-session-persistence`, Codex `--ephemeral`). A persistent run drops
that flag so the CLI stores the session. The result's
`native_session_id` names it, also when the run failed or was cancelled
after the ID was observed. Claude persistent runs also send
`--system-prompt-snapshot off`, so each launch's own restrictions apply.
`resume_session_id` continues such a session: it needs `persistent` and a
lowercase canonical UUID, otherwise `invalid_request` before any launch.
Claude gets `--resume <id>`; Codex gets every option of a fresh run, then
`-C <cwd>`, then `resume <id> -`, and each side is checked against its own
help (`codex exec`, `codex exec resume`, whose usage line must name that
subcommand and its `SESSION_ID`). A resumed run is held to its
permission profile exactly like a fresh one. The CLI looks the ID up in
the selected provider's own session store. When it reports at startup that
it found no session with that ID, the run ends `failed` with
`session_not_found`; the same text later in a run, or naming another ID,
is an ordinary failure. A UUID can exist in more than one store, so the
core cannot tell whose ID it is: callers bind each stored ID to the
provider, account and workspace that created it and resume only there.
A request that carries `resume_session_id` must send a string; `null` is
`invalid_request`. A persistent Claude run reports the session ID from its
first record, so a run refused for its tools still returns it.
A provider without passing live evidence for sessions answers a
persistent request with `unsupported_setting` before any launch.

```jsonl
{"type":"hello","protocol":1,"core_version":"0.14.0","features":["auth","claude_gui_auth","operation_facts_v1","install_cli","run_user_cli","run_usage","turn_usage","max_turns","usage_headroom","image_input","session","interactive","interactive_event_credit","interactive_permission_modes","interactive_ephemeral","interactive_app_tools","app_tools_multi_server","app_tools_system_prompt","output_schema","reports","answer_deltas","workspace_trust","approval_policy","native_tools","tool_inventory","app_tools","auth_source","model_catalog","codex_model_aliases"]}
{"type":"run","run_id":"6f1c2a9e","provider":"claude","cwd":"/work/analysis","prompt":"Read task.md and follow its instructions.","model":"haiku","effort":"low","permissions":"workspace_read","deadline_seconds":118.5}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":1,"kind":"started","text":null,"activity":null}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":2,"kind":"activity","text":null,"activity":"turn_started"}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":3,"kind":"answer_delta","text":"Read","activity":null}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":4,"kind":"answer_snapshot","text":"Ready.","activity":null}
{"type":"finished","result":{"run_id":"6f1c2a9e","provider":"claude","status":"succeeded","text":"Ready.","error":null,"native_session_id":"test-session","actual_model":"test-model","usage":{"output_tokens":2}}}
```

A cancelled run whose core writer queue overflowed:

```jsonl
{"type":"cancel"}
{"type":"finished","result":{"run_id":"6f1c2a9e","provider":"codex","status":"cancelled","text":null,"error":{"code":"cancelled","message":"The run was cancelled."},"native_session_id":null,"actual_model":null,"usage":null},"truncated":true}
```

#### Structured output

The SDK may send `output_schema` after a hello that lists that feature.
Without the bit, the SDK reports `core_error` before its first write.
The core checks the deadline and selectors first. An invalid selector
returns `invalid_request`. A valid but unverified route returns
`unsupported_setting` before schema validation, workspace policy or CLI
discovery. On an eligible route, the core validates the schema before
checking the workspace. A compatible CLI must declare the schema option.

The schema root is a closed object. Each object has 1-100 properties,
lists each property exactly once in `required`, and sets
`additionalProperties` to false. Arrays have one item schema. Typed
scalars are `string`, `boolean`, `integer`, `number` and `null`.
Scalar enums have 1-100 distinct values of the specified type. A non-root
`anyOf` has 2-8 branches without a direct union branch. Typed nodes allow
`title` and `description`. Unions allow `description`. Other keywords,
references and formats are outside the subset. The compact UTF-8 schema
limit is 16 KiB, with up to 10 schema nodes on a path.

Both schema and output use strict UTF-8 JSON with Unicode scalar strings.
Duplicate decoded names fail at every level, including repeated schema or
output fields. Each payload has at most 32 containers along a path and
65,536 values including the root. Numbers use exact decimal comparison.
Tokens have up to 64 bytes, explicit exponent magnitude up to 999, up to 34
significant digits and adjusted exponent from -308 through 18 for nonzero
values. Values are within the signed 64-bit endpoints. Signed zero
normalizes to zero, integral decimals satisfy `integer`, and booleans are
distinct from numbers. Equivalent number spellings count as one enum value.

On opted-in success `result.structured_output` is a validated object of
up to 1 MiB compact UTF-8 JSON. Validation has a 1,000,000-step budget and
counts toward the deadline. The field is absent on failure and on
ordinary runs. An invalid schema gives `invalid_request`. An invalid,
missing or ambiguous final object after otherwise successful completion
gives `output_invalid`. Native framing defects retain `protocol_error`.
A resumed Claude launch preserves `session_not_found` when its startup
diagnostic identifies the exact requested session. A structured result
must come from the current primary invocation.
A malformed or unsolicited structured result from the core gives
`core_error`. [Provider handling](providers.md#structured-output)

#### Task reports

The SDK may send `reports` after a hello that lists that feature. It
declares 1-16 milestone types, each with 1-16 required fields typed
`string`, `number`, `integer` or `boolean`. Names match
`[A-Za-z][A-Za-z0-9_]{0,63}`. A run selects at most one of `output_schema`,
`reports` and `answer_deltas=true`. Any combination is `unsupported_setting`
before either payload is read. Codex reports need a fresh ephemeral run. Then the core checks
the route's live evidence and returns `unsupported_setting` with the
remedy before validating the spec, the workspace or the CLI. On an
eligible route an invalid spec is `invalid_request`, and a CLI whose
help lacks the instruction option is `unsupported_setting` naming it.
Fresh ephemeral `prompt_only` Codex runs have live evidence on macOS,
Linux x64 and Windows 11. Claude requires the full fresh ephemeral,
fresh persistent and resume sequence to qualify on a platform.

The core adds one fixed instruction built from the declared names and
types. The model may then put a line `@@report {"name":...,"fields":{...}}`
in its primary answer. The core turns each accepted line into a `report`
event and strips it from answer text and the result. Malformed, quoted,
undeclared or nested lines in the current answer stay text. Claude's
foreign-session, nested and replayed records cannot mutate answer or result
state. Tool-profile checks still apply to those records. A `report` event carries `report`
with `name` and exactly the declared `fields`, and `text` and `activity`
are null. Strings hold at most 1024 UTF-8 bytes and numbers keep their
exact decimal value. Reports are provisional display data: a model can
omit, repeat or invent them, and the writer drops them like activity under
pressure. An SDK rejects a report of an undeclared type, a wrong field type,
a `report` member on another kind and any report without the opt-in as a
frame error. [Provider handling](providers.md#task-reports)

#### Session writer claims

The core claims a native session before launching a persistent resume.
Interactive sessions use the same claim on resume and take it as soon as
the provider has created the store and reported a fresh native ID. A
resume of a missing store returns `session_not_found`. A conflicting
library operation finishes with `session_busy`. The core releases the
claim after provider cleanup and before it sends `finished`, even when
the operation fails.

The key hashes the provider, the store directory's filesystem identity
and the native ID. The core uses the device and inode on POSIX and the
volume serial number and file index on Windows. The store comes from
the effective launch environment. Claude uses
`CLAUDE_CONFIG_DIR` or `.claude` in its default home. Codex uses
`CODEX_HOME` or `.codex` in its default home. Restricted launches omit
the store overrides and use the provider's default. Aliases that
resolve to the same store compete for the same claim.

Empty lock files stay in the OS account's claim directory. That directory
is `Library/Application Support/agent-subprocess/claims` under the account
home on macOS, `.agent-subprocess/claims` under the account
home on Linux, and `agent-subprocess\claims` under the Windows Local AppData
known folder. The core takes an exclusive, non-blocking OS lock on the
file. POSIX claim directories and files use modes 0700 and 0600. The core
refuses symbolic links and writable ancestors outside the account's
control. On macOS, extended ACLs may contain deny entries only. On
Windows, the claim directory under Local AppData must be on a directly
mounted local fixed drive. A substituted or remote drive returns
`core_error` before the claim directory is opened or created. The core
checks ancestry from the volume root, rejects reparse points and requires
an owner-only lock file DACL. The default Windows system directories may
grant permission to add a subdirectory, which does not permit replacing
a verified child. A store resolution or writer
claim setup failure returns `core_error`.

On Linux, the account home comes from the OS user database, ignoring `HOME`
and XDG overrides. Ancestry is verified from `/`: directories must belong to
root or the account and must not allow group/world writes, including the
POSIX ACL mask. Both `.agent-subprocess` and `claims` must be account-owned
0700 directories; empty lock files must be account-owned 0600 regular files.
Existing directories are never chmodded. A group-writable home or ancestor
still fails. For `core_error`, stop library operations, then have the account
owner or administrator repair ownership, permissions or symlinks. Do not
remove or replace lock files while any library operation may be active.

Linux upgrade and rollback across this location change require stopping all
library operations for the account, including fresh interactive sessions,
and switching all callers together. Versions 0.5.0 and 0.5.1 use the old
`.local/state/agent-subprocess/claims` location. The core does not inspect,
copy, rename or delete legacy locks. Empty files need no transfer; provider
stores and native session IDs are unchanged, so previous sessions can resume.
Concurrent old and new cores do not coordinate. A rolling upgrade is unsupported.
NFS homes assume trusted administration and working OS file locking (`flock`);
there is no cross-host coordination guarantee.

Claims coordinate library processes running as the same OS user. Native
CLI writers and writers under other OS accounts are outside this lock.

### Host authentication

The SDK requires `auth` in `hello.features` before sending an auth request
or an auth inventory. The initial `auth` frame identifies its `auth_id`,
`provider` and `action` (`status`, `sign_in` or `sign_out`). It carries
`deadline_seconds` and may override the executable. Sign-in also requires
`method` (`browser`, `device`, `gui` or `terminal`). Authentication rejects
executable argument prefixes. The route check can refuse a method before
starting a CLI.

If hello also advertises `operation_facts_v1`, the SDK sends
`"operation_facts_v1": true` on an auth inventory request. Each entry must
then include `operation_facts_v1.auth` with `minimum_version` and a nullable
`reason`: `cli_missing`, `cli_too_old`, `auth_check_failed` or
`unsupported_setting`. A detected path and parsed version are reported in
the existing `executable` and `version` fields, including when a candidate
fails the version floor. A legacy request receives the existing inventory
shape with string-or-null `feature_checks.auth`. A core advertising
`claude_gui_auth` also includes `operation_facts_v1.gui_sign_in` on opt-in
auth inventory. It contains a nullable `reason`. A null reason means the
Claude candidate passed preflight, with browser and callback checks
deferred. On macOS, if the desktop access check fails, inventory reports
`desktop_unavailable` and a GUI sign-in request finishes with
`auth_terminal_required` before login launch. The SDK requires
`claude_gui_auth` before sending `method="gui"`.

Progress frames have type `auth_event`, repeat the auth identity and
carry a contiguous `sequence` starting at 1. The core sends `started`
before at most one `browser_challenge`, `device_challenge` or
`terminal_started`, or `gui_started`. Sensitive challenge values exist
only in their event payloads. Both Claude launch events carry an empty
`data` object. `gui_started` follows confirmed child launch. The CLI's standard handles are separate from the protocol
transport. The core can send `{"type":"auth_keepalive"}`
while waiting. This frame carries no progress or sequence number and lets
the core detect a disconnected stdout reader. The last line has type
`finished` with an
`auth` member, exclusive of the run, inventory, session and trust result
members.
It repeats the auth identity and carries `outcome`, `status`, `plan`,
`error` and `cancellation`. See the [request and result
schema](../protocol/schema/auth.schema.json) and the [event
schema](../protocol/schema/auth-event.schema.json).

`cancel` or stdin EOF stops the operation. Invalid attributable requests
return `invalid_request`. Unattributable initial frames exit without a
provider launch. Invalid mid-operation input stops the provider and reaps
its process before settlement. On invalid core output, the SDK closes
stdin, discards output and lets the existing watchdog settle the transfer.
A watchdog expiry leaves the core responsible for its process tree and
locks. Codex cancellation waits briefly for a late login ID when necessary,
attempts the provider cancel RPC when it has an ID, and reaps the App Server
before taking any follow-up snapshot.

For Claude GUI sign-in, unsafe cleanup takes precedence over invalid input,
cancellation and deadlines. The core returns `auth_cleanup_unsafe` with an
unknown account and skips verification. The core retains ownership and
the store claim while it continues cleanup after reporting that result.
With safe cleanup, invalid input
wins over cancellation, which wins over the deadline. After confirmed
launch the core reads fresh status on a separate verification budget even
if the operation was interrupted. It reports an ineligible account as
`subscription_required`, unreadable status as `auth_check_failed`, and a
verified signed-out account as `auth_terminal_required` when no interruption
wins. A fresh probe also runs if the Unix exec gate opened before the
launch could be confirmed. Timeout results retain `timed_out` even if
status verifies an eligible account. A watchdog result always has unknown status. Timeout guidance
depends on whether the SDK validated `gui_started`.

### Workspace trust

The SDK requires `workspace_trust` in `hello.features` before sending a
workspace trust request. The operation has its own `operation_id`,
provider, action, workspace and deadline. It accepts cancel or stdin EOF
and returns one `finished.workspace_trust` result. That result is exclusive
of the run, inventory, session and auth result members. The [workspace
trust schema](../protocol/schema/workspace-trust.schema.json) defines the
request and the independent mutation and helper states.

Workspace trust uses the provider CLI's profile permission model. The host
is responsible for profile permissions and must exclude other writers
through readback and helper shutdown. Path alias checks and replacement
detection still apply.

### Provider inventory

An inventory has no events. `finished.providers` always holds two entries,
`codex` then `claude`, each with its own `error`, `limits` and
`usage_status`. `resets_at` is an RFC 3339 UTC time or null.

```jsonl
{"type":"list_providers","include_usage":true,"deadline_seconds":15,"executables":{"codex":["/opt/tools/codex"]}}
{"type":"finished","providers":[{"provider":"codex","executable":"/opt/tools/codex","version":"codex-cli 0.171.0","compatible":true,"auth_status":"signed_in","auth_source":"subscription","plan":"plus","limits":[{"kind":"session","used_percent":0.0,"resets_at":"2026-11-07T02:40:00+00:00","window_minutes":300}],"usage_status":"available","error":null},{"provider":"claude","executable":null,"version":null,"compatible":false,"auth_status":"unknown","plan":null,"limits":[],"usage_status":"unavailable","error":{"code":"cli_missing","message":"Install the requested official provider CLI."}}]}
```

The `auth_source` hello feature advertises an optional `auth_source` member
on provider entries, one-shot run results and session results. The only
values are `"subscription"` and `"api_key"`. Omission means there is no
verified category. Older SDKs ignore the member. No request option is required.

### Executable overrides

`run.executable` and `list_providers.executables` keep the semantics of the
Python `executables` option: an absolute executable path, optionally
followed by fixed launcher arguments, as a list. The core passes the list
directly to the OS, never through a shell, and appends the provider
arguments. On Windows the executable must be a native `.exe`. Without an
override the core runs discovery on its own trusted environment.

### Install CLI

A core that advertises `install_cli` in hello accepts one `install_cli`
request with `operation_id`, `provider`, `deadline_seconds` and optional
`custom_executable`. SDKs set `custom_executable` when the caller configured
an override. A request grants consent to execute the fixed installer recipe.
The SDK may send `cancel` while the operation runs.

The core returns one `finished.install_cli` result with the same identity.
An `installed` result includes the verified `destination` and the matching
`selected` path and version. An `error` result includes a typed error.
`installer_selection_mismatch` carries a verified destination and, when
one could be selected, ordinary discovery's path and version.
`installer_unavailable` includes the official setup URL and a remedy.
The installer result carries no subprocess output.

Negotiated auth inventory may include `operation_facts_v1.install_cli`
with the bootstrap source, setup URL, unavailability reason and remedy.
Installer availability is independent of the installed CLI's status.
[Installer schema](../protocol/schema/install-cli.schema.json)

## Ordering

- `hello` is the first frame from the core and `finished` is the last.
  Both operations end with exactly one `finished`, after provider cleanup,
  including on timeout, cancellation and startup failure. The core exits
  after writing it.
- `event` frames carry `sequence` numbers that start at 1 and have no gaps
  among the frames the core actually wrote.
- Counts are unsigned 64-bit integers: `sequence`, the `usage` values and
  `window_minutes` range up to 18446744073709551615. A reader rejects a
  larger value, and the schemas carry the same maximum. JSON numbers that
  equal an integer, such as `1.0`, are accepted for these fields.
- Decoded core numbers must have a stored decimal exponent of at least
  -1999999999999999997 and an adjusted exponent of at most
  999999999999999999 (stored exponent plus significant digit count minus
  one). These bounds apply before removing trailing zeros, including to
  zero, independently of the Python decimal backend or caller context.
- If stdin closes before the operation message arrives, the core starts
  nothing and exits without `finished`.

## Public events

The SDK turns frames into the public session contract:

- Each `event` frame becomes one public event of the same kind, a
  `report` event with its typed report.
  `finished` becomes the public `finished` event carrying the result, and
  settles the result at once. The SDK reaps the core process separately
  and never makes the caller wait for its exit.
- The SDK renumbers public events so their sequence numbers start at 1 and
  stay contiguous, whatever either side dropped.
- The SDK queue holds 128 pending public events. When it first overflows,
  the SDK drops further live updates. The core's own writer queue holds at
  most 256 frames. When it is full, the core drops further `activity`,
  `report` and `answer_delta` frames, keeps the latest `answer_snapshot` and a reserved
  slot for `finished`, and sets `truncated: true` on `finished`. It never
  reports truncation as an event: `stream_truncated` is reserved for the
  SDK, and the event schema rejects it from the core.
- If either side truncated, the SDK emits exactly one `activity` event with
  `stream_truncated` immediately before `finished`. The result stays
  authoritative.

## Deadlines and cancellation

- The SDK starts a monotonic deadline when the public operation is called,
  so startup and the handshake count. It sends as `deadline_seconds` the
  budget left at the write, measured on its own clock. The core starts its
  clock when it has received the complete request frame, not at `hello`.
  Each side counts the time before the write once, on its own clock: time
  the SDK spends before reading `hello` or before writing does not shorten
  the run a second time. Only pipe transit of the request goes uncounted.
- The frame is encoded before the core starts and the budget is stamped
  into a fixed-width slot. The last clock check before the write only
  authorizes it: a deadline that passes before that check means no request
  is written and the operation times out.
- The core checks the deadline before anything else in the request. A
  budget that ran out before the core acts on the frame times out (for an
  inventory, in both entries) before any setting, path or override is
  validated and before any provider process starts.
- A request still not fully written when the deadline passes is aborted:
  the SDK closes stdin, so the core sees a truncated first frame and exits
  without `finished`, and the operation settles `timed_out` at EOF and exit.
- The deadline bounds provider processes and the output that decides
  their result, not the cleanup after them. The core accepts output only
  before the deadline, by the clock, even when it runs late, and a CLI's
  exit counts only when the core observed it within the budget. A
  descendant can hold the output streams open after the exit: the core
  reads them until they end, the deadline passes, or the forced stop
  leaves them open. Each stop round allows 250 ms of reader idle time.
  The idle window starts once every unfinished reader has been polled
  after exit and returned Pending (no bytes available to that read call).
  A reader that has not been polled cannot start the idle clock. Consuming
  stdout records or stderr bytes restarts the window. The operation deadline
  and cancellation still bound every phase. Two idle windows leave an
  open-stream error even when the writer escaped the process group or
  holds a duplicated handle outside the Windows job. Empty containment
  does not extend the drain to the deadline.
- A CLI whose exit the core observes only after the deadline times out.
  After an exit observed in time, a run with a terminal record decoded in
  time keeps that result however the drain ends, even when the drain,
  settling orphans or writing `finished` ends after the deadline. Without
  one it times out at the deadline, or fails with `protocol_error` for a
  stream left open. Such a
  `finished` is within the budget by these rules, so the SDK accepts it
  when it reads it after its own deadline, up to watchdog expiry.
- Required probes (help and account status) fail the same way when their
  output is incomplete. Optional metadata does not fail the operation: the
  version is left out, and Codex usage is reported without limits when the
  plan was read.
- The core enforces the budget on every provider process, including the
  version and account probes. It confirms provider cleanup before it
  writes `finished`.
- A `cancel` frame and stdin EOF both request cancellation. Further
  `cancel` frames, and any frame after `finished`, have no effect. The
  core reads stdin and writes stdout on separate tasks, so cancellation,
  deadlines and cleanup never wait on a stalled stdout reader.
- Stdin EOF also covers a dead SDK host: the core requests termination
  of every provider process it owns at once, and exits once that cleanup
  is confirmed.

## Watchdog

The watchdog is defined by what the SDK can observe: frames it has read
and validated, and the core process exiting. It cannot observe when the
core writes a frame.

- The SDK starts one 30 second watchdog at the first of: the deadline
  passing, the SDK writing `cancel`, the SDK closing the core's stdin (for
  caller cancellation, after a [frame error](#frame-errors) or at stdout
  EOF), or the core exiting.
- Process exit alone never settles the operation. A core can write
  `finished` and exit before the SDK has read the frame, so after the core
  exits the SDK keeps reading stdout until EOF.
- The operation settles at the first of these observations:
  1. The SDK reads and validates `finished` before the watchdog expires.
     That frame is the result.
  2. Stdout reached EOF without a valid `finished` (none arrived, or an
     invalid frame came first and everything after it was discarded), and
     the core has exited. The SDK closes the core's stdin when stdout ends
     and waits for the exit. It then synthesizes the result: `cancelled`
     when the caller cancelled, `timed_out` when the deadline had passed,
     otherwise `failed` with `core_error`.
  3. The watchdog expires. This takes precedence over every other outcome:
     the result is `failed` with `core_error`, the SDK closes the core's
     stdin, stops reading its stdout and closes its stdout read handle.
     With the read end closed, a core still writing gets `EPIPE` (or
     `SIGPIPE`) instead of blocking on a full pipe, so it can finish
     cleanup and exit. This also covers a core that exited while a leaked
     descendant holds stdout open.
- Whenever the SDK stops draining stdout, at EOF or at watchdog expiry, it
  closes its read handle. It never keeps an undrained handle open.
- After an invalid frame the SDK discards the frame and every later byte,
  `finished` included, but keeps draining stdout until EOF. A core blocked
  on a full pipe could otherwise never finish cleanup and exit.
- A settled result is final. A `finished` frame that arrives after the
  watchdog expired is never read as a result.
- Settling ends the caller's wait, not the watchdog. After a `finished`
  frame the SDK closes the core's stdin, which arms the watchdog if nothing
  did before, and the watchdog runs until the core has exited and stdout is
  closed. A core that stays alive past expiry is given up as above, closed
  pipes and, on Windows, the kill, while the settled result stays as it was.
  The same holds after the SDK settled on its own failure.
- After a successful handshake, watchdog expiry on POSIX does not kill the
  core, so the core stays the owner of provider cleanup until it exits on
  its own. (Before `hello` the SDK kills the core on every platform, as
  described under the handshake.) On Windows the SDK kills the core at
  watchdog expiry, and the core's job object ends the provider tree.
- Partial answer text never turns an interrupted run into a success, and
  public sequence numbers stay contiguous.
- For an inventory, a core failure yields the usual two entries, `codex`
  then `claude`, each with `error.code` `core_error`.

## Interactive sessions

An interactive session is the third operation, opt-in feature
`interactive`: one core process per open chat, alive until the app closes
it. It carries frames in both directions after the operation frame. A
core that implements it lists `interactive` in `hello.features`; the
provider inventory says which providers support it. Restricted runs are
unchanged.

A peer advertising `interactive_event_credit` also supports the optional
[event window and terminal command barrier](#negotiated-interactive-event-credit).

1. The core writes `hello`; the SDK checks it and writes `open_session`.
2. The core starts the provider, attests it and writes a `session` event.
3. The SDK writes commands (`send`, `approval_reply`, `interrupt`,
   `set_mode`, `set_title`, `close`) at any time; each gets exactly one
   `command_result` event.
4. The core writes `session_event` frames for the session and its turns.
5. After `close`, `cancel`, stdin EOF, a startup failure or the provider's
   exit, the core drains, cleans up and writes `finished` with a session
   result last.

| Direction | Frame | Schema | Content |
| --- | --- | --- | --- |
| SDK to core | `open_session` | [open-session](../protocol/schema/open-session.schema.json) | `session_ref`, `provider`, `cwd`, `permissions` (`user_cli` or `app_tools`), `workspace_trusted`, `approval_mode`, optional `model`, `effort`, `session`, `resume_session_id`, `title`, the four bounds, `executable`, `env_passthrough`, `trust_workspace`, `acknowledge_unrestricted`. App-only sessions use the shape below. |
| SDK to core | commands | [session-command](../protocol/schema/session-command.schema.json) | `command_id` and the command's fields |
| SDK to core | `cancel` | [cancel](../protocol/schema/cancel.schema.json) | Drains like `close`, without a `command_result` |
| core to SDK | `session_event` | [session-event](../protocol/schema/session-event.schema.json) | `session_ref`, `provider`, `sequence`, `kind`, `turn_id`, `data` |
| core to SDK, last | `finished` | [finished](../protocol/schema/finished.schema.json) | `session`: `session_ref`, `provider`, `status`, `error`, `native_session_id`, optional [`auth_source`](#provider-inventory) |

```jsonl
{"type":"hello","protocol":1,"core_version":"0.14.0","features":["auth","claude_gui_auth","operation_facts_v1","install_cli","run_user_cli","run_usage","turn_usage","max_turns","usage_headroom","image_input","session","interactive","interactive_event_credit","interactive_permission_modes","interactive_ephemeral","interactive_app_tools","app_tools_multi_server","app_tools_system_prompt","output_schema","reports","answer_deltas","workspace_trust","approval_policy","native_tools","tool_inventory","app_tools","auth_source","model_catalog","codex_model_aliases"]}
{"type":"open_session","session_ref":"s-41","provider":"claude","cwd":"/work/app","permissions":"user_cli","workspace_trusted":true,"approval_mode":"ask","model":"haiku","env_passthrough":["ANTHROPIC_BASE_URL"]}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":1,"kind":"session","turn_id":null,"data":{"native_session_id":null,"state":"awaiting_attestation","approval_mode":"ask","model":"haiku","cwd":"/work/app","title":null,"title_source":"unknown"}}
{"type":"send","command_id":"c1","text":"Add a test for parse()."}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":2,"kind":"command_result","turn_id":null,"data":{"command_id":"c1","outcome":"accepted","error":null}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":3,"kind":"turn_started","turn_id":"t1","data":{"command_id":"c1"}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":4,"kind":"session","turn_id":null,"data":{"native_session_id":"7d0b3c4e-2f1a-4c55-9a7e-1b2c3d4e5f60","state":"attested","approval_mode":"ask","model":"haiku","cwd":"/work/app","title":null,"title_source":"unknown"}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":5,"kind":"approval_request","turn_id":"t1","data":{"request_id":"a1","kind":"tool","call_id":"k1","decisions":["allow","deny","cancel"],"preview_complete":true,"action":{"tool":"Write","input":{"file_path":"/work/app/test_parse.py","content":"def test_parse(): ..."},"paths":["/work/app/test_parse.py"]}}}
{"type":"approval_reply","command_id":"c2","request_id":"a1","decision":"allow"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":6,"kind":"command_result","turn_id":null,"data":{"command_id":"c2","outcome":"accepted","error":null}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":7,"kind":"approval_resolved","turn_id":"t1","data":{"request_id":"a1","reason":"answered","decision":"allow"}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":8,"kind":"answer_snapshot","turn_id":"t1","data":{"text":"Added test_parse.py."}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":9,"kind":"turn_finished","turn_id":"t1","data":{"outcome":"completed","error":null}}
{"type":"set_title","command_id":"c3","title":"Parser tests"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":10,"kind":"command_result","turn_id":null,"data":{"command_id":"c3","outcome":"rejected","error":{"code":"unsupported_operation","message":"The provider cannot rename an open session."}}}
{"type":"interrupt","command_id":"c4"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":11,"kind":"command_result","turn_id":null,"data":{"command_id":"c4","outcome":"accepted","error":null}}
{"type":"set_mode","command_id":"c5","approval_mode":"plan"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":12,"kind":"command_result","turn_id":null,"data":{"command_id":"c5","outcome":"accepted","error":null}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":13,"kind":"session","turn_id":null,"data":{"native_session_id":"7d0b3c4e-2f1a-4c55-9a7e-1b2c3d4e5f60","state":"awaiting_attestation","approval_mode":"plan","model":"haiku","cwd":"/work/app","title":null,"title_source":"unknown"}}
{"type":"close","command_id":"c6"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":14,"kind":"command_result","turn_id":null,"data":{"command_id":"c6","outcome":"accepted","error":null}}
{"type":"finished","session":{"session_ref":"s-41","provider":"claude","status":"closed","error":null,"native_session_id":"7d0b3c4e-2f1a-4c55-9a7e-1b2c3d4e5f60"}}
```

### Opening

The core validates `open_session` before it starts any provider and
answers a refused setting with a failed `finished`. With `user_cli`, missing
or false `workspace_trusted` returns `invalid_request`. A `resume_session_id` that
isn't a lowercase canonical UUID, a missing working directory or a reserved
name in `env_passthrough` also returns `invalid_request`. The core reserves
its telemetry variables, `CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS`
and its own [terminal variable](#starting-the-core). It excludes the last two
from the child environment. Unknown or unavailable
approval modes and a provider without interactive support return
`unsupported_setting`. Another library writer on the same native session
returns `session_busy`.
`startup_timeout_seconds` (default 120) bounds the start until the session
is ready; expiry finishes `timed_out` with `timeout`.

The SDK sends `session: "ephemeral"` only when hello advertises
`interactive_ephemeral`. Otherwise the SDK returns `unsupported_setting`
without writing the request. Omission keeps the persistent default.
Combining an ephemeral open with `resume_session_id` or `title` returns
`invalid_request`. An open ephemeral session rejects `set_title` and
`set_mode` with `unsupported_operation`. Ephemeral sessions check the
[CLI version and banner](session-contract.md#interactive-sessions).
Claude launch also requires `--no-session-persistence` in the CLI help.
Codex receives `thread/start.ephemeral: true` and must report an ephemeral
thread with no on-disk path. If an effort was requested, Codex must report that
effort before the thread becomes ready. A mismatch returns
`unsupported_setting` with `session_retention_mismatch` or
`effort_mismatch`.

The approval modes are `ask`, `accept_edits`, `plan`, `auto_review` and
`full_access`. Each open, resume or switch to an available `full_access`
mode requires `acknowledge_unrestricted: true` on that frame. Omission or
`false` returns `permission_denied` with reason
`unrestricted_ack_required`. A malformed acknowledgement returns
`invalid_request`. Selecting `auto_review` is its opt-in. The SDK omits
the acknowledgement for legacy modes.

Workspace trust for `user_cli`. `workspace_trusted: true` is the app's acknowledgement
that its user trusts the folder; without it nothing starts. The library
never overrides a provider's own trust decision:

- Codex starts the App Server and checks the projects map returned by
  `config/read` before opening the thread. It checks the exact `cwd` entry
  first, then the Git repository root. An explicit `untrusted` entry is
  refused with `unsupported_setting` and reason `workspace_untrusted`.
  An undecided workspace gets the same error unless `trust_workspace` is
  true. With that opt-in, Codex may persist trust in the user's
  `config.toml` at the scope Codex chooses. The app should ask its user
  before setting the opt-in. Without it, a fresh `thread/start` inherits the
  App Server's working directory. Codex requires an explicit request
  `cwd` to write a trust entry during startup. The core checks trust again
  before accepting a prompt. [Codex 0.175.0 trust-write condition](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L1440-L1477)
- Claude: print mode shows no trust dialog and runs the project's hooks
  and MCP servers; `workspace_trusted` is the only gate, and
  `trust_workspace` writes nothing.

Codex session open requires the SQLite directory to resolve within the
claimed `CODEX_HOME`. The core checks managed requirements, the effective
`sqlite_home` setting and the child environment before opening or resuming
a thread. An external or unverifiable directory returns `unsupported_setting`.
Keep the SQLite configuration stable while the App Server starts. Codex
opens its thread store at launch, and its configuration RPCs read the
current settings.

The first `session` event reports the native session ID once known, the
mode, model, workspace and title. `state` is `attested` once the core has
checked the provider's mode and workspace. Codex reports these in the
thread response. Claude sessions may start in `awaiting_attestation`
until the first turn's `system/init`.

The Claude adapter routes host prompts over stdio in both opt-in modes.
`auto_review` requires `auto` and `full_access` requires `bypassPermissions`
in `initialize.response.current_permission_mode` before the first user
frame. Every explicit resume and mode-change reopen requires a matching
initialize mode, including legacy modes. Claude may omit this field only
on a fresh legacy session. The core checks mode, workspace and native ID
in `system/init`. A valid pre-prompt report pins the ID and acquires the
writer claim before any user frame. For resumes, reopens and opt-in modes, the
core waits for the first turn's `system/init` before exposing approvals.
It also checks mode reports in later `system/status` messages. On drift
the core stops grants and turns, denies pending and arriving approvals
while writable, and interrupts and drains to `unsupported_setting`.
An active turn ends as `failed` with that error. A startup hook or native
tool may already have run by the time the core sees a mismatch. A later
`session` event reports attestation or reopen.

Mixed versions: an SDK sends `open_session` only to a core that lists
`interactive`. Against a core that does not, the SDK settles the session
`failed` with `unsupported_setting` without writing a request and ends the
core as after a failed handshake: the core works but does not offer the
operation, so this is not `core_error`. An SDK that does not know
`interactive` never sends session frames, and a core never sends a
`session_event`, a session result or an interactive error code or reason
to a run or an inventory.

### Commands and turns

- `command_id` is assigned by the SDK and unique within the session. Every
  admitted command gets exactly one `command_result`, `accepted` or
  `rejected` with an error. The core retains up to 16,384 distinct IDs,
  including IDs of rejected commands. A reused ID is a frame error. The
  next new ID after the limit is rejected with `command_limit` and the
  session ends `failed` with the same code.
- Turns run one at a time. An accepted `send` yields `turn_started` with
  the core's `turn_id` and the command's ID; every event of the turn
  carries the `turn_id`, and `turn_finished` closes it exactly once with
  `completed`, `interrupted`, `failed` (with an error) or `plan_accepted`
  (with `next_mode`, see approvals). `send` while a turn runs is
  `turn_active`.
- A `send` received during startup stays pending. The core accepts it
  after dispatch to a ready adapter. If startup fails or the send is
  interrupted before dispatch, the core rejects the command and emits
  neither turn boundary.
- `send.text` is nonempty, free of NUL and at most 1 MiB of UTF-8; the
  SDK rejects a longer text as `invalid_request` before writing.
- `interrupt` requests cancellation of a running turn. Its `command_result`
  follows the provider's acknowledgement. The turn outcome can still be `completed`
  if the turn finished as the interrupt arrived. Before dispatch, an
  interrupt rejects a pending send without turn boundaries. An idle
  interrupt is accepted. The core reads the acknowledgement even while
  the SDK reads no events. If it takes more than 30 s, the session drains
  with a provider failure.
- `set_mode` is accepted only between turns
  (`turn_active` otherwise) and reopens the provider on the same native
  session in the new mode; the new mode is reported once attested.
  The core checks mode availability and acknowledgement before closing the
  current provider. A rejected switch leaves the current session usable.
  A fresh Codex thread returns `unsupported_operation` for `set_mode` before
  its first turn. [Codex 0.175.0 creates the rollout on the first turn](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L1791-L1799).
  Codex also returns `unsupported_operation` when its effective reasoning
  effort is unset and cannot be carried across a reopen.
  `set_title` uses the provider's official path, else `unsupported_operation`.
- Precedence when commands meet: `close` over `interrupt` over `send`.
  After `close` or `cancel` the session is draining and rejects every
  further command with `session_closing`.
- Values such as `approval_mode`, `decision` and `next_mode` are open
  identifiers in commands: the SDK forwards them unchanged and the core
  decides. In core frames every enumeration is closed.

### Events

`sequence` numbers `session_event` frames from 1 without gaps among the
frames the core wrote. Every kind has its `data` schema; tool data, actions
and titles appear only here, never in diagnostics. `turn_id` is required
on `turn_started`, `turn_finished` and the kinds that only occur in a turn
(`answer_delta`, `answer_snapshot`, `tool_call`, `approval_request`,
`approval_resolved`, `approval_review_started`, `approval_review_completed`),
null on `session` and `command_result`; `plan`,
`usage`, `title` and `notice` carry their turn or null.

Caps: 256 KiB per text field and 1 MiB of tool data per frame. The kinds
that carry capped provider content (`answer_snapshot`, `tool_call`,
`approval_request`, `plan`) say `truncated: true` when a field hit its cap.
`answer_delta` is never truncated: the core splits a longer text into
consecutive deltas, and the turn's `answer_snapshot` carries the marker.
Frame limits apply to identifiers, paths, titles and messages. The core caps
a `guardian_warning` notice's `message` at 4096 UTF-8 bytes.
The aggregate cap sums the UTF-8 bytes of the JSON values listed in
`x-tool-data` in the [session event schema](../protocol/schema/session-event.schema.json).
Count JSON syntax inside each value and omit its enclosing member name
and surrounding whitespace. Structured values count in full without a
separate nesting limit. An event over the cap is a frame error, even if
it carries `truncated: true`.

| Kind | Droppable | Data |
| --- | --- | --- |
| `session` | no | native ID, `state`, `approval_mode`, model, `cwd`, title, `title_source` |
| `turn_started` | no | `command_id` of the `send` |
| `answer_delta` | yes | text |
| `answer_snapshot` | no | complete text of one finished message |
| `tool_call` | `updated` only | `call_id`, `tool`, `category`, `status`, input, paths, command, output, `exit_code`, diff, `parent_call_id`; a completed or failed call carries the full capped output |
| `approval_request` | no | see approvals |
| `approval_resolved` | no | `request_id`, `reason`, `decision` sent |
| `approval_review_started` | yes | Opaque `review_id`, optional target `call_id` |
| `approval_review_completed` | no | Opaque `review_id`, optional target `call_id`, `status` of `approved`, `denied`, `timed_out` or `aborted` |
| `plan` | no | entries with `pending`, `in_progress` or `completed` |
| `usage` | no | token counts |
| `title` | no | title and `title_source` |
| `notice` | no | `reason`, with `count` for accounting, `method` for unsupported requests, or `message` for `guardian_warning` |
| `command_result` | no | `command_id`, `outcome`, `error` |
| `turn_finished` | no | `outcome`, `error`, `next_mode` |

The droppable set is the schema annotation `x-droppable`; each SDK
generates its table from it with `scripts/gen_protocol_tables.py`.

Review events report provider verdicts in an `auto_review` session.
A completion can arrive without a start or a correlated tool call.
A completion for a known review must match its action and target. Several
reviews can refer to the same call. The core issues opaque review IDs in
the reserved `review:` namespace. An approval request ID cannot use that
prefix. An `approval_reply` carrying a review ID is rejected.
When a verdict exceeds the per-turn history limit, the core interrupts the
turn and counts distinct discarded verdicts while draining. Exhausting the
drain reserve ends the session with reason `event_backlog_full`.

### Approvals

An `approval_request` carries a core-assigned `request_id`, bound to one
provider request in one provider process and turn, its `kind`, the
`decisions` the core accepts, `preview_complete` and the exact `action` as
structured provider data. Tool output and model text never become an
action or a decision. The schema binds decisions and action members to the
kind:

| `kind` | Decisions | Action members (required when the preview is complete) |
| --- | --- | --- |
| `tool` | `allow`, `allow_for_session`, `deny`, `cancel` | `tool`, `input`, `paths`; `rule` (session scope) whenever `allow_for_session` is offered |
| `question` | `answer`, `deny` | `questions` with their options |
| `plan_exit` | `accept`, `deny` | `plan`, `next_modes` (`ask`, `accept_edits`; never `plan`) |
| `command` | `accept`, `accept_for_session`, `decline`, `cancel` | Command preview with `command`, absolute `cwd` and optional `command_actions`, or a network-only preview with `network.host` and `network.protocol`. Either can include `reason`. |
| `file_change` | `accept`, `accept_for_session`, `decline`, `cancel` | `changes`, each with its authoritative `diff` (and `move_path` for a move), `grant_root`; with a `grant_root`, `accept_for_session` is not offered |
| `permissions` | `grant`, `deny` | `permissions` |

When the action exceeded its cap or was not observed in full,
`preview_complete` is false (a request marked `truncated` is never
complete), the action may be partial, and only refusing
decisions (`deny`, `decline`, `cancel`) are offered: an app never
authorizes something it could not show.

The core requests `exec_permission_approvals=false` and
`request_permissions_tool=false` at each Codex launch. Codex 0.175.0 applies
CLI overrides as session flags, then applies managed feature requirements,
which can force either setting on. For command approval, the core checks
`configRequirements/read` for unambiguous requirements that leave both
flags disabled. It confirms experimental API access on the same connection
through `collaborationMode/list`, since Codex can filter permission scope
without that access. On a local request that passes these checks, a complete
preview can offer plain `accept`. The core filters native decisions and
omits policy amendments. If the requirements or transport checks leave
scope uncertain, or the request has missing, ambiguous or extra permission
scope, the preview is incomplete. The core offers `decline` and includes
`cancel` if Codex offered it.
[CLI session flags](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/config/src/loader/mod.rs#L465-L470),
[managed feature precedence](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/core/src/config/managed_features.rs#L193-L206),
[transport filtering](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/transport.rs#L184-L205).

An `approval_reply` names one offered decision. The adapter checks the
specific native request instance, its deadline, and the session state
at the native write boundary. The command result reflects the write outcome.
Applying an approval `cancel` closes the turn to further grants at the
adapter. Withdrawal or replacement settles the invalidated instance as
soon as the core receives the event.
The core rejects a reply to a request that is not pending (never issued,
already answered or withdrawn: reason `request_not_pending`), a decision
or field that does not belong to the request's kind (`wrong_kind`,
`field_not_allowed`) and a decision not offered (`decision_not_offered`),
each as `invalid_request`. Every request ends with one `approval_resolved`:
`answered`, `provider_withdrawn`, `timed_out` (`approval_timeout_seconds`
denied it), `turn_ended`, `draining` or `attestation_failed`; the last
three deny it. A provider request no decision covers is
declined by the core and reported as a `notice` with reason
`unsupported_request` and its `method`.

Plan exit. An `accept` reply to a Claude `plan_exit` must carry a
`next_mode` from the request's `next_modes`. Any other value returns
`invalid_request` with reason `decision_not_offered`. An ephemeral session
rejects a valid `accept` with `unsupported_operation`. In a persistent
session, the core sends the provider a denial with an interrupt. The
reply says the plan was approved and work continues in a new turn. The
core denies the turn's remaining requests (`approval_resolved` with
reason `turn_ended`) and ends it as `plan_accepted` with `next_mode`. It
then reopens the same native session in the selected mode. The reopened
provider starts `awaiting_attestation` where it reports late. The app's
next `send` starts the work.

### Backpressure, draining and order

[Negotiated event credit](#negotiated-interactive-event-credit) changes stdout
selection and SDK buffering. The provider backlog and cleanup bounds below
apply in both modes; the queue-and-reserve SDK rules describe the legacy path.

The core reads provider output at all times, also while the SDK does not
read, so the provider's replies to control requests (an interrupt
acknowledgement, a control response) are always read and acted on. It
keeps two outbound lanes for the SDK and one writer that drains them:

- The control lane holds `command_result` frames, the priority frames in
  legacy mode: each is written ahead of queued events, after the frame being
  written. The core reserves a result slot before admitting each command
  and returns it after writing the result. It admits at most
  `session_queue_frames` ordinary commands ahead of their written results.
  The first `close` has its own admission and result slots. The bounded
  stdin queue reserves a slot for an overflow marker. After overflow the
  reader still recognizes the first `close`, `cancel`, EOF, and frame errors.
  If the driver reaches the overflow marker first, it ends the session
  with `core_error`. An earlier frame error takes precedence over a stop.
  Turn boundaries use independent capacity reserved before accepting a
  `send`.
- The event lane holds every other `session_event` in the order the core
  produced it, so each turn's events stay in order and its `turn_finished`
  is never written ahead of them. It has `session_queue_frames` slots
  (`runner.json`) for ordinary events. It also reserves one
  `turn_finished`, one `session` event, a discard `notice`, and one
  `approval_resolved` for each published approval. The writer emits
  these frames in event order.

When the event lane is full the core keeps reading and parsing provider
output:

- Droppable frames (`answer_delta`, `tool_call` `updated`) are discarded
  and counted. A completed tool call carries its full capped output, and
  the turn's `answer_snapshot` its full text, so nothing is lost but the
  progress.
- A provider control reply is handled at once and never queued: an
  interrupt acknowledgement ends the turn, and a command whose result
  depends on the provider gets its `command_result` in the control lane.
- During a turn, a non-droppable event that does not fit ends the turn
  instead of growing memory: the core denies the turn's open approval
  requests, interrupts the provider, discards the turn's remaining events
  and ends the turn `failed` with code `cancelled` and reason
  `event_backlog_full`; its `turn_finished` uses the reserved slot. The
  session stays open.
- With no active turn, a session-level event that does not fit (`plan`,
  `usage`, `title`, `notice`) is discarded and counted; a `session` event
  uses its reserved slot, replacing a queued one that was not written
  yet.
- Discarded frames are counted, and the count goes out in one `notice`
  in the reserved notice slot: `updates_dropped` for droppable frames,
  `events_discarded` for others. While that slot is taken, further counts
  accumulate and go out in the next notice once it is free.
- The core rejects a `send` with `cancelled` and reason
  `event_backlog_full` while the previous `turn_finished` is still queued.
  The writer frees that slot when it takes the frame from the queue, before
  making it visible to a client that can immediately send another turn.

Draining starts at `close`, `cancel`, stdin EOF, a startup or control
timeout, the provider's exit or a core failure. The core stops forwarding
droppable kinds. While the provider can still be written to it denies
every known and newly arriving approval request. The core asks the
provider to interrupt an active turn. It requests stdin closure after
the interrupt acknowledgement or halfway through `close_grace_seconds`.
An idle session requests it immediately. The adapter sends any pending
refusals before closing stdin and confirms the cutoff. On explicit or idle
close, the provider has the rest of the grace period to exit after stdin
closes. Other drain causes give the provider a short exit window after EOF.
If the provider is still running at the deadline, the core uses the same
process-tree cleanup as a run. If a provider disconnects during explicit
close before confirming the stdin cutoff, the session reports `provider_error`.

- Protected frames are never discarded by the core: the `command_result`
  of every command read before draining (the `close` result included),
  the `turn_finished` of a running turn, each published approval's
  `approval_resolved`, and `finished`.
- On an ordinary end (provider exit, end of turn, stdin EOF) buffered
  non-droppable provider events and turn completion are written before
  `finished`.
- On `close` or `cancel` the core may discard queued events other than
  protected frames that it cannot deliver within `close_grace_seconds`;
  it counts them and reports the count in one `notice` with reason
  `events_discarded` in the reserved notice slot, written before
  `finished`.
- The core processes dispatch receipts already published at the drain
  deadline before reporting any unresolved write as lost.
- `finished` is the last frame, written after cleanup.

Legacy SDK side, the same rules in every SDK:

- Its public queue drops droppable kinds only, and its overflow is sticky
  until the next `turn_finished`; then it emits one `notice` with reason
  `stream_truncated` and that `turn_id`, a reason the core never sends.
- When its public queue holds only non-droppable events and no command
  awaits a result, it stops reading the core, which then applies the
  rules above.
- While a command awaits its result, or after `close`, it keeps reading.
  A `command_result` settles its awaiting command as soon as it is read.
  Every frame read goes to the public stream in the order read: past the
  public queue's bound it goes to a reserve, which is the tail of the
  same queue and bounded twice, by `control_reserve_bytes` (at least the
  frame cap plus 1 MiB) and by `session_queue_frames` frames, protected
  frames included. So events from many turns that nobody reads cannot
  accumulate, and a `turn_finished` never overtakes an earlier event.
  When dropping an update frees an ordinary slot, the first frame from the
  reserve moves into that slot before the new event is queued.
- After `close` was written and before its result has been read, an
  event that fits neither
  the queue nor the reserve is discarded and counted, while a protected
  frame that does not fit means the consumer has stalled (below).
- Once the `close` result has been read nothing awaits a result any
  more: every frame that fits neither the queue nor the reserve,
  protected frames included, is discarded and counted, and the stream
  ends with one `events_discarded` notice carrying the core's and the
  SDK's counts. No stall handling applies after that point.
- If a matching `command_result` settles the last pending command outside
  close draining and has nowhere to fit, the SDK holds that frame and
  applies backpressure before reading another frame. The settled command
  keeps its result. If a frame cannot fit while a result is still pending,
  the SDK fails the await with `consumer_stalled`, a code
  only SDKs use, closes the core's stdin (the core drains as on stdin
  EOF) and keeps draining and discarding stdout until EOF. The session
  then settles under the [watchdog](#watchdog) exactly as a run does: on
  POSIX the SDK never kills the core, which stays the owner of provider
  cleanup, and at expiry the SDK closes its pipes; on Windows it kills
  the core at expiry and the core's job object ends the provider tree.
- One writer serializes the SDK's commands; a command after `close` is a
  local error. The SDK holds no approval state and forwards replies
  unchanged.

Bounds: no session deadline exists. The core bounds the start
(`startup_timeout_seconds`), every control request to the provider (30 s
of wall-clock time from the start of the write to the reply, time
blocked writing to the provider included; expiry is a provider failure
and drains), optionally each turn
(`turn_deadline_seconds` interrupts it) and idleness
(`idle_close_seconds` closes the session). The watchdog applies from
`close`, `cancel` or stdin close as for a run.

### Frame errors in a session

The rules of [frame errors](#frame-errors) apply with the session as the
operation. A command after a run's or an inventory's operation frame, an
`open_session` after the operation frame, a command that fails its
schema or reuses a `command_id`: the core stops or drains the operation
and writes a failed `finished` with `invalid_request`. A
command as the first frame is not attributable: the core writes nothing
more and exits with status 2. A command that repeats a recognized member
receives a rejected `command_result` with `invalid_request` if its first
`command_id` is valid and unused. The core leaves the session open and
sends nothing to the provider for that command. Unknown members are ignored.
A command value the schema accepts but the core does not offer receives a
rejected `command_result`.

## Error codes

| Code | Meaning |
| --- | --- |
| `cli_missing` | No usable provider CLI was found or the override does not exist. |
| `invalid_request` | A request value is invalid: deadline, working directory, prompt, model, effort or session. |
| `unsupported_setting` | CLI without a required option, permission profile, host or setting rejected by the CLI. |
| `permission_denied` | The host denied access, the workspace has project Codex configuration, or the provider exposed or used a tool outside the profile. |
| `auth_required` | The CLI is not signed in. |
| `subscription_required` | The account is not a supported subscription. |
| `auth_check_failed` | The CLI returned an unreadable account status, or the Codex home is missing (check `CODEX_HOME` and run `codex login`). |
| `quota_exceeded` | The provider reported a usage or rate limit. |
| `provider_error` | The provider reported a failure, or the host could not run or contain the CLI. |
| `protocol_error` | The provider CLI broke its output contract, including record and answer caps. |
| `output_invalid` | Opt-in (`output_schema`). The output was missing or invalid, or the run exhausted structured output retries or the local validation step budget. |
| `timeout` | The deadline ended the run. Status `timed_out`. |
| `cancelled` | The caller cancelled. Status `cancelled`. |
| `session_not_found` | Opt-in (`resume_session_id`). The session store is missing, or the CLI found no session with the requested ID. |
| `session_busy` | Opt-in (`resume_session_id` or `interactive`). Another library operation holds the session's writer claim, or a native Codex client holds the thread's writer lock. |
| `turn_active` | Opt-in (`interactive`). A turn is running: `send` and `set_mode` wait for its end. |
| `session_closing` | Opt-in (`interactive`). The session is draining and takes no more commands. |
| `unsupported_operation` | Opt-in (`interactive`). The provider has no official path for the command, such as a title change. |
| `core_error` | New in protocol 1. The core is missing, failed the handshake, broke this protocol, or missed the watchdog. The Python package reports it from 0.4; 0.3 never does. |

An interactive session error may carry a `reason` that refines its code.
Configured Codex runs also return `workspace_untrusted` with
`unsupported_setting` when native workspace trust is required.
The `unsupported_setting` code can carry `workspace_untrusted`,
`session_retention_mismatch` or `effort_mismatch`. Other reasons include
`unrestricted_ack_required` (`permission_denied`, an available `full_access`
request omitted the acknowledgement or supplied `false`), `event_backlog_full`
(`cancelled`, a turn the core ended because the SDK did not read its
events), and for a rejected
`approval_reply` `request_not_pending`, `wrong_kind`, `field_not_allowed`
and `decision_not_offered` (`invalid_request`). The native tool refusal reasons
are `configured` (`unsupported_setting`) and `invalid` (`invalid_request`).
App tools can report `app_server_startup`, `app_server_lost` and
`app_mcp_timeout` with `provider_error`. Managed MCP restrictions report
`managed_mcp_conflict`, `mcp_sideload_disabled` or `mcp_server_filtered`
with `unsupported_setting`.
`consumer_stalled` is
reserved for SDKs, which report it when their control reserve fills; the
core never sends it.

Error messages are short summaries. They never contain raw provider
records, stderr, prompt text or account identity.

## Conformance suite

Cases live in `protocol/conformance/cases/<area>/<name>.json` and follow
[`conformance-case.schema.json`](../protocol/schema/conformance-case.schema.json).
Every SDK and the core must pass them. Areas:

| Area | Covers |
| --- | --- |
| `argv` | Provider arguments, prompt delivery, environment allowlist, working directory |
| `decode` | Native event decoding, split records, invalid and missing terminal output |
| `errors` | Error classification, request validation, version and sign-in checks |
| `inventory` | `list_providers` results, usage normalization and probe behavior |
| `lifecycle` | Cancellation, deadlines, process cleanup, queue overflow, record and answer caps |
| `discovery` | CLI search order on a simulated host layout, and a run that falls back past unusable and incompatible CLIs without an override |

A second area, `sdk`, lives next to `cases/` and is described under
[SDK cases](#sdk-cases).

A case names an `operation`, an optional `setup`, the `request`, an
optional `control` for how the runner consumes a run, one fake CLI
scenario per provider in `fake`, and the `expect`ed events, result,
observations and released locks. Expectations list only what they check:
an omitted key is unchecked, and an explicit `null` must be null.
`redacted` strings must not appear in any public event, result or
provider entry. Cases use synthetic data only.

`tags` limit a case to some hosts: `posix_only`, `windows_only`,
`macos_only`, `linux_only` and `non_macos`. A runner skips a case whose tags
exclude its host and reports the skip.

`requires` lists the opt-in features a case needs (see
[versioning](#versioning)); the schema requires it for every opt-in
request field (`output_schema`, `session` and `resume_session_id`,
`reports`), and the runners pass those fields to the core as given. Such a
case can expect `result.structured_output` and `report` events with their
`report`. The Rust harness runs every case whose features its build ships
(`protocol/conformance/core-features.json`, which the core's
`hello.features` must equal) and checks, on every case, that
the core sends no opt-in value the request did not opt into. An SDK runner
keeps one set of the features it supports, skips exactly the cases whose
`requires` is not a subset, names them, and asserts that its skips equal
that rule's set.

### Fake CLI

`core/crates/fake-cli` is a scripted stand-in for both CLIs. A runner writes
each provider's scenario to a file and passes the fake as an executable
override with the scenario path as its fixed launcher argument, because the
provider environment is allowlisted. For discovery without an override, a
copy of the fake reads the sidecar `<executable>.scenario.json` next to it
instead, and every argument is a provider argument. The fake classifies
each invocation:

| Kind | Arguments | Behavior |
| --- | --- | --- |
| `version` | `--version` | Prints `version`, or never answers for `{"hang": true}`. |
| `help` | `... --help` | Prints that subcommand's file from `protocol/conformance/help`, changed by `help`. |
| `session` | `app-server ...` or `--input-format stream-json`, when the scenario has a `session` section whose `select_argv` accepts them (all of them without one) | Runs the scripted interactive session (below). |
| `account` | other `app-server ...` | Answers the Codex App Server `initialize`, `initialized` and `account/read` handshake, then an optional `account/rateLimits/read` from `usage`. |
| `account` | `... auth status --json` | Prints the Claude status from `account` and exits 1 when `loggedIn` is false. |
| `agents` | `... agents ... --json` | Prints the list in `agents` (or `raw`) after its `before` steps. |
| `usage` | other `--input-format stream-json` | Answers the Claude `initialize` and `get_usage` control requests from `usage`. |
| `run` | anything else | Runs the `run.steps` script. |

A `session` serves the Claude stream-json mode and the Codex App Server mode
with one engine. Its required `script` consumes stdin frames in wire order:
`expect` takes the next frame, which must contain its pattern (or equal it
with `exact`), and fails the run on anything else except frames a `defer`
pattern names, which stay queued for later steps (Claude queues a user frame
sent during a turn). `capture` keeps values by JSON pointer, `send` writes a
frame, `expect_eof` waits for stdin to close, `stop_reading` stops
reading so the writer's pipe fills, and `spawn` starts a grandchild that
shares the output pipes, as in run steps. Frames may use `$var`, `$concat` and
`$template`, the frame shapes recorded from Claude Code 2.1.340 and
codex-cli 0.175.0 in `core/crates/fake-cli/src/templates.json`, adjusted by
a JSON merge patch. After the script the fake waits `eof_timeout_ms` for
EOF. Input the script never consumed fails the run (exit 99) unless
`allow_unexpected` is set, also before a scripted `exit`. Every received
frame is recorded as `received`, each step as `step` before it runs, and
only a script that ran to its end records `completed` with its exit code, so
a runner proves a finished conversation by that record and sees where a
killed fake stopped by the last `step`.

Steps can read and check stdin, emit JSON records (whole, repeated or split
into byte chunks), write raw stdout or stderr, sleep, ignore SIGTERM, close
stdio, hold a file lock, write its PID to a file, start a new session, end its main thread while
another thread runs (Linux), wait for a file, record whether a file descriptor
is open, and spawn a grandchild that shares the output pipes. An `account` section can run `before` steps ahead of its
answer, for example to start such a helper during a probe.
`expect_argv` checks the received arguments; in `equals`, `{cwd}` stands
for the fake's working directory and `{cwd_json}` for it as a JSON string. `run.record_file_arg` names
an option whose next argument is a file; the fake records that path and
the file's text at launch, and a case's `observed.<provider>.recorded_file`
compares the text as JSON (`json`) and checks that the path is gone once
the run has finished (`absent_after`). The fake
appends what it observed (arguments, working directory, parent PID and
parent executable, stdin, probe progress and failed assertions) to its
observations file. `ppid` and `parent_exe` come from the operating system on
macOS, Linux and Windows (`null` when it cannot say), so a test can prove
which process started the fake. It records
only the environment variables the scenario lists in `record_env` (a
value that is not Unicode as `{"hex": ...}` with its exact bytes), and a
case may only assert variables it declared there. A failed assertion fails
the case. The schema is
[`fake-cli-scenario.schema.json`](../protocol/schema/fake-cli-scenario.schema.json).

The fake bounds its work so a mistaken scenario fails instead of
exhausting memory: scenarios up to 4 MiB, stdin records up to 2 MiB,
control messages up to 1 MiB, one generated string or raw write up to
16 MiB, 64 MiB of expanded text per emitted record and 100,000 repeated
records per step. It checks a size before allocating. A step over a limit
is a failed assertion. Paths a scenario names (`touch`, `wait_for_file`,
`hold_lock`, `write_pid`, `observe`) must be relative and stay inside the
scenario's directory, including after resolving symbolic links and junctions.
The fake reserves `.fake-observations` for its lock and staging file.
If a writer is killed mid-record, the next writer reclaims the staging file
under the lock before appending.

### Fake core

The second binary in `core/crates/fake-cli`, `fake-core`, stands in for
`agent-subprocess-core`, so an SDK's side of protocol 1 can be tested
without a real core or a provider: the handshake, the frame codec, the
watchdog, settling and cancellation. It is a test tool and is not part of
any release asset. An SDK starts the core by path alone, so a runner copies
`fake-core` next to its scenario and names the scenario in the sidecar
`<executable>.scenario.json`; `fake-core <scenario.json>` works for direct
use. The schema is
[`fake-core-scenario.schema.json`](../protocol/schema/fake-core-scenario.schema.json).

The fake runs `steps` in order and then exits with code 0. It shares the
fake CLI's `emit`, `stdout`, `stderr`, `sleep_ms`, `touch`, `wait_for_file`
and `exit` steps (a delayed `hello` is `sleep_ms` before `emit`) and adds:

| Step | Effect |
| --- | --- |
| `stdout_hex` | Raw bytes from hex digits, for invalid UTF-8. A line without LF is a `stdout` step; a line longer than one step's 16 MiB limit is several `stdout` steps. |
| `flood` | Whole copies of one frame until a byte count (at most 1 GiB) is out; blocks while nobody drains stdout, then records `flood_done` (or `flood_stopped` when the reader went away). |
| `read_stdin` | With `bytes` (`"stdin": "on_demand"` only): lets the reader take exactly that many bytes, waits until they are logged, fails when stdin ends first, and records `prefix_read` with the bytes still pending in the pipe. With `lines` (same condition, at least 1): reads one byte at a time until that many line feeds were read, so it ends right after the last one, and fails when stdin ends first. Without either: reads to EOF. |
| `check_frame` | Validates the first complete line read (kept only in a scenario with this step, at most 8 MiB) against the message schema and records `frame_checked` (`valid`, `errors`). The registry and validator options come from `fake_cli::schemas`, which the Rust schema tests use too, over the schema files built into the binary. Fails when no complete line was read. |
| `close_stdout` | Closes stdout while the process keeps running. Closing twice is harmless, and the descriptor stays occupied so later files cannot receive output. |
| `spawn` | Starts a child that inherits stdout and stderr and keeps them open until the `release` file exists or `hold_ms` has passed, and creates the `ready` file once it holds them, so stdout stays open after the fake exits. With `acknowledge` it writes one line to that stdout after it saw the release file, never after a timeout. With `done` it then closes stdout and stderr and creates the `done` file, so a fixture knows the pipes are free without watching the process. |

Control numbers (counts, durations, exit codes, `$repeat` counts) are read
as integers whatever their spelling (`5.0` is 5). A value that is present
but not a fitting non-negative integer, an exit code outside 32 bits, or a
whole number at or above 2^53 (a float cannot hold it exactly) fails the
step; it never behaves like an omitted field. Numbers inside emitted
payloads are copied as parsed, so `1e2` stays valid there. The scenario is
parsed as ordinary JSON, so a literal such as `5.0000000000000001` reads as 5;
that is acceptable for a test fixture.

The reader thread starts at the first step that writes stdout or reads stdin
(`"stdin": "continuous"`, the default, takes every byte as it arrives;
`"on_demand"` takes only what `read_stdin` steps allow, so a scenario
without them never reads). It reads without a buffer, so bytes beyond an
allowed prefix stay in the pipe, and it reads only when stdin has data or has
ended, so shutdown never waits on an open pipe: the fake stops the reader
after the read in progress is logged. On Windows a console, a socket or
another device besides the null device gives no such signal (a console read
waits for Enter), so the reader records `stdin_unsupported` and stops before
its first read: an output-only run goes on, and a `read_stdin` step fails at
once. A pipe that cannot be peeked fails the run. Every inbound chunk is a
`read` record with its bytes in `hex`.

No fake can catch every early write. Three records make one visible (a fourth, `write_failed`, is below):

- `checkpoint` is a diagnostic snapshot taken before the reader starts: its
  `pending` is the number of bytes already in the stdin pipe (`null` when
  stdin is not a pipe, for example the null device, so output-only scenarios
  need no pipe). Above 0 means the SDK wrote before it saw any output. It
  cannot see bytes sent after the snapshot.
- `first_output` is writer-side evidence: it is recorded after the first
  step whose output was flushed to the pipe successfully and nonempty
  (`bytes` says how much; a raw step can end mid-frame, so no complete frame
  is claimed), with the `pending` count at that moment. An empty write, or
  one whose reader is gone, records nothing. With `"stdin": "on_demand"` and
  no read step running, it holds every byte the SDK sent so far, so a write
  between the checkpoint and `hello` shows here. The SDK may already have
  read the output and replied by then, so a positive count is a lead to
  weigh against the `read` records, not proof alone. An SDK runner must
  record its own first stdin write against receipt of the complete `hello`.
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

Other records: `eof`, `stdin_unsupported`, `closed_stdout`, `spawned` (`child_pid`),
`flood_done`, `flood_stopped`, `assertion_failed`, and `exit` (with `code`
and `unread`, the bytes still in the pipe). Everything the reader took is
logged before `exit`, so `read` bytes plus `unread` account for everything
sent. A failure to write observations or to read stdin fails the run with
exit code 99 and a message on stderr. Scenario paths must stay inside the
scenario directory after symbolic links and junctions are resolved. That
check guards against fixture mistakes in the test-owned temporary directory
the fake runs in; it is not a defence against someone racing the file
system, and it does not re-check a path between validation and use.

### Runners

The shared contract of the SDK runners, the interactive case format
included, is the [SDK runner contract](sdk-conformance.md).

- Each case runs in a fresh temporary directory that only the current user
  can open. Scenarios and observations live there and are removed after
  the case.
- A provider without a scenario gets an override that points to a missing
  absolute path, so no case can reach an installed CLI.
- `setup.path_executables` runs a provider without an override. Each entry
  becomes a directory on `PATH`, in order, holding an unusable file or a
  copy of the fake with a sidecar scenario. `expect.observed_path` checks
  what each entry saw. Inventory cases override every executable and
  cannot use this setup.
- Every process case confines discovery to its directory: `PATH`, home,
  install and package manager roots point into it, and the fixed system
  and application directories are replaced. A guard fails the case if
  discovery yields any candidate outside it, and never launches one.
- Before the first case that leaves a provider to discovery, an SDK runner
  proves the confinement once: the core named by
  `AGENT_SUBPROCESS_CORE_PATH` has the SHA-256 that the build identity
  manifest (`AGENT_SUBPROCESS_FIXTURES_MANIFEST`) records for a debug build,
  and the debug core's discovery probe (`--test-discover <provider>`, only
  in builds with debug assertions) keeps an inert candidate on a `PATH`
  entry inside the case and reports one outside it as dropped. Otherwise
  those cases fail without launching; in local runs without a manifest
  they are skipped and reported as fixture skips.
- `released_locks` name files a fake process locked. The runner checks
  them once, when it receives the terminal result (for a case that leaves
  the run scope early, when the scope exit settles it), with no grace
  period. This proves that the leader and its descendants are gone before
  the result settles.
- Discovery cases describe files, environment and platform. They run
  through a test hook into discovery rather than the wire protocol. The
  Python runner patches the platform the way
  `sdks/python/tests/test_discovery.py` does.
- A release core honors no test hook, so a harness that runs a hook-free
  core applies one eligibility rule: a wire case (`run` or
  `list_providers`) is eligible when it has no `setup.path_executables`
  and its `setup.host_env` sets no `AGENT_SUBPROCESS_CORE_TEST_` variable,
  and a session or frames case is eligible when it also requires no
  `debug_only` feature of `protocol/conformance/core-features.json` (the
  test seam). On Windows, Codex fixtures marked `setup.resume_store`
  require a debug core to run against a scratch profile.
  A core is hook-free when `AGENT_SUBPROCESS_RELEASE_CORE` names it or when
  cargo built it without debug assertions (`cargo test --release`); both
  entry points skip the same set. Every provider of an eligible case gets
  an explicit absolute override, the fake or a missing path, and explicit
  overrides bypass discovery. `PATH` and every environment-based discovery
  root point to an empty directory of the case, and a case's `host_env` may
  not set them. The fixed system directories (such as `/usr/local/bin` and
  `/Applications`) are not environment-based and stay reachable in a
  release binary, which is why no eligible case relies on discovery. The
  other wire cases need the debug core and are skipped and listed; the Rust
  harness asserts that the skipped set equals the rule's set. Discovery
  cases call discovery in process with a simulated host and start no core,
  so the Rust harness runs them in every build. A runner that cannot drive
  that hook skips them and says why.
- The Python runner is `sdks/python/tests/test_conformance.py`.
  `sdks/python/tests/_binaries.py fixtures --github-env` builds the debug
  core, the fake CLI and fake-core, writes their manifest and exports
  `AGENT_SUBPROCESS_CORE_PATH`, `AGENT_SUBPROCESS_FAKE_CLI`,
  `AGENT_SUBPROCESS_FAKE_CORE` and `AGENT_SUBPROCESS_FIXTURES_MANIFEST`.
  With `AGENT_SUBPROCESS_REQUIRE_CASES=1` (CI) every fixture must come from
  its variable; locally a missing fixture without cargo skips the cases
  that need it and the run reports them as fixture skips. At the end the
  runner requires the passed cases to equal exactly the cases without an
  exclusion reason (host, release, feature, scope or fixture skip); the
  release smoke compares its reason-coded unpassed cases with the Rust
  record through `scripts/package.py`. The features a runner supports come
  from `sdks/<sdk>/supported-features.json`.

`cargo test` in `core/` validates every schema against JSON Schema 2020-12,
the codec vectors in `protocol/conformance/codec` against
[`codec-vectors.schema.json`](../protocol/schema/codec-vectors.schema.json)
(an accepted frame must also match the message schema, an outbound one in
compact form), every case file against its case schema (`cases/` and `sdk/`) and every
frame in the `jsonl` samples on this page against the message schema. It
also asserts that no `sdk` case is read as a wire case.

### SDK cases

`protocol/conformance/sdk/<area>/<name>.json` follow
[`sdk-case.schema.json`](../protocol/schema/sdk-case.schema.json). They test
an SDK's side of protocol 1 against [fake core](#fake-core), so no real
core and no provider takes part. They sit outside `cases/`, which the wire
harnesses and the Python runner read, and none of those loads them. The
areas are `handshake` (the `hello` frame and the order of writes), `frames`
(frame errors and ordering after `hello`), `settle` (EOF, exit, watchdog
and cancellation) and `public` (what the public events show).

A runner validates every case it discovers against the schema before it
routes the case by `scope`, with the validator the Rust schema tests use
(`fake-core --check-sdk-cases`), and fails a case the schema rejects. It
then fails a valid case with a member, value or variant it cannot execute,
so no obligation passes unchecked.

A case names the `operation`, its `request` and the `core` the SDK starts:
a fake-core `scenario`, a path with nothing behind it (`missing`), or a
file that cannot be executed (`not_executable`). `fake` adds one fake CLI
scenario per provider as that provider's override, `control` says what the
runner does besides starting the operation, and `expect` lists what is
checked. A runner puts the SDK's own run ID where a scenario says
`{run_id}`, so the scenario can echo it. Scenarios start with `stdin:
on_demand`, `hello` and `read_stdin` for one byte, which waits until the SDK
wrote its request, so a frame the core sends is usually a reply to it.
`handshake/reply_right_after_hello` omits the barrier on purpose, and
the handshake failure cases never reach it. A `transport` run request can
list `opt_in` request fields, which the runner passes through a test hook
of the SDK's transport layer; a name that is no opt-in field stands for a
feature of that name, so the `hello.features` gate is tested with a
synthetic feature before any public field opts in.

`scope` says what a runner needs. A `transport` case needs only the SDK's
core process layer and is judged by the settled `result` and what fake-core
saw. A `public` case needs the public queue and models and also judges the
`events`; the runner checks that their sequence numbers run from 1 without
gaps. Each runner asserts that it ran every case of its scope.

Checks beyond the result and the events. They are obligations of the
runner, observed at the SDK's own transport layer, not guessed from what
fake-core read:

- `core.stdin` is `untouched` when the SDK wrote no byte, so no operation
  frame, and `request_prefix` when everything the core read, to EOF, is a
  nonempty strict prefix of the operation frame with no `cancel` frame.
  `core.stdin_closed` and `core.flood` (a `flood` step finished, so the SDK
  kept draining) read the fake-core records `eof` and `flood_done`.
- `sdk_first_write` is the runner's own record of the SDK's write
  attempts, counted where the SDK calls write: `after_hello` (the first
  attempt came after the complete `hello` had been received) or `none` (no
  attempt at all). The fake core's `checkpoint` and `first_output` stay
  diagnostics.
- `core.reaped_by_sdk` means the runner observed the SDK terminate a live
  core and reap it before the runner released the scenario. Every such
  scenario ends in (or waits at) a `wait_for_file` barrier on a release file
  the runner creates only after the operation settled (`touch_after_result`,
  or `touch_on_sdk_write.first` where the case needs an earlier release). The
  fake's own exit, a failed read, or the barrier timing out does not count as
  proof. The barrier timeout (20 s) is longer than the runner's own bound for
  such a case (10 s at most), so a core that outlives the bound fails the
  case instead of passing by expiry. Every spawned handshake failure checks
  it.
- `settle` names how the operation settled: `armed_by` (what armed the
  watchdog: `deadline`, `cancel`, `stdin_close` or `core_exit`, and before
  `hello` `terminate`, the first cause that made the SDK kill the core; the
  runner matches the arm to that cause's own trace record, not to the kill,
  which can follow much later during a pending launch), `at` (what
  settled it: `finished`, `expiry`, or `eof_and_exit`), `core_alive` (the
  core still ran when the result returned), `stdout_closed` (the SDK had
  closed its read handle when the watchdog expired) and `once` (it settled
  exactly once). `within_watchdog` means the result arrived no later than the
  watchdog period (`watchdog_seconds` or 30 s, plus the runner's scheduling
  slack) after the event that armed it, measured from the observed stdin
  abort for a partly written request, so a settlement that depends on a
  drained stdin cannot hang until the test timeout. The runner checks the
  order trigger, arm, expiry, settlement: the arm is at its trigger's
  instant (for the deadline, the deadline itself, even when its timer ran
  late), and the expiry exactly one watchdog period after the arm. `late_reply: refused` follows a `wait_for_file` that precedes a
  late `finished`. On POSIX fake-core's `write_failed` record must show
  `BrokenPipe` for that emit; on Windows the runner must have seen the SDK
  terminate the core before the release. Either way the operation does not
  settle a second time. A runner
  holds the processes at the barriers a scenario sets and fails a case whose
  SDK settled at another point.
- `transport_events` lists the event kinds the transport layer handed to
  its sink, finished included. A frame after `finished` never shows.
- `truncation` says how many live events the public stream kept before the
  one `stream_truncated` that immediately precedes `finished`. Exactly one
  such marker over the whole stream is part of the check itself.
- `sdk_frame` makes the runner check the complete operation frame the SDK
  wrote. The scenario reads that line and runs `check_frame`, so every SDK
  is judged by the validator of the Rust schema tests; the runner requires a valid
  verdict, requires the line fake-core received to equal the bytes the SDK
  attempted to write, and checks that each listed field is present with the
  given value.
- `result.text_repeat` compares a succeeded result's text too large to write
  out.
- `provider_launched: false` needs a `fake` scenario and means no fake CLI
  recorded an invocation. Every handshake failure case checks it and
  `core.stdin: untouched`.

`control.cancel` cancels at the start or once the core created a file,
`touch_after_result` creates a file once the operation settled so the core
can act after the result, `touch_on_sdk_write.first` creates a file when
the runner sees the SDK's first write attempt (the early-write case tests
that attempt itself), `touch_on_sdk_abort` creates a file when the runner
sees the SDK abort stdin, after the cancel's readiness file appeared, so a
scenario resumes reading only after the abort, `watchdog_seconds` shortens the 30 second watchdog, and
`consume` is the one of the other cases. `hold_frame_until_exit` makes the
runner keep draining the core's stdout and deliver `hello` and live events
as usual, and hold only the complete terminal `finished` frame at the
validation boundary. Once it holds the frame it creates the `held` file,
which the scenario waits for before it exits, then waits until the SDK has
observed the process exit, releases the frame and asserts that order (held,
exit seen, frame validated, settled), so a frame is always buffered before
the exit is known. A core that
must exit on a `cancel` frame reads through the request and cancel line
feeds with `read_stdin {lines: 2}` and then ends, so it releases only after
the frame reached its own stdin, whatever the SDK does with stdin
afterwards.

With `deadline_after_started`, the runner starts a new deadline when it
receives the fake core's `started` event after the request read. The
optional `touch_on_deadline` file releases a scenario waiting for the
SDK to observe the deadline. A transport case with `core.scenario` can use
`deadline_after_file` to time a wait before `hello`. The runner keeps the
normal launch budget until the SDK has attached the core and the runner
has observed the named file relative to the scenario. It then replaces the
operation deadline. A case can specify only one of `deadline_after_started`
and `deadline_after_file`.

The cases cover: `hello` missing, delayed past a cancel, of the wrong type,
without or with an ill-typed `core_version`, for another protocol, not UTF-8,
not an object, unterminated, with an invalid byte inside an otherwise
valid field (so replacement decoding would accept it), at exactly 32 MiB including the line feed
(accepted) and one byte over (rejected), and after another frame; a reply
sent right after `hello` and a `hello` released only by an early SDK write; a
missing and a non-executable core; frames with the wrong `run_id` or
`provider`, a gap in `sequence`, `stream_truncated` activity from the core,
an event after `finished`, a `finished` of the wrong shape for the
operation, reversed or missing inventory entries, invalid frames, a
`finished` frame buffered before the exit, a valid inventory with
distinct values, and an invalid frame followed by a flood; stdout EOF with a live core, an exit with stdout held by a child,
`finished` followed by a hung exit, a `finished` after the watchdog, an
exit without `finished` with no cancel, after a cancel and after the
deadline (also with partial answer text), a cancel while the request is
only partly written to a core that does not read, and a core `truncated`
flag merged with the SDK's queue overflow, and the overflow alone, each
giving 128 live events and one `stream_truncated`.

Policy vocabulary uses the independent `approval_policy` hello feature. SDKs
omit an unset policy and require this bit before sending an explicit policy in
either operation. A missing bit gives `core_error` without a request write.
The bit grants no route eligibility. Qualified policy evidence is keyed by
operation, provider, OS, mode, retention and policy value in
`protocol/run-evidence.json`. Both providers support configured `auto_deny`
on macOS, Linux and Windows. On those systems, Claude also supports configured
`auto_approve` for eligible workspace `Read`, `Write` and `Edit` requests.
Codex configured auto-approve remains disabled. Interactive sessions support
`auto_deny` only, in fresh ephemeral `ask` sessions.
[Policy qualification](configured-runs.md#optional-approval-policies)

## Negotiated interactive event credit

A core lists `interactive_event_credit` in `hello.features`. An SDK opts in by
adding `event_window: {"frames":512,"bytes":34603008}` to `open_session`.
Both fields are required: frames is 1-512 and bytes is 33,554,432-34,603,008.
Counts introduced by this extension require unsigned decimal integer tokens,
without fractions or exponents. Duplicate recognized fields, missing fields,
wrong types and arithmetic overflow are invalid. Unknown fields remain ignored.
Invalid windows fail with `invalid_request` before provider launch. A valid
window takes effect before startup output, including preparation failure.
Without advertisement or selection, the complete legacy behavior applies and
neither peer sends extension frames.

Every non-droppable `session_event` except `command_result` consumes one frame
and its exact encoded byte count, including LF and final sequence. The core
reserves both atomically before writing and keeps an outstanding FIFO ledger.
The window includes partial writes, pipe contents, decoded events and credit
in transit. A blocked event stays at the FIFO head; receipts remain eligible.
Sequence is assigned on selection, so intervening receipts can change the
encoded size. Each legal core frame fits the minimum empty byte window.
No queue lock is held during pipe I/O.

On public consumption the SDK sends
`{"type":"event_credit","session_ref":"s1","through":17}` through its sole
stdin writer. The through value is 1 through unsigned 64-bit maximum and must
name an outstanding credited event. It cumulatively acknowledges that exact
FIFO prefix. Identity mismatch, unsolicited credit, duplicates, stale credit
and future or noncredited sequences are invalid frames. Credit creates no
command ID, receipt or event sequence. The core processes it before command
admission. The SDK keeps only the latest unsent acknowledgement and services
commands and credit fairly. Decoding stdout never waits for a credit write.

The SDK uses one FIFO bounded by the negotiated counts. Droppable events use
only spare capacity and consume no credit. Before accepting a credited arrival,
it evicts enough droppable events, suppresses further affected updates and
emits one local `stream_truncated` immediately after that turn's terminal.
Local notices return no credit. Validated receipts settle waiters immediately
and have an independent limit of 16,385 frames of 2,048 UTF-8 bytes each,
including LF. Cancelling a waiter does not remove its public receipt. Iteration
merges FIFO heads by wire sequence. Oversized rejected receipts replace only
`error.message` with `The command was rejected.` after final sequence assignment.
Identity, outcome, code and reason remain intact. A remaining violation is a
core framing failure. SDKs reject oversized receipts before settling waiters.
Confirmed title writes use 256 independent permits, reserved before native
dispatch and released after writing titles. Saturation rejects the command
with `cancelled/event_backlog_full`; command permits end after receipt writes.

After provider settlement, command rejection, turn completion and cleanup, the
core atomically seals receipt production. It finishes the current write,
flushes queued receipts, then emits exactly one priority barrier:

```json
{"type":"commands_done","session_ref":"s1","provider":"codex","last_sequence":18,"ordinary_count":2,"close_id":null,"status":"failed","error_code":"provider_error"}
```

All fields are required. The barrier consumes no sequence. `last_sequence`
is the preceding event sequence, 0 through unsigned 64-bit maximum.
`ordinary_count` is the independently recorded admitted ordinary command
prefix, including a command-limit rejection, from 0 through 16,385. `close_id`
is the separately admitted priority close ID or null. Status and error code
use the session enums; error is null exactly for `closed`. The SDK checks
identity, sequence, the exact receipt set for that prefix and priority close,
and terminal consistency. Unadmitted commands racing provider exit may remain
unanswered; missing admitted receipts are errors. Successful explicit close
requires its accepted receipt; idle closure needs none. Duplicate barriers,
unsolicited barriers, receipts after the barrier and negotiated `finished`
without a barrier are frame errors.

On the barrier the SDK stops admission and policy submission, retires credit
and settles unsent or unadmitted waiters with terminal failure or
`session_closing`, preserving settled outcomes. The core permanently disables
credit gating and drains remaining events in FIFO order, then writes `finished`
last with matching status and error code. Valid acknowledgements already in
transit can retire their outstanding ledger prefixes. No further stdin
participation is required. EOF and ordinary provider exit preserve lossless
events. During terminal reader backpressure the SDK pauses the ordinary exit
watchdog, while an abandoned consumer retains the bounded stall failure.
Explicit close or cancellation switches to counted draining even during that
wait, merging discard accounting into one local `events_discarded` notice.
Protected core frames and close grace remain unchanged. Malformed transport
and unexpected stdout EOF retain the existing failure and cleanup behavior.

Configured `run` requests also select `interactive_event_credit` with the same
optional `event_window`. Credits identify the run through `session_ref=run_id`.
The bounded control reader accepts credit grants independently of approval replies;
other interactive commands remain invalid for a one-turn run. Approval events use
the shared event window and receipts use the independent command reserve.
Ordinary run events retain their existing lossy 128-event SDK allowance.

Configured runs seal commands with the same `commands_done` barrier before draining
remaining events. A successful run uses `closed` in this control barrier and
`succeeded` in its final run result; the SDK validates their equivalent outcomes.
Failed run barriers carry the final error code. Configured run barriers accept
the shared error codes, `limit_unsupported` and model selection errors.
Older cores without the advertised credit capability keep the legacy configured
control path.

## Native tool selections

The `native_tools` hello feature describes wire support. Send the optional
unique array only when it is nonempty and the worker advertises the feature.
An older worker receives no request bytes for a native tool operation.
Availability comes from operation-scoped discovery. Claude search routes
verify launch options at startup, check the init registry and monitor tool
events. A mismatch or unexpected tool fails the run and settles the provider
process tree. Monitored runs require complete native output before success.
A call can occur before the core observes it. Restricted Codex requests for
`web_search` fail with `unsupported_setting` before CLI launch.

`artifact_dir` names the caller's destination for `image_generation` and
requires the same hello feature. The terminal success shape can carry
`artifacts` with `path`, `media_type` and `byte_count` for each published
file. Only successful image requests with a destination can receive the
member. Native tool refusals carry `tool`, `reason` and `remedy` on
`invalid_request`, `unsupported_setting` or `permission_denied`.

## Workspace trust

The core advertises `workspace_trust` in its protocol 1 hello when it
understands the operation. Clients check that bit before sending the
[workspace trust request](../protocol/schema/workspace-trust.schema.json).
The bit describes wire support. Each provider and OS combination has a
separate activation gate.

The single `workspace_trust` request carries an operation ID, provider,
absolute folder, action, deadline and maintenance-window assertion.
Actions are `inspect`, `grant` and `revoke`. A mutation preview sets
`dry_run` and returns an opaque action-bound token. An apply request
requires the matching token and `consent: true`. Cancel the operation
using the usual control frame.

The core emits one `finished` envelope with a `workspace_trust`
result keyed by operation ID and provider. A success carries a typed
report and a failure carries a redacted error. A preview can carry
`preview_note`. The optional field `splits_hard_links` is true when the
preview proposes replacing a hard-linked store or a verified change has
split its links. The result omits internal staging diagnostics. The
error's `message` has a 256-character limit.
Every terminal result carries independent states for mutation and helper
teardown. Partial dispatch or loss of the terminal envelope may leave
both states uncertain. See [the SDK workflow](integration.md#maintain-native-workspace-trust)
for admission and recovery.

## App tools and tool inventory

A core that implements the app profile advertises `app_tools` in
`hello.features`. Require it before sending a run with
`permissions: "app_tools"` and
`app_tools: {command, args, allowed_tools, native_tools}`. The latter two
lists refer to the unqualified app MCP tool names and exact native tool
names respectively. `args` and the native list default to empty. The
serialized `app_tools` value can take up to 64 KiB. A run with the
removed `host_policy_attested` field fails with `unsupported_setting`. The
profile accepts ephemeral Claude runs only.

With `app_tools_multi_server` in hello, the alternative payload is
`app_tools: {servers: [[name, server_config], ...], native_tools?}`.
The array preserves startup order. The top-level native allowlist applies
only to runs. Each server config supplies its own command, args and tool
allowlist. Both inventory operations report a separate
`app_tools_multi_server` eligibility entry.

With `app_tools_system_prompt` in hello, `run` and `open_session` accept
`system_prompt` beside `app_tools`: 1 byte to 16 KiB of UTF-8 text that is not
blank and contains no NUL. A malformed value returns `invalid_request`. Any
other permission profile returns `unsupported_setting`. The field replaces
Claude's default system prompt, and no frame repeats it. Both inventory
operations report a separate `app_tools_system_prompt` eligibility entry.

The core starts the named MCP servers itself and relays authorized calls
over Claude's control channel. It checks same-process `initialize` and
`mcp_status` replies and the MCP handshake before writing the user frame.
The profile opts into `event(kind="app_tool")` with
`app_tool: {name, call_id, phase, is_error?, server?}`. Result phases include
`is_error`. Call and denial phases omit it.

An interactive app-only session requires `interactive_app_tools` in hello,
plus `interactive` and `interactive_ephemeral`. The feature bit describes
the wire contract. The worker's live evidence and runtime checks determine
whether the request can start. Send `provider: "claude"`,
`permissions: "app_tools"`, `session: "ephemeral"` and
`app_tools: {command, args, allowed_tools}` on `open_session`. The model,
effort, executable, startup timeout, turn deadline and idle close timeout are
optional. Omit trust, approval, environment, title, resume and native tool
fields. An unavailable route or incompatible setting returns
`unsupported_setting`. A malformed app configuration returns
`invalid_request`. Worker permissions, subscription checks and inconsistent
provider records can end the session with `permission_denied`,
`subscription_required` and `protocol_error`, respectively.

App-only sessions emit `tool_call` on the turn with
`data: {call_id, category: "mcp", tool, status}`. The name is unqualified
and the status is `started`, `completed`, `failed` or `declined`. Session
state reports `approval_mode: "ask"`. No approval frames are emitted.
Both event shapes include `server` for named configurations. The single
`AppToolsConfig` form omits it and registers its server as `app`.
An interactive provider inventory reports
the eligibility of this profile in `feature_checks.interactive.app_tools`
with `problem` and `minimum_version`. Run eligibility lives separately in
`feature_checks.run.app_tools`.

When hello lists `tool_inventory`, the SDK sends `tool_inventory: true`
to receive `event(kind="tool_inventory")`. The event's `tool_inventory`
object carries `native_tools` and `mcp_servers`. Each server has
`name`, `status`, `source` and `tools`. An unknown native or server
tool list or unknown source is `null`. The latest usable observation is
available on the result when known and requested. An absent result member means
unavailable. The SDK can use an older core with the inventory unavailable.
Claude `app_tools` runs report MCP inventory from `mcp_status` before the
prompt. Other Claude runs use the inventory in `system/init` for
reporting only, just after the prompt.
Both event kinds use the ordinary run event sequence and truncation rules.

## Subscription headroom and image input

`usage_headroom` and `image_input` are independent hello capabilities.
A run that uses both requires both bits. The SDK writes no request when a
required bit is missing. Both opt-ins keep `prompt` as a string and use
the existing run lifecycle.

- `max_used_percent` is an object containing `session`, `weekly`, or
  both. Values are finite numbers from 0 to 100. `on_unavailable` is
  `"refuse"` by default and may be `"allow"`. Empty, absent or null
  thresholds disable the policy. When disabled, the SDK omits both fields.
  The terminal `usage_readings` array uses rate-limit window objects.
  It contains unique requested windows in session then weekly order,
  with durations 300 and 10080 minutes and a verified reset. No readings
  means the field is omitted. An over-threshold reading requires
  `usage_headroom` and takes precedence over a missing window.
- `images` is a nonempty ordered array of closed objects with a
  `data` string containing canonical padded base64. The SDK omits an
  empty tuple. Both providers use the same frame. Duplicate members and
  invalid envelopes fail before routing. The frame limit includes the newline, deadline slot and any
  negotiated extension.
- `finished.result.image_cleanup_error` is a closed object containing
  `code: "image_cleanup_failed"` and either `reason: "process_unsettled"`
  or `reason: "private_residue"`. It is valid only on a failed,
  timed-out or cancelled image request. The SDK rejects an unsolicited
  or malformed reading, guard error or cleanup field.

See [the session contract](session-contract.md#subscription-usage-guard)
and [qualification ledger](verification.md#subscription-usage-guard).
