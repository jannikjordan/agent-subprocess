# Errors

Look up normalized error codes and decide how to handle a failed operation.

A failed result carries an error with `code` and `message`. Interactive errors can also carry a `reason`. Schema, report and explicit delta preflight can raise `RunSettingError` before a run starts.

| Code | Meaning | What to do |
| --- | --- | --- |
| `cli_missing` | No usable provider CLI or the override is missing | [Install](installers.md) or check the executable path |
| `invalid_request` | Invalid request value, selector, retention pair or reply | Check [request fields](requests.md) and offered decisions |
| `unsupported_setting` | CLI option, profile, host or setting refused | Check [feature eligibility](feature-checks.md) |
| `permission_denied` | Host denied access, project Codex configuration, or unexpected tool exposure or use | Check the workspace and profile permissions |
| `auth_required` | CLI signed out | Sign in on the worker with `codex login` or `claude auth login` |
| `subscription_required` | Unsupported subscription, free account or API key | Select an eligible subscription in the CLI |
| `auth_check_failed` | Unreadable account status, missing Codex home or inconsistent guard evidence | Check binary, account and routing. See [account checks](sign-in-status.md) |
| `quota_exceeded` | Provider usage or rate limit | Check account limits and wait for quota to reset |
| `provider_error` | Provider failed, or host could not run or contain its process | Inspect the normalized message and host setup |
| `protocol_error` | Provider output contract broken, including record or answer caps | Check CLI compatibility and report with synthetic evidence |
| `output_invalid` | No valid final object, schema retries or local validation budget exhausted | Check output and [schema](structured-output.md) |
| `core_error` | Core missing, handshake or protocol failure, watchdog expiry, store resolution or writer claim setup failure | Check the SDK and core installation. See [writer claims](results-and-events.md#linux-writer-claims) |
| `timeout` | Deadline ended the run (`timed_out`) | Review the operation deadline |
| `cancelled` | Caller cancelled (`cancelled`) | Handle the terminal cancellation |
| `session_not_found` | Resume store missing or native session ID unknown | Offer a fresh session, keeping the app transcript |
| `session_busy` | Another library writer holds the claim, or native Codex holds the thread lock | Close the other writer before resuming |
| `turn_active` | Interactive turn running | Wait for the turn to finish before sending or switching modes |
| `session_closing` | Session draining; commands refused | Wait for the terminal result |
| `unsupported_operation` | No official provider path for the interactive command | Check [chat and approval rules](chat-events.md) |
| `consumer_stalled` | SDK reserve full or consumer stopped making progress | Drain events and handle the terminal error |
| `limit_unsupported` | Selected turn limit or usage guard route is unsupported | Check [usage limits](usage.md) and [guard coverage](usage-guard.md) |
| `limit_turns` | Qualified native turn limit reached | Inspect `limits_hit` and the terminal result |
| `usage_headroom` | Verified quota utilization exceeds requested threshold | Wait for headroom or explicitly change the threshold |
| `usage_unavailable` | Requested quota reading missing or unverified | Inspect the [missing reading policy](usage-guard.md#unavailable-readings) |
| `usage_probe_failed` | Quota probe failed or could not settle without a specific diagnosis | Check provider status before retrying |
| `unsupported_input` | Image route, model or acceptance unsupported | Check [image requirements](images.md) |
| `image_validation_failed` | Image validator failed | Check [image validation](images.md#validation-limits) |
| `image_cleanup_failed` | Image cleanup was the sole failure | Inspect `image_cleanup_error`; the core continues settlement |
| `auth_device_disabled` | Codex device authorization disabled | Enable device code authorization in ChatGPT Security settings |
| `auth_terminal_required` | GUI sign-in cannot complete on this host | Sign in using a terminal on the CLI host |
| `auth_cleanup_unsafe` | Claude GUI cleanup could not be confirmed | Account status unknown; core retains claim and continues cleanup |
| `provider_error` / `app_server_startup` | App server failed to start | Check [server configuration](app-tools.md#mcp-startup) |
| `provider_error` / `app_server_lost` | App server exited or violated MCP | Check server health. Verify committed actions before retrying |
| `provider_error` / `app_mcp_timeout` | MCP or status response timed out | Check server and provider response |
| `unsupported_setting` / `managed_mcp_conflict`, `mcp_sideload_disabled`, `mcp_server_filtered` | Managed settings block MCP activation | Check administrator-managed policy |
| `unsupported_setting` / `workspace_untrusted` | Native workspace trust required | Review [workspace trust](workspace-trust.md) |
| `permission_denied` / `unrestricted_ack_required` | Full-access consent missing or false | Obtain explicit workspace and full-access acknowledgement |
| `invalid_request` / `decision_not_offered`, `request_not_pending`, `wrong_kind`, `field_not_allowed` | Approval reply cannot be accepted | Check pending card, offered decisions and allowed fields |

For run resume, `session_not_found` and `session_busy` apply only when resuming. Interactive sessions can also report `session_busy`. The SDK reserves `consumer_stalled` for itself; the core never sends it.

For missing Codex home on a fresh operation, including ephemeral configured runs, check `CODEX_HOME`. Run `codex login` in the same environment.

Configured runs retain store identity and SQLite locality checks. A missing store on resume remains `session_not_found`.

See the [wire error codes and reasons](../protocol/errors.md#error-codes) for detailed reason values. Error messages omit raw provider records, stderr, prompt text and account identity.
