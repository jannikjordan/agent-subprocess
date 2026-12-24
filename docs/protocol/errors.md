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
| `subscription_required` | The account is not a supported subscription. |
| `auth_check_failed` | The CLI returned an unreadable account status, or the Codex home is missing (check `CODEX_HOME` and run `codex login`). |
| `quota_exceeded` | The provider reported a usage or rate limit. |
| `provider_error` | The provider reported a failure, or the host could not run or contain the CLI. |
| `protocol_error` | The provider CLI broke its output contract, including record and answer caps. |
| `output_invalid` | Opt-in (`output_schema`). The output was missing or invalid, or the run exhausted structured output retries or the local validation step budget. |
| `timeout` | The deadline ended the run. Status `timed_out`. |
| `cancelled` | The caller cancelled. Status `cancelled`. |
| `session_not_found` | Opt-in (`resume_session_id`). The session store is missing, or the CLI found no session with the requested ID. |
| `session_busy` | Opt-in (`resume_session_id` or `interactive`). |
| `session_busy` | Another library operation holds the session's writer claim, or a native Codex client holds the thread's writer lock. |
| `turn_active` | Opt-in (`interactive`). A turn is running: `send` and `set_mode` wait for its end. |
| `session_closing` | Opt-in (`interactive`). The session is draining and takes no more commands. |
| `unsupported_operation` | Opt-in (`interactive`). The provider has no official path for the command, such as a title change. |
| `core_error` | Missing core, failed handshake, broken protocol or missed watchdog. |
| `core_error` | New in protocol 1. Python reports it from 0.4; 0.3 never does. |

An interactive session error may carry a `reason` that refines its code. Configured Codex runs also carry `workspace_untrusted` when native workspace trust is required.

| Code | Reason | Meaning |
| --- | --- | --- |
| `unsupported_setting` | `workspace_untrusted`, `session_retention_mismatch`, `effort_mismatch` | Trust, retention or effort refusal. |
| `permission_denied` | `unrestricted_ack_required` | Available `full_access` request omitted acknowledgement or supplied `false`. |
| `cancelled` | `event_backlog_full` | Core ended a turn because SDK did not read events. |
| `invalid_request` | `request_not_pending`, `wrong_kind`, `field_not_allowed`, `decision_not_offered` | Rejected `approval_reply`. |
| `unsupported_setting` | `configured` | Native tool refusal. |
| `invalid_request` | `invalid` | Native tool refusal. |
| `provider_error` | `app_server_startup`, `app_server_lost`, `app_mcp_timeout` | App tools error. |
| `unsupported_setting` | `managed_mcp_conflict`, `mcp_sideload_disabled`, `mcp_server_filtered` | Managed MCP restriction. |
| `consumer_stalled` | SDK only | Control reserve fills; core never sends this code. |

Error messages are short summaries. They never contain raw provider
records, stderr, prompt text or account identity.
