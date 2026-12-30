"""Handle-relative image reads on ordinary local Windows drives."""

import ctypes
from ctypes import wintypes as w
from contextlib import ExitStack
import msvcrt
import os
from pathlib import Path
import re

from ._image_input import MAX_IMAGE_BYTES, _stamp
from ._protocol_tables import INPUT_MESSAGES

_INVALID_HANDLE = ctypes.c_void_p(-1).value
_DIRECTORY = 0x10
_REPARSE = 0x400
_SHARE_READ = 1
# Held folders let other programs write into them: without this, a rename into a
# folder fails while an image below it is read. They stay safe to walk:
# - No handle shares delete, so no held folder or file can be renamed, removed or
#   replaced, also not by POSIX or extended renames and deletes (tested).
# - A folder whose child is open is not empty, so it cannot become a reparse point.
# - Before that, an emptied folder can become a junction, but Windows refuses to
#   open a child relative to it.
_SHARE_FOLDER = _SHARE_READ | 2  # FILE_SHARE_WRITE
_SYNC = 0x100000
_READ_ATTRIBUTES = 0x80
_READ_DATA = 1
_TRAVERSE = 0x20
_BACKUP_SEMANTICS = 0x02000000
_OPEN_REPARSE_POINT = 0x00200000
_RESERVED = re.compile(r"^(?:CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(?:COM|LPT)[1-9¹²³])(?:\.|$)", re.I)


class _UnicodeString(ctypes.Structure):
    _fields_ = [("length", w.USHORT), ("capacity", w.USHORT), ("buffer", w.LPWSTR)]


class _ObjectAttributes(ctypes.Structure):
    _fields_ = [
        ("length", w.ULONG), ("root", w.HANDLE), ("name", ctypes.POINTER(_UnicodeString)),
        ("flags", w.ULONG), ("descriptor", w.LPVOID), ("quality", w.LPVOID),
    ]


class _IoStatus(ctypes.Structure):
    _fields_ = [("status", w.LPVOID), ("information", ctypes.c_size_t)]


class _AttributeTag(ctypes.Structure):
    _fields_ = [("attributes", w.DWORD), ("tag", w.DWORD)]


def _function(dll, name, result, *parameters):
    function = getattr(dll, name)
    function.restype = result
    function.argtypes = parameters
    return function


def read_image_path(path: Path) -> bytes:
    """Open each child from its pinned parent without following reparse points."""
    if not path.is_absolute():
        if path.drive or path.root:
            raise ValueError("Supply an ordinary local Windows drive path.")
        path = Path.cwd() / path
    if not re.fullmatch(r"[a-zA-Z]:\\", path.anchor):
        raise ValueError("Supply an ordinary local Windows drive path.")
    names = path.parts[1:]
    if not names or any(
        name[-1] in " ." or _RESERVED.match(name) or any(c in ':*?<>|"' or ord(c) < 32 for c in name)
        or len(name.encode("utf-16-le")) > 510 for name in names
    ):
        raise ValueError("Supply an ordinary local Windows file name.")

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    native = ctypes.WinDLL("ntdll")
    drive_type = _function(kernel, "GetDriveTypeW", w.UINT, w.LPCWSTR)
    create = _function(kernel, "CreateFileW", w.HANDLE, w.LPCWSTR, w.DWORD, w.DWORD, w.LPVOID,
                       w.DWORD, w.DWORD, w.HANDLE)
    relative_open = _function(native, "NtCreateFile", w.LONG, ctypes.POINTER(w.HANDLE), w.ULONG,
                              ctypes.POINTER(_ObjectAttributes), ctypes.POINTER(_IoStatus), w.LPVOID,
                              w.ULONG, w.ULONG, w.ULONG, w.ULONG, w.LPVOID, w.ULONG)
    close = _function(kernel, "CloseHandle", w.BOOL, w.HANDLE)
    volume = _function(kernel, "GetVolumeInformationByHandleW", w.BOOL, w.HANDLE, w.LPWSTR, w.DWORD,
                       w.LPVOID, w.LPVOID, w.LPVOID, w.LPWSTR, w.DWORD)
    attributes = _function(kernel, "GetFileInformationByHandleEx", w.BOOL, w.HANDLE, w.INT, w.LPVOID, w.DWORD)
    file_type = _function(kernel, "GetFileType", w.DWORD, w.HANDLE)

    def verify(handle, directory):
        info = _AttributeTag()
        if (file_type(handle) != 1
                or not attributes(handle, 9, ctypes.byref(info), ctypes.sizeof(info))
                or info.attributes & _REPARSE
                or bool(info.attributes & _DIRECTORY) != directory):
            raise ValueError("The image source could not be verified as a local regular file.")

    if drive_type(path.anchor) != 3:
        raise ValueError("The image source must be on a local fixed drive.")
    directory_access = _TRAVERSE | _READ_ATTRIBUTES | _SYNC
    file_access = _READ_DATA | _READ_ATTRIBUTES | _SYNC
    with ExitStack() as stack:
        root = create(path.anchor, directory_access, _SHARE_FOLDER, None, 3,
                      _BACKUP_SEMANTICS | _OPEN_REPARSE_POINT, None)
        if root == _INVALID_HANDLE:
            raise OSError()
        stack.callback(close, root)
        verify(root, True)
        filesystem = ctypes.create_unicode_buffer(32)
        if not volume(root, None, 0, None, None, None, filesystem, len(filesystem)) or (
            filesystem.value not in {"NTFS", "ReFS"}
        ):
            raise ValueError("The image source must be on a qualified local filesystem.")

        parent = root
        for index, name in enumerate(names):
            directory = index + 1 != len(names)
            length = len(name.encode("utf-16-le"))
            unicode = _UnicodeString(length, length + 2, name)
            # OBJ_DONT_REPARSE refuses name redirection while resolving a child.
            # FILE_OPEN_REPARSE_POINT also lets verify reject an opened reparse object.
            address = _ObjectAttributes(ctypes.sizeof(_ObjectAttributes), parent, ctypes.pointer(unicode),
                                        0x1040, None, None)
            handle, status = w.HANDLE(), _IoStatus()
            options = _OPEN_REPARSE_POINT | 0x20 | (1 if directory else 0x40)
            access = directory_access if directory else file_access
            if relative_open(ctypes.byref(handle), access, ctypes.byref(address), ctypes.byref(status),
                             None, 0, _SHARE_FOLDER if directory else _SHARE_READ, 1, options,
                             None, 0) != 0:
                if handle.value:
                    close(handle)
                raise OSError()
            if directory:
                stack.callback(close, handle)
            else:
                leaf = handle
            parent = handle
            try:
                verify(handle, directory)
            except ValueError:
                if not directory:
                    close(handle)
                raise

        try:
            fd = msvcrt.open_osfhandle(leaf.value, os.O_RDONLY | os.O_BINARY)
        except OSError:
            close(leaf)
            raise
        with os.fdopen(fd, "rb") as source:
            before = os.fstat(source.fileno())
            if not 0 < before.st_size <= MAX_IMAGE_BYTES:
                raise ValueError(INPUT_MESSAGES["image_bytes"])
            data = source.read(MAX_IMAGE_BYTES + 1)
            if len(data) != before.st_size or _stamp(os.fstat(source.fileno())) != _stamp(before):
                raise ValueError("The image source changed during the read.")
            return data
