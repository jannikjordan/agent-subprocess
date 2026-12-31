"""The frames the description is compared on: every protocol frame the shared
conformance files and the protocol pages hold, and systematic changes of each.

The changes read the schemas, never the description, so a limit or a value the
description lost is still tried.
"""

import json
import re
from functools import lru_cache

from _repository import REPOSITORY, SCHEMA_DIR

# The schema of each frame the core sends and of each session command.
SCHEMA_OF_TYPE = {
    "hello": "hello", "event": "event", "finished": "finished", "status": "status",
    "checked": "checked", "session_event": "session-event", "commands_done": "commands-done",
    "auth_event": "auth-event", "local_only": "local-only",
    **dict.fromkeys(("send", "approval_reply", "interrupt", "set_mode", "set_title", "compact", "close"), "session-command"),
}
# Above this length a limit is tried at one place only, not in every frame.
LARGE = 5000


_INSTALL = {"operation_id": "o1", "provider": "codex"}
_ARTIFACT = {"executable": "/opt/codex", "version": "codex-cli 1.2.3"}
_ROW = {"name": "text", "available": True, "code": None, "message": None, "minimum_version": None,
        "deferred_checks": [], "reason": None, "remedy": None, "live_verified": None, "eligible_native_tools": []}
_FUNCTION = {"name": "remote_control", "state": "closed_by_switch", "reason": "r"}
_ANSWER = {"type": "local_only", "id": "q1", "on": True, "source": "client", "error": None, "functions": [_FUNCTION]}
# Frames of the tables that no shared file holds.
EXTRA_FRAMES = [
    _ANSWER,
    {**_ANSWER, "on": False, "source": None, "error": {"code": "local_only_required", "message": "m"}},
    {"type": "status", "id": "run1", "refusal": None, "features": [_ROW]},
    {"type": "status", "id": "run1", "features": [], "refusal": {
        "raise_as": "setting", "code": "unsupported_setting", "message": "Refused.", "reason": None, "tool": None,
        "remedy": None}},
    {"type": "finished", "install_cli": {**_INSTALL, "outcome": "installed", "destination": _ARTIFACT,
                                          "selected": _ARTIFACT}},
    {"type": "finished", "install_cli": {
        **_INSTALL, "outcome": "error", "remedy": "manual_install",
        "setup_url": "https://developers.openai.com/codex/cli/",
        "error": {"code": "installer_unavailable", "message": "Outcome.", "reason": "unsafe_home"}}},
]


# One frame for each conditional branch that the shared files leave out.
_ERRORS = [{"code": code, "message": "m", **details} for code, details in (
    ("quota_exceeded", {"tool": "image_generation", "reason": "r", "remedy": "r", "resets_at": "2026-01-01T00:00:00Z"}),
    ("unsupported_setting", {"reason": "workspace_untrusted"}), ("provider_error", {"reason": "app_server_lost"}),
    ("limit_unsupported", {"remedy": "r"}), ("quota_exceeded", {"resets_at": "2026-01-01T00:00:00Z"}),
    ("image_generation_failed", {"tool": "image_generation", "reason": "r", "remedy": "r"}))]
_RUN = {"run_id": "run1", "provider": "codex", "status": "failed", "text": None}
_SESSION = {"session_ref": "s1", "provider": "codex", "status": "failed", "native_session_id": None}
_ENTRY = {"provider": "codex", "executable": None, "version": None, "compatible": False, "auth_status": "unknown",
          "plan": None, "limits": [], "usage_status": "not_requested", "error": None}
_EVENT = {"type": "event", "run_id": "run1", "provider": "codex", "sequence": 1}
_DONE = {**_RUN, "status": "succeeded", "text": "a", "error": None}
_WINDOWS = [{"kind": kind, "used_percent": 1, "resets_at": "2026-01-01T00:00:00Z", "window_minutes": minutes}
            for kind, minutes in (("session", 300), ("weekly", 10080))]
# Results that one rule alone refuses, or that reach a rule the others do not.
_RESULTS = [
    {**_DONE, "usage_readings": _WINDOWS},
    {**_DONE, "error": _ERRORS[1]},
    {**_DONE, "image_cleanup_error": {"code": "image_cleanup_failed", "reason": "private_residue"}},
    {**_RUN, "auth_source": "subscription", "error": {"code": "image_cleanup_failed", "message": "m"},
     "image_cleanup_error": {"code": "image_cleanup_failed", "reason": "private_residue"}},
    {**_RUN, "provider": "claude", "error": {"code": "limit_turns", "message": "m"}, "limits_hit": ["max_turns"],
     "partial_text": "a"},
    {**_RUN, "provider": "claude", "error": {**_ERRORS[1], "tool": "web_search", "remedy": "r"}},
    {**_DONE, "usage_readings": _WINDOWS[1:]},
    {**_DONE, "usage_readings": _WINDOWS[:1] * 2},
    {**_DONE, "artifacts": [{"path": "/work/a.png", "media_type": "image/png", "byte_count": 1}],
     "tool_inventory": {"native_tools": ["a"], "mcp_servers": [
         {"name": "a", "status": "ready", "source": None, "tools": ["b"]}]}},
    {**_RUN, "error": _ERRORS[1], "usage_summary": dict.fromkeys((
        "input_tokens", "cached_input_tokens", "cache_write_input_tokens", "output_tokens", "reasoning_tokens",
        "turns", "tool_calls"))},
]
EXTRA_FRAMES += [
    *({"type": "finished", "result": result} for result in _RESULTS),
    *({"type": "finished", "result": {**_RUN, "error": error}} for error in _ERRORS),
    {"type": "finished", "result": {**_RUN, "error": _ERRORS[1], "usage_summary": {"input_tokens": 1, "turns": 1}}},
    *({"type": "finished", "providers": [{**_ENTRY, "model_catalog_error": error},
                                         {**_ENTRY, "provider": "claude"}]} for error in _ERRORS),
    *({"type": "finished", "session": {**_SESSION, "error": {"code": code, "message": "m", "reason": reason, **more}}}
      for code, reason, more in (
          ("unsupported_setting", "configured", {"tool": "web_search", "remedy": "r"}),
          ("provider_error", "app_server_lost", {}), ("cancelled", "event_backlog_full", {}),
          ("permission_denied", "unrestricted_ack_required", {}), ("invalid_request", "invalid", {}))),
    {**_EVENT, "kind": "app_tool", "app_tool": {"name": "a", "call_id": "c", "phase": "result", "is_error": True}},
    {**_EVENT, "kind": "app_tool", "app_tool": {"name": "a", "server": "s", "call_id": "c", "phase": "call"}},
    {**_EVENT, "kind": "tool_inventory", "tool_inventory": {"native_tools": None, "mcp_servers": [{"name": "a", "status": "ready", "source": None, "tools": ["b"]}]}},
    {**_EVENT, "kind": "usage", "usage_summary": {"turns": 1}},
    {**_EVENT, "kind": "started", "activity": "working"},
]
_SETUP = "https://developers.openai.com/codex/cli/"
_UNAVAILABLE = {"code": "installer_unavailable", "message": "m", "reason": "custom_executable"}
# The installer and update outcomes the shared files leave out.
_OPERATIONS = [
    *(("cli_update", {"action": "check", "outcome": "error", "remedy": "update_override", "setup_url": _SETUP,
                      "error": _UNAVAILABLE, "provider": provider}) for provider in ("codex", "claude")),
    ("cli_update", {"outcome": "error", "error": {"code": "invalid_request", "message": "m"}}),
    ("install_cli", {"outcome": "error", "remedy": "update_override", "setup_url": _SETUP, "error": _UNAVAILABLE}),
    ("install_cli", {"outcome": "error", "remedy": "use_verified_executable", "destination": _ARTIFACT,
                     "error": {"code": "installer_selection_mismatch", "message": "m"}}),
    ("install_cli", {"outcome": "error", "error": {"code": "cancelled", "message": "m"}}),
]
EXTRA_FRAMES += [{"type": "finished", name: {**_INSTALL, **result}} for name, result in _OPERATIONS]
_MODEL = {"id": "a", "model": "a", "display_name": "A", "effort_levels": ["low"], "context_window": 1,
          "aliases": ["b"]}
EXTRA_FRAMES.append({"type": "finished", "providers": [{**_ENTRY, "models": [_MODEL]},
                                                       {**_ENTRY, "provider": "claude"}]})
_TURN = {"type": "session_event", "session_ref": "s1", "provider": "codex", "sequence": 1}
_BACKLOG = {"code": "cancelled", "message": "m", "reason": "event_backlog_full"}
_CONFIGURED = {"code": "unsupported_setting", "message": "m", "reason": "configured", "tool": "web_search",
               "remedy": "r"}
for _error in (_BACKLOG, _CONFIGURED):
    EXTRA_FRAMES += [
        {**_TURN, "kind": "turn_finished", "turn_id": "t1", "data": {"outcome": "failed", "error": _error}},
        {**_TURN, "kind": "command_result", "turn_id": None,
         "data": {"command_id": "c1", "outcome": "rejected", "error": _error}},
    ]
EXTRA_FRAMES.append({**_TURN, "kind": "approval_request", "turn_id": "t1", "data": {
    "request_id": "a1", "kind": "command", "decisions": ["accept", "cancel"], "preview_complete": True,
    "action": {"command": "ls", "cwd": "/w"}, "policy_decision": None}})
EXTRA_FRAMES.append({**_TURN, "kind": "agents_finished", "turn_id": "t1", "data": {"complete": True}})
EXTRA_FRAMES.append({**_TURN, "kind": "context", "turn_id": None, "data": {"used_tokens": 1, "window_tokens": None}})
EXTRA_FRAMES.append({**_TURN, "kind": "compaction", "turn_id": "t1", "data": {
    "status": "failed", "trigger": None, "message": "m"}})
EXTRA_FRAMES.append({**_TURN, "kind": "agent_update", "turn_id": "t1", "data": {
    "agent_id": "g1-1", "parent_agent_id": None, "execution": 1, "state": "completed", "task": "do", "result": "done",
    "truncated": False}})
_STATE = {"stored": "absent", "effective": "undecided", "inherited_from": "/work"}
_TRUST = {"operation_id": "o1", "provider": "codex", "mutation_state": "verified_unchanged",
          "helper_state": "stopped"}
_REPORT = {"workspace": "/work", "profile": "/work", "disposition": "inspected", "prior": _STATE, "current": _STATE}
_STOPPED = {"code": "timeout", "reason": "workspace_trust_timeout", "message": "m", "effective_root": "/work"}
EXTRA_FRAMES += [{"type": "finished", "workspace_trust": {**_TRUST, **result}} for result in (
    {"outcome": "success", "report": _REPORT}, {"outcome": "error", "error": _STOPPED})]


_SIGN_IN = {"auth_id": "a1", "provider": "codex", "action": "sign_in"}
_AUTH_DONE = {**_SIGN_IN, "outcome": "succeeded", "status": "signed_in_eligible", "plan": "plus", "error": None,
              "cancellation": None}
EXTRA_FRAMES += [
    *({"type": "auth_event", **_SIGN_IN, "sequence": 1 if kind == "started" else 2, "kind": kind, "data": data}
      for kind, data in (
          ("started", {}), ("terminal_started", {}),
          ("browser_challenge", {"url": "https://auth.openai.com/oauth/authorize?a=b"}),
          ("device_challenge", {"url": "https://auth.openai.com/codex/device", "code": "ABCD-1234"}))),
    {"type": "auth_event", **_SIGN_IN, "provider": "claude", "sequence": 2, "kind": "gui_started", "data": {}},
    *({"type": "auth_event", **_SIGN_IN, "provider": "claude", "sequence": 2, "kind": kind, "data": data}
      for kind, data in (("code_challenge", {"url": "https://claude.ai/oauth/authorize?z-a"}),
                         ("code_answer", {"error_code": None, "message": None}))),
    *({"type": "finished", "auth": {**_AUTH_DONE, **changed}} for changed in (
        {}, {"action": "sign_out", "status": "signed_out", "plan": None},
        {"action": "status", "status": "unknown", "plan": None},
        *({"outcome": outcome, "status": "unknown", "plan": None, "cancellation": "accepted",
           "error": {"code": code, "message": "m"}} for outcome, code in (
              ("failed", "auth_flow_failed"), ("cancelled", "cancelled"), ("timed_out", "timeout"))))),
]


def _strings(value: object):
    """Every string of a parsed file, which may hold a frame as JSON text."""
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from _strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from _strings(item)


def _objects(value: object):
    if isinstance(value, dict):
        yield value
        for item in value.values():
            yield from _objects(item)
    elif isinstance(value, list):
        for item in value:
            yield from _objects(item)


def _parsed(text: str) -> object:
    try:
        return json.loads(text)
    except (ValueError, RecursionError):
        return None


def _wrapped(found: dict):
    """The frame of a fixture that holds only a result."""
    if "action" in found and "outcome" in found:
        result = {"operation_id": "o1", "provider": "codex", **found}
        yield {"type": "finished", "cli_update": result}
    if "mutation_state" in found and "helper_state" in found:
        result = {"operation_id": "o1", "provider": "codex", **found}
        yield {"type": "finished", "workspace_trust": result}


def _values(path):
    # The runners put a real directory where a file says `{cwd}` or `$cwd`.
    text = path.read_text("utf-8").replace("{cwd}", "/work").replace("$cwd", "/work").replace("{run_id}", "run1")
    if path.suffix == ".md":
        return [_parsed(line) for block in re.findall(r"```jsonl\n(.*?)```", text, re.S)
                for line in block.splitlines()]
    return [_parsed(text)]


def _sendable(frame: dict) -> bool:
    """Whether the frame is JSON a validator can read: no infinite number, no lone surrogate."""
    try:
        json.dumps(frame, allow_nan=False, ensure_ascii=False).encode("utf-8")
    except (ValueError, RecursionError):
        return False
    return True


# The members whose value picks the rules of a frame.
DISCRIMINATORS = {"type", "kind", "status", "outcome", "action", "reason", "phase", "preview_complete", "code"}


def _shape(value: object, path: tuple = ()):
    """The members of a frame with their types, and the values of the discriminators."""
    if isinstance(value, dict):
        for name, item in value.items():
            yield from _shape(item, (*path, name))
    elif isinstance(value, list):
        for item in value:
            yield from _shape(item, (*path, "*"))
    named = path and path[-1] in DISCRIMINATORS and not isinstance(value, (dict, list))
    yield path, type(value).__name__, value if named else None


def seeds(frames: list[dict]) -> list[dict]:
    """One frame of each shape: the changes of a second one would try the same."""
    found = {}
    for frame in frames:
        found.setdefault(frozenset(_shape(frame)), frame)
    return list(found.values())


def shared_frames() -> list[dict]:
    """The extra frames, then every distinct frame of the shared files in file order.
    The extra ones come first, so that they seed the changes of their shape."""
    paths = sorted((REPOSITORY / "tests" / "conformance").rglob("*.json"))
    paths += sorted((REPOSITORY / "docs" / "protocol").glob("*.md"))
    frames = {}
    for path in paths:
        for value in _values(path):
            candidates = list(_objects(value))
            for text in _strings(value):
                if text.startswith("{") and len(text) < LARGE:
                    candidates += _objects(_parsed(text))
            for found in candidates:
                for frame in (found, *_wrapped(found)):
                    if isinstance(frame.get("type"), str) and frame["type"] in SCHEMA_OF_TYPE:
                        frames.setdefault(json.dumps(frame, sort_keys=True), frame)
    return EXTRA_FRAMES + [frame for frame in frames.values() if _sendable(frame)]


@lru_cache(maxsize=None)
def _schema(stem: str) -> dict:
    return json.loads((SCHEMA_DIR / f"{stem}.schema.json").read_text("utf-8"))


def _expand(stem: str, node: object, seen: tuple = ()):
    """`node` and every schema that applies to the same value, whatever the condition."""
    if not isinstance(node, dict):
        return
    yield stem, node
    if "$ref" in node:
        target, _, path = node["$ref"].partition("#")
        other = target.removesuffix(".schema.json") or stem
        found = _schema(other)
        for part in path.strip("/").split("/") if path else ():
            found = found[int(part)] if isinstance(found, list) else found[part]
        if (other, path) not in seen:
            yield from _expand(other, found, (*seen, (other, path)))
    for key in ("allOf", "anyOf", "oneOf"):
        for child in node.get(key, ()):
            yield from _expand(stem, child, seen)
    for key in ("if", "then", "else", "not", "x-frame"):
        yield from _expand(stem, node.get(key), seen)


def _below(nodes: list, key) -> list:
    """The schemas of one member or item of a value that `nodes` apply to."""
    found = []
    for stem, node in nodes:
        if isinstance(key, str):
            children = [node.get("properties", {}).get(key), node.get("additionalProperties")]
        else:
            prefix = node.get("prefixItems", [])
            children = [node.get("items"), node.get("contains"), prefix[key] if key < len(prefix) else None]
        for child in children:
            found += _expand(stem, child)
    return found


def root(frame: dict) -> list:
    """The schemas of one frame; of `finished`, the branches of the members it has."""
    stem = SCHEMA_OF_TYPE[frame["type"]]
    node = _schema(stem)
    if stem == "finished":
        node = {"anyOf": [branch for branch in node["oneOf"] if set(branch["required"]) - {"type"} & frame.keys()]}
    return list(_expand(stem, node))


def stated_names(nodes: list) -> set:
    """The member names the schemas know for one object, those a branch forbids included."""
    names = set()
    for _, node in nodes:
        names |= node.get("properties", {}).keys()
        forbidding = node.get("not", {})
        for rule in (forbidding, *forbidding.get("anyOf", ())):
            names |= set(rule.get("required", ()))
    return names


def closed(nodes: list) -> bool:
    """Whether the schemas of one object refuse a member they do not know."""
    said = [node["x-closed"] for _, node in nodes if "x-closed" in node]
    return all(said) if said else any(node.get("additionalProperties") is False for _, node in nodes)


def unique_members(value: object, nodes: list, path: tuple = (), items: bool = False):
    """The path of each member that the schemas annotate as written once."""
    if isinstance(value, dict):
        whole = items or any(node.get("x-unique") for _, node in nodes)
        for name, item in value.items():
            below = _below(nodes, name)
            stated = any(name in node.get("properties", {}) for _, node in nodes)
            if stated and (whole or any(node.get("x-unique") for _, node in below)):
                yield (*path, name)
            yield from unique_members(item, below, (*path, name), any(node.get("x-unique-items") for _, node in below))
    elif isinstance(value, list):
        for index, item in enumerate(value):
            yield from unique_members(item, _below(nodes, index), (*path, index), items)


def pruned(value: object, nodes: list) -> object:
    """`value` without the members that no schema knows, where an open object may ignore them."""
    if isinstance(value, dict):
        names = stated_names(nodes)
        kept = not names or closed(nodes)
        return {name: pruned(item, _below(nodes, name)) for name, item in value.items() if kept or name in names}
    if isinstance(value, list):
        return [pruned(item, _below(nodes, index)) for index, item in enumerate(value)]
    return value


def _facts(nodes: list) -> tuple[list, list, list]:
    """(values named, limits, member names) the schemas state for one value."""
    values, limits, names = [], [], []
    for _, node in nodes:
        values += node.get("enum", [])
        values += [node["const"]] if "const" in node else []
        limits += [(key, node[key]) for key in ("minLength", "maxLength", "minItems", "maxItems", "minimum", "maximum")
                   if key in node]
        if "x-max-bytes" in node:
            limit = _schema("common")["x-limits"][node["x-max-bytes"]]
            limits.append(("maxBytes", limit))
        names += [*node.get("properties", {}), *node.get("required", [])]
    return values, limits, list(dict.fromkeys(names))


def _other_types(value: object) -> list:
    others = ["7", 7, 1.5, True, [], {}, None]
    return [other for other in others if type(other) is not type(value)]


def _text_changes(value: str) -> list:
    return ["", "zzz unknown!", value + "\n", "x" * 129, "a\u0000b", "review:r1", "/abs", "rel", "1.2.3",
            "workspace"]


def _limit_changes(value: object, limits: list) -> list:
    changes = []
    for key, limit in limits:
        if isinstance(value, str) and key in ("minLength", "maxLength", "maxBytes"):
            changes += [(key, limit, "x" * max(0, limit - 1 if key == "minLength" else limit + 1))]
            if key == "maxBytes" or key == "maxLength":
                changes += [(key, limit, "é" * (limit // 2 + 1))]
        elif isinstance(value, list) and key in ("minItems", "maxItems"):
            items = value or ["a"]
            size = max(0, limit - 1) if key == "minItems" else limit + 1
            changes += [(key, limit, (items * (size // len(items) + 1))[:size])]
        elif type(value) in (int, float) and key in ("minimum", "maximum"):
            past = limit - 1 if key == "minimum" else max(limit + 1, limit * 2)
            changes += [(key, limit, past), (key, limit, limit)]
    return changes


class Changes:
    """Each changed copy of the frames, as (change, path, frame)."""

    def __init__(self, frames: list[dict]):
        self.frames = seeds(frames)
        self.samples: dict[tuple, list] = {}
        self.large: set = set()
        for frame in frames:
            for found in _objects(frame):
                for name, item in found.items():
                    known = self.samples.setdefault((name, type(item)), [])
                    if item not in known and len(known) < 2 and len(json.dumps(item)) < 500:
                        known.append(item)

    def __iter__(self):
        for frame in self.frames:
            stem = SCHEMA_OF_TYPE[frame["type"]]
            nodes = list(_expand(stem, _schema(stem)))  # every branch, so another frame's members are tried too
            yield from ((change, path, changed) for change, path, changed in self._walk(frame, nodes, ()))

    def _walk(self, value: object, nodes: list, path: tuple):
        """The changed copies of `value`, each as (change, path, value)."""
        values, limits, names = _facts(nodes)
        for other in _other_types(value):
            yield ("type", path, other)
        for named in [*values, *([not value] if isinstance(value, bool) else [])]:
            if named != value or type(named) is not type(value):
                yield ("value", path, named)
        if isinstance(value, str):
            yield from (("text", path, other) for other in _text_changes(value) if other != value)
        if type(value) is int:
            yield from (("number", path, other) for other in (float(value), -1, 2**70))
        for key, limit, other in _limit_changes(value, limits):
            place = (tuple("*" if isinstance(part, int) else part for part in path), key, limit)
            if limit <= LARGE or place not in self.large:
                self.large.add(place)
                yield ("limit", path, other)
        if isinstance(value, dict):
            yield from self._members(value, nodes, path, names)
        if isinstance(value, list):
            yield from self._items(value, nodes, path, values)

    def _members(self, value: dict, nodes: list, path: tuple, names: list):
        yield ("unknown member", path, {**value, "x_unknown": 1})
        for name, item in value.items():
            yield ("removed", (*path, name), {key: other for key, other in value.items() if key != name})
            for change, place, other in self._walk(item, _below(nodes, name), (*path, name)):
                yield (change, place, {**value, name: other})
        for name in names:
            if name not in value:
                below = _below(nodes, name)
                named = _facts(below)[0][:2]
                samples = [sample for key, found in self.samples.items() if key[0] == name for sample in found]
                for sample in [*named, *samples, None, "a", 1, True, {}, []]:
                    yield ("added", (*path, name), {**value, name: sample})

    def _items(self, value: list, nodes: list, path: tuple, values: list):
        if value:
            yield ("repeated", path, [*value, value[0]])
            yield ("reversed", path, value[::-1])
        named = _facts(_below(nodes, 0))[0]
        yield from (("item", path, [*value, other]) for other in named if other not in value)
        for index, item in enumerate(value[:3]):
            for change, place, other in self._walk(item, _below(nodes, index), (*path, index)):
                yield (change, place, [*value[:index], other, *value[index + 1:]])
