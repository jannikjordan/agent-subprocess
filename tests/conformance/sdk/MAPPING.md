# Replacement mapping for the removed Python tests (P-g)

Legend: B5 = `tests/sdks/python/test_public_contract.py` (test name given); NEW marks a test or case added for this mapping; case = `tests/conformance/cases/<area>/<name>`; unit = Rust unit test in `src/core/crates/core/src`; fault = `src/core/crates/core/tests/faults.rs`. Completed in B7: the five files are deleted and every replacement passes. Wire cases (`run`, `list_providers`) run through the public `Client` in `tests/sdks/python/test_conformance.py` and in the Rust harness; `discover` cases call the core's discovery in process, so only the Rust harness runs them.

This file is the reviewable copy of the table in PR #27, completed in PR #34.

### test_sessions.py (30)

| Test | Replacement |
| --- | --- |
| codex_inline_prompt_and_arguments | case argv/codex_inline_prompt (stdin, cwd, env allowlist, flags, events, result); `_CaseMixin.assert_stream` in `tests/sdks/python/test_conformance.py`, also applied to every public `sdk` case (contiguous sequences from 1, run ID and provider on every event, exactly one finished and it comes last, result identity); B5 `test_run_id_correlates_the_session_events_and_result` (the run ID itself) |
| claude_file_prompt_deltas_and_final_snapshot | case argv/claude_file_prompt |
| read_policy_arguments | cases argv/codex_workspace_read, argv/claude_workspace_read |
| unreadable_help_never_receives_prompt | cases errors/help_failed, errors/help_unreadable, errors/help_too_large |
| unsupported_workspace_platform | case errors/workspace_read_unsupported_platform (non_macos) |
| codex_project_config_refused_without_launch | case errors/codex_project_config_refused |
| claude_unexpected_tool_or_mcp_is_refused | cases errors/claude_unexpected_tool, errors/claude_unexpected_mcp_server |
| claude_missing_or_malformed_init_rejects_success | cases decode/claude_init_missing, _empty, _tools_only, _servers_only, _tools_not_list, _servers_not_list, _tool_not_string |
| claude_unauthorized_tool_after_valid_init_fails | cases errors/claude_unauthorized_tool_stream, errors/claude_unauthorized_tool_message |
| claude_auth_and_quota_failure_before_init | cases errors/claude_result_login_required, errors/claude_result_usage_limit |
| expected_startup_failures_have_terminal_events | cases errors/cli_missing, errors/invalid_model, errors/invalid_deadline; infinite deadline is an SDK check (JSON cannot carry it): B5 `test_invalid_deadlines_fail_before_any_launch` |
| no_discovery_candidate_returns_cli_missing | NEW case discovery/run_with_only_missing_candidate; unit `a_denied_candidate_is_not_reported_as_missing` (`code(None)` is cli_missing) |
| path_with_only_batch_shim_returns_cli_missing | NEW case discovery/run_with_only_batch_shim (windows_only: a PATH holding only `codex.cmd` gives cli_missing through the public `Client`, and the shim never runs); the shim search itself: cases discovery/windows_path_and_installer_codex and _claude |
| auto_discovery_skips_unusable_and_unsupported_launchers | cases discovery/run_falls_back_to_compatible_candidate, discovery/run_falls_back_past_launch_errors |
| discovery_keeps_the_denial_of_a_candidate | cases discovery/run_prefers_denial_over_launch_error, discovery/run_falls_back_past_launch_errors; unit `a_denied_candidate_is_not_reported_as_missing` |
| windows_bootstrap_preserves_the_launch_error | NEW faults `a_native_image_the_os_rejects_fails_as_provider_error` (every platform: an image the OS refuses at the native launch boundary, `CreateProcess` on Windows) and `a_native_launch_without_execute_permission_fails_as_permission_denied` (POSIX); case errors/cli_missing; the Python bootstrap itself is retired with the Python launcher |
| unverified_subscription_never_receives_prompt | cases errors/auth_codex_signed_out, _api_key, _free_plan, _no_openai_auth, _unreadable and errors/auth_claude_signed_out, _api_key, _free_plan, _unreadable (each asserts no prompt and no private text) |
| normalizes_provider_failure_without_disclosing_details | cases errors/codex_stderr_login_required, _usage_limit, _unknown_option |
| invalid_protocol_and_missing_terminal_are_failures | cases decode/codex_malformed_record, lifecycle/record_cap, decode/codex_unknown_event_only, decode/codex_duplicate_terminal |
| stream_and_result_survive_stderr_and_backlog | case lifecycle/stream_truncated_backlog; B5 `test_provider_stderr_flood_neither_blocks_nor_leaks`; sdk case public/core_truncation_merged_with_sdk_overflow |
| stdout_split_at_arbitrary_byte_boundaries | case decode/codex_split_bytes |
| explicit_cancel_and_context_cleanup | cases lifecycle/cancel_after_started, lifecycle/leave_scope_cancels; B5 `test_repeated_cancel_returns_the_identical_result`, `test_cancel_after_the_result_returns_the_result`; sequence, terminal count and result identity of every case: `_CaseMixin.assert_stream`; fault `stdin_eof_stops_the_provider_tree_and_finishes_cancelled` |
| process_tree_is_cleaned_up_when_leader_exits | case lifecycle/leader_exit_stops_descendants (released_locks); fault `a_descendant_holding_stdout_after_the_leader_exits_is_gone_at_finished` |
| timeout_terminates_active_process | case lifecycle/deadline_stops_process |
| timeout_after_early_pipe_close_does_not_cancel_process_exit | case lifecycle/deadline_after_early_pipe_close; the empty exception-handler log: NEW B5 `SessionBehaviorTest.test_deadline_after_early_pipe_close_leaves_the_loop_handler_silent` |
| windows_job_assignment_failure_stops_bootstrap | faults `a_rejected_job_assignment_fails_closed_before_any_launch`, `a_job_creation_failure_fails_closed_before_any_launch` |
| cancel_while_spawn_is_returning | B5 `test_cancellation_during_startup_settles_cancelled`; faults `cancel_interrupts_a_start_up_held_at_the_exec_gate`, `a_spawn_held_past_cancel_is_still_reaped_before_finished` |
| cumulative_answer_size_is_bounded | case lifecycle/answer_cap |
| answer_limit_survives_immediate_exit | cases lifecycle/answer_cap_at_exit, lifecycle/answer_cap_at_exit_with_member |
| prompt_file_size_and_encoding | B5 `test_accepts_exactly_one_mebibyte_and_rejects_more` (now also asserts the `1 MiB` diagnostic of the old assertion), `test_rejects_anything_but_a_utf8_regular_file` (also asserts `UnicodeError` for malformed UTF-8, as the old test did), `test_loads_utf8_text_from_a_path_or_string` |

One stream consumer: B5 `test_a_second_event_iterator_raises`. Waiter independence: B5 `test_cancelling_one_waiter_leaves_the_session_and_other_waiters`.

### test_inventory.py (5)

| Test | Replacement |
| --- | --- |
| typed_signed_in_inventory_excludes_identity_and_skips_default_usage | case inventory/signed_in_without_usage (no usage probe, no identity); instance type: NEW B5 `InventoryTypeTest.test_list_providers_returns_provider_info_for_both_providers_in_order` (plus the `test_public_api` snapshot) |
| opt_in_usage_normalizes_zero_percent_and_utc_resets | case inventory/usage_opt_in |
| usage_errors_leave_subscription_verified | cases inventory/usage_errors_keep_subscription, inventory/usage_without_effort_option |
| inventory_reports_incompatible_and_missing_cli_without_probing_auth | case inventory/incompatible_and_missing |
| usage_requires_subscription | case inventory/usage_requires_subscription (also the Codex probe sees stdin close); cases inventory/unreadable_status |

### test_discovery.py (10), test_compat.py (3)

| Test | Replacement |
| --- | --- |
| path_first_followed_by_user_install_and_homebrew | case discovery/path_then_user_install_then_homebrew |
| linux_homebrew_and_system_bins | case discovery/linux_homebrew_then_system_bins |
| codex_desktop_cli_entrypoints_in_both_applications_directories | case discovery/macos_desktop_bundles |
| windows_path_and_standard_installers | cases discovery/windows_path_and_installer_codex, _claude |
| winget_machine_link_and_user_package | cases discovery/winget_machine_link_claude, discovery/winget_user_package_codex |
| windows_npm_global_native_payloads | cases discovery/windows_npm_payload_codex, _claude |
| windows_npm_nested_arm64_payload_in_custom_path | cases discovery/windows_npm_nested_arm64, discovery/windows_npm_nested_other_machine |
| posix_npm_payloads | cases discovery/posix_npm_payload_codex, _claude |
| relative_path_entries_do_not_create_candidates | cases discovery/relative_path_entries_linux, _windows |
| symlinks_are_resolved_and_broken_links_skipped | case discovery/symlinks_resolved |
| compat: only_declaration_columns_of_the_options_block_count | unit `install::compat::tests::only_declaration_columns_of_the_options_block_count`; cases errors/missing_option_*, errors/help_unreadable |
| compat: requirements_are_the_literal_launched_options | cases errors/missing_option_codex_workspace_read, errors/missing_option_claude_workspace_read, errors/missing_option_claude_description_only; argv cases show the launched flags |
| compat: only_a_cancellation_fails_the_probe | unit `install::compat::tests::a_failed_metadata_probe_is_only_reported_when_stopped`; cases inventory/version_hangs, inventory/version_cannot_launch |

### test_process.py (22)

| Test | Replacement |
| --- | --- |
| exited_group_is_not_signalled_and_leader_stays_pinned | cases lifecycle/answer_cap_at_exit (macOS zombie group), lifecycle/exit_status_low_byte; unit `unix::tests::an_exited_leader_hidden_from_the_scan_confirms_an_empty_group`; fault `cleanup_waits_for_a_zombie_leader_with_a_live_thread` |
| remaining_member_is_stopped | cases lifecycle/leader_exit_stops_descendants, lifecycle/answer_cap_at_exit_with_member; faults `a_descendant_that_left_the_group_is_killed_before_finished`, `cleanup_finds_a_member_whose_parent_exited_after_forking_it` |
| refused_signals_neither_raise_nor_end_cleanup | faults `finished_waits_for_a_confirmed_cleanup_past_failed_stops_and_queries`, `the_tree_keeps_running_while_its_stop_fails` |
| unknown_members_never_confirm_gone | units `unix::tests::a_scan_decides_unreadable_processes_by_their_group`, `an_unreadable_member_counts_as_exited_only_by_waitid`; fault `a_non_dumpable_helper_adopted_by_the_core_completes_cleanup` |
| release_kills_and_reaps_a_running_leader | cases lifecycle/cancel_after_started, lifecycle/deadline_kills_grandchild; fault `stdin_eof_stops_the_provider_tree_and_finishes_cancelled` |
| exit_status_keeps_its_low_byte (test_process.py:139, 300 to 44) | case lifecycle/exit_status_low_byte (zero after masking 256) and NEW unit `system::process::tests::posix_exit_status_keeps_its_low_byte` (the fake CLI's `exit` step with 300 through the runner reports 44) |
| StatTest x3 (parenthesis names, zombie with live thread, garbled lines) | units `unix::tests::stat_fields_follow_the_last_parenthesis_of_any_name` (also short and garbled lines), `a_zombie_with_a_live_thread_has_not_exited` |
| VisibilityTest: this_host_can_see_its_own_group | NEW unit `unix::tests::this_host_can_see_its_own_group` (`processes_visible()` is true on the test host; every process test also passes through it in `spawn`) |
| VisibilityTest: a_proc_of_another_namespace_is_not_visible, nstgid_must_name_only_the_own_pid | unit `unix::tests::a_status_from_another_pid_namespace_is_rejected` |
| LinuxMembersTest: unreadable_stat_falls_back_to_getpgid | unit `a_scan_decides_unreadable_processes_by_their_group` |
| LaunchErrorTest: missing_executable_is_not_found | case errors/cli_missing |
| LinuxMembersTest: test_unparsable_stat_makes_the_scan_unknown, test_refused_getpgid_makes_the_scan_unknown | NEW units `unix::tests::an_unparsable_stat_makes_the_scan_fail`, `a_refused_group_lookup_makes_the_scan_fail` (through `members_in` with a fixture directory and an injected group lookup) |
| LaunchErrorTest: any_exit_code_belongs_to_the_provider (Windows, test_process.py:255, 0x5AF00002) | NEW unit `system::process::tests::windows_exit_code_keeps_all_32_bits` (exact value through the runner) and NEW case errors/windows_exit_code_beyond_a_byte (windows_only): status 0x5AF00100 has a zero low byte, so a status cut to 8 bits would look like success; it must be a provider error. The unit test is the exact check, the case the wire-level one |

Retired mechanisms (the Python mechanism disappears; nothing to port):
- reaped_leader_is_never_signalled_or_waited, leader_taken_by_another_reaper_is_never_signalled, failed_pipe_setup_closes_every_pipe, LaunchStatusTest (Windows bootstrap pipe): retired, approved by Orchestrator: behavior covered by fault `a_core_that_dies_before_the_exec_gate_opens_never_runs_the_cli` and `a_rejected_job_assignment_fails_closed_before_any_launch` for the nearest Rust behavior (the Python thread reaper and asyncio pipe wiring have no Rust counterpart).

Retired with the Python implementation:
- test_invisible_process_table_refuses_to_start (`spawn` refusing to start when the process table is invisible): retired with the Python implementation; Rust coverage tracked in #28. `processes_visible` is a process-wide `OnceLock`, so no unit test can flip it without a seam.

Verified in B7 (macOS arm64, cargo): `cargo test --locked` runs the unit tests named above, and `discovery/run_with_only_missing_candidate` passes through `Client` on the debug core. `errors/windows_exit_code_beyond_a_byte` is `windows_only`; it runs in the Windows tests workflow.
