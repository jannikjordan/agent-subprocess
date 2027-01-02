"""Validate and stage release binaries and the conformance harness."""

import json
import shutil
import struct
from pathlib import Path

from argument_gate import check_argument_gate
from asset_catalog import CORE, target

# Strings that exist only in builds that read the test hooks or serve the
# discovery probe.
HOOK_MARKERS = (b"AGENT_SUBPROCESS_CORE_TEST_", b"test-hook:", b"--test-discover", b"x_test_interactive")


def macho_minimum(data: bytes) -> str:
    """Return the minimum macOS version recorded in a 64-bit Mach-O file."""
    ncmds = struct.unpack_from("<I", data, 16)[0]
    offset = 32
    for _ in range(ncmds):
        command, size = struct.unpack_from("<II", data, offset)
        if command in (0x32, 0x24):  # LC_BUILD_VERSION, LC_VERSION_MIN_MACOSX
            field = offset + (12 if command == 0x32 else 8)
            version = struct.unpack_from("<I", data, field)[0]
            return f"{version >> 16}.{(version >> 8) & 0xFF}"
        offset += size
    raise ValueError("The Mach-O file records no minimum macOS version.")


def elf_interpreter(data: bytes) -> bool:
    """True when a 64-bit ELF file asks for a dynamic loader."""
    phoff = struct.unpack_from("<Q", data, 32)[0]
    phentsize, phnum = struct.unpack_from("<HH", data, 54)
    return any(
        struct.unpack_from("<I", data, phoff + index * phentsize)[0] == 3  # PT_INTERP
        for index in range(phnum)
    )


def check_static_elf(path: Path, data: bytes) -> None:
    """Require a 64-bit ELF executable that can start without an interpreter."""
    if data[:5] != b"\x7fELF\x02":
        raise ValueError(f"{path} is not a 64-bit ELF file.")
    if elf_interpreter(data):
        raise ValueError(f"{path} is dynamically linked and requires an ELF interpreter.")


def check_core(triple: str, path: Path) -> None:
    """Check that a core matches its target and has no test hooks."""
    spec = target(triple)
    data = path.read_bytes()
    if data[:4] == b"\xcf\xfa\xed\xfe":
        machine = struct.unpack_from("<I", data, 4)[0]
        if spec.macos is None:
            raise ValueError(f"{path} is a Mach-O file, expected {triple}.")
        minimum = macho_minimum(data)
        if minimum != spec.macos:
            raise ValueError(f"{path} needs macOS {minimum}, the tag says {spec.macos}.")
    elif data[:4] == b"\x7fELF":
        check_static_elf(path, data)
        machine = struct.unpack_from("<H", data, 18)[0]
    elif data[:2] == b"MZ":
        header = struct.unpack_from("<I", data, 0x3C)[0]
        if data[header : header + 4] != b"PE\0\0":
            raise ValueError(f"{path} is not a PE file.")
        machine = struct.unpack_from("<H", data, header + 4)[0]
    else:
        raise ValueError(f"{path} is not an executable this project ships.")
    if machine != spec.machine:
        raise ValueError(f"{path} is built for machine {machine:#x}, not {triple}.")
    for marker in HOOK_MARKERS:
        if marker in data:
            raise ValueError(f"{path} contains test hook text {marker.decode()!r}.")


def harness_executable(messages: Path) -> Path:
    """Find the conformance test binary in cargo's JSON messages."""
    for line in messages.read_text("utf-8").splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if (
            message.get("reason") == "compiler-artifact"
            and message["target"]["name"] == "conformance"
            and message["profile"]["test"]
            and message.get("executable")
        ):
            return Path(message["executable"])
    raise ValueError("cargo reported no conformance test executable.")


def stage(triple: str, release: Path, messages: Path, out: Path) -> None:
    """Copy one target's core, test fakes and conformance harness to `out`."""
    spec = target(triple)
    core = release / spec.executable(CORE)
    fake = release / spec.executable("fake-cli")
    check_core(triple, core)
    if "-linux-" in triple:
        # The PRoot filesystem has no system loader for the canary to use.
        check_static_elf(fake, fake.read_bytes())
    # Staging runs on the target's own runner, so the core can run here.
    check_argument_gate(core, fake)
    out.mkdir(parents=True, exist_ok=True)
    for source, name in (
        (core, CORE),
        (fake, "fake-cli"),
        (release / spec.executable("fake-core"), "fake-core"),
        (harness_executable(messages), "conformance"),
    ):
        shutil.copy2(source, out / spec.executable(name))
    print(f"Staged {triple} in {out}.")

