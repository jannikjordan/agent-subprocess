"""The error of a frame that cannot be sent or must not be believed."""

from .._models import RunError


class WireError(Exception):
    """A frame that cannot be sent or must not be believed."""

    def __init__(
        self, code: str, message: str, reason: str | None = None,
        tool: str | None = None, remedy: str | None = None,
    ):
        super().__init__(message)
        self.code = code
        self.message = message
        self.reason = reason
        self.tool = tool
        self.remedy = remedy

    def run_error(self) -> RunError:
        """Map a local wire failure to the public run error."""
        return RunError(self.code, self.message, self.reason, self.tool, self.remedy)


class MissingCoreFeature(WireError):
    """A locally rendered capability remedy safe to preserve at handshake."""


def _bad_request(message: str) -> WireError:
    return WireError("invalid_request", message)


def _bad_frame(message: str) -> WireError:
    return WireError("core_error", message)
