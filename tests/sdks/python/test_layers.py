"""A module of the SDK imports only from its own or a lower layer.

UPWARD holds what breaks the rule today. It may only shrink: a new reference
fails, and so does an entry that no longer exists.
"""

import ast
import tempfile
import unittest
from pathlib import Path

import agent_subprocess

PACKAGE = Path(agent_subprocess.__file__).parent
# __init__ sits above every layer and is not listed.
LAYERS = (
    ("_protocol_tables",),
    ("_models", "_image_input", "_image_path_windows", "_session_events"),
    ("_approval_policy", "_run_rules"),
    ("_wire", "_session_wire"),
    ("_install", "_update", "_trust", "_auth"),
    ("_core",),
    ("_session_queue",),
    ("_session_api",),
    ("_client",),
)
UPWARD = """
_auth.AuthSession -> _core.CoreTransport
_models.ProviderInfo -> _run_rules.FEATURES
_models.ProviderInfo -> _run_rules.RunMode
_models.ProviderInfo -> _run_rules.host_os
_models.ProviderInfo -> _run_rules.operation_status
_models.ProviderInfo -> _run_rules.refusal
_models.ProviderInfo -> _run_rules.selection
_run_rules._configured_inputs_failure -> _wire.WireError
_run_rules._configured_inputs_failure -> _wire._deadline
_run_rules._configured_inputs_failure -> _wire._provider
_run_rules._configured_inputs_failure -> _wire._working_directory
_run_rules._one_app_server -> _wire.WireError
_run_rules._one_app_server -> _wire._path_text
_run_rules.native_artifact_dir -> _wire.WireError
_run_rules.native_artifact_dir -> _wire._path_text
_run_rules.operation_status -> _auth._TERMINAL_REMEDY
_run_rules.preflight -> _wire.WireError
_run_rules.preflight -> _wire._deadline
_run_rules.preflight -> _wire._provider
_run_rules.preflight -> _wire._working_directory
_session_events.public_event -> _wire._run_usage
_wire._gui_auth_status -> _auth._TERMINAL_REMEDY
_wire._provider_info -> _install.availability
"""


def without_annotations(node: ast.AST):
    """Walk the code that runs; type annotations create no dependency."""
    yield node
    for name, value in ast.iter_fields(node):
        if name in ("annotation", "returns"):
            continue
        for child in value if isinstance(value, list) else [value]:
            if isinstance(child, ast.AST):
                yield from without_annotations(child)


def definition_name(statement: ast.stmt) -> str:
    if hasattr(statement, "name"):
        return statement.name
    targets = getattr(statement, "targets", None) or [getattr(statement, "target", None)]
    return next((target.id for target in targets if isinstance(target, ast.Name)), "<module>")


def references(tree: ast.Module):
    """Yield (definition, module, symbol) for each use of another module of the package."""
    imported = {}
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and node.level:
            for alias in node.names:
                imported[alias.asname or alias.name] = (node.module, alias.name) if node.module else (alias.name, None)
    for statement in tree.body:
        for node in without_annotations(statement):
            if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name):
                module, symbol = imported.get(node.value.id, (None, ""))
                if symbol is None:
                    yield definition_name(statement), module, node.attr
            elif isinstance(node, ast.Name) and isinstance(node.ctx, ast.Load):
                module, symbol = imported.get(node.id, (None, None))
                if symbol:
                    yield definition_name(statement), module, symbol


def upward(package: Path, layers) -> set[str]:
    """Every reference from a module to one of a higher layer."""
    rank = {module: index for index, modules in enumerate(layers) for module in modules}
    found = set()
    for path in package.rglob("*.py"):
        source = ".".join(path.relative_to(package).with_suffix("").parts)
        if source == "__init__":
            continue
        for definition, module, symbol in references(ast.parse(path.read_text("utf-8"))):
            # A module without a layer is a KeyError: add it to LAYERS.
            if rank[module] > rank[source]:
                found.add(f"{source}.{definition} -> {module}.{symbol}")
    return found


class LayerTest(unittest.TestCase):
    maxDiff = None

    def test_only_the_listed_references_point_upward(self):
        self.assertEqual(sorted(upward(PACKAGE, LAYERS)), UPWARD.split("\n")[1:-1])

    def test_an_upward_reference_is_found(self):
        with tempfile.TemporaryDirectory() as scratch:
            package = Path(scratch)
            (package / "low.py").write_text(
                "from . import high\nfrom .high import Thing\n\n"
                "def build(value: Thing):\n    from .high import make\n    return make(high.LIMIT)\n",
                "utf-8",
            )
            (package / "high.py").write_text("from .low import build\nThing = make = LIMIT = build\n", "utf-8")
            self.assertEqual(
                upward(package, (("low",), ("high",))),
                {"low.build -> high.make", "low.build -> high.LIMIT"},
            )


if __name__ == "__main__":
    unittest.main()
