"""Bound image sources before materializing any wire payload."""

import ctypes
import os
import stat
import sys
from contextlib import ExitStack
from dataclasses import dataclass, field
from pathlib import Path

from ._protocol_tables import MAX_IMAGE_BASE64_BYTES, MAX_IMAGE_BYTES, MAX_IMAGE_COUNT


def _copy(data: object) -> bytes:
    try:
        with memoryview(data) as view:
            if not 0 < view.nbytes <= MAX_IMAGE_BYTES:
                raise ValueError("An image must contain between 1 byte and 1 MiB.")
            return data if type(data) is bytes else view.tobytes()
    except TypeError:
        raise ValueError("An image must be a bytes-like object.") from None


def _filesystem(fd: int) -> int:
    # statmount reads the VFS mount and superblock without calling filesystem
    # operations on the pinned inode. STATMOUNT_BY_FD needs Linux 7.0 or later.
    if os.uname().machine not in {"x86_64", "aarch64"} or ctypes.sizeof(ctypes.c_void_p) != 8:
        raise ValueError("Safe image path opens are unavailable. Use ImageInput.from_bytes.")
    statmount_syscall = 457
    superblock_basic = 1
    by_fd = 1
    # Linux UAPI mnt_id_req and the leading statmount output fields.
    request = (ctypes.c_uint64 * 4)()
    request_fields = (ctypes.c_uint32 * 2).from_buffer(request)
    request_fields[:] = (ctypes.sizeof(request), fd)
    request[2] = superblock_basic
    result = (ctypes.c_uint64 * 64)()
    libc = ctypes.CDLL(None, use_errno=True)
    if (libc.syscall(ctypes.c_long(statmount_syscall), ctypes.byref(request), ctypes.byref(result),
                     ctypes.c_size_t(ctypes.sizeof(result)), by_fd) != 0
            or not result[1] & superblock_basic):
        raise ValueError("Safe image path opens are unavailable. Use ImageInput.from_bytes.")
    return result[3]


def _local(fd: int) -> bool:
    return _filesystem(fd) in {0xEF53, 0x58465342, 0x9123683E, 0x01021994}


def _stamp(info: os.stat_result) -> tuple:
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _read_linux(parts: tuple[str, ...]) -> bytes:
    # O_PATH only pins the object. It does not open a FIFO, device, or directory
    # for I/O and does not trigger an automount at the final path component.
    metadata = os.O_PATH | os.O_NOFOLLOW
    with ExitStack() as stack:
        def pin(name, parent=None):
            handle = os.open(name, metadata, dir_fd=parent)
            stack.callback(os.close, handle)
            return handle

        parent = pin("/")
        pinned = []
        if not _local(parent):
            raise ValueError("The image source must be on a local filesystem.")
        for index, name in enumerate(parts):
            leaf = index == len(parts) - 1
            handle = pin(name, parent)
            if not _local(handle):
                raise ValueError("The image source must be on a local filesystem.")
            current = os.fstat(handle)
            kind = stat.S_ISREG if leaf else stat.S_ISDIR
            if not kind(current.st_mode):
                raise ValueError("The image source could not be verified as a local regular file.")
            pinned.append((parent, name, current))
            parent = handle

        if not 0 < current.st_size <= MAX_IMAGE_BYTES:
            raise ValueError("An image must contain between 1 byte and 1 MiB.")
        proc_root = pin("/proc")
        if _filesystem(proc_root) != 0x9FA0 or os.readlink("self", dir_fd=proc_root) != str(os.getpid()):
            raise ValueError("Safe image path opens are unavailable. Use ImageInput.from_bytes.")
        proc = pin("self/fd", proc_root)
        if _filesystem(proc) != 0x9FA0 or not stat.S_ISDIR(os.fstat(proc).st_mode):
            raise ValueError("Safe image path opens are unavailable. Use ImageInput.from_bytes.")
        # Reopen the already pinned inode through this process's procfs handle.
        fd = os.open(str(parent), os.O_RDONLY | os.O_NONBLOCK, dir_fd=proc)
        with os.fdopen(fd, "rb") as source:
            if not _local(source.fileno()) or _stamp(os.fstat(source.fileno())) != _stamp(current):
                raise ValueError("The image source changed during the read.")
            data = source.read(MAX_IMAGE_BYTES + 1)
            if len(data) != current.st_size or _stamp(os.fstat(source.fileno())) != _stamp(current):
                raise ValueError("The image source changed during the read.")
        for directory, name, before in reversed(pinned):
            handle = pin(name, directory)
            if not _local(handle):
                raise ValueError("The image source changed during the read.")
            after = os.fstat(handle)
            if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino):
                raise ValueError("The image source changed during the read.")
        return data


@dataclass(frozen=True, slots=True)
class ImageInput:
    """An immutable snapshot of one PNG or JPEG image for a starting prompt.

    Up to 1 MiB is accepted here. In practice keep an image within 500 KiB and
    2,000 pixels per side: Claude Code converts larger ones, and the run then
    ends with ``unsupported_input`` before the prompt is sent.
    """

    data: bytes = field(repr=False)

    def __post_init__(self) -> None:
        object.__setattr__(self, "data", _copy(self.data))

    def __setstate__(self, state) -> None:
        object.__setattr__(self, "data", _copy(state[0]))

    @classmethod
    def from_bytes(cls, data: bytes | bytearray | memoryview) -> "ImageInput":
        """Copy a bounded bytes-like object into the attachment."""
        return cls(data)

    @classmethod
    def from_path(cls, path: str | Path) -> "ImageInput":
        """Read a local regular file once with the application's access."""
        try:
            candidate = Path(path)
        except TypeError:
            raise ValueError("Supply a local image path.") from None
        if not candidate.name or ".." in candidate.parts or "\0" in str(candidate):
            raise ValueError("Supply a local image path without parent traversal.")
        try:
            if sys.platform == "win32":
                from ._image_path_windows import read_image_path

                return cls(read_image_path(candidate))
            if sys.platform != "linux" or not hasattr(os, "O_PATH"):
                raise ValueError("Safe image path opens are unavailable. Use ImageInput.from_bytes.")
            if not candidate.is_absolute():
                candidate = Path.cwd() / candidate
            parts = candidate.parts[1:]
            if not parts or len(parts) > 256 or candidate.anchor != "/":
                raise ValueError("Supply a local image path.")
            return cls(_read_linux(parts))
        except OSError:
            raise OSError("The image source could not be read.") from None


def snapshot_images(images) -> tuple[ImageInput, ...]:
    """Bound iteration and encoded size even when a sequence misstates its length."""
    result = []
    encoded = 0
    try:
        if hasattr(images, "__len__") and len(images) > MAX_IMAGE_COUNT:
            raise ValueError("Attach at most four images.")
        for index, image in enumerate(images):
            if index >= MAX_IMAGE_COUNT:
                raise ValueError("Attach at most four images.")
            data = image.data if type(image) is ImageInput else None
            if type(data) is not bytes or not 0 < len(data) <= MAX_IMAGE_BYTES:
                raise ValueError("Images must be bounded ImageInput objects.")
            encoded += 4 * ((len(data) + 2) // 3)
            if encoded > MAX_IMAGE_BASE64_BYTES:
                raise ValueError("The encoded images exceed the 1.5 MiB limit.")
            result.append(ImageInput(data))
    except (TypeError, OverflowError):
        raise ValueError("Supply a sequence of ImageInput objects.") from None
    return tuple(result)
