"""The wire codec: encoding limits, bounded reading, order checks, conversion."""

import json
import tracemalloc
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

from agent_subprocess import (
    Prompt,
    ProviderInfo,
    RateLimitWindow,
    RunError,
    RunEvent,
    RunRequest,
    RunResult,
)
from agent_subprocess._wire import (
    CANCEL_FRAME,
    MAX_INBOUND_FRAME_BYTES,
    MAX_OUTBOUND_FRAME_BYTES,
    Finished,
    Hello,
    InboundFrames,
    LineReader,
    WireError,
    encode_list_providers,
    encode_run,
    parse_frame,
)


def dump(frame: dict) -> bytes:
    return json.dumps(frame, separators=(",", ":")).encode()


def request(prompt: str = "Say ready.", **changes) -> RunRequest:
    fields = {"provider": "claude", "cwd": "/work", "prompt": Prompt.text(prompt)}
    return RunRequest(**{**fields, **changes})


HELLO = {"type": "hello", "protocol": 1, "core_version": "0.4.0"}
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
        self.assertTrue(frame.endswith(b"}\n"))
        self.assertEqual(frame.count(b"\n"), 1)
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
                "executable": ["/opt/claude", ""],
            },
        )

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

    def test_reading_a_flood_stays_within_the_cap_plus_one_chunk(self):
        reader = LineReader()
        chunk = b"x" * (1 << 20)
        tracemalloc.start()
        try:
            with self.assertRaises(WireError):
                for _ in range(3 * MAX_INBOUND_FRAME_BYTES // len(chunk)):
                    list(reader.feed(chunk))
            for _ in range(MAX_INBOUND_FRAME_BYTES // len(chunk)):
                list(reader.feed(chunk))
            peak = tracemalloc.get_traced_memory()[1]
        finally:
            tracemalloc.stop()
        # The buffer may double while growing, but never reaches the 3x flood.
        self.assertLess(peak, 2 * MAX_INBOUND_FRAME_BYTES + 2 * len(chunk))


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
            "deep nesting": b'{"type":"x","y":'
            + b"[" * 100_000
            + b"]" * 100_000
            + b"}",
        }.items():
            with self.subTest(name):
                with self.assertRaises(WireError) as caught:
                    parse_frame(line)
                self.assertEqual(caught.exception.code, "core_error")

    def test_accepts_an_object_and_ignores_unknown_fields(self):
        self.assertEqual(parse_frame(dump({**HELLO, "extra": [1]}))["extra"], [1])


class HandshakeTest(unittest.TestCase):
    def test_hello_is_converted_and_unknown_fields_are_ignored(self):
        stream = InboundFrames("r1", "claude")
        self.assertEqual(
            stream.accept(dump({**HELLO, "future": True})), Hello(1, "0.4.0")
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
            "float sequence": event(1.0),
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
            "both shapes": {
                "type": "finished", "result": RESULT,
                "providers": [info("codex"), info("claude")],
            },
            "neither shape": {"type": "finished"},
            "result not an object": {"type": "finished", "result": "ok"},
            "truncated not a bool": {
                "type": "finished", "result": RESULT, "truncated": "yes"
            },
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


if __name__ == "__main__":
    unittest.main()
