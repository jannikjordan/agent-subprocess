# SDK runner contract

Use the same feature and timing contract in each language SDK.

- The Python SDK uses this runner contract.
- The planned C# and Node.js runners will use it as well.
- See [conformance cases](conformance.md) for fixtures, [runners](runners.md) for confinement and outcome accounting, and [session vectors](session-vectors.md) for lifecycle checks and API differences.
- [Protocol conformance suite](conformance.md#conformance-suite)

## Feature vocabulary

- The [case schema](../../src/protocol/schema/conformance-case.schema.json) defines
  the feature names allowed in `requires`. The
  [core feature manifest](../../tests/conformance/core-features.json) lists
  the `hello.features` expected from release and debug builds.
- Provider inventory flags never appear in `requires`.
  - `interactive_auto_review` and `interactive_full_access` indicate verified modes for
    a specific provider.
  - The SDK uses the wire feature `interactive_permission_modes` before requesting
    either mode.
  - [Core feature negotiation](versioning.md#versioning)
- A runner keeps one supported set, read from
  `src/sdks/<sdk>/supported-features.json`, with the features available in the
  SDK's public API. A case whose `requires` is
  not a subset is `FEATURE_SKIPPED` and named.
- Test-only features start with `x_test_`.
  - They are never in a `supported-features.json`, never compared with a production
    core's `hello.features`, and a runner admits such a case only through an internal
    test seam and counts it in its own `SEAM_CASES`.
  - Until its seam exists a runner reports such a case as `FEATURE_SKIPPED`.
  - Against a release core such a case is not a feature skip: it needs the debug core,
    like a hook case, and joins the release skip set ([release rule](runners.md#release-eligibility)), so a
    strict release comparison still admits no feature skip of a production feature.
- [`tests/conformance/core-features.json`](../../tests/conformance/core-features.json) lists the features each core build (`release`, `debug`) must advertise,
  and in `debug_only` the test seam features no release build lists.
- The manifest's `optional` features follow in both builds. No SDK requires them; `local_only` is needed only
  for a client that sets a [local only](../reference/local-only.md) option.
  - Runners check the core under test against it and skip by it, never by the core's own
    `hello.features`, so a core that stops listing a shipped feature fails instead of
    skipping that feature's cases.
- A missing feature defers only the obligations it gates for the case's
  scope and operation: the runner still checks every other member of the
  case and refuses one it cannot exercise.

## Run opt-ins

- The `answer_deltas` bit covers a true run selector.
- Cases that request it declare `requires: ["answer_deltas"]`, including clean refusals.
- False is omitted by SDKs and needs no feature.
- The fake-core transport cases prove negotiation without enabling production evidence.
- Exact error fixtures use `expect.result.error.message`; both runners compare the whole
  string, including punctuation.
- Claude D's fake route uses the existing confined debug fixture hook, the producer
  barrier and calibrated timing observer.
- The production evidence table enables only the verified Claude routes listed in the
  [provider delta support](../reference/results-and-events.md#provider-delta-support).
- Clean Codex delta requests remain refused.
- Claude report qualification is recorded in the [provider report support](../reference/reports.md#provider-report-support).

## Observer calibration

- Observer calibration uses one locked sequence journal for native forwarding and public
  delivery.
- It runs with fine clock samples, 15.6 ms ticks and a constant tick, so causal ordering
  never depends on clock resolution.
- Cross-process contention must retain one unique sequence.
- Clock samples remain diagnostic; the run deadline bounds timeliness.

## Reports and structured output

The `reports` bit covers the `report` event and its request field. Cases
that request it declare `requires: ["reports"]`, including refusals, and
runners adapt the case's `reports.reports` array to the SDK's public types.

- The `output_schema` bit covers the wire vocabulary.
- Cases that request it declare `requires: ["output_schema"]`, including refusals.
- Use `output_schema_json` and `structured_output_json` for exact numeric comparisons,
  and `output_schema_members` for Rust wire cases with repeated field names.
- Inventory checks use explicit overrides in shared cases.
- The confined Rust two-binary test checks run capability and interactive fallback on
  separate installations.

## Runner constants

- [`tests/conformance/runner.json`](../../tests/conformance/runner.json), schema
  [`runner.schema.json`](../../src/protocol/schema/runner.schema.json), holds the values
  every runner reads instead of copying: `slack_seconds`, `epsilon_seconds`,
  `reap_bound_seconds`, `close_bound_seconds`, `run_deadline_seconds`,
  `inventory_deadline_seconds`, `discovery_roots`, `trace_names` and
  `rust_only_operations` (the operations SDK runners and the package smoke exclude as
  host-excluded), and for interactive sessions `close_grace_seconds`,
  `control_reserve_bytes` and `session_queue_frames`.
- Runners read these values and keep no copies; a harness-local budget against hangs is
  not one of them.
- Barrier timeouts stay case-local.
- A flaky timing case gets two focused attempts, never a wider tolerance for one runner.
