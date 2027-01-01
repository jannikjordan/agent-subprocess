"""Generate each SDK's wire tables and queue limits, or check them for drift.

The droppable session event kinds and every closed wire enumeration live in
the schemas, and the queue limits live in the runner contract. Each SDK
carries a generated copy so packages need no protocol files at runtime.
The run-mode rules and the run evidence also go to the core, so the core and
every SDK refuse the same requests with the same words.
"""

import argparse
import functools
import json
import re
import sys
from pathlib import Path
from types import SimpleNamespace

sys.path.append(str(Path(__file__).resolve().parent))
import feature_tables  # noqa: E402
import host_tables  # noqa: E402  (a sibling, also when a test loads this file by path)
from protocol_writers import csharp as csharp_writer  # noqa: E402
from protocol_writers import frames as frames_writer  # noqa: E402
from protocol_writers import python as python_writer  # noqa: E402
from protocol_writers import rust as rust_writer  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
SCHEMAS = ROOT / "src" / "protocol" / "schema"
RUNNER = ROOT / "tests" / "conformance" / "runner.json"
RUN_EVIDENCE = ROOT / "src" / "protocol" / "run-evidence.json"
CORE_FEATURES = ROOT / "tests" / "conformance" / "core-features.json"
# All files read during generation, including the schema that is also an output.
INPUTS = (*sorted(SCHEMAS.glob("*.schema.json")), RUNNER, RUN_EVIDENCE, CORE_FEATURES)
# Every script file the generator is made of, for a copy of it.
SCRIPTS = tuple(sorted(path for pattern in ("*_tables.py", "protocol_writers/*.py")
                       for path in Path(__file__).resolve().parent.glob(pattern)))
CSHARP = ROOT / "src/sdks/csharp/AgentSubprocess/Generated"
TARGETS = {
    "python": ROOT / "src/sdks/python/src/agent_subprocess/_protocol_tables.py",
    "python_frames": ROOT / "src/sdks/python/src/agent_subprocess/_protocol_frames.py",
    "rust": ROOT / "src/core/crates/core/src/rules/run_rules/table.rs", "rust_exact": ROOT / "src/core/crates/core/src/base/exact_limits.rs",
    "case_schema": SCHEMAS / "conformance-case.schema.json",
    "csharp_tables": CSHARP / "Tables.g.cs",
    "csharp_frames": CSHARP / "Frames.g.cs",
}

# Table name, schema file and JSON pointer of an enum or const.
ENUMS = (
    ("AUTH_ACTIONS", "auth", "/$defs/action"), ("CHECK_RAISE_AS", "checked", "/properties/refusal/properties/raise_as"),
    *host_tables.AUTH_ENUMS,
    ("INVENTORY_OPERATIONS", "list-providers", "/properties/operation"),
    ("TRUST_STORED", "workspace-trust", "/$defs/state/properties/stored"),
    ("TRUST_EFFECTIVE", "workspace-trust", "/$defs/state/properties/effective"),
    ("TRUST_DISPOSITIONS", "workspace-trust", "/$defs/report/properties/disposition"),
    ("TRUST_LINKED_EFFECTS", "workspace-trust", "/$defs/report/properties/future_linked_checkouts/anyOf/1"),
    ("TRUST_CODES", "workspace-trust", "/$defs/error/properties/code"),
    ("TRUST_REASONS", "workspace-trust", "/$defs/error/properties/reason"),
    ("TRUST_OUTCOMES", "workspace-trust", "/$defs/result/properties/outcome"),
    ("TRUST_MUTATIONS", "workspace-trust", "/$defs/result/properties/mutation_state"),
    ("TRUST_HELPERS", "workspace-trust", "/$defs/result/properties/helper_state"),
    ("NATIVE_TOOL_NAMES", "common", "/$defs/native_tools/items"),
    ("PROVIDERS", "common", "/$defs/provider"),
    ("AUTH_SOURCES", "common", "/$defs/auth_source"),
    ("ERROR_CODES", "common", "/$defs/error_code"),
    ("RUN_ONLY_ERROR_CODES", "common", "/$defs/run_error_code/anyOf/1"),
    ("CONFIGURED_RUN_ONLY_ERROR_CODES", "common", "/$defs/configured_run_only_error_code"),
    ("SESSION_ERROR_CODES", "common", "/$defs/session_error_code/anyOf/1"),
    ("SDK_ERROR_CODES", "common", "/$defs/sdk_error_code"),
    ("ERROR_REASONS", "common", "/$defs/error_reason"),
    ("APPROVAL_MODES", "common", "/$defs/approval_mode"),
    ("PLAN_EXIT_MODES", "common", "/$defs/plan_exit_mode"),
    ("SESSION_STATUSES", "common", "/$defs/session_status"),
    ("TITLE_SOURCES", "common", "/$defs/title_source"),
    ("SESSION_EVENT_KINDS", "session-event", "/properties/kind"),
    ("SESSION_STATES", "session-event", "/$defs/session/properties/state"),
    ("TOOL_CATEGORIES", "session-event", "/$defs/tool_call/properties/category"),
    ("TOOL_STATUSES", "session-event", "/$defs/tool_call/properties/status"),
    ("APPROVAL_KINDS", "session-event", "/$defs/approval/properties/kind"),
    ("APPROVAL_REVIEW_STATUSES", "session-event", "/$defs/approval_review_completed/properties/status"),
    ("DECISIONS", "session-event", "/$defs/decision"),
    ("RESOLUTION_REASONS", "session-event", "/$defs/approval_resolved/properties/reason"),
    ("NETWORK_APPROVAL_PROTOCOLS", "session-event", "/$defs/approval_action/properties/network/oneOf/1/properties/protocol"),
    ("FILE_CHANGE_KINDS", "session-event", "/$defs/approval_action/properties/changes/items/properties/kind"),
    ("PLAN_STATUSES", "session-event", "/$defs/plan/properties/entries/items/properties/status"),
    ("NOTICE_REASONS", "session-event", "/$defs/notice/properties/reason"),
    ("SDK_NOTICE_REASONS", "common", "/$defs/sdk_notice_reason"),
    ("COMMAND_OUTCOMES", "session-event", "/$defs/command_result/properties/outcome"),
    ("TURN_OUTCOMES", "session-event", "/$defs/turn_finished/properties/outcome"),
    ("AGENT_STATES", "session-event", "/$defs/agent_update/properties/state"),
    ("COMPACTION_STATUSES", "session-event", "/$defs/compaction/properties/status"),
    ("COMPACTION_TRIGGERS", "session-event", "/$defs/compaction/properties/trigger/oneOf/1"),
)


@functools.cache
def load(name: str) -> dict:
    """Parse one schema file by its stem (cached; callers never modify it)."""
    return json.loads((SCHEMAS / f"{name}.schema.json").read_text(encoding="utf-8"))


def pointer(document: dict, path: str):
    """Resolve a JSON pointer without escapes."""
    node = document
    for part in path.strip("/").split("/"):
        node = node[int(part)] if isinstance(node, list) else node[part]
    return node


def values(node: dict) -> list[str]:
    """The allowed values of an enum or const node."""
    if "enum" in node:
        return list(node["enum"])
    if "const" in node:
        return [node["const"]]
    raise ValueError(f"neither enum nor const: {node}")


# Subschemas that constrain other values instead of defining one.
CONDITIONS = {"if", "then", "else", "not"}


def closed_enums(schema: str, path: str = "", seen: set | None = None) -> set[tuple[str, str]]:
    """(schema, pointer) of every enum or const set reachable from a schema node, following $ref.

    The session codec checks each of them, so each needs a generated table.
    """
    seen = set() if seen is None else seen
    if (schema, path) in seen:
        return set()
    seen.add((schema, path))
    node = pointer(load(schema), path) if path else load(schema)
    found = set()
    if "enum" in node and path:
        found.add((schema, path))
    for key, child in node.items():
        if key == "$ref":
            target, _, fragment = child.partition("#")
            found |= closed_enums(target.removesuffix(".schema.json") or schema, fragment, seen)
        elif key in CONDITIONS or key == "x-droppable":
            continue
        elif isinstance(child, dict):
            found |= closed_enums(schema, f"{path}/{key}", seen)
        elif isinstance(child, list):
            for index, item in enumerate(child):
                if isinstance(item, dict):
                    found |= closed_enums(schema, f"{path}/{key}/{index}", seen)
    return found


def tables() -> dict:
    """Every table, from the schema files."""
    result = {name: values(pointer(load(schema), path)) for name, schema, path in ENUMS}
    result["RUN_ONLY_ERROR_CODES"].extend(result["CONFIGURED_RUN_ONLY_ERROR_CODES"])
    session_event = load("session-event")
    result["DROPPABLE"] = [(rule["kind"], rule.get("status")) for rule in session_event["x-droppable"]]
    result["PROTECTED_KINDS"] = session_event["x-protected"]
    approval_rules = session_event["$defs"]["approval"]["allOf"]
    result["APPROVAL_DECISIONS"] = {
        rule["if"]["properties"]["kind"]["const"]: values(decisions["items"])
        for rule in approval_rules
        if (decisions := rule["then"]["properties"].get("decisions"))
        and "items" in decisions and "kind" in rule["if"]["properties"]
    }
    result["APPROVAL_REQUIRED_ACTION"] = {
        rule["if"]["properties"]["kind"]["const"]: rule["then"]["properties"]["action"].get("required", [])
        for rule in approval_rules
        if rule["if"]["properties"].get("preview_complete") == {"const": True}
    }
    result["INCOMPLETE_APPROVAL_DECISIONS"] = next(
        values(rule["then"]["properties"]["decisions"]["items"]) for rule in approval_rules
        if rule["if"]["properties"] == {"preview_complete": {"const": False}}
    )
    for rule in session_event["allOf"]:
        turn_id = rule["then"]["properties"].get("turn_id")
        if turn_id is not None:
            name = "NULL_TURN_KINDS" if turn_id.get("type") == "null" else "REQUIRED_TURN_KINDS"
            result[name] = values(rule["if"]["properties"]["kind"])
    check = load("cli-update")["$defs"]["version_check"]
    result["CHECK_DIAGNOSTICS"] = dict.fromkeys(values(check["if"]["properties"]["status"]), check["then"]["required"])
    tool_data = session_event["x-tool-data"]
    result["TOOL_DATA_BYTES"] = tool_data["limit_bytes"]
    result["TOOL_DATA_FIELDS"] = tool_data["fields"]
    result["ERROR_REASONS_BY_CODE"] = {
        rule["then"]["properties"]["code"]["const"]: values(rule["if"]["properties"]["reason"])
        for rule in load("common")["$defs"]["session_error"]["allOf"]
    }
    inventory = next(
        shape["properties"]["providers"] for shape in load("finished")["oneOf"]
        if "providers" in shape["properties"]
    )
    result["INVENTORY_PROVIDERS"] = tuple(entry["properties"]["provider"]["const"] for entry in inventory["prefixItems"])
    runner = json.loads(RUNNER.read_text(encoding="utf-8"))
    for name in ("session_queue_frames", "control_reserve_bytes", "event_window_frames", "event_window_bytes", "receipt_bytes", "receipt_frames", "title_permits", "buffered_events", "buffered_usage_events", "watchdog_seconds", "session_handshake_seconds"):
        result[name.upper()] = runner[name]
    result["CHECK_RUN_SETTINGS"], result["CHECK_CHAT_SETTINGS"], result["REQUIRED_FEATURES"], result["RUN_MODE"] = *(tuple(load("check")["$defs"][name]["properties"]) for name in ("selection", "chat_selection")), tuple(json.loads(CORE_FEATURES.read_text(encoding="utf-8"))["release"]), run_mode()
    return result


# The selector dimensions of a run route, in evidence and rule order.
ROUTE_KEYS = ("provider", "os", "permissions", "retention")
RULE_CONDITIONS = {*ROUTE_KEYS, "features", "min_features", "unverified"}
REASON_FIELDS = {"provider", "features", "subject", "os", "permissions", "retention"}
FEATURE_KEYS = {"name", "label", "subject", "keep", "omit"}
VALIDATION_FIELDS = {"deadline": set(), "selector": {"parameter", "domain"}, "retention_pair": set()}
REMEDY_FIELDS = {
    "alternative": {"feature", "settings"},
    "missing_build": {"provider", "capability", "permissions", "retention"},
}


def placeholders(template: str) -> set[str]:
    """The `{name}` fields a message template substitutes."""
    return set(re.findall(r"\{(\w+)\}", template))


def run_mode() -> dict:
    """The run-mode rules and evidence, validated so every language can trust them.

    Raises ValueError naming the first inconsistency: an unknown selector
    value or feature, a feature without its wording, a duplicate rule or
    route, an unknown error code or message field, a singular subject in a
    rule that can name several features, a fallback that is not last or has
    a condition, an `unverified` or `min_features` condition out of range,
    or an empty receipt.
    """
    table = load("run")["x-run-mode-rules"]
    labels = table["labels"]
    domains = {key: list(labels[key]) for key in ROUTE_KEYS}
    if set(domains["provider"]) != set(values(pointer(load("common"), "/$defs/provider"))):
        raise ValueError("run-mode provider labels differ from the protocol providers")
    features = [feature["name"] for feature in table["features"]]
    if len(set(features)) != len(features):
        raise ValueError("duplicate run feature")
    for feature in table["features"]:
        # Each clause names its feature, so a copied entry cannot pass for another.
        if set(feature) - {"future"} != FEATURE_KEYS or not all(
            isinstance(feature[key], str) and feature["name"] in feature[key] for key in FEATURE_KEYS
        ):
            raise ValueError(f"run feature {feature.get('name')}: missing or foreign wording")
        future = feature.get("future", {})
        if not isinstance(future, dict) or not set(future) <= set(domains["provider"]) or any(
            not isinstance(text, str) or not text.startswith("Requires a ")
            or feature["name"] not in text or placeholders(text) for text in future.values()
        ):
            raise ValueError("run feature has an invalid future alternative")
    codes = set(values(pointer(load("common"), "/$defs/error_code")))
    ids = [rule["id"] for rule in table["rules"]]
    if len(set(ids)) != len(ids):
        raise ValueError("duplicate run-mode rule id")
    seen = set()
    for index, rule in enumerate(table["rules"]):
        when = rule["when"]
        if not when or set(when) - RULE_CONDITIONS:
            raise ValueError(f"rule {rule['id']}: unknown or empty condition")
        # The same exclusion under a new id would print its reason twice.
        shape = json.dumps(
            {key: sorted(value) if isinstance(value, list) else value for key, value in when.items()}, sort_keys=True,
        ), rule["reason"]
        if shape in seen:
            raise ValueError(f"rule {rule['id']}: repeats an earlier rule")
        seen.add(shape)
        minimum = when.get("min_features", 0)
        if type(minimum) is not int or not 0 <= minimum <= len(features):
            raise ValueError(f"rule {rule['id']}: min_features outside 0..{len(features)}")
        for key in ROUTE_KEYS:
            if not set(when.get(key, [])) <= set(domains[key]):
                raise ValueError(f"rule {rule['id']}: unknown {key}")
        if not set(when.get("features", [])) <= set(features):
            raise ValueError(f"rule {rule['id']}: unknown feature")
        if rule["code"] not in codes or not placeholders(rule["reason"]) <= REASON_FIELDS:
            raise ValueError(f"rule {rule['id']}: unknown code or message field")
        fallback = rule.get("fallback", False)
        # The evaluators read no other condition on a fallback, so none may be written.
        if ("unverified" in when and when["unverified"] is not True) or fallback != ("unverified" in when) or (
            fallback and (set(when) != {"unverified"} or any(not later.get("fallback") for later in table["rules"][index:]))
        ):
            raise ValueError(f"rule {rule['id']}: only trailing fallback rules check evidence, with no other condition")
        # A fallback follows the combination rule, so it never names two features.
        single = len(when.get("features", [])) == 1 or (
            fallback and any(earlier["when"] == {"min_features": 2} for earlier in table["rules"][:index])
        )
        if "subject" in placeholders(rule["reason"]) and not single:
            raise ValueError(f"rule {rule['id']}: a singular subject in a rule that can name several features")
    remedy = table["remedy"]
    settings = remedy["settings"]
    if (
        remedy["fallback_permissions"] not in domains["permissions"]
        or remedy["retention"] not in domains["retention"]
        or any(placeholders(remedy[name]) != fields for name, fields in REMEDY_FIELDS.items())
        or not all(isinstance(clause, str) and placeholders(clause) <= {"permissions"} for clause in settings)
        or set().union(*map(placeholders, settings)) != {"permissions"}
    ):
        raise ValueError("run-mode remedy uses an unknown profile or message field")
    expected_session = 'session="persistent"' if remedy["retention"] in {"persistent", "resume"} else 'session="ephemeral"'
    if [clause for clause in settings if clause.startswith("session=")] != [expected_session] or (
        (remedy["retention"] == "resume") != ("keep resume_session_id" in settings)
    ):
        raise ValueError("run-mode remedy settings contradict retention")
    validation = table["validation_messages"]
    if not isinstance(validation, dict) or set(validation) != set(VALIDATION_FIELDS) or any(
        not isinstance(validation[name], str) or not validation[name].strip()
        or placeholders(validation[name]) != fields for name, fields in VALIDATION_FIELDS.items()
    ):
        raise ValueError("run-mode validation messages are incomplete or use unknown fields")
    validation = {name: validation[name] for name in VALIDATION_FIELDS}
    selectors = table["selector_domains"]
    if set(selectors) != {"permissions", "session", "resume_session_id", "answer_deltas"} or not all(isinstance(value, str) and value for value in selectors.values()):
        raise ValueError("run-mode selector domains are incomplete")
    evidence_file = json.loads(RUN_EVIDENCE.read_text(encoding="utf-8"))
    routes = evidence_file["routes"]
    usage_features = tuple(evidence_file["usage_features"])
    if (set(usage_features) != {"run_usage", "live_usage"}
        or not set(usage_features) <= set(load("common")["x-discovery-features"])):
        raise ValueError("Invalid run usage feature registry")
    keys = set()
    for route in routes:
        if route["feature"] == "approval_policy":
            continue
        key = (route["feature"], *(route[name] for name in ROUTE_KEYS))
        if (
            set(route) != {"feature", *ROUTE_KEYS, "receipt"}
            or route["feature"] not in (*features, "max_turns")
            or any(route[name] not in domains[name] for name in ROUTE_KEYS)
            or not route["receipt"].strip()
            or key in keys
            or (route["feature"] == "max_turns"
                and key != ("max_turns", "claude", "darwin", "workspace_read", "ephemeral"))
        ):
            raise ValueError(f"run evidence row {key} is unknown, duplicated or has no receipt")
        keys.add(key)
    for os_name in domains["os"]:
        actual = {(profile, retention) for feature, provider, os_, profile, retention in keys
                  if (feature, provider, os_) == ("reports", "claude", os_name)}
        if actual and actual != {("prompt_only", retention) for retention in domains["retention"]}:
            raise ValueError("Claude reports require all three prompt_only retention receipts on the same OS")
    configured_keys = set()
    for route in evidence_file.get("configured_routes", []):
        key = (route["feature"], *(route[name] for name in ROUTE_KEYS))
        if (set(route) != {"feature", *ROUTE_KEYS, "receipt", "enabled", "status"}
            or route["feature"] not in ("run_user_cli", "answer_deltas") or route["permissions"] != "user_cli"
            or route["retention"] != "ephemeral" or route["provider"] not in domains["provider"]
            or route["os"] not in domains["os"] or type(route["enabled"]) is not bool
            or route["status"] not in ("PROVISIONAL", "PASS") or not route["receipt"].strip()
            or (route["enabled"] and route["status"] != "PASS") or key in configured_keys):
            raise ValueError("Invalid configured evidence row")
        configured_keys.add(key)
        if route["enabled"]:
            keys.add(key)
    for feature, provider, os_name, permissions, retention in keys:
        if permissions == "user_cli" and feature == "answer_deltas" and (
            "run_user_cli", provider, os_name, permissions, retention
        ) not in keys:
            raise ValueError("Configured deltas require the ordinary configured route")
    for route in evidence_file["usage_routes"]:
        key = (route["feature"], *(route[name] for name in ROUTE_KEYS))
        if (set(route) != {"feature", *ROUTE_KEYS, "receipt"}
            or route["feature"] not in usage_features
            or any(route[name] not in domains[name] for name in ROUTE_KEYS)
            or not route["receipt"].strip() or key in keys
            or (route["permissions"] == "user_cli" and
                ("run_user_cli", *key[1:]) not in keys)):
            raise ValueError("Invalid run usage evidence row")
        keys.add(key)
    order = {name: {value: index for index, value in enumerate(domains[name])} for name in ROUTE_KEYS}
    order["feature"] = {name: index for index, name in enumerate((*features, "run_user_cli", *usage_features, "max_turns"))}
    evidence = sorted(keys, key=lambda key: tuple(
        order[name][value] for name, value in zip(("feature", *ROUTE_KEYS), key)
    ))
    rules = [
        {
            "id": rule["id"],
            **{key: tuple(rule["when"].get(key, ())) for key in (*ROUTE_KEYS, "features")},
            "min_features": rule["when"].get("min_features", 0),
            "fallback": rule.get("fallback", False),
            "code": rule["code"],
            "reason": rule["reason"],
        }
        for rule in table["rules"]
    ]
    return {
        "labels": labels,
        "selectors": selectors,
        "validation_messages": validation,
        "features": [{**{key: feature[key] for key in sorted(FEATURE_KEYS)}, "future": {provider: feature["future"][provider] for provider in domains["provider"] if provider in feature.get("future", {})}} for feature in table["features"]],
        "rules": rules,
        "remedy": {**remedy, "settings": tuple(settings)},
        "evidence": evidence,
        "usage_features": usage_features,
    }


def admission_routes() -> tuple:
    """Independent guard, image, and combined receipts."""
    rows = json.loads(RUN_EVIDENCE.read_text(encoding="utf-8"))["admission_routes"]
    result = {}
    for row in rows:
        key = tuple(row[name] for name in ("feature", *ROUTE_KEYS, "window"))
        feature, provider, os, permissions, retention, window = key
        minimum, receipt = row["minimum"], row["receipt"]
        if (key in result or provider not in ("codex", "claude") or os not in ("darwin", "linux", "win32")
                or (permissions, retention) != ("prompt_only", "ephemeral")
                or (feature == "usage_headroom" and window not in ("session", "weekly"))
                or (feature != "usage_headroom" and (
                    feature not in (("image_input", "usage_headroom_with_images") if provider == "claude"
                                    else ("image_input", "image_generation_with_images")) or window
                ))
                or (minimum is None) != (receipt is None)
                or minimum is not None and (
                    not feature_tables.RELEASE.fullmatch(minimum) or not receipt.strip()
                )):
            raise ValueError(f"Invalid admission route {key}")
        result[key] = None if minimum is None else tuple(map(int, minimum.split(".")))
    return tuple((*key, minimum) for key, minimum in sorted(result.items()))


def app_tools_routes(registry: str) -> tuple:
    """Passing Claude app_tools cells and their minimum stable versions."""
    rows = json.loads(RUN_EVIDENCE.read_text(encoding="utf-8"))[registry]
    result = {}
    for row in rows:
        key = (row["os"], row["arch"])
        minimum = row["minimum"]
        if (key in result or key[0] not in ("darwin", "linux", "win32") or key[1] not in ("x64", "arm64")
                or not feature_tables.RELEASE.fullmatch(minimum)
                or not row["receipt"]):
            raise ValueError(f"invalid app_tools qualification: {key}")
        result[key] = tuple(map(int, minimum.split(".")))
    return tuple((os, arch, version) for (os, arch), version in sorted(result.items()))


def macos_installer_routes() -> tuple:
    """Providers with passing macOS arm64 SDK installer receipts."""
    rows = json.loads(RUN_EVIDENCE.read_text(encoding="utf-8"))["macos_installer_routes"]
    if not isinstance(rows, list):
        raise ValueError("invalid macOS installer qualification list")
    providers = set()
    for row in rows:
        if not isinstance(row, dict) or set(row) != {"provider", "receipt"}:
            raise ValueError("invalid macOS installer qualification record")
        provider, receipt = row["provider"], row["receipt"]
        if (provider not in ("codex", "claude") or provider in providers
                or not isinstance(receipt, str) or not receipt.strip()):
            raise ValueError(f"invalid macOS installer qualification: {provider}")
        providers.add(provider)
    return tuple(sorted(providers))


def policy_evidence() -> tuple:
    """Return enabled policy cells after validating every policy row."""
    return policy_tables()[0]


def policy_tables() -> tuple:
    """Validate enabled cells and closed disabled reasons from the same registry."""
    config = load("run")["x-approval-policy"]
    if any(load(name)["properties"]["approval_policy"].get("enum") != config["values"]
           for name in ("run", "open-session")):
        raise ValueError("Policy selector domains disagree")
    reasons = config["qualified_reasons"]
    if (set(reasons) != {"claude", "codex"} or any(
            not isinstance(values, list) or not values or len(set(values)) != len(values)
            or any(not isinstance(value, str) or not value.strip() for value in values)
            for values in reasons.values())
            or placeholders(config["unavailable_configured"]) != {"provider", "os", "qualified_reason"}):
        raise ValueError("Invalid closed approval policy reasons or message template")
    labels = load("run")["x-run-mode-rules"]["labels"]
    disabled = []
    keys = ("operation", "provider", "os", "mode", "retention", "policy")
    domains = (("run", "interactive"), ("claude", "codex"), ("darwin", "linux", "win32"),
               ("ask", "accept_edits", "plan"), ("ephemeral", "persistent", "resume"),
               tuple(load("run")["x-approval-policy"]["values"]))
    rows = []
    evidence = json.loads(RUN_EVIDENCE.read_text())
    seen = set()
    for row in [*evidence["routes"], *evidence.get("policy_routes", [])]:
        if row["feature"] != "approval_policy":
            continue
        provisional = "enabled" in row or "status" in row
        needs_reason = row.get("enabled") is False and row.get("operation") == "run" and row.get("policy") == "auto_approve"
        if (set(row) != {"feature", "receipt", *keys, *(("enabled", "status") if provisional else ()), *(("qualified_reason",) if needs_reason else ())}
            or not isinstance(row["receipt"], str) or not row["receipt"].strip()
            or any(row[key] not in domain for key, domain in zip(keys, domains))):
            raise ValueError("Invalid approval policy evidence row")
        value = tuple(row[key] for key in keys)
        if value in seen:
            raise ValueError("Duplicate approval policy evidence row")
        seen.add(value)
        if row["operation"] == "interactive" and (
            not provisional or (row["mode"], row["retention"], row["policy"]) != (
                "ask", "ephemeral", "auto_deny"
            )
        ):
            raise ValueError("Interactive policy evidence requires a status and fresh ephemeral ask with auto_deny")
        if provisional:
            if (type(row["enabled"]) is not bool or row["status"] not in ("PROVISIONAL", "PASS")
                or (row["enabled"] and row["status"] != "PASS")):
                raise ValueError("Invalid policy qualification status")
            if not row["enabled"]:
                if needs_reason:
                    reason = row["qualified_reason"]
                    if reason not in reasons[row["provider"]]:
                        raise ValueError("Unknown approval policy qualification reason")
                    message = config["unavailable_configured"].format(
                        provider=labels["provider"][row["provider"]], os=labels["os"][row["os"]], qualified_reason=reason)
                    disabled.append((*value, message))
                continue
        if row["operation"] == "run":
            manual = ("run_user_cli", row["provider"], row["os"], "user_cli", "ephemeral")
            if row["mode"] != "ask" or row["retention"] != "ephemeral" or manual not in run_mode()["evidence"]:
                raise ValueError("Run policy evidence requires a configured manual route (U3)")
        rows.append(value)
    return tuple(sorted(rows)), tuple(sorted(disabled))


def app_server_reserved_names() -> tuple[str, ...]:
    """The app server names that Claude Code keeps for itself."""
    return tuple(load("common")["$defs"]["app_server_name"]["not"]["enum"])


def render_python(data: dict) -> str:
    """The Python module for `data`."""
    return python_writer.render(data, SimpleNamespace(**globals()))


def describe_frames() -> dict:
    """The frame tables of every SDK, from the schemas."""
    return frames_writer.describe(load, sorted(path.name.removesuffix(".schema.json") for path in SCHEMAS.glob("*.schema.json")))


def describe_dispatch() -> dict:
    """The table each frame type takes, from the schemas."""
    return frames_writer.dispatch(load)


def render_frames(_data: dict) -> str:
    """The Python SDK's frame tables."""
    return python_writer.render_frames(describe_frames())


def render_rust(data: dict) -> str:
    """The core's table module for `data`."""
    return rust_writer.render(data, SimpleNamespace(**globals()))


rust_str = rust_writer.rust_str


def render_case_schema(_data: dict) -> str:
    """Use the hello feature manifest for both case schemas' requires vocabulary."""
    features = json.loads(CORE_FEATURES.read_text(encoding="utf-8"))["debug"]
    source = TARGETS["case_schema"].read_text(encoding="utf-8")
    values = ",\n".join("        " + json.dumps(name) for name in features)
    pattern = r'("feature": \{\n      "enum": \[\n).*?(\n      \])'
    result, count = re.subn(pattern, lambda match: match[1] + values + match[2], source, flags=re.S)
    if count != 1:
        raise ValueError("Missing conformance feature vocabulary")
    return result


RENDERERS = {"python": render_python, "python_frames": render_frames, "rust": render_rust, "case_schema": render_case_schema, "rust_exact": lambda _data: rust_writer.render_exact_limits(SimpleNamespace(**globals())),
             "csharp_tables": lambda data: csharp_writer.render_tables(data, SimpleNamespace(**globals())),
             "csharp_frames": lambda _data: csharp_writer.render_frames(describe_frames(), describe_dispatch())}


class ArgumentParser(argparse.ArgumentParser):
    """Format help consistently with the other scripts."""

    def format_help(self) -> str:
        """Place the script summary above the usage line."""
        return f"{__doc__}\nUsage:{super().format_help().removeprefix('usage:')}"


def main(argv: list[str] | None = None) -> int:
    """Write or check the tables and return a CLI exit code."""
    parser = ArgumentParser(prog="gen_protocol_tables.py")
    commands = parser.add_subparsers(dest="command", required=True)
    write = commands.add_parser("write", help="regenerate the tables of every SDK")
    write.add_argument("--dry-run", action="store_true", help="print the files instead of writing them")
    commands.add_parser("check", help="fail when a generated table differs from the schemas")
    args = parser.parse_args(argv)
    data = tables()
    stale = []
    for sdk, target in TARGETS.items():
        text = RENDERERS[sdk](data)
        if args.command == "check":
            current = target.read_text(encoding="utf-8") if target.exists() else None
            if current != text:
                stale.append(target.relative_to(ROOT).as_posix())
        elif args.dry_run:
            print(f"# {target.relative_to(ROOT).as_posix()}\n{text}")
        else:
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text, encoding="utf-8", newline="\n")
    if stale:
        print(f"Stale generated tables: {', '.join(stale)}. Run gen_protocol_tables.py write.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
