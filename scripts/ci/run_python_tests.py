"""Run the Python test modules side by side, one process per module.

Each module runs as `python -m unittest discover -p <module> -v`. The run fails
on a failed, crashed or hung module, and when a module ran another number of
tests than discovery finds in it, so no test is lost silently. Build the
fixtures first (`python tests/sdks/python/_binaries.py fixtures`), or the
modules build them at the same time and replace each other's binaries.
"""

import json
import os
import re
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

# The help format is shared with the release scripts.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "release"))
import package  # noqa: E402

SUMMARY = __doc__
ROOT = Path(__file__).resolve().parents[2]
SUITES = ("tests/sdks/python", "tests/scripts", "tests/live")
# Modules that must not share the machine with others, and why.
ALONE = {
    "tests/scripts/test_binaries.py": "builds and replaces the fixture binaries the other modules start",
    "tests/sdks/python/test_core_check.py": "test_a_second_answer_is_a_bad_frame failed beside other modules",
    "tests/sdks/python/test_host_auth.py": "its short deadlines (candidates, GUI watchdog) ran out beside other modules",
}
# A hung module must fail here, with its output, before the job's time limit ends the run.
MODULE_TIMEOUT = 20 * 60
# More processes than this made timing-sensitive tests time out, soonest on
# Windows and then on macOS. Other platforms take LINUX_JOBS.
PLATFORM_JOBS = {"win32": 2, "darwin": 3}
LINUX_JOBS = 4
# Prints no result itself: imported test modules may write to stdout.
DISCOVERY = """
import json, sys, unittest
from pathlib import Path
suite, target = sys.argv[1:]
count = lambda **options: unittest.TestLoader().discover(suite, **options).countTestCases()
modules = {path.name: count(pattern=path.name) for path in sorted(Path(suite).glob("test*.py"))}
Path(target).write_text(json.dumps({"total": count(), "modules": modules}), "utf-8")
"""


@dataclass
class Result:
    """One module's run; `problem` is empty when it passed."""

    module: str
    ran: int
    skipped: int
    seconds: float
    problem: str
    output: str


def discover(root: Path, suite: str) -> dict[str, int]:
    """The number of tests in each module of `suite`, keyed by the module's path."""
    with tempfile.TemporaryDirectory() as temporary:
        target = Path(temporary) / "counts.json"
        subprocess.run(
            [sys.executable, "-c", DISCOVERY, suite, str(target)],
            cwd=root, stdin=subprocess.DEVNULL, timeout=MODULE_TIMEOUT, check=True,
        )  # fmt: skip
        found = json.loads(target.read_text("utf-8"))
    if found["total"] != sum(found["modules"].values()):
        raise RuntimeError(
            f"{suite}: discovery finds {found['total']} tests, its modules hold {sum(found['modules'].values())}."
        )
    return {f"{suite}/{name}": count for name, count in found["modules"].items()}


def run_module(root: Path, module: str, expected: int, timeout: float) -> Result:
    """Run one module in its own process and judge its exit code, output and count."""
    path = Path(module)
    command = [sys.executable, "-m", "unittest", "discover", "-s", path.parent.as_posix(), "-p", path.name, "-v"]
    started = time.monotonic()
    # A file, not a pipe: a process a test leaves behind cannot keep the run waiting.
    with tempfile.TemporaryFile() as log:
        try:
            code = subprocess.run(
                command, cwd=root, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                timeout=timeout, check=False,
            ).returncode  # fmt: skip
        except subprocess.TimeoutExpired:
            code = None
        seconds = time.monotonic() - started
        log.seek(0)
        output = log.read().decode("utf-8", "replace")
    ran = re.findall(r"^Ran (\d+) tests? in ", output, re.MULTILINE)
    verdict = re.findall(r"^(?:OK|FAILED|NO TESTS RAN)\b.*?\bskipped=(\d+)", output, re.MULTILINE)
    count = int(ran[-1]) if ran else 0
    if code is None:
        problem = f"no end within {timeout:.0f} seconds"
    elif code != 0:
        problem = f"exit code {code}"
    elif not ran:
        problem = "ended without a test report"
    elif count != expected:
        problem = f"ran {count} of {expected} tests"
    else:
        problem = ""
    return Result(module, count, int(verdict[-1]) if verdict else 0, seconds, problem, output)


def run(root: Path, suites: tuple[str, ...], jobs: int, alone=ALONE, timeout: float = MODULE_TIMEOUT) -> int:
    """Run every module of `suites` below `root`; return the exit code."""
    started = time.monotonic()
    expected = {}
    for suite in suites:
        expected.update(discover(root, suite))
    if not expected:
        print("No test module found.")
        return 1

    def finish(module: str) -> Result:
        result = run_module(root, module, expected[module], timeout)
        status = f"FAILED ({result.problem})" if result.problem else "ok"
        print(f"{status} {module}: {result.ran} tests, {result.skipped} skipped, {result.seconds:.0f}s", flush=True)
        return result

    results = [finish(module) for module in expected if module in alone]
    # The longest first, so no long module starts last; the file size is the estimate.
    pooled = sorted(set(expected) - set(alone), key=lambda module: (-(root / module).stat().st_size, module))
    with ThreadPoolExecutor(jobs) as pool:
        results += pool.map(finish, pooled)

    failed = [result for result in results if result.problem]
    for result in failed:
        print(f"\n{'=' * 70}\n{result.module}: {result.problem}\n{'=' * 70}\n{result.output}")
    slowest = sorted(results, key=lambda result: -result.seconds)[:5]
    names = ", ".join(f"{result.module} {result.seconds:.0f}s" for result in slowest)
    print(
        f"\n{'FAILED' if failed else 'OK'}: {len(results)} modules, {len(failed)} failed, "
        f"ran {sum(result.ran for result in results)} of {sum(expected.values())} tests, "
        f"{sum(result.skipped for result in results)} skipped, {time.monotonic() - started:.0f}s; slowest: {names}"
    )
    if failed:
        print(f"Failed modules: {', '.join(result.module for result in failed)}")
    return 1 if failed else 0


def default_jobs() -> int:
    """One module per CPU, up to what the platform's timing tests bear."""
    return min(os.cpu_count() or 1, PLATFORM_JOBS.get(sys.platform, LINUX_JOBS))


class ArgumentParser(package.ArgumentParser):
    """The shared help format with this script's summary."""

    summary = SUMMARY


def main() -> int:
    """Run the three suites of this repository."""
    parser = ArgumentParser()
    parser.add_argument(
        "--jobs", type=int, default=default_jobs(),
        help="modules that run at the same time (default on this machine: %(default)s)",
    )
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be at least 1")
    # A module's output can hold characters the console's encoding lacks.
    sys.stdout.reconfigure(errors="backslashreplace")
    return run(ROOT, SUITES, args.jobs)


if __name__ == "__main__":
    sys.exit(main())
