"""Run all shared S8 codec vectors against the Python wire layer."""

import base64
import json
import unittest
from functools import partial

from _repository import REPOSITORY, CURRENT

from agent_subprocess._models import SessionRequest
from agent_subprocess._session_events import SessionEvent, public_event
from agent_subprocess._codec.session import SessionFrames, encode_command, encode_open_session
from agent_subprocess._codec.inbound import InboundFrames
from agent_subprocess._codec.errors import WireError

_VECTORS = REPOSITORY / "tests/conformance/codec"
# What an SDK without event credit must refuse; this one always asks for it.
_WITHOUT_CREDIT_ONLY = "legacy core output cannot include a credit barrier"


def _input(frame):
    if "input" in frame:
        return frame["input"].encode("utf-8")
    if "input_base64" in frame:
        return base64.b64decode(frame["input_base64"], validate=True)
    gen = frame["generate"]
    return (gen["prefix"] + gen["repeat"] * gen["count"] + gen["suffix"]).encode("utf-8")


def _decoder(context):
    operation = context.get("operation", "run")
    if operation == "session":
        decoder = SessionFrames(context["session_ref"], context["provider"])
    else:
        if operation not in {"run", "list_providers"}:
            raise ValueError(f"Unknown operation {operation}")
        opted = frozenset(field for field in ("native_tools", "workspace_trusted") if context.get(field))
        decoder = InboundFrames(context.get("run_id"), context.get("provider"), opted)
    if context.get("start", "after_open") == "after_open":
        decoder.accept(json.dumps({"type": "hello", "protocol": 1, "core_version": "0.5.0", "features": CURRENT}).encode())
    if operation == "session":
        for command in context.get("sent_commands", []):
            decoder.command_sent(command["command_id"], command["closing"])
    return decoder


def _with_credit(decoder, raw):
    """Decode a frame of a session vector recorded without event credit, which
    the core keeps for older SDKs: first give the decoder what an SDK with credit
    has by then, the command it sent or the barrier before the end."""
    try:
        frame = json.loads(raw)
    except ValueError:
        return decoder.accept(raw)
    if frame.get("kind") == "command_result":
        decoder.command_sent(frame["data"]["command_id"], False)
    elif frame.get("type") == "finished" and "session" in frame and decoder.barrier is None:
        session, error = frame["session"], frame["session"]["error"]
        decoder.accept(json.dumps({
            "type": "commands_done", "session_ref": session["session_ref"], "provider": session["provider"],
            "last_sequence": decoder._sequence, "ordinary_count": len(decoder._receipts), "close_id": None,
            "status": session["status"], "error_code": None if error is None else error["code"],
        }).encode())
    return decoder.accept(raw)


def _encode(raw):
    frame = json.loads(raw)
    kind = frame.pop("type")
    if kind == "open_session":
        session_ref = frame.pop("session_ref")
        executable = frame.pop("executable", None)
        if "env_passthrough" in frame:
            frame["env_passthrough"] = tuple(frame["env_passthrough"])
        return encode_open_session(session_ref, SessionRequest(**frame), executable)
    command_id = frame.pop("command_id", None)
    return encode_command(kind, command_id, **frame)


def _field_text(value, path):
    for name in path.split("."):
        if isinstance(value, dict):
            value = value[name]
        elif isinstance(value, (tuple, list)):
            value = value[int(name)]
        else:
            value = getattr(value, name)
    return json.dumps(value) if value is None or isinstance(value, bool) else str(value)


class CodecVectorsTest(unittest.TestCase):
    def test_all_shared_vectors(self):
        files = sorted(_VECTORS.glob("*.json"))
        self.assertTrue(files)
        for file in files:
            suite = json.loads(file.read_text(encoding="utf-8"))
            for vector in suite["vectors"]:
                with self.subTest(suite=file.stem, vector=vector["name"]):
                    if vector["direction"] == "inbound":
                        context = suite.get("context", {})
                        if vector["name"] == _WITHOUT_CREDIT_ONLY:
                            continue
                        decoder = _decoder(context)
                        accept = decoder.accept
                        if context.get("operation") == "session" and not context.get("event_credit"):
                            accept = partial(_with_credit, decoder)
                        for frame in vector.get("frames", [vector]):
                            self._check(frame, accept, outbound=False)
                    else:
                        self.assertEqual(vector["direction"], "outbound")
                        for frame in vector.get("frames", [vector]):
                            self._check(frame, _encode, outbound=True)

    def _check(self, frame, codec, *, outbound):
        raw, expected = _input(frame), frame["expect"]
        if not expected["accept"]:
            with self.assertRaises(WireError) as error:
                codec(raw)
            self.assertEqual(error.exception.code, expected["code"])
            return
        result = codec(raw)
        if outbound:
            self.assertTrue(result == raw + b"\n", "Encoded bytes differ from the vector.")
        elif isinstance(result, dict) and result.get("type") == "session_event":
            public = public_event(result)
            self.assertIsInstance(public, SessionEvent)
            self.assertEqual((public.kind, public.sequence), (result["kind"], result["sequence"]))
        for path, value in expected.get("fields", {}).items():
            self.assertEqual(_field_text(result, path), value, path)
