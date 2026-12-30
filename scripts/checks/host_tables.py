"""The generated tables of sign-in and installation, a part of `gen_protocol_tables.py`.

Each function takes the generator's schema reader, so there is one of each.
"""

import re

# A character class of ASCII letters, digits and some punctuation, and nothing after it.
# Not `$`, which lets Python read past a final line break.
_CODE_PATTERN = re.compile(r"\^\[A-Za-z0-9([^\]\\^]*)\]\*\(\?!\[\\s\\S\]\)")

# Table name, schema file and JSON pointer, as in the generator's ENUMS.
AUTH_ENUMS = (
    ("AUTH_METHODS", "auth", "/$defs/method"),
    ("AUTH_STATES", "auth", "/$defs/state"),
    ("AUTH_OUTCOMES", "auth", "/$defs/outcome"),
    ("AUTH_CANCELLATIONS", "auth", "/$defs/cancellation"),
    ("AUTH_PLANS", "auth", "/$defs/plan"),
    ("AUTH_ERROR_CODES", "auth", "/$defs/error_code"),
    ("AUTH_FEATURES", "auth", "/$defs/feature"),
)
# Read by the core and the C# tables only.
NOT_IN_PYTHON = ("AUTH_STATES", "AUTH_OUTCOMES", "AUTH_CANCELLATIONS", "AUTH_PLANS", "AUTH_ERROR_CODES")


def timeout_hints(load, pointer) -> tuple:
    """(provider, method, hint, requires GUI progress) of each sign-in route whose timeout says what to try."""
    auth = load("auth")
    return tuple((provider, method, pointer(auth, path), progress)
                 for provider, method, path, progress in auth["x-auth-timeout-hints"])


def sign_in_kinds(load) -> dict:
    """The event kind of the challenge that each sign-in method answers with."""
    return load("auth-event")["x-sign-in-kinds"]


def event_kinds(load) -> dict:
    """The kinds of event each sign-in method may send: its own challenge and the kinds that are
    no method's challenge. None is an operation without a method, which has only the latter."""
    kinds = sign_in_kinds(load)
    events = dict.fromkeys(frame["properties"]["kind"]["const"] for frame in load("auth-event")["oneOf"])
    methods = load("auth")["$defs"]["method"]["enum"]
    challenges = set(kinds.values())
    if set(kinds) != set(methods) or not challenges <= events.keys() or len(challenges) != len(kinds):
        raise ValueError("x-sign-in-kinds must name a distinct event kind of each sign-in method")
    progress = tuple(kind for kind in events if kind not in challenges)
    return {None: progress, **{method: (*progress, kinds[method]) for method in methods}}


def timeout_codes(load) -> tuple:
    """The error codes of a sign-in that carry the route's timeout hint."""
    auth = load("auth")
    code = auth["x-auth-timeout-code"]
    if code not in auth["$defs"]["error_code"]["enum"]:
        raise ValueError(f"x-auth-timeout-code is no sign-in error code: {code}")
    return (code,)


def gui_progress(load) -> dict:
    """The route and sequence of the native GUI start event."""
    kinds = sign_in_kinds(load)
    (event,) = [frame["properties"] for frame in load("auth-event")["oneOf"]
                if frame["properties"]["kind"]["const"] == kinds["gui"]]
    return {(event["provider"]["const"], "gui"): event["sequence"]["const"]}


def _transport_facts(load) -> list[str]:
    """How an SDK ends the core of a sign-in operation."""
    auth = load("auth")
    facts = auth.get("x-auth-transport")
    keys = {"kill_core_at_expiry", "trace_frames", "unverifiable_cleanup_routes"}
    if not isinstance(facts, dict) or facts.keys() != keys:
        raise ValueError(f"x-auth-transport must contain exactly {sorted(keys)}; got {facts!r}")
    for key in ("kill_core_at_expiry", "trace_frames"):
        if not isinstance(facts[key], bool):
            raise ValueError(f"x-auth-transport {key} must be a boolean")
    routes = facts["unverifiable_cleanup_routes"]
    if not isinstance(routes, list) or not routes:
        raise ValueError("x-auth-transport unverifiable_cleanup_routes must be a nonempty list")
    providers = load("common")["$defs"]["provider"]["enum"]
    methods = auth["$defs"]["method"]["enum"]
    unverifiable = {}
    for route in routes:
        if (not isinstance(route, list) or len(route) != 2
                or route[0] not in providers or route[1] not in methods):
            raise ValueError(f"x-auth-transport unverifiable_cleanup_routes has an unknown route: {route!r}")
        pair = tuple(route)
        if pair in unverifiable:
            raise ValueError(f"x-auth-transport unverifiable_cleanup_routes has a duplicate route: {route!r}")
        unverifiable[pair] = True
    return [
        "# Whether a sign-in's core is killed at watchdog expiry, and whether its frames may be traced.",
        f"AUTH_KILL_CORE_AT_EXPIRY = {facts['kill_core_at_expiry']!r}",
        f"AUTH_TRACE_FRAMES = {facts['trace_frames']!r}",
        "# (provider, sign-in method) of each route whose cleanup no result of the SDK can verify.",
        f"AUTH_UNVERIFIABLE_CLEANUP = {unverifiable!r}",
    ]


def addresses(load) -> tuple[dict, dict]:
    """The constraints of the browser and the device sign-in address, from the event frame."""
    frames = {
        frame["properties"]["kind"]["const"]: frame["properties"]["data"].get("properties", {})
        for frame in load("auth-event")["oneOf"]
    }
    url, device = frames["browser_challenge"]["url"], frames["device_challenge"]
    code = device["code"]
    return (
        {**url["x-address"], "max_length": url["maxLength"]},
        {"url": device["url"]["const"], "code_min": code["minLength"], "code_max": code["maxLength"],
         "code_punctuation": _device_code_punctuation(load)},
    )


def code_sign_in(load) -> dict:
    """The addresses, code format and CLI sentences of the sign-in with link and code."""
    schema = load("auth-event")
    (address,) = [frame["properties"]["data"]["properties"]["url"] for frame in schema["oneOf"]
                  if frame["properties"]["kind"]["const"] == "code_challenge"]
    messages = load("auth")["x-auth-messages"]
    (answers,) = [rule["then"]["properties"]["data"]["oneOf"] for rule in schema["allOf"]]
    refusals = answers[1]["properties"]["message"]["enum"]
    if set(refusals) != {messages["code_format"], messages["code_not_awaited"]}:
        raise ValueError(f"the code_answer frame and x-auth-messages word the refusals differently: {refusals}")
    frame = load("auth")["$defs"]["code_frame"]
    return {**address["x-address"], "max_length": address["maxLength"], "code": frame["x-code"],
            "output": frame["x-cli-output"]}


def _device_code_punctuation(load) -> str:
    """The punctuation a device code may hold, read from the pattern of the event frame."""
    frames = [frame["properties"]["data"].get("properties", {}) for frame in load("auth-event")["oneOf"]]
    (pattern,) = [data["code"]["pattern"] for data in frames if "code" in data]
    found = _CODE_PATTERN.fullmatch(pattern)
    if found is None:
        raise ValueError(f"the device code pattern {pattern!r} has another shape than the core can check")
    return found[1]


def _install_sources(load, pointer) -> dict:
    """The setup page and installer scripts of each provider, each URL defined once."""
    schema = load("install-cli")
    return {
        provider: {name: pointer(schema, node["$ref"][1:])["const"] for name, node in entry.items()}
        for provider, entry in schema["x-install-sources"].items()
    }


def _installer_codes(load) -> dict:
    """The codes and reasons a failed install or update can name, for the core's tests."""
    definitions = load("install-cli")["$defs"]
    update = []
    for case in load("cli-update")["$defs"]["result"]["oneOf"]:
        code = case["properties"].get("error", {}).get("properties", {}).get("code", {})
        update += code.get("enum", [code["const"]] if "const" in code else [])
    return {
        "INSTALL_ERROR_CODES": definitions["result"]["properties"]["error"]["properties"]["code"]["enum"],
        "INSTALL_REASONS": definitions["reason"]["enum"],
        "UPDATE_ERROR_CODES": list(dict.fromkeys(update)),
    }


def _frozen(members: list) -> str:
    """A frozenset literal that is written the same way every time."""
    return f"frozenset({{{', '.join(map(repr, sorted(members)))}}})"


def _member_lines(load) -> list[str]:
    """The sign-in events of each method, and the members an installer answer may name."""
    definitions = load("install-cli")["$defs"]
    remedies = definitions["result"]["properties"]["remedy"]["enum"]
    return [
        f"AUTH_EVENT_KINDS = {event_kinds(load)!r}",
        f"INSTALL_AVAILABILITY_MEMBERS = {_frozen(definitions['availability']['required'])}",
        f"INSTALL_CODES = {_frozen(definitions['result']['properties']['error']['properties']['code']['enum'])}",
        f"INSTALL_REASONS = {_frozen(definitions['reason']['enum'])}",
        f"INSTALL_REMEDIES = {_frozen(remedies)}",
    ]


def python_lines(load, pointer) -> list[str]:
    """What an SDK needs before a core runs, or after it died, and to check an installer answer."""
    terminal = load("auth")["x-auth-caller-terminal"]
    hints = {(provider, method): hint for provider, method, hint, _ in timeout_hints(load, pointer)}
    progress = {(provider, method): required for provider, method, _, required in timeout_hints(load, pointer)}
    sources = {
        name: ((entry["unix"], entry["windows"]), entry["setup"])
        for name, entry in _install_sources(load, pointer).items()
    }
    routes = ", ".join(repr(tuple(route)) for route in terminal["routes"])
    browser, device = addresses(load)
    return [
        "# What a sign-in address must look like before an app may show or open it.",
        f"AUTH_BROWSER_ADDRESS = {browser!r}",
        f"AUTH_DEVICE_ADDRESS = {device!r}",
        "# (provider, sign-in method) of each route that runs in the caller's terminal.",
        f"AUTH_TERMINAL_ROUTES = frozenset(({routes},))",
        f"AUTH_NO_CONSOLE = {terminal['no_windows_console']!r}",
        f"AUTH_TIMEOUT_HINTS = {hints!r}",
        f"AUTH_TIMEOUT_REQUIRES_GUI = {progress!r}",
        f"AUTH_TIMEOUT_CODES = {timeout_codes(load)!r}",
        f"AUTH_GUI_PROGRESS = {gui_progress(load)!r}",
        *_transport_facts(load),
        f"AUTH_CODE_NOT_AWAITED = {load('auth')['x-auth-messages']['code_not_awaited']!r}",
        f"AUTH_CODE_UNCONFIRMED = {code_sign_in(load)['code']['unconfirmed']!r}",
        "# ((Unix source, Windows source), setup page) of each provider's installer.",
        f"INSTALL_SOURCES = {sources!r}",
        "# The pages an installer or update result may name: none, or the provider's own.",
        f"INSTALL_SETUP_PAGES = { {name: (None, setup) for name, (_, setup) in sources.items()}!r}",
        *_member_lines(load),
    ]


def rust_lines(load, pointer, rust_str) -> list[str]:
    """The core's constants of the same tables."""
    rows = ", ".join(f"({', '.join(map(rust_str, row[:3]))}, {str(row[3]).lower()})" for row in timeout_hints(load, pointer))
    lines = [f"pub(crate) const AUTH_TIMEOUT_HINTS: &[(&str, &str, &str, bool)] = &[{rows}];",
             f"pub(crate) const AUTH_TIMEOUT_CODES: &[&str] = &[{', '.join(map(rust_str, timeout_codes(load)))}];"]
    codes = ", ".join(map(rust_str, load("auth")["$defs"]["error_code"]["enum"]))
    lines += ["#[cfg(test)]", f"pub(crate) const AUTH_ERROR_CODES: &[&str] = &[{codes}];"]
    for name, values in _installer_codes(load).items():
        lines += ["#[cfg(test)]", f"pub(crate) const {name}: &[&str] = &[{', '.join(map(rust_str, values))}];"]
    browser, device = addresses(load)
    redirects = ", ".join(map(rust_str, browser["redirect_uris"]))
    lines += [f"pub(crate) const AUTH_BROWSER_REDIRECTS: &[&str] = &[{redirects}];"]
    lines += [
        f"pub(crate) const AUTH_BROWSER_{name.upper()}: &str = {rust_str(browser[name])};"
        for name in ("prefix", "key_punctuation", "value_punctuation", "refused", "refused_escaped")
    ]
    lines += [
        f"pub(crate) const AUTH_BROWSER_MAX_LENGTH: usize = {browser['max_length']};",
        f"pub(crate) const AUTH_DEVICE_URL: &str = {rust_str(device['url'])};",
        f"pub(crate) const AUTH_DEVICE_CODE_LENGTH: (usize, usize) = ({device['code_min']}, {device['code_max']});",
        f"pub(crate) const AUTH_DEVICE_CODE_PUNCTUATION: &str = {rust_str(device['code_punctuation'])};",
    ]
    route = code_sign_in(load)
    for name in ("prefixes", "redirect_uris"):
        lines.append(f"pub(crate) const AUTH_CODE_{name.upper()}: &[&str] = &[{', '.join(map(rust_str, route[name]))}];")
    code, output = route["code"], route["output"]
    lines += [
        f"pub(crate) const AUTH_CODE_SHORT_QUERY: &str = {rust_str(route['short_query'])};",
        f"pub(crate) const AUTH_CODE_URL_MAX_LENGTH: usize = {route['max_length']};",
        f"pub(crate) const AUTH_CODE_LENGTH: (usize, usize) = ({code['min_length']}, {code['max_length']});",
        f"pub(crate) const AUTH_CODE_PUNCTUATION: &str = {rust_str(code['punctuation'])};",
        f"pub(crate) const AUTH_CODE_PROMPT: &str = {rust_str(output['prompt'])};",
        f"pub(crate) const AUTH_CODE_REJECTED_OUTPUT: &str = {rust_str(output['rejected'])};",
    ]
    for name, entry in _install_sources(load, pointer).items():
        lines += [
            f"pub(crate) const INSTALL_{name.upper()}_{key.upper()}: &str = {rust_str(value)};"
            for key, value in entry.items()
        ]
    return lines
