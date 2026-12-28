"""Keep the SDKs wrappers: no hand-written code of an SDK may branch on a provider,
permission, mode, sign-in method or CLI feature. The decision belongs in src/core/.

sdk_rules.json, beside this script, lists the lines that do so today as a count
per file. The counts may only shrink, down to an empty list. Generated files and
test code are not read. A line counts when its condition or comparison names one of
the protocol's own values or asks for a feature. C# and TypeScript are read line
by line, not parsed. The check guides reviewers and people who cooperate.
"""

import ast
import json
import re
import sys
from pathlib import Path

sys.path.append(str(Path(__file__).resolve().parent))
import code_size  # noqa: E402  (a sibling; it also puts the release scripts on the path)
import gen_protocol_tables as generator  # noqa: E402

ROOT = code_size.ROOT
SOURCES = ("src/sdks/**/*.py", "src/sdks/**/*.cs", "src/sdks/**/*.ts")
RULE = "SDKs are wrappers: the decision belongs in src/core/."
# Names an SDK can only use to decide by what a CLI can do or how a sign-in runs.
FLAGS = re.compile(r"(?i)^(_?is_?gui|needs_?caller_?terminal|(hello_?)?features|\w*_FEATURE)$")


def vocabulary() -> frozenset[str]:
    """The providers, permissions, modes and sign-in methods, from the protocol schemas."""
    tables = generator.tables()
    permissions = tables["RUN_MODE"]["labels"]["permissions"]
    return frozenset({*tables["PROVIDERS"], *tables["APPROVAL_MODES"], *tables["AUTH_METHODS"],
                      *permissions, *tables["AUTH_SOURCES"], *tables["AUTH_FEATURES"],
                      *tables["REQUIRED_FEATURES"], *tables["NATIVE_TOOL_NAMES"]})


def _conditions(tree: ast.AST):
    """Every expression the module branches or compares on."""
    for node in ast.walk(tree):
        if isinstance(node, (ast.If, ast.While, ast.IfExp)):
            yield node.test
        elif isinstance(node, ast.comprehension):
            yield from node.ifs
        elif isinstance(node, ast.match_case):
            yield node.pattern
        elif isinstance(node, ast.Compare):
            yield node
        elif isinstance(node, ast.Dict):
            yield from (key for key in node.keys if key is not None)


def _decides(node: ast.AST, words: frozenset) -> bool:
    if isinstance(node, ast.Constant):
        return isinstance(node.value, str) and node.value in words
    name = node.id if isinstance(node, ast.Name) else node.attr if isinstance(node, ast.Attribute) else ""
    return bool(FLAGS.match(name))


def python_lines(text: str, words: frozenset) -> set[int]:
    """The numbers of the lines that decide by one of `words` or by a feature."""
    return {node.lineno for condition in _conditions(ast.parse(text))
            for node in ast.walk(condition) if _decides(node, words)}


def brace_lines(text: str, words: frozenset) -> set[int]:
    """The same for C# and TypeScript, read line by line."""
    literal = "|".join(sorted(map(re.escape, words)))
    subject = re.compile(
        rf"""["'](?:{literal})["']|\b(?:Provider|Permissions?|ApprovalMode|AuthMethod|SignInMethod)\.[A-Z]\w*"""
        r"|\b(?i:isgui|needscallerterminal)\b|\b[Ff]eatures\.(?:Contains|includes|has)\b")
    branch = re.compile(r'''==|!=|=>|\?\s|\b(?:if|switch|case|is|when|in)\b|\.(?:Contains|includes|has)\(|["\x27][^"\x27]+["\x27]\s*:|\[[^]]+\]\s*=''')
    return {number for number, line in enumerate(text.splitlines(), 1)
            if not line.lstrip().startswith(("//", "*", "/*")) and subject.search(line) and branch.search(line)}


def found(root: Path, words: frozenset) -> dict[str, list[int]]:
    """The deciding lines of every hand-written SDK file that has any."""
    result = {}
    for path in sorted(file for pattern in SOURCES for file in root.glob(pattern)):
        relative = path.relative_to(root).as_posix()
        if code_size.BUILT_OR_TEST.search(relative) or "/build/" in relative or not path.is_file():
            continue
        text = path.read_text("utf-8-sig")
        if not code_size.generated(text):
            measure = python_lines if path.suffix == ".py" else brace_lines
            if lines := measure(text, words):
                result[relative] = sorted(lines)
    return result


def check(root: Path, listed: dict[str, int]) -> list[str]:
    """Explain every file whose count differs from its exception."""
    measured = found(root, vocabulary())
    problems = []
    for name in sorted({*measured, *listed}):
        lines, allowed = measured.get(name, []), listed.get(name, 0)
        where = ", ".join(map(str, lines))
        if len(lines) > allowed:
            problems.extend(f"{name}:{line}: {RULE}" for line in lines)
        elif len(lines) < allowed:
            problems.append(f"{name}: {len(lines)} deciding lines, {allowed} listed, lower the entry")
    return problems


def main(argv: list[str] | None = None) -> int:
    """Check the SDK sources and return a CLI exit code."""
    parser = code_size.package.ArgumentParser(prog="sdk_rules.py")
    parser.summary = __doc__
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check", help="fail when a file decides more or less than its listed exception")
    parser.parse_args(argv)
    listed = json.loads(Path(__file__).with_name("sdk_rules.json").read_text("utf-8"))
    problems = check(ROOT, listed)
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
