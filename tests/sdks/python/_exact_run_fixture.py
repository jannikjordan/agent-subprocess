"""Exact JSON cases shared by the SDK runners."""

import json

from _repository import CURRENT

PAYLOAD = '{"i":9007199254740993,"d":0.1234567890123456789012345678901234}'
MUTATED = PAYLOAD.replace("1234}", "1235}")


def exact_run_case(expected: str) -> dict:
    """One exact request and result with a configurable result expectation."""
    result = {"run_id": "{run_id}", "provider": "codex", "status": "succeeded", "text": "", "error": None}
    terminal = json.dumps({"type": "finished", "result": result})[:-2]
    return {
        "operation": "run",
        "request": {"provider": "codex", "prompt": {"text": "Synthetic."}, "output_schema_json": PAYLOAD},
        "core": {"scenario": {"stdin": "on_demand", "steps": [
            {"emit": {"type": "hello", "protocol": 1, "core_version": "0.4.0", "features": CURRENT}},
            {"read_stdin": {"lines": 1}},
            {"check_frame": True},
            {"emit_raw": terminal + ',"structured_output":' + PAYLOAD + "}}"},
        ]}},
        "expect": {"result": {"status": "succeeded", "structured_output_json": expected}},
    }


def assert_exact_request(test, records: list[dict]) -> None:
    """Verify the literal wire payload the fake core received."""
    received = b"".join(bytes.fromhex(entry["hex"]) for entry in records if entry["event"] == "read")
    test.assertIn(b',"output_schema":' + PAYLOAD.encode() + b',"run_usage":true,"tool_inventory":true}\n', received)
