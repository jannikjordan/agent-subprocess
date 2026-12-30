"""Keep the SDKs wrappers: no hand-written code of an SDK may branch on a provider,
permission, mode, sign-in method or CLI feature. The decision belongs in src/core/.

sdk_rules.json, beside this script, lists the lines that do so today as a count
per file. The counts may only shrink, down to an empty list. Generated files and
test code are not read. A line counts when its condition or comparison names one of
the protocol's own values or asks for a feature; in Python, asking a generated table
whether it holds a value of the SDK's own is no decision. C# and TypeScript are read
line by line, not parsed. The check guides reviewers and people who cooperate.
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
# The names the SDKs give a frame of the core and its parts.
FRAMES = frozenset({"frame", "raw", "data", "result", "row", "entry", "error", "record"})
FLAGS = re.compile(r"(?i)^(_?is_?gui|needs_?caller_?terminal|(hello_?)?features|\w*_FEATURE)$")


def vocabulary() -> frozenset[str]:
    """The providers, permissions, modes, policies, sign-in methods and features, from the protocol."""
    return frozenset().union(*groups())


@lru_cache(maxsize=1)
def groups() -> list[set[str]]:
    """Protocol value groups eligible as lookup keys."""
    tables = generator.tables()
    query, common, run = (json.loads((ROOT / f"src/protocol/schema/{name}.schema.json").read_text())
                          for name in ("feature-status", "common", "run"))
    permissions = query["$defs"]["run_query"]["properties"]["permissions"]["enum"]
    return [set(tables[name]) for name in ("PROVIDERS", "APPROVAL_MODES", "AUTH_METHODS",
            "AUTH_SOURCES", "AUTH_FEATURES", "NATIVE_TOOL_NAMES")] + [set(permissions),
            set(tables["RUN_MODE"]["labels"]["retention"]), set(run["x-approval-policy"]["values"]),
            set(common["x-discovery-features"])]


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
def literals() -> dict:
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
            result[node.targets[0].id] = ast.literal_eval(value)
        except (ValueError, TypeError):
            continue
    return result


@lru_cache(maxsize=1)
def constants() -> dict[str, set[str]]:
    """The strings each generated table holds."""
    return {name: strings(value) for name, value in literals().items()}


# A module bound to this name, not one of its constants.
MODULE = "*"


def imported(tree: ast.AST) -> dict[str, str]:
    """What a module's local names are bound to: a generated constant, or their module."""
    names = dict.fromkeys(("tables", "_protocol_tables"), MODULE)
    for node in ast.walk(tree):
        if not isinstance(node, (ast.Import, ast.ImportFrom)):
            continue
        for alias in node.names:
            if alias.name.split(".")[-1] == "_protocol_tables":
                names[alias.asname or alias.name] = MODULE
            elif isinstance(node, ast.ImportFrom) and (node.module or "").endswith("_protocol_tables"):
                names[alias.asname or alias.name] = alias.name
    return names


def constant_name(node: ast.AST, names: dict[str, str]) -> str:
    """The generated constant `node` reads, or nothing."""
    if isinstance(node, ast.Name):
        found = names.get(node.id, "")
        return "" if found == MODULE else found
    if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and names.get(node.value.id) == MODULE:
        return node.attr
    return ""


def constant_decision(node: ast.AST, words: frozenset, names: dict[str, str]) -> bool:
    """Recognize generated constants that hold one of `words`."""
    return bool(constants().get(constant_name(node, names), set()) & words)


def is_container(value: object) -> bool:
    return isinstance(value, (tuple, list, set, frozenset, dict))


def own(node: ast.AST, names: dict[str, str]) -> bool:
    """Whether `node` is a value of the SDK's own: no literal and no generated constant."""
    return not any(isinstance(part, ast.Constant) or constant_name(part, names) for part in ast.walk(node))


def container(node: ast.AST, names: dict[str, str]) -> bool:
    """Whether `node` reads a generated collection: a table, or the collection a table holds
    under a value of the SDK's own."""
    if name := constant_name(node, names):
        return is_container(literals().get(name))
    if isinstance(node, ast.Subscript):
        table, key, defaults = node.value, node.slice, []
    elif isinstance(node, ast.Call) and getattr(node.func, "attr", "") == "get" and node.args and not node.keywords:
        table, key, defaults = node.func.value, node.args[0], node.args[1:]
    elif isinstance(node, ast.Call) and getattr(node.func, "id", "") == "tuple" and len(node.args) == 1:
        return container(node.args[0], names)
    else:
        return False
    entries = literals().get(constant_name(table, names))
    return (isinstance(entries, dict) and all(map(is_container, entries.values())) and own(key, names)
            and all(container(default, names) for default in defaults))


def lookup(node: ast.AST, names: dict[str, str]) -> bool:
    """A test whether a generated collection holds a value of the SDK's own. The table holds
    the decision."""
    return (isinstance(node, ast.Compare) and len(node.ops) == 1 and isinstance(node.ops[0], (ast.In, ast.NotIn))
            and own(node.left, names) and container(node.comparators[0], names))


def reads_frame(node: ast.AST) -> bool:
    """Whether `node` is a frame the core sent, or a member read from one."""
    if isinstance(node, ast.Subscript):
        return reads_frame(node.value)
    name = node.id if isinstance(node, ast.Name) else getattr(node, "attr", "")
    return name in FRAMES


def not_values(node: ast.AST) -> list[ast.AST]:
    """The expressions inside `node` whose strings name a member or a kind of event,
    which decides nothing."""
    if isinstance(node, ast.Subscript):
        return [node.slice] if reads_frame(node.value) else []
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.BitAnd):
        return [node.right] if "keys" in ast.dump(node.left) else []
    if not isinstance(node, ast.Compare):
        return []
    subject = node.left
    if isinstance(subject, ast.Subscript):
        subject = subject.slice
    elif isinstance(subject, ast.Call) and getattr(subject.func, "attr", "") == "get" and subject.args:
        subject = subject.args[0]
    name = subject.value if isinstance(subject, ast.Constant) else getattr(subject, "attr", getattr(subject, "id", ""))
    return node.comparators if name == "kind" else []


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
            # Features also name frame members, so their keys alone are no lookup by value.
            if keys and len(keys) == len(node.keys) and any(set(keys) <= group for group in groups()[:-1]):
                yield from node.keys


def _decides(node: ast.AST, words: frozenset) -> bool:
    if isinstance(node, ast.Constant):
        return isinstance(node.value, str) and node.value in words
    name = node.id if isinstance(node, ast.Name) else node.attr if isinstance(node, ast.Attribute) else ""
    return bool(FLAGS.match(name))


def python_lines(text: str, words: frozenset) -> set[int]:
    """The numbers of the lines that decide by one of `words` or by a feature."""
    lines = set()
    tree = ast.parse(text)
    local = imported(tree)
    for condition in _conditions(tree):
        skipped = {id(node) for parent in ast.walk(condition) for part in not_values(parent)
                   for node in ast.walk(part) if isinstance(node, ast.Constant)}
        names = {node.id for node in ast.walk(condition) if isinstance(node, ast.Name)}
        attrs = {node.attr for node in ast.walk(condition) if isinstance(node, ast.Attribute)}
        if names & {"hello", "negotiated", "REQUIRED_FEATURES"} or "REQUIRED_FEATURES" in attrs:
            continue
        for node in ast.walk(condition):
            if id(node) in skipped:
                continue
            if _decides(node, words) or (constant_decision(node, words, local) and not any(
                lookup(parent, local) and node in ast.walk(parent.comparators[0])
                for parent in ast.walk(condition))):
                lines.add(node.lineno)
    return lines


@lru_cache(maxsize=1)
def csharp_names() -> dict[str, str]:
    """The value behind every constant of the generated C# tables, as `Class.Name`."""
    result, owner = {}, ""
    for line in (ROOT / "src/sdks/csharp/AgentSubprocess/Generated/Tables.g.cs").read_text("utf-8-sig").splitlines():
        if found_class := re.search(r"\bclass (\w+)", line):
            owner = found_class.group(1)
        elif constant := re.search(r'\bconst string (\w+) = "([^"]*)"', line):
            result[f"{owner}.{constant.group(1)}"] = constant.group(2)
    return result


def brace_lines(text: str, words: frozenset) -> set[int]:
    """The same for C# and TypeScript, read line by line."""
    literal = "|".join(sorted(map(re.escape, words)))
    table_names = "|".join(map(re.escape, (name for name, value in constants().items() if value & words)))
    members = "|".join(re.escape(name) for name, value in csharp_names().items() if value in words)
    subject = re.compile(
        rf"""\b(?:{members})\b|["'](?:{literal})["']|\b(?:tables|ProtocolTables)\.(?:{table_names})\b|\b(?:Provider|Permissions?|ApprovalMode|AuthMethod|SignInMethod)\.[A-Z]\w*"""
        r"|\b(?i:isgui|needscallerterminal)\b|\b[Ff]eatures\.(?:Contains|includes|has)\b")
    kind = re.compile(r"""(?i)\bkind\b["'\]]*\s*(?:==|!=|===|!==|is\b)\s*["'][^"']*["']""")
    branch = re.compile(r'''==|!=|=>|\?\s|\b(?:if|switch|case|is|when|in)\b|\.(?:Contains|includes|has)\(|["\x27][^"\x27]+["\x27]\s*:|\[[^]]+\]\s*=''')
    return {number for number, line in enumerate(text.splitlines(), 1)
            if not line.lstrip().startswith(("//", "*", "/*")) and not re.search(r"\b(?:hello|negotiated|REQUIRED_FEATURES)\b", line) and subject.search(kind.sub("", line)) and branch.search(line)}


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
