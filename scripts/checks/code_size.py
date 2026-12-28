"""Keep functions and files small: today's exceptions are listed and may only shrink.

A function may have 100 lines and a file 600 product lines. code_size_<language>.json,
beside this script, lists what is over a limit today with its lengths, by file path
or by function name, so a move keeps a function's entry; a language without a list
has no exception. Test code and generated files are not counted. Rust, C# and
TypeScript are measured by indentation, not parsed (Clippy does not run in CI):
unusual cfg expressions, macros and multi-line string literals are read as they are
laid out. The check guides reviewers and people who cooperate.
"""

import ast
import json
import re
import sys
from collections import defaultdict
from itertools import zip_longest
from pathlib import Path

# The help format is shared with the release scripts.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "release"))
import package  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
LIMITS = {"files": 600, "functions": 100}
PYTHON_SOURCES = ("src/sdks/python/src/**/*.py", "scripts/**/*.py", "tests/live/*")
RUST_SOURCES = "src/core/crates/*/src/**/*.rs"
RUST_TEST_FILE = re.compile(r"/(tests?|test_\w+|\w+_tests?)(/|\.rs$)")
RUST_TEST_ITEM = re.compile(r"( *)#\[(?:cfg\((?:test\)|all\(test\b)|(?:tokio::)?test\b)")
RUST_FN = re.compile(r'( *)(?:pub(?:\([^)]*\))? )?(?:(?:default|const|async|unsafe|extern "[^"]*") )*fn (?:r#)?(\w+)')


# The other languages of an SDK, with the folders of code that is not the product.
CSHARP_SOURCES = "src/sdks/csharp/**/*.cs"
TYPESCRIPT_SOURCES = "src/sdks/**/*.ts"
BUILT_OR_TEST = re.compile(r"/(bin|obj|dist|node_modules|tests?|__tests__)/|\.(test|spec)\.ts$|\.d\.ts$")
# A declaration: modifiers or a return type, then the name and its parameter list.
CSHARP_FN = re.compile(
    r"( *)(?!(?:return|await|new|throw|else|yield|using)\b)"
    r"(?:(?:public|private|protected|internal|static|async|override|virtual|sealed|abstract|partial|unsafe|extern|new) )*"
    r"(?!(?:record|class|struct|interface|delegate) )(?:\([^()]*\)\??|[\w.]+(?:<.*>)?[\[\]?]*) "
    r"(?!(?:if|for|foreach|while|switch|catch|lock|using)\b)(\w+)(?:<[^<>()]*>)?\(|"
    r"( *)(?:public|private|protected|internal) (?:static )?(\w+)\(")
# The rest of a parameter list that this line does not close.
_OPEN_LIST = r"(?:[^()]|\([^()]*\))*"
TYPESCRIPT_FN = re.compile(
    r"( *)(?:export )?(?:default )?(?:async )?function\*? *(\w+)|"
    # An arrow, not a value in parentheses: `=>` follows the list, or the line leaves it open.
    r"( *)(?:export )?(?:const|let) (\w+)(?: *:[^=]+)? = (?:async )?(?:function\b|\w+ =>|(?:<[^>]*>)?\("
    rf"(?={_OPEN_LIST}\)(?: *:[^=]+)? =>|{_OPEN_LIST}(?<=[(,{{])$))|"
    r"( +)(?:(?:public|private|protected|static|async|override|get|set) )*[*#]?"
    r"(?!(?:if|for|while|switch|catch|function)\b)(\w+)(?:<[^<>()]*>)?\("
    # A method: its body opens here, or a typed parameter list goes on below.
    r"(?=.*\)(?: *:[^=;]+)? *\{$|$|(?:(?:public|private|protected|readonly) )*(?:\.\.\.)?\w+\??: .*,$)")


def generated(text: str) -> bool:
    """Whether the file says at its top that it must not be edited."""
    return any("Do not edit" in line for line in text.splitlines()[:3])


def python_sizes(root: Path):
    """Yield (path, lines, [(qualified name, lines)]) for each counted Python file."""
    for path in sorted(file for pattern in PYTHON_SOURCES for file in root.glob(pattern)):
        relative = path.relative_to(root)
        if not path.is_file() or (relative.parts[0] == "tests" and relative.name.startswith("test_")):
            continue
        if path.suffix != ".py":
            with path.open("rb") as stream:
                first = stream.readline()
            if not (first.startswith(b"#!") and b"python" in first):
                continue
        text = path.read_text("utf-8")
        if not generated(text):
            yield relative.as_posix(), len(text.splitlines()), list(python_functions(ast.parse(text)))


def python_functions(node: ast.AST, scope: tuple = ()):
    """Yield (qualified name, lines) of every function below `node`."""
    for child in ast.iter_child_nodes(node):
        inner = scope
        if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            inner = (*scope, child.name)
            if not isinstance(child, ast.ClassDef):
                yield ".".join(inner), child.end_lineno - child.lineno + 1
        yield from python_functions(child, inner)


def block_end(lines: list[str], start: int, indent: str) -> int | None:
    """Index of the last line of the item at `start`.

    It is a one-liner, ends with a closing bracket at its own indentation, or,
    unless its first line opens a block, with the ";" before the code returns there.
    """
    first = lines[start].rstrip()
    if first.endswith((";", "}")):
        return start
    previous = start  # the last line that is not blank
    for index in range(start + 1, len(lines)):
        line = lines[index].strip()
        depth = len(lines[index]) - len(lines[index].lstrip())
        if not line:
            continue
        if depth <= len(indent):
            if depth == len(indent) and line[0] in "})]":
                if line.endswith((";", ",")) or (line[0] == "}" and not line.endswith("{")):
                    return index
            elif not first.endswith("{") and (depth == len(indent) or line[0] == "}"):
                if lines[previous].rstrip().endswith(";"):
                    return previous
        previous = index
    return None


def measure_rust(text: str, path: str) -> tuple[int, list]:
    """Product lines and (name, lines) of each product function."""
    lines = text.splitlines()
    size, functions, skip_to = len(lines), [], 0
    for index, line in enumerate(lines):
        test, found = RUST_TEST_ITEM.match(line), RUST_FN.match(line)
        if index < skip_to or not (test or found):
            continue
        if test:
            indent = test[1]
            item = index
            if line.rstrip().endswith("]"):  # else the attribute shares its line with the item
                item += 1
                while lines[item].startswith((indent + "#", indent + "//")):
                    item += 1
            # A field or match arm ends with a comma.
            end = item if lines[item].rstrip().endswith(",") else block_end(lines, item, indent)
        else:
            end = block_end(lines, index, found[1])
        if end is None:
            raise ValueError(f"{path}:{index + 1}: no end found for this item")
        if test:
            size, skip_to = size - (end - index + 1), end + 1
        else:
            functions.append((found[2], end - index + 1))
    return size, functions


def rust_sizes(root: Path):
    """Yield (path, product lines, [(name, lines)]) for each counted Rust file."""
    for path in sorted(root.glob(RUST_SOURCES)):
        relative = path.relative_to(root).as_posix()
        text = path.read_text("utf-8")
        in_crate = "/" + relative.split("/src/", 2)[-1]
        if not RUST_TEST_FILE.search(in_crate) and not generated(text):
            yield relative, *measure_rust(text, relative)


def measure_braces(text: str, path: str, declaration: re.Pattern) -> list:
    """(name, lines) of each function that `declaration` finds; it captures (indent, name)."""
    lines = text.splitlines()
    functions = []
    for index, line in enumerate(lines):
        found = declaration.match(line)
        if not found:
            continue
        indent, name = [group for group in found.groups() if group is not None]
        end = block_end(lines, index, indent)
        if end is None:
            raise ValueError(f"{path}:{index + 1}: no end found for this item")
        functions.append((name, end - index + 1))
    return functions


def brace_sizes(root: Path, sources: str, declaration: re.Pattern):
    """Yield (path, lines, [(name, lines)]) for each counted file of one brace language."""
    for path in sorted(root.glob(sources)):
        relative = path.relative_to(root).as_posix()
        if BUILT_OR_TEST.search(relative) or not path.is_file():
            continue
        text = path.read_text("utf-8-sig")
        if not generated(text):
            yield relative, len(text.splitlines()), measure_braces(text, relative, declaration)


def csharp_sizes(root: Path):
    return brace_sizes(root, CSHARP_SOURCES, CSHARP_FN)


def typescript_sizes(root: Path):
    return brace_sizes(root, TYPESCRIPT_SOURCES, TYPESCRIPT_FN)


MEASURES = {"python": python_sizes, "rust": rust_sizes, "csharp": csharp_sizes, "typescript": typescript_sizes}
# Languages of this repository today: finding no file of one means the pattern broke.
REQUIRED = {"python", "rust"}


def over_limit(sizes) -> dict[str, dict[str, list[int]]]:
    """Files and functions above their limit, each name with its lengths."""
    found = {"files": defaultdict(list), "functions": defaultdict(list)}
    for path, lines, functions in sizes:
        for kind, items in (("files", [(path, lines)]), ("functions", functions)):
            for name, size in items:
                if size > LIMITS[kind]:
                    found[kind][name].append(size)
    return found


def differences(kind: str, measured: dict, listed: dict) -> list[str]:
    """Explain every entry that does not match what was measured."""
    problems = []
    for name in sorted({*measured, *listed}):
        sizes = (sorted(measured.get(name, []), reverse=True), sorted(listed.get(name, []), reverse=True))
        for now, allowed in zip_longest(*sizes):
            if allowed is None:
                problems.append(f"{name}: {now} lines, the limit is {LIMITS[kind]}")
            elif now is None:
                problems.append(f"{name}: listed with {allowed} lines but not over the limit, remove the entry")
            elif now > allowed:
                problems.append(f"{name}: grew from {allowed} to {now} lines")
            elif now < allowed:
                problems.append(f"{name}: shrank from {allowed} to {now} lines, lower the entry")
    return problems


def check(root: Path, lists: Path) -> list[str]:
    """Compare the sources below `root` with the exception lists in `lists`."""
    problems = []
    for language, measure in MEASURES.items():
        path = lists / f"code_size_{language}.json"
        listed = json.loads(path.read_text("utf-8")) if path.is_file() else {kind: {} for kind in LIMITS}
        sizes = list(measure(root))
        if not sizes and language in REQUIRED:
            problems.append(f"no {language} sources found below {root}")
        measured = over_limit(sizes)
        for kind in LIMITS:
            malformed = [
                f"{name}: an entry is a list of line counts" for name, value in listed[kind].items()
                if not (isinstance(value, list) and value and all(type(size) is int for size in value))
            ]
            problems += malformed or differences(kind, measured[kind], listed[kind])
    return problems


def main(argv: list[str] | None = None) -> int:
    """Check the sizes and return a CLI exit code."""
    parser = package.ArgumentParser(prog="code_size.py")
    parser.summary = __doc__
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check", help="fail when a size differs from the limits and their listed exceptions")
    parser.parse_args(argv)
    problems = check(ROOT, Path(__file__).parent)
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
