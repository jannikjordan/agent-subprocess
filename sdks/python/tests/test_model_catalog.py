"""Wire coverage for model inventories and Codex selectors."""
import json
import unittest
from pathlib import Path

from agent_subprocess import Client, Prompt, ProviderInfo, RunRequest
from _binaries import real_core
from agent_subprocess._wire import InboundFrames, MissingCoreFeature, prepare_run


def line(value):
    return json.dumps(value).encode() + b"\n"


class ModelCatalogTests(unittest.TestCase):
    def test_literal_and_family_encodings(self):
        for provider, model, literal, expected in (
            ("codex", "sol", False, {"model_selector": {"family": "sol"}}),
            ("codex", "sol", True, {"model": "sol"}),
            ("codex", "o3", False, {"model": "o3"}),
            ("codex", "unknown", False, {"model_selector": {"family": "unknown"}}),
            ("claude", "haiku", False, {"model": "haiku"}),
        ):
            with self.subTest(provider=provider, model=model, literal=literal):
                request = RunRequest(provider=provider, prompt=Prompt.text("Hello"), cwd=".", model=model, model_literal=literal)
                data, opt_ins = prepare_run("run", request, None)
                frame = json.loads(data)
                self.assertEqual({key: frame[key] for key in ("model", "model_selector") if key in frame}, expected)
                self.assertEqual("model_selector" in opt_ins, "model_selector" in expected)

    def test_old_core_refuses_explicit_catalog_opt_in(self):
        reader = InboundFrames(opt_ins=frozenset({"model_catalog"}))
        with self.assertRaises(MissingCoreFeature) as raised:
            reader.accept(line({"type": "hello", "protocol": 1, "core_version": "0.11.0", "features": []}))
        self.assertEqual(raised.exception.code, "model_catalog_unavailable")

    def test_inventory_decodes_ids_and_selectors(self):
        reader = InboundFrames(opt_ins=frozenset({"model_catalog"}))
        reader.accept(line({"type": "hello", "protocol": 1, "core_version": "0.11.0", "features": ["model_catalog"]}))
        base = dict(executable=None, version=None, compatible=True, auth_status="signed_in", plan=None,
                    limits=[], usage_status="not_requested", error=None)
        codex, claude = reader.accept(line({"type": "finished", "providers": [
            dict(base, provider="codex", models=[{"id": "picker-id", "model": "launch-id",
                 "display_name": "Test", "effort_levels": ["low"], "context_window": None, "aliases": []}]),
            dict(base, provider="claude", model_catalog_error={"code": "model_catalog_unavailable", "message": "Unavailable."}),
        ]})).result
        self.assertEqual((codex.models[0].id, codex.models[0].model), ("picker-id", "launch-id"))
        self.assertEqual(codex.models[0].effort_levels, ("low",))
        self.assertIsNone(claude.models)
        self.assertEqual(claude.model_catalog_error.code, "model_catalog_unavailable")

    def test_restricted_run_reports_alias_unavailable(self):
        info = ProviderInfo("codex")
        status = next(check for check in info.feature_status(operation="run") if check.name == "codex_model_aliases")
        self.assertFalse(status.available)


class ModelCatalogCoreTests(unittest.IsolatedAsyncioTestCase):
    async def test_restricted_family_refuses_before_cli_discovery(self):
        real_core()
        missing = str(Path.cwd() / "not-an-installed-cli")
        client = Client(executables={"codex": (missing,)})
        result = await client.run(RunRequest("codex", ".", Prompt.text("Example"), model="luna"))
        self.assertEqual(result.status, "failed")
        self.assertEqual(result.error.code, "model_catalog_unavailable")
        self.assertIsNone(result.resolved_model)
