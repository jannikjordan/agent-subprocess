"""The generated tables of sign-in and installation, a part of `gen_protocol_tables.py`.

Each function takes the generator's schema reader, so there is one of each.
"""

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


def python_lines(load, pointer) -> list[str]:
    """What an SDK needs before a core runs, or after it died, and to check an installer answer."""
    terminal = load("auth")["x-auth-caller-terminal"]
    hints = {(provider, method): hint for provider, method, hint in _timeout_hints(load, pointer)}
    sources = {
        name: ((entry["unix"], entry["windows"]), entry["setup"])
        for name, entry in load("install-cli")["x-install-sources"].items()
    }
    return [
        "# (provider, sign-in method) of each route that runs in the caller's terminal.",
        f"AUTH_TERMINAL_ROUTES = frozenset({set(map(tuple, terminal['routes']))!r})",
        f"AUTH_NO_CONSOLE = {terminal['no_windows_console']!r}",
        f"AUTH_TIMEOUT_HINTS = {hints!r}",
        "# ((Unix source, Windows source), setup page) of each provider's installer.",
        f"INSTALL_SOURCES = {sources!r}",
    ]


def rust_lines(load, pointer, rust_str) -> list[str]:
    """The core's constants of the same tables."""
    rows = ", ".join(f"({', '.join(map(rust_str, row))})" for row in _timeout_hints(load, pointer))
    lines = [f"pub(crate) const AUTH_TIMEOUT_HINTS: &[(&str, &str, &str)] = &[{rows}];"]
    for name, entry in load("install-cli")["x-install-sources"].items():
        lines += [
            f"pub(crate) const INSTALL_{name.upper()}_{key.upper()}: &str = {rust_str(value)};"
            for key, value in entry.items()
        ]
    return lines
