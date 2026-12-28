"""The annotations the protocol schemas may carry. A misspelled name or value is
refused, so it cannot drop a rule from the generated tables."""


def _flag(value: object) -> bool:
    return isinstance(value, bool)


def _one_of(*values: object):
    return lambda value: value in values


def _is(kind: type):
    return lambda value: isinstance(value, kind)


# What the frame tables read, each with the values it takes.
FRAME_ANNOTATIONS = {
    "x-integer": _one_of("whole", "token", "unsigned"),
    "x-payload": _one_of("json", "exact", "plain"),
    "x-check": _one_of("display_path", "executable_path", "is_nonempty_str", "is_protocol_token", "is_str",
                       "prompt_text", "text_map"),
    "x-unique": _flag, "x-unique-items": _flag, "x-distinct": _flag, "x-closed": _flag,
    "x-forbidden": _one_of(True),
    "x-max-bytes": _is(str), "x-frame": _is(dict), "x-codes": _is(dict), "x-inventory": _is(dict),
    "x-names": _is(list), "x-table": lambda value: value is None or isinstance(value, str),
}
# Read by the other tables and writers, which hold their own checks of the values.
OTHER_ANNOTATIONS = frozenset("""
    x-address x-app-profile x-approval-policy x-auth-caller-terminal x-auth-device-timeout-hint x-auth-logout
    x-auth-messages x-auth-status x-auth-timeout-hints x-chat-check x-configured-run x-discovery-features
    x-discovery-scopes x-droppable x-install-sources x-limits x-native-tool-rules x-opt-in
    x-persistent-session-commands x-run-check x-run-mode-rules x-run-status x-sign-in-kinds x-status-of-code
    x-tool-data
""".split())


def check(node: object, where: str) -> None:
    """Refuse an unknown annotation, or an unknown value of a frame annotation, anywhere in `node`."""
    if isinstance(node, list):
        for index, item in enumerate(node):
            check(item, f"{where}/{index}")
    if not isinstance(node, dict):
        return
    for name, value in node.items():
        if name.startswith("x-"):
            if name in OTHER_ANNOTATIONS:
                continue
            if name not in FRAME_ANNOTATIONS:
                raise ValueError(f"unknown annotation {name} at {where}")
            if not FRAME_ANNOTATIONS[name](value):
                raise ValueError(f"unknown value of {name} at {where}: {value!r}")
        check(value, f"{where}/{name}")
