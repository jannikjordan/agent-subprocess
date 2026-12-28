# SDK session queue rules

Check a language SDK's queue, control reserve and generated protocol tables.

## Session queue rules

- The droppable set and every closed wire enumeration come from the
  schemas through `scripts/checks/gen_protocol_tables.py`, which writes each
  SDK's table into its source; a drift test per SDK runs its `check`.
- The frame tables of every SDK come from the frame schemas: `_protocol_frames.py`
  for Python, `Generated/Frames.g.cs` for C#. The constraints across members are
  rules of the tables, read as
  [the description](../../scripts/checks/protocol_writers/model.py) says. A test compares
  that reading with the schemas and lists what differs.
- What a schema does not say is an `x-` annotation beside it:
  - `x-integer`: a whole number or an integer token.
  - `x-unique`: a member that must not repeat.
  - `x-max-bytes`: a byte limit.
  - `x-check`: a named check of the SDK.
  - `x-table`: the table of a `finished` member; null where the result has its own reader.
- The generator refuses:
  - an integer without `x-integer` and a `finished` member without `x-table`;
  - an unknown annotation, and an unknown value of a frame annotation;
  - a constraint it does not translate, and a shape whose constraints it would drop.
- The run-mode rules (`x-run-mode-rules` in `run.schema.json`) and the static run
  evidence (`src/protocol/run-evidence.json`) go through the same generator into each SDK
  and into the core (`rules/run_rules/table.rs`).
  - The generator refuses:
    - Unknown selector, feature, code or message field.
    - Feature missing label, subject or remedy clauses.
    - Duplicate rule or route, including under another ID.
    - Fallback rule with any condition besides `unverified`.
    - `min_features` outside feature count.
    - Singular `{subject}` in a rule that can name several features.
    - Evidence row without receipt.
  - Every remedy clause comes from the table, so no evaluator spells a setting.

## Legacy public queue

- The public queue of a session drops droppable kinds only; the overflow
  is sticky until the next `turn_finished`, then one `notice` with reason
  `stream_truncated` and that `turn_id` follows. With only non-droppable
  events queued the SDK stops reading the core.
- One serialized writer for commands; a command after `close` is a local
  error with a fixed message; the SDK holds no approval state and forwards
  replies unchanged.
- While a command awaits its result, or after `close`, the SDK keeps
  reading into a reserve at the tail of the public queue, bounded by
  `control_reserve_bytes` and by `session_queue_frames` frames, so frames
  of unread turns cannot accumulate and keep their order.
- Once the `close` result has been read, every frame that fits neither
  the queue nor the reserve is discarded and counted, protected frames
  included, and the stream ends with one `events_discarded` notice
  carrying the core's and the SDK's counts.
- When the matching result settles the last pending command and the public
  queue and reserve are full, the SDK holds the result frame and pauses
  reads until there is room. The command settles on receipt.
- A reserve that fills while a command still awaits its result fails the await
  with `consumer_stalled`, closes the core's stdin and settles under the
  watchdog: on POSIX the SDK never kills the core; on Windows it kills the
  core at expiry.

## Queue conformance checks

- The Python session conformance tests exercise the private queue.
- Unread turns exercise each reserve limit with decoded wire frames.
- The `close_without_consumer` fixture waits for event lane overflow before closing.
- Its wire reader resumes at the debug adapter's `cleanup-started` marker, after the
  discard cutoff.
- The Rust runner uses `held_terminal_max_bytes` to bound the wire bytes through
  `finished` above the sampled pipe prefix and the rest of one in-flight ordinary frame.
- The debug writer records whether adapter cleanup completed at publication.
- The Python test checks that record and the provider lock on receipt, then drains the
  public queue and checks the combined discard notice.

## Event credit vectors

- The event-credit codec vectors in `tests/conformance/codec/event-credit.json` are mandatory
  for Python, C# and Node.js on all three supported operating systems.
- A context with `event_credit: true` selects the negotiated extension after hello and
  open.
- `sent_commands` records command IDs and the priority-close flag in actual stdin
  transmission order before inbound frames are decoded.
- These vectors require exact prefix and receipt-set validation, strict counts and
  terminal barrier consistency.
- The legacy session vectors require rejection of an unsolicited barrier.
