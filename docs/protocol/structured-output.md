# Structured output and task reports

Negotiate and validate structured output and model-reported milestones.

## Structured output

The SDK may send `output_schema` after a hello that lists that feature.
Without the bit, the SDK reports `core_error` before its first write.

The core checks in this order:

1. Deadline and selectors. An invalid selector returns `invalid_request`.
2. Route evidence. A valid but unverified route returns `unsupported_setting` before schema validation, workspace policy or CLI discovery.
3. Schema validation, before workspace checks.

A compatible CLI must declare the schema option.

### Schema subset

| Node or limit | Rule |
| --- | --- |
| Root | Closed object |
| Object | 1-100 properties, each listed once in `required`, `additionalProperties` is false |
| Array | One item schema |
| Scalar | `string`, `boolean`, `integer`, `number`, `null` |
| Scalar enum | 1-100 distinct values of its type |
| Non-root `anyOf` | 2-8 branches, no direct union branch |
| Typed node | `title` and `description` allowed |
| Union | `description` allowed |
| Compact UTF-8 schema | 16 KiB |
| Schema path | At most 10 nodes |

Other keywords, references and formats are outside the subset.

### Exact JSON limits

- Both schema and output use strict UTF-8 JSON with Unicode scalar strings.
- Duplicate decoded names fail at every level, including repeated schema or output
  fields.
- Each payload has at most 32 containers along a path and 65,536 values including the
  root.
- Numbers use exact decimal comparison.
- Tokens have up to 64 bytes, explicit exponent magnitude up to 999, up to 34
  significant digits and adjusted exponent from -308 through 18 for nonzero values.
- Values are within the signed 64-bit endpoints.
- Signed zero normalizes to zero, integral decimals satisfy `integer`, and booleans are
  distinct from numbers.
- Equivalent number spellings count as one enum value.

### Validation and terminal result

- On opted-in success `result.structured_output` is a validated object of up to 1 MiB
  compact UTF-8 JSON.
- Validation has a 1,000,000-step budget and counts toward the deadline.
- The field is absent on failure and on ordinary runs.
- An invalid schema gives `invalid_request`.
- An invalid, missing or ambiguous final object after otherwise successful completion
  gives `output_invalid`.
- Native framing defects retain `protocol_error`.
- A resumed Claude launch preserves `session_not_found` when its startup diagnostic
  identifies the exact requested session.
- A structured result must come from the current primary invocation.
- A malformed or unsolicited structured result from the core gives `core_error`.
- [Provider handling](../reference/structured-output.md#provider-schema-support)

## Task reports

- The SDK may send `reports` after a hello that lists that feature.
- The `reports` field declares 1-16 milestone types, each with 1-16 required fields typed `string`,
  `number`, `integer` or `boolean`.
- Names match `[A-Za-z][A-Za-z0-9_]{0,63}`.
- A run selects at most one of `output_schema`, `reports` and `answer_deltas=true`.
- Any combination is `unsupported_setting` before either payload is read.
- Codex reports need a fresh ephemeral run.
- Then the core checks the route's live evidence and returns `unsupported_setting` with
  the remedy before validating the spec, the workspace or the CLI.
- On an eligible route an invalid spec is `invalid_request`, and a CLI whose help lacks
  the instruction option is `unsupported_setting` naming it.
- Fresh ephemeral `prompt_only` Codex runs have live evidence on macOS, Linux x64 and
  Windows 11.
- Claude requires the full fresh ephemeral, fresh persistent and resume sequence to
  qualify on a platform.

### Report extraction and validation

- The core adds one fixed instruction built from the declared names and types.
- The model may then put a line `@@report {"name":...,"fields":{...}}` in its primary
  answer.
- The core turns each accepted line into a `report` event and strips it from answer text
  and the result.
- Malformed, quoted, undeclared or nested lines in the current answer stay text.
- Claude's foreign-session, nested and replayed records cannot mutate answer or result
  state.
- Tool-profile checks still apply to those records.
- A `report` event carries `report` with `name` and exactly the declared `fields`, and
  `text` and `activity` are null.
- Strings hold at most 1024 UTF-8 bytes and numbers keep their exact decimal value.
- Reports are provisional display data: a model can omit, repeat or invent them, and the
  writer drops them like activity under pressure.
- An SDK rejects a report of an undeclared type, a wrong field type, a `report` member
  on another kind and any report without the opt-in as a frame error.
- [Provider handling](../reference/reports.md#provider-report-support)
