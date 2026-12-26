"""Keep functions and files small: today's exceptions are listed and may only shrink.

A function may have 100 lines and a file 600 product lines. code_size_python.json
and code_size_rust.json, beside this script, hold what is over a limit today
with its length. Test code and generated files are not counted. Rust is measured
here too, because Clippy does not run in CI.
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

SUMMARY = __doc__
ROOT = Path(__file__).resolve().parents[2]
LIMITS = {"files": 600, "functions": 100}
PYTHON_SOURCES = ("src/sdks/python/src/**/*.py", "scripts/**/*.py", "tests/live/*")
RUST_SOURCES = "src/core/crates/*/src/**/*.rs"
RUST_TOKEN = re.compile(
    r"""//[^\n]*|/\*|(?:b|c)?r(\#*)"|(?:b|c)?"(?:\\.|[^"\\])*"|b?'(?:\\.[^']*|[^'\\])'|\w+|\S""", re.S
)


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


def rust_tokens(text: str) -> list[tuple[str, int, int]]:
    """(text, first line, last line) of every token outside comments."""
    tokens, position, line = [], 0, 1
    while match := RUST_TOKEN.search(text, position):
        word, start, end = match[0], match.start(), match.end()
        if word == "/*":
            depth = 1
            while depth:
                mark = re.compile(r"/\*|\*/").search(text, end)
                depth, end = depth + (1 if mark[0] == "/*" else -1), mark.end()
        elif match[1] is not None:
            end = text.index('"' + match[1], end) + 1 + len(match[1])
        line += text.count("\n", position, start)
        last = line + text.count("\n", start, end)
        if not word.startswith(("//", "/*")):
            tokens.append((text[start:end], line, last))
        position, line = end, last
    return tokens


def brackets(words: list[str]) -> dict[int, int]:
    """Map the index of each opening bracket to its closing one."""
    pairs, open_at = {}, []
    for index, word in enumerate(words):
        if word in ("(", "[", "{"):
            open_at.append(index)
        elif word in (")", "]", "}"):
            pairs[open_at.pop()] = index
    return pairs


def is_test_attribute(words: list[str]) -> bool:
    names = [word for word in words if word[:1].isalpha()]
    if names[:1] == ["cfg"]:
        return "test" in names and "any" not in names and "not(test" not in "".join(words)
    return names == ["test"] or names[:2] == ["tokio", "test"]


def item_end(words: list[str], pairs: dict, start: int) -> int:
    """Index of the last token of the item, field or statement that begins at `start`."""
    # Commas between generic parameters do not end these items.
    stops = (";",) if {"fn", "mod", "impl", "struct", "enum"} & set(words[start:start + 6]) else (";", ",")
    index = start
    while index < len(words) - 1:
        if words[index] in stops:
            return index
        if words[index] == "{":
            end = pairs[index]
            return end + 1 if words[end + 1:end + 2] in ([";"], [","]) else end
        if words[index] in (")", "]", "}"):
            return index - 1
        index = pairs.get(index, index) + 1
    return index


def impl_name(words: list[str]) -> str:
    """The type an `impl` header names, without trait and generics."""
    depth, names = 0, []
    for before, word in zip(["", *words], words):
        if word == "<":
            depth += 1
        elif word == ">" and before != "-":
            depth -= 1
        elif not depth and word == "where":
            break
        elif not depth and word == "for":
            names = []
        elif not depth and word.isidentifier():
            names.append(word)
    return names[-1] if names else "impl"


def scan_rust(text: str) -> tuple[int, set, list, list]:
    """Line count, test lines, product functions and (name, path, is test) of each `mod x;`."""
    tokens = rust_tokens(text)
    words = [token[0] for token in tokens]
    pairs, count = brackets(words), len(text.splitlines())
    tests, functions, modules = set(), [], []
    scopes, attributes, index = [], [], 0
    while index < len(words):
        word = words[index]
        scopes = [scope for scope in scopes if scope[0] >= index]
        if word == "#" and words[index + 1:index + 2] in (["["], ["!"]):
            inner = words[index + 1] == "!"
            opening = index + 2 if inner else index + 1
            content = words[opening + 1:pairs[opening]]
            if not inner:
                attributes.append((index, content))
            elif is_test_attribute(content):
                tests.update(range(1, count + 1))
            index = pairs[opening] + 1
            continue
        if any(is_test_attribute(content) for _, content in attributes):
            end = item_end(words, pairs, index)
            tests.update(range(tokens[attributes[0][0]][1], tokens[end][2] + 1))
        path = next((content[-1].strip('"') for _, content in attributes if content[:1] == ["path"]), None)
        attributes = []
        following = words[index + 1] if index + 1 < len(words) else ""
        if word == "mod" and words[index + 2:index + 3] == [";"]:
            modules.append((following, path, tokens[index][1] in tests))
        elif word in ("fn", "mod", "trait", "impl") and (word == "impl" or following.isidentifier()):
            body = index + 1
            while body < len(words) and words[body] not in ("{", ";"):
                body = pairs[body] + 1 if words[body] in ("(", "[") else body + 1
            if words[body:body + 1] == ["{"]:
                name = impl_name(words[index + 1:body]) if word == "impl" else following
                if word == "fn":
                    qualified = "::".join([*(scope[1] for scope in scopes), name])
                    functions.append((qualified, tokens[pairs[body]][2] - tokens[index][1] + 1, tokens[index][1]))
                scopes.append((pairs[body], name))
                index = body
        index += 1
    return count, tests, [(name, size) for name, size, first in functions if first not in tests], modules


def module_file(parent: Path, name: str, path: str | None) -> Path:
    """The file that `mod name;` in `parent` loads."""
    if path:
        return parent.parent / path
    base = parent.parent if parent.name in ("mod.rs", "lib.rs", "main.rs") else parent.with_suffix("")
    candidates = (base / f"{name}.rs", base / name / "mod.rs", parent.parent / f"{name}.rs")
    return next((candidate for candidate in candidates if candidate.exists()), candidates[0])


def rust_sizes(root: Path):
    """Yield (path, product lines, [(qualified name, lines)]) for each counted Rust file."""
    scanned = {}
    for path in sorted(root.glob(RUST_SOURCES)):
        text = path.read_text("utf-8")
        if not generated(text):
            scanned[path.resolve()] = (path.relative_to(root).as_posix(), *scan_rust(text))
    # A test module in its own file, and everything it declares, is test code.
    pending = [(path, module) for path, scan in scanned.items() for module in scan[4] if module[2]]
    test_files = set()
    while pending:
        parent, (name, declared, _) = pending.pop()
        child = module_file(parent, name, declared).resolve()
        if child in scanned and child not in test_files:
            test_files.add(child)
            pending += [(child, module) for module in scanned[child][4]]
    for path, (relative, count, tests, functions, _) in scanned.items():
        if path not in test_files:
            yield relative, count - len(tests), functions


MEASURES = {"python": python_sizes, "rust": rust_sizes}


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
        listed = json.loads((lists / f"code_size_{language}.json").read_text("utf-8"))
        measured = over_limit(measure(root))
        files = {name: [size] for name, size in listed["files"].items()}
        for kind, entries in (("files", files), ("functions", listed["functions"])):
            problems += differences(kind, measured[kind], entries)
    return problems


class ArgumentParser(package.ArgumentParser):
    """The shared help format with this script's summary."""

    summary = SUMMARY


def main(argv: list[str] | None = None) -> int:
    """Check the sizes and return a CLI exit code."""
    parser = ArgumentParser(prog="code_size.py")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check", help="fail when a size differs from the limits and their listed exceptions")
    parser.parse_args(argv)
    problems = check(ROOT, Path(__file__).parent)
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
