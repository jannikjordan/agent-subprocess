"""Classify a pull request's changed paths into the CI flags that gate SDK and packaging steps."""

import os
import re
import subprocess
import sys
from pathlib import Path

import package

SUMMARY = __doc__
ROOT = Path(__file__).resolve().parents[1]
# Paths every SDK runner depends on: the shared cases and core, the fixture
# builder, the Python API the parity maps follow, and the CI itself.
SDK_COMMON = (
    "protocol/**",
    "core/**",
    "sdks/python/tests/_binaries.py",
    "sdks/python/tests/public_api_snapshot.json",
    "scripts/package.py",
    "scripts/release.py",
    "scripts/ci_changes.py",
    ".github/workflows/**",
)
# Each flag is true when any changed path matches one of its patterns.
# `**` spans directories, `*` stays within one (docs/sdk-conformance.md S10).
FLAGS = {
    "node": (
        "sdks/node/**", *SDK_COMMON,
        "**/package.json", "**/package-lock.json", "**/tsconfig*.json",
    ),
    "dotnet": (
        "sdks/dotnet/**", *SDK_COMMON,
        "**/global.json", "**/NuGet.Config", "**/Directory.Build.*", "**/*.csproj",
        "**/packages.lock.json", "**/buildTransitive/**",
    ),
    "packaging": (
        "scripts/package.py", "scripts/release.py", "scripts/build-requirements.txt",
        ".github/workflows/build-artifacts.yml", ".github/workflows/publish-release.yml",
        ".github/workflows/release-checks.yml",
        "core/Cargo.toml", "core/Cargo.lock",
        "sdks/python/pyproject.toml", "sdks/python/supported-features.json",
        "sdks/node/package.json", "sdks/node/package-lock.json", "sdks/node/supported-features.json",
        "sdks/node/tsconfig*.json",
        "sdks/dotnet/**/*.csproj", "sdks/dotnet/**/buildTransitive/**", "sdks/dotnet/global.json",
        "sdks/dotnet/NuGet.Config", "sdks/dotnet/Directory.Build.*",
        "sdks/dotnet/**/packages.lock.json", "sdks/dotnet/**/supported-features.json",
    ),
}  # fmt: skip


def pattern(glob: str) -> re.Pattern:
    """Compile a path glob: `**/` is any directory prefix, `/**` anything below, `*` one name part."""
    parts = re.split(r"(\*\*/|/\*\*|\*)", glob)
    translated = {"**/": "(?:.*/)?", "/**": "/.*", "*": "[^/]*"}
    # DOTALL: a file name may contain a newline, which `.*` must span too.
    return re.compile("".join(translated.get(part, re.escape(part)) for part in parts), re.DOTALL)


PATTERNS = {flag: [pattern(glob) for glob in globs] for flag, globs in FLAGS.items()}


def classify(paths: list[str]) -> dict[str, bool]:
    """The flags the changed `paths` set; the one predicate CI uses."""
    return {
        flag: any(compiled.fullmatch(path) for path in paths for compiled in patterns)
        for flag, patterns in PATTERNS.items()
    }


def changed_paths(base: str, head: str) -> list[str]:
    """Paths changed from the merge base of `base` and `head` to `head`.

    Without rename detection, so a move classifies its old and new path, and
    a deletion its own. NUL-separated, so git never quotes a name with
    non-ASCII characters, tabs or newlines. Raises
    `subprocess.CalledProcessError` on a bad revision.
    """

    def git(*arguments: str) -> str:
        return subprocess.run(
            ["git", *arguments], cwd=ROOT, capture_output=True, encoding="utf-8", errors="surrogateescape", check=True
        ).stdout

    merge_base = git("merge-base", base, head).strip()
    return git("diff", "--no-renames", "--name-only", "-z", merge_base, head).split("\0")[:-1]


class ArgumentParser(package.ArgumentParser):
    """The shared help format with this script's summary."""

    summary = SUMMARY


def main() -> int:
    """Print the flags and, for GitHub Actions, write them as step outputs."""
    parser = ArgumentParser()
    revisions = parser.add_mutually_exclusive_group(required=True)
    revisions.add_argument("--base", help="the pull request's base commit")
    revisions.add_argument("--all", action="store_true", help="set every flag (manual runs)")
    parser.add_argument("--head", help="the pull request's head commit")
    parser.add_argument("--github-output", action="store_true", help="append the flags to $GITHUB_OUTPUT")
    args = parser.parse_args()
    if args.base and not args.head:
        parser.error("--base needs --head")
    try:
        flags = dict.fromkeys(FLAGS, True) if args.all else classify(changed_paths(args.base, args.head))
    except subprocess.CalledProcessError as error:
        print(f"Classification failed. git {error.cmd[1]}: {error.stderr.strip()}", file=sys.stderr)
        return 1
    lines = [f"{flag}={'true' if value else 'false'}" for flag, value in flags.items()]
    print("\n".join(lines))
    if args.github_output:
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            output.write("".join(f"{line}\n" for line in lines))
    return 0


if __name__ == "__main__":
    sys.exit(main())
