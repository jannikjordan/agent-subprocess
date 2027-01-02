"""Check the installed SDK with and without a bundled core."""

import asyncio
import importlib.metadata
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import venv
from pathlib import Path

from asset_catalog import PYTHON, ROOT

# The deployment override of the core (see agent_subprocess._transport.locate).
CORE_PATH_VARIABLE = "AGENT_SUBPROCESS_CORE_PATH"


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
            [str(python), "-I", str(Path(__file__).resolve().with_name("package.py")), "coreless"],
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
