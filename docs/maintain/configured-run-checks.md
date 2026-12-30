# Configured run checks

Qualify configured runs and verify the wire behavior.

<a id="for-maintainers"></a>

## Enable a feature

`src/protocol/run-evidence.json` holds one row per provider, OS and feature. To enable a row:

1. Set both `status="PASS"` and `enabled=true`.
2. Regenerate the protocol tables.

- A configured `answer_deltas` row also needs an enabled `run_user_cli` row for the same
  provider and OS.
- All six configured delta rows passed native timing and gate C checks.
- An ordinary snapshot qualification does not qualify deltas.
- Synthetic evidence in tests does not qualify a real account or host.

See [provider verification](../reference/support-table.md#feature-support) and [the session contract](../reference/requests.md#request).

## Native delta qualification

A test must prove that text reaches the app before the CLI has finished the answer.

**With fake CLIs.** Run `configured_deltas_public_python_native_barrier` in the core test
suite. `AGENT_SUBPROCESS_TEST_PYTHON` can select the Python interpreter.

- The candidate core's typed fixture runs the public Python SDK against fake native
  providers through a byte relay.
- Public iteration records each delta in the causal journal before it releases that
  item's completion.
- Both providers must agree with the snapshot, finish within the deadline, and cancel
  separately after a delta.
- Python tests also check the four combinations of hello bits and the return of credit.

**With real CLIs.** Real qualification reuses the causal observer in
`tests/sdks/python/_report_timing.py`. Its journal compares public delivery with the
native completion of the same answer item, on one monotonic clock.

These do **not** prove native streaming:

- clock samples alone
- tied observations
- commentary alone
- a snapshot that arrives after completion

Gate C must repeat the public Python timing and cancel checks on each candidate before
its row is enabled.

## Reproducing mixed-version checks

```sh
PYTHONPATH=src/sdks/python/src:tests/sdks/python python3 -m unittest test_configured_versions -v
```

`tests/sdks/python/test_configured_versions.py` accepts external frozen artifacts:

| Variable | Points to |
| --- | --- |
| `AGENT_SUBPROCESS_FROZEN_060_SDK` | `sdks/python/src` extracted from v0.6.0, with its `pyproject.toml` next to it |
| `AGENT_SUBPROCESS_PRIOR_CORE` | The native core binary built from v0.6.0 |
| `AGENT_SUBPROCESS_CORE_PATH` | The candidate core binary under test |
| `AGENT_SUBPROCESS_FAKE_CLI`, `AGENT_SUBPROCESS_FAKE_CORE` | Optional prebuilt fake binaries |

- Tests that need an artifact are skipped if its variable is unset. The skip names the
  variable.
- An invalid path fails.
- The raw-wire and scripted missing-bit checks need no frozen artifacts.
- Artifacts stay outside the repository. No account or live provider is used.

<details>
<summary>What the checks cover</summary>

- The frozen SDK runs in a separate interpreter against the candidate. This includes clean
  execution, inventory and missing-consent refusals for both providers.
- The current Python SDK runs against the actual prior core and against scripted missing
  capabilities.
- Refusals must start no provider.
- Handshakes with a missing capability must leave the core's stdin untouched.

</details>

## Wire behavior

- Raw-wire callers keep stdin open until the terminal result. Closing it during startup
  cancels the run, like an explicit cancel frame.
- Replies and immediate startup cancellation use the bounded control reader.
- Streamed events keep the same run identity on either launch route.
- Protected control traffic has its own queue allowance. All 128 ordinary event slots
  stay available.
- Excluded schemas, reports and unqualified deltas use the shared refusal rules for each
  feature. These include the required build names and exact remedies.
- Workspace consent is checked before feature payloads are read.
- Cancelling while terminal control traffic is backed up uses the shared counted drain. It
  leaves discarded controls and configured deltas out of delivery. One `events_discarded`
  notice reports them, with core and SDK counts.

## Versions for policies

| Policy | Tested with | Date |
| --- | --- | --- |
| `auto_deny` | Claude Code 2.1.348, codex-cli 0.178.0 | 2026-12-16 |
| Claude `auto_approve` | Claude Code 2.1.351, Haiku | 2026-12-17 |
| Codex `auto_approve` | codex-cli 0.180.0 ([evidence](../evidence/approvals.md#codex-file-change-scope)) | 2026-12-24 |

⚠️ Update the Python SDK and a separately installed core together. The feature check
knows only the SDK's own table.

| Combination | What happens with `auto_approve` |
| --- | --- |
| Claude, core older than 0.8.0 | Refused. Claude `auto_approve` needs the 0.8.0 core |
| Claude, 0.8.0 SDK with 0.7.0 core | The check can say available and preflight passes. Then the core refuses |
| Codex, newer SDK with older core | The core refuses the run |
| Codex, older SDK | `RunSettingError`, whatever the core supports |

When the core refuses, `Client.run()` and `Session.wait()` return a `RunResult` with
`status == "failed"` and `error.code == "unsupported_setting"`.

Interactive sessions follow the same refusal rules. They are qualified separately per
provider and OS. [Session approval policies](../reference/auto-approve-scope.md#optional-approval-policies)
