"""What other programs may do to the folders of an image while Windows reads it."""

import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

if os.name == "nt":
    import ctypes
    from ctypes import wintypes
    import msvcrt

    from agent_subprocess import _image_path_windows as reader

_CONTENT = b"synthetic image"


def _set_junction(folder: Path, target: Path) -> None:
    """Turn an existing empty folder into a junction, which needs write access to it."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateFileW.restype = wintypes.HANDLE
    kernel.CreateFileW.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
                                   wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE)
    kernel.DeviceIoControl.argtypes = (wintypes.HANDLE, wintypes.DWORD, wintypes.LPCSTR, wintypes.DWORD,
                                       wintypes.LPVOID, wintypes.DWORD, wintypes.LPVOID, wintypes.LPVOID)
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    # GENERIC_WRITE, all sharing, OPEN_EXISTING, a folder itself rather than its target.
    handle = kernel.CreateFileW(str(folder), 0x40000000, 7, None, 3, 0x02200000, None)
    if handle == wintypes.HANDLE(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        name = f"\\??\\{target}".encode("utf-16-le")
        paths = name + b"\0\0\0\0"
        # A mount point reparse buffer: tag, length, then the two names' offsets and lengths.
        data = struct.pack("<IHHHHHH", 0xA0000003, 8 + len(paths), 0, 0, len(name), len(name) + 2, 0) + paths
        returned = wintypes.DWORD()
        if not kernel.DeviceIoControl(handle, 0x900A4, data, len(data), None, 0, ctypes.byref(returned), None):
            raise ctypes.WinError(ctypes.get_last_error())
    finally:
        kernel.CloseHandle(handle)


def _extended(source: Path, target: Path | None) -> None:
    """Delete `source`, or rename it over `target`, with POSIX semantics that ignore read-only."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateFileW.restype = wintypes.HANDLE
    kernel.CreateFileW.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
                                   wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE)
    kernel.SetFileInformationByHandle.argtypes = (wintypes.HANDLE, ctypes.c_int, wintypes.LPCSTR, wintypes.DWORD)
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    # DELETE, all sharing, OPEN_EXISTING, a folder itself rather than its target.
    handle = kernel.CreateFileW(str(source), 0x10000, 7, None, 3, 0x02200000, None)
    if handle == wintypes.HANDLE(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        if target is None:
            # FileDispositionInfoEx: delete, POSIX, ignore read-only.
            kind, data = 21, struct.pack("<I", 0x13)
        else:
            # FileRenameInfoEx: replace, POSIX, ignore read-only; then root and name.
            name = str(target).encode("utf-16-le")
            kind, data = 22, struct.pack("<I4xQI", 0x43, 0, len(name)) + name + b"\0\0"
        if not kernel.SetFileInformationByHandle(handle, kind, data, len(data)):
            raise ctypes.WinError(ctypes.get_last_error())
    finally:
        kernel.CloseHandle(handle)


@unittest.skipUnless(sys.platform == "win32", "Windows folder sharing")
class WindowsImageFolders(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.outer = self.root / "outer"
        self.folder = self.outer / "inner"
        self.folder.mkdir(parents=True)
        self.image = self.folder / "image"
        self.image.write_bytes(_CONTENT)

    def read_while(self, action) -> bytes:
        """Read the image and run `action` once, with every folder and the file open."""
        opened, done = msvcrt.open_osfhandle, []

        def during(*arguments):
            if not done:
                done.append(True)
                action()
            return opened(*arguments)

        with patch.object(msvcrt, "open_osfhandle", during):
            data = reader.read_image_path(self.image)
        self.assertTrue(done)
        return data

    def test_another_program_can_write_into_the_folders(self):
        script = ("import os, sys\nfor folder in sys.argv[2:]:\n"
                  "    source = os.path.join(sys.argv[1], 'source')\n"
                  "    open(source, 'wb').close()\n"
                  "    os.rename(source, os.path.join(folder, 'arrived'))\n")

        def write():
            subprocess.run([sys.executable, "-I", "-c", script, self.root, self.folder, self.outer], check=True)

        self.assertEqual(self.read_while(write), _CONTENT)
        self.assertTrue((self.folder / "arrived").exists() and (self.outer / "arrived").exists())

    def test_the_folders_and_the_file_cannot_be_replaced(self):
        other = self.root / "other"
        other.write_bytes(b"replacement")
        empty = self.root / "empty"
        empty.mkdir()

        def replace():
            for change in (lambda: self.folder.rename(self.outer / "moved"),
                           lambda: self.outer.rename(self.root / "moved"),
                           lambda: os.replace(other, self.image),
                           self.image.unlink,
                           lambda: self.image.write_bytes(b"replacement"),
                           lambda: _set_junction(self.folder, self.root),
                           lambda: _extended(other, self.image),
                           lambda: _extended(empty, self.folder),
                           lambda: _extended(self.image, None),
                           lambda: _extended(self.folder, None)):
                with self.assertRaises(OSError):
                    change()

        self.assertEqual(self.read_while(replace), _CONTENT)
        # The same extended rename works once nothing is held.
        _extended(other, self.image)
        self.assertEqual(self.image.read_bytes(), b"replacement")

    def test_a_folder_turned_into_a_junction_before_its_child_opens_is_not_followed(self):
        decoy = self.root / "decoy"
        decoy.mkdir()
        (decoy / "image").write_bytes(b"redirected")
        function, redirected = reader._function, []

        def functions(dll, name, *types):
            found = function(dll, name, *types)
            if name != "NtCreateFile":
                return found

            def opening(*arguments):
                # Only the file is opened without the right to traverse.
                if not arguments[1] & reader._TRAVERSE:
                    self.image.rename(self.root / "taken")
                    _set_junction(self.folder, decoy)
                    redirected.append(True)
                return found(*arguments)

            return opening

        try:
            with patch.object(reader, "_function", functions), self.assertRaises(OSError):
                reader.read_image_path(self.image)
            self.assertTrue(redirected)
            self.assertEqual((self.folder / "image").read_bytes(), b"redirected")
        finally:
            if redirected:
                os.rmdir(self.folder)


if __name__ == "__main__":
    unittest.main()
