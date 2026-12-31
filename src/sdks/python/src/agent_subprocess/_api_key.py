"""The API key an application hands to a run."""

from collections.abc import Callable

from ._protocol_tables import INPUT_MESSAGES


class ApiKeyAuth:
    """Sign a run in with an API key instead of the signed-in plan.

    `key` is the key or a callable that returns it. A callable is asked once for each call that starts a run,
    before the core starts. The key has no text form here: `repr` shows none and pickling is refused.
    """

    __slots__ = ("_key",)

    def __init__(self, key: str | Callable[[], str]) -> None:
        if not (isinstance(key, str) or callable(key)):
            raise TypeError(INPUT_MESSAGES["api_key"])
        self._key = key

    def __repr__(self) -> str:
        return "ApiKeyAuth()"

    def __reduce__(self):
        raise TypeError(INPUT_MESSAGES["api_key_pickle"])

    def __copy__(self) -> "ApiKeyAuth":
        return self

    def __deepcopy__(self, memo: object) -> "ApiKeyAuth":
        return self

    def _forget(self) -> None:
        """Nothing: the application's own object keeps its key."""

    def _resolved(self) -> "ApiKeyAuth | None":
        """This auth with the key itself, for one call; None where there is no text to take.

        What a callable raises may name the key, so it is dropped.
        """
        try:
            key = self._key() if callable(self._key) else self._key
        except Exception:
            return None
        return _CallKey(str.__str__(key)) if isinstance(key, str) else None


class _CallKey(ApiKeyAuth):
    """The key of one call. Everything of the call holds this one object, so
    emptying it takes the key out of all of them."""

    __slots__ = ()

    def _forget(self) -> None:
        self._key = ""
