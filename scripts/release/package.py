"""Build and check the release assets: core binaries, Python wheels and the sdist."""

import argparse
import struct
import subprocess
import sys
from pathlib import Path

# -I keeps the script's own folder off the import path.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from binary_checks import check_core, stage  # noqa: E402
from install_checks import check_sdist, check_source, coreless, launch  # noqa: E402
from package_smoke import SMOKE_SDKS, check_unpassed, smoke  # noqa: E402
from wheel_build import assets, wheels  # noqa: E402

SUMMARY = __doc__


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
    unpassed_parser.add_argument("--pre-feature", action="store_true", help="rehearsal only: admit derived feature skips")
    smoke_parser = commands.add_parser("smoke", help="test an installed wheel")
    smoke_parser.add_argument("--harness", type=Path, required=True)
    smoke_parser.add_argument(
        "--pre-feature", choices=SMOKE_SDKS, help="rehearsal only: admit the SDK's derived feature skips"
    )
    args = parser.parse_args()
    try:
        if getattr(args, "out", None) and any(args.out.glob("*")):
            raise ValueError(f"{args.out} is not empty; give a new folder, so no file in it is replaced.")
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
