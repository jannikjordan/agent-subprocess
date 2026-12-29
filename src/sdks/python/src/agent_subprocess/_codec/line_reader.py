"""The split of core output into bounded lines."""

from __future__ import annotations

from collections.abc import Iterator

from .._protocol_tables import MAX_INBOUND_FRAME_BYTES
from .errors import _bad_frame


# Inbound bytes -------------------------------------------------------------


class LineReader:
    """Splits core output into frames without buffering past the 32 MiB cap.

    Feed it each chunk as it is read. It holds at most one unfinished frame
    under the cap plus the chunk being split. A bytearray grows by one eighth
    beyond its length, so the allocator's slack is the only excess.
    """

    def __init__(self) -> None:
        self._buffer = bytearray()
        self._discarding = False

    def feed(self, chunk: bytes) -> Iterator[bytearray]:
        """Yield each complete line without its newline.

        The caller owns each yielded line, which is not copied again. A frame
        over the cap raises `WireError` before any of its bytes beyond the
        cap are buffered. After a raise, or after the caller rejects a line,
        call `discard`: the rest of the chunk is then dropped.
        """
        view = memoryview(chunk)
        start = 0
        while start < len(view) and not self._discarding:
            end = chunk.find(b"\n", start)
            stop = len(view) if end < 0 else end
            # The final newline counts, so an unfinished frame is checked too.
            if len(self._buffer) + (stop - start) + 1 > MAX_INBOUND_FRAME_BYTES:
                self.discard()
                raise _bad_frame("The core sent a frame over the 32 MiB limit.")
            self._buffer += view[start:stop]
            if end < 0:
                return
            start = end + 1
            # No local holds the line, so the next one buffers only after the
            # caller has let go of this one.
            yield self._release()

    def _release(self) -> bytearray:
        line, self._buffer = self._buffer, bytearray()
        return line

    def finish(self) -> None:
        """Check the stream at EOF: a final frame must end with a newline."""
        pending = bool(self._buffer)
        self.discard()
        if pending:
            raise _bad_frame("The core ended its output inside a frame.")

    def discard(self) -> None:
        """Drop the buffer and every later byte, but keep accepting reads."""
        self._discarding = True
        self._buffer = bytearray()
