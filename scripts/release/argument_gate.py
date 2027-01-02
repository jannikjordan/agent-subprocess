"""Check that a release core refuses test command-line arguments."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Mapping
from pathlib import Path, PurePath, PurePosixPath

from process_tree import CREATE_SUSPENDED, await_exit, group_kill, reap, windows_job

# A release core must refuse any command line this fast.
ARGUMENT_GATE_SECONDS = 5
ARGUMENT_GATE_EXIT = 2
GATE_OBSERVATIONS = "invocations.jsonl"
# The environment roots core discovery reads besides PATH.
DISCOVERY_ROOTS = (
    "HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "PROGRAMFILES", "PROGRAMW6432",
    "NPM_CONFIG_PREFIX", "HOMEBREW_PREFIX", "CODEX_INSTALL_DIR",
)  # fmt: skip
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
# How much of a core's stdout the gate reads at once; it keeps only the count.
READ_CHUNK = 65536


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
    except (OSError, subprocess.SubprocessError):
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
        try:
            ended = await_exit(process, max(0, deadline - time.monotonic()))
            reader.join(timeout=max(0, deadline - time.monotonic()))
            held = reader.is_alive()
        finally:
            # Whatever the core left behind goes with its group or job.
            try:
                kill()
            finally:
                reap(process)
    finally:
        reader.join(timeout=ARGUMENT_GATE_SECONDS)
        process.stdin.close()
        if not reader.is_alive():
            process.stdout.close()
    if failures:
        raise failures[0]
    return process.returncode if ended else None, sum(written), held


def count_bytes(stream) -> int:
    """Read `stream` to its end in bounded chunks and return how many bytes it held."""
    count = 0
    while chunk := os.read(stream.fileno(), READ_CHUNK):
        count += len(chunk)
    return count
