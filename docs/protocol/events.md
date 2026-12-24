# Run events and ordering

Map run frames into public events, preserving ordering and truncation rules.

See the [example run](run.md#example-run) for event and terminal frames in wire order.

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
  - When it is full, the core drops further `activity`, `report` and `answer_delta`
    frames, keeps the latest `answer_snapshot` and a reserved slot for `finished`, and
    sets `truncated: true` on `finished`.
  - It never reports truncation as an event: `stream_truncated` is reserved for the SDK,
    and the event schema rejects it from the core.
- If either side truncated, the SDK emits exactly one `activity` event with
  `stream_truncated` immediately before `finished`. The result stays
  authoritative.
