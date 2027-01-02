"""Build Python distributions and collect release assets."""

import base64
import hashlib
import shutil
import stat
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

from asset_catalog import (
    CORE, DISTRIBUTION, PYTHON, TARGETS, Target, asset_names, core_asset,
    project_version, sdist_name, sha256, target, wheel_name,
)
from binary_checks import check_core

# Executable files in a wheel need these mode bits so pip keeps them runnable.
EXECUTABLE_MODE = stat.S_IFREG | 0o755
REGULAR_MODE = stat.S_IFREG | 0o644
ZIP_EPOCH = (1980, 1, 1, 0, 0, 0)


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
