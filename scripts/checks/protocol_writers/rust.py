"""The core's run-mode table module."""

import json

import feature_tables
import host_tables


def rust_str(text: str) -> str:
    """A Rust string literal; the tables are ASCII, so JSON escapes are valid Rust."""
    if not text.isascii():
        raise ValueError(f"non-ASCII run-mode text: {text!r}")
    return json.dumps(text)


def rust_strs(items) -> str:
    return "&[" + ", ".join(rust_str(item) for item in items) + "]"


def rust_version(minimum) -> str:
    return "None" if minimum is None else f"Some({list(minimum)})"


def render_exact_limits(model) -> str:
    """The bounds of an exact JSON payload. The conformance tests compile the parser on its own,
    so these live beside it and not in the rule table."""
    limits = model.load("common")["x-limits"]
    lines = ["//! Generated from src/protocol/schema/common.schema.json.",
             "//! Do not edit. Regenerate with `python scripts/checks/gen_protocol_tables.py write`.", ""]
    lines += [f"pub(crate) const MAX_{name.upper()}: usize = {value};"
              for name, value in limits.items() if name.startswith("exact_")]
    return "\n".join(lines) + "\n"


def render(data: dict, model) -> str:
    """The core's run-mode table module for `data`, deterministic and formatted."""
    run = data["RUN_MODE"]
    lines = [
        "//! Generated from src/protocol/schema/run.schema.json and src/protocol/run-evidence.json.",
        "//! Do not edit. Regenerate with `python scripts/checks/gen_protocol_tables.py write`.",
        "",
        "use super::{Feature, NativeToolRoute, Rule, Route};",
        "",
    ]
    for name in ("EVENT_WINDOW_FRAMES", "EVENT_WINDOW_BYTES", "RECEIPT_BYTES", "RECEIPT_FRAMES", "TITLE_PERMITS"):
        lines.append(f"pub(crate) const {name}: usize = {data[name]};")
    compaction = model.load("session-event")["$defs"]["compaction"]["properties"]
    lines.append(f"pub(crate) const COMPACTION_MESSAGE_BYTES: usize = {compaction['message']['x-limit-bytes']};")
    lines.append(f"pub(crate) const COMPACTION_PLACES: usize = {model.load('common')['x-limits']['compaction_places']};")
    lines.append(f"pub(crate) const IMAGE_CLEANUP_MESSAGE: &str = {rust_str(model.load('common')['x-image-cleanup-message'])};")
    lines += [f"pub(crate) const {prefix}_{name.upper()}: &str = {rust_str(message)};" for prefix, schema, table in (("CONFIGURED", "run", "x-configured-run"), ("CHECK", "run", "x-run-check"), ("CHAT", "open-session", "x-chat-check"), ("STATUS", "run", "x-run-status"), ("AUTH_STATUS", "auth", "x-auth-status"), ("AUTH_MESSAGE", "auth", "x-auth-messages"), ("AUTH_LOGOUT", "auth", "x-auth-logout"), ("TRUST_MESSAGE", "workspace-trust", "x-trust-messages")) for name, message in model.load(schema)[table].items()]
    lines.append(f"pub(crate) const MODEL_OPERATION: &str = {rust_str(feature_tables.model_operation(model.load))};")
    images = model.load("run")["properties"]["images"]
    for name, key in (("MAX_IMAGE_BYTES", "x-decoded-bytes"), ("MAX_IMAGE_COUNT", "maxItems"),
                      ("MAX_IMAGE_BASE64_BYTES", "x-aggregate-encoded-bytes")):
        lines.append(f"pub(crate) const {name}: usize = {images[key]};")
    common = model.load("common")
    lines.append(f"pub(crate) const MAX_PROMPT_BYTES: usize = {common['x-limits']['prompt_bytes']};")
    codes = [value for name in ("error_code", "run_error_code", "configured_run_only_error_code") for value in model.values(common["$defs"][name]["anyOf"][1] if name == "run_error_code" else common["$defs"][name])]
    lines += [f"pub(crate) const {name}: &[&str] = {rust_strs(items)};" for name, items in (("AUTH_PLANS", model.load("auth")["$defs"]["plan"]["enum"]), ("PERSISTENT_SESSION_COMMANDS", common["x-persistent-session-commands"]), ("APP_SERVER_RESERVED_NAMES", model.app_server_reserved_names()), ("DISCOVERY_FEATURES", common["x-discovery-features"]), ("AUTH_FEATURES", model.load("auth")["$defs"]["feature"]["enum"]), ("AUTH_LOGOUT_MESSAGES", model.load("auth")["x-auth-logout"].values()), ("ERROR_CODES", model.values(common["$defs"]["error_code"])), ("RUN_ERROR_CODES", codes), ("APPROVAL_MODES", model.values(common["$defs"]["approval_mode"])), ("AUTH_SOURCES", model.values(common["$defs"]["auth_source"])), ("AUTH_STATUSES", common["$defs"]["provider_info"]["properties"]["auth_status"]["enum"]), ("USAGE_STATUSES", common["$defs"]["provider_info"]["properties"]["usage_status"]["enum"]), ("APP_TOOLS_NATIVE", model.load("run")["$defs"]["app_tools_config"]["properties"]["native_tools"]["items"]["enum"]))]
    scopes = ", ".join(f"({rust_str(name)}, {rust_str(scope)})" for name, scope in feature_tables.discovery_scopes(model.load).items())
    lines.append(f"pub(crate) const DISCOVERY_SCOPES: &[(&str, &str)] = &[{scopes}];")
    for registry in ("app_tools_routes", "app_tools_session_routes",
                     "app_tools_multi_server_routes", "app_tools_multi_server_session_routes",
                     "app_tools_system_prompt_routes", "app_tools_system_prompt_session_routes"):
        routes = ", ".join(f"({rust_str(os)}, {rust_str(arch)}, {list(version)})"
                           for os, arch, version in model.app_tools_routes(registry))
        lines.append(f"pub(crate) const {registry.upper()}: &[(&str, &str, [u32; 3])] = &[{routes}];")
    chat = model.load("open-session")
    lines.append(f"pub(crate) const MAX_ENV_NAMES: usize = {chat['properties']['env_passthrough']['maxItems']};")
    required = [key for key in chat["required"] if key not in ("type", "session_ref", "provider", "cwd")]
    lines += [f"pub(crate) const {name}: &[&str] = {rust_strs(keys)};" for name, keys in (("CHAT_REQUIRED", required), ("CHAT_USER_REQUIRED", chat["else"]["required"]))]
    lines.append(f"pub(crate) const CLAUDE_CONTEXT_WINDOW_MINIMUM: i64 = {chat['properties']['context_window']['x-claude-minimum']};")
    lines.append('#[cfg(target_os = "macos")]')
    lines.append(f"pub(crate) const MACOS_INSTALLER_ROUTES: &[&str] = {rust_strs(model.macos_installer_routes())};")
    for constant, selection in (("CHECK_SETTINGS", "selection"), ("CHAT_SETTINGS", "chat_selection")):
        settings = model.load("check")["$defs"][selection]["properties"].items()
        pairs = ", ".join(f"({rust_str(name)}, {rust_str(json.dumps(entry['default']))})" for name, entry in settings)
        lines.append(f"pub(crate) const {constant}: &[(&str, &str)] = &[{pairs}];")
    lines.append("pub(crate) const ADMISSION_ROUTES: &[super::AdmissionRoute] = &[")
    for *key, minimum in model.admission_routes():
        lines.append(f"    ({', '.join(map(rust_str, key))}, {rust_version(minimum)}),")
    lines.append("];")
    native = feature_tables.native_tool_rules(model.load)
    tools = ", ".join(f"({rust_str(name)}, {rust_strs(providers)})" for name, providers in native["tools"].items())
    lines.append(f"pub(crate) const NATIVE_TOOLS: &[(&str, &[&str])] = &[{tools}];")
    candidates = ", ".join(
        f"({', '.join(map(rust_str, row[:6]))}, {rust_version(row[6])}, {str(row[7]).lower()})"
        for row in feature_tables.native_tool_candidates(model.load, model.RUN_EVIDENCE)
    )
    lines.append(f"pub(super) const NATIVE_TOOL_CANDIDATES: &[NativeToolRoute] = &[{candidates}];")
    lines += [f"pub({'crate' if name in ('remedy', 'worker') else 'super'}) const NATIVE_{name.upper()}: &str = {rust_str(message)};" for name, message in native["messages"].items()]
    lines += host_tables.rust_lines(model.load, model.pointer, rust_str)
    config = model.load("run")["x-approval-policy"]
    lines += [f"pub(crate) const POLICY_{name.upper()}: &str = {rust_str(config[name])};" for name in ("invalid", "elevated", "unavailable")]
    lines += [f"pub(crate) const POLICY_{name.upper()}: &[&str] = {rust_strs(config[name])};" for name in ("values", "modes")]
    rows = ", ".join("(" + ", ".join(map(rust_str, row)) + ")" for row in model.policy_evidence())
    lines.append(f"pub(crate) const POLICY_EVIDENCE: &[(&str, &str, &str, &str, &str, &str)] = &[{rows}];")
    disabled = ", ".join("(" + ", ".join(map(rust_str, row)) + ")" for row in model.policy_tables()[1])
    lines.append(f"pub(crate) const POLICY_DISABLED: &[(&str, &str, &str, &str, &str, &str, &str)] = &[{disabled}];")
    for key in model.ROUTE_KEYS:
        pairs = ", ".join(f"({rust_str(name)}, {rust_str(label)})" for name, label in run["labels"][key].items())
        lines.append(f"pub(super) const {key.upper()}_LABELS: &[(&str, &str)] = &[{pairs}];")
    lines.append("pub(super) const FEATURES: &[Feature] = &[")
    for feature in run["features"]:
        lines.extend([
            "    Feature {",
            *(f"        {key}: {rust_str(feature[key])}," for key in ("name", "label", "subject", "keep", "omit")),
            "        future: &[" + ", ".join(f"({rust_str(provider)}, {rust_str(text)})" for provider, text in feature["future"].items()) + "],",
            "    },",
        ])
    lines.append("];")
    lines.append("pub(super) const RULES: &[Rule] = &[")
    for rule in run["rules"]:
        lines.extend([
            f"    // {rule['id']}",
            "    Rule {",
            *(f"        {key}: {rust_strs(rule[key])}," for key in (*model.ROUTE_KEYS, "features")),
            f"        min_features: {rule['min_features']},",
            f"        fallback: {'true' if rule['fallback'] else 'false'},",
            f"        code: {rust_str(rule['code'])},",
            f"        reason: {rust_str(rule['reason'])},",
            "    },",
        ])
    lines.append("];")
    lines.append("pub(super) const SELECTOR_DOMAINS: &[(&str, &str)] = &[" + ", ".join(f"({rust_str(key)}, {rust_str(value)})" for key, value in run["selectors"].items()) + "];")
    lines.append("pub(super) const VALIDATION_MESSAGES: &[(&str, &str)] = &[" + ", ".join(f"({rust_str(key)}, {rust_str(value)})" for key, value in run["validation_messages"].items()) + "];")
    lines += [f"pub(super) const {name.upper()}: {'&[&str] = ' + rust_strs(value) if isinstance(value, tuple) else '&str = ' + rust_str(value)};"
              for name, value in run["remedy"].items()]
    lines.append(f"pub(crate) const RUN_USAGE_FEATURES: &[&str] = {rust_strs(run['usage_features'])};")
    lines.append("pub(crate) const EVIDENCE: &[Route] = &[")
    lines.extend(f"    ({', '.join(rust_str(item) for item in key)})," for key in run["evidence"])
    lines.append("];")
    return "\n".join(lines) + "\n"
