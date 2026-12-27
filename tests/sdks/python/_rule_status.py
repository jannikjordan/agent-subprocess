"""`feature_status` asked of hand-built values and of inventories of each CLI variant."""

import asyncio
from concurrent.futures import ThreadPoolExecutor
from operator import attrgetter

from _rule_replay import WORKERS
from _rule_public import reduce
from _rule_selection import SKIPPED
from _rule_values import CASES, PROVIDERS, executables
from agent_subprocess import Client, ProviderInfo

# Inventories at once; more of them miss the core's deadlines on a slow machine,
# which then reports no version.
_INVENTORIES = 2
_PROBE_SECONDS = 120
STATUS_FIELDS = ("name", "available", "code", "message", "minimum_version", "deferred_checks",
                  "reason", "remedy", "live_verified", "eligible_native_tools")
_STATUS_ROW = attrgetter(*STATUS_FIELDS)


class StatusQueries:
    """The status section of a `Recorder`, which numbers and scrubs the answers."""

    async def status(self) -> dict:
        """Every query on hand-built values and on inventories of each CLI variant."""
        infos = {"hand_built": [ProviderInfo(provider) for provider in PROVIDERS]}

        # Too many probes at once miss the core's deadlines on a slow machine,
        # which then reports no version.
        probes = asyncio.Semaphore(_INVENTORIES)

        async def inventories(name, cli):
            client = Client(executables=executables(self.root, self.fake, cli, f"inventory-{name}"))
            for operation in CASES["inventories"]:
                options = {"include_models": True} if operation == "models" else {"operation": operation}
                options["deadline_seconds"] = _PROBE_SECONDS
                async with probes:
                    infos[f"{name}/{operation}"] = await client.list_providers(**options)

        await asyncio.gather(*(inventories(name, cli) for name, cli in CASES["clis"].items()))
        result = {}
        for inventory, pair in sorted(infos.items()):
            for info in pair:
                key = f"{info.provider}/{inventory}"
                result[key] = self._queries(info, inventory)
                result[key]["info"] = {"": self.outcomes.number(reduce(self, info))}
        result["listing"] = {"bad": await self._listing()}
        return result

    async def _listing(self) -> dict:
        """The refusals of `list_providers` and of a client's overrides."""
        found = {}
        for index, chosen in enumerate(CASES["listing"]):
            options = dict(chosen)
            try:
                client = Client(executables=options.pop("executables", None))
                answer = [reduce(self, info) for info in await client.list_providers(**options)]
            except Exception as error:
                answer = self.failure(error)
            found[str(index)] = self.outcomes.number(answer)
        return found

    def _queries(self, info, inventory: str) -> dict:
        named = {f"status {info.provider}/{inventory} {group} {name}": (group, name, query)
                 for group, name, query in _queries(info, inventory)}
        numbers = self.status_outcomes(info, {case: query for case, (_, _, query) in named.items()})
        grouped: dict = {}
        for case, (group, name, _) in named.items():
            grouped.setdefault(group, {})[name] = numbers[case]
        return grouped

    def _row(self, row: tuple) -> int:
        """The number of one status row. The same rows recur many thousand
        times, so each is scrubbed once."""
        number = self._rows.get(row)
        if number is None:
            number = self._rows[row] = self.statuses.number(self.scrub(row))
        return number

    def status_outcomes(self, info, queries: dict) -> dict:
        """{case: the number of the answer} of one `feature_status` call per case
        the selection asks."""
        def ask(query: dict):
            try:
                return info.feature_status(**query)
            except Exception as error:
                return error

        asked = [case for case in queries if self.selection.asks(case)]
        numbers = dict.fromkeys(queries, self.outcomes.number(SKIPPED))
        with ThreadPoolExecutor(WORKERS) as pool:
            # Numbered in the order of the cases, whichever answer came first.
            for case, rows in zip(asked, pool.map(ask, [queries[case] for case in asked])):
                numbers[case] = self.outcomes.number(
                    self.failure(rows) if isinstance(rows, Exception)
                    else [self._row(_STATUS_ROW(row)) for row in rows])
        return numbers


def _depth(inventory: str) -> str:
    """How much to ask one inventory: facts of the current CLI get every query, the
    others the queries whose answer their facts can change."""
    if inventory in ("current/run", "current/interactive"):
        return "full"
    if inventory in ("hand_built", "current/models"):
        return "grid"
    return "brief"


def _queries(info, inventory: str):
    """(group, key inside it, keyword arguments) of each query."""
    depth = _depth(inventory)
    table = CASES["queries"]
    registry = table["features"]
    tools = table["tools"]
    grid = table["operation"]
    # A brief inventory is asked for the defaults only.
    permissions_list, sessions, resumes = grid["permissions"], grid["session"], grid["resume"]
    modes = ("ask", *table["approval_modes"])
    if depth == "brief":
        resumes, modes = [False], ("ask",)
    if depth != "brief":
        yield from _legacy_queries(info)
    for operation in ("run", "interactive"):
        if depth == "brief":
            # A run's default session is the ephemeral one. An inventory without
            # facts for this operation gives one answer for every profile.
            sessions = [None] if operation == "run" else [None, "ephemeral"]
            permissions_list = grid["permissions"] if inventory.endswith(f"/{operation}") else table["pair_permissions"]
        for permissions in permissions_list:
            for session in sessions:
                for resume in resumes:
                    if resume and session != "persistent" and not (operation == "interactive" and session is None):
                        continue
                    base = dict(operation=operation, permissions=permissions, session=session, resume=resume)
                    group = f"{operation}|{permissions}|{session}|{resume}"
                    for mode in modes:
                        yield f"{group}|{mode}", "", dict(base, approval_mode=mode)
                    for name in registry:
                        yield f"{group}|ask", name, dict(base, selected=(name,))
                    for tool in tools:
                        yield f"{group}|tools", tool, dict(base, native_tools=(tool,))
        for permissions in table["pair_permissions"]:
            yield from _tool_queries(operation, permissions)
        if depth == "full":
            yield from _combined_queries(operation, registry, tools)
    yield "auth", "", dict(operation="auth")
    for index, query in enumerate(table["bad"]):
        yield "bad", str(index), {name: tuple(item["$tuple"]) if isinstance(item, dict) else item
                                  for name, item in query.items()}


def _legacy_queries(info):
    """The old form without an operation."""
    table = CASES["queries"]["legacy"]
    names = [row.name for row in info.feature_status()]
    selections = [(), *((name,) for name in names), *((first, second) for first in names for second in names if first < second)]
    for permissions in table["permissions"]:
        for session in table["session"]:
            for resume in table["resume"]:
                for selected in selections:
                    yield (f"legacy|{permissions}|{session}|{resume}", ",".join(selected),
                           dict(permissions=permissions, session=session, resume=resume, selected=selected))


def _tool_queries(operation: str, permissions: str):
    """Two tools at once and images as templates for generation."""
    base = dict(operation=operation, permissions=permissions)
    group = f"{operation}|{permissions}|tool_pairs"
    yield group, "web_search+web_fetch", dict(base, native_tools=("web_search", "web_fetch"))
    yield group, "image_generation,image_input", dict(
        base, selected=("image_input",), native_tools=("image_generation",))


def _combined_queries(operation: str, registry, tools):
    """Two settings at once: features in pairs, each feature with each native tool."""
    for permissions in CASES["queries"]["pair_permissions"]:
        base = dict(operation=operation, permissions=permissions)
        group = f"{operation}|{permissions}|defaults"
        for tool in tools:
            for name in registry:
                yield group, f"{name}/{tool}", dict(base, selected=(name,), native_tools=(tool,))
        for index, first in enumerate(registry):
            for second in registry[index + 1:]:
                yield group, f"{first},{second}", dict(base, selected=(first, second))
