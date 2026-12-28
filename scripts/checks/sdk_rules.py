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
from functools import lru_cache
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
    return frozenset().union(*groups())


@lru_cache(maxsize=1)
def groups() -> list[set[str]]:
    """Protocol value groups eligible as lookup keys."""
    tables = generator.tables()
    query = json.loads((ROOT / "src/protocol/schema/feature-status.schema.json").read_text())
    permissions = query["$defs"]["run_query"]["properties"]["permissions"]["enum"]
    return [set(tables[name]) for name in ("PROVIDERS", "APPROVAL_MODES", "AUTH_METHODS",
            "AUTH_SOURCES", "AUTH_FEATURES", "NATIVE_TOOL_NAMES")] + [set(permissions),
            set(tables["RUN_MODE"]["labels"]["retention"])]


def strings(value):
    """Collect strings from nested generated values."""
    if isinstance(value, str):
        return {value}
    if isinstance(value, dict):
        return set().union(*(strings(item) for pair in value.items() for item in pair))
    if isinstance(value, (tuple, list, set, frozenset)):
        return set().union(*(strings(item) for item in value))
    return set()


@lru_cache(maxsize=1)
def constants() -> dict[str, set[str]]:
    """Read literal generated tables without executing the SDK."""
    path = ROOT / "src/sdks/python/src/agent_subprocess/_protocol_tables.py"
    result = {}
    for node in ast.parse(path.read_text()).body:
        if not isinstance(node, ast.Assign) or len(node.targets) != 1 or not isinstance(node.targets[0], ast.Name):
            continue
        value = node.value
        if isinstance(value, ast.Call) and isinstance(value.func, ast.Name) and value.func.id == "frozenset" and len(value.args) == 1:
            value = value.args[0]
        try:
            result[node.targets[0].id] = strings(ast.literal_eval(value))
        except (ValueError, TypeError):
            continue
    return result


def constant_decision(node: ast.AST, words: frozenset) -> bool:
    """Recognize generated constants except complete-set membership validation."""
    if not isinstance(node, ast.Attribute) or not isinstance(node.value, ast.Name) or node.value.id not in {"tables", "_protocol_tables"}:
        return False
    values = constants().get(node.attr, set())
    return bool(values & words)


def validation(node: ast.AST) -> bool:
    """Allow membership tests against a complete public value group."""
    if not isinstance(node, ast.Compare) or len(node.ops) != 1 or not isinstance(node.ops[0], (ast.In, ast.NotIn)):
        return False
    target = node.comparators[0]
    return isinstance(target, ast.Attribute) and constants().get(target.attr, set()) in groups()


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
            keys = [key.value for key in node.keys if isinstance(key, ast.Constant) and isinstance(key.value, str)]
            if keys and len(keys) == len(node.keys) and any(set(keys) <= group for group in groups()):
                yield from node.keys


def _decides(node: ast.AST, words: frozenset) -> bool:
    if isinstance(node, ast.Constant):
        return isinstance(node.value, str) and node.value in words
    name = node.id if isinstance(node, ast.Name) else node.attr if isinstance(node, ast.Attribute) else ""
    return bool(FLAGS.match(name))


def python_lines(text: str, words: frozenset) -> set[int]:
    """The numbers of the lines that decide by one of `words` or by a feature."""
    lines = set()
    for condition in _conditions(ast.parse(text)):
        if validation(condition) or (isinstance(condition, ast.Compare) and validation(condition)):
            continue
        names = {node.id for node in ast.walk(condition) if isinstance(node, ast.Name)}
        attrs = {node.attr for node in ast.walk(condition) if isinstance(node, ast.Attribute)}
        if names & {"hello", "negotiated", "REQUIRED_FEATURES"} or "REQUIRED_FEATURES" in attrs:
            continue
        for node in ast.walk(condition):
            if _decides(node, words) or (constant_decision(node, words) and not any(
                validation(parent) and node in ast.walk(parent) for parent in ast.walk(condition))):
                lines.add(node.lineno)
    return lines


def brace_lines(text: str, words: frozenset) -> set[int]:
    """The same for C# and TypeScript, read line by line."""
    literal = "|".join(sorted(map(re.escape, words)))
    table_names = "|".join(map(re.escape, (name for name, value in constants().items() if value & words)))
    subject = re.compile(
        rf"""["'](?:{literal})["']|\b(?:tables|ProtocolTables)\.(?:{table_names})\b|\b(?:Provider|Permissions?|ApprovalMode|AuthMethod|SignInMethod)\.[A-Z]\w*"""
        r"|\b(?i:isgui|needscallerterminal)\b|\b[Ff]eatures\.(?:Contains|includes|has)\b")
    branch = re.compile(r'''==|!=|=>|\?\s|\b(?:if|switch|case|is|when|in)\b|\.(?:Contains|includes|has)\(|["\x27][^"\x27]+["\x27]\s*:|\[[^]]+\]\s*=''')
    return {number for number, line in enumerate(text.splitlines(), 1)
            if not line.lstrip().startswith(("//", "*", "/*")) and not re.search(r"\b(?:hello|negotiated|REQUIRED_FEATURES)\b", line) and subject.search(line) and branch.search(line)}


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
