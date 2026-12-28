"""Classify a pull request's changed paths into the CI flags that gate SDK and packaging steps."""

import os
import re
import subprocess
import sys
from pathlib import Path

# The help format is shared with the release scripts.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "release"))
import package  # noqa: E402

SUMMARY = __doc__
ROOT = Path(__file__).resolve().parents[2]
# Paths every SDK runner depends on: the shared cases and core, the fixture
# builder, the Python API the parity maps follow, and the CI itself.
SDK_COMMON = (
    "src/protocol/**",
    "tests/conformance/**",
    "src/core/**",
    "tests/sdks/python/_binaries.py",
    "tests/sdks/python/public_api_snapshot.json",
    "scripts/release/package.py",
    "scripts/release/process_tree.py",
    "scripts/release/release.py",
    "scripts/ci/ci_changes.py",
    "scripts/ci/ci_validation.py",
    ".github/workflows/**",
)
# Each flag is true when any changed path matches one of its patterns.
# `**` spans directories, `*` stays within one.
FLAGS = {
    "node": (
        "src/sdks/nodejs/**", "tests/sdks/nodejs/**", *SDK_COMMON,
        "**/package.json", "**/package-lock.json", "**/tsconfig*.json",
    ),
    "dotnet": (
        "src/sdks/csharp/**", "tests/sdks/csharp/**", *SDK_COMMON,
        "**/global.json", "**/NuGet.Config", "**/Directory.Build.*", "**/*.csproj",
        "**/packages.lock.json", "**/buildTransitive/**",
    ),
    "packaging": (
        "scripts/release/package.py", "scripts/release/process_tree.py", "scripts/release/release.py",
        "scripts/release/build-requirements.txt",
        ".github/**", "scripts/ci/ci_changes.py", "scripts/ci/ci_validation.py",
        "src/core/Cargo.toml", "src/core/Cargo.lock",
        "src/sdks/python/pyproject.toml", "src/sdks/python/supported-features.json",
        "src/sdks/nodejs/package.json", "src/sdks/nodejs/package-lock.json", "src/sdks/nodejs/supported-features.json",
        "src/sdks/nodejs/tsconfig*.json",
        "src/sdks/csharp/**/*.csproj", "src/sdks/csharp/**/buildTransitive/**", "src/sdks/csharp/global.json",
        "src/sdks/csharp/NuGet.Config", "src/sdks/csharp/Directory.Build.*",
        "src/sdks/csharp/**/packages.lock.json", "src/sdks/csharp/**/supported-features.json",
        # The test folder is already the subfolder that `/**/` asks for above, so match directly in it too.
        *(f"tests/sdks/csharp/{depth}{name}" for depth in ("", "**/")
          for name in ("*.csproj", "buildTransitive/**", "packages.lock.json", "supported-features.json")),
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
    parser.add_argument("--base", required=True, help="the pull request's base commit")
    parser.add_argument("--head", required=True, help="the pull request's head commit")
    parser.add_argument("--github-output", action="store_true", help="append the flags to $GITHUB_OUTPUT")
    args = parser.parse_args()
    try:
        flags = classify(changed_paths(args.base, args.head))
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
