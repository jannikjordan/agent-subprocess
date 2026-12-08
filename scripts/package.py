"""Build and check the release assets: core binaries, Python wheels and the sdist."""

import argparse
import asyncio
import base64
import hashlib
import importlib.metadata
import json
import os
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import venv
import zipfile
from dataclasses import dataclass
from pathlib import Path

SUMMARY = __doc__
ROOT = Path(__file__).resolve().parents[1]
# The Python package, with its own pyproject.toml, README and LICENSE.
PYTHON = ROOT / "sdks/python"
PYTHON_METADATA = PYTHON / "pyproject.toml"
# Where a revision keeps the package version, relative to the repository root:
# the SDK, then the root file of revisions before the move.
METADATA_PATHS = (PYTHON_METADATA.relative_to(ROOT).as_posix(), "pyproject.toml")
CORE = "agent-subprocess-core"
DISTRIBUTION = "agent_subprocess"
# Strings that exist only in builds that read the test hooks.
HOOK_MARKERS = (b"AGENT_SUBPROCESS_CORE_TEST_", b"test-hook:")
# Executable files in a wheel need these mode bits so pip keeps them runnable.
EXECUTABLE_MODE = stat.S_IFREG | 0o755
REGULAR_MODE = stat.S_IFREG | 0o644
ZIP_EPOCH = (1980, 1, 1, 0, 0, 0)
# The deployment override of the core (see agent_subprocess._core).
CORE_PATH_VARIABLE = "AGENT_SUBPROCESS_CORE_PATH"
# The release skip set that `cargo test --release` recorded next to a harness.
RELEASE_SKIPS = "release-skips.txt"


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
        Target("x86_64-apple-darwin", ("macosx_10_12_x86_64",), 0x01000007, "10.12"),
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
    core = tomllib.loads((ROOT / "core/crates/core/Cargo.toml").read_text("utf-8"))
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
        if data[4] != 2:
            raise ValueError(f"{path} is not a 64-bit ELF file.")
        machine = struct.unpack_from("<H", data, 18)[0]
        if elf_interpreter(data):
            raise ValueError(f"{path} is dynamically linked; the wheel tags need a static core.")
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
    check_core(triple, core)
    out.mkdir(parents=True, exist_ok=True)
    for source, name in (
        (core, CORE),
        (release / spec.executable("fake-cli"), "fake-cli"),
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
        requirements = ROOT / "scripts/build-requirements.txt"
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


def launch() -> Path:
    """Start the installed wheel's core and check its hello message."""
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
    return core


# ---- Smoke test ------------------------------------------------------------


def smoke(harness: Path) -> None:
    """Check an installed platform wheel on this host without Rust.

    Tests that need the debug core are deselected and listed by name. The
    harness directory must hold `RELEASE_SKIPS` from `cargo test --release`;
    the Python conformance runner must leave unpassed exactly those cases,
    and the bundled core's conformance run must skip exactly them too. A
    deployment core override would test another core than the wheel's, so
    it is refused.
    """
    if CORE_PATH_VARIABLE in os.environ:
        raise ValueError(f"unset {CORE_PATH_VARIABLE}: the smoke tests the wheel's own core")
    record = harness / RELEASE_SKIPS
    if not record.is_file():
        raise ValueError(f"{record} is missing: the release skip set cannot be compared")
    core = launch()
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
        commands = (
            [sys.executable, "-m", "unittest", "discover", "-s", "sdks/python/tests"],
            [sys.executable, "-m", "unittest", "discover", "-s", "tests"],
            [sys.executable, "scripts/check_examples.py"],
        )
        for command in commands:
            print("+", " ".join(command[1:]), flush=True)
            subprocess.run(command, cwd=ROOT, env=env, check=True)
        names = deselected.read_text("utf-8").split() if deselected.exists() else []
        print(f"Deselected (needs_debug_core): {', '.join(sorted(set(names))) or 'none'}")
        check_python_skips(unpassed, record)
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


def check_python_skips(unpassed: Path, record: Path) -> None:
    """The Python conformance runner passed every wire case but those the Rust harness recorded.

    Both name cases by their path below protocol/conformance/cases. The
    runner writes `unpassed` from its actual outcomes, so a case it skipped
    or failed for any other reason, or never ran, shows as a difference.
    """
    if not unpassed.is_file():
        raise ValueError("the Python conformance runner reported no outcomes")
    python = set(unpassed.read_text("utf-8").split())
    rust = set(record.read_text("utf-8").split())
    if python != rust:
        raise ValueError(
            f"the Python release skip set differs from {record}: "
            f"only Python {sorted(python - rust)}, only Rust {sorted(rust - python)}"
        )
    print(f"Python and Rust release skip sets match ({len(python)}).")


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
    smoke_parser = commands.add_parser("smoke", help="test an installed wheel")
    smoke_parser.add_argument("--harness", type=Path, required=True)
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
        else:
            smoke(args.harness)
    except (OSError, KeyError, ValueError, struct.error) as error:
        print(f"Packaging failed. {error}", file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as error:
        print(f"Packaging failed. {error.cmd[0]} exited with {error.returncode}.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
