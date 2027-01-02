"""A module of the SDK imports only from its own or a lower layer.

UPWARD holds the imports that break the rule today, by the top-level definition
that holds them. It may only shrink: a new one fails, and so does one that is
gone. A TYPE_CHECKING block creates no dependency.
"""

import ast
import unittest
from pathlib import Path

import agent_subprocess

PACKAGE = Path(agent_subprocess.__file__).parent
# __init__ sits above every layer and is not listed.
LAYERS = (
    "_core _protocol_tables _api_key _codec.__init__ _codec.json_syntax _operations.__init__ _transport.__init__",
    "_models _outcome _image_input _image_path_windows _session_events _run_tags", "_codec.fields", "_protocol_frames",
    "_codec.errors _codec.outbound _codec.line_reader _codec.exact_payload _codec.frame_reader _codec.results "
    "_codec.run_request _codec.providers _codec.check _codec.inbound _codec.session",
    "_settings",
    "_install _update _self_test _trust _auth _transport.decision _transport.locate _transport.spawn _transport.exit_watch",
    "_operations.requests", "_transport.startup _transport.check_stage", "_transport.core_process",
    "_transport.flow _transport.lifecycle _transport.launch _transport.handshake _transport.reader _transport.deciding",
    "_transport.core_transport", "_run_check _compact", "_status _local_only _chats", "_session_queue", "_session_api", "_client",
)
UPWARD = """
_auth:AuthSession -> _transport.core_transport
_codec.providers:_provider_info -> _install
_models:ProviderInfo -> _status
_session_events:public_event -> _codec.results
"""


def targets(node: ast.Import | ast.ImportFrom, source: str, modules: dict, package: str):
    """The package's modules that one import statement in `source` loads."""
    if isinstance(node, ast.Import):
        paths = [alias.name.split(".")[1:] for alias in node.names if alias.name.split(".")[0] == package]
    else:
        base = node.module.split(".") if node.module else []
        if node.level:
            base = source.split(".")[:-node.level] + base
        elif base[:1] == [package]:
            base = base[1:]
        else:
            return
        paths = [[*base, alias.name] for alias in node.names]
    for path in paths:
        # The last part may be a symbol, then the module around it is loaded.
        names = (".".join(parts) for parts in (path, path[:-1]))
        yield next(found for name in names for found in (name, f"{name}.__init__".lstrip(".")) if found in modules)


def modules_of(package: Path) -> dict[str, str]:
    return {
        ".".join(path.relative_to(package).with_suffix("").parts): path.read_text("utf-8")
        for path in package.rglob("*.py")
    }


def upward(sources: dict, layers, package: str) -> set[str]:
    """Every import of a module of a higher layer."""
    rank = {module: index for index, names in enumerate(layers) for module in names.split()}
    return {
        f"{source}:{getattr(statement, 'name', '')} -> {target}"
        for source, text in sources.items() if source != "__init__"
        for statement in ast.parse(text).body
        if getattr(getattr(statement, "test", None), "id", "") != "TYPE_CHECKING"
        for node in ast.walk(statement) if isinstance(node, (ast.Import, ast.ImportFrom))
        for target in targets(node, source, sources, package)
        if rank.get(target, len(layers)) > rank[source]
    }


class LayerTest(unittest.TestCase):
    maxDiff = None

    def test_every_module_has_a_layer(self):
        listed = sorted(module for names in LAYERS for module in names.split())
        self.assertEqual(sorted(set(modules_of(PACKAGE)) - {"__init__"}), listed)

    def test_only_the_listed_imports_point_upward(self):
        found = upward(modules_of(PACKAGE), LAYERS, PACKAGE.name)
        self.assertEqual(sorted(found), UPWARD.split("\n")[1:-1])

    def test_every_way_to_import_upward_is_found(self):
        sources = {
            "__init__": "",
            "sub.__init__": "from pkg import version\n",
            "sub.low": "from .. import high\ndef f():\n    from pkg.high import x\n    import pkg.high\n"
                       "if TYPE_CHECKING:\n    from ..high import y\n",
            "high": "from .sub.low import f\nfrom . import sub\n",
        }
        self.assertEqual(upward(sources, ("sub.low sub.__init__", "high"), "pkg"), {
            "sub.low: -> high", "sub.low:f -> high", "sub.__init__: -> __init__",
        })


if __name__ == "__main__":
    unittest.main()
