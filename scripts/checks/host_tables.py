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


def _timeout_hints(load, pointer) -> tuple:
    """(provider, method, hint) of each sign-in route whose timeout says what to try."""
    auth = load("auth")
    return tuple((provider, method, pointer(auth, path)) for provider, method, path in auth["x-auth-timeout-hints"])


def _addresses(load) -> tuple[dict, dict]:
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
    """The members each authentication frame and installer answer hold, no more and no fewer."""
    event, result = load("auth-event"), load("auth")["$defs"]["result"]
    data = {frame["properties"]["kind"]["const"]: tuple(sorted(frame["properties"]["data"].get("required", ())))
            for frame in event["oneOf"]}
    finished = next(branch for branch in load("finished")["oneOf"] if "auth" in branch["required"])
    error = result["properties"]["error"]["anyOf"][0]
    definitions = load("install-cli")["$defs"]
    remedies = definitions["result"]["properties"]["remedy"]["enum"]
    return [
        f"AUTH_EVENT_MEMBERS = {_frozen(event['required'])}",
        f"AUTH_DATA_MEMBERS = {data!r}",
        f"AUTH_SIGN_IN_KINDS = {event['x-sign-in-kinds']!r}",
        f"AUTH_FINISHED_MEMBERS = {_frozen(finished['required'])}",
        f"AUTH_RESULT_MEMBERS = {_frozen(result['required'])}",
        f"AUTH_ERROR_MEMBERS = {_frozen(error['required'])}",
        f"INSTALL_AVAILABILITY_MEMBERS = {_frozen(definitions['availability']['required'])}",
        f"INSTALL_CODES = {_frozen(definitions['result']['properties']['error']['properties']['code']['enum'])}",
        f"INSTALL_REASONS = {_frozen(definitions['reason']['enum'])}",
        f"INSTALL_REMEDIES = {_frozen(remedies)}",
    ]


def python_lines(load, pointer) -> list[str]:
    """What an SDK needs before a core runs, or after it died, and to check an installer answer."""
    terminal = load("auth")["x-auth-caller-terminal"]
    hints = {(provider, method): hint for provider, method, hint in _timeout_hints(load, pointer)}
    sources = {
        name: ((entry["unix"], entry["windows"]), entry["setup"])
        for name, entry in _install_sources(load, pointer).items()
    }
    routes = ", ".join(repr(tuple(route)) for route in terminal["routes"])
    browser, device = _addresses(load)
    return [
        "# What a sign-in address must look like before an app may show or open it.",
        f"AUTH_BROWSER_ADDRESS = {browser!r}",
        f"AUTH_DEVICE_ADDRESS = {device!r}",
        "# (provider, sign-in method) of each route that runs in the caller's terminal.",
        f"AUTH_TERMINAL_ROUTES = frozenset(({routes},))",
        f"AUTH_NO_CONSOLE = {terminal['no_windows_console']!r}",
        f"AUTH_TIMEOUT_HINTS = {hints!r}",
        "# ((Unix source, Windows source), setup page) of each provider's installer.",
        f"INSTALL_SOURCES = {sources!r}",
        *_member_lines(load),
    ]


def rust_lines(load, pointer, rust_str) -> list[str]:
    """The core's constants of the same tables."""
    rows = ", ".join(f"({', '.join(map(rust_str, row))})" for row in _timeout_hints(load, pointer))
    lines = [f"pub(crate) const AUTH_TIMEOUT_HINTS: &[(&str, &str, &str)] = &[{rows}];"]
    codes = ", ".join(map(rust_str, load("auth")["$defs"]["error_code"]["enum"]))
    lines += ["#[cfg(test)]", f"pub(crate) const AUTH_ERROR_CODES: &[&str] = &[{codes}];"]
    for name, values in _installer_codes(load).items():
        lines += ["#[cfg(test)]", f"pub(crate) const {name}: &[&str] = &[{', '.join(map(rust_str, values))}];"]
    browser, device = _addresses(load)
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
    for name, entry in _install_sources(load, pointer).items():
        lines += [
            f"pub(crate) const INSTALL_{name.upper()}_{key.upper()}: &str = {rust_str(value)};"
            for key, value in entry.items()
        ]
    return lines
