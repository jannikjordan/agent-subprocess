# Errors

Look up normalized error codes and decide how to handle a failed operation.

A failed result carries an error with `code` and `message`. Run and interactive errors can also carry a `reason`. Refused native tools also carry `tool` and `remedy`.

Public exceptions can be pickled and copied. As with every Python exception, `__cause__` and `__context__` are not kept. A subclass with other constructor arguments needs its own `__reduce__`.

Rows with a slash show `code` / `reason`.

The core's check of a run can raise `RunSettingError` before a run starts. See [who decides a run](run-lifecycle.md#who-decides-a-run).

## Run

| Code | Meaning | What to do |
| --- | --- | --- |
| `cli_missing` | No usable provider CLI or the override is missing | [Install](installers.md) or check the executable path |
| `local_only_refused` | [Local calls only](local-only.md) does not offer this function | Read the reason; turn the option off where you may |
| `local_only_required` | `require_local_only` without a host policy that turns the mode on | Set the [policy file](local-only.md#turn-it-on) |
| `policy_invalid` | The policy file cannot be read or trusted | Fix its owner, mode or content |
| `invalid_request` | Invalid request value, selector, retention pair or reply | Check [request fields](requests.md) and offered decisions |
| `unsupported_setting` | CLI option, profile, host or setting refused | Check [feature eligibility](feature-checks.md) |
| `permission_denied` | Host denied access, project Codex configuration, or unexpected tool exposure or use | Check the workspace and profile permissions |
| `provider_error` | Provider failed, or host could not run or contain its process | Inspect the normalized message and host setup |
| `protocol_error` | Provider output contract broken, including record or answer caps | Check CLI compatibility and report with synthetic evidence |
| `output_invalid` | No valid final object, schema retries or local validation budget exhausted | Check output and [schema](structured-output.md) |
| `core_error` | Core missing, handshake or protocol failure, watchdog expiry, store resolution or writer claim setup failure | Check the SDK and core installation. See [writer claims](results-and-events.md#linux-writer-claims) |
| `timeout` | Deadline ended the run (`timed_out`) | Review the operation deadline |
| `cancelled` | Caller cancelled, or core ended a turn whose events were not read (`event_backlog_full`) | Handle the terminal cancellation |
| `unsupported_setting` / `effort_mismatch` | Reported effort differs from requested effort | Check the CLI and explicit effort |
| `unsupported_setting` / `session_retention_mismatch` | Native retention differs from requested retention | Check session retention |

## Chat

| Code | Meaning | What to do |
| --- | --- | --- |
| `session_not_found` | Resume store missing or native session ID unknown | Offer a fresh session, keeping the app transcript |
| `session_busy` | Another library writer holds the claim, native Codex holds the thread lock, or a [delete did not finish](delete-chats.md#a-delete-that-did-not-finish) | Close the other writer, then retry, or finish the delete |
| `turn_active` | Interactive turn running | Wait for the turn to finish before sending or switching modes |
| `session_closing` | Session draining; commands refused | Wait for the terminal result |
| `unsupported_operation` | No official provider path for the interactive command | Check [chat and approval rules](chat-events.md) |
| `consumer_stalled` | SDK reserve full or consumer stopped making progress | Drain events and handle the terminal error |
| `command_limit` | Session reached its command limit | Handle the rejection and terminal outcome |
| `unsupported_setting` / `workspace_untrusted` | Native workspace trust required | Review [workspace trust](workspace-trust.md) |
| `permission_denied` / `unrestricted_ack_required` | Full-access consent missing or false | Obtain explicit workspace and full-access acknowledgement |
| `invalid_request` / `decision_not_offered`, `request_not_pending`, `wrong_kind`, `field_not_allowed` | Approval reply cannot be accepted | Check pending card, offered decisions and allowed fields |

## Sign-in and installation

| Code | Meaning | What to do |
| --- | --- | --- |
| `auth_required` | CLI signed out | Sign in on the worker with `codex login` or `claude auth login` |
| `subscription_required` | Unsupported subscription, free account or API key | Select an eligible subscription in the CLI |
| `auth_check_failed` | Unreadable account status, missing Codex home or inconsistent guard evidence | Check binary, account and routing. See [account checks](host-auth.md) |
| `auth_mismatch` | Claude did not report that it would use the API key alone | See [API key](api-key.md#results) |
| `credentials_refused` | The provider refused the API key | Check the key and what it may use |
| `credit_exhausted` | The account of the API key has too little credit | Add credit |
| `auth_device_disabled` | Codex device authorization disabled | Enable device code authorization in ChatGPT Security settings |
| `auth_terminal_required` | GUI sign-in cannot complete on this host | Sign in using a terminal on the CLI host |
| `auth_cleanup_unsafe` | Claude GUI or code sign-in cleanup could not be confirmed | Account status unknown; for GUI, core retains claim and continues cleanup |
| `cli_too_old` | CLI below the required minimum | Upgrade the CLI or select a compatible executable |
| `auth_code_rejected` | Claude Code did not accept the sign-in code | Start the sign-in again for a new link |
| `auth_busy` | Another operation is changing provider credentials | Wait for that operation to finish |
| `auth_superseded` | Codex account changed before sign-in completed | Check account status |
| `auth_port_conflict` | Codex browser callback port is in use | Check the callback port |
| `auth_flow_failed` | Authentication could not be verified | Check the CLI and try again |
| `unqualified_platform` | Authentication route lacks platform qualification | Use terminal sign-in for Claude |
| `installer_unavailable` | Installation route unavailable | Check `reason`. For `package_managed_installation`, update with that package manager. Otherwise follow the official setup instructions |
| `installer_download_failed` | Installer download failed | Check the installer result |
| `installer_execution_failed` | Installer did not complete successfully | Check the installer result |
| `installer_verification_failed` | Installed CLI could not be verified | Check the native executable and auth compatibility |
| `installer_busy` | Another install or update holds the account installation claim | Wait for it to finish, then try again |
| `installer_no_change` | Installer left the qualified destination unchanged | Check the installer result |
| `installer_selection_mismatch` | Installed executable differs from the selected destination | Use the verified destination as an explicit executable |
| `update_check_failed` | The available CLI version could not be read | Check the network and proxy, then check again |

`check_cli_update` can also answer `checked` with the reason `update_channel_unknown` or
`package_managed_installation`. See [updates](installers.md#check-and-update-a-cli).

## Model

| Code | Meaning | What to do |
| --- | --- | --- |
| `unknown_model_family` | No eligible model in the requested family | Choose a model from the catalog |
| `model_family_unverifiable` | Family ordering cannot be verified | Select a literal model ID |
| `model_catalog_unavailable` | Native catalog unavailable | Check the CLI catalog |
| `model_effort_unsupported` | Requested effort is unsupported by the resolved model | Choose a catalog-listed effort |
| `model_selection_mismatch` | Effective model differs from the verified selection | Check the model and CLI configuration |

## Images

| Code | Meaning | What to do |
| --- | --- | --- |
| `unsupported_input` | Image route, model or acceptance unsupported | Check [image requirements](images.md) |
| `image_validation_failed` | Image validator failed | Check [image validation](images.md#validation-limits) |
| `image_cleanup_failed` | Image cleanup was the sole failure | Inspect `image_cleanup_error`; the core continues settlement |

## Tools

| Code | Meaning | What to do |
| --- | --- | --- |
| `provider_error` / `app_server_startup` | App server failed to start | Check [server configuration](app-tools.md#mcp-startup) |
| `provider_error` / `app_server_lost` | App server exited or violated MCP | Check server health. Verify committed actions before retrying |
| `provider_error` / `app_mcp_timeout` | MCP or status response timed out | Check server and provider response |
| `unsupported_setting` / `managed_mcp_conflict`, `mcp_sideload_disabled`, `mcp_server_filtered` | Managed settings block MCP activation | Check administrator-managed policy |
| `invalid_request` / `invalid` | Invalid native tool selection | Use distinct registered tools |
| `unsupported_setting` / `configured` | Native tool selection unavailable for configured runs | Omit `native_tools` |
| `unsupported_setting` / `resume`, `unverified`, `deferred`, `unmapped`, `capability_missing` | Native tool unavailable on resume, on this route or for this provider | Follow `remedy`, or omit `native_tools` |
| `permission_denied` / `capability_mismatch`, `capability_missing`, `unexpected_tool` | Effective native tools differ from the request | Review the CLI's effective tools and permissions before retrying |
| `unsupported_setting` / `tools_not_isolated` | Codex did not confirm the isolation of an image run | Follow `remedy` |
| `image_generation_failed` / `request_failed`, `no_image`, `invalid_image`, `artifact_write` | No image was published | Follow `remedy`. See [image generation](native-tools.md#codex-image-generation) |

## Usage

| Code | Meaning | What to do |
| --- | --- | --- |
| `quota_exceeded` | Provider usage or rate limit | Check account limits and wait for quota to reset |
| `quota_exceeded` / `image_limit` | Codex image limit | Wait until `resets_at`, when it is set |
| `limit_unsupported` | Selected turn limit or usage guard route is unsupported | Check [usage limits](usage.md) and [guard coverage](usage-guard.md) |
| `limit_turns` | Qualified native turn limit reached | Inspect `limits_hit` and the terminal result |
| `usage_headroom` | Verified quota utilization exceeds requested threshold | Wait for headroom or explicitly change the threshold |
| `usage_unavailable` | Requested quota reading missing or unverified | Inspect the [missing reading policy](usage-guard.md#unavailable-readings) |
| `usage_probe_failed` | Quota probe failed or could not settle without a specific diagnosis | Check provider status before retrying |

For run resume, `session_not_found` applies only when resuming. `session_busy` can also end interactive sessions and `user_cli` runs without images or `max_used_percent`. The SDK reserves `consumer_stalled` for itself; the core never sends it.

`auth_check_failed` for a missing Codex home in a new chat or configured run, or without `CODEX_HOME`: check `CODEX_HOME`. Run `codex login` in the same environment.

With `CLAUDE_CONFIG_DIR` or `CODEX_HOME` set, a restricted run ends before the prompt is sent:

- `unsupported_setting`: the folder cannot be used, or the `CODEX_HOME` folder does not exist.
- `auth_check_failed`: the CLI does not report which folder it used.
- `core_error`: the CLI reports another folder.

Configured runs retain store identity and SQLite locality checks. A missing store on resume remains `session_not_found`.

Error messages omit raw provider records, stderr, prompt text and account identity.
