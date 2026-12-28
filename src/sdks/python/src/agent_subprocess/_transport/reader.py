"""The stdout reader of a `CoreTransport`."""

import asyncio
import sys
from dataclasses import replace
from pathlib import Path

from .. import _protocol_tables as tables
from .._auth import AuthOperation
from .._codec.check import Checked
from .._codec.errors import MissingCoreFeature, WireError
from .._codec.line_reader import LineReader
from .._codec.results import Finished, Hello
from .._models import RunError, _Origin
from .._operations.requests import InventoryOperation
from .handshake import _HANDSHAKE_FAILED

_READ_CHUNK = 256 * 1024
# The text for a fact an inventory entry holds for another operation than asked.
_MISPLACED = {
    "install_cli": "Invalid installer availability presence.",
    "gui_sign_in": "Invalid GUI auth facts presence.",
}


class Reader:
    """Drains stdout, validates each frame and routes it."""

    # Reader ----------------------------------------------------------------

    async def _read(self) -> None:
        """Drain stdout to EOF; after a bad frame, keep draining and discard."""
        lines = LineReader()
        while chunk := await self._chunk():
            try:
                for line in lines.feed(chunk):
                    await self._frame(line)
            except WireError as error:
                lines.discard()
                self._frame_error(error)
        try:
            lines.finish()
        except WireError as error:
            self._frame_error(error)
        self._facts.eof = True
        if self._trace is not None:
            self._trace.record("eof")
        if not self._greeted:
            self._fail_handshake(_HANDSHAKE_FAILED)
        else:
            self._give_up_stdin()
            self._evaluate()

    async def _chunk(self) -> bytes:
        """The next stdout chunk; a cancellation meanwhile is a cancel, and reading goes on."""
        while True:
            try:
                await self._wait_session_reader()
                return await self._stdout.read(_READ_CHUNK)
            except asyncio.CancelledError:
                self._cancelled_from_outside()

    async def _wait_session_reader(self) -> None:
        can_read = self._session_can_read
        if can_read is not None:
            await self._wait_flow(
                lambda: self.session_cancelled or self._gave_up_stdin or can_read(), reading=True,
            )

    async def _frame(self, line: bytearray) -> None:
        await self._wait_session_reader()
        if self._trace is not None and not isinstance(self._operation, AuthOperation):
            await self._trace.frame(line)
        if self._expired or self._terminating or self._settled.done() or self._facts.session_failure is not None:
            return
        # Frames arrive only from a launched core, which needs a valid request.
        assert self._inbound is not None
        frame = self._inbound.accept(line)
        if frame is None:
            return
        if isinstance(frame, Hello):
            self._hello_line = bytes(line)
            self._on_hello(frame)
            return
        if isinstance(frame, Checked):
            self._on_checked(frame, line)
            return
        if isinstance(frame, dict):
            if frame["type"] != "finished":
                assert self._session_sink is not None
                self._evaluate()
                if not self._settled.done():
                    await self._session_sink(frame, len(line) + 1)
                return
            frame = self._operation.finished(frame)
        if await self._routed_delta(frame, len(line) + 1):
            return
        if not isinstance(frame, Finished):
            # Validation may have crossed the deadline or the watchdog.
            self._evaluate()
            if not self._settled.done():
                self._sink(frame)
            return
        if isinstance(self._operation, InventoryOperation):
            for operation, member in tables.INVENTORY_OPERATION_FACTS:
                expected = self._operation.operation == operation
                if any((member in entry._inventory.facts.get("operation_facts_v1", {})) != expected
                       for entry in frame.result):
                    self._frame_error(WireError("protocol_error", _MISPLACED[member]))
                    return
            assert isinstance(self._core, Path)
            origin = _Origin(str(self._core), self._inventory_hello.core_version, self._inventory_hello.features, sys.platform)
            for entry in frame.result:
                object.__setattr__(entry, "_inventory", replace(
                    entry._inventory, origin=origin, requested=self._operation.operation))
        self._conclude(frame)

    def _frame_error(self, error: WireError) -> None:
        if not self._greeted:
            cause = (
                error.run_error()
                if isinstance(error, MissingCoreFeature)
                else _HANDSHAKE_FAILED
            )
            self._fail_handshake(cause)
            return
        if error.code == "consumer_stalled":
            self._facts.session_failure = error.run_error()
        if isinstance(self._operation, AuthOperation) and self._operation.is_gui:
            self._facts.session_failure = RunError("protocol_error", error.message)
        if self._facts.problem is None:
            self._facts.problem = error.message
        self._give_up_stdin()
        self._evaluate()
