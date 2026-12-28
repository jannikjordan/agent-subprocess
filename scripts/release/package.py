"""Build and check the release assets: core binaries, Python wheels and the sdist."""

import argparse
import asyncio
import base64
import ctypes
import hashlib
import importlib.metadata
import json
import os
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import tomllib
import venv
import zipfile
from collections.abc import Collection, Mapping
from dataclasses import dataclass
from pathlib import Path, PurePath, PurePosixPath

SUMMARY = __doc__
ROOT = Path(__file__).resolve().parents[2]
# The Python package, with its own pyproject.toml, README and LICENSE.
PYTHON = ROOT / "src/sdks/python"
PYTHON_METADATA = PYTHON / "pyproject.toml"
# Where a revision keeps the package version, relative to the repository root:
# the SDK, then its folder and the root file of revisions before each move.
METADATA_PATHS = (PYTHON_METADATA.relative_to(ROOT).as_posix(), "sdks/python/pyproject.toml", "pyproject.toml")
CORE = "agent-subprocess-core"
DISTRIBUTION = "agent_subprocess"
# Strings that exist only in builds that read the test hooks or serve the
# discovery probe.
HOOK_MARKERS = (b"AGENT_SUBPROCESS_CORE_TEST_", b"test-hook:", b"--test-discover", b"x_test_interactive")
# A release core must refuse any command line this fast.
ARGUMENT_GATE_SECONDS = 5
ARGUMENT_GATE_EXIT = 2
GATE_OBSERVATIONS = "invocations.jsonl"
# The environment roots core discovery reads besides PATH.
DISCOVERY_ROOTS = (
    "HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "PROGRAMFILES", "PROGRAMW6432",
    "NPM_CONFIG_PREFIX", "HOMEBREW_PREFIX", "CODEX_INSTALL_DIR",
)  # fmt: skip
# Executable files in a wheel need these mode bits so pip keeps them runnable.
EXECUTABLE_MODE = stat.S_IFREG | 0o755
REGULAR_MODE = stat.S_IFREG | 0o644
ZIP_EPOCH = (1980, 1, 1, 0, 0, 0)
# The provider configuration homes, redirected with the discovery roots.
CONFIG_HOMES = ("XDG_CONFIG_HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR")
# The fixed macOS roots core discovery reads besides the environment ones:
# the system binary directories of discovery.rs `Host::current`, the npm
# module directories beside them and the applications directory. The
# argument gate hides them with sandbox-exec. Linux uses a fresh root
# filesystem instead, and Windows has no fixed system discovery roots.
MAC_FIXED_ROOTS = ("/opt/homebrew", "/usr/local", "/usr/bin", "/usr/lib/node_modules", "/Applications")
# A Linux canary exercises a real Codex candidate without writing to a system directory.
LINUX_CANARY = "/usr/local/bin/codex"
CANARY_VISIBLE = 19  # fake-cli --package-paths-absent
# Windows process creation flag: start suspended until the job holds it.
CREATE_SUSPENDED = 0x4
# How much of a core's stdout the gate reads at once; it keeps only the count.
READ_CHUNK = 65536
# The deployment override of the core (see agent_subprocess._transport.locate).
CORE_PATH_VARIABLE = "AGENT_SUBPROCESS_CORE_PATH"
# The release skip set that `cargo test --release` recorded next to a harness.
RELEASE_SKIPS = "release-skips.txt"
WIRE_CASES = ROOT / "tests/conformance/cases"
# The shared runner constants (docs/protocol/runner-contract.md#runner-constants).
RUNNER_CONSTANTS = ROOT / "tests/conformance/runner.json"
CORE_FEATURES = ROOT / "tests/conformance/core-features.json"
# The reasons of a runner's unpassed-case manifest (docs/protocol/runners.md).
UNPASSED, FEATURE_SKIPPED = "unpassed", "feature_skipped"
# The SDKs whose packaged smoke this script runs.
SMOKE_SDKS = ("python",)


@dataclass(frozen=True)
class Target:
    """One Rust target and the wheel platform tags its core supports."""

    triple: str
    platforms: tuple[str, ...]
    machine: int
    macos: str | None = None

    @property
    def windows(self) -> bool:
        return "windows" in self.triple

    @property
    def suffix(self) -> str:
        return ".exe" if self.windows else ""

    def executable(self, name: str) -> str:
        return name + self.suffix


# Machine codes: Mach-O CPU type, ELF e_machine and PE machine.
TARGETS = {
    target.triple: target
    for target in (
        Target("aarch64-apple-darwin", ("macosx_11_0_arm64",), 0x0100000C, "11.0"),
        # The musl core is fully static, so it runs on glibc and musl hosts.
        Target(
            "x86_64-unknown-linux-musl",
            ("manylinux_2_17_x86_64", "manylinux2014_x86_64", "musllinux_1_1_x86_64"),
            62,
        ),
        Target(
            "aarch64-unknown-linux-musl",
            ("manylinux_2_17_aarch64", "manylinux2014_aarch64", "musllinux_1_1_aarch64"),
            183,
        ),
        Target("x86_64-pc-windows-msvc", ("win_amd64",), 0x8664),
        Target("aarch64-pc-windows-msvc", ("win_arm64",), 0xAA64),
    )
}


def target(triple: str) -> Target:
    """Look up a supported Rust target."""
    if triple not in TARGETS:
        raise ValueError(f"Unsupported target {triple}.")
    return TARGETS[triple]


def sha256(path: Path) -> str:
    """Hex SHA-256 of a file."""
    return hashlib.sha256(path.read_bytes()).hexdigest()


def core_asset(version: str, spec: Target) -> str:
    """Release asset name of one target's bare core."""
    return f"{CORE}-{version}-{spec.triple}{spec.suffix}"


def wheel_name(version: str, spec: Target) -> str:
    """File name of one target's platform wheel."""
    return f"{DISTRIBUTION}-{version}-py3-none-{'.'.join(spec.platforms)}.whl"


def sdist_name(version: str) -> str:
    """File name of the source distribution."""
    return f"{DISTRIBUTION}-{version}.tar.gz"


def asset_names(version: str) -> set[str]:
    """Every file a release of `version` lists in SHA256SUMS."""
    return {sdist_name(version)}.union(
        *({core_asset(version, spec), wheel_name(version, spec)} for spec in TARGETS.values())
    )


def project_version() -> str:
    """The Python package version, which the bundled core must match."""
    python = tomllib.loads(PYTHON_METADATA.read_text("utf-8"))
    core = tomllib.loads((ROOT / "src/core/crates/core/Cargo.toml").read_text("utf-8"))
    version, core_version = python["project"]["version"], core["package"]["version"]
    if version != core_version:
        raise ValueError(f"Package {version} and core {core_version} versions differ.")
    return version


# ---- Binary checks ---------------------------------------------------------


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


def check_argument_gate(core: Path, fake: Path) -> None:
    """Check that a release core refuses a command line before it does anything.

    Started with `--test-discover codex`, stdin open, a copy of the fake CLI
    alone on PATH, every environment root and configuration home redirected
    to an empty directory, which is also its working directory, and on macOS
    and Linux the fixed roots hidden, the core must exit with status 2 within
    the time limit, leave stdout closed and empty (no hello) and start no
    provider. The fake records every invocation. Exit and stdout share one
    deadline, so a descendant that holds stdout fails the check. The core's
    process group (a job object on Windows) is killed afterwards.
    """
    # The core runs in an empty working directory, so a relative path would miss it.
    core = Path(core).resolve()
    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary).resolve()
        linux = sys.platform == "linux"
        if linux:
            root = root / "rootfs"
            root.mkdir()
        directory = root / ("fixture-bin" if linux else "bin")
        directory.mkdir()
        codex = directory / ("codex.exe" if os.name == "nt" else "codex")
        shutil.copy2(fake, codex)
        scenario = {"version": "codex-cli 0.0.0", "observe": GATE_OBSERVATIONS}
        codex.with_name(codex.name + ".scenario.json").write_text(json.dumps(scenario), "utf-8")
        empty = root / "empty"
        empty.mkdir()
        command = [str(core), "--test-discover", "codex"]
        if linux:
            command, env = linux_gate_command(command, codex, empty)
        else:
            command, env = hidden(command), gate_environment(directory, empty, os.environ)
        status, written, held = run_refused(command, env, empty)
        if status != ARGUMENT_GATE_EXIT:
            raise ValueError(
                f"{core} must exit with {ARGUMENT_GATE_EXIT} within {ARGUMENT_GATE_SECONDS} s "
                f"of a command line, got {'no exit' if status is None else status}."
            )
        if held:
            raise ValueError(f"{core} left stdout open after a command line.")
        if written:
            raise ValueError(f"{core} wrote {written} bytes to stdout after a command line.")
        if (directory / GATE_OBSERVATIONS).exists():
            raise ValueError(f"{core} started a provider after a command line.")


def hidden(command: list[str]) -> list[str]:
    """Wrap `command` so it runs with the fixed macOS discovery roots hidden; elsewhere unchanged."""
    if sys.platform != "darwin":
        return command
    paths = " ".join(f'(subpath "{root}")' for root in MAC_FIXED_ROOTS)
    profile = f"(version 1)(allow default)(deny file-read* {paths})"
    return ["/usr/bin/sandbox-exec", "-p", profile, *command]


def gate_environment(directory: PurePath, empty: PurePath, inherited: Mapping[str, str]) -> dict[str, str]:
    """Point discovery and configuration at the gate fixtures, including on case-insensitive hosts."""
    redirected = (*DISCOVERY_ROOTS, *CONFIG_HOMES)
    roots = {name.upper() for name in (*redirected, "PATH")}
    env = {key: value for key, value in inherited.items() if key.upper() not in roots}
    env.update(dict.fromkeys(redirected, str(empty)), PATH=str(directory))
    return env


def linux_gate_command(command: list[str], fake: Path, empty: Path) -> tuple[list[str], dict[str, str]]:
    """Prepare and verify the Linux filesystem view for the trusted staging check."""
    proot = shutil.which("proot")
    if proot is None:
        raise ValueError("The Linux argument gate requires PRoot on PATH.")
    proot = os.path.abspath(proot)

    root = empty.parent
    scratch = root.parent
    core = root / "package-core"
    shutil.copy2(command[0], core)
    guest = PurePosixPath("/")
    guest_fake = guest / fake.relative_to(root).as_posix()
    guest_empty = guest / empty.relative_to(root).as_posix()
    # The fake uses /proc/self/exe for its scenario and /dev/null for stdio.
    # PRoot's -R/-S aliases would bind extra host paths into this view.
    gate = [proot, "-r", str(root), "-w", str(guest_empty), "-b", "/proc", "-b", "/dev/null"]
    env = gate_environment(guest_fake.parent, guest_empty, {})
    env["PROOT_TMP_DIR"] = str(scratch)

    # Give the positive control its own view with a fake at a fixed absolute
    # path. A host installation is never executed or overwritten.
    outside = scratch / "outside"
    canary = outside / LINUX_CANARY.lstrip("/")
    canary.parent.mkdir(parents=True)
    shutil.copy2(fake, canary)
    check_gate_canary(
        [proot, "-r", str(outside), "-w", "/", LINUX_CANARY, "--package-paths-absent", LINUX_CANARY],
        env, expected=CANARY_VISIBLE, description="visible outside the gate",
    )
    # All Linux fixed binary directories and their derived npm directories
    # descend from these roots, including /lib/node_modules via /bin.
    check_gate_canary(
        [*gate, str(guest_fake), "--package-paths-absent", LINUX_CANARY, "/usr", "/bin", "/home", "/lib"],
        env, expected=0, description="absent inside the gate",
    )
    check_gate_provider([*gate, str(guest_fake), "--version"], env, fake.with_name(GATE_OBSERVATIONS))
    return [*gate, str(guest / core.name), *command[1:]], env


def check_gate_canary(command: list[str], env: dict[str, str], *, expected: int, description: str) -> None:
    """Require the filesystem probe to return the expected visibility result."""
    result = run_gate_probe(command, env, f"canary ({description})")
    if result.returncode != expected:
        raise ValueError(
            f"Linux argument gate canary must be {description}, got exit {result.returncode}. {result.stderr.strip()}"
        )


def check_gate_provider(command: list[str], env: dict[str, str], observations: Path) -> None:
    """Prove that a normal provider invocation can load its scenario and record itself."""
    result = run_gate_probe(command, env, "provider preflight")
    if result.returncode != 0:
        raise ValueError(
            f"Linux argument gate provider preflight exited with {result.returncode}. {result.stderr.strip()}"
        )
    try:
        record = json.loads(observations.read_text("utf-8"))
    except (OSError, ValueError) as error:
        raise ValueError("Linux argument gate provider preflight produced no valid invocation record.") from error
    if not isinstance(record, dict) or record.get("kind") != "version" or record.get("argv") != ["--version"]:
        raise ValueError("Linux argument gate provider preflight produced an unexpected invocation record.")
    # Leave only invocations made by the core for the argument gate to detect.
    observations.unlink()


def run_gate_probe(command: list[str], env: dict[str, str], description: str) -> subprocess.CompletedProcess[str]:
    """Run a bounded Linux probe before launching the core under PRoot."""
    try:
        return subprocess.run(command, env=env, capture_output=True, text=True, timeout=ARGUMENT_GATE_SECONDS)
    except subprocess.TimeoutExpired as error:
        raise ValueError(f"Linux argument gate {description} timed out.") from error


def run_refused(command: list[str], env: dict[str, str], cwd: Path) -> tuple[int | None, int, bool]:
    """Start `command` with stdin open and give it one deadline to exit and close stdout.

    Returns its exit status (None past the deadline), the bytes it wrote to
    stdout and whether stdout was still held open at the deadline. Stdout is
    read in chunks and only counted; a failed read is raised.
    """
    deadline = time.monotonic() + ARGUMENT_GATE_SECONDS
    if os.name == "nt":
        options = {"creationflags": CREATE_SUSPENDED}
    else:
        options = {"start_new_session": True}
    process = subprocess.Popen(
        command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, cwd=cwd,
        **options,
    )
    try:
        kill = windows_job(process) if os.name == "nt" else lambda: group_kill(process)
    except OSError:
        process.stdin.close()
        process.stdout.close()
        raise
    written, failures = [], []

    def read() -> None:
        try:
            written.append(count_bytes(process.stdout))
        except OSError as error:
            failures.append(error)

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    try:
        status = process.wait(timeout=max(0, deadline - time.monotonic()))
    except subprocess.TimeoutExpired:
        status = None
    reader.join(timeout=max(0, deadline - time.monotonic()))
    held = reader.is_alive()
    # Whatever the core left behind goes with its group or job.
    kill()
    reap(process)
    reader.join(timeout=ARGUMENT_GATE_SECONDS)
    process.stdin.close()
    if not reader.is_alive():
        process.stdout.close()
    if failures:
        raise failures[0]
    return status, sum(written), held


def count_bytes(stream) -> int:
    """Read `stream` to its end in bounded chunks and return how many bytes it held."""
    count = 0
    while chunk := os.read(stream.fileno(), READ_CHUNK):
        count += len(chunk)
    return count


def reap(process: subprocess.Popen) -> None:
    """Wait a bounded time for a killed process, killing it directly if it lingers.

    Raises `subprocess.TimeoutExpired` when even that does not end it.
    """
    try:
        process.wait(timeout=ARGUMENT_GATE_SECONDS)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=ARGUMENT_GATE_SECONDS)


def group_kill(process: subprocess.Popen) -> None:
    """Kill the POSIX process group `process` leads."""
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def windows_job(process: subprocess.Popen):
    """Put a suspended Windows process into a new job object, then resume it.

    The process starts suspended so no descendant can escape the job. Returns
    the function that kills everything in the job and closes it. On any
    failure the process is killed and reaped, the job closed and `OSError`
    raised.
    """
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateJobObjectW.restype = ctypes.c_void_p
    kernel32.AssignProcessToJobObject.argtypes = (ctypes.c_void_p, ctypes.c_void_p)
    kernel32.TerminateJobObject.argtypes = (ctypes.c_void_p, ctypes.c_uint)
    kernel32.CloseHandle.argtypes = (ctypes.c_void_p,)
    ntdll = ctypes.WinDLL("ntdll")
    ntdll.NtResumeProcess.argtypes = (ctypes.c_void_p,)
    ntdll.NtResumeProcess.restype = ctypes.c_long

    def fail(action: str, code: int):
        process.kill()
        reap(process)
        raise OSError(code, f"cannot {action}")

    job = kernel32.CreateJobObjectW(None, None)
    if not job:
        fail("create a job object", ctypes.get_last_error())
    if not kernel32.AssignProcessToJobObject(job, int(process._handle)):
        error = ctypes.get_last_error()
        kernel32.CloseHandle(job)
        fail("put the core into a job object", error)
    if status := ntdll.NtResumeProcess(int(process._handle)):
        kernel32.TerminateJobObject(job, 1)
        kernel32.CloseHandle(job)
        fail("resume the core", status)

    def kill() -> None:
        error = None if kernel32.TerminateJobObject(job, 1) else ctypes.get_last_error()
        kernel32.CloseHandle(job)
        if error is not None:  # Descendants may live on: the caller must hear of it.
            fail("terminate the job object", error)

    return kill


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


# ---- Wheels ----------------------------------------------------------------


def record_hash(data: bytes) -> str:
    digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=")
    return "sha256=" + digest.decode()


def setuptools_build(hook: str, out: Path) -> Path:
    """Run one setuptools PEP 517 hook from the package directory and return its output."""
    # The hook runs from the package directory, so a relative path would move with it.
    out = out.resolve()
    script = f"import sys, setuptools.build_meta as b; print(b.{hook}(sys.argv[1]))"
    name = subprocess.check_output(
        [sys.executable, "-c", script, str(out)], cwd=PYTHON, encoding="utf-8"
    ).splitlines()[-1]
    return out / name


def platform_wheel(pure: Path, spec: Target, core: Path, out: Path) -> Path:
    """Repack the pure wheel with the core and the target's platform tags."""
    name, version, *_ = pure.name.split("-")
    wheel = out / wheel_name(version, spec)
    info = f"{name}-{version}.dist-info"
    member = f"{DISTRIBUTION}/_core/{spec.executable(CORE)}"
    records = []
    with zipfile.ZipFile(pure) as source, zipfile.ZipFile(
        wheel, "w", zipfile.ZIP_DEFLATED
    ) as target_zip:

        def add(path: str, data: bytes, mode: int, date_time=ZIP_EPOCH) -> None:
            entry = zipfile.ZipInfo(path, date_time)
            entry.external_attr = mode << 16
            entry.compress_type = zipfile.ZIP_DEFLATED
            target_zip.writestr(entry, data)
            records.append(f"{path},{record_hash(data)},{len(data)}")

        for entry in source.infolist():
            if entry.filename in (f"{info}/WHEEL", f"{info}/RECORD"):
                continue
            if "/_core/" in entry.filename:
                raise ValueError("The pure wheel already contains a core.")
            add(entry.filename, source.read(entry), REGULAR_MODE, entry.date_time)
        add(member, core.read_bytes(), EXECUTABLE_MODE)
        metadata = [
            line
            for line in source.read(f"{info}/WHEEL").decode().splitlines()
            if line.strip() and not line.startswith(("Root-Is-Purelib:", "Tag:"))
        ]
        metadata.append("Root-Is-Purelib: false")
        metadata.extend(f"Tag: py3-none-{platform}" for platform in spec.platforms)
        add(f"{info}/WHEEL", ("\n".join(metadata) + "\n").encode(), REGULAR_MODE)
        record = "\n".join([*records, f"{info}/RECORD,,"]) + "\n"
        entry = zipfile.ZipInfo(f"{info}/RECORD", ZIP_EPOCH)
        entry.external_attr = REGULAR_MODE << 16
        entry.compress_type = zipfile.ZIP_DEFLATED
        target_zip.writestr(entry, record)
    return wheel


def wheels(cores: Path, out: Path) -> None:
    """Build the sdist and one platform wheel per staged core in `cores`."""
    version = project_version()
    out.mkdir(parents=True, exist_ok=True)
    sdist = setuptools_build("build_sdist", out)
    print(f"Built {sdist.name}.")
    with tempfile.TemporaryDirectory() as temporary:
        pure = setuptools_build("build_wheel", Path(temporary))
        if pure.name != f"{DISTRIBUTION}-{version}-py3-none-any.whl":
            raise ValueError(f"Unexpected pure wheel {pure.name}.")
        staged = sorted(path for path in cores.iterdir() if path.is_dir())
        if not staged:
            raise ValueError(f"No staged cores in {cores}.")
        for directory in staged:
            spec = target(directory.name.removeprefix("core-"))
            core = directory / spec.executable(CORE)
            check_core(spec.triple, core)
            print(f"Built {platform_wheel(pure, spec, core, out).name}.")


# ---- Release assets --------------------------------------------------------


def assets(cores: Path, python: Path, out: Path) -> None:
    """Collect every release asset in `out` and write SHA256SUMS."""
    version = project_version()
    out.mkdir(parents=True, exist_ok=True)
    for spec in TARGETS.values():
        core = cores / f"core-{spec.triple}" / spec.executable(CORE)
        check_core(spec.triple, core)
        shutil.copyfile(core, out / core_asset(version, spec))
        wheel = wheel_name(version, spec)
        shutil.copyfile(python / wheel, out / wheel)
    sdist = sdist_name(version)
    shutil.copyfile(python / sdist, out / sdist)
    names = sorted(asset_names(version))
    sums = "".join(f"{sha256(out / name)}  {name}\n" for name in names)
    (out / "SHA256SUMS").write_text(sums, "utf-8")
    print(sums, end="")


# ---- Install checks --------------------------------------------------------


def check_sdist(sdist: Path) -> None:
    """Check the built sdist's contents and that installing it gives no core."""
    with tarfile.open(sdist) as archive:
        members = [name.partition("/")[2] for name in archive.getnames()]
    unwanted = [name for name in members if name.startswith("tests/") or "/_core/" in name]
    if unwanted:
        raise ValueError(f"The sdist must not contain {unwanted[0]}.")
    check_coreless(str(sdist.resolve()))


def check_source() -> None:
    """Check that the source tree and a Git install of HEAD ship no core."""
    head = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, encoding="utf-8"
    ).strip()
    check_coreless(str(PYTHON))
    with tempfile.TemporaryDirectory() as temporary:
        clone = Path(temporary).resolve() / "clone"
        subprocess.run(["git", "clone", "--quiet", str(ROOT), str(clone)], check=True)
        subdirectory = PYTHON.relative_to(ROOT).as_posix()
        check_coreless(f"git+{clone.as_uri()}@{head}#subdirectory={subdirectory}")


def check_coreless(requirement: str) -> None:
    """Install `requirement` into a fresh venv with the pinned backend and run `coreless`."""
    with tempfile.TemporaryDirectory() as temporary:
        venv.create(temporary, with_pip=True)
        python = Path(temporary) / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
        pip = [str(python), "-m", "pip", "install"]
        requirements = ROOT / "scripts/release/build-requirements.txt"
        subprocess.run([*pip, "--require-hashes", "-r", str(requirements)], check=True)
        subprocess.run([*pip, "--no-index", "--no-build-isolation", requirement], check=True)
        env = {key: value for key, value in os.environ.items() if key != CORE_PATH_VARIABLE}
        # -I keeps the checkout and PYTHONPATH off the import path.
        subprocess.run(
            [str(python), "-I", str(Path(__file__).resolve()), "coreless"],
            cwd=temporary,
            env=env,
            check=True,
        )
    print(f"{requirement} installs without a core.")


def coreless() -> None:
    """Check that the installed package, which bundles no core, fails closed.

    A run and an inventory must report `core_error`, name the release wheels
    and start no provider.
    """
    from agent_subprocess import Client, Prompt, RunRequest, _core_path

    if _core_path() is not None:
        raise ValueError("The installed package bundles a core.")

    async def operate(workspace: Path):
        marker = workspace / "launched"
        provider = (
            sys.executable,
            "-c",
            f"import pathlib; pathlib.Path({str(marker)!r}).touch()",
        )
        client = Client(executables={"codex": provider, "claude": provider})
        request = RunRequest("codex", workspace, Prompt.text("Synthetic."), deadline_seconds=30)
        return await client.run(request), await client.list_providers(), marker.exists()

    with tempfile.TemporaryDirectory() as temporary:
        result, entries, launched = asyncio.run(operate(Path(temporary).resolve()))
    errors = [result.error, *(entry.error for entry in entries)]
    if result.status != "failed" or len(entries) != 2:
        raise ValueError(f"Unexpected outcomes without a core: {result.status}, {len(entries)}.")
    for error in errors:
        if error is None or error.code != "core_error" or "platform wheel" not in error.message:
            raise ValueError(f"Expected core_error naming the release wheels, got {error}.")
    if launched:
        raise ValueError("A provider started without a core.")
    print("Without a core every operation reports core_error and starts no provider.")


def launch() -> tuple[Path, dict]:
    """Start the installed wheel's core, check its hello message and return both."""
    from agent_subprocess import _core_path

    core = _core_path()
    if core is None:
        raise ValueError("The installed package bundles no core.")
    if os.name != "nt" and not os.access(core, os.X_OK):
        raise ValueError(f"{core} is not executable.")
    process = subprocess.run(
        [str(core)], input=b"", capture_output=True, timeout=30, check=True
    )
    lines = process.stdout.splitlines()
    hello = json.loads(lines[0]) if lines else {}
    expected = importlib.metadata.version("agent-subprocess")
    if (hello.get("type"), hello.get("protocol"), hello.get("core_version")) != (
        "hello",
        1,
        expected,
    ):
        raise ValueError(f"{core} did not say hello as version {expected}: {hello}")
    print(f"{core} launched as version {expected}.")
    return core, hello


# ---- Smoke test ------------------------------------------------------------


def smoke(harness: Path, pre_feature: bool = False) -> None:
    """Check an installed platform wheel on this host without Rust.

    It runs the wire conformance cases through the installed package with
    the wheel's core, whose `hello.features` must equal the SDK's declared
    features. Tests that need the debug core are deselected and listed by name. The
    harness directory must hold `RELEASE_SKIPS` from `cargo test --release`;
    the Python conformance runner must leave unpassed exactly those cases
    (`check_unpassed`), and the bundled core's conformance run must skip
    exactly them too. A deployment core override would test another core
    than the wheel's, so it is refused. `pre_feature` admits the feature
    skips of an SDK that does not support every feature yet, and declared
    features that are a subset of the core's; a release never uses it.
    """
    if CORE_PATH_VARIABLE in os.environ:
        raise ValueError(f"unset {CORE_PATH_VARIABLE}: the smoke tests the wheel's own core")
    record = harness / RELEASE_SKIPS
    if not record.is_file():
        raise ValueError(f"{record} is missing: the release skip set cannot be compared")
    core, hello = launch()
    check_features("python", set(hello.get("features", ())), pre_feature)
    suffix = ".exe" if os.name == "nt" else ""
    fake, fake_core = harness / f"fake-cli{suffix}", harness / f"fake-core{suffix}"
    conformance = harness / f"conformance{suffix}"
    for path in (fake, fake_core, conformance):
        path.chmod(path.stat().st_mode | 0o111)
    with tempfile.TemporaryDirectory() as temporary:
        deselected = Path(temporary) / "deselected"
        unpassed = Path(temporary) / "unpassed"
        env = {
            **{key: value for key, value in os.environ.items() if key != CORE_PATH_VARIABLE},
            "AGENT_SUBPROCESS_FAKE_CLI": str(fake.resolve()),
            "AGENT_SUBPROCESS_FAKE_CORE": str(fake_core.resolve()),
            "AGENT_SUBPROCESS_EXPECT_CORE": "1",
            "AGENT_SUBPROCESS_DESELECTED": str(deselected),
            "AGENT_SUBPROCESS_UNPASSED_CASES": str(unpassed),
        }
        # The smoke scope (docs/maintain/ci-and-dependencies.md#release-assets): the packaged public
        # run of the wire cases; the unit and SDK suites ran in Release checks.
        command = [sys.executable, "-m", "unittest", "discover", "-s", "tests/sdks/python", "-p", "test_conformance.py"]
        print("+", " ".join(command[1:]), flush=True)
        subprocess.run(command, cwd=ROOT, env=env, check=True)
        names = deselected.read_text("utf-8").split() if deselected.exists() else []
        print(f"Deselected (needs_debug_core): {', '.join(sorted(set(names))) or 'none'}")
        check_unpassed("python", unpassed, record, pre_feature)
    print(f"+ conformance against {core}", flush=True)
    env["AGENT_SUBPROCESS_RELEASE_CORE"] = str(core)
    env["AGENT_SUBPROCESS_REPOSITORY"] = str(ROOT)
    env["AGENT_SUBPROCESS_RELEASE_SKIP_EXPECT"] = str(record.resolve())
    subprocess.run(
        [str(conformance.resolve()), "--test-threads", "1", "--show-output"],
        cwd=ROOT,
        env=env,
        check=True,
    )


def check_unpassed(sdk: str, manifest: Path, record: Path, pre_feature: bool = False) -> None:
    """Compare an SDK runner's unpassed wire cases with the Rust harness's release skips.

    The manifest has one `<case path>\t<reason>` line per host-eligible wire
    case the runner did not pass, the reason `unpassed` or `feature_skipped`.
    A release comparison admits no feature skip. With `pre_feature`, the
    feature skips must equal the set derived here from the case files and
    the SDK's `supported-features.json`. Then the unpassed cases must equal
    the record exactly, less the cases only the Rust harness runs.
    """
    if not manifest.is_file():
        raise ValueError(f"the {sdk} conformance runner reported no outcomes")
    reasons = read_unpassed(manifest)
    skipped = {path for path, reason in reasons.items() if reason == FEATURE_SKIPPED}
    if pre_feature:
        derived = feature_skips(sdk)
        if skipped != derived:
            raise ValueError(
                f"the {sdk} feature skips differ from the case files: "
                f"only {sdk} {sorted(skipped - derived)}, only derived {sorted(derived - skipped)}"
            )
    elif skipped:
        raise ValueError(f"a release comparison admits no feature skip, {sdk} skipped {sorted(skipped)}")
    unpassed = {path for path, reason in reasons.items() if reason == UNPASSED}
    rust = set(record.read_text("utf-8").split()) - rust_only_cases()
    if unpassed != rust:
        raise ValueError(
            f"the {sdk} release skip set differs from {record}: "
            f"only {sdk} {sorted(unpassed - rust)}, only Rust {sorted(rust - unpassed)}"
        )
    print(f"{sdk} and Rust release skip sets match ({len(unpassed)}); feature-skipped {len(skipped)}.")


def read_unpassed(manifest: Path) -> dict[str, str]:
    """The case paths of a reason-coded manifest with their reasons."""
    reasons = {}
    for line in manifest.read_text("utf-8").splitlines():
        path, _, reason = line.partition("\t")
        if reason not in (UNPASSED, FEATURE_SKIPPED) or path in reasons:
            raise ValueError(f"{manifest}: unexpected line {line!r}")
        reasons[path] = reason
    return reasons


HOST_TAGS = {
    "posix_only": os.name == "posix",
    "windows_only": os.name == "nt",
    "macos_only": sys.platform == "darwin",
    "linux_only": sys.platform.startswith("linux"),
    "non_macos": sys.platform != "darwin",
}


def evidence_allows(case: dict, *, os_name: str | None = None, rows: list[dict] | None = None) -> bool:
    """Whether the case's evidence conditions match the host's packaged rows."""
    if not (conditions := case.get("run_evidence")):
        return True
    if rows is None:
        rows = json.loads((ROOT / "src/protocol/run-evidence.json").read_text("utf-8"))["routes"]
    if os_name is None:
        os_name = "linux" if sys.platform.startswith("linux") else sys.platform
    keys = ("feature", "provider", "permissions", "retention")
    return all(any(row["os"] == os_name and all(row[key] == condition[key] for key in keys)
                   for row in rows) == condition["present"] for condition in conditions)


def supported_features(sdk: str) -> set[str]:
    """The production features `src/sdks/<sdk>/supported-features.json` declares."""
    return set(json.loads((ROOT / "src" / "sdks" / sdk / "supported-features.json").read_text("utf-8")))


def check_features(sdk: str, advertised: set[str], pre_feature: bool) -> None:
    """The SDK's declared features equal the core's `hello.features`; a subset with `pre_feature`."""
    declared = supported_features(sdk)
    if declared != advertised and not (pre_feature and declared < advertised):
        raise ValueError(f"{sdk} declares the features {sorted(declared)}, the core advertises {sorted(advertised)}")


def rust_only_operations() -> set[str]:
    """The case operations only the Rust harness runs (`runner.json`)."""
    return set(json.loads(RUNNER_CONSTANTS.read_text("utf-8"))["rust_only_operations"])


def is_rust_only_case(case: dict, operations: Collection[str]) -> bool:
    """Whether a wire case has no public SDK equivalent."""
    # A Python mapping cannot preserve repeated raw schema members.
    return case["operation"] in operations or "output_schema_members" in case.get("request", {})


def rust_only_cases() -> set[str]:
    """The wire cases only the Rust harness runs."""
    operations = rust_only_operations()
    return {
        file.relative_to(WIRE_CASES).with_suffix("").as_posix()
        for file in sorted(WIRE_CASES.rglob("*.json"))
        if is_rust_only_case(json.loads(file.read_text("utf-8")), operations)
    }


def feature_skips(sdk: str) -> set[str]:
    """The wire cases a release core runs on this host that `sdk` must skip for features.

    A case must be host-eligible and runnable through an SDK. A release
    core skips cases that leave a provider to discovery, set a test hook,
    or need a scratch Windows Codex profile or a debug-only feature. The
    rest are skipped when they require a feature outside the SDK's list.
    """
    supported = supported_features(sdk)
    operations = rust_only_operations()
    debug_only = set(json.loads(CORE_FEATURES.read_text("utf-8"))["debug_only"])
    skipped = set()
    for file in sorted(WIRE_CASES.rglob("*.json")):
        case = json.loads(file.read_text("utf-8"))
        if (is_rust_only_case(case, operations) or not all(HOST_TAGS[tag] for tag in case.get("tags", ()))
                or not evidence_allows(case)):
            continue
        setup = case.get("setup", {})
        request = case.get("request", {})
        fake_profile = (
            HOST_TAGS["windows_only"] and request.get("provider") == "codex" and setup.get("resume_store") is True
        )
        hooks = "path_executables" in setup or any(
            key.startswith("AGENT_SUBPROCESS_CORE_TEST_") for key in setup.get("host_env", {})
        ) or bool(debug_only & set(case.get("requires", ()))) or fake_profile
        if not hooks and set(case.get("requires", ())) - supported:
            skipped.add(file.relative_to(WIRE_CASES).with_suffix("").as_posix())
    return skipped


class ArgumentParser(argparse.ArgumentParser):
    """Format help consistently with the other scripts."""

    summary = SUMMARY

    def format_help(self) -> str:
        """Place the script summary above the usage line."""
        return f"{self.summary}\n\nUsage:{super().format_help().removeprefix('usage:')}"


def main() -> int:
    """Run one packaging command and return a CLI exit code."""
    parser = ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    check_parser = commands.add_parser("check-core", help="check a built core")
    check_parser.add_argument("--target", required=True)
    check_parser.add_argument("core", type=Path)
    stage_parser = commands.add_parser("stage", help="stage one target's binaries")
    stage_parser.add_argument("--target", required=True)
    stage_parser.add_argument("--release-dir", type=Path, required=True)
    stage_parser.add_argument("--cargo-messages", type=Path, required=True)
    stage_parser.add_argument("--out", type=Path, required=True)
    wheels_parser = commands.add_parser("wheels", help="build the sdist and wheels")
    wheels_parser.add_argument("--cores", type=Path, required=True)
    wheels_parser.add_argument("--out", type=Path, required=True)
    assets_parser = commands.add_parser("assets", help="collect the release assets")
    assets_parser.add_argument("--cores", type=Path, required=True)
    assets_parser.add_argument("--python", type=Path, required=True)
    assets_parser.add_argument("--out", type=Path, required=True)
    sdist_parser = commands.add_parser("check-sdist", help="install the built sdist")
    sdist_parser.add_argument("sdist", type=Path)
    commands.add_parser("check-source", help="install the source tree and HEAD from Git")
    commands.add_parser("coreless", help="check an installed package without a core")
    commands.add_parser("launch", help="start the installed wheel's core")
    unpassed_parser = commands.add_parser("check-unpassed", help="compare an SDK's unpassed cases with Rust's")
    unpassed_parser.add_argument("--sdk", required=True)
    unpassed_parser.add_argument("--manifest", type=Path, required=True)
    unpassed_parser.add_argument("--record", type=Path, required=True)
    unpassed_parser.add_argument(
        "--pre-feature", action="store_true", help="rehearsal only: admit derived feature skips"
    )
    smoke_parser = commands.add_parser("smoke", help="test an installed wheel")
    smoke_parser.add_argument("--harness", type=Path, required=True)
    smoke_parser.add_argument(
        "--pre-feature", choices=SMOKE_SDKS, help="rehearsal only: admit the SDK's derived feature skips"
    )
    args = parser.parse_args()
    try:
        if args.command == "check-core":
            check_core(args.target, args.core)
            print(f"{args.core} is a clean {args.target} core.")
        elif args.command == "stage":
            stage(args.target, args.release_dir, args.cargo_messages, args.out)
        elif args.command == "wheels":
            wheels(args.cores, args.out)
        elif args.command == "assets":
            assets(args.cores, args.python, args.out)
        elif args.command == "check-sdist":
            check_sdist(args.sdist)
        elif args.command == "check-source":
            check_source()
        elif args.command == "coreless":
            coreless()
        elif args.command == "launch":
            launch()
        elif args.command == "check-unpassed":
            check_unpassed(args.sdk, args.manifest, args.record, args.pre_feature)
        else:
            smoke(args.harness, pre_feature=args.pre_feature is not None)
    except (OSError, KeyError, ValueError, struct.error) as error:
        print(f"Packaging failed. {error}", file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as error:
        print(f"Packaging failed. {error.cmd[0]} exited with {error.returncode}.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
