# Error codes and reasons

Map core error codes and reason values into SDK errors.

## Error codes

| Code | Meaning |
| --- | --- |
| `cli_missing` | No usable provider CLI was found or the override does not exist. |
| `invalid_request` | A request value is invalid: deadline, working directory, prompt, model, effort or session. |
| `unsupported_setting` | CLI without a required option, permission profile, host or setting rejected by the CLI. |
| `permission_denied` | The host denied access, the workspace has project Codex configuration, or the provider exposed or used a tool outside the profile. |
| `auth_required` | The CLI is not signed in. |
| `subscription_required` | The account is not a supported subscription (including ineligible free accounts or API keys). |
| `auth_check_failed` | Unreadable account status, missing Codex home (check `CODEX_HOME`, run `codex login`), or inconsistent guard evidence. |
| `quota_exceeded` | The provider reported a usage or rate limit. |
| `image_generation_failed` | An image run published no image. |
| `provider_error` | The provider reported a failure, or the host could not run or contain the CLI. |
| `protocol_error` | The provider CLI broke its output contract, including record and answer caps. |
| `output_invalid` | Opt-in (`output_schema`). The output was missing or invalid, or the run exhausted structured output retries or the local validation step budget. |
| `timeout` | The deadline ended the run. Status `timed_out`. |
| `cancelled` | Caller cancelled (status `cancelled`), or core ended a turn whose events were not read (`event_backlog_full`). |
| `session_not_found` | Opt-in (`resume_session_id`). The session store is missing, or the CLI found no session with the requested ID. |
| `session_busy` | Opt-in (`resume_session_id`, `interactive`, `user_cli` control route). Another library operation holds the session's writer claim, or a native Codex client holds the thread's writer lock. |
| `turn_active` | Opt-in (`interactive`). A turn is running: `send` and `set_mode` wait for its end. |
| `session_closing` | Opt-in (`interactive`). The session is draining and takes no more commands. |
| `unsupported_operation` | Opt-in (`interactive`). The provider has no official path for the command, such as a title change. |
| `core_error` | Missing core, failed handshake, broken protocol, missed watchdog or claim setup failure. New in protocol 1. Python reports it from 0.4; 0.3 never does. |
| `command_limit` | Session reached its command limit |
| `auth_device_disabled` | Codex device authorization disabled |
| `auth_terminal_required` | GUI sign-in cannot complete on this host |
| `auth_cleanup_unsafe` | Claude GUI or code sign-in cleanup could not be confirmed |
| `cli_too_old` | CLI below the required minimum |
| `auth_code_rejected` | Claude Code did not accept the sign-in code |
| `auth_busy` | Another operation is changing provider credentials |
| `auth_superseded` | Codex account changed before sign-in completed |
| `auth_port_conflict` | Codex browser callback port is in use |
| `auth_flow_failed` | Authentication could not be verified |
| `unqualified_platform` | Authentication route lacks platform qualification |
| `installer_unavailable` | Installation route unavailable |
| `installer_download_failed` | Installer download failed |
| `installer_execution_failed` | Installer did not complete successfully |
| `installer_verification_failed` | Installed CLI could not be verified |
| `installer_busy` | Another install or update holds the account installation claim |
| `installer_no_change` | Installer left the qualified destination unchanged |
| `installer_selection_mismatch` | Installed executable differs from the selected destination |
| `update_check_failed` | The available CLI version could not be read |
| `unknown_model_family` | No eligible model in the requested family |
| `model_family_unverifiable` | Family ordering cannot be verified |
| `model_catalog_unavailable` | Native catalog unavailable |
| `model_effort_unsupported` | Requested effort is unsupported by the resolved model |
| `model_selection_mismatch` | Effective model differs from the verified selection |
| `unsupported_input` | Image route, model or acceptance unsupported |
| `image_validation_failed` | Image validator failed |
| `image_cleanup_failed` | Image cleanup was the sole failure |
| `limit_unsupported` | Selected turn limit or usage guard route is unsupported |
| `limit_turns` | Qualified native turn limit reached |
| `usage_headroom` | Verified quota utilization exceeds requested threshold |
| `usage_unavailable` | Requested quota reading missing or unverified |
| `usage_probe_failed` | Quota probe failed or could not settle without a specific diagnosis |

An interactive session error may carry a `reason` that refines its code. Configured Codex runs also carry `workspace_untrusted` when native workspace trust is required.

| Code | Reason | Meaning |
| --- | --- | --- |
| `unsupported_setting` | `workspace_untrusted`, `session_retention_mismatch`, `effort_mismatch` | Trust, retention or effort refusal. |
| `unsupported_setting` | `model_catalog_unavailable`, `unknown_model_family`, `model_family_unverifiable`, `model_effort_unsupported`, `model_selection_mismatch` | Codex short name refusal. |
| `permission_denied` | `unrestricted_ack_required` | Available `full_access` request omitted acknowledgement or supplied `false`. |
| `cancelled` | `event_backlog_full` | Core ended a turn because SDK did not read events. |
| `invalid_request` | `request_not_pending`, `wrong_kind`, `field_not_allowed`, `decision_not_offered` | Rejected `approval_reply`. |
| `unsupported_setting` | `configured`, `resume`, `unverified`, `deferred`, `unmapped`, `capability_missing` | Native tool refusal. |
| `permission_denied` | `capability_mismatch`, `capability_missing`, `unexpected_tool` | Native tool runtime refusal. |
| `invalid_request` | `invalid` | Native tool refusal. |
| `unsupported_setting` | `tools_not_isolated` | Image generation isolation not confirmed. |
| `image_generation_failed` | `request_failed`, `no_image`, `invalid_image`, `artifact_write` | Image generation. |
| `quota_exceeded` | `image_limit` | Image limit, with `tool` and optional `resets_at`. |
| `provider_error` | `app_server_startup`, `app_server_lost`, `app_mcp_timeout` | App tools error. |
| `provider_error` | `answer_unassigned` | The answer of a turn could not be told from a turn the CLI started by itself. |
| `unsupported_setting` | `managed_mcp_conflict`, `mcp_sideload_disabled`, `mcp_server_filtered` | Managed MCP restriction. |

`consumer_stalled` is a code reserved for SDKs, which report it when their control reserve fills or the consumer stalls under negotiated event credit. The core never sends it.

## Workspace trust reasons

| Code | Reason |
| --- | --- |
| `invalid_request` | `workspace_trust_invalid`, `workspace_trust_path`, `workspace_trust_preview`, `workspace_trust_window`, `workspace_trust_consent` |
| `unsupported_setting` | `workspace_trust_unqualified`, `workspace_trust_managed`, `workspace_trust_profile_busy`, `workspace_trust_lock_busy`, `workspace_trust_scope`, `workspace_trust_denied` |
| `provider_error` | `workspace_trust_drift`, `workspace_trust_verification_failed`, `workspace_trust_config` |
| `cancelled` | `workspace_trust_cancelled` |
| `timeout` | `workspace_trust_timeout` |
| `cli_missing` | `workspace_trust_executable` |
| `core_error` | `workspace_trust_teardown` |

## Inventory reasons

`operation_facts_v1.auth.reason` is nullable and can be `cli_missing`, `cli_too_old`, `auth_check_failed` or `unsupported_setting`.

`operation_facts_v1.gui_sign_in.reason` also allows `unqualified_platform`, `desktop_unavailable` and `unsupported_provider`.

## Installer and image cleanup reasons

- `installer_unavailable`: `custom_executable`, `unqualified_platform`, `elevated_context`, `missing_prerequisite`, `unsafe_home`, `prerequisite_check_failed`, `package_managed_installation`, `local_only`.
- `image_cleanup_error` carries `image_cleanup_failed` with `process_unsettled` or `private_residue`.

Error messages are short summaries. They never contain raw provider
records, stderr, prompt text or account identity.
