"""The writer and the handshake of a `CoreTransport`."""

import logging
import math

from .._auth import AuthOperation
from .._codec.errors import WireError
from .._codec.inbound import InboundFrames
from .._codec.outbound import MAX_OUTBOUND_FRAME_BYTES
from .._codec.results import Hello
from .._codec.session import AGENT_APPROVALS_FEATURE, PROVIDER_TURNS_FEATURE, SessionFrames, SessionOpenEncodings
from .._install import WINDOWS_INSTALL, InstallOperation
from .._models import RunError
from .._operations.requests import InventoryOperation, RequestFrame, RunOperation, SessionOperation
from .._protocol_tables import EVENT_WINDOW_BYTES, EVENT_WINDOW_FRAMES
from .._trust import TrustOperation
from .decision import decide

_HANDSHAKE_FAILED = "The core did not complete the protocol handshake."
_LOG = logging.getLogger("agent_subprocess")


class Handshake:
    """The single stdin writer, the hello and the request that follows it."""

    # Writer ----------------------------------------------------------------

    def _write(self, data: bytes) -> None:
        """The only place that writes the core's stdin."""
        assert self._stdin is not None
        self._stdin.write(data)

    def _send_request(self, remaining: float) -> None:
        """Stamp the budget the caller just authorized and write at once."""
        assert self._request is not None
        request, self._request = self._request, None
        frame = request if isinstance(request, bytes) else request.stamp(remaining)
        if isinstance(self._operation, TrustOperation):
            if self._facts.cancelled_at is not None or self._stdin_closed():
                self._give_up_stdin()
                self._evaluate()
                return
            # A write can deliver a prefix before the transport reports failure.
            self._operation.dispatched = True
        self.write_frame(frame)

    def _on_flushed(self) -> None:
        if self._opening_hello is not None and self._stdin_closed():
            self._failed_session_open()
            return
        if self._stdin is not None and self._stdin.get_write_buffer_size() == 0:
            if self._opening_hello is not None:
                if self._loop.time() < self._facts.deadline:
                    self._session_hello, self._opening_hello = self._opening_hello, None
                    self._facts.deadline = math.inf
                self._evaluate()
            self._request_pending = False
            self.flow_changed()

    def _stdin_closed(self) -> bool:
        return self._stdin is None or self._stdin.is_closing()

    def _give_up_stdin(self) -> None:
        """Abort stdin, dropping unsent bytes; the moment arms the watchdog.

        It counts even when the core already closed its end: what matters is
        that the SDK will not write again.
        """
        if self._gave_up_stdin or self._stdin is None:
            return
        self._gave_up_stdin = True
        self._opening_hello = None
        self._request_pending = False
        self._request = None
        if not self._stdin.is_closing():
            self._stdin.abort()
        self._facts.stdin_closed_at = self._now()
        self.flow_changed()
        if self._trace is not None:
            self._trace.record("stdin_closed")

    def _close_pipe(self, fd: int, event: str | None = None) -> None:
        pipe = self._pipes.get(fd)
        if pipe is not None and not pipe.is_closing():
            pipe.close()
            if self._trace is not None and event is not None:
                self._trace.record(event)

    # Handshake -------------------------------------------------------------

    def _failed_session_open(self) -> None:
        """Drain a core that lost its input before the session request flushed."""
        self._facts.session_failure = RunError("core_error", "The core closed stdin before session startup.")
        self._give_up_stdin()
        self._evaluate()

    def _on_hello(self, hello: Hello) -> None:
        assert self._process is not None
        self._facts.hello_at = self._now()
        if not self._evaluate().greeted or self._greeted or self._settled.done():
            return
        if self._trace is not None:
            self._trace.record("hello")
        if not isinstance(self._operation, (SessionOperation, AuthOperation)):
            self._log_hello(hello)
        self._evaluate()  # timer and trace bookkeeping, before the last clock sample
        # Authorized only before the deadline; nothing runs before the write.
        budget = decide(self._facts, self._loop.time(), self._watchdog_seconds).budget
        self._greeted = True
        if isinstance(self._operation, InventoryOperation):
            self._inventory_hello = hello
            if self._operation.operation == "auth":
                assert isinstance(self._inbound, InboundFrames)
                if not self._opt_in(["operation_facts_v1", WINDOWS_INSTALL], "inventory"):
                    return
                self._inbound.select_operation_facts()
        if (isinstance(self._operation, InstallOperation)
                and not self._opt_in([WINDOWS_INSTALL], "installer")):
            return
        if budget is None:
            self._give_up_stdin()  # too late for a request; stdin EOF ends the core
            self._evaluate()
            return
        if self._holding:
            self._ask(hello, budget)
            return
        self._write_request(hello, budget)

    def _write_request(self, hello: Hello, budget: float) -> None:
        """Add what the hello allows to the request frame and write it."""
        if isinstance(self._operation, RunOperation):
            assert isinstance(self._inbound, InboundFrames)
            for feature, select in (("run_usage", self._inbound.select_run_usage),
                                    ("tool_inventory", self._inbound.select_tool_inventory)):
                if not self._opt_in([feature], "run"):
                    return
                select()
        if isinstance(self._operation, RunOperation) and self._lane:
            enabled = "interactive_event_credit" in hello.features
            assert isinstance(self._request, RequestFrame) and isinstance(self._inbound, InboundFrames)
            if enabled:
                import json
                self._request.data[-2:] = b',"event_window":' + json.dumps({"frames":EVENT_WINDOW_FRAMES,"bytes":EVENT_WINDOW_BYTES}, separators=(",",":")).encode() + b'}\n'
                if len(self._request) > MAX_OUTBOUND_FRAME_BYTES:
                    self.session_failed(WireError("invalid_request", "The run request is too large."))
                    return
            self._inbound.select_credit(enabled)
            if self._session_negotiate is not None:
                self._session_negotiate(enabled)
        if isinstance(self._operation, SessionOperation):
            if self._stdin_closed():
                self._failed_session_open()
                return
            assert isinstance(self._request, SessionOpenEncodings)
            enabled = "interactive_event_credit" in hello.features
            selected = self._request.credited if enabled else self._request.legacy
            for consent in (AGENT_APPROVALS_FEATURE, PROVIDER_TURNS_FEATURE):
                if consent in hello.features:
                    selected = selected[:-2] + f',"{consent}":true}}\n'.encode()
            if len(selected) > MAX_OUTBOUND_FRAME_BYTES:
                self.session_failed(WireError("invalid_request", "The session request is too large."))
                return
            self._request = selected
            assert isinstance(self._inbound, SessionFrames)
            self._inbound.select_credit(enabled)
            if self._session_negotiate is not None:
                self._session_negotiate(enabled)
            self._opening_hello = hello
        self._unsent = False  # before the write: one that raises may have delivered the request
        self._process.requested = True  # type: ignore[union-attr]
        self._send_request(budget)
        if self._facts.cancelled_at is not None:
            self.cancel()  # a cancel that came while the handshake finished

    def _opt_in(self, names: list[str], request: str) -> bool:
        """Add the members the core's hello allows to the waiting request frame."""
        assert isinstance(self._request, RequestFrame)
        extension = "".join(f',"{name}":true' for name in names).encode() + b"}\n"
        if len(self._request) + len(extension) - 2 > MAX_OUTBOUND_FRAME_BYTES:
            self._frame_error(WireError("invalid_request", f"The {request} request is too large."))
            return False
        self._request.data[-2:] = extension
        return True

    def _log_hello(self, hello: Hello) -> None:
        assert self._process is not None
        _LOG.debug(
            "Core %s (pid %s) speaks protocol %s as version %s.",
            self._core,
            self._process.pid,
            hello.protocol,
            hello.core_version,
            extra={
                "core_path": str(self._core),
                "core_pid": self._process.pid,
                "protocol": hello.protocol,
                "core_version": hello.core_version,
            },
        )

    def _fail_handshake(self, message: str | RunError) -> None:
        if self._facts.handshake_error is None:
            self._facts.handshake_error = (self._now(), message)
            if self._trace is not None:
                self._trace.record("handshake_failed")
        self._evaluate()

    def _terminate(self) -> None:
        """End a core whose handshake failed.

        A launch still in flight is left to finish: `_connected` kills the
        core it attaches, and expiry gives up a launch that never does.
        """
        self._terminating = True
        self._kill("handshake")

    def _kill(self, reason: str) -> bool:
        """Request a kill once per reason; True if the owner must confirm it."""
        if self._process is None or self._reaped() or reason in self._kills:
            return False
        self._kills.add(reason)
        if self._trace is not None:
            self._trace.record("kill", reason=reason)
        self._process.request_kill(reason)
        return True

    def _kill_failed(self, reason: str) -> None:
        if self._trace is not None:
            self._trace.record("kill_failed")
        self._give_up_stdin()
        if reason == "expiry" and not self._released.done():
            self._released.set_result(None)
