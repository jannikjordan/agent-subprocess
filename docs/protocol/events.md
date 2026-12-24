# Run events and ordering

Map run frames into public events, preserving ordering and truncation rules.

See the [example run](run.md#example-run) for event and terminal frames in wire order.

## Ordering

- `hello` is the first frame from the core and `finished` is the last.
  Every operation ends with exactly one `finished`, after provider cleanup,
  including on timeout, cancellation and startup failure. The core exits
  after writing it.
- `event` frames carry `sequence` numbers that start at 1 and have no gaps
  among the frames the core actually wrote.
- Counts are unsigned 64-bit integers: `sequence`, the `usage` values and
  `window_minutes` range up to 18446744073709551615. A reader rejects a
  larger value, and the schemas carry the same maximum. JSON numbers that
  equal an integer, such as `1.0`, are accepted for these fields.
- Decoded core numbers must have a stored decimal exponent of at least
  -1999999999999999997 and an adjusted exponent of at most 999999999999999999 (stored
  exponent plus significant digit count minus one).
  - These bounds apply before removing trailing zeros, including to zero, independently
    of the Python decimal backend or caller context.
- If stdin closes before the operation message arrives, the core starts
  nothing and exits without `finished`.

## Public events

The SDK turns frames into the public session contract:

- Each `event` frame becomes one public event of the same kind, a `report` event with
  its typed report.
  - `finished` becomes the public `finished` event carrying the result, and settles the
    result at once.
  - The SDK reaps the core process separately and never makes the caller wait for its
    exit.
- The SDK renumbers public events so their sequence numbers start at 1 and
  stay contiguous, whatever either side dropped.
- The SDK queue holds 128 pending public events.
  - When it first overflows, the SDK drops further live updates.
  - The core's own writer queue holds at most 256 frames.
  - When the core writer queue is full, the core drops further `activity`, `report` and `answer_delta`
    frames, keeps the latest `answer_snapshot` and a reserved slot for `finished`, and
    sets `truncated: true` on `finished`.
  - The core never reports truncation as an event: `stream_truncated` is reserved for the SDK,
    and the event schema rejects it from the core.
- If either side truncated, the SDK emits exactly one `activity` event with
  `stream_truncated` immediately before `finished`. The result stays
  authoritative.

## Usage snapshots

- A usage event replaces the previous reading.
- An all-null observation clears it.
- The core retains accepted accounting before trying to enqueue the event and omits the
  terminal summary if every count is unknown.
- A terminal result from the core is authoritative, including when it omits the summary.
- If the SDK must synthesize a terminal result, it uses the latest validated reading.
- The SDK keeps received usage events through ordinary queue overflow.
- A full usage reserve coalesces its newest pending event into the latest snapshot.
- The terminal frame bypasses this reserve.
- Discovery rows for `run_usage` and `live_usage` use the existing `[feature, profile, retention]` shape and qualify default options.
- Request tags are local to the SDK and have no wire representation.

## Run usage

- The SDK adds `run_usage:true` to a run request when `hello.features` lists
  `run_usage`.
  - The core then may send `event.kind="usage"` and `finished.result.usage_summary`.
  - The usage event requires `usage_summary` and omits `text`, `activity` and `report`.
  - Other event kinds cannot carry the summary.
  - Both payloads use the same seven nullable unsigned 64-bit counts.
  - Requests without the opt-in receive legacy frames.
