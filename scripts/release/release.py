"""Build the changelog and publish a release from the pinned main snapshot."""

import subprocess
import sys
from pathlib import Path

# -I keeps the script's own folder off the import path.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import package  # noqa: E402
from changelog import build_changelog, check_changelog  # noqa: E402
from github_release import prepare, publish  # noqa: E402

SUMMARY = __doc__


class ArgumentParser(package.ArgumentParser):
    """The shared help format with this script's summary."""

    summary = SUMMARY


def main() -> int:
    """Prepare or publish the source release and return a CLI exit code."""
    parser = ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    changelog_parser = commands.add_parser("changelog", help="collect changelog fragments")
    changelog_parser.add_argument("--dry-run", action="store_true")
    check_parser = commands.add_parser("check-changelog", help="validate a PR's fragment changes")
    check_parser.add_argument("--base", required=True)
    check_parser.add_argument("--head", required=True)
    check_parser.add_argument("--release-source", required=True)
    check_parser.add_argument("--base-branch", required=True)
    check_parser.add_argument("--head-branch", required=True)
    prepare_parser = commands.add_parser("prepare", help="select the version and notes")
    prepare_parser.add_argument("--plan", type=Path, required=True)
    prepare_parser.add_argument("--output", type=Path, required=True)
    prepare_parser.add_argument("--main-sha")
    prepare_parser.add_argument("--dry-run", action="store_true")
    publish_parser = commands.add_parser(
        "publish", help="publish a previously prepared release"
    )
    publish_parser.add_argument("--plan", type=Path, required=True)
    publish_parser.add_argument("--assets", type=Path, required=True)
    publish_parser.add_argument("--main-sha")
    publish_parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    try:
        if args.command == "changelog":
            print(build_changelog(Path.cwd(), dry_run=args.dry_run), end="")
        elif args.command == "check-changelog":
            check_changelog(
                args.base, args.head, args.release_source,
                base_branch=args.base_branch, head_branch=args.head_branch,
            )
        elif args.command == "prepare":
            prepare(args.plan, args.output, main_sha=args.main_sha, dry_run=args.dry_run)
        else:
            publish(args.plan, args.assets, main_sha=args.main_sha, dry_run=args.dry_run)
    except (OSError, KeyError, TypeError, ValueError) as error:
        print(f"Release failed. {error}", file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as error:
        print(
            f"Release failed. {error.cmd[0]} exited with status {error.returncode}.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    sys.stderr.reconfigure(encoding="utf-8", errors="backslashreplace", newline="\n")
    sys.exit(main())
