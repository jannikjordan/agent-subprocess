"""Bound image sources before materializing any wire payload."""

import ctypes
import os
import stat
import sys
from dataclasses import dataclass, field
from pathlib import Path

MAX_IMAGE_BYTES = 1_048_576
MAX_IMAGE_COUNT = 4
MAX_IMAGE_BASE64_BYTES = 1_572_864


def _copy(data: object) -> bytes:
    try:
        with memoryview(data) as view:
            if not 0 < view.nbytes <= MAX_IMAGE_BYTES:
                raise ValueError("An image must contain between 1 byte and 1 MiB.")
            return data if type(data) is bytes else view.tobytes()
    except TypeError:
        raise ValueError("An image must be a bytes-like object.") from None


def _local(fd: int, *, ancestor: bool = False) -> bool:
    libc = ctypes.CDLL(None, use_errno=True)
    if sys.platform == "linux":
        # Linux statfs starts with a native long containing the filesystem type.
        buffer = (ctypes.c_long * 256)()
        if libc.fstatfs(fd, ctypes.byref(buffer)) != 0:
            return False
        magic = buffer[0] & 0xFFFFFFFF
        return magic in {0xEF53, 0x58465342, 0x9123683E, 0x01021994} or (
            ancestor and magic == 0x794C7630
        )
    if sys.platform == "darwin":
        # Darwin's 64-bit statfs ABI places f_fstypename after f_fssubtype.
        buffer = (ctypes.c_uint64 * 512)()
        statfs = getattr(libc, "fstatfs$INODE64", None) or getattr(libc, "fstatfs64", None) or libc.fstatfs
        return statfs(fd, ctypes.byref(buffer)) == 0 and (
            bytes(buffer)[72:88].split(b"\0", 1)[0] in {b"apfs", b"hfs"}
        )
    return False


def _stamp(info: os.stat_result) -> tuple:
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _read_leaf(directory: int, name: str) -> bytes:
    before = os.stat(name, dir_fd=directory, follow_symlinks=False)
    if not stat.S_ISREG(before.st_mode):
        raise ValueError("An image path must name a local regular file.")
    with os.fdopen(os.open(name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW, dir_fd=directory), "rb") as source:
        opened = os.fstat(source.fileno())
        if _stamp(opened) != _stamp(before) or not stat.S_ISREG(opened.st_mode) or not _local(source.fileno()):
            raise ValueError("The image source could not be verified as a local regular file.")
        if not 0 < opened.st_size <= MAX_IMAGE_BYTES:
            raise ValueError("An image must contain between 1 byte and 1 MiB.")
        data = source.read(MAX_IMAGE_BYTES + 1)
        if (len(data) != opened.st_size or _stamp(os.fstat(source.fileno())) != _stamp(opened)
                or _stamp(os.stat(name, dir_fd=directory, follow_symlinks=False)) != _stamp(opened)):
            raise ValueError("The image source changed during the read.")
        return data


def _read_directory(parent: int, parts: tuple[str, ...]) -> bytes:
    # Keep every traversed descriptor pinned, then verify the name still
    # identifies that directory as we unwind.
    if len(parts) == 1:
        return _read_leaf(parent, parts[0])
    name, *rest = parts
    child = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    try:
        if not _local(child, ancestor=True):
            raise ValueError("The image source must be on a local filesystem.")
        data = _read_directory(child, tuple(rest))
        opened = os.fstat(child)
        current = os.stat(name, dir_fd=parent, follow_symlinks=False)
        if (opened.st_dev, opened.st_ino) != (current.st_dev, current.st_ino):
            raise ValueError("The image source changed during the read.")
        return data
    finally:
        os.close(child)


@dataclass(frozen=True, slots=True)
class ImageInput:
    """An immutable snapshot of one image for a starting prompt."""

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
            if sys.platform not in {"linux", "darwin"}:
                raise ValueError("Safe image path opens are unavailable. Use ImageInput.from_bytes.")
            if not candidate.is_absolute():
                candidate = Path.cwd() / candidate
            parts = candidate.parts[1:]
            if not parts or len(parts) > 256 or candidate.anchor != "/":
                raise ValueError("Supply a local image path.")
            root = os.open("/", os.O_RDONLY | os.O_DIRECTORY)
            try:
                if not _local(root, ancestor=True):
                    raise ValueError("The image source must be on a local filesystem.")
                return cls(_read_directory(root, parts))
            finally:
                os.close(root)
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
            if type(image) is not ImageInput or type(image.data) is not bytes or not 0 < len(image.data) <= MAX_IMAGE_BYTES:
                raise ValueError("Images must be bounded ImageInput objects.")
            encoded += 4 * ((len(image.data) + 2) // 3)
            if encoded > MAX_IMAGE_BASE64_BYTES:
                raise ValueError("The encoded images exceed the 1.5 MiB limit.")
            result.append(image)
    except (TypeError, OverflowError):
        raise ValueError("Supply a sequence of ImageInput objects.") from None
    return tuple(result)
