"""Exercise the runners with exact fields before SDK activation."""

import dataclasses
import json
from contextlib import contextmanager
from unittest.mock import patch

from agent_subprocess import RunRequest, RunResult, _core, _wire

PAYLOAD = '{"i":9007199254740993,"d":0.1234567890123456789012345678901234}'
MUTATED = PAYLOAD.replace("1234}", "1235}")


@dataclasses.dataclass(frozen=True, slots=True)
class FixtureRequest(RunRequest):
    output_schema: dict | None = dataclasses.field(default=None, repr=False)


@dataclasses.dataclass(frozen=True, slots=True)
class FixtureResult(RunResult):
    structured_output: dict | None = dataclasses.field(default=None, repr=False)


@contextmanager
def exact_run_codec():
    """Supply only the inactive members at the SDK codec boundary."""
    encode, opt_ins, decode = _core.encode_run, _core.run_opt_ins, _wire._run_result

    def encode_run(run_id, request, executable):
        frame = encode(run_id, request, executable)
        payload = _wire._snapshot_exact_object(request.output_schema, _wire.MAX_SCHEMA_BYTES)
        return frame[:-2] + b',"output_schema":' + payload.compact() + b"}\n"

    def run_opt_ins(request):
        return {**opt_ins(request), "output_schema": request.output_schema}

    def run_result(raw, run_id, provider):
        result = decode(raw, run_id, provider)
        payload = raw["structured_output"]
        if payload.compact() != PAYLOAD.encode():
            raise AssertionError("the exact terminal payload bytes changed")
        fields = {field.name: getattr(result, field.name) for field in dataclasses.fields(RunResult)}
        return FixtureResult(**fields, structured_output=payload.value())

    field = _wire.Field(
        lambda value: isinstance(value, dict), required=False,
        inner=_wire.ExactPayload(_wire.MAX_STRUCTURED_OUTPUT_BYTES),
    )
    with (
        patch.object(_core, "encode_run", encode_run),
        patch.object(_core, "run_opt_ins", run_opt_ins),
        patch.object(_wire, "_run_result", run_result),
        patch.dict(_wire._RESULT, {"structured_output": field}),
    ):
        yield


def exact_run_case(expected: str) -> dict:
    """One exact request and result with a configurable result expectation."""
    result = {"run_id": "{run_id}", "provider": "codex", "status": "succeeded", "text": "", "error": None}
    terminal = json.dumps({"type": "finished", "result": result})[:-2]
    return {
        "operation": "run",
        "request": {"provider": "codex", "prompt": {"text": "Synthetic."}, "output_schema_json": PAYLOAD},
        "core": {"scenario": {"stdin": "on_demand", "steps": [
            {"emit": {"type": "hello", "protocol": 1, "core_version": "0.4.0", "features": ["output_schema"]}},
            {"read_stdin": {"lines": 1}},
            {"check_frame": True},
            {"emit_raw": terminal + ',"structured_output":' + PAYLOAD + "}}"},
        ]}},
        "expect": {"result": {"status": "succeeded", "structured_output_json": expected}},
    }


def assert_exact_request(test, records: list[dict]) -> None:
    """Verify the literal wire payload the fake core received."""
    received = b"".join(bytes.fromhex(entry["hex"]) for entry in records if entry["event"] == "read")
    test.assertIn(b',"output_schema":' + PAYLOAD.encode() + b"}\n", received)
