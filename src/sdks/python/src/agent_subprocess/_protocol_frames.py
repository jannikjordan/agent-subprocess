"""Generated from the protocol schemas. Do not edit.

Regenerate with `python scripts/checks/gen_protocol_tables.py write`.
"""

import re

from ._fields import (
    ExactPayload,
    Field,
    PlainPayload,
    _ClosedMembers,
    _EveryMember,
    _FORBIDDEN,
    _anything,
    _approval_id,
    _array,
    _content,
    _display_path,
    _equals,
    _excluding,
    _executable_path,
    _is_bool,
    _is_list,
    _is_nonempty_str,
    _is_object,
    _is_optional_object,
    _is_optional_str,
    _is_percent,
    _is_protocol_token,
    _is_str,
    _is_true,
    _matches,
    _network_host,
    _one_of,
    _optional,
    _prompt_text,
    _text,
    _text_map,
    _uint,
    _whole,
)

HELLO = {
    'protocol': Field(_is_protocol_token),
    'core_version': Field(_matches(re.compile('[0-9]+\\.[0-9]+\\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?'))),
    'features': Field(_array(_matches(re.compile('[a-z][a-z0-9_]*')), unique=True), required=False, inner=(None,)),
}
EVENT = {
    'run_id': Field(
        _matches(
            re.compile(
                '[A-Za-z0-9._:-]{1,128}',
            ),
        ),
    ),
    'provider': Field(_one_of('codex', 'claude')),
    'sequence': Field(_whole(1)),
    'kind': Field(
        _one_of(
            'started',
            'activity',
            'answer_delta',
            'answer_snapshot',
            'report',
            'usage',
            'tool_inventory',
            'app_tool',
        ),
    ),
    'text': Field(_is_optional_str, required=False),
    'activity': Field(_is_optional_str, required=False),
    'tool_inventory': Field(
        _is_object,
        required=False,
        inner=_ClosedMembers({
            'native_tools': Field(
                _optional(_array(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+'), most=1024)),
                inner=(None,),
            ),
            'mcp_servers': Field(
                _array(most=128),
                inner=(
                    _ClosedMembers({
                        'name': Field(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+')),
                        'status': Field(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+')),
                        'source': Field(_optional(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+'))),
                        'tools': Field(
                            _optional(_array(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+'), most=1024)),
                            inner=(None,),
                        ),
                    }),
                ),
            ),
        }),
    ),
    'app_tool': Field(
        _is_object,
        required=False,
        inner=_ClosedMembers({
            'name': Field(
                _matches(
                    re.compile(
                        '[a-z][a-z0-9_]{0,63}',
                    ),
                ),
            ),
            'server': Field(
                _excluding(
                    _text(1, 32, pattern='[a-z0-9]+(?:[-_][a-z0-9]+)*'),
                    ('workspace', 'claude-in-chrome', 'computer-use', 'widgets'),
                ),
                required=False,
            ),
            'call_id': Field(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+')),
            'phase': Field(_one_of('call', 'result', 'denied')),
            'is_error': Field(_is_bool, required=False),
        }),
    ),
    'usage_summary': Field(
        _is_object,
        required=False,
        inner=_ClosedMembers({
            'input_tokens': Field(_optional(_whole(0)), required=False),
            'cached_input_tokens': Field(_optional(_whole(0)), required=False),
            'cache_write_input_tokens': Field(_optional(_whole(0)), required=False),
            'output_tokens': Field(_optional(_whole(0)), required=False),
            'reasoning_tokens': Field(_optional(_whole(0)), required=False),
            'turns': Field(_optional(_whole(0)), required=False),
            'tool_calls': Field(_optional(_whole(0)), required=False),
        }),
    ),
    'report': Field(_is_object, required=False, inner=ExactPayload(16384)),
}
RUN_FINISHED = {
    'result': Field(
        _is_object,
        inner={
            'auth_source': Field(_one_of('subscription', 'api_key'), required=False, unique=True),
            'usage_readings': Field(
                _array(least=1, most=2),
                required=False,
                inner=(
                    _ClosedMembers({
                        'kind': Field(_one_of('session', 'weekly'), unique=True),
                        'used_percent': Field(_is_percent, unique=True),
                        'resets_at': Field(_is_optional_str, unique=True),
                        'window_minutes': Field(_whole(1), unique=True),
                    }),
                ),
                unique=True,
            ),
            'image_cleanup_error': Field(
                _is_object,
                required=False,
                inner=_ClosedMembers({
                    'code': Field(_one_of('image_cleanup_failed'), unique=True),
                    'reason': Field(_one_of('process_unsettled', 'private_residue'), unique=True),
                }),
                unique=True,
            ),
            'tool_inventory': Field(
                _is_object,
                required=False,
                inner=_ClosedMembers({
                    'native_tools': Field(
                        _optional(_array(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+'), most=1024)),
                        inner=(None,),
                    ),
                    'mcp_servers': Field(
                        _array(most=128),
                        inner=(
                            _ClosedMembers({
                                'name': Field(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+')),
                                'status': Field(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+')),
                                'source': Field(
                                    _optional(_text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+')),
                                ),
                                'tools': Field(
                                    _optional(
                                        _array(
                                            _text(1, 256, pattern='[^\\u0000-\\u001f\\u007f-\\u009f]+'),
                                            most=1024,
                                        ),
                                    ),
                                    inner=(None,),
                                ),
                            }),
                        ),
                    ),
                }),
            ),
            'run_id': Field(
                _matches(
                    re.compile(
                        '[A-Za-z0-9._:-]{1,128}',
                    ),
                ),
            ),
            'provider': Field(_one_of('codex', 'claude')),
            'status': Field(_one_of('succeeded', 'failed', 'timed_out', 'cancelled')),
            'text': Field(_is_optional_str),
            'error': Field(
                _is_optional_object,
                inner={
                    'code': Field(
                        _one_of(
                            'cli_missing',
                            'invalid_request',
                            'unsupported_setting',
                            'permission_denied',
                            'auth_required',
                            'subscription_required',
                            'auth_check_failed',
                            'quota_exceeded',
                            'provider_error',
                            'protocol_error',
                            'timeout',
                            'cancelled',
                            'core_error',
                            'session_not_found',
                            'session_busy',
                            'output_invalid',
                            'limit_turns',
                            'usage_headroom',
                            'usage_unavailable',
                            'usage_probe_failed',
                            'unsupported_input',
                            'image_validation_failed',
                            'image_cleanup_failed',
                            'image_generation_failed',
                            'limit_unsupported',
                            'model_catalog_unavailable',
                            'unknown_model_family',
                            'model_family_unverifiable',
                            'model_effort_unsupported',
                            'model_selection_mismatch',
                        ),
                    ),
                    'tool': Field(
                        _matches(
                            re.compile(
                                '[A-Za-z][A-Za-z0-9_]{0,63}',
                            ),
                        ),
                        required=False,
                    ),
                    'reason': Field(_is_nonempty_str, required=False),
                    'remedy': Field(_is_nonempty_str, required=False),
                    'resets_at': Field(_is_nonempty_str, required=False),
                    'message': Field(_is_nonempty_str),
                },
            ),
            'native_session_id': Field(_is_optional_str, required=False),
            'resolved_model': Field(_is_str, required=False),
            'actual_model': Field(_is_optional_str, required=False),
            'usage': Field(_is_optional_object, required=False, inner=_EveryMember(Field(_whole(0)))),
            'limits_hit': Field(_equals(['max_turns']), required=False, inner=(None,), unique=True),
            'partial_text': Field(_text(0, 4194304), required=False, unique=True),
            'usage_summary': Field(
                _is_object,
                required=False,
                inner=_ClosedMembers({
                    'input_tokens': Field(_optional(_whole(0)), required=False),
                    'cached_input_tokens': Field(_optional(_whole(0)), required=False),
                    'cache_write_input_tokens': Field(_optional(_whole(0)), required=False),
                    'output_tokens': Field(_optional(_whole(0)), required=False),
                    'reasoning_tokens': Field(_optional(_whole(0)), required=False),
                    'turns': Field(_optional(_whole(0)), required=False),
                    'tool_calls': Field(_optional(_whole(0)), required=False),
                }),
            ),
            'artifacts': Field(
                _array(least=1),
                required=False,
                inner=(
                    {
                        'path': Field(_is_nonempty_str),
                        'media_type': Field(_matches(re.compile('image/[a-zA-Z0-9.+-]+'))),
                        'byte_count': Field(_whole(1)),
                    },
                ),
            ),
            'structured_output': Field(_is_object, required=False, inner=ExactPayload(1048576)),
        },
    ),
    'truncated': Field(_is_bool, required=False),
    'auth': _FORBIDDEN,
    'providers': _FORBIDDEN,
    'session': _FORBIDDEN,
    'workspace_trust': _FORBIDDEN,
    'install_cli': _FORBIDDEN,
    'cli_update': _FORBIDDEN,
}
INVENTORY_FINISHED = {
    'providers': Field(
        _is_list,
        inner=(
            {
                'auth_source': Field(_one_of('subscription', 'api_key'), required=False, unique=True),
                'models': Field(
                    _array(most=512),
                    required=False,
                    inner=(
                        _ClosedMembers({
                            'id': Field(_is_nonempty_str),
                            'model': Field(_is_nonempty_str),
                            'display_name': Field(_is_nonempty_str),
                            'effort_levels': Field(_array(_is_nonempty_str), inner=(None,)),
                            'context_window': Field(_optional(_whole(1))),
                            'aliases': Field(_array(_is_nonempty_str), inner=(None,)),
                        }),
                    ),
                ),
                'model_catalog_error': Field(
                    _is_object,
                    required=False,
                    inner={
                        'code': Field(
                            _one_of(
                                'cli_missing',
                                'invalid_request',
                                'unsupported_setting',
                                'permission_denied',
                                'auth_required',
                                'subscription_required',
                                'auth_check_failed',
                                'quota_exceeded',
                                'provider_error',
                                'protocol_error',
                                'timeout',
                                'cancelled',
                                'core_error',
                                'session_not_found',
                                'session_busy',
                                'output_invalid',
                                'limit_turns',
                                'usage_headroom',
                                'usage_unavailable',
                                'usage_probe_failed',
                                'unsupported_input',
                                'image_validation_failed',
                                'image_cleanup_failed',
                                'image_generation_failed',
                                'limit_unsupported',
                                'model_catalog_unavailable',
                                'unknown_model_family',
                                'model_family_unverifiable',
                                'model_effort_unsupported',
                                'model_selection_mismatch',
                            ),
                        ),
                        'tool': Field(
                            _matches(
                                re.compile(
                                    '[A-Za-z][A-Za-z0-9_]{0,63}',
                                ),
                            ),
                            required=False,
                        ),
                        'reason': Field(_is_nonempty_str, required=False),
                        'remedy': Field(_is_nonempty_str, required=False),
                        'resets_at': Field(_is_nonempty_str, required=False),
                        'message': Field(_is_nonempty_str),
                    },
                ),
                'provider': Field(_one_of('codex', 'claude')),
                'executable': Field(_is_optional_str),
                'version': Field(_is_optional_str),
                'compatible': Field(_is_bool),
                'auth_status': Field(_one_of('signed_in', 'signed_out', 'subscription_required', 'unknown')),
                'plan': Field(_is_optional_str),
                'limits': Field(
                    _is_list,
                    inner=(
                        {
                            'kind': Field(_one_of('session', 'weekly')),
                            'used_percent': Field(_is_percent),
                            'resets_at': Field(_is_optional_str),
                            'window_minutes': Field(_whole(1)),
                        },
                    ),
                ),
                'usage_status': Field(_one_of('not_requested', 'available', 'unavailable')),
                'error': Field(
                    _is_optional_object,
                    inner={
                        'code': Field(
                            _one_of(
                                'cli_missing',
                                'invalid_request',
                                'unsupported_setting',
                                'permission_denied',
                                'auth_required',
                                'subscription_required',
                                'auth_check_failed',
                                'quota_exceeded',
                                'provider_error',
                                'protocol_error',
                                'timeout',
                                'cancelled',
                                'core_error',
                            ),
                        ),
                        'tool': _FORBIDDEN,
                        'reason': _FORBIDDEN,
                        'remedy': _FORBIDDEN,
                        'resets_at': _FORBIDDEN,
                        'message': Field(_is_nonempty_str),
                    },
                ),
                'features': Field(
                    _array(_matches(re.compile('[a-z][a-z0-9_]*')), unique=True),
                    required=False,
                    inner=(None,),
                ),
                'feature_checks': Field(_is_object, required=False, inner=ExactPayload(33554432)),
                'operation_facts_v1': Field(_is_object, required=False, inner=ExactPayload(33554432)),
                'status_answers': Field(_is_object, required=False, inner=PlainPayload(33554432)),
            },
        ),
    ),
    'auth': _FORBIDDEN,
    'result': _FORBIDDEN,
    'session': _FORBIDDEN,
    'workspace_trust': _FORBIDDEN,
    'install_cli': _FORBIDDEN,
    'cli_update': _FORBIDDEN,
}
SESSION_FINISHED = {
    'session': Field(
        _is_object,
        inner={
            'session_ref': Field(
                _matches(
                    re.compile(
                        '[A-Za-z0-9._:-]{1,128}',
                    ),
                ),
            ),
            'provider': Field(_one_of('codex', 'claude')),
            'status': Field(_one_of('closed', 'failed', 'timed_out', 'cancelled')),
            'error': Field(
                _is_optional_object,
                inner={
                    'code': Field(
                        _one_of(
                            'cli_missing',
                            'invalid_request',
                            'unsupported_setting',
                            'permission_denied',
                            'auth_required',
                            'subscription_required',
                            'auth_check_failed',
                            'quota_exceeded',
                            'provider_error',
                            'protocol_error',
                            'timeout',
                            'cancelled',
                            'core_error',
                            'session_not_found',
                            'session_busy',
                            'turn_active',
                            'session_closing',
                            'unsupported_operation',
                            'command_limit',
                        ),
                    ),
                    'message': Field(_is_nonempty_str),
                    'tool': Field(_is_nonempty_str, required=False),
                    'remedy': Field(_is_nonempty_str, required=False),
                    'reason': Field(
                        _one_of(
                            'workspace_untrusted',
                            'session_retention_mismatch',
                            'effort_mismatch',
                            'request_not_pending',
                            'wrong_kind',
                            'decision_not_offered',
                            'field_not_allowed',
                            'event_backlog_full',
                            'app_server_startup',
                            'app_server_lost',
                            'app_mcp_timeout',
                            'managed_mcp_conflict',
                            'mcp_sideload_disabled',
                            'mcp_server_filtered',
                            'unrestricted_ack_required',
                            'configured',
                            'invalid',
                        ),
                        required=False,
                    ),
                },
            ),
            'native_session_id': Field(_is_optional_str),
            'auth_source': Field(_one_of('subscription', 'api_key'), required=False, unique=True),
        },
    ),
    'auth': _FORBIDDEN,
    'result': _FORBIDDEN,
    'providers': _FORBIDDEN,
    'workspace_trust': _FORBIDDEN,
    'install_cli': _FORBIDDEN,
    'cli_update': _FORBIDDEN,
}
TRUST_FINISHED = {
    'workspace_trust': Field(
        _is_object,
        inner={
            'operation_id': Field(_is_str, unique=True),
            'provider': Field(_one_of('codex', 'claude'), unique=True),
            'outcome': Field(_one_of('success', 'error'), unique=True),
            'mutation_state': Field(
                _one_of('not_started', 'verified_unchanged', 'verified_changed', 'unknown'),
                unique=True,
            ),
            'helper_state': Field(_one_of('stopped', 'unconfirmed'), unique=True),
            'report': Field(
                _is_object,
                required=False,
                inner={
                    'workspace': Field(_display_path, unique=True),
                    'profile': Field(_display_path, unique=True),
                    'disposition': Field(_one_of('inspected', 'previewed', 'changed', 'no_change'), unique=True),
                    'prior': Field(
                        _is_object,
                        inner={
                            'stored': Field(_one_of('absent', 'trusted', 'denied'), unique=True),
                            'effective': Field(_one_of('undecided', 'trusted', 'denied'), unique=True),
                            'inherited_from': Field(_optional(_display_path), required=False, unique=True),
                        },
                        unique=True,
                    ),
                    'current': Field(
                        _is_object,
                        inner={
                            'stored': Field(_one_of('absent', 'trusted', 'denied'), unique=True),
                            'effective': Field(_one_of('undecided', 'trusted', 'denied'), unique=True),
                            'inherited_from': Field(_optional(_display_path), required=False, unique=True),
                        },
                        unique=True,
                    ),
                    'preview_token': Field(
                        _matches(
                            re.compile(
                                'v1:[a-f0-9]{64}',
                            ),
                        ),
                        required=False,
                        unique=True,
                    ),
                    'splits_hard_links': Field(_is_true, required=False, unique=True),
                    'preview_note': Field(_text(1, 256), required=False, unique=True),
                    'future_linked_checkouts': Field(
                        _optional(_one_of('may_inherit', 'does_not_inherit')),
                        required=False,
                        unique=True,
                    ),
                },
                unique=True,
            ),
            'error': Field(
                _is_object,
                required=False,
                inner={
                    'code': Field(
                        _one_of(
                            'invalid_request',
                            'unsupported_setting',
                            'cli_missing',
                            'provider_error',
                            'protocol_error',
                            'timeout',
                            'cancelled',
                            'core_error',
                        ),
                        unique=True,
                    ),
                    'reason': Field(
                        _one_of(
                            'workspace_trust_invalid',
                            'workspace_trust_path',
                            'workspace_trust_unqualified',
                            'workspace_trust_managed',
                            'workspace_trust_drift',
                            'workspace_trust_verification_failed',
                            'workspace_trust_preview',
                            'workspace_trust_cancelled',
                            'workspace_trust_timeout',
                            'workspace_trust_window',
                            'workspace_trust_consent',
                            'workspace_trust_executable',
                            'workspace_trust_profile_busy',
                            'workspace_trust_teardown',
                            'workspace_trust_lock_busy',
                            'workspace_trust_scope',
                            'workspace_trust_config',
                            'workspace_trust_denied',
                        ),
                        unique=True,
                    ),
                    'message': Field(_text(1, 256), unique=True),
                    'effective_root': Field(_display_path, required=False, unique=True),
                },
                unique=True,
            ),
        },
        unique=True,
    ),
    'auth': _FORBIDDEN,
    'result': _FORBIDDEN,
    'providers': _FORBIDDEN,
    'session': _FORBIDDEN,
    'install_cli': _FORBIDDEN,
    'cli_update': _FORBIDDEN,
}
INSTALL_FINISHED = {
    'install_cli': Field(
        _is_object,
        inner={
            'operation_id': Field(_text(1, 256), unique=True),
            'provider': Field(_one_of('codex', 'claude'), unique=True),
            'outcome': Field(_one_of('installed', 'error'), unique=True),
            'destination': Field(
                _is_object,
                required=False,
                inner={
                    'executable': Field(_executable_path, unique=True),
                    'version': Field(_text(1, 256), unique=True),
                },
                unique=True,
            ),
            'selected': Field(
                _is_object,
                required=False,
                inner={
                    'executable': Field(_executable_path, unique=True),
                    'version': Field(_text(1, 256), unique=True),
                },
                unique=True,
            ),
            'setup_url': Field(_text(1, 256), required=False, unique=True),
            'remedy': Field(
                _one_of('manual_install', 'update_override', 'use_verified_executable'),
                required=False,
                unique=True,
            ),
            'error': Field(
                _is_object,
                required=False,
                inner={
                    'code': Field(
                        _one_of(
                            'invalid_request',
                            'cancelled',
                            'timeout',
                            'core_error',
                            'installer_unavailable',
                            'installer_busy',
                            'installer_download_failed',
                            'installer_execution_failed',
                            'installer_verification_failed',
                            'installer_no_change',
                            'installer_selection_mismatch',
                        ),
                        unique=True,
                    ),
                    'message': Field(_text(1, 256), unique=True),
                    'reason': Field(
                        _one_of(
                            'custom_executable',
                            'unqualified_platform',
                            'elevated_context',
                            'missing_prerequisite',
                            'unsafe_home',
                            'prerequisite_check_failed',
                            'package_managed_installation',
                        ),
                        required=False,
                        unique=True,
                    ),
                },
                unique=True,
            ),
        },
        unique=True,
    ),
    'auth': _FORBIDDEN,
    'result': _FORBIDDEN,
    'providers': _FORBIDDEN,
    'session': _FORBIDDEN,
    'workspace_trust': _FORBIDDEN,
    'cli_update': _FORBIDDEN,
}
UPDATE_FINISHED = {
    'cli_update': Field(
        _is_object,
        inner={
            'operation_id': Field(_text(1, 256), unique=True),
            'provider': Field(_one_of('codex', 'claude'), unique=True),
            'action': Field(_one_of('check', 'update'), required=False, unique=True),
            'outcome': Field(_one_of('checked', 'updated', 'unchanged', 'error'), unique=True),
            'installed': Field(
                _is_object,
                required=False,
                inner={
                    'executable': Field(_executable_path, unique=True),
                    'version': Field(_text(1, 256), unique=True),
                },
                unique=True,
            ),
            'before': Field(
                _is_object,
                required=False,
                inner={
                    'executable': Field(_executable_path, unique=True),
                    'version': Field(_text(1, 256), unique=True),
                },
                unique=True,
            ),
            'after': Field(
                _is_object,
                required=False,
                inner={
                    'executable': Field(_executable_path, unique=True),
                    'version': Field(_text(1, 256), unique=True),
                },
                unique=True,
            ),
            'selected': Field(
                _is_object,
                required=False,
                inner={
                    'executable': Field(_executable_path, unique=True),
                    'version': Field(_text(1, 256), unique=True),
                },
                unique=True,
            ),
            'available_version': Field(_text(0, 32, pattern='[0-9]+\\.[0-9]+\\.[0-9]+'), required=False, unique=True),
            'update_available': Field(_is_bool, required=False, unique=True),
            'reason': Field(
                _one_of('update_channel_unknown', 'package_managed_installation'),
                required=False,
                unique=True,
            ),
            'setup_url': Field(_text(1, 256), required=False, unique=True),
            'remedy': Field(
                _one_of('manual_install', 'update_override', 'use_verified_executable'),
                required=False,
                unique=True,
            ),
            'error': Field(
                _is_object,
                required=False,
                inner={
                    'code': Field(
                        _one_of(
                            'update_check_failed',
                            'invalid_request',
                            'cancelled',
                            'timeout',
                            'core_error',
                            'cli_missing',
                            'permission_denied',
                            'provider_error',
                            'installer_verification_failed',
                            'installer_selection_mismatch',
                            'installer_busy',
                            'installer_execution_failed',
                            'installer_unavailable',
                        ),
                        unique=True,
                    ),
                    'message': Field(_text(1, 256), unique=True),
                    'reason': Field(
                        _one_of(
                            'custom_executable',
                            'unqualified_platform',
                            'elevated_context',
                            'missing_prerequisite',
                            'unsafe_home',
                            'prerequisite_check_failed',
                            'package_managed_installation',
                        ),
                        required=False,
                        unique=True,
                    ),
                },
                unique=True,
            ),
        },
        unique=True,
    ),
    'auth': _FORBIDDEN,
    'result': _FORBIDDEN,
    'providers': _FORBIDDEN,
    'session': _FORBIDDEN,
    'workspace_trust': _FORBIDDEN,
    'install_cli': _FORBIDDEN,
}
WINDOW = {
    'kind': Field(_one_of('session', 'weekly')),
    'used_percent': Field(_is_percent),
    'resets_at': Field(_is_optional_str),
    'window_minutes': Field(_whole(1)),
}
PROVIDER_INFO = {
    'auth_source': Field(_one_of('subscription', 'api_key'), required=False, unique=True),
    'models': Field(
        _array(most=512),
        required=False,
        inner=(
            _ClosedMembers({
                'id': Field(_is_nonempty_str),
                'model': Field(_is_nonempty_str),
                'display_name': Field(_is_nonempty_str),
                'effort_levels': Field(_array(_is_nonempty_str), inner=(None,)),
                'context_window': Field(_optional(_whole(1))),
                'aliases': Field(_array(_is_nonempty_str), inner=(None,)),
            }),
        ),
    ),
    'model_catalog_error': Field(
        _is_object,
        required=False,
        inner={
            'code': Field(
                _one_of(
                    'cli_missing',
                    'invalid_request',
                    'unsupported_setting',
                    'permission_denied',
                    'auth_required',
                    'subscription_required',
                    'auth_check_failed',
                    'quota_exceeded',
                    'provider_error',
                    'protocol_error',
                    'timeout',
                    'cancelled',
                    'core_error',
                    'session_not_found',
                    'session_busy',
                    'output_invalid',
                    'limit_turns',
                    'usage_headroom',
                    'usage_unavailable',
                    'usage_probe_failed',
                    'unsupported_input',
                    'image_validation_failed',
                    'image_cleanup_failed',
                    'image_generation_failed',
                    'limit_unsupported',
                    'model_catalog_unavailable',
                    'unknown_model_family',
                    'model_family_unverifiable',
                    'model_effort_unsupported',
                    'model_selection_mismatch',
                ),
            ),
            'tool': Field(
                _matches(
                    re.compile(
                        '[A-Za-z][A-Za-z0-9_]{0,63}',
                    ),
                ),
                required=False,
            ),
            'reason': Field(_is_nonempty_str, required=False),
            'remedy': Field(_is_nonempty_str, required=False),
            'resets_at': Field(_is_nonempty_str, required=False),
            'message': Field(_is_nonempty_str),
        },
    ),
    'provider': Field(_one_of('codex', 'claude')),
    'executable': Field(_is_optional_str),
    'version': Field(_is_optional_str),
    'compatible': Field(_is_bool),
    'auth_status': Field(_one_of('signed_in', 'signed_out', 'subscription_required', 'unknown')),
    'plan': Field(_is_optional_str),
    'limits': Field(
        _is_list,
        inner=(
            {
                'kind': Field(_one_of('session', 'weekly')),
                'used_percent': Field(_is_percent),
                'resets_at': Field(_is_optional_str),
                'window_minutes': Field(_whole(1)),
            },
        ),
    ),
    'usage_status': Field(_one_of('not_requested', 'available', 'unavailable')),
    'error': Field(
        _is_optional_object,
        inner={
            'code': Field(
                _one_of(
                    'cli_missing',
                    'invalid_request',
                    'unsupported_setting',
                    'permission_denied',
                    'auth_required',
                    'subscription_required',
                    'auth_check_failed',
                    'quota_exceeded',
                    'provider_error',
                    'protocol_error',
                    'timeout',
                    'cancelled',
                    'core_error',
                ),
            ),
            'tool': _FORBIDDEN,
            'reason': _FORBIDDEN,
            'remedy': _FORBIDDEN,
            'resets_at': _FORBIDDEN,
            'message': Field(_is_nonempty_str),
        },
    ),
    'features': Field(_array(_matches(re.compile('[a-z][a-z0-9_]*')), unique=True), required=False, inner=(None,)),
    'feature_checks': Field(_is_object, required=False, inner=ExactPayload(33554432)),
    'operation_facts_v1': Field(_is_object, required=False, inner=ExactPayload(33554432)),
    'status_answers': Field(_is_object, required=False, inner=PlainPayload(33554432)),
}
STATUS_ROW = {
    'name': Field(
        _one_of(
            'auth_status',
            'browser_sign_in',
            'device_sign_in',
            'terminal_sign_in',
            'sign_out',
            'gui_sign_in',
            'app_tools',
            'text',
            'workspace_read',
            'user_cli',
            'output_schema',
            'reports',
            'answer_deltas',
            'persistent',
            'resume',
            'approval_forwarding',
            'timeout',
            'auto_approve',
            'auto_deny',
            'interactive',
            'ask',
            'accept_edits',
            'plan',
            'auto_review',
            'full_access',
            'interrupt',
            'set_mode',
            'set_title',
            'usage',
            'run_usage',
            'live_usage',
            'turn_usage',
            'max_turns',
            'usage_headroom',
            'image_input',
            'model_catalog',
            'codex_model_aliases',
            'app_tools_multi_server',
            'app_tools_system_prompt',
            'web_search',
            'web_fetch',
            'image_generation',
            'sub_agents',
            'codex_browser_use',
            'codex_computer_use',
            'codex_memories',
            'codex_view_image',
        ),
    ),
    'available': Field(_is_bool),
    'code': Field(_is_optional_str),
    'message': Field(_is_optional_str),
    'minimum_version': Field(_is_optional_str),
    'reason': Field(_is_optional_str),
    'remedy': Field(_is_optional_str),
    'live_verified': Field(_optional(_is_bool)),
    'deferred_checks': Field(_array(_is_str), inner=(None,)),
    'eligible_native_tools': Field(_array(_is_str), inner=(None,)),
}
STATUS_KEY_VALUES = (
    ('run', 'interactive', 'auth'),
    ('prompt_only', 'workspace_read', 'user_cli', 'app_tools'),
    ('ephemeral', 'persistent'),
    (True, False),
    ('ask', 'accept_edits', 'plan', 'auto_review', 'full_access'),
)
STATUS = _ClosedMembers({
    'type': Field(_is_str, unique=True),
    'id': Field(_is_str, unique=True),
    'refusal': Field(
        _is_optional_object,
        inner=_ClosedMembers({
            'raise_as': Field(_one_of('setting'), unique=True),
            'code': Field(
                _one_of(
                    'cli_missing',
                    'invalid_request',
                    'unsupported_setting',
                    'permission_denied',
                    'auth_required',
                    'subscription_required',
                    'auth_check_failed',
                    'quota_exceeded',
                    'provider_error',
                    'protocol_error',
                    'timeout',
                    'cancelled',
                    'core_error',
                    'session_not_found',
                    'session_busy',
                    'output_invalid',
                    'limit_turns',
                    'usage_headroom',
                    'usage_unavailable',
                    'usage_probe_failed',
                    'unsupported_input',
                    'image_validation_failed',
                    'image_cleanup_failed',
                    'image_generation_failed',
                    'limit_unsupported',
                    'model_catalog_unavailable',
                    'unknown_model_family',
                    'model_family_unverifiable',
                    'model_effort_unsupported',
                    'model_selection_mismatch',
                ),
                unique=True,
            ),
            'message': Field(_is_str, unique=True),
            'reason': Field(_is_optional_str, unique=True),
            'tool': Field(_is_optional_str, unique=True),
            'remedy': Field(_is_optional_str, unique=True),
        }),
        unique=True,
    ),
    'features': Field(
        _is_list,
        inner=(
            _ClosedMembers({
                'name': Field(
                    _one_of(
                        'auth_status',
                        'browser_sign_in',
                        'device_sign_in',
                        'terminal_sign_in',
                        'sign_out',
                        'gui_sign_in',
                        'app_tools',
                        'text',
                        'workspace_read',
                        'user_cli',
                        'output_schema',
                        'reports',
                        'answer_deltas',
                        'persistent',
                        'resume',
                        'approval_forwarding',
                        'timeout',
                        'auto_approve',
                        'auto_deny',
                        'interactive',
                        'ask',
                        'accept_edits',
                        'plan',
                        'auto_review',
                        'full_access',
                        'interrupt',
                        'set_mode',
                        'set_title',
                        'usage',
                        'run_usage',
                        'live_usage',
                        'turn_usage',
                        'max_turns',
                        'usage_headroom',
                        'image_input',
                        'model_catalog',
                        'codex_model_aliases',
                        'app_tools_multi_server',
                        'app_tools_system_prompt',
                        'web_search',
                        'web_fetch',
                        'image_generation',
                        'sub_agents',
                        'codex_browser_use',
                        'codex_computer_use',
                        'codex_memories',
                        'codex_view_image',
                    ),
                    unique=True,
                ),
                'available': Field(_is_bool, unique=True),
                'code': Field(_is_optional_str, unique=True),
                'message': Field(_is_optional_str, unique=True),
                'minimum_version': Field(_is_optional_str, unique=True),
                'reason': Field(_is_optional_str, unique=True),
                'remedy': Field(_is_optional_str, unique=True),
                'live_verified': Field(_optional(_is_bool), unique=True),
                'deferred_checks': Field(_array(_is_str), inner=(None,), unique=True),
                'eligible_native_tools': Field(_array(_is_str), inner=(None,), unique=True),
            }),
        ),
        unique=True,
    ),
})
CHECKED = _ClosedMembers({
    'type': Field(_is_str, unique=True),
    'id': Field(_is_str, unique=True),
    'refusal': Field(
        _is_optional_object,
        inner=_ClosedMembers({
            'raise_as': Field(_one_of('setting', 'session', 'result'), unique=True),
            'code': Field(
                _one_of(
                    'cli_missing',
                    'invalid_request',
                    'unsupported_setting',
                    'permission_denied',
                    'auth_required',
                    'subscription_required',
                    'auth_check_failed',
                    'quota_exceeded',
                    'provider_error',
                    'protocol_error',
                    'timeout',
                    'cancelled',
                    'core_error',
                    'session_not_found',
                    'session_busy',
                    'output_invalid',
                    'limit_turns',
                    'usage_headroom',
                    'usage_unavailable',
                    'usage_probe_failed',
                    'unsupported_input',
                    'image_validation_failed',
                    'image_cleanup_failed',
                    'image_generation_failed',
                    'limit_unsupported',
                    'model_catalog_unavailable',
                    'unknown_model_family',
                    'model_family_unverifiable',
                    'model_effort_unsupported',
                    'model_selection_mismatch',
                ),
                unique=True,
            ),
            'message': Field(_is_str, unique=True),
            'reason': Field(_is_optional_str, unique=True),
            'tool': Field(_is_optional_str, unique=True),
            'remedy': Field(_is_optional_str, unique=True),
        }),
        unique=True,
    ),
    'control_lane': Field(_is_bool, unique=True),
})
SESSION_EVENT = {
    'session_ref': Field(
        _matches(
            re.compile(
                '[A-Za-z0-9._:-]{1,128}',
            ),
        ),
    ),
    'provider': Field(_one_of('codex', 'claude')),
    'sequence': Field(_whole(1)),
    'kind': Field(
        _one_of(
            'session',
            'turn_started',
            'answer_delta',
            'answer_snapshot',
            'tool_call',
            'approval_request',
            'approval_resolved',
            'approval_review_started',
            'approval_review_completed',
            'plan',
            'usage',
            'title',
            'notice',
            'command_result',
            'turn_finished',
        ),
    ),
    'turn_id': Field(
        _optional(
            _matches(
                re.compile(
                    '[A-Za-z0-9._:-]{1,128}',
                ),
            ),
        ),
    ),
    'data': Field(_is_object),
}
SESSION_DATA = {
    'session': {
        'native_session_id': Field(_is_optional_str),
        'state': Field(_one_of('attested', 'awaiting_attestation')),
        'approval_mode': Field(_one_of('ask', 'accept_edits', 'plan', 'auto_review', 'full_access')),
        'model': Field(_is_optional_str),
        'cwd': Field(_is_str),
        'title': Field(_is_optional_str),
        'title_source': Field(_one_of('set', 'provider', 'unknown')),
    },
    'turn_started': {
        'command_id': Field(
            _matches(
                re.compile(
                    '[A-Za-z0-9._:-]{1,128}',
                ),
            ),
        ),
    },
    'answer_delta': {
        'text': Field(_content(262144)),
    },
    'answer_snapshot': {
        'text': Field(_content(262144)),
        'truncated': Field(_is_bool, required=False),
    },
    'tool_call': {
        'call_id': Field(
            _matches(
                re.compile(
                    '[A-Za-z0-9._:-]{1,128}',
                ),
            ),
        ),
        'tool': Field(_is_str),
        'server': Field(
            _excluding(
                _text(1, 32, pattern='[a-z0-9]+(?:[-_][a-z0-9]+)*'),
                ('workspace', 'claude-in-chrome', 'computer-use', 'widgets'),
            ),
            required=False,
        ),
        'category': Field(
            _one_of(
                'read',
                'edit',
                'write',
                'delete',
                'move',
                'command',
                'search',
                'web',
                'mcp',
                'task',
                'think',
                'switch_mode',
                'other',
            ),
        ),
        'status': Field(_one_of('started', 'updated', 'completed', 'failed', 'declined')),
        'input': Field(_anything, required=False, inner=True),
        'paths': Field(_array(_is_str), required=False, inner=(None,)),
        'command': Field(_optional(_content(262144)), required=False),
        'cwd': Field(_is_optional_str, required=False),
        'output': Field(_optional(_content(262144)), required=False),
        'exit_code': Field(_optional(_whole(-9223372036854775808, 9223372036854775807)), required=False),
        'diff': Field(_optional(_content(262144)), required=False),
        'parent_call_id': Field(
            _optional(
                _matches(
                    re.compile(
                        '[A-Za-z0-9._:-]{1,128}',
                    ),
                ),
            ),
            required=False,
        ),
        'truncated': Field(_is_bool, required=False),
    },
    'approval_request': {
        'request_id': Field(_approval_id),
        'agent_id': Field(
            _matches(
                re.compile(
                    '[A-Za-z0-9._:-]{1,128}',
                ),
            ),
            required=False,
        ),
        'policy_decision': Field(_is_optional_str, required=False, unique=True),
        'kind': Field(_one_of('tool', 'question', 'plan_exit', 'command', 'file_change', 'permissions')),
        'call_id': Field(
            _optional(
                _matches(
                    re.compile(
                        '[A-Za-z0-9._:-]{1,128}',
                    ),
                ),
            ),
            required=False,
        ),
        'decisions': Field(
            _array(
                _one_of(
                    'allow',
                    'allow_for_session',
                    'deny',
                    'cancel',
                    'answer',
                    'accept',
                    'accept_for_session',
                    'decline',
                    'grant',
                ),
                unique=True,
                least=1,
            ),
            inner=(None,),
        ),
        'preview_complete': Field(_is_bool),
        'action': Field(
            _is_object,
            inner={
                'tool': Field(_is_str, required=False),
                'input': Field(_anything, required=False, inner=True),
                'paths': Field(_array(_is_str), required=False, inner=(None,)),
                'rule': Field(
                    _is_object,
                    required=False,
                    inner={
                        'text': Field(_content(262144)),
                        'scope': Field(_one_of('session')),
                    },
                ),
                'questions': Field(
                    _array(least=1),
                    required=False,
                    inner=(
                        {
                            'id': Field(_is_str),
                            'header': Field(_is_str, required=False),
                            'question': Field(_content(262144)),
                            'multi_select': Field(_is_bool),
                            'options': Field(
                                _is_list,
                                inner=(
                                    {
                                        'label': Field(_content(262144)),
                                        'description': Field(_content(262144), required=False),
                                    },
                                ),
                            ),
                        },
                    ),
                ),
                'plan': Field(_content(262144), required=False),
                'next_modes': Field(
                    _array(_one_of('ask', 'accept_edits'), unique=True, least=1),
                    required=False,
                    inner=(None,),
                ),
                'command': Field(_content(262144), required=False),
                'cwd': Field(_is_str, required=False),
                'reason': Field(_is_optional_str, required=False),
                'command_actions': Field(_is_list, required=False, inner=True),
                'network': Field(
                    _is_optional_object,
                    required=False,
                    inner={
                        'host': Field(_network_host),
                        'protocol': Field(_one_of('http', 'https', 'socks5Tcp', 'socks5Udp')),
                    },
                ),
                'changes': Field(
                    _array(least=1),
                    required=False,
                    inner=(
                        {
                            'path': Field(_is_str),
                            'kind': Field(_one_of('add', 'delete', 'update', 'move')),
                            'diff': Field(_content(262144), required=False),
                            'move_path': Field(_is_str, required=False),
                        },
                    ),
                ),
                'grant_root': Field(_is_optional_str, required=False),
                'permissions': Field(_is_object, required=False, inner=True),
            },
        ),
        'truncated': Field(_is_bool, required=False),
    },
    'approval_resolved': {
        'request_id': Field(_approval_id),
        'reason': Field(
            _one_of('answered', 'provider_withdrawn', 'timed_out', 'turn_ended', 'draining', 'attestation_failed'),
        ),
        'decision': Field(
            _optional(
                _one_of(
                    'allow',
                    'allow_for_session',
                    'deny',
                    'cancel',
                    'answer',
                    'accept',
                    'accept_for_session',
                    'decline',
                    'grant',
                ),
            ),
        ),
        'agent_id': Field(
            _matches(
                re.compile(
                    '[A-Za-z0-9._:-]{1,128}',
                ),
            ),
            required=False,
        ),
    },
    'approval_review_started': {
        'review_id': Field(
            _matches(
                re.compile(
                    'review:[A-Za-z0-9._:-]{1,121}',
                ),
            ),
        ),
        'call_id': Field(
            _optional(
                _matches(
                    re.compile(
                        '[A-Za-z0-9._:-]{1,128}',
                    ),
                ),
            ),
            required=False,
        ),
    },
    'approval_review_completed': {
        'review_id': Field(
            _matches(
                re.compile(
                    'review:[A-Za-z0-9._:-]{1,121}',
                ),
            ),
        ),
        'call_id': Field(
            _optional(
                _matches(
                    re.compile(
                        '[A-Za-z0-9._:-]{1,128}',
                    ),
                ),
            ),
            required=False,
        ),
        'status': Field(_one_of('approved', 'denied', 'timed_out', 'aborted')),
    },
    'plan': {
        'entries': Field(
            _is_list,
            inner=(
                {
                    'text': Field(_content(262144)),
                    'status': Field(_one_of('pending', 'in_progress', 'completed')),
                },
            ),
        ),
        'truncated': Field(_is_bool, required=False),
    },
    'usage': {
        'usage': Field(_is_optional_object, inner=_EveryMember(Field(_whole(0)))),
        'usage_summary': Field(
            _is_object,
            required=False,
            inner=_ClosedMembers({
                'input_tokens': Field(_optional(_whole(0)), required=False),
                'cached_input_tokens': Field(_optional(_whole(0)), required=False),
                'cache_write_input_tokens': Field(_optional(_whole(0)), required=False),
                'output_tokens': Field(_optional(_whole(0)), required=False),
                'reasoning_tokens': Field(_optional(_whole(0)), required=False),
                'turns': Field(_optional(_whole(0)), required=False),
                'tool_calls': Field(_optional(_whole(0)), required=False),
            }),
        ),
    },
    'title': {
        'title': Field(_is_optional_str),
        'title_source': Field(_one_of('set', 'provider', 'unknown')),
    },
    'notice': {
        'reason': Field(
            _one_of(
                'events_discarded',
                'updates_dropped',
                'unsupported_request',
                'claim_check_unavailable',
                'guardian_warning',
            ),
        ),
        'count': Field(_whole(1), required=False),
        'method': Field(_is_str, required=False),
        'message': Field(_content(4096), required=False),
    },
    'command_result': {
        'command_id': Field(
            _matches(
                re.compile(
                    '[A-Za-z0-9._:-]{1,128}',
                ),
            ),
        ),
        'outcome': Field(_one_of('accepted', 'rejected')),
        'error': Field(
            _is_optional_object,
            inner={
                'code': Field(
                    _one_of(
                        'cli_missing',
                        'invalid_request',
                        'unsupported_setting',
                        'permission_denied',
                        'auth_required',
                        'subscription_required',
                        'auth_check_failed',
                        'quota_exceeded',
                        'provider_error',
                        'protocol_error',
                        'timeout',
                        'cancelled',
                        'core_error',
                        'session_not_found',
                        'session_busy',
                        'turn_active',
                        'session_closing',
                        'unsupported_operation',
                        'command_limit',
                    ),
                ),
                'message': Field(_is_nonempty_str),
                'tool': Field(_is_nonempty_str, required=False),
                'remedy': Field(_is_nonempty_str, required=False),
                'reason': Field(
                    _one_of(
                        'workspace_untrusted',
                        'session_retention_mismatch',
                        'effort_mismatch',
                        'request_not_pending',
                        'wrong_kind',
                        'decision_not_offered',
                        'field_not_allowed',
                        'event_backlog_full',
                        'app_server_startup',
                        'app_server_lost',
                        'app_mcp_timeout',
                        'managed_mcp_conflict',
                        'mcp_sideload_disabled',
                        'mcp_server_filtered',
                        'unrestricted_ack_required',
                        'configured',
                        'invalid',
                    ),
                    required=False,
                ),
            },
        ),
    },
    'turn_finished': {
        'outcome': Field(_one_of('completed', 'interrupted', 'failed', 'plan_accepted')),
        'usage_summary': Field(
            _is_object,
            required=False,
            inner=_ClosedMembers({
                'input_tokens': Field(_optional(_whole(0)), required=False),
                'cached_input_tokens': Field(_optional(_whole(0)), required=False),
                'cache_write_input_tokens': Field(_optional(_whole(0)), required=False),
                'output_tokens': Field(_optional(_whole(0)), required=False),
                'reasoning_tokens': Field(_optional(_whole(0)), required=False),
                'turns': Field(_optional(_whole(0)), required=False),
                'tool_calls': Field(_optional(_whole(0)), required=False),
            }),
        ),
        'error': Field(
            _is_optional_object,
            inner={
                'code': Field(
                    _one_of(
                        'cli_missing',
                        'invalid_request',
                        'unsupported_setting',
                        'permission_denied',
                        'auth_required',
                        'subscription_required',
                        'auth_check_failed',
                        'quota_exceeded',
                        'provider_error',
                        'protocol_error',
                        'timeout',
                        'cancelled',
                        'core_error',
                        'session_not_found',
                        'session_busy',
                        'turn_active',
                        'session_closing',
                        'unsupported_operation',
                        'command_limit',
                    ),
                ),
                'message': Field(_is_nonempty_str),
                'tool': Field(_is_nonempty_str, required=False),
                'remedy': Field(_is_nonempty_str, required=False),
                'reason': Field(
                    _one_of(
                        'workspace_untrusted',
                        'session_retention_mismatch',
                        'effort_mismatch',
                        'request_not_pending',
                        'wrong_kind',
                        'decision_not_offered',
                        'field_not_allowed',
                        'event_backlog_full',
                        'app_server_startup',
                        'app_server_lost',
                        'app_mcp_timeout',
                        'managed_mcp_conflict',
                        'mcp_sideload_disabled',
                        'mcp_server_filtered',
                        'unrestricted_ack_required',
                        'configured',
                        'invalid',
                    ),
                    required=False,
                ),
            },
        ),
        'next_mode': Field(_one_of('ask', 'accept_edits'), required=False),
    },
}
COMMANDS_DONE = {
    'session_ref': Field(
        _matches(
            re.compile(
                '[A-Za-z0-9._:-]{1,128}',
            ),
        ),
        unique=True,
    ),
    'provider': Field(_one_of('codex', 'claude'), unique=True),
    'last_sequence': Field(_uint(0, 18446744073709551615), unsigned=True, unique=True),
    'ordinary_count': Field(_uint(0, 16385), unsigned=True, unique=True),
    'close_id': Field(
        _optional(
            _matches(
                re.compile(
                    '[A-Za-z0-9._:-]{1,128}',
                ),
            ),
        ),
        unique=True,
    ),
    'status': Field(_one_of('closed', 'failed', 'timed_out', 'cancelled'), unique=True),
    'error_code': Field(
        _optional(
            _one_of(
                'cli_missing',
                'invalid_request',
                'unsupported_setting',
                'permission_denied',
                'auth_required',
                'subscription_required',
                'auth_check_failed',
                'quota_exceeded',
                'provider_error',
                'protocol_error',
                'timeout',
                'cancelled',
                'core_error',
                'session_not_found',
                'session_busy',
                'turn_active',
                'session_closing',
                'unsupported_operation',
                'command_limit',
            ),
        ),
        unique=True,
    ),
}
RUN_COMMANDS_DONE = {
    'session_ref': Field(
        _matches(
            re.compile(
                '[A-Za-z0-9._:-]{1,128}',
            ),
        ),
        unique=True,
    ),
    'provider': Field(_one_of('codex', 'claude'), unique=True),
    'last_sequence': Field(_uint(0, 18446744073709551615), unsigned=True, unique=True),
    'ordinary_count': Field(_uint(0, 16385), unsigned=True, unique=True),
    'close_id': Field(
        _optional(
            _matches(
                re.compile(
                    '[A-Za-z0-9._:-]{1,128}',
                ),
            ),
        ),
        unique=True,
    ),
    'status': Field(_one_of('closed', 'failed', 'timed_out', 'cancelled'), unique=True),
    'error_code': Field(
        _optional(
            _one_of(
                'cli_missing',
                'invalid_request',
                'unsupported_setting',
                'permission_denied',
                'auth_required',
                'subscription_required',
                'auth_check_failed',
                'quota_exceeded',
                'provider_error',
                'protocol_error',
                'timeout',
                'cancelled',
                'core_error',
                'session_not_found',
                'session_busy',
                'limit_unsupported',
                'model_catalog_unavailable',
                'unknown_model_family',
                'model_family_unverifiable',
                'model_effort_unsupported',
                'model_selection_mismatch',
            ),
        ),
        unique=True,
    ),
}
SESSION_COMMANDS = {
    'send': {
        'text': Field(_prompt_text),
    },
    'approval_reply': {
        'request_id': Field(_approval_id),
        'review_id': _FORBIDDEN,
        'decision': Field(
            _matches(
                re.compile(
                    '-{0,2}[A-Za-z][A-Za-z0-9_-]{0,63}',
                ),
            ),
        ),
        'message': Field(_is_str, required=False),
        'answers': Field(_text_map, required=False),
        'usage_summary': Field(
            _is_object,
            required=False,
            inner=_ClosedMembers({
                'input_tokens': Field(_optional(_whole(0)), required=False),
                'cached_input_tokens': Field(_optional(_whole(0)), required=False),
                'cache_write_input_tokens': Field(_optional(_whole(0)), required=False),
                'output_tokens': Field(_optional(_whole(0)), required=False),
                'reasoning_tokens': Field(_optional(_whole(0)), required=False),
                'turns': Field(_optional(_whole(0)), required=False),
                'tool_calls': Field(_optional(_whole(0)), required=False),
            }),
        ),
        'next_mode': Field(
            _matches(
                re.compile(
                    '-{0,2}[A-Za-z][A-Za-z0-9_-]{0,63}',
                ),
            ),
            required=False,
        ),
    },
    'interrupt': {},
    'set_mode': {
        'approval_mode': Field(
            _matches(
                re.compile(
                    '-{0,2}[A-Za-z][A-Za-z0-9_-]{0,63}',
                ),
            ),
        ),
        'acknowledge_unrestricted': Field(_is_bool, required=False),
    },
    'set_title': {
        'title': Field(_is_nonempty_str),
    },
    'close': {},
}
