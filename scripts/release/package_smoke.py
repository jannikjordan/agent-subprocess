"""Run packaged conformance and compare feature and release skips."""

import json
import os
import subprocess
import sys
import tempfile
from collections.abc import Collection
from pathlib import Path

from asset_catalog import ROOT
from install_checks import CORE_PATH_VARIABLE, launch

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
