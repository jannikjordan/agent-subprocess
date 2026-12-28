"""The wire codec: encoding limits, bounded reading, order checks, conversion."""

import decimal
import _pydecimal
import json
import os
import subprocess
import sys
import time
import traceback
import tracemalloc
import unittest
from contextlib import nullcontext
from datetime import datetime, timedelta, timezone
from enum import IntEnum
from pathlib import Path
from unittest import mock

from _repository import REPOSITORY, CURRENT
from _asking import encode_run
from agent_subprocess import (
    Prompt,
    ProviderInfo,
    RateLimitWindow,
    RunError,
    RunEvent,
    RunRequest,
    RunResult,
)
from agent_subprocess._codec import (
    exact_payload as _exact_payload,
    fields as _fields,
    frame_reader as _frame_reader,
    inbound as _inbound,
    json_syntax as _json_syntax,
    line_reader as _line_reader,
    outbound as _outbound,
    results as _results,
    session as _session,
)
from agent_subprocess._operations import requests as _requests
from agent_subprocess._codec.outbound import CANCEL_FRAME, MAX_OUTBOUND_FRAME_BYTES
from agent_subprocess._protocol_tables import MAX_INBOUND_FRAME_BYTES
from agent_subprocess._codec.results import Finished, Hello
from agent_subprocess._codec.inbound import InboundFrames
from agent_subprocess._codec.line_reader import LineReader
from agent_subprocess._codec.errors import WireError
from agent_subprocess._codec.providers import encode_list_providers
from agent_subprocess._codec.frame_reader import parse_frame


# The protocol limits as docs/protocol/transport.md states them, independent of the
# constants under test. A bytearray over-allocates by one eighth of its size.
OUTBOUND_CAP = 8 * 1024 * 1024
CAP = 32 * 1024 * 1024
CHUNK = 64 * 1024
SLACK = CAP // 8


def dump(frame: dict) -> bytes:
    return json.dumps(frame, separators=(",", ":")).encode()


def request(prompt: str = "Say ready.", **changes) -> RunRequest:
    fields = {"provider": "claude", "cwd": "/work", "prompt": Prompt.text(prompt)}
    return RunRequest(**{**fields, **changes})


HELLO = {"type": "hello", "protocol": 1, "core_version": "0.4.0", "features": list(CURRENT)}
#: The same list as a member of a hello written by hand.
LISTED = ',"features":' + json.dumps(list(CURRENT), separators=(",", ":"))
RESULT = {
    "run_id": "r1",
    "provider": "claude",
    "status": "succeeded",
    "text": "Ready.",
    "error": None,
}


def event(sequence: int, kind: str = "started", **fields) -> dict:
    return {
        "type": "event",
        "run_id": "r1",
        "provider": "claude",
        "sequence": sequence,
        "kind": kind,
        **fields,
    }


def info(provider: str, **fields) -> dict:
    return {
        "provider": provider,
        "executable": None,
        "version": None,
        "compatible": False,
        "auth_status": "unknown",
        "plan": None,
        "limits": [],
        "usage_status": "unavailable",
        "error": None,
        **fields,
    }


def inventory(*entries: dict) -> dict:
    return {"type": "finished", "providers": list(entries)}


def run_stream() -> InboundFrames:
    stream = InboundFrames("r1", "claude")
    stream.accept(dump(HELLO))
    return stream


class OutboundTest(unittest.TestCase):
    def test_run_frame_is_compact_utf8_json_with_one_newline(self):
        frame = encode_run(
            "r1",
            request("Grüße \U0001f600", model="haiku", effort="low"),
            ("/opt/claude", ""),
        )
        self.assertEqual(
            frame,
            '{"type":"run","run_id":"r1","provider":"claude","cwd":"/work",'
            '"prompt":"Grüße \U0001f600","model":"haiku","effort":"low",'
            '"permissions":"prompt_only","deadline_seconds":120,"model_literal":false,'
            '"executable":["/opt/claude",""]}\n'.encode(),
        )
        self.assertEqual(
            json.loads(frame),
            {
                "type": "run",
                "run_id": "r1",
                "provider": "claude",
                "cwd": "/work",
                "prompt": "Grüße \U0001f600",
                "model": "haiku",
                "effort": "low",
                "permissions": "prompt_only",
                "deadline_seconds": 120,
                "model_literal": False,
                "executable": ["/opt/claude", ""],
            },
        )

    def test_session_fields_are_sent_only_when_set(self):
        uuid = "0f8fad5b-d9cb-469f-a165-70867728950e"
        fresh = json.loads(encode_run("r1", request(session="ephemeral")))
        self.assertNotIn("session", fresh)
        self.assertNotIn("resume_session_id", fresh)
        self.assertEqual(encode_run("r1", request(session="ephemeral")), encode_run("r1", request()))
        resumed = json.loads(encode_run("r1", request(session="persistent", resume_session_id=uuid)))
        self.assertEqual((resumed["session"], resumed["resume_session_id"]), ("persistent", uuid))
        # The core judges the ID; the SDK only needs text it can send.
        self.assertEqual(json.loads(encode_run("r1", request(resume_session_id="x")))["resume_session_id"], "x")
        for bad in ({"session": "durable"}, {"session": None}, {"resume_session_id": 5}):
            with self.subTest(**{key: repr(value) for key, value in bad.items()}):
                with self.assertRaises(WireError) as raised:
                    encode_run("r1", request(**bad))
                self.assertEqual(raised.exception.code, "invalid_request")

    def test_the_session_id_stays_out_of_repr(self):
        uuid = "0f8fad5b-d9cb-469f-a165-70867728950e"
        self.assertNotIn(uuid, repr(request(session="persistent", resume_session_id=uuid)))

    def test_run_frame_omits_the_executable_without_an_override(self):
        self.assertNotIn("executable", json.loads(encode_run("r1", request())))

    def test_cwd_accepts_a_path_and_empty_means_the_working_directory(self):
        self.assertEqual(
            json.loads(encode_run("r1", request(cwd=Path("/work/x"))))["cwd"],
            str(Path("/work/x")),
        )
        self.assertEqual(json.loads(encode_run("r1", request(cwd="")))["cwd"], ".")

    def test_list_providers_frame(self):
        frame = encode_list_providers(True, 15, {"codex": ["/opt/codex", "--x"]})
        self.assertEqual(
            json.loads(frame),
            {
                "type": "list_providers",
                "include_usage": True,
                "deadline_seconds": 15,
                "executables": {"codex": ["/opt/codex", "--x"]},
            },
        )
        self.assertNotIn(b"executables", encode_list_providers(False, 1.5))

    def test_cancel_frame_is_one_json_line(self):
        self.assertEqual(json.loads(CANCEL_FRAME), {"type": "cancel"})
        self.assertEqual(CANCEL_FRAME.count(b"\n"), 1)

    def test_frame_of_exactly_8_mib_is_accepted_and_one_byte_more_is_not(self):
        overhead = len(encode_run("r1", request("")))
        exact = encode_run("r1", request("a" * (MAX_OUTBOUND_FRAME_BYTES - overhead)))
        self.assertEqual(len(exact), MAX_OUTBOUND_FRAME_BYTES)
        with self.assertRaises(WireError) as caught:
            encode_run("r1", request("a" * (MAX_OUTBOUND_FRAME_BYTES - overhead + 1)))
        self.assertEqual(caught.exception.code, "invalid_request")

    def test_values_without_a_representation_are_rejected_before_any_frame(self):
        cases = {
            "prompt surrogate": lambda: encode_run("r1", request("a\ud800b")),
            "cwd surrogate escape": lambda: encode_run(
                "r1", request(cwd="/work/\udcff")
            ),
            "executable surrogate": lambda: encode_run(
                "r1", request(), ("/opt/\udcffclaude",)
            ),
            "inventory executable surrogate": lambda: encode_list_providers(
                False, 1, {"codex": ["/opt/\udcff"]}
            ),
            "prompt not a Prompt": lambda: encode_run(
                "r1", RunRequest("claude", "/work", "text")
            ),
            "prompt content not text": lambda: encode_run(
                "r1", RunRequest("claude", "/work", Prompt(b"bytes"))
            ),
            "cwd not a path": lambda: encode_run("r1", request(cwd=5)),
            "cwd bytes": lambda: encode_run("r1", request(cwd=b"/work")),
            "model not encodable": lambda: encode_run("r1", request(model=object())),
        }
        for deadline in (
            float("nan"),
            float("inf"),
            -float("inf"),
            0,
            -1,
            True,
            "5",
            None,
        ):
            cases[f"deadline {deadline!r}"] = lambda d=deadline: encode_run(
                "r1", request(deadline_seconds=d)
            )
            cases[f"inventory deadline {deadline!r}"] = lambda d=deadline: (
                encode_list_providers(False, d)
            )
        for name, call in cases.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    call()
                self.assertEqual(caught.exception.code, "invalid_request")


class LineReaderTest(unittest.TestCase):
    def test_splits_lines_across_chunks_and_keeps_empty_lines(self):
        reader = LineReader()
        lines = [*reader.feed(b'{"a"'), *reader.feed(b":1}\n\nx"), *reader.feed(b"y\n")]
        self.assertEqual(lines, [b'{"a":1}', b"", b"xy"])
        reader.finish()

    def test_an_unterminated_final_frame_is_rejected_at_eof(self):
        reader = LineReader()
        self.assertEqual(list(reader.feed(b"abc")), [])
        with self.assertRaises(WireError) as caught:
            reader.finish()
        self.assertEqual(caught.exception.code, "core_error")

    def test_frame_of_exactly_32_mib_is_accepted_and_one_byte_more_is_not(self):
        reader = LineReader()
        body = b"x" * (MAX_INBOUND_FRAME_BYTES - 1)
        self.assertEqual(list(reader.feed(body + b"\n")), [body])
        with self.assertRaises(WireError):
            list(reader.feed(body + b"x\n"))

    def test_oversized_frame_without_newline_is_rejected_and_discarded(self):
        reader = LineReader()
        chunk = b"x" * (1 << 20)
        with self.assertRaises(WireError):
            for _ in range(MAX_INBOUND_FRAME_BYTES // len(chunk) + 1):
                list(reader.feed(chunk))
        self.assertEqual(list(reader.feed(b'{"type":"event"}\n')), [])
        reader.finish()

    def test_lines_before_an_oversized_frame_are_still_delivered(self):
        reader = LineReader()
        lines = []
        with self.assertRaises(WireError):
            for line in reader.feed(b"ok\n" + b"x" * MAX_INBOUND_FRAME_BYTES + b"\n"):
                lines.append(line)
        self.assertEqual(lines, [b"ok"])

    def test_discard_ignores_everything_after_it(self):
        reader = LineReader()
        list(reader.feed(b"partial"))
        reader.discard()
        self.assertEqual(list(reader.feed(b"more\nlines\n")), [])
        reader.finish()

    def peak_while(self, reader: LineReader, size: int, newline: bool):
        """Feed `size` bytes in chunks and return the peak traced memory."""
        chunk = b"x" * CHUNK
        tail = b"\n" if newline else b""
        tracemalloc.start()
        try:
            held = []
            try:
                for _ in range(size // CHUNK):
                    held.extend(reader.feed(chunk))
                held.extend(reader.feed(tail))
            except WireError as error:
                held.append(error)
            return tracemalloc.get_traced_memory()[1], held
        finally:
            tracemalloc.stop()

    def test_a_pending_frame_stays_within_the_cap_plus_one_chunk(self):
        peak, held = self.peak_while(LineReader(), CAP - CHUNK, newline=False)
        self.assertEqual(held, [])
        self.assertLess(peak, CAP + SLACK + CHUNK)

    def test_an_oversized_frame_is_refused_before_it_is_buffered(self):
        peak, held = self.peak_while(LineReader(), 2 * CAP, newline=False)
        self.assertIsInstance(held[-1], WireError)
        self.assertLess(peak, CAP + SLACK + CHUNK)

    def test_a_completed_frame_is_handed_over_without_a_second_copy(self):
        peak, held = self.peak_while(LineReader(), CAP - CHUNK, newline=True)
        self.assertEqual(len(held[0]), CAP - CHUNK)
        self.assertLess(peak, CAP + SLACK + CHUNK)

    def test_each_read_scans_only_its_new_bytes(self):
        scanned = []

        class Counting(bytes):
            def find(self, sub, start=0, end=None):
                scanned.append(len(self) - start)
                return super().find(sub, start)

        class CountingBuffer(bytearray):
            def find(self, sub, start=0, end=None):
                scanned.append(len(self) - start)
                return super().find(sub, start)

        chunk = Counting(b"x" * CHUNK)
        with mock.patch.object(_line_reader, "bytearray", CountingBuffer, create=True):
            reader = LineReader()
            for _ in range(50):
                list(reader.feed(chunk))
            list(reader.feed(Counting(b"\n")))
        # Scanning the pending buffer again would add its length on every read.
        self.assertLessEqual(sum(scanned), 50 * CHUNK + 1)

    def test_two_frames_in_one_chunk_never_overlap_in_memory(self):
        chunk = b"x" * (CAP - 1) + b"\n" + b"y" * (CAP // 2)
        reader = LineReader()
        tracemalloc.start()
        try:
            lines = reader.feed(chunk)
            self.assertEqual(len(next(lines)), CAP - 1)  # the caller lets go of it
            self.assertEqual(list(lines), [])
            peak = tracemalloc.get_traced_memory()[1]
        finally:
            tracemalloc.stop()
        self.assertLess(peak, CAP + SLACK)


class ParseFrameTest(unittest.TestCase):
    def test_rejects_what_is_not_a_typed_utf8_json_object(self):
        for name, line in {
            "invalid utf-8": b'{"type":"hello","x":"\xff"}',
            "bom": b"\xef\xbb\xbf" + dump(HELLO),
            "not json": b"hello",
            "empty": b"",
            "array": b'[{"type":"hello"}]',
            "scalar": b"1",
            "no type": b"{}",
            "type not text": b'{"type":1}',
            "NaN": b'{"type":"event","x":NaN}',
            "Infinity": b'{"type":"event","x":Infinity}',
        }.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    parse_frame(line)
                self.assertEqual(caught.exception.code, "core_error")

    def test_returns_the_known_members_and_the_bare_type_of_other_frames(self):
        self.assertEqual(parse_frame(dump({**HELLO, "extra": [1]})), HELLO)
        self.assertEqual(parse_frame(b'{"type":"run","prompt":"x"}'), {"type": "run"})


class ExactPayloadTest(unittest.TestCase):
    """Exercise the opt-in projection without enabling any wire feature."""

    @staticmethod
    def decode(payload, limit=1024 * 1024):
        return ExactPayloadTest.parse(b'{"payload":' + payload + b'}', limit)["payload"].value()

    @staticmethod
    def parse(members, limit=1024 * 1024):
        field = _fields.Field(lambda value: True, inner=_fields.ExactPayload(limit))
        tables = {"fixture": {"payload": field, "nested": _fields.Field(dict, inner={"payload": field})}}
        return parse_frame(members[:-1] + b',"type":"fixture"}', tables=tables)

    def test_exact_numbers_and_types_survive_without_rounding(self):
        raw = (
            b'[true, 1, 1.0, 1e0, 9007199254740992, 9007199254740993,'
            b'9223372036854775807.0, -9223372036854775808,'
            b'0.1234567890123456789012345678901234, 1.2e-308, -0.00e+999]'
        )
        with decimal.localcontext(prec=1, Emin=-1, Emax=1):
            values = self.decode(raw)
        self.assertIs(values[0], True)
        self.assertEqual(values[1:8], [
            1, 1, 1, 9007199254740992, 9007199254740993, 9223372036854775807, -9223372036854775808,
        ])
        self.assertTrue(all(type(value) is int for value in values[1:8]))
        self.assertEqual(values[8:], [
            decimal.Decimal("0.1234567890123456789012345678901234"),
            decimal.Decimal("1.2e-308"),
            0,
        ])
        self.assertIs(type(values[-1]), int)

    def test_compact_bytes_match_rust_round_trip(self):
        # exact_json.rs::raw_numbers_survive_serialization_without_binary_floats,
        # plus an uppercase exponent with trailing zeros and a padded exponent.
        raw = (
            br' { "b": [9007199254740993, 0.1234567890123456789012345678901234,'
            br' 1e-308, -0.00e+999, -9223372036854775808, 1.0, 1e+0, 1.20E-002],'
            br' "a": "\uD834\uDD1E", "s": "\"-0 1E2 \\ 9" } '
        )
        expected = (
            r'{"b":[9007199254740993,0.1234567890123456789012345678901234,1e-308,'
            r'0,-9223372036854775808,1.0,1e+0,1.20E-002],"a":"𝄞","s":"\"-0 1E2 \\ 9"}'
        ).encode("utf-8")
        payload = self.parse(b'{"payload":' + raw + b'}', len(expected))["payload"]
        self.assertEqual(payload.compact(), expected)
        self.assertEqual(payload.value()["b"][-3:], [1, 1, decimal.Decimal("0.0120")])
        with self.assertRaises(WireError):
            self.decode(raw, len(expected) - 1)

    def test_bad_nested_json_is_core_error(self):
        for raw in (
            b'{"a":1,"a":2}',
            br'{"a":[{"x":0,"\u0078":1}]}',
            '{"a":[{"𝄞":0,"\\uD834\\uDD1E":1}]}'.encode("utf-8"),
            br'{"a":"\ud800"}', br'{"\uDEAD":1}', b'{"a":"\xff"}',
            b'[1e309]', b'[1e-999]', b'[0e1000]', b'[9223372036854775808]', b'[-9223372036854775809]',
            b'[9223372036854775807.000000000000001]', b'[-9223372036854775808.0001]',
            b'[0.12345678901234567890123456789012345]',
            b'[1.' + b'0' * 63 + b']',
            b'[1,]', b'[01]', b'[NaN]', b'[Infinity]',
        ):
            with self.subTest(raw=raw), self.assertRaises(WireError) as caught:
                self.decode(raw)
            self.assertEqual(caught.exception.code, "core_error")
        self.assertEqual(self.decode(b'[1.' + b'0' * 62 + b']'), [1])

    def test_plain_fields_keep_the_refusals_of_exact_ones(self):
        def decode(payload, limit=1024 * 1024):
            field = _fields.Field(lambda value: True, inner=_fields.PlainPayload(limit))
            line = b'{"payload":' + payload + b',"type":"fixture"}'
            return parse_frame(line, tables={"fixture": {"payload": field}})["payload"]

        self.assertEqual(
            decode(br'{"a":[true,null,-0,9223372036854775807],"b":"\uD834\uDD1E"}'),
            {"a": [True, None, 0, 9223372036854775807], "b": "\U0001D11E"},
        )
        for raw in (
            b'{"a":1,"a":2}', br'{"a":[{"x":0,"\u0078":1}]}',
            br'{"a":"\ud800"}', br'[{"\uDEAD":1}]', b'{"a":"\xff"}', b'"a\nb"',
            b'[9223372036854775808]', b'[-9223372036854775809]', b'[1' + b'0' * 5000 + b']',
            b'[1.0]', b'[1e3]', b'[1e999]', b'[1,]', b'[01]', b'[NaN]', b'[-Infinity]',
        ):
            with self.subTest(raw=raw[:40]), self.assertRaises(WireError) as caught:
                decode(raw)
            self.assertEqual(caught.exception.code, "core_error")

        compact = '{"x":"\U0001D11E"}'.encode("utf-8")
        decode(br'{ "x" : "\uD834\uDD1E" }', len(compact))
        with self.assertRaises(WireError):
            decode(compact, len(compact) - 1)
        for depth, accepted in ((32, True), (33, False), (100_000, False)):
            for raw in (b"[" * depth + b"]" * depth, b'{"x":' * depth + b"0" + b"}" * depth):
                with self.subTest(depth=depth, raw=raw[:5]):
                    with nullcontext() if accepted else self.assertRaises(WireError):
                        decode(raw)
        decode(b"[" + b"0," * 65_534 + b"0]")
        with self.assertRaises(WireError):
            decode(b"[" + b"0," * 65_535 + b"0]")
        with self.assertRaises(WireError):
            parse_frame(
                br'{"payload":0,"type":"fixture","\u0070ayload":1}',
                tables={"fixture": {"payload": _fields.Field(lambda value: True, inner=_fields.PlainPayload(16))}},
            )

    def test_repeated_exact_fields_are_rejected_before_assignment(self):
        for line in (
            br'{"payload":0,"\u0070ayload":1}',
            br'{"nested":{"payload":0,"\u0070ayload":1}}',
        ):
            with self.subTest(line=line), self.assertRaises(WireError) as caught:
                self.parse(line)
            self.assertEqual(caught.exception.code, "core_error")
        field = _fields.Field(lambda value: True, inner=_fields.ExactPayload(16))
        with self.assertRaises(WireError):
            parse_frame(
                br'{"payload":0,"type":"fixture","\u0070ayload":1}',
                tables={"fixture": {"payload": field}},
            )
        self.assertEqual(
            self.parse(br'{"payload":1,"unknown":{"a":1e999,"a":"\ud800"}}')["payload"].value(),
            1,
        )

    def test_deferred_exact_duplicates_are_rejected_across_type(self):
        strict = _fields.Field(_fields._is_object, inner=_fields.ExactPayload(16))
        ordinary = _fields.Field(_fields._is_object, inner={"a": _fields.Field(_fields._is_str)})
        shaped = _fields.Field(_fields._is_object, inner={"a": strict})
        tables = {"fixture": {
            "shape": _fields.Field(_fields._is_str),
            "data": _fields.Field(_fields._is_object, inner=_fields.ByMember(
                "shape", {"exact": strict, "ordinary": ordinary, "shaped": shaped},
            )),
        }}
        raw = br'{"data":{"a":%s},"type":"fixture","\u0064ata":{"a":"ok"},"shape":"%s"}'
        for first, shape in ((b'"first"', b'exact'), (b'{"n":0,"n":1}', b'shaped')):
            with self.subTest(shape=shape):
                with self.assertRaises(WireError) as caught:
                    parse_frame(raw % (first, shape), tables=tables)
                self.assertEqual(caught.exception.code, "core_error")
        frame = parse_frame(raw % (br'"\ud800"', b'ordinary'), tables=tables)
        self.assertEqual(frame["data"], {"a": "ok"})

    def test_dynamic_deferred_shape_rejects_escaped_exact_duplicates(self):
        strict = _fields.Field(_fields._is_object, inner=_fields.ExactPayload(16))
        tables = {"fixture": {
            "shape": _fields.Field(_fields._is_str),
            "data": _fields.Field(_fields._is_object, inner=_fields.ByMember(
                "shape", _fields._EveryMember(strict),
            )),
        }}
        line = br'{"data":{"a":1},"type":"fixture","\u0064ata":{"a":2},"shape":"dynamic"}'
        with self.assertRaises(WireError) as caught:
            parse_frame(line, tables=tables)
        self.assertEqual(caught.exception.code, "core_error")

    def test_repeated_ordinary_deferred_members_use_bounded_memory(self):
        strict = _fields.Field(_fields._is_object, inner={"a": _fields.Field(
            _fields._is_object, inner=_fields.ExactPayload(16),
        )})
        ordinary = _fields.Field(_fields._is_object, inner={"a": _fields.Field(_fields._is_str)})
        tables = {"fixture": {
            "shape": _fields.Field(_fields._is_str),
            "data": _fields.Field(_fields._is_object, inner=_fields.ByMember(
                "shape", {"ordinary": ordinary, "strict": strict},
            )),
        }}
        earlier = b'"data":{},' * 65_536
        kind = b'"type":"fixture",'
        for prefix in (kind + earlier, earlier + kind):
            with self.subTest(type_first=prefix.startswith(kind)):
                line = b'{' + prefix + b'"data":{"a":"last"},"shape":"ordinary"}'
                tracemalloc.start()
                try:
                    frame = parse_frame(line, tables=tables)
                    peak = tracemalloc.get_traced_memory()[1]
                finally:
                    tracemalloc.stop()
                self.assertEqual(frame["data"], {"a": "last"})
                # The decoded ASCII frame dominates memory. Deferred offsets do not grow.
                self.assertLess(peak, len(line) + 64 * 1024)

    def test_overwritten_capped_projections_validate_strict_descendants(self):
        strict = _fields.Field(_fields._is_object, inner=_fields.ExactPayload(16))
        leaf = _fields.Field(_fields._is_object, inner={"payload": strict})
        parent = _fields.Field(_fields._is_object, inner={
            "plain": _fields.Field(_fields._is_str, counts_as_content=True), "child": leaf,
            "array": _fields.Field(_fields._is_list, inner=({"child": leaf},)),
        })
        capped = _fields.Field(_fields._is_object, inner={"parent": parent}, content_limit=4)
        tables = {"fixture": {"data": capped}}
        for invalid in (
            br'{"child":{"payload":{"a":0,"\u0061":1}}}',
            br'{"array":[{"child":{"payload":0,"payload":1}}]}',
        ):
            line = br'{"type":"fixture","data":{"parent":%s,"\u0070arent":{}}}' % invalid
            with self.subTest(invalid=invalid):
                with self.assertRaises(WireError) as caught:
                    parse_frame(line, tables=tables)
                self.assertEqual(caught.exception.code, "core_error")
        line = (
            br'{"data":{"parent":{"plain":"\ud800","child":"\ud800"},"parent":{}},'
            br'"type":"fixture"}'
        )
        self.assertEqual(parse_frame(line, tables=tables)["data"], {"parent": {}})

    def test_compact_utf8_depth_and_value_caps_are_inclusive(self):
        raw = br'    { "x" : "\uD834\uDD1E", "n" : 1.0, "z" : -0.0 }    '
        compact_size = len('{"x":"𝄞","n":1.0,"z":0}'.encode("utf-8"))
        self.assertEqual(self.decode(raw, compact_size), {"x": "𝄞", "n": 1, "z": 0})
        with self.assertRaises(WireError):
            self.decode(raw, compact_size - 1)

        for n in (32, 33):
            for opening, closing in ((b"[", b"]"), (b'{"x":', b"}")):
                nested = opening * n + b"0" + closing * n
                if n == 32:
                    self.decode(nested)
                else:
                    with self.assertRaises(WireError):
                        self.decode(nested)
        self.assertEqual(len(self.decode(b"[" + b"0," * 65_534 + b"0]")), 65_535)
        with self.assertRaises(WireError):
            self.decode(b"[" + b"0," * 65_535 + b"0]")

    def test_structured_output_compact_cap_is_one_mib(self):
        blob = b"x" * (1024 * 1024 - len(b'{"x":""}'))
        self.assertEqual(len(self.decode(b'{"x":"' + blob + b'"}')["x"]), len(blob))
        with self.assertRaises(WireError):
            self.decode(b'{"x":"' + blob + b'x"}')

    def test_exact_field_keeps_the_frame_cap(self):
        prefix = b'{"payload":{"n":1.0},"type":"fixture","answer":"'
        at_cap = prefix + b'a' * (CAP - 1 - len(prefix) - 2) + b'"}'
        tables = {"fixture": {"payload": _fields.Field(_fields._is_object, inner=_fields.ExactPayload(16))}}
        frame = parse_frame(at_cap, tables=tables)
        self.assertIs(type(frame["payload"].value()["n"]), int)
        _frame_reader._validate(frame, "fixture", tables["fixture"])
        with self.assertRaisesRegex(WireError, "over the 32 MiB limit"):
            parse_frame(at_cap + b" ", tables=tables)


class ExactSnapshotTest(unittest.TestCase):
    class CustomMapping(dict):
        def __init__(self, pairs):
            self.pairs = iter(pairs)
            self.iterations = 0

        def items(self):
            self.iterations += 1
            return self.pairs

    def test_snapshots_mutable_mappings_once_with_exact_decimal_tokens(self):
        inner = self.CustomMapping([("truth", True), ("n", 9007199254740993)])
        data = {"nested": (inner, decimal.Decimal("1.2e-308"), 1.25, -0.0, -(2**63))}
        snapshot = _exact_payload._snapshot_exact_object(data, 16 * 1024)
        data.clear()
        self.assertEqual(inner.iterations, 1)
        self.assertEqual(snapshot.compact(), b'{"nested":[{"truth":true,"n":9007199254740993},1.2E-308,1.25,0,-9223372036854775808]}')
        numbers = ExactPayloadTest.decode(snapshot.compact())["nested"]
        self.assertEqual(numbers[1:3], [decimal.Decimal("1.2e-308"), decimal.Decimal("1.25")])

    def test_run_frame_carries_the_report_spec_and_its_opt_in(self):
        from agent_subprocess import ReportSpec, ReportType

        run = request(reports=ReportSpec((ReportType("checks_finished", {"passed": "boolean"}),)))
        frame, opt_ins = _requests.RunOperation("r1", run, tags_fit=None).prepare(100)
        self.assertEqual(opt_ins, frozenset({"reports"}))
        self.assertTrue(frame.endswith(
            b',"reports":{"reports":[{"name":"checks_finished","fields":{"passed":"boolean"}}]}}\n'))
        self.assertEqual(json.loads(frame)["type"], "run")
        self.assertNotIn(b'"reports"', encode_run("r1", request()))

    def test_run_frame_snapshots_the_schema_once(self):
        source = self.CustomMapping([("precision", decimal.Decimal("0.1234567890123456789"))])
        run = request(output_schema={"private_schema": source})
        operation = _requests.RunOperation("r1", run, tags_fit=None)
        frame, opt_ins = operation.prepare(100)
        self.assertEqual(opt_ins, frozenset({"output_schema"}))
        self.assertEqual(source.iterations, 1)
        self.assertIn(b'"private_schema":{"precision":0.1234567890123456789}', frame)
        self.assertNotIn("private_schema", repr(run))

        fixed = request(output_schema={"private_schema": {"precision": decimal.Decimal("0.1234567890123456789")}})
        with mock.patch.object(_outbound, "MAX_OUTBOUND_FRAME_BYTES", len(frame) - 1):
            with self.assertRaises(WireError) as error:
                encode_run("r1", fixed)
            self.assertEqual(error.exception.code, "invalid_request")

    def test_aliased_containers_are_read_once_and_each_occurrence_counts(self):
        expected = b'{"a":[{"n":1}],"b":[{"n":1}]}'

        class SingleReadList(list):
            def __iter__(self):
                self.reads = getattr(self, "reads", 0) + 1
                if self.reads != 1:
                    raise AssertionError("list read more than once")
                return super().__iter__()

        for limit in (None, "bytes", "values", "depth"):
            inner = self.CustomMapping([("n", 1)])
            shared = SingleReadList([inner])
            source = {"a": shared, "b": shared}
            byte_limit = len(expected) - (limit == "bytes")
            # The root and two copies of the shared subtree take seven values.
            values = mock.patch.object(_exact_payload, "_MAX_EXACT_VALUES", 6) if limit == "values" else nullcontext()
            if limit == "depth":
                for _ in range(30):
                    source["b"] = [source["b"]]
                byte_limit = 1024
            with self.subTest(limit=limit), values:
                if limit is None:
                    snapshot = _exact_payload._snapshot_exact_object(source, byte_limit)
                    self.assertEqual(snapshot.compact(), expected)
                else:
                    with self.assertRaises(WireError) as caught:
                        _exact_payload._snapshot_exact_object(source, byte_limit)
                    self.assertEqual(caught.exception.code, "invalid_request")
                self.assertEqual(inner.iterations, 1)
                self.assertEqual(shared.reads, 1)

    def test_numeric_subclasses_use_base_values(self):
        def fake_token(self):
            return "99"

        class Choice(IntEnum):
            TWO = 2
            TOO_LARGE = 2**63
            __str__ = __repr__ = fake_token

            def __int__(self):
                return 99

        class Float(float):
            __str__ = __repr__ = fake_token

            def __float__(self):
                return 99.0

        class Decimal(decimal.Decimal):
            __str__ = __repr__ = fake_token

            def __format__(self, _spec):
                return fake_token(self)

        values = [Choice.TWO, Float(1.25), Decimal("1.20E-7"), True, False]
        snapshot = _exact_payload._snapshot_exact_object({"numbers": values}, 128)
        self.assertEqual(snapshot.compact(), b'{"numbers":[2,1.25,1.20E-7,true,false]}')
        numbers = snapshot.value()["numbers"]
        self.assertIs(type(numbers[0]), int)
        self.assertIs(type(numbers[2]), decimal.Decimal)
        self.assertIs(numbers[3], True)
        self.assertIs(numbers[4], False)
        for value in (
            Choice.TOO_LARGE, Float("inf"), Float("nan"), Float(1e19),
            Decimal("NaN"), Decimal("1e-999"),
        ):
            with self.assertRaises(WireError) as caught:
                _exact_payload._snapshot_exact_object({"n": value}, 128)
            self.assertEqual(caught.exception.code, "invalid_request")

    def test_payload_records_and_errors_redact_the_payload(self):
        marker = "FIXTURE-PAYLOAD-f5ad"
        snapshot = _exact_payload._snapshot_exact_object({"data": marker}, 128)
        frame = ExactPayloadTest.parse(b'{"payload":' + snapshot.compact() + b'}')
        decoded = frame["payload"]
        self.assertEqual(decoded.value()["data"], marker)
        with self.assertRaises(WireError) as caught:
            ExactPayloadTest.parse(b'{"payload":' + snapshot.compact() + b'}', 3)
        for value in (snapshot, decoded, frame, caught.exception):
            self.assertNotIn(marker, repr(value))

    def test_unrepresentable_requests_are_invalid_without_leaking_values(self):
        cycle = {"secret": []}
        cycle["secret"].append(cycle)
        for value in (
            [], cycle, {"secret": {1: "secret"}},
            {"secret": self.CustomMapping([("x", 1), ("x", 2)])},
            {"secret": {"secret"}}, {"secret": object()}, {"secret": "\ud800"},
            {"\ud800": "secret"}, {"secret": 2**63}, {"secret": -(2**63) - 1},
            {"secret": decimal.Decimal("1e-999")}, {"secret": float("inf")}, {"secret": float("nan")},
        ):
            with self.assertRaises(WireError) as caught:
                encode_run("r1", request(output_schema=value))
            self.assertEqual(caught.exception.code, "invalid_request")
            self.assertNotIn("secret", str(caught.exception))
            self.assertIsNone(caught.exception.__context__)

    def test_schema_budget_counts_compact_utf8_and_repeated_values(self):
        shared = {"k": "𝄞\n"}
        source = {"x": [shared, shared]}
        expected = '{"x":[{"k":"𝄞\\n"},{"k":"𝄞\\n"}]}'.encode("utf-8")
        self.assertEqual(_exact_payload._snapshot_exact_object(source, len(expected)).compact(), expected)
        with self.assertRaises(WireError):
            _exact_payload._snapshot_exact_object(source, len(expected) - 1)
        schema = {"x": "x" * (16 * 1024 - len(b'{"x":""}'))}
        self.assertEqual(len(_exact_payload._snapshot_exact_object(schema, 16 * 1024).compact()), 16 * 1024)
        schema["x"] += "x"
        with self.assertRaises(WireError):
            _exact_payload._snapshot_exact_object(schema, 16 * 1024)

    def test_depth_and_value_caps_allow_the_boundary_only(self):
        source = {"x": 0}
        for _ in range(31):
            source = {"x": source}
        _exact_payload._snapshot_exact_object(source, 16 * 1024)
        with self.assertRaises(WireError):
            _exact_payload._snapshot_exact_object({"x": source}, 16 * 1024)

        source = {"x": [0] * 65_534}
        _exact_payload._snapshot_exact_object(source, 1024 * 1024)
        source["x"].append(0)
        with self.assertRaises(WireError):
            _exact_payload._snapshot_exact_object(source, 1024 * 1024)


class HandshakeTest(unittest.TestCase):
    def test_hello_is_converted_and_unknown_fields_are_ignored(self):
        stream = InboundFrames("r1", "claude")
        self.assertEqual(
            stream.accept(dump({**HELLO, "future": True})), Hello(1, "0.4.0", CURRENT)
        )

    def test_hello_must_come_first_and_be_valid(self):
        bad_hellos = {
            "event first": event(1),
            "finished first": {"type": "finished", "result": RESULT},
            "wrong protocol": {**HELLO, "protocol": 2},
            "protocol zero": {**HELLO, "protocol": 0},
            "protocol float": {**HELLO, "protocol": 1.0},
            "protocol bool": {**HELLO, "protocol": True},
            "protocol missing": {"type": "hello", "core_version": "0.4.0"},
            "version missing": {"type": "hello", "protocol": 1},
            "version number": {**HELLO, "core_version": 4},
            "version shape": {**HELLO, "core_version": "0.4"},
            "version trailing newline": {**HELLO, "core_version": "0.4.0\n"},
            "version suffix": {**HELLO, "core_version": "0.4.0 dev"},
        }
        for name, frame in bad_hellos.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    InboundFrames("r1", "claude").accept(dump(frame))
                self.assertEqual(caught.exception.code, "core_error")

    def test_prerelease_and_build_versions_are_accepted(self):
        for version in ("0.4.0-rc.1", "1.2.3+build.5", "10.0.0-alpha+x"):
            self.assertEqual(
                InboundFrames()
                .accept(dump({**HELLO, "core_version": version}))
                .core_version,
                version,
            )

    def test_a_second_hello_is_out_of_order(self):
        with self.assertRaises(WireError):
            run_stream().accept(dump(HELLO))


class ReportFrameTest(unittest.TestCase):
    """Each check on an inbound report fails closed as core_error."""

    FIELDS = {"label": "string", "ratio": "number", "count": "integer", "passed": "boolean"}

    def stream(self, fields=None) -> InboundFrames:
        from agent_subprocess import ReportSpec, ReportType

        spec = ReportSpec((ReportType("done", self.FIELDS if fields is None else fields),))
        stream = InboundFrames("r1", "claude", frozenset({"reports"}), spec)
        stream.accept(dump(HELLO))
        return stream

    def frame(self, fields, **members) -> bytes:
        event = {"type": "event", "run_id": "r1", "provider": "claude", "sequence": 1,
                 "kind": "report", "report": {"name": "done", "fields": fields}, **members}
        return dump(event)

    def valid(self, **changes) -> dict:
        return {"label": "é" * 512, "ratio": 2, "count": 3, "passed": True, **changes}

    def test_declared_fields_at_their_limits_are_accepted(self):
        for ratio in (2, 1.5):
            with self.subTest(ratio=ratio):
                event = self.stream().accept(self.frame(self.valid(ratio=ratio)))
                self.assertEqual(event.report.fields["label"], "é" * 512)
                self.assertEqual(type(event.report.fields["ratio"]), int if ratio == 2 else decimal.Decimal)

    def test_each_report_defect_is_a_core_error(self):
        missing = self.valid()
        del missing["passed"]
        # A "report" member replaces the whole payload the helper builds.
        cases = {
            "extra payload key": (None, {"report": {"name": "done", "fields": self.valid(), "z": 1}}),
            "undeclared name": (None, {"report": {"name": "other", "fields": self.valid()}}),
            "fields not an object": (None, {"report": {"name": "done", "fields": [1]}}),
            "integer for boolean": (self.valid(passed=1), {}),
            "integer for string": (self.valid(label=1), {}),
            "missing declared field": (missing, {}),
            "extra field": (self.valid(extra=1), {}),
            "string over 1024 bytes": (self.valid(label="é" * 512 + "x"), {}),
            "fraction for integer": (self.valid(count=1.5), {}),
            "string for number": (self.valid(ratio="2"), {}),
            "activity on a report": (self.valid(), {"activity": "thinking"}),
        }
        for name, (fields, members) in cases.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    self.stream().accept(self.frame(fields, **members))
                self.assertEqual(caught.exception.code, "core_error")

    def test_report_frames_over_16_kib_are_refused(self):
        fields = {f"f{index}": "string" for index in range(16)}
        values = {name: "x" * 1024 for name in fields}
        with self.assertRaises(WireError) as caught:
            self.stream(fields).accept(self.frame(values))
        self.assertEqual(caught.exception.code, "core_error")

    def test_an_unknown_declared_kind_is_a_core_error(self):
        with self.assertRaises(WireError) as caught:
            self.stream({"when": "date"}).accept(self.frame({"when": "today"}))
        self.assertEqual(caught.exception.code, "core_error")


class FeatureTest(unittest.TestCase):
    """hello.features gates opt-in requests; opt-in values need the opt-in."""

    def assert_core_error(self, stream: InboundFrames, frame: dict) -> None:
        with self.assertRaises(WireError) as caught:
            stream.accept(dump(frame))
        self.assertEqual(caught.exception.code, "core_error")

    def test_features_are_read_and_a_hello_without_them_is_an_older_core(self):
        self.assert_core_error(InboundFrames(), {k: v for k, v in HELLO.items() if k != "features"})
        listed = {**HELLO, "features": [*CURRENT, "a_future_feature"]}
        self.assertEqual(
            InboundFrames().accept(dump(listed)).features,
            (*CURRENT, "a_future_feature"),
        )

    def test_malformed_features_fail_the_handshake(self):
        for features in ([1], "output_schema", ["Output"], ["x", "x"], [""], [["x"]], None):
            with self.subTest(features=features):
                self.assert_core_error(InboundFrames(), {**HELLO, "features": features})

    def test_a_run_opts_into_exactly_the_session_fields_it_sets(self):
        uuid = "0f8fad5b-d9cb-469f-a165-70867728950e"
        cases = (
            ({}, frozenset()),
            ({"session": "ephemeral"}, frozenset()),
            ({"session": "persistent"}, frozenset({"session"})),
            ({"session": "persistent", "resume_session_id": uuid}, frozenset({"session", "resume_session_id"})),
        )
        for fields, expected in cases:
            with self.subTest(**fields):
                self.assertEqual(_requests.RunOperation("r1", request(**fields), tags_fit=None).prepare(100)[1], expected)

    def test_an_opt_in_the_core_does_not_list_fails_the_handshake(self):
        for listed in (None, [], ["other_feature"]):
            hello = {**HELLO, "features": listed}
            if listed is None:
                del hello["features"]
            with self.subTest(listed=listed):
                stream = InboundFrames("r1", "claude", frozenset({"test_feature"}))
                self.assert_core_error(stream, hello)
        stream = InboundFrames("r1", "claude", frozenset({"test_feature"}))
        self.assertEqual(
            stream.accept(dump({**HELLO, "features": [*CURRENT, "test_feature"]})).features,
            (*CURRENT, "test_feature"),
        )

    def test_unsolicited_opt_in_values_are_frame_errors(self):
        failed = {**RESULT, "status": "failed", "text": None}
        frames = {
            "report event": event(1, "report", report={"name": "n", "fields": {}}),
            "report member": event(1, report={"name": "n", "fields": {}}),
            "structured output": {
                "type": "finished",
                "result": {**RESULT, "structured_output": {"answer": 1}},
            },
            "output_invalid": {
                "type": "finished",
                "result": {**failed, "error": {"code": "output_invalid", "message": "x"}},
            },
            "session_not_found": {
                "type": "finished",
                "result": {**failed, "error": {"code": "session_not_found", "message": "x"}},
            },
        }
        for name, frame in frames.items():
            with self.subTest(name):
                self.assert_core_error(run_stream(), frame)

    def test_an_inventory_never_carries_an_opt_in_code(self):
        for code in ("session_not_found", "output_invalid"):
            stream = InboundFrames()
            stream.accept(dump(HELLO))
            error = {"code": code, "message": "x"}
            self.assert_core_error(stream, inventory(info("codex", error=error), info("claude")))

    def test_an_opted_in_value_is_not_refused(self):
        stream = InboundFrames("r1", "claude", frozenset({"output_schema"}))
        stream.accept(dump(HELLO))
        frame = {"type": "finished", "result": {**RESULT, "structured_output": {}}}
        self.assertEqual(stream.accept(dump(frame)).result.structured_output, {})

    def test_schema_result_presence_follows_status(self):
        failed = {**RESULT, "status": "failed", "text": None,
                  "error": {"code": "output_invalid", "message": "No final object."}}
        for raw in (RESULT, {**RESULT, "structured_output": None},
                    {**RESULT, "structured_output": []}, {**failed, "structured_output": {}}):
            with self.subTest(raw=raw):
                stream = InboundFrames("r1", "claude", frozenset({"output_schema"}))
                stream.accept(dump(HELLO))
                self.assert_core_error(stream, {"type": "finished", "result": raw})

        stream = InboundFrames("r1", "claude", frozenset({"output_schema"}))
        stream.accept(dump(HELLO))
        result = stream.accept(dump({"type": "finished", "result": failed})).result
        self.assertEqual(result.error.code, "output_invalid")
        self.assertIsNone(result.structured_output)

    def test_schema_result_compact_cap_and_repr(self):
        for extra in (0, 1):
            payload = {"private_output": "x" * (1024 * 1024 - len(dump({"private_output": ""})) + extra)}
            stream = InboundFrames("r1", "claude", frozenset({"output_schema"}))
            stream.accept(dump(HELLO))
            frame = {"type": "finished", "result": {**RESULT, "structured_output": payload}}
            if extra:
                self.assert_core_error(stream, frame)
            else:
                result = stream.accept(dump(frame)).result
                self.assertEqual(result.structured_output, payload)
                self.assertNotIn("private_output", repr(result))

    def test_opt_in_fields_need_their_feature_in_hello(self):
        stream = InboundFrames("r1", "claude", frozenset({"resume_session_id"}))
        self.assert_core_error(stream, {**HELLO, "features": ["resume_session_id"]})
        stream = InboundFrames("r1", "claude", frozenset({"resume_session_id"}))
        self.assertEqual(stream.accept(dump(HELLO)).features, CURRENT)

    def test_resume_errors_need_a_resume_not_just_a_session(self):
        failed = {**RESULT, "status": "failed", "text": None}
        hello = HELLO
        for code in ("session_not_found", "session_busy"):
            with self.subTest(code=code):
                error = {"code": code, "message": "x"}
                frame = {"type": "finished", "result": {**failed, "error": error}}
                fresh = InboundFrames("r1", "claude", frozenset({"session"}))
                fresh.accept(dump(hello))
                self.assert_core_error(fresh, frame)
                resumed = InboundFrames("r1", "claude", frozenset({"session", "resume_session_id"}))
                resumed.accept(dump(hello))
                self.assertEqual(resumed.accept(dump(frame)).result.error.code, code)

    def test_a_configured_run_can_be_busy_without_a_resume(self):
        hello = HELLO
        for code in ("session_not_found", "session_busy"):
            with self.subTest(code=code):
                frame = {"type": "finished", "result": {**RESULT, "status": "failed", "text": None,
                                                        "error": {"code": code, "message": "x"}}}
                stream = InboundFrames("r1", "claude", frozenset({"workspace_trusted"}))
                stream.accept(dump(hello))
                if code == "session_busy":
                    self.assertEqual(stream.accept(dump(frame)).result.error.code, code)
                else:
                    self.assert_core_error(stream, frame)
        # Image and usage guard runs never reach the control route, which claims the ID.
        frame["result"]["error"]["code"] = "session_busy"
        for field in ("images", "max_used_percent"):
            with self.subTest(field=field):
                stream = InboundFrames("r1", "claude", frozenset({"workspace_trusted", field}))
                stream.accept(dump(HELLO))
                self.assert_core_error(stream, frame)

    def test_a_configured_control_frame_is_parsed_once(self):
        stream = InboundFrames("r1", "claude", frozenset({"workspace_trusted"}))
        stream.accept(dump(HELLO))
        stream.select_credit(False)
        notice = {"type": "session_event", "session_ref": "r1", "provider": "claude", "sequence": 1,
                  "turn_id": None, "kind": "notice", "data": {"reason": "events_discarded", "count": 1}}
        with mock.patch.object(_inbound, "parse_frame", wraps=parse_frame) as first, \
                mock.patch.object(_session, "parse_frame", wraps=parse_frame) as second:
            stream.accept(dump(notice))
        self.assertEqual((first.call_count, second.call_count), (1, 0))


class RunFramesTest(unittest.TestCase):
    def test_events_become_public_events_with_the_wire_sequence(self):
        stream = run_stream()
        self.assertEqual(
            stream.accept(dump(event(1, text=None, activity=None))),
            RunEvent("r1", "claude", 1, "started"),
        )
        self.assertEqual(
            stream.accept(dump(event(2, "activity", activity="turn_started"))),
            RunEvent("r1", "claude", 2, "activity", activity="turn_started"),
        )
        self.assertEqual(
            stream.accept(dump(event(3, "answer_delta", text="Re"))),
            RunEvent("r1", "claude", 3, "answer_delta", text="Re"),
        )
        self.assertEqual(
            stream.accept(dump(event(4, "answer_snapshot", text="Ready", extra=1))),
            RunEvent("r1", "claude", 4, "answer_snapshot", text="Ready"),
        )

    def test_finished_converts_to_the_0_3_result(self):
        finished = run_stream().accept(
            dump(
                {
                    "type": "finished",
                    "result": {
                        **RESULT,
                        "native_session_id": "s1",
                        "actual_model": "m",
                        "usage": {"output_tokens": 2},
                        "future": 1,
                    },
                    "truncated": True,
                }
            )
        )
        self.assertEqual(
            finished,
            Finished(
                RunResult(
                    "r1", "claude", "succeeded", "Ready.", None, "s1", "m",
                    {"output_tokens": 2},
                ),
                truncated=True,
            ),
        )  # fmt: skip

    def test_failed_result_carries_its_error_and_no_text(self):
        finished = run_stream().accept(
            dump(
                {
                    "type": "finished",
                    "result": {
                        **RESULT,
                        "status": "timed_out",
                        "text": None,
                        "error": {"code": "timeout", "message": "Too slow."},
                    },
                }
            )
        )
        self.assertEqual(
            finished,
            Finished(
                RunResult(
                    "r1", "claude", "timed_out", None, RunError("timeout", "Too slow.")
                )
            ),
        )

    def test_events_must_match_the_run_and_count_up_from_one(self):
        bad_events = {
            "other run": event(1, run_id="r2"),
            "other provider": event(1, provider="codex"),
            "starts at 2": event(2),
            "starts at 0": event(0),
            "bool sequence": event(True),
            "unknown kind": event(1, "finished"),
            "bad run id": event(1, run_id="a b"),
            "delta without text": event(1, "answer_delta"),
            "snapshot with null text": event(1, "answer_snapshot", text=None),
            "activity without name": event(1, "activity"),
            "activity empty": event(1, "activity", activity=""),
            "empty activity on started": event(1, activity=""),
            "stream_truncated": event(1, "activity", activity="stream_truncated"),
            "text not a string": event(1, "answer_delta", text=5),
        }
        for name, frame in bad_events.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    run_stream().accept(dump(frame))
                self.assertEqual(caught.exception.code, "core_error")

    def test_a_gap_or_repeat_in_the_sequence_is_rejected(self):
        for second in (1, 3):
            with self.subTest(second):
                stream = run_stream()
                stream.accept(dump(event(1)))
                with self.assertRaises(WireError):
                    stream.accept(dump(event(second)))

    def test_results_must_match_identity_and_status(self):
        bad_results = {
            "other run": {**RESULT, "run_id": "r2"},
            "other provider": {**RESULT, "provider": "codex"},
            "unknown status": {**RESULT, "status": "done"},
            "success without text": {**RESULT, "text": None},
            "success with error": {
                **RESULT, "error": {"code": "timeout", "message": "x"}
            },
            "failure with text": {
                **RESULT, "status": "failed", "error": {"code": "core_error", "message": "x"}
            },
            "failure without error": {**RESULT, "status": "failed", "text": None},
            "unknown error code": {
                **RESULT, "status": "failed", "text": None,
                "error": {"code": "mystery", "message": "x"},
            },
            "empty error message": {
                **RESULT, "status": "failed", "text": None,
                "error": {"code": "core_error", "message": ""},
            },
            "missing text": {k: v for k, v in RESULT.items() if k != "text"},
            "negative usage": {**RESULT, "usage": {"output_tokens": -1}},
            "fractional usage": {**RESULT, "usage": {"output_tokens": 1.5}},
            "bool usage": {**RESULT, "usage": {"output_tokens": True}},
            "model not text": {**RESULT, "actual_model": 3},
        }  # fmt: skip
        for name, result in bad_results.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    run_stream().accept(dump({"type": "finished", "result": result}))
                self.assertEqual(caught.exception.code, "core_error")

    def test_finished_shape_must_match_the_operation(self):
        bad = {
            "inventory shape for a run": inventory(info("codex"), info("claude")),
            "neither shape": {"type": "finished"},
            "result not an object": {"type": "finished", "result": "ok"},
        }  # fmt: skip
        for name, frame in bad.items():
            with self.subTest(name):
                with self.assertRaises(WireError):
                    run_stream().accept(dump(frame))

    def test_nothing_is_accepted_after_finished(self):
        stream = run_stream()
        stream.accept(dump({"type": "finished", "result": RESULT}))
        for frame in (event(1), {"type": "finished", "result": RESULT}, HELLO):
            with self.assertRaises(WireError):
                stream.accept(dump(frame))

    def test_unknown_and_wrong_direction_types_are_rejected(self):
        for kind in ("run", "cancel", "list_providers", "mystery"):
            with self.subTest(kind):
                with self.assertRaises(WireError):
                    run_stream().accept(dump({"type": kind}))

    def test_an_event_is_rejected_for_an_inventory(self):
        stream = InboundFrames()
        stream.accept(dump(HELLO))
        with self.assertRaises(WireError):
            stream.accept(dump(event(1)))


class InventoryTest(unittest.TestCase):
    def finish(self, frame: dict) -> Finished:
        stream = InboundFrames()
        stream.accept(dump(HELLO))
        return stream.accept(dump(frame))

    def test_inventory_exposes_features_and_defaults_to_empty_for_old_cores(self):
        codex, claude = self.finish(inventory(
            info("codex"), info("claude", features=["interactive", "interactive_full_access"]),
        )).result
        self.assertEqual(codex.features, ())
        self.assertEqual(claude.features, ("interactive", "interactive_full_access"))

    def test_inventory_converts_to_the_0_3_provider_info(self):
        window = {
            "kind": "session",
            "used_percent": 12.5,
            "resets_at": "2026-11-07T02:40:00+00:00",
            "window_minutes": 300,
        }
        finished = self.finish(
            inventory(
                info(
                    "codex",
                    executable="/opt/tools/codex",
                    version="codex-cli 0.171.0",
                    compatible=True,
                    auth_status="signed_in",
                    plan="plus",
                    limits=[window, {**window, "kind": "weekly", "resets_at": None}],
                    usage_status="available",
                ),
                info(
                    "claude",
                    error={"code": "cli_missing", "message": "Install the CLI."},
                ),
            )
        )
        reset = datetime(2026, 11, 7, 2, 40, tzinfo=timezone.utc)
        self.assertEqual(
            finished,
            Finished(
                (
                    ProviderInfo(
                        "codex",
                        Path("/opt/tools/codex"),
                        "codex-cli 0.171.0",
                        True,
                        "signed_in",
                        "plus",
                        (
                            RateLimitWindow("session", 12.5, reset, 300),
                            RateLimitWindow("weekly", 12.5, None, 300),
                        ),
                        "available",
                    ),
                    ProviderInfo(
                        "claude",
                        error=RunError("cli_missing", "Install the CLI."),
                        usage_status="unavailable",
                    ),
                )
            ),
        )

    def test_reset_times_become_aware_utc_datetimes(self):
        window = {
            "kind": "session",
            "used_percent": 0,
            "window_minutes": 60,
        }
        for text in ("2026-11-07T04:40:00+02:00", "2026-11-07T02:40:00Z"):
            finished = self.finish(
                inventory(
                    info("codex", limits=[{**window, "resets_at": text}]),
                    info("claude"),
                )
            )
            reset = finished.result[0].limits[0].resets_at
            self.assertEqual(reset, datetime(2026, 11, 7, 2, 40, tzinfo=timezone.utc))
            self.assertEqual(reset.utcoffset(), timedelta(0))
            self.assertIs(reset.tzinfo, timezone.utc)

    def test_invalid_inventories_are_rejected(self):
        window = {
            "kind": "session",
            "used_percent": 1,
            "resets_at": None,
            "window_minutes": 5,
        }
        bad = {
            "reversed": inventory(info("claude"), info("codex")),
            "one entry": inventory(info("codex")),
            "three entries": inventory(info("codex"), info("claude"), info("claude")),
            "not a list": {"type": "finished", "providers": {}},
            "entry not an object": inventory(info("codex"), "claude"),
            "unknown auth status": inventory(info("codex", auth_status="maybe"), info("claude")),
            "compatible not bool": inventory(info("codex", compatible=1), info("claude")),
            "missing field": inventory(
                {k: v for k, v in info("codex").items() if k != "plan"}, info("claude")
            ),
            "bad error": inventory(info("codex", error={"code": "x", "message": "y"}), info("claude")),
            "naive reset": inventory(
                info("codex", limits=[{**window, "resets_at": "2026-11-07T02:40:00"}]),
                info("claude"),
            ),
            "garbled reset": inventory(
                info("codex", limits=[{**window, "resets_at": "soon"}]), info("claude")
            ),
            "percent over 100": inventory(
                info("codex", limits=[{**window, "used_percent": 101}]), info("claude")
            ),
            "zero minutes": inventory(
                info("codex", limits=[{**window, "window_minutes": 0}]), info("claude")
            ),
            "unknown kind": inventory(
                info("codex", limits=[{**window, "kind": "daily"}]), info("claude")
            ),
            "run shape": {"type": "finished", "result": RESULT},
        }  # fmt: skip
        for name, frame in bad.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    self.finish(frame)
                self.assertEqual(caught.exception.code, "core_error")

    def test_messages_never_quote_frame_contents(self):
        secret = "SECRET-PROMPT-TEXT"
        with self.assertRaises(WireError) as caught:
            run_stream().accept(dump(event(1, "answer_delta", text=7, extra=secret)))
        self.assertNotIn(secret, caught.exception.message)
        with self.assertRaises(WireError) as caught:
            parse_frame(f"{secret} \xff".encode("latin-1"))
        self.assertNotIn(secret, caught.exception.message)


class OutboundLimitsTest(unittest.TestCase):
    def test_the_limits_are_the_documented_ones(self):
        self.assertEqual(MAX_OUTBOUND_FRAME_BYTES, OUTBOUND_CAP)
        self.assertEqual(MAX_INBOUND_FRAME_BYTES, CAP)

    def prompt_of(self, frame_bytes: int) -> str:
        """A prompt that makes the run frame `frame_bytes` long, with 2-byte letters."""
        room = frame_bytes - len(encode_run("r1", request("")))
        return "é" * (room // 2) + "a" * (room % 2)

    def test_the_limit_counts_bytes_not_characters(self):
        for size in (OUTBOUND_CAP, OUTBOUND_CAP - 1):
            self.assertEqual(len(encode_run("r1", request(self.prompt_of(size)))), size)
        for size in (OUTBOUND_CAP + 1, OUTBOUND_CAP + 2):
            with self.assertRaises(WireError) as caught:
                encode_run("r1", request(self.prompt_of(size)))
            self.assertEqual(caught.exception.code, "invalid_request")
        # Fewer characters than the limit, more bytes than the limit.
        with self.assertRaises(WireError):
            encode_run("r1", request("é" * (OUTBOUND_CAP * 3 // 4)))

    def test_an_oversized_integer_deadline_is_an_invalid_request(self):
        for call in (
            lambda: encode_run("r1", request(deadline_seconds=10**400)),
            lambda: encode_list_providers(False, 10**400),
            lambda: encode_run("r1", request(deadline_seconds=-(10**400))),
        ):
            with self.assertRaises(WireError) as caught:
                call()
            self.assertEqual(caught.exception.code, "invalid_request")

    def test_wire_fields_must_have_their_wire_types(self):
        cases = {
            "model number": lambda: encode_run("r1", request(model=123)),
            "effort list": lambda: encode_run("r1", request(effort=["low"])),
            "run id": lambda: encode_run("a b", request()),
            "run id empty": lambda: encode_run("", request()),
            "run id newline": lambda: encode_run("r1\n", request()),
            "run id type": lambda: encode_run(7, request()),
            "usage flag 1": lambda: encode_list_providers(1, 5),
            "empty argv": lambda: encode_run("r1", request(), []),
            "empty program": lambda: encode_run("r1", request(), [""]),
            "argv item type": lambda: encode_run("r1", request(), ["/bin/x", 5]),
            "inventory unknown provider": lambda: encode_list_providers(
                False, 5, {"gemini": ["/bin/x"]}
            ),
            "inventory empty argv": lambda: encode_list_providers(
                False, 5, {"codex": ()}
            ),
        }
        for name, call in cases.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    call()
                self.assertEqual(caught.exception.code, "invalid_request")

    def test_settings_the_wire_cannot_carry_are_unsupported(self):
        cases = {
            "permissions None": lambda: encode_run("r1", request(permissions=None)),
            "permissions number": lambda: encode_run("r1", request(permissions=7)),
            "unknown provider": lambda: encode_run("r1", request(provider="gemini")),
            "provider unhashable": lambda: encode_run("r1", request(provider=[])),
        }
        for name, call in cases.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    call()
                self.assertEqual(caught.exception.code, "unsupported_setting")

    def test_one_normalizer_turns_paths_and_argv_into_wire_lists(self):
        for executable, expected in (
            ("/opt/claude", ["/opt/claude"]),
            (Path("/opt/claude"), [str(Path("/opt/claude"))]),
            (("/opt/claude", "--flag", ""), ["/opt/claude", "--flag", ""]),
            ([Path("/opt/node"), "run.js"], [str(Path("/opt/node")), "run.js"]),
        ):
            with self.subTest(executable):
                self.assertEqual(
                    json.loads(encode_run("r1", request(), executable))["executable"],
                    expected,
                )
                self.assertEqual(
                    json.loads(encode_list_providers(False, 5, {"codex": executable}))[
                        "executables"
                    ],
                    {"codex": expected},
                )

    def test_semantics_that_the_core_decides_are_still_encoded(self):
        frame = encode_run(
            "r1",
            request(
                "", cwd="/does/not/exist", model="not a model", permissions="admin"
            ),
        )
        self.assertEqual(json.loads(frame)["permissions"], "admin")
        encode_run("r1", request("nul\x00byte", effort="max"))
        self.assertIn(b"\\u0000", encode_run("r1", request("nul\x00byte")))
        encode_run("r1", request("x" * (2 * 1024 * 1024)))  # over 1 MiB, under 8 MiB


class AuthSourceTest(unittest.TestCase):
    def test_inventory_and_run_decode_literal_categories_and_older_cores(self):
        for source in ("subscription", "api_key", None):
            with self.subTest(source=source):
                field = {} if source is None else {"auth_source": source}
                stream = InboundFrames()
                stream.accept(dump(HELLO))
                providers = stream.accept(dump(inventory(info("codex", **field), info("claude"))))
                run = run_stream().accept(dump({"type": "finished", "result": {**RESULT, **field}}))
                self.assertEqual(providers.result[0].auth_source, source)
                self.assertIsNone(providers.result[1].auth_source)
                self.assertEqual(run.result.auth_source, source)

    def test_old_decoder_skips_the_additive_members(self):
        response = dump({"type": "finished", "result": {**RESULT, "auth_source": "subscription"}})
        providers = dump(inventory(info("codex", auth_source="api_key"), info("claude")))
        result_table = _frame_reader.frames.RUN_FINISHED["result"].inner
        old_result = {key: field for key, field in result_table.items() if key != "auth_source"}
        old_provider = {key: field for key, field in _frame_reader._PROVIDER_INFO.items() if key != "auth_source"}
        with mock.patch.dict(result_table, old_result, clear=True), mock.patch.dict(
            _frame_reader._PROVIDER_INFO, old_provider, clear=True,
        ):
            self.assertEqual(parse_frame(response)["result"], RESULT)
            self.assertEqual(parse_frame(providers, "inventory")["providers"], [
                info("codex"), info("claude"),
            ])

    def test_unknown_auth_source_is_rejected(self):
        response = {"type": "finished", "result": {**RESULT, "auth_source": "oauth_token"}}
        with self.assertRaises(WireError):
            run_stream().accept(dump(response))

        stream = InboundFrames()
        stream.accept(dump(HELLO))
        with self.assertRaises(WireError):
            stream.accept(dump(inventory(info("codex", auth_source="oauth_token"), info("claude"))))


class UnknownMembersTest(unittest.TestCase):
    """Unknown members are checked as JSON syntax only, like the Rust codec."""

    DEEP = "[" * 100_000 + "]" * 100_000

    def test_valid_extensions_never_fail_a_frame(self):
        extensions = [
            "5" + "0" * 5000,
            "1e1000",
            "-1e1000",
            self.DEEP,
            '{"a":[1,2,{"b":null}],"c":"\\ud800"}',
            '"\\u00e9\\n"',
            " [ ] ",
            " { } ",
            "true",
        ]
        for value in extensions:
            with self.subTest(value[:30]):
                frame = f'{{"type":"hello","protocol":1,"core_version":"0.4.0"{LISTED},"x":{value}}}'
                self.assertEqual(
                    InboundFrames().accept(frame.encode()), Hello(1, "0.4.0", CURRENT)
                )

    def test_extensions_inside_nested_known_objects_are_skipped_too(self):
        deep = self.DEEP
        result = (
            '{"run_id":"r1","provider":"claude","status":"succeeded","text":"ok",'
            f'"error":null,"future":{deep},"usage":{{"n":1}}}}'
        )
        stream = run_stream()
        finished = stream.accept(
            f'{{"type":"finished","result":{result},"x":1e999}}'.encode()
        )
        self.assertEqual(finished.result.text, "ok")
        entry = (
            '{{"provider":"{}","executable":null,"version":null,"compatible":false,'
            '"auth_status":"unknown","plan":null,"limits":[{{"kind":"weekly",'
            '"used_percent":1,"resets_at":null,"window_minutes":2,"z":{}}}],'
            '"usage_status":"unavailable","error":null,"future":{}}}'
        )
        frame = '{"type":"finished","providers":[%s,%s]}' % (
            entry.format("codex", self.DEEP, self.DEEP),
            entry.format("claude", "1e1000", "{}"),
        )
        stream = InboundFrames()
        stream.accept(dump(HELLO))
        self.assertEqual(len(stream.accept(frame.encode()).result), 2)

    def test_malformed_syntax_inside_an_extension_fails_the_frame(self):
        head = '{"type":"hello","protocol":1,"core_version":"0.4.0"' + LISTED + ',"x":'
        for value in (
            "[1,]", "[,1]", "[1 2]", "[1,,2]", "[", "]", '{"a":}', '{"a" 1}',
            '{"a":1,}', '{1:2}', "{,}", "01", "-", "1.", ".5", "1e", "+1", "tru",
            "NaN", "Infinity", "-Infinity", "'x'", '"a\nb"', '"\\x"', '"\\u12"',
            '"unterminated', "[1}", "{]", '{"a":1]', "[[1]", "", ",", ":",
        ):  # fmt: skip
            with self.subTest(value):
                with self.assertRaises(WireError) as caught:
                    InboundFrames().accept((head + value + "}").encode())
                self.assertEqual(caught.exception.code, "core_error")

    def test_trailing_data_and_unbalanced_frames_fail(self):
        for frame in (
            b'{"type":"hello"} x',
            b'{"type":"hello"}{"type":"hello"}',
            b'{"type":"hello"',
            b'{"type":"hello",}',
            b'{"type":"hello" "a":1}',
            b'{"type" "hello"}',
            b'{"type":"hello"}}',
        ):
            with self.subTest(frame):
                with self.assertRaises(WireError):
                    parse_frame(frame)

    def test_whitespace_around_tokens_is_allowed(self):
        line = b' \t{ "type" : "hello" , "protocol" : 1 ,"core_version":"0.4.0"' + LISTED.encode() + b' }\r '
        self.assertEqual(InboundFrames().accept(line), Hello(1, "0.4.0", CURRENT))


class ErrorContractTest(unittest.TestCase):
    """Whatever the core sends, the outcome is a `WireError`, never a raw error."""

    def finished_with_error(self, code, inventory_frame: bool):
        error = {"code": code, "message": "x"}
        if inventory_frame:
            stream = InboundFrames()
            stream.accept(dump(HELLO))
            frame = inventory(info("codex", error=error), info("claude"))
        else:
            stream = run_stream()
            frame = {
                "type": "finished",
                "result": {**RESULT, "status": "failed", "text": None, "error": error},
            }
        return lambda: stream.accept(dump(frame))

    def test_a_malformed_error_code_is_a_core_error(self):
        for code in ([], {}, [1], {"a": 1}, 5, True, None, "mystery"):
            for inventory_frame in (False, True):
                with self.subTest(code=code, inventory=inventory_frame):
                    with self.assertRaises(WireError) as caught:
                        self.finished_with_error(code, inventory_frame)()
                    self.assertEqual(caught.exception.code, "core_error")

    def test_unhashable_values_in_other_enums_are_core_errors_too(self):
        for frame in (
            event(1, kind=[]),
            event(1, provider={}),
            {"type": "finished", "result": {**RESULT, "status": []}},
        ):
            with self.assertRaises(WireError):
                run_stream().accept(dump(frame))
        with self.assertRaises(WireError):
            self.finish_inventory(info("codex", auth_status=[]), info("claude"))

    def finish_inventory(self, *entries):
        stream = InboundFrames()
        stream.accept(dump(HELLO))
        return stream.accept(dump(inventory(*entries)))

    def test_no_exception_chain_carries_frame_content(self):
        marker = "MARKER-7f3a"
        window = {"kind": "session", "used_percent": 1, "window_minutes": 5}
        cases = {
            "malformed json": lambda: parse_frame(f'{{"type":"{marker}"'.encode()),
            "bad utf-8": lambda: parse_frame(marker.encode() + b"\xff"),
            "timestamp": lambda: self.finish_inventory(
                info("codex", limits=[{**window, "resets_at": marker}]),
                info("claude"),
            ),
            "overflowing timestamp": lambda: self.finish_inventory(
                info(
                    "codex",
                    limits=[{**window, "resets_at": "0001-01-01T00:00:00+01:00"}],
                ),
                info("claude", plan=marker),
            ),
            "outbound prompt": lambda: encode_run("r1", request(marker + "\ud800")),
            "outbound cwd": lambda: encode_run("r1", request(cwd=marker + "\udcff")),
        }
        for name, call in cases.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    call()
                error = caught.exception
                self.assertIsNone(error.__cause__)
                self.assertIsNone(error.__context__)
                trace = "".join(traceback.format_exception(error))
                self.assertNotIn(marker, trace)


class ConversionTest(unittest.TestCase):
    def test_overlay_storage_failure_preserves_actionable_message(self):
        message = (
            "The core could not prepare a private schema file: an OverlayFS temporary "
            "base was refused because stable file identity is not verified. For Codex "
            "structured output, mount a tmpfs for TMPDIR or set TMPDIR to a native "
            "ext4, btrfs or xfs volume outside the workspace."
        )
        stream = InboundFrames("r1", "codex")
        stream.accept(dump(HELLO))
        finished = stream.accept(dump({"type": "finished", "result": {
            **RESULT, "provider": "codex", "status": "failed", "text": None,
            "error": {"code": "provider_error", "message": message},
        }}))
        self.assertEqual(finished.result.error, RunError("provider_error", message))
        self.assertIsNone(finished.result.structured_output)

    def test_lone_surrogates_are_rejected_and_pairs_are_kept(self):
        for text in ("\ud800", "a\udc00b", "\ud83d"):
            with self.assertRaises(WireError):
                run_stream().accept(
                    json.dumps(event(1, "answer_delta", text=text)).encode()
                )
        paired = run_stream().accept(
            b'{"type":"event","run_id":"r1","provider":"claude","sequence":1,'
            b'"kind":"answer_delta","text":"\\ud83d\\ude00"}'
        )
        self.assertEqual(paired.text, "\U0001f600")
        paired.text.encode("utf-8")

    def test_surrogates_in_a_result_or_error_are_rejected(self):
        for result in (
            {**RESULT, "text": "\ud800"},
            {**RESULT, "usage": {"\ud800": 1}},
            {
                **RESULT,
                "status": "failed",
                "text": None,
                "error": {"code": "core_error", "message": "\ud800"},
            },
        ):
            with self.assertRaises(WireError):
                run_stream().accept(
                    json.dumps({"type": "finished", "result": result}).encode()
                )

    def test_integral_numbers_are_accepted_as_ints(self):
        stream = run_stream()
        converted = stream.accept(dump(event(1.0)))
        self.assertEqual(converted.sequence, 1)
        self.assertIs(type(converted.sequence), int)
        finished = stream.accept(
            b'{"type":"finished","result":{"run_id":"r1","provider":"claude",'
            b'"status":"succeeded","text":"ok","error":null,"usage":{"a":5.0,"b":1e2}}}'
        )
        self.assertEqual(finished.result.usage, {"a": 5, "b": 100})
        self.assertTrue(all(type(n) is int for n in finished.result.usage.values()))

    def test_non_integral_and_huge_numbers_are_rejected(self):
        for frame in (event(1.5), event(2**200), event(0.0), event(-1.0)):
            with self.assertRaises(WireError):
                run_stream().accept(dump(frame))
        for raw in (b"1e999", b"-1e999", b"1.5", b"true", b'"1"'):
            with self.assertRaises(WireError):
                run_stream().accept(
                    b'{"type":"event","run_id":"r1","provider":"claude","kind":'
                    b'"started","sequence":' + raw + b"}"
                )

    def test_the_protocol_is_the_integer_token_one(self):
        for protocol in (b"1.0", b"1e0", b"true", b'"1"', b"2", b"0"):
            with self.assertRaises(WireError):
                InboundFrames().accept(
                    b'{"type":"hello","core_version":"0.4.0"' + LISTED.encode() + b',"protocol":'
                    + protocol
                    + b"}"
                )

    def test_window_fields_are_normalized(self):
        window = {
            "kind": "session",
            "used_percent": 12,
            "resets_at": None,
            "window_minutes": 300.0,
        }
        finished = InboundFrames()
        finished.accept(dump(HELLO))
        converted = finished.accept(
            dump(inventory(info("codex", limits=[window]), info("claude")))
        )
        limit = converted.result[0].limits[0]
        self.assertIs(type(limit.used_percent), float)
        self.assertIs(type(limit.window_minutes), int)
        self.assertEqual(limit, RateLimitWindow("session", 12.0, None, 300))

    def test_reset_times_follow_rfc_3339(self):
        for text, expected in {
            "2026-11-07T02:40:00Z": datetime(2026, 11, 7, 2, 40, tzinfo=timezone.utc),
            "2026-11-07T02:40:00z": datetime(2026, 11, 7, 2, 40, tzinfo=timezone.utc),
            "2026-11-07t02:40:00.5+00:00": datetime(
                2026, 11, 7, 2, 40, 0, 500000, tzinfo=timezone.utc
            ),
            "2026-11-07T04:40:00.123456789+02:00": datetime(
                2026, 11, 7, 2, 40, 0, 123456, tzinfo=timezone.utc
            ),
            "2026-11-06T21:40:00-05:00": datetime(
                2026, 11, 7, 2, 40, tzinfo=timezone.utc
            ),
        }.items():
            self.assertEqual(_results._timestamp(text), expected, text)
        for text in (
            "2026-11-07_02:40:00Z",
            "2026-11-07 02:40:00Z",
            "2026-11-07T02:40:00",
            "20261107T024000Z",
            "2026-11-07T02:40Z",
            "2026-11-07T02:40:00+0200",
            "2026-11-07T02:40:00Z\n",
            "2026-13-07T02:40:00Z",
            "0001-01-01T00:00:00+01:00",
            "9999-12-31T23:59:59-01:00",
            "",
        ):
            with self.subTest(text):
                with self.assertRaises(WireError) as caught:
                    _results._timestamp(text)
                self.assertEqual(caught.exception.code, "core_error")

    def test_the_status_follows_the_error_code(self):
        def finish(status, code, text=None):
            error = None if code is None else {"code": code, "message": "x"}
            result = {**RESULT, "status": status, "text": text, "error": error}
            return run_stream().accept(dump({"type": "finished", "result": result}))

        self.assertEqual(finish("timed_out", "timeout").result.status, "timed_out")
        self.assertEqual(finish("cancelled", "cancelled").result.status, "cancelled")
        self.assertEqual(finish("failed", "provider_error").result.status, "failed")
        for status, code in (
            ("failed", "timeout"),
            ("failed", "cancelled"),
            ("timed_out", "cancelled"),
            ("cancelled", "timeout"),
            ("timed_out", "provider_error"),
            ("cancelled", "core_error"),
            ("succeeded", "timeout"),
        ):
            with self.subTest(status=status, code=code):
                with self.assertRaises(WireError):
                    finish(status, code)

    def test_only_a_run_reports_truncation(self):
        stream = InboundFrames()
        stream.accept(dump(HELLO))
        frame = inventory(info("codex"), info("claude"))
        self.assertFalse(stream.accept(dump({**frame, "truncated": True})).truncated)
        stream = run_stream()
        done = stream.accept(dump({"type": "finished", "result": RESULT}))
        self.assertFalse(done.truncated)
        stream = run_stream()
        done = stream.accept(
            dump({"type": "finished", "result": RESULT, "truncated": True})
        )
        self.assertTrue(done.truncated)

    def test_hello_must_be_the_first_frame_even_when_it_has_hello_fields(self):
        for kind in ("event", "finished", "run", "cancel"):
            with self.subTest(kind):
                with self.assertRaises(WireError):
                    InboundFrames("r1", "claude").accept(
                        dump({**HELLO, "type": kind, "run_id": "r1"})
                    )

    def test_inbound_frames_after_finished_are_rejected_for_inventories_too(self):
        stream = InboundFrames()
        stream.accept(dump(HELLO))
        stream.accept(dump(inventory(info("codex"), info("claude"))))
        with self.assertRaises(WireError):
            stream.accept(dump(inventory(info("codex"), info("claude"))))


class RoundTwoTest(unittest.TestCase):
    def accept_event(self, sequence: bytes) -> RunEvent:
        return run_stream().accept(
            b'{"type":"event","run_id":"r1","provider":"claude","kind":"started",'
            b'"sequence":' + sequence + b"}"
        )

    def test_integers_are_checked_exactly_before_any_conversion(self):
        huge = b"9" * 401
        for raw in (huge, b"1" + b"0" * 5000, b"1e400", b"1E+99999999999", b"-" + huge):
            with self.subTest(raw[:12]):
                with self.assertRaises(WireError) as caught:
                    self.accept_event(raw)
                self.assertEqual(caught.exception.code, "core_error")
        for raw in (b"1.0000000000000000001", b"1.0000000000000000000000001"):
            with self.assertRaises(WireError):
                self.accept_event(raw)
        self.assertEqual(self.accept_event(b"1.000000000000000000000").sequence, 1)

    def test_huge_numbers_in_usage_and_percent_are_core_errors(self):
        huge = "9" * 401
        usage = (
            '{"type":"finished","result":{"run_id":"r1","provider":"claude",'
            '"status":"succeeded","text":"ok","error":null,"usage":{"n":%s}}}'
        )
        for value in (huge, "9007199254740993.0e400", "1e400", "-1"):
            with self.assertRaises(WireError):
                run_stream().accept((usage % value).encode())
        window = (
            '{"type":"finished","providers":[{"provider":"codex","executable":null,'
            '"version":null,"compatible":false,"auth_status":"unknown","plan":null,'
            '"limits":[{"kind":"session","used_percent":%s,"resets_at":null,'
            '"window_minutes":%s}],"usage_status":"unavailable","error":null},'
            + json.dumps(info("claude"))
            + "]}"
        )
        for percent, minutes in (
            (huge, "5"),
            ("1e400", "5"),
            ("50", huge),
            ("50", "1e400"),
        ):
            stream = InboundFrames()
            stream.accept(dump(HELLO))
            with self.assertRaises(WireError):
                stream.accept((window % (percent, minutes)).encode())

    def test_decimal_counts_keep_every_digit(self):
        finished = run_stream().accept(
            b'{"type":"finished","result":{"run_id":"r1","provider":"claude",'
            b'"status":"succeeded","text":"ok","error":null,'
            b'"usage":{"n":9007199254740993.0,"m":9007199254740993}}}'
        )
        self.assertEqual(
            finished.result.usage, {"n": 9007199254740993, "m": 9007199254740993}
        )
        self.assertTrue(_fields._whole(1)(2**64 - 1))
        self.assertFalse(_fields._whole(1)(2**64))
        with self.assertRaises(WireError):
            self.accept_event(b"18446744073709551616")

    def test_a_nested_extension_is_skipped_once_in_bounded_time_and_memory(self):
        levels = 4 * 1024 * 1024  # 8 MiB of brackets
        frame = (
            b'{"type":"hello","protocol":1,"core_version":"0.4.0"' + LISTED.encode() + b',"x":'
            + b"[" * levels
            + b"]" * levels
            + b"}"
        )
        tracemalloc.start()
        started = time.perf_counter()
        try:
            hello = InboundFrames().accept(frame)
            peak = tracemalloc.get_traced_memory()[1]
        finally:
            tracemalloc.stop()
        self.assertEqual(hello, Hello(1, "0.4.0", CURRENT))
        self.assertLess(time.perf_counter() - started, 30)
        # The decoded text and one byte per open level, not an object per level
        # (a list entry per level alone is 4x the frame).
        self.assertLess(peak, 3 * len(frame))

    def test_nested_objects_and_mixed_extensions_are_skipped(self):
        levels = 100_000
        nested = '{"a":' * levels + "1" + "}" * levels
        mixed = '[{"a":[' * levels + "0" + "]}]" * levels
        for value in (nested, mixed):
            frame = (
                f'{{"type":"hello","protocol":1,"core_version":"0.4.0"{LISTED},"x":{value}}}'
            )
            self.assertEqual(InboundFrames().accept(frame.encode()), Hello(1, "0.4.0", CURRENT))
        broken = '{"type":"hello","protocol":1,"core_version":"0.4.0"' + LISTED + ',"x":[[1]}'
        with self.assertRaises(WireError):
            InboundFrames().accept(broken.encode())

    def test_an_inventory_treats_truncated_as_an_unknown_member(self):
        entries = [info("codex"), info("claude")]
        for value in (
            "1" + "0" * 5000,
            "[" * 100_000 + "]" * 100_000,
            '{"a":1e999}',
            "7",
        ):
            stream = InboundFrames()
            stream.accept(dump(HELLO))
            frame = json.dumps({"type": "finished", "providers": entries})[:-1]
            done = stream.accept(f'{frame},"truncated":{value}}}'.encode())
            self.assertFalse(done.truncated)
            self.assertEqual(len(done.result), 2)

    def test_a_malformed_truncated_still_fails_a_run(self):
        for value in ("1", '"yes"', "[]", "{}", "1" + "0" * 5000):
            frame = f'{{"type":"finished","result":{json.dumps(RESULT)},"truncated":{value}}}'
            with self.assertRaises(WireError):
                run_stream().accept(frame.encode())

    def test_both_result_and_providers_are_rejected_for_either_operation(self):
        both = {
            "type": "finished",
            "result": RESULT,
            "providers": [info("codex"), info("claude")],
        }
        with self.assertRaises(WireError):
            run_stream().accept(dump(both))
        stream = InboundFrames()
        stream.accept(dump(HELLO))
        with self.assertRaises(WireError):
            stream.accept(dump(both))

    def test_offsets_are_limited_to_real_hours_and_minutes(self):
        for offset in ("+12:99", "+24:00", "-24:00", "+00:60", "+99:00", "-12:75"):
            with self.assertRaises(WireError) as caught:
                _results._timestamp("2026-11-07T02:40:00" + offset)
            self.assertEqual(caught.exception.code, "core_error")
        for offset in ("+23:59", "-23:59", "+00:00", "-00:00"):
            self.assertIsNotNone(_results._timestamp("2026-11-07T12:00:00" + offset))

    def test_executables_must_be_a_mapping(self):
        for executables in (["/bin/x"], "/bin/x", 5, ("codex", "/bin/x")):
            with self.assertRaises(WireError) as caught:
                encode_list_providers(False, 5, executables)
            self.assertEqual(caught.exception.code, "invalid_request")

    def test_a_failing_fspath_is_a_fixed_error_without_a_chain(self):
        class Marker(Exception):
            pass

        class Broken:
            def __init__(self, error):
                self.error = error

            def __fspath__(self):
                raise self.error

        marker = "MARKER-9c21"
        for error in (
            ValueError(marker),
            TypeError(marker),
            OSError(marker),
            Marker(marker),
        ):
            calls = {
                "cwd": lambda: encode_run("r1", request(cwd=Broken(error))),
                "run executable": lambda: encode_run("r1", request(), Broken(error)),
                "run launcher argument": lambda: encode_run(
                    "r1", request(), ["/bin/x", Broken(error)]
                ),
                "inventory executable": lambda: encode_list_providers(
                    False, 5, {"codex": Broken(error)}
                ),
            }
            for name, call in calls.items():
                with self.subTest(name, error=type(error).__name__):
                    with self.assertRaises(WireError) as caught:
                        call()
                    exception = caught.exception
                    self.assertEqual(exception.code, "invalid_request")
                    self.assertIsNone(exception.__cause__)
                    self.assertIsNone(exception.__context__)
                    self.assertNotIn(
                        marker, "".join(traceback.format_exception(exception))
                    )


# Prints each long number as its exact parts or its refusal, then what a whole field makes of one.
LONG_NUMBERS = """
from agent_subprocess._codec import json_syntax
from agent_subprocess._codec.inbound import InboundFrames
from test_wire import RoundThreeTest

ones, zeros = "1" * 5000, "0" * 5000
for number in (ones, "-" + ones + "e-4999", "0." + zeros + "1", ones + "E+0007", "5." + zeros,
               "1e" + zeros + "1", "1e-" + zeros + "1", "-0." + zeros, ones + "e" + "9" * 5000, "0e-" + "9" * 5000):
    try:
        print(tuple(json_syntax._parse_decimal(number).as_tuple()))
    except ValueError as error:
        print(error)
stream, line = RoundThreeTest().frames("5." + zeros)["minutes"]
print("window", stream.accept(line).result[0].limits[0].window_minutes)
"""


class RoundThreeTest(unittest.TestCase):
    TRAPS = [
        decimal.InvalidOperation,
        decimal.Overflow,
        decimal.Inexact,
        decimal.Rounded,
        decimal.DivisionByZero,
        decimal.Underflow,
        decimal.Subnormal,
        decimal.Clamped,
        decimal.FloatOperation,
    ]
    EXTREME = (
        "1e" + "9" * 34,
        "-1e" + "9" * 34,
        "1e-" + "9" * 34,
        "1" + "0" * 40 + "e" + "9" * 40,
    )

    def test_wire_decimal_bounds_are_independent_of_the_backend(self):
        invalid = (
            "1e9999999999999999999", "1e-999999999999999999999",
            "10e999999999999999999", "1.0e-1999999999999999997",
            "0e1000000000000000000", "0e-1999999999999999998",
        )
        for backend in (decimal, _pydecimal):
            with mock.patch.multiple(
                _json_syntax, decimal=backend, Decimal=backend.Decimal,
                _QUIET=backend.Context(traps=[]),
            ):
                for number in invalid:
                    with self.subTest(backend=backend.Decimal, number=number):
                        # Exercise the JSON parse_float hook and public error,
                        # including tiny values that would pass the percent range.
                        stream, line = self.frames(number)["percent"]
                        with self.assertRaises(WireError) as caught:
                            stream.accept(line)
                        self.assertEqual(caught.exception.code, "core_error")

    def test_wire_decimal_boundaries_preserve_exact_values_on_both_backends(self):
        valid = (
            "1e999999999999999999", "1e-1999999999999999997",
            "1.0e999999999999999999", "0e999999999999999999",
            "0e-1999999999999999997", "1e309", "1e-999999999",
        )
        for backend in (decimal, _pydecimal):
            with mock.patch.multiple(
                _json_syntax, decimal=backend, Decimal=backend.Decimal,
                _QUIET=backend.Context(traps=[]),
            ):
                for number in valid:
                    with self.subTest(backend=backend.Decimal, number=number):
                        value, end = _json_syntax._scalar_value(number, 0)
                        self.assertEqual(end, len(number))
                        self.assertEqual(value.as_tuple(), backend.Decimal(number).as_tuple())

    def test_a_number_of_over_4300_digits_reads_the_same_without_the_c_decimal(self):
        """That backend refuses such a text in `int`; the field check has to decide on both."""
        blocked = "import sys; sys.modules['_decimal'] = None\n" + LONG_NUMBERS
        answers = [subprocess.run([sys.executable, "-c", script], capture_output=True, text=True, check=True,
                                  env={**os.environ, "PYTHONPATH": os.pathsep.join(sys.path)}).stdout
                   for script in (LONG_NUMBERS, blocked)]
        self.assertEqual(answers[0], answers[1])
        self.assertEqual(answers[0].splitlines()[-3:], ["number out of range"] * 2 + ["window 5"])

    def frames(self, number: str) -> dict[str, tuple[InboundFrames, bytes]]:
        usage = (
            '{"type":"finished","result":{"run_id":"r1","provider":"claude",'
            '"status":"succeeded","text":"ok","error":null,"usage":{"n":%s}}}'
        )
        window = (
            '{"type":"finished","providers":[{"provider":"codex","executable":null,'
            '"version":null,"compatible":false,"auth_status":"unknown","plan":null,'
            '"limits":[{"kind":"session","used_percent":%s,"resets_at":null,'
            '"window_minutes":%s}],"usage_status":"unavailable","error":null},'
            + json.dumps(info("claude"))
            + "]}"
        )
        inventory_stream = InboundFrames()
        inventory_stream.accept(dump(HELLO))
        event_line = (
            '{"type":"event","run_id":"r1","provider":"claude","kind":"started",'
            '"sequence":%s}'
        )
        return {
            "sequence": (run_stream(), (event_line % number).encode()),
            "usage": (run_stream(), (usage % number).encode()),
            "percent": (inventory_stream, (window % (number, "5")).encode()),
            "minutes": (inventory_stream, (window % ("5", number)).encode()),
        }

    def test_extreme_exponents_are_core_errors_whatever_the_decimal_traps(self):
        for traps in (self.TRAPS, []):
            for number in self.EXTREME:
                for name in ("sequence", "usage", "percent", "minutes"):
                    with self.subTest(
                        traps=bool(traps), number=number[:12], field=name
                    ):
                        stream, line = self.frames(number)[name]
                        with decimal.localcontext(decimal.Context(traps=traps)):
                            with self.assertRaises(WireError) as caught:
                                stream.accept(line)
                        error = caught.exception
                        self.assertEqual(error.code, "core_error")
                        self.assertIsNone(error.__cause__)
                        self.assertIsNone(error.__context__)

    def test_valid_decimals_survive_trapping_contexts(self):
        with decimal.localcontext(decimal.Context(traps=self.TRAPS)):
            self.assertEqual(run_stream().accept(dump(event(1.0))).sequence, 1)
            done = run_stream().accept(
                b'{"type":"finished","result":{"run_id":"r1","provider":"claude",'
                b'"status":"succeeded","text":"ok","error":null,"usage":{"n":5.0}}}'
            )
        self.assertEqual(done.result.usage, {"n": 5})

    def test_the_frame_type_picks_the_fields_whatever_the_member_order(self):
        surrogate = '"\\ud800"'
        hello = (
            '{"text":%s,"protocol":1,"core_version":"0.4.0"%s,"type":"hello","kind":%s}'
            % (surrogate, LISTED, surrogate)
        )
        self.assertEqual(InboundFrames().accept(hello.encode()), Hello(1, "0.4.0", CURRENT))
        in_order = '{"type":"hello","text":%s,"protocol":1,"core_version":"0.4.0"' + LISTED + '}'
        self.assertEqual(
            InboundFrames().accept((in_order % surrogate).encode()), Hello(1, "0.4.0", CURRENT)
        )
        for order in (
            '{"core_version":%s,"run_id":"r1","provider":"claude","kind":"started",'
            '"sequence":1,"type":"event"}',
            '{"type":"event","core_version":%s,"run_id":"r1","provider":"claude",'
            '"kind":"started","sequence":1}',
            '{"run_id":"r1","type":"event","provider":"claude","core_version":%s,'
            '"kind":"started","sequence":1}',
        ):
            stream = run_stream()
            self.assertEqual(
                stream.accept((order % surrogate).encode()),
                RunEvent("r1", "claude", 1, "started"),
            )

    def test_members_before_the_type_are_still_decoded_and_validated(self):
        late = (
            '{"sequence":1,"kind":"answer_delta","text":"Hi","provider":"claude",'
            '"run_id":"r1","x":%s,"type":"event"}' % ("[" * 50_000 + "]" * 50_000)
        )
        self.assertEqual(
            run_stream().accept(late.encode()),
            RunEvent("r1", "claude", 1, "answer_delta", text="Hi"),
        )
        for bad in (
            '{"sequence":1,"kind":"started","provider":"claude","run_id":"r1",'
            '"text":5,"type":"event"}',
            '{"sequence":1,"kind":"started","provider":"claude","run_id":"r1",'
            '"type":"event","type":"event"}',
            '{"sequence":1,"type":"event"',
            '{"x":[1,],"type":"hello"}',
            '{"protocol":1,"core_version":"0.4.0"}',
            '{"type":["hello"],"protocol":1,"core_version":"0.4.0"}',
        ):
            with self.assertRaises(WireError):
                run_stream().accept(bad.encode())

    def test_the_64_bit_ceiling_is_in_the_schema_and_enforced(self):
        schemas = REPOSITORY / "src" / "protocol" / "schema"
        common = json.loads((schemas / "common.schema.json").read_text())["$defs"]
        event_schema = json.loads((schemas / "event.schema.json").read_text())
        ceilings = {
            common["usage"]["additionalProperties"]["maximum"],
            common["rate_limit_window"]["properties"]["window_minutes"]["maximum"],
            event_schema["properties"]["sequence"]["maximum"],
        }
        self.assertEqual(ceilings, {18446744073709551615})
        self.assertEqual(_fields.MAX_COUNT, 18446744073709551615)
        for field in ("usage", "minutes"):
            for number, accepted in (
                ("18446744073709551615", True),
                ("18446744073709551616", False),
            ):
                stream, line = self.frames(number)[field]
                if accepted:
                    stream.accept(line)
                else:
                    with self.assertRaises(WireError):
                        stream.accept(line)
        self.assertTrue(_fields._whole(1)(2**64 - 1))
        self.assertFalse(_fields._whole(1)(2**64))

    def test_skipping_a_large_scalar_does_not_copy_it(self):
        size = 8 * 1024 * 1024
        frame = (
            b'{"type":"hello","protocol":1,"core_version":"0.4.0"' + LISTED.encode() + b',"x":"'
            + b"a" * size
            + b'"}'
        )
        tracemalloc.start()
        try:
            InboundFrames().accept(frame)
            peak = tracemalloc.get_traced_memory()[1]
        finally:
            tracemalloc.stop()
        self.assertLess(peak, size * 3 // 2)  # the decoded text, not a second copy


if __name__ == "__main__":
    unittest.main()
