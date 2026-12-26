# Codec vectors

Use shared vectors to test an SDK's frame encoder and decoder.

`tests/conformance/codec/*.json` follow
[`codec-vectors.schema.json`](../../src/protocol/schema/codec-vectors.schema.json).

| Field | Meaning |
| --- | --- |
| `inbound` | Decode core output from `context.start`. |
| `outbound` | Encode the supplied values to exactly the given bytes, or reject them. |
| `context.start`: `before_hello` | Unopened decoder; first frame is handshake. |
| `context.start`: `after_open` | Default; after valid `hello` and operation frame. |
| `context` | Expected run or session identity. |
| `input` | Raw frame text. |
| `input_base64` | Raw bytes. |
| `generate` | Large frames: `prefix`, `repeat` times `count`, `suffix`. |
| `frames` | Ordered inputs for a stateful vector. |
| `expect` | `{"accept": bool, "code"?, "fields"?}` |
| `expect.code` | `core_error` for rejected inbound, `invalid_request` for rejected outbound. |
| `expect.fields` | Decimal or plain strings compared as text after exact SDK conversion. |

Raw input prevents a runner's JSON parser from rounding numbers before the codec sees them.
The stateful decoder must reject a frame after `finished`. This checks the codec alone, since transport stops reading after `finished`.

## Outbound encoding

- Compact JSON, members in outbound vector order.
- Escape strings as Python `json.dumps(..., ensure_ascii=False)` (`\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t`; other U+0000 to U+001F as lowercase `\u00xx`; everything else raw UTF-8).
- Lone surrogate: `invalid_request`.
- Frame plus LF: at most 8 MiB.
