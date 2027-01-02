"""Release targets, asset names and package metadata."""

import hashlib
import tomllib
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
# The Python package, with its own pyproject.toml, README and LICENSE.
PYTHON = ROOT / "src/sdks/python"
PYTHON_METADATA = PYTHON / "pyproject.toml"
# Where a revision keeps the package version, relative to the repository root:
# the SDK, then its folder and the root file of revisions before each move.
METADATA_PATHS = (PYTHON_METADATA.relative_to(ROOT).as_posix(), "sdks/python/pyproject.toml", "pyproject.toml")
CORE = "agent-subprocess-core"
DISTRIBUTION = "agent_subprocess"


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
