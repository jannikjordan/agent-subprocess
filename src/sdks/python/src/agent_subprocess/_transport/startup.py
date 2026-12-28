"""The stages of one core's startup and what they hand over."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum, auto
from pathlib import Path

from .._codec.inbound import InboundFrames
from .._codec.session import SessionFrames, SessionOpenEncodings
from .._install import InstallOperation
from .._models import RunError
from .._operations.requests import RequestFrame
from .._trust import TrustOperation
from .._update import UpdateOperation


class _StartupState(Enum):
    PREPARING = auto()
    SPAWNING = auto()
    OFFERED = auto()
    ATTACHING = auto()
    ATTACHED = auto()
    STOPPING = auto()
    DONE = auto()


class _StartupEnded(Exception):
    """The owner expired the claim before the loop finished attaching pipes."""


@dataclass(frozen=True, slots=True)
class _Prepared:
    core: Path
    request: RequestFrame | bytes | SessionOpenEncodings
    inbound: InboundFrames | SessionFrames | TrustOperation | InstallOperation | UpdateOperation


@dataclass(frozen=True, slots=True)
class _StartupFailure:
    error: RunError
    at: float
    rejected: bool = False
    internal: bool = False
