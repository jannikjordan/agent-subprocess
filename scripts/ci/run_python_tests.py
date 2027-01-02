"""Run the Python test modules side by side, one process per module.

Each module runs as `python -m unittest discover -p <module> -v` does, and
records the tests it finished. The run fails on a failed, crashed or hung
module, a module that cannot be loaded or holds no test, a suite without
modules and a module that finished other tests than discovery finds in it.
Build the fixtures first and export their variables (docs/maintain/testing.md),
or the modules build them at the same time and replace each other's binaries.
"""

import json
import os
import subprocess
import sys
import tempfile
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

# The help format is shared with the release scripts.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "release"))
import package  # noqa: E402
import process_tree  # noqa: E402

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
MODULE_TIMEOUT = 8 * 60
# More processes than this made timing-sensitive tests time out, soonest on
# Windows and then on macOS. Other platforms take LINUX_JOBS.
PLATFORM_JOBS = {"win32": 2, "darwin": 3}
LINUX_JOBS = 4
# The worker's exit code for a complete record of a successful run. Not 0, which a
# module that ends the process early would give too.
PASSED = 97
# Both programs write their answer to a file of their own: imported test modules
# and tests may write anything to stdout.
DISCOVERY = """
import json, sys, unittest
from pathlib import Path

def ids(test):
    return [name for child in test for name in ids(child)] if isinstance(test, unittest.TestSuite) else [test.id()]

def found(**options):
    loader = unittest.TestLoader()
    return {"ids": ids(loader.discover(suite, **options)), "errors": loader.errors}

suite, target = sys.argv[1:]
modules = {path.name: found(pattern=path.name) for path in sorted(Path(suite).glob("test*.py"))}
Path(target).write_text(json.dumps({"all": found()["ids"], "modules": modules}), "utf-8")
"""
# `python -m unittest discover`, which also records what its TestResult saw.
WORKER = """
import json, sys, unittest
from pathlib import Path
suite, pattern, target, passed = sys.argv[1:]
done = []

class Result(unittest.TextTestResult):
    def stopTest(self, test):
        super().stopTest(test)
        done.append(test.id())

class Runner(unittest.TextTestRunner):
    resultclass = Result

sys.argv = ["python -m unittest", "discover", "-s", suite, "-p", pattern, "-v"]
result = unittest.main(module=None, testRunner=Runner, exit=False).result
record = {"ids": sorted(done), "skipped": len(result.skipped), "success": result.wasSuccessful()}
Path(target).write_text(json.dumps(record), "utf-8")
sys.exit(int(passed) if result.wasSuccessful() else 1)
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


def discover(root: Path, suite: str) -> dict[str, dict]:
    """The test IDs and load errors of each module of `suite`, keyed by the module's path."""
    with tempfile.TemporaryDirectory() as temporary:
        target = Path(temporary) / "found.json"
        subprocess.run(
            [sys.executable, "-c", DISCOVERY, suite, str(target)],
            cwd=root, stdin=subprocess.DEVNULL, timeout=MODULE_TIMEOUT, check=True,
        )  # fmt: skip
        found = json.loads(target.read_text("utf-8"))
    held = [name for module in found["modules"].values() for name in module["ids"]]
    if Counter(found["all"]) != Counter(held):
        raise RuntimeError(f"{suite}: discovery finds {len(found['all'])} tests, its modules hold {len(held)}.")
    return {f"{suite}/{name}": module for name, module in found["modules"].items()}


def run_tree(command: list[str], root: Path, log, timeout: float) -> int | None:
    """Run `command` and end what it leaves behind; None when it passed `timeout`."""
    if os.name == "nt":
        options = {"creationflags": process_tree.CREATE_SUSPENDED}
    else:
        options = {"start_new_session": True}
    process = subprocess.Popen(
        command, cwd=root, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, **options
    )
    kill = process_tree.windows_job(process) if os.name == "nt" else lambda: process_tree.group_kill(process)
    try:
        ended = process_tree.await_exit(process, timeout)
    finally:
        try:
            kill()
        finally:
            process_tree.reap(process)
    return process.returncode if ended else None


def judge(code: int | None, record: dict | None, expected: dict, timeout: float) -> str:
    """Why a module's run failed, or an empty string."""
    if code is None:
        return f"no end within {timeout:.0f} seconds"
    if expected["errors"]:
        return "discovery cannot load it:\n" + "".join(expected["errors"])
    if code != PASSED:
        return f"exit code {code}"
    if record is None:
        return "ended without a readable test record"
    if not record["success"]:
        return "its tests did not succeed"
    if not expected["ids"]:
        return "holds no test"
    missing = Counter(expected["ids"]) - Counter(record["ids"])
    extra = Counter(record["ids"]) - Counter(expected["ids"])
    if missing or extra:
        return f"did not finish {sorted(missing.elements())}, finished beyond discovery {sorted(extra.elements())}"
    return ""


def run_module(root: Path, module: str, expected: dict, timeout: float) -> Result:
    """Run one module in its own process and judge its exit code and record."""
    path = Path(module)
    started = time.monotonic()
    # A file, not a pipe: a process that escaped the kill cannot keep the run waiting.
    with tempfile.TemporaryDirectory() as temporary, tempfile.TemporaryFile() as log:
        target = Path(temporary) / "record.json"
        command = [sys.executable, "-c", WORKER, path.parent.as_posix(), path.name, str(target), str(PASSED)]
        code, broken = None, ""
        try:
            code = run_tree(command, root, log, timeout)
        except (OSError, subprocess.SubprocessError) as error:
            # A group or job that cannot be ended fails this module, not the whole run.
            broken = f"could not run or clean up: {error}"
        seconds = time.monotonic() - started
        try:
            record = json.loads(target.read_text("utf-8"))
        except (OSError, ValueError):
            record = None
        log.seek(0)
        output = log.read().decode("utf-8", "replace")
    problem = broken or judge(code, record, expected, timeout)
    ran, skipped = (len(record["ids"]), record["skipped"]) if record else (0, 0)
    return Result(module, ran, skipped, seconds, problem, output)


def report(result: Result) -> None:
    """Print one line for a module, and a failed module's whole output at once."""
    status = "FAILED" if result.problem else "ok"
    text = f"{status} {result.module}: {result.ran} tests, {result.skipped} skipped, {result.seconds:.0f}s\n"
    if result.problem:
        rule = "=" * 70
        text += f"{rule}\n{result.module}: {result.problem}\n{rule}\n{result.output}\n"
    # One write, so two modules that end together do not mix their lines.
    sys.stdout.write(text)
    sys.stdout.flush()


def run(root: Path, suites: tuple[str, ...], jobs: int, alone=ALONE, timeout: float = MODULE_TIMEOUT) -> int:
    """Run every module of `suites` below `root`; return the exit code."""
    started = time.monotonic()
    expected = {}
    for suite in suites:
        modules = discover(root, suite)
        if not modules:
            print(f"No test module found in {suite}.")
            return 1
        expected.update(modules)

    def finish(module: str) -> Result:
        result = run_module(root, module, expected[module], timeout)
        report(result)
        return result

    # In the order `alone` declares them.
    results = [finish(module) for module in alone if module in expected]
    # The longest first, so no long module starts last; the file size is the estimate.
    pooled = sorted(set(expected) - set(alone), key=lambda module: (-(root / module).stat().st_size, module))
    with ThreadPoolExecutor(jobs) as pool:
        results += pool.map(finish, pooled)

    failed = [result for result in results if result.problem]
    slowest = sorted(results, key=lambda result: -result.seconds)[:5]
    names = ", ".join(f"{result.module} {result.seconds:.0f}s" for result in slowest)
    print(
        f"\n{'FAILED' if failed else 'OK'}: {len(results)} modules, {len(failed)} failed, "
        f"ran {sum(result.ran for result in results)} of {sum(len(module['ids']) for module in expected.values())} tests, "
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
