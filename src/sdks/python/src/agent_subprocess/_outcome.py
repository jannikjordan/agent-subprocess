"""The one check every operation result passes."""


def outcome_holds(success: bool, error: object, promised: bool = True) -> bool:
    """Whether no contradiction can read as a success: a success has no error and
    all its public result promises, and every other outcome has an error."""
    return error is None and promised if success else error is not None
