import base64
import errno
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
import warnings
import zipfile
from collections import Counter
from contextlib import chdir, nullcontext, redirect_stderr, redirect_stdout
from importlib import metadata
from pathlib import Path
from unittest.mock import MagicMock, call, patch

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "release" / "package.py"
SPEC = importlib.util.spec_from_file_location("package_script", SCRIPT)
package = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(package)
# Import helpers from their defining modules after loading the entry point.
import argument_gate  # noqa: E402
import asset_catalog  # noqa: E402
import binary_checks  # noqa: E402
import install_checks  # noqa: E402
import package_smoke  # noqa: E402
import process_tree  # noqa: E402
import wheel_build  # noqa: E402
# The SDK test helpers locate (or build) the debug core and the fake CLI.
sys.path.insert(0, str(SCRIPT.parents[2] / "tests" / "sdks" / "python"))
import _binaries  # noqa: E402
from _scenarios import workspace_directory  # noqa: E402

INFO = "agent_subprocess-0.3.0.dist-info"
DECLARED_FEATURES = package_smoke.supported_features("python")
# What `launch` returns for a wheel whose core advertises Python's features.
LAUNCHED = (Path("core"), {"features": sorted(DECLARED_FEATURES)})
NEWER_FEATURES = DECLARED_FEATURES | {"test_extra_feature"}


def pe(machine: int, extra: bytes = b"") -> bytes:
    """A minimal PE header for `machine`."""
    data = bytearray(0x80)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, 0x40)
    data[0x40:0x44] = b"PE\0\0"
    struct.pack_into("<H", data, 0x44, machine)
    return bytes(data) + extra


def elf(machine: int, interpreter: bool) -> bytes:
    """A minimal 64-bit ELF header with one program header."""
    data = bytearray(64 + 56)
    data[:5] = b"\x7fELF\x02"
    struct.pack_into("<H", data, 18, machine)
    struct.pack_into("<Q", data, 32, 64)
    struct.pack_into("<HH", data, 54, 56, 1)
    struct.pack_into("<I", data, 64, 3 if interpreter else 1)
    return bytes(data)


def macho(cpu: int, minimum: tuple[int, int]) -> bytes:
    """A minimal 64-bit Mach-O header with LC_BUILD_VERSION."""
    data = bytearray(32 + 24)
    data[:4] = b"\xcf\xfa\xed\xfe"
    struct.pack_into("<II", data, 4, cpu, 0)
    struct.pack_into("<I", data, 16, 1)
    struct.pack_into("<IIII", data, 32, 0x32, 24, 1, minimum[0] << 16 | minimum[1] << 8)
    return bytes(data)


def pinned_backend() -> bool:
    """Whether the installed setuptools is the one the release build pins."""
    pins = (SCRIPT.parent / "build-requirements.txt").read_text("utf-8")
    pinned = re.search(r"^setuptools==(\S+)", pins, re.MULTILINE)
    try:
        return pinned is not None and metadata.version("setuptools") == pinned.group(1)
    except metadata.PackageNotFoundError:
        return False


class PackageTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        # CI exports the debug core as an override, which the smoke refuses.
        environment = patch.dict(os.environ)
        environment.start()
        self.addCleanup(environment.stop)
        self.core_override = os.environ.pop(install_checks.CORE_PATH_VARIABLE, None)

    def write(self, name: str, data: bytes) -> Path:
        path = self.root / name
        path.write_bytes(data)
        return path

    def test_check_core_accepts_matching_binaries(self):
        cases = {
            "x86_64-pc-windows-msvc": pe(0x8664),
            "aarch64-pc-windows-msvc": pe(0xAA64),
            "aarch64-unknown-linux-musl": elf(183, interpreter=False),
            "aarch64-apple-darwin": macho(0x0100000C, (11, 0)),
        }
        for triple, data in cases.items():
            with self.subTest(triple=triple):
                binary_checks.check_core(triple, self.write("core", data))

    def test_check_core_rejects_wrong_or_unsafe_binaries(self):
        cases = (
            ("aarch64-pc-windows-msvc", pe(0x8664), "machine"),
            ("x86_64-pc-windows-msvc", pe(0x8664, b"AGENT_SUBPROCESS_CORE_TEST_X"), "test hook"),
            ("x86_64-pc-windows-msvc", pe(0x8664, b"--test-discover"), "test hook"),
            ("x86_64-pc-windows-msvc", pe(0x8664, b"x_test_interactive"), "test hook"),
            ("x86_64-unknown-linux-musl", elf(62, interpreter=True), "dynamically"),
            ("aarch64-apple-darwin", macho(0x0100000C, (12, 0)), "macOS 12.0"),
            ("x86_64-pc-windows-msvc", macho(0x0100000C, (11, 0)), "Mach-O"),
            ("riscv64gc-unknown-linux-gnu", elf(243, interpreter=False), "Unsupported"),
        )
        for triple, data, message in cases:
            with self.subTest(triple=triple, message=message):
                with self.assertRaisesRegex(ValueError, message):
                    binary_checks.check_core(triple, self.write("core", data))

    def test_platform_wheel_carries_an_executable_core_and_valid_record(self):
        pure = self.root / "agent_subprocess-0.3.0-py3-none-any.whl"
        with zipfile.ZipFile(pure, "w") as wheel:
            wheel.writestr("agent_subprocess/__init__.py", "")
            wheel.writestr(f"{INFO}/WHEEL", "Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n\n")
            wheel.writestr(f"{INFO}/RECORD", "")
        core = self.write("agent-subprocess-core", b"core")
        out = self.root / "out"
        out.mkdir()
        spec = asset_catalog.TARGETS["x86_64-unknown-linux-musl"]
        built = wheel_build.platform_wheel(pure, spec, core, out)
        self.assertEqual(
            built.name,
            "agent_subprocess-0.3.0-py3-none-manylinux_2_17_x86_64."
            "manylinux2014_x86_64.musllinux_1_1_x86_64.whl",
        )
        with zipfile.ZipFile(built) as wheel:
            member = wheel.getinfo("agent_subprocess/_core/agent-subprocess-core")
            self.assertEqual(stat.S_IMODE(member.external_attr >> 16), 0o755)
            metadata = wheel.read(f"{INFO}/WHEEL").decode()
            self.assertIn("Root-Is-Purelib: false\n", metadata)
            self.assertEqual(metadata.count("Tag: py3-none-"), 3)
            self.assertNotIn("py3-none-any", metadata)
            records = wheel.read(f"{INFO}/RECORD").decode().splitlines()
            self.assertEqual(len(records), len(wheel.namelist()))
            for line in records:
                path, digest, size = line.split(",")
                if path == f"{INFO}/RECORD":
                    continue
                data = wheel.read(path)
                expected = base64.urlsafe_b64encode(hashlib.sha256(data).digest())
                self.assertEqual(digest, "sha256=" + expected.rstrip(b"=").decode())
                self.assertEqual(int(size), len(data))

    def test_relative_output_paths_survive_the_build_directory(self):
        with patch.object(subprocess, "check_output", return_value="x.tar.gz\n") as run:
            built = wheel_build.setuptools_build("build_sdist", Path("dist"))
        out = Path("dist").resolve()
        self.assertEqual(run.call_args.args[0][-1], str(out))
        self.assertEqual(built, out / "x.tar.gz")

    def test_check_sdist_rejects_repository_tests(self):
        sdist = self.root / "agent_subprocess-0.3.0.tar.gz"
        with tarfile.open(sdist, "w:gz") as archive:
            info = tarfile.TarInfo("agent_subprocess-0.3.0/tests/test_x.py")
            archive.addfile(info, io.BytesIO(b""))
        with self.assertRaisesRegex(ValueError, "tests/test_x.py"):
            install_checks.check_sdist(sdist)

    def test_release_set_is_five_cores_five_wheels_and_the_sdist(self):
        names = asset_catalog.asset_names("1.2.3")
        self.assertEqual(len(names), 11)
        self.assertEqual(sum(name.endswith(".whl") for name in names), 5)
        self.assertEqual(sum(name.startswith(asset_catalog.CORE) for name in names), 5)

    def test_test_binaries_are_never_release_assets(self):
        for name in asset_catalog.asset_names("1.2.3"):
            self.assertNotIn("fake-core", name)
            self.assertNotIn("fake-cli", name)

    @unittest.skipUnless(pinned_backend(), "needs the backend in scripts/release/build-requirements.txt")
    def test_staged_test_binaries_never_reach_the_release_assets(self):
        # Each staged directory holds the core next to fake-cli, fake-core and
        # the harness, as `stage` leaves it; the wheels and the sdist are
        # built from it by the real packaging path.
        headers = {
            "aarch64-apple-darwin": macho(0x0100000C, (11, 0)),
            "x86_64-unknown-linux-musl": elf(62, interpreter=False),
            "aarch64-unknown-linux-musl": elf(183, interpreter=False),
            "x86_64-pc-windows-msvc": pe(0x8664),
            "aarch64-pc-windows-msvc": pe(0xAA64),
        }
        marker = b"staged-test-binary-7f3c"
        cores, python, out = self.root / "cores", self.root / "python", self.root / "assets"
        for triple, header in headers.items():
            spec = asset_catalog.TARGETS[triple]
            release = self.root / "release" / triple
            release.mkdir(parents=True)
            (release / spec.executable(asset_catalog.CORE)).write_bytes(header)
            for name in ("fake-cli", "fake-core"):
                (release / spec.executable(name)).write_bytes(header + marker)
            harness = self.write(f"conformance-{triple}", marker)
            messages = self.write(f"messages-{triple}.json", json.dumps({
                "reason": "compiler-artifact", "target": {"name": "conformance"},
                "profile": {"test": True}, "executable": str(harness),
            }).encode())  # fmt: skip
            with redirect_stdout(io.StringIO()), patch.object(binary_checks, "check_argument_gate") as gate:
                binary_checks.stage(triple, release, messages, cores / f"core-{triple}")
            gate.assert_called_once_with(release / spec.executable(asset_catalog.CORE), release / spec.executable("fake-cli"))
            self.assertTrue((cores / f"core-{triple}" / spec.executable("fake-core")).is_file())
        # Built from a copy, so the checkout gets no build state and none is reused.
        source = self.root / "source"
        shutil.copytree(asset_catalog.PYTHON, source, ignore=shutil.ignore_patterns("build", "*.egg-info"))
        before = sorted(asset_catalog.PYTHON.rglob("*"))
        check_output, hooks = subprocess.check_output, []

        def build(command, **kwargs):
            hooks.append((command[2].split("print(b.")[1].split("(")[0], Path(kwargs["cwd"])))
            return check_output(command, **kwargs)

        with (
            patch.object(wheel_build, "PYTHON", source),
            patch.object(subprocess, "check_output", build),
            redirect_stdout(io.StringIO()),
        ):
            wheel_build.wheels(cores, python)
            wheel_build.assets(cores, python, out)
        self.assertEqual(hooks, [("build_sdist", source), ("build_wheel", source)], "a hook ran outside the copy")
        self.assertEqual(sorted(asset_catalog.PYTHON.rglob("*")), before, "the build wrote into the checkout")
        version = asset_catalog.project_version()
        shipped = {path.name for path in out.iterdir()}
        self.assertEqual(shipped, asset_catalog.asset_names(version) | {"SHA256SUMS"})
        for path in out.iterdir():
            entries = self.entries(path)
            for name, data in entries:
                self.assertNotIn("fake-c", name, path.name)
                self.assertNotIn("conformance", Path(name).name, path.name)
                self.assertNotIn(marker, data, f"{path.name}: {name}")
            if path.suffix == ".whl":
                cores_shipped = [name for name, _ in entries if "/_core/" in name]
                self.assertEqual(len(cores_shipped), 1, path.name)

    def test_an_archive_with_a_shadowed_member_is_rejected(self):
        wheel = self.root / "shadowed.whl"
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")  # zipfile warns about the duplicate name
            with zipfile.ZipFile(wheel, "w") as archive:
                archive.writestr("agent_subprocess/_core/core", b"fake")
                archive.writestr("agent_subprocess/_core/core", b"core")
        with self.assertRaisesRegex(AssertionError, "duplicate"):
            self.entries(wheel)

    def entries(self, path: Path) -> list[tuple[str, bytes]]:
        """Every entry of a wheel or sdist with its content, read entry by entry.

        A name may occur once: an archive reader that looks names up would
        see only one of two entries with the same name.
        """
        entries = []
        if path.suffix == ".whl":
            with zipfile.ZipFile(path) as archive:
                entries = [(info.filename, archive.open(info).read()) for info in archive.infolist()]
        elif path.name.endswith(".tar.gz"):
            with tarfile.open(path) as archive:
                for member in archive.getmembers():
                    if member.isfile():
                        data = archive.extractfile(member).read()
                    elif member.isdir():
                        data = b""
                    else:
                        self.fail(f"{path.name}: {member.name} is neither a file nor a directory")
                    entries.append((member.name, data))
        else:
            entries = [(path.name, path.read_bytes())]
        duplicates = [name for name, count in Counter(name for name, _ in entries).items() if count > 1]
        self.assertEqual(duplicates, [], f"{path.name} has duplicate entries")
        return entries

    def harness(self, record: bool) -> Path:
        harness = self.root / "harness"
        harness.mkdir()
        suffix = ".exe" if sys.platform == "win32" else ""
        for name in ("fake-cli", "fake-core", "conformance"):
            (harness / f"{name}{suffix}").write_bytes(b"")
        if record:
            (harness / package_smoke.RELEASE_SKIPS).write_text("a\n", "utf-8")
        return harness

    def test_smoke_refuses_a_harness_without_the_release_skip_record(self):
        harness = self.harness(record=False)
        with patch.object(package_smoke, "launch") as launch, patch.object(subprocess, "run") as run:
            with self.assertRaisesRegex(ValueError, package_smoke.RELEASE_SKIPS):
                package_smoke.smoke(harness)
        launch.assert_not_called()
        run.assert_not_called()

    def smoke_reporting(self, harness, *paths, report=True):
        """Run the smoke with test runs whose conformance runner did not pass `paths`."""

        def run(command, env, **options):
            self.assertNotIn(install_checks.CORE_PATH_VARIABLE, env)
            if "unittest" in command and report:
                Path(env["AGENT_SUBPROCESS_UNPASSED_CASES"]).write_text(
                    "".join(f"{path}\tunpassed\n" for path in paths), "utf-8"
                )

        with (
            patch.object(package_smoke, "launch", return_value=LAUNCHED),
            patch.object(subprocess, "run", side_effect=run) as runs,
            redirect_stdout(io.StringIO()),
        ):
            package_smoke.smoke(harness)
        return runs

    def unpassed(self, **reasons: str) -> Path:
        return self.write("unpassed", "".join(f"{path}\t{reason}\n" for path, reason in reasons.items()).encode())

    def test_check_unpassed_names_both_sides_of_a_difference(self):
        record = self.write("record", b"a\nb\n")
        package_smoke.check_unpassed("python", self.unpassed(a="unpassed", b="unpassed"), record)
        for reasons, message in (
            ({"a": "unpassed"}, r"only python \[\], only Rust \['b'\]"),
            ({"a": "unpassed", "b": "unpassed", "c": "unpassed"}, r"only python \['c'\], only Rust \[\]"),
            ({"a": "unpassed", "b": "skipped"}, "unexpected line"),
        ):
            with self.subTest(reasons=reasons), self.assertRaisesRegex(ValueError, message):
                package_smoke.check_unpassed("python", self.unpassed(**reasons), record)
        with self.assertRaisesRegex(ValueError, "no outcomes"):
            package_smoke.check_unpassed("python", self.root / "missing", record)

    def test_a_release_comparison_admits_no_feature_skip(self):
        record = self.write("record", b"a\n")
        manifest = self.unpassed(a="unpassed", f="feature_skipped")
        with self.assertRaisesRegex(ValueError, r"admits no feature skip.*\['f'\]"):
            package_smoke.check_unpassed("python", manifest, record)
        with patch.object(package_smoke, "feature_skips", return_value={"f"}), redirect_stdout(io.StringIO()):
            package_smoke.check_unpassed("python", manifest, record, pre_feature=True)
        mismatches = (({"f", "g"}, r"only python \[\], only derived \['g'\]"), (set(), r"only python \['f'\]"))
        for derived, message in mismatches:
            with self.subTest(derived=derived), patch.object(package_smoke, "feature_skips", return_value=derived):
                with self.assertRaisesRegex(ValueError, message):
                    package_smoke.check_unpassed("python", manifest, record, pre_feature=True)

    def test_feature_skips_are_derived_from_the_case_files(self):
        root, cases = self.root / "repository", self.root / "repository" / "cases"
        (root / "src" / "sdks" / "python").mkdir(parents=True)
        (root / "src" / "sdks" / "python" / "supported-features.json").write_text('["session"]', "utf-8")
        other_host = "windows_only" if os.name == "posix" else "posix_only"
        HOOK = "AGENT_SUBPROCESS_CORE_TEST_X"
        files = {
            "skipped": {"operation": "run", "requires": ["reports", "session"]},
            "supported": {"operation": "run", "requires": ["session"]},
            "plain": {"operation": "run"},
            "other_host": {"operation": "run", "requires": ["reports"], "tags": [other_host]},
            "discovery/release": {"operation": "run", "requires": ["reports"], "setup": {"path_executables": {}}},
            "hooked": {"operation": "run", "requires": ["reports"], "setup": {"host_env": {HOOK: "1"}}},
            "discover": {"operation": "discover", "requires": ["reports"]},
            "frames": {"operation": "frames", "requires": ["x_test_interactive"]},
            "seam": {"operation": "session", "requires": ["session", "x_test_interactive"]},
            "schema": {
                "operation": "run", "requires": ["output_schema"], "request": {"output_schema_json": "{}"},
            },
            "raw_schema": {
                "operation": "run", "requires": ["output_schema"],
                "request": {"output_schema_members": r'{"output_schema":{},"output_\u0073chema":{}}'},
            },
        }
        for name, case in files.items():
            (cases / name).parent.mkdir(parents=True, exist_ok=True)
            (cases / f"{name}.json").write_text(json.dumps(case), "utf-8")
        with patch.object(package_smoke, "ROOT", root), patch.object(package_smoke, "WIRE_CASES", cases):
            self.assertEqual(package_smoke.rust_only_cases(), {"discover", "frames", "raw_schema"})
            self.assertEqual(package_smoke.feature_skips("python"), {"skipped", "schema"})
            # A hook or seam case that also requires an unsupported feature stays a release skip.
            # The Rust record also lists a raw seam case, which no SDK runner takes.
            record = self.write("record", b"discovery/release\nframes\nhooked\nraw_schema\nseam\n")
            reasons = {"discovery/release": "unpassed", "hooked": "unpassed", "seam": "unpassed"}
            pre_feature = self.unpassed(**reasons, skipped="feature_skipped", schema="feature_skipped")
            with redirect_stdout(io.StringIO()):
                package_smoke.check_unpassed("python", pre_feature, record, pre_feature=True)
                # A strict release comparison accepts the seam cases as release skips.
                package_smoke.check_unpassed("python", self.unpassed(**reasons), record)
            # It still rejects a production feature the SDK skips.
            with self.assertRaisesRegex(ValueError, "admits no feature skip"):
                package_smoke.check_unpassed("python", self.unpassed(**reasons, skipped="feature_skipped"), record)

    def test_windows_release_feature_skips_include_invalid_resumes(self):
        with patch.dict(package_smoke.HOST_TAGS, windows_only=True), patch.object(package_smoke, "supported_features", return_value=set()):
            skipped = package_smoke.feature_skips("python")
        self.assertIn("errors/resume_id_not_canonical", skipped)
        self.assertIn("errors/codex_resume_missing_cd", skipped)
        self.assertNotIn("argv/codex_resume_prompt_only", skipped)

    def test_python_declares_wire_features_only(self):
        features = json.loads(package_smoke.CORE_FEATURES.read_text("utf-8"))
        production = set(features["release"] + features["optional"]) - set(features["debug_only"])
        self.assertLessEqual(DECLARED_FEATURES, production)

    def test_feature_skip_accounting_respects_case_evidence_conditions(self):
        with patch.object(package_smoke, "supported_features", return_value=set()):
            self.assertTrue(package_smoke.feature_skips("python"))
            with patch.object(package_smoke, "evidence_allows", return_value=False):
                self.assertEqual(package_smoke.feature_skips("python"), set())

    def test_packaged_inventory_covers_codex_interactive(self):
        name = "inventory/signed_in_without_usage"
        case = json.loads((package_smoke.WIRE_CASES / f"{name}.json").read_text("utf-8"))
        self.assertIn("interactive", case["requires"])
        self.assertIn("interactive", case["expect"]["providers"][0]["features"])
        self.assertNotIn(name, package_smoke.feature_skips("python"))

    def test_smoke_runs_only_the_wire_cases_through_the_wheel(self):
        runs = self.smoke_reporting(self.harness(record=True), "a")
        commands = [call.args[0] for call in runs.call_args_list]
        self.assertEqual(commands[0][-2:], ["-p", "test_conformance.py"])
        self.assertEqual(len(commands), 2, "the conformance cases, then the Rust harness")

    def test_declared_features_must_equal_the_core_features(self):
        package_smoke.check_features("python", DECLARED_FEATURES, pre_feature=False)
        for advertised in (set(), NEWER_FEATURES):
            with self.subTest(advertised=advertised), self.assertRaisesRegex(ValueError, "the core advertises"):
                package_smoke.check_features("python", advertised, pre_feature=False)
        package_smoke.check_features("python", NEWER_FEATURES, pre_feature=True)
        with self.assertRaisesRegex(ValueError, "the core advertises"):
            package_smoke.check_features("python", set(), pre_feature=True)

    def test_smoke_refuses_a_core_with_other_features(self):
        harness = self.harness(record=True)
        with (
            patch.object(package_smoke, "launch", return_value=(Path("core"), {"features": sorted(NEWER_FEATURES)})),
            patch.object(subprocess, "run") as run,
            self.assertRaisesRegex(ValueError, "the core advertises"),
        ):
            package_smoke.smoke(harness)
        run.assert_not_called()

    def run_main(self, *arguments: str) -> tuple[int, str]:
        stderr = io.StringIO()
        with patch.object(sys, "argv", ["package.py", *arguments]), redirect_stdout(io.StringIO()):
            with patch.object(sys, "stderr", stderr):
                return package.main(), stderr.getvalue()

    def test_check_unpassed_command_line(self):
        record = self.write("record", b"a\n")
        def compare(manifest: Path) -> tuple[int, str]:
            return self.run_main("check-unpassed", "--sdk", "python", "--manifest", str(manifest), "--record", str(record))

        self.assertEqual(compare(self.unpassed(a="unpassed"))[0], 0)
        for manifest, message in ((self.root / "missing", "no outcomes"), (self.unpassed(b="unpassed"), "only python")):
            with self.subTest(message=message):
                code, stderr = compare(manifest)
                self.assertEqual(code, 1)
                self.assertIn(message, stderr)

    def test_pre_feature_command_line_admits_a_derived_feature_skip(self):
        root, cases = self.root / "repository", self.root / "repository" / "cases"
        (root / "src" / "sdks" / "python").mkdir(parents=True)
        (root / "src" / "sdks" / "python" / "supported-features.json").write_text('["session"]', "utf-8")
        cases.mkdir()
        (cases / "reports.json").write_text(json.dumps({"operation": "run", "requires": ["reports"]}), "utf-8")
        hooked = {"operation": "run", "requires": ["reports"], "setup": {"path_executables": {}}}
        (cases / "hooked.json").write_text(json.dumps(hooked), "utf-8")
        record = self.write("record", b"hooked\n")
        manifest = self.unpassed(reports="feature_skipped", hooked="unpassed")
        arguments = ("check-unpassed", "--sdk", "python", "--manifest", str(manifest), "--record", str(record))
        with patch.object(package_smoke, "ROOT", root), patch.object(package_smoke, "WIRE_CASES", cases):
            self.assertEqual(self.run_main(*arguments, "--pre-feature")[0], 0)
            code, stderr = self.run_main(*arguments)
        self.assertEqual(code, 1)
        self.assertIn("admits no feature skip", stderr)

    def test_smoke_compares_the_release_skip_record(self):
        harness = self.harness(record=True)
        runs = self.smoke_reporting(harness, "a")
        env = runs.call_args.kwargs["env"]
        record = (harness / package_smoke.RELEASE_SKIPS).resolve()
        self.assertEqual(env["AGENT_SUBPROCESS_RELEASE_SKIP_EXPECT"], str(record))

    def test_smoke_passes_pre_feature_through(self):
        harness = self.harness(record=True)
        with (
            patch.object(package_smoke, "check_unpassed") as check,
            patch.object(package_smoke, "launch", return_value=LAUNCHED),
            patch.object(subprocess, "run"),
            redirect_stdout(io.StringIO()),
        ):
            package_smoke.smoke(harness, pre_feature=True)
        self.assertEqual(check.call_args.args[0], "python")
        self.assertIs(check.call_args.args[3], True)

    def test_smoke_refuses_a_python_skip_set_that_differs_from_the_record(self):
        harness = self.harness(record=True)
        for paths in ((), ("b",), ("a", "b")):
            with self.subTest(paths=paths), self.assertRaisesRegex(ValueError, "skip set differs"):
                self.smoke_reporting(harness, *paths)

    def test_smoke_refuses_a_run_without_python_outcomes(self):
        harness = self.harness(record=True)
        with self.assertRaisesRegex(ValueError, "no outcomes"):
            self.smoke_reporting(harness, report=False)

    def test_smoke_refuses_a_core_override(self):
        harness = self.harness(record=True)
        override = {install_checks.CORE_PATH_VARIABLE: str(self.root / "other-core")}
        with (
            patch.dict(os.environ, override),
            patch.object(package_smoke, "launch") as launch,
            patch.object(subprocess, "run") as run,
        ):
            with self.assertRaisesRegex(ValueError, install_checks.CORE_PATH_VARIABLE):
                package_smoke.smoke(harness)
        launch.assert_not_called()
        run.assert_not_called()

    def test_launch_fails_when_the_core_exits_nonzero_after_hello(self):
        hello = '{"type": "hello", "protocol": 1, "core_version": "1.2.3"}'
        script = f"import sys; print({hello!r}); sys.exit(17)"
        run = subprocess.run

        def fake_core(command, **options):
            return run([sys.executable, "-c", script], **options)

        with (
            patch("agent_subprocess._core_path", return_value=Path(sys.executable)),
            patch.object(importlib.metadata, "version", return_value="1.2.3"),
            patch.object(subprocess, "run", fake_core),
            self.assertRaises(subprocess.CalledProcessError) as failure,
        ):
            install_checks.launch()
        self.assertEqual(failure.exception.returncode, 17)

    def test_launch_returns_the_core_and_its_hello(self):
        hello = '{"type": "hello", "protocol": 1, "core_version": "1.2.3", "features": ["session"]}'
        run = subprocess.run

        def fake_core(command, **options):
            return run([sys.executable, "-c", f"print({hello!r})"], **options)

        with (
            patch("agent_subprocess._core_path", return_value=Path(sys.executable)),
            patch.object(importlib.metadata, "version", return_value="1.2.3"),
            patch.object(subprocess, "run", fake_core),
            redirect_stdout(io.StringIO()),
        ):
            core, said = install_checks.launch()
        self.assertEqual((core, said["features"]), (Path(sys.executable), ["session"]))

    def stand_in_core(self, *steps: dict, directory: Path | None = None, observe: str = "observations.jsonl") -> Path:
        """A copy of the fake CLI in `directory` that answers any command line with `steps`."""
        core = (directory or self.root) / ("core.exe" if os.name == "nt" else "core")
        scenario = {"run": {"steps": list(steps)}, "observe": observe}
        _binaries.copy_binary(_binaries.fake_cli(), core)
        core.with_name(core.name + ".scenario.json").write_text(json.dumps(scenario), "utf-8")
        return core

    def native_gate(self):
        """Use native debug fixtures for the shared process and staging tests."""
        if sys.platform != "linux":
            return nullcontext()

        def native(command, fake, empty):
            return command, argument_gate.gate_environment(fake.parent, empty, os.environ)

        # The real Linux staging gate uses static release binaries, while
        # these tests check process handling with the host's debug fixtures.
        return patch.object(argument_gate, "linux_gate_command", side_effect=native)

    def check_argument_gate(self, core, fake):
        """Run the shared argument gate with the test fixtures."""
        with self.native_gate():
            argument_gate.check_argument_gate(core, fake)

    def test_a_reused_output_folder_is_refused_before_anything_is_written(self):
        out = self.root / "out"
        out.mkdir()
        (out / "agent-subprocess-core").write_bytes(b"earlier")
        for command in ("stage --target t --release-dir r --cargo-messages m", "wheels --cores c",
                        "assets --cores c --python p"):
            errors = io.StringIO()
            with (
                self.subTest(command=command),
                patch.object(sys, "argv", ["package.py", *command.split(), "--out", str(out)]),
                redirect_stderr(errors),
            ):
                self.assertEqual(package.main(), 1)
                self.assertIn("is not empty", errors.getvalue())
        self.assertEqual((out / "agent-subprocess-core").read_bytes(), b"earlier")

    def test_argument_gate_accepts_a_core_that_refuses_at_once(self):
        self.check_argument_gate(self.stand_in_core({"exit": 2}), _binaries.fake_cli())

    def test_argument_gate_rejects_a_core_that_does_anything_else(self):
        cases = (
            ((), r"exit with 2 .* got 0"),
            (({"emit": {"type": "hello"}}, {"exit": 2}), r"wrote \d+ bytes to stdout"),
            (({"read_stdin": {}},), "got no exit"),
        )
        for steps, message in cases:
            with self.subTest(message=message), self.assertRaisesRegex(ValueError, message):
                self.check_argument_gate(self.stand_in_core(*steps), _binaries.fake_cli())

    def test_argument_gate_rejects_a_descendant_that_holds_stdout(self):
        temporary = workspace_directory()
        sleep_seconds = 60
        steps = ({"spawn": {"steps": [{"sleep_ms": sleep_seconds * 1000}]}}, {"exit": 2})
        core = self.stand_in_core(*steps, directory=Path(temporary.name))
        started = time.monotonic()
        # The gate's limit includes the start of the core, so this test brings a generous one of its own.
        with patch.object(argument_gate, "ARGUMENT_GATE_SECONDS", 20):
            with self.assertRaisesRegex(ValueError, "left stdout open"):
                self.check_argument_gate(core, _binaries.fake_cli())
        self.assertLess(time.monotonic() - started, sleep_seconds, "the gate waited for the descendant")
        # A live descendant would hold its executable open on Windows.
        temporary.cleanup()

    def test_staging_checks_a_core_from_a_relative_release_directory(self):
        triple = "x86_64-pc-windows-msvc" if os.name == "nt" else "x86_64-unknown-linux-musl"
        spec = asset_catalog.target(triple)
        release = self.root / "release"
        release.mkdir()
        for name in (asset_catalog.CORE, "fake-cli", "fake-core"):
            shutil.copy2(_binaries.fake_cli(), release / spec.executable(name))
        scenario = {"run": {"steps": [{"exit": 2}]}, "observe": "observations.jsonl"}
        (release / (spec.executable(asset_catalog.CORE) + ".scenario.json")).write_text(json.dumps(scenario), "utf-8")
        messages = self.write("messages.json", json.dumps({
            "reason": "compiler-artifact", "target": {"name": "conformance"},
            "profile": {"test": True}, "executable": str(_binaries.fake_cli()),
        }).encode())  # fmt: skip
        with (
            chdir(self.root),
            patch.object(binary_checks, "check_core"),
            patch.object(binary_checks, "check_static_elf"),
            self.native_gate(),
            redirect_stdout(io.StringIO()),
        ):
            binary_checks.stage(triple, Path("release"), messages, Path("out"))
        self.assertTrue((self.root / "out" / spec.executable(asset_catalog.CORE)).is_file())

    def test_linux_stage_rejects_a_canary_that_needs_a_dynamic_loader(self):
        self.write(asset_catalog.CORE, elf(62, interpreter=False))
        self.write("fake-cli", elf(62, interpreter=True))
        out = self.root / "staged"
        with (
            patch.object(binary_checks, "check_argument_gate") as gate,
            self.assertRaisesRegex(ValueError, "fake-cli is dynamically linked"),
        ):
            binary_checks.stage("x86_64-unknown-linux-musl", self.root, self.root / "messages.json", out)
        gate.assert_not_called()
        self.assertFalse(out.exists())

    def test_argument_gate_reaps_a_core_its_group_kill_missed(self):
        core = self.stand_in_core({"read_stdin": {}})
        failures = []

        def gate():
            try:
                self.check_argument_gate(core, _binaries.fake_cli())
            except ValueError as error:
                failures.append(error)

        with patch.object(argument_gate, "group_kill"):
            checker = threading.Thread(target=gate, daemon=True)
            checker.start()
            checker.join(3 * argument_gate.ARGUMENT_GATE_SECONDS + 5)
        self.assertFalse(checker.is_alive(), "the gate waited without bound")
        self.assertRegex(str(failures[0]), "got no exit")

    def test_argument_gate_closes_its_streams_when_the_group_cannot_be_ended(self):
        started = []
        popen = subprocess.Popen

        def recorded(*args, **options):
            started.append(popen(*args, **options))
            return started[-1]

        def refuse(*_):
            raise PermissionError(1, "not permitted")

        core = self.stand_in_core({"exit": 2})
        with (
            patch.object(subprocess, "Popen", recorded),
            patch.object(argument_gate, "windows_job" if os.name == "nt" else "group_kill",
                         (lambda process: refuse) if os.name == "nt" else refuse),
            self.assertRaises(PermissionError),
        ):  # fmt: skip
            argument_gate.run_refused([str(core)], dict(os.environ), self.root)
        self.assertTrue(started[0].stdin.closed)
        self.assertTrue(started[0].stdout.closed)

    def test_argument_gate_ends_the_core_when_waiting_for_it_fails(self):
        failure = OSError(24, "too many open files")
        with (
            patch.object(argument_gate, "await_exit", side_effect=failure),
            patch.object(argument_gate, "reap", wraps=process_tree.reap) as reap,
            self.assertRaises(OSError) as raised,
        ):
            argument_gate.run_refused([str(self.stand_in_core({"read_stdin": {}}))], dict(os.environ), self.root)
        self.assertIs(raised.exception, failure)
        process = reap.call_args.args[0]
        self.assertIsNotNone(process.returncode)
        self.assertTrue(process.stdin.closed and process.stdout.closed)

    def test_argument_gate_gives_exit_and_stdout_one_deadline(self):
        # The core exits in time, but its descendant holds stdout past the deadline.
        core = self.stand_in_core({"spawn": {"steps": [{"sleep_ms": 7000}]}}, {"sleep_ms": 3000}, {"exit": 2})
        with self.assertRaisesRegex(ValueError, "left stdout open"):
            self.check_argument_gate(core, _binaries.fake_cli())

    def test_argument_gate_raises_a_failed_stdout_read(self):
        failure = OSError(5, "read failed")
        with patch.object(argument_gate, "count_bytes", side_effect=failure), self.assertRaises(OSError) as raised:
            self.check_argument_gate(self.stand_in_core({"exit": 2}), _binaries.fake_cli())
        self.assertIs(raised.exception, failure)

    def test_argument_gate_redirects_every_root_and_home_to_an_empty_directory(self):
        seen = {}

        def refused(command, env, cwd):
            names = sorted(path.name for path in Path(env["PATH"]).iterdir())
            seen.update(env=env, cwd=cwd, entries=list(cwd.iterdir()), names=names)
            return argument_gate.ARGUMENT_GATE_EXIT, 0, False

        with patch.dict(os.environ, {"CODEX_HOME": "/home/codex", "home": "/lowercase"}):
            with patch.object(argument_gate, "run_refused", refused):
                self.check_argument_gate(Path(sys.executable), _binaries.fake_cli())
        self.assertEqual(seen["entries"], [])
        for name in (*argument_gate.DISCOVERY_ROOTS, *argument_gate.CONFIG_HOMES):
            self.assertEqual(seen["env"][name], str(seen["cwd"]), name)
        self.assertNotIn("home", seen["env"])
        codex = "codex.exe" if os.name == "nt" else "codex"
        self.assertEqual(seen["names"], [codex, codex + ".scenario.json"])

    def test_linux_argument_gate_requires_proot(self):
        fake = self.write("fake", b"fixture")
        with (
            patch.object(sys, "platform", "linux"),
            patch.object(shutil, "which", return_value=None),
            patch.object(argument_gate, "run_refused") as run,
            self.assertRaisesRegex(ValueError, "requires PRoot"),
        ):
            argument_gate.check_argument_gate(fake, fake)
        run.assert_not_called()

    def test_linux_argument_gate_rejects_unexpected_canary_visibility(self):
        fake = _binaries.fake_cli()
        run = subprocess.run

        for description in ("visible outside the gate", "absent inside the gate"):
            with self.subTest(description=description):
                def probe(command, **options):
                    # Model PRoot path translation and run the actual fixture probe.
                    root = Path(command[2])
                    index = command.index("--package-paths-absent")
                    paths = [root / path.lstrip("/") for path in command[index + 1 :]]
                    outside = command[index - 1] == argument_gate.LINUX_CANARY
                    if outside and description == "visible outside the gate":
                        paths[0].unlink()
                    elif not outside and description == "absent inside the gate":
                        paths[0].parent.mkdir(parents=True)
                        shutil.copy2(fake, paths[0])
                    options["env"] = os.environ
                    return run([fake, command[index], *paths], **options)

                with (
                    patch.object(sys, "platform", "linux"),
                    patch.object(shutil, "which", return_value="/usr/bin/proot"),
                    patch.object(subprocess, "run", side_effect=probe),
                    patch.object(argument_gate, "run_refused", return_value=(argument_gate.ARGUMENT_GATE_EXIT, 0, False)) as refused,
                    self.assertRaisesRegex(ValueError, f"canary must be {description}"),
                ):
                    argument_gate.check_argument_gate(fake, fake)
                refused.assert_not_called()

    def test_linux_argument_gate_uses_the_fixture_paths_in_the_guest(self):
        empty = self.root / "rootfs" / "renamed-workdir"
        empty.mkdir(parents=True)
        fake = empty.with_name("renamed-bin") / "codex"
        fake.parent.mkdir()
        fake.write_bytes(b"fixture")
        with (
            patch.object(shutil, "which", return_value="/usr/bin/proot"),
            patch.object(argument_gate, "check_gate_canary") as canary,
            patch.object(argument_gate, "check_gate_provider") as provider,
        ):
            command, env = argument_gate.linux_gate_command([str(fake), "--test-discover", "codex"], fake, empty)
        self.assertEqual(env["PATH"], "/renamed-bin")
        for name in (*argument_gate.DISCOVERY_ROOTS, *argument_gate.CONFIG_HOMES):
            self.assertEqual(env[name], "/renamed-workdir", name)
        self.assertEqual(command[command.index("-w") + 1], "/renamed-workdir")
        wrapper = command[:-3]
        self.assertEqual(canary.call_args.args[0][: len(wrapper) + 1], [*wrapper, "/renamed-bin/codex"])
        provider.assert_called_once_with(
            [*wrapper, "/renamed-bin/codex", "--version"], env, fake.with_name(argument_gate.GATE_OBSERVATIONS)
        )

    def test_linux_argument_gate_provider_preflight_consumes_the_invocation_record(self):
        fake = self.root / ("codex.exe" if os.name == "nt" else "codex")
        shutil.copy2(_binaries.fake_cli(), fake)
        observations = fake.with_name(argument_gate.GATE_OBSERVATIONS)
        scenario = {"version": "codex-cli 0.0.0", "observe": observations.name}
        self.write(fake.name + ".scenario.json", json.dumps(scenario).encode())
        argument_gate.check_gate_provider([str(fake), "--version"], dict(os.environ), observations)
        self.assertFalse(observations.exists())
        with self.assertRaisesRegex(ValueError, "no valid invocation record"):
            argument_gate.check_gate_provider([sys.executable, "-c", "pass"], dict(os.environ), observations)

    def test_linux_stage_rejects_an_unreadable_provider_sidecar(self):
        release = os.environ.get("AGENT_SUBPROCESS_LINUX_GATE_RELEASE_DIR")
        if not release:
            self.skipTest("needs the Linux release binaries and PRoot from the Build artifacts job")
        prepare = argument_gate.linux_gate_command

        def hide_sidecar(command, fake, empty):
            fake.with_name(fake.name + ".scenario.json").chmod(0)
            return prepare(command, fake, empty)

        out = self.root / "staged"
        with (
            patch.object(argument_gate, "linux_gate_command", side_effect=hide_sidecar),
            patch.object(argument_gate, "run_refused") as refused,
            self.assertRaisesRegex(ValueError, "provider preflight exited with 2.*cannot read scenario"),
        ):
            binary_checks.stage(os.environ["TARGET"], Path(release), self.root / "messages.json", out)
        refused.assert_not_called()
        self.assertFalse(out.exists())

    @_binaries.needs_debug_core
    def test_argument_gate_hides_the_fixed_discovery_roots(self):
        if self.core_override:
            os.environ[install_checks.CORE_PATH_VARIABLE] = self.core_override
        command = [str(_binaries.debug_core()), "--test-discover"]
        if sys.platform != "darwin":
            self.assertEqual(argument_gate.hidden(command), command)
            return
        environment = {"HOME": str(self.root / "home"), "PATH": str(self.root / "empty")}
        for provider in ("codex", "claude"):
            with self.subTest(provider=provider):
                run = subprocess.run(
                    argument_gate.hidden([*command, provider]), env=environment, capture_output=True, text=True, check=True
                )
                found = json.loads(run.stdout)
                self.assertEqual(found["kept"] + found["dropped"], [], run.stdout)

    def test_argument_gate_rejects_a_core_that_starts_the_provider(self):
        # The stand-in records into the file where the provider fake would.
        gate = self.root / "gate"
        gate.mkdir()
        fixtures = "rootfs/fixture-bin" if sys.platform == "linux" else "bin"
        observed = f"{fixtures}/{argument_gate.GATE_OBSERVATIONS}"
        core = self.stand_in_core({"exit": 2}, directory=gate, observe=observed)
        temporary = patch.object(tempfile, "TemporaryDirectory", return_value=nullcontext(str(gate)))
        with temporary, self.assertRaisesRegex(ValueError, "started a provider"):
            self.check_argument_gate(core, _binaries.fake_cli())

    @_binaries.needs_debug_core
    def test_argument_gate_rejects_the_debug_core_and_its_probe(self):
        # Required mode takes the debug core only from the override setUp hid.
        if self.core_override:
            os.environ[install_checks.CORE_PATH_VARIABLE] = self.core_override
        with self.assertRaisesRegex(ValueError, r"exit with 2 .* got 0"):
            self.check_argument_gate(_binaries.debug_core(), _binaries.fake_cli())

    def windows_job(self, *, create=1, assign=1, resume=0, terminate=1):
        """Run `process_tree.windows_job` against stand-ins for the native calls."""
        kernel32, ntdll, process = MagicMock(), MagicMock(), MagicMock(_handle=7)
        kernel32.CreateJobObjectW.return_value = create
        kernel32.AssignProcessToJobObject.return_value = assign
        kernel32.TerminateJobObject.return_value = terminate
        ntdll.NtResumeProcess.return_value = resume
        libraries = {"kernel32": kernel32, "ntdll": ntdll}
        with (
            patch.object(process_tree.ctypes, "WinDLL", lambda name, **_: libraries[name], create=True),
            patch.object(process_tree.ctypes, "get_last_error", return_value=5, create=True),
        ):
            try:
                process_tree.windows_job(process)()
            except OSError as error:
                return kernel32, process, error
        return kernel32, process, None

    def test_a_failed_job_step_kills_reaps_and_closes_everything(self):
        for failure, message in (({"create": 0}, "create"), ({"assign": 0}, "put the core"), ({"resume": -1}, "resume")):
            with self.subTest(failure=failure):
                kernel32, process, error = self.windows_job(**failure)
                self.assertRegex(str(error), message)
                process.kill.assert_called_once_with()
                process.wait.assert_called_with(timeout=process_tree.END_SECONDS)
                closed = kernel32.CloseHandle.call_args_list
                self.assertEqual(closed, [] if failure == {"create": 0} else [call(1)])

    def test_a_job_that_cannot_be_terminated_still_kills_the_core_and_raises(self):
        kernel32, process, error = self.windows_job(terminate=0)
        self.assertRegex(str(error), "terminate the job")
        process.kill.assert_called_once_with()
        kernel32.CloseHandle.assert_called_once_with(1)
        kernel32, process, _ = self.windows_job()
        process.kill.assert_not_called()

    def test_windows_targets_bundle_an_exe(self):
        spec = asset_catalog.TARGETS["aarch64-pc-windows-msvc"]
        self.assertEqual(spec.executable(asset_catalog.CORE), "agent-subprocess-core.exe")
        self.assertEqual(spec.platforms, ("win_arm64",))

    def test_package_license_is_the_root_license(self):
        root = SCRIPT.parents[2]
        self.assertEqual(
            (root / "src/sdks/python/LICENSE").read_bytes(), (root / "LICENSE").read_bytes()
        )
        self.assertTrue((root / "src/sdks/python/README.md").is_file())


@unittest.skipIf(os.name == "nt", "POSIX process groups")
class GroupKillTest(unittest.TestCase):
    """`group_kill` over real process groups."""

    def start(self, code: str, group: int = 0) -> subprocess.Popen:
        """Start Python running `code` in the process group `group`, or in its own."""
        process = subprocess.Popen([sys.executable, "-c", code], process_group=group)
        self.addCleanup(process.wait, 30)
        self.addCleanup(process.kill)
        return process

    def await_unsignalable(self, group: int) -> None:
        """Wait until macOS answers EPERM for `group`: only ended, unreaped processes are left."""
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                os.killpg(group, 0)
            except PermissionError:
                return
            time.sleep(0.02)
        self.fail("the group never held only ended processes")

    @unittest.skipUnless(sys.platform == "darwin", "macOS answers EPERM for such a group")
    def test_a_group_of_ended_processes_counts_as_killed(self):
        for name, reap_leader in (("an unreaped leader", False), ("a reaped leader", True)):
            with self.subTest(name):
                leader = self.start("import time; time.sleep(60)" if reap_leader else "")
                if reap_leader:
                    # The member stays unreaped: this test is its parent.
                    self.start("", leader.pid)
                    leader.kill()
                    leader.wait(timeout=30)
                self.await_unsignalable(leader.pid)
                process_tree.group_kill(leader)

    def test_a_living_process_that_cannot_be_killed_is_an_error_that_names_it(self):
        leader = self.start("import time; time.sleep(60)")
        member = self.start("import time; time.sleep(60)", leader.pid)
        with (
            patch.object(os, "killpg", side_effect=PermissionError(1, "not permitted")),
            patch.object(process_tree, "END_SECONDS", 1),
            self.assertRaisesRegex(OSError, rf"\b{member.pid}\b" if sys.platform == "darwin" else "not permitted"),
        ):
            process_tree.group_kill(leader)

    def test_waiting_for_the_leader_leaves_it_unreaped(self):
        leader = self.start("")
        self.assertTrue(process_tree.await_exit(leader, 30))
        self.assertIsNone(leader.returncode)
        self.assertEqual(os.waitpid(leader.pid, os.WNOHANG)[0], leader.pid)

    @unittest.skipUnless(sys.platform == "darwin", "kqueue")
    def test_a_failed_exit_registration_is_an_error_unless_the_process_is_gone(self):
        for code in (errno.ESRCH, errno.ENOMEM):
            event = MagicMock(flags=process_tree.select.KQ_EV_ERROR, data=code)
            with self.subTest(code=code), patch.object(process_tree.select, "kqueue") as queue:
                queue.return_value.control.return_value = [event]
                if code == errno.ESRCH:
                    self.assertTrue(process_tree.await_exit(MagicMock(pid=1), 1))
                else:
                    self.assertRaises(OSError, process_tree.await_exit, MagicMock(pid=1), 1)

    def test_a_ps_row_without_a_command_counts_and_an_unreadable_one_is_an_error(self):
        with patch.object(process_tree.subprocess, "run", return_value=MagicMock(stdout="8 7 S\n9 7 Z x\n")):
            self.assertEqual(process_tree.living_members(7, 1), ["8"])
        with (
            patch.object(process_tree.subprocess, "run", return_value=MagicMock(stdout="8 ?\n")),
            self.assertRaisesRegex(OSError, "8 \\?"),
        ):
            process_tree.living_members(7, 1)

    def test_a_refused_kill_stays_an_error_outside_macos(self):
        refusal = PermissionError(1, "not permitted")
        with (
            patch.object(sys, "platform", "linux"),
            patch.object(os, "killpg", side_effect=refusal),
            self.assertRaises(PermissionError) as raised,
        ):
            process_tree.group_kill(MagicMock(pid=1))
        self.assertIs(raised.exception, refusal)


if __name__ == "__main__":
    unittest.main()
