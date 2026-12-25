# Subscription headroom and image input

Negotiate usage thresholds and image input for one-shot runs.

- `usage_headroom` and `image_input` are independent hello capabilities.
- A run that uses both requires both bits.
- The SDK writes no request when a required bit is missing.
- Both opt-ins keep `prompt` as a string and use the existing run lifecycle.

- `max_used_percent` is an object containing `session`, `weekly`, or both.
  - Values are finite numbers from 0 to 100.
  - `on_unavailable` is `"refuse"` by default and may be `"allow"`.
  - Empty, absent or null thresholds disable the policy.
  - When disabled, the SDK omits both fields.
  - The terminal `usage_readings` array uses rate-limit window objects.
  - The array contains unique requested windows in session then weekly order, with durations
    300 and 10080 minutes and a verified reset.
  - No readings means the field is omitted.
  - An over-threshold reading requires `usage_headroom` and takes precedence over a
    missing window.
- `images` is a nonempty ordered array of closed objects with a `data` string containing
  canonical padded base64.
  - The SDK omits an empty tuple.
  - Both providers use the same frame.
  - Claude accepts the same model selectors as text runs. Its held and released
    turn initializations must name the same nonempty model.
  - Duplicate members and invalid envelopes fail before routing.
  - The frame limit includes the newline, deadline slot and any negotiated extension.
- `finished.result.image_cleanup_error` is a closed object containing
  `code: "image_cleanup_failed"` and either `reason: "process_unsettled"`
  or `reason: "private_residue"`. It is valid only on a failed,
  timed-out or cancelled image request. The SDK rejects an unsolicited
  or malformed reading, guard error or cleanup field.

See [Subscription usage guard](../reference/usage-guard.md#subscription-usage-guard)
and [qualification ledger](../evidence/usage.md#subscription-usage-guard).

## Native turn limit

- A positive `max_turns` integer requires `max_turns` in hello.
  - The core accepts exact integral JSON numbers such as `1.0`.
  - The number token uses the [shared exact decimal limits](structured-output.md#structured-output), including a 64-byte limit on its spelling.
  - Omit the field by default.
  - An older core receives no request when a cap is set.
  - A core that refuses the cap sends `limit_unsupported` with a remedy.
  - A verified cutoff sends `failed` with `limit_turns`, `limits_hit` set to
    `["max_turns"]` and `partial_text` set to the bounded answer earned before cutoff.
  - Both fields are required for that outcome.
  - The wire schema caps `partial_text` at 4,194,304 Unicode characters.
  - The core enforces a 4 MiB UTF-8 answer budget when building the text.
  - These codes and fields require the request opt-in and do not change protocol major
    1.
