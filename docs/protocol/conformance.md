# Conformance cases

Use the shared fixtures to check every SDK against the same behavior.

## Conformance suite

Cases live in `protocol/conformance/cases/<area>/<name>.json` and follow
[`conformance-case.schema.json`](../../protocol/schema/conformance-case.schema.json).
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
[SDK cases](sdk-cases.md#sdk-cases).

- A case names an `operation`, an optional `setup`, the `request`, an optional `control`
  for how the runner consumes a run, one fake CLI scenario per provider in `fake`, and
  the `expect`ed events, result, observations and released locks.
- Expectations list only what they check: an omitted key is unchecked, and an explicit
  `null` must be null.
- `redacted` strings must not appear in any public event, result or provider entry.
- Cases use synthetic data only.

`tags` limit a case to some hosts: `posix_only`, `windows_only`,
`macos_only`, `linux_only` and `non_macos`. A runner skips a case whose tags
exclude its host and reports the skip.

- `requires` lists the opt-in features a case needs (see
  [versioning](versioning.md#versioning)); the schema requires it for every opt-in
  request field (`output_schema`, `session` and `resume_session_id`, `reports`), and the
  runners pass those fields to the core as given.
- Such a case can expect `result.structured_output` and `report` events with their
  `report`.
- The Rust harness runs every case whose features its build ships
  (`protocol/conformance/core-features.json`, which the core's `hello.features` must
  equal) and checks, on every case, that the core sends no opt-in value the request did
  not opt into.
- An SDK runner keeps one set of the features it supports, skips exactly the cases whose
  `requires` is not a subset, names them, and asserts that its skips equal that rule's
  set.
