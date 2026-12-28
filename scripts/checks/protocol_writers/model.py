"""The protocol frames described without any language; each writer only spells them.

A `Check` is a named test of one value with its arguments. A `Field` is one member
of an object, a `Table` the members of an object with the constraints that hold
across them, and the other shapes say what a value holds inside.
"""

from dataclasses import dataclass


@dataclass(frozen=True)
class Check:
    """The test `kind` of one value. A None, False or zero argument is left unset.

    Arguments: `one_of` the values; `matches` and `lacking` a pattern (whole match and
    search; `lacking` after its check); `whole` and `number` (least, most); `uint` (least,
    most); `text` (least, most, pattern); `content` the characters and UTF-8 bytes;
    `array` (each, least, most, unique); `excluding` (check, values); `both` (check,
    check); `optional` the check; `equals` the constant. Every other kind has none.
    """

    kind: str
    args: tuple = ()


@dataclass(frozen=True)
class Field:
    """One member: its check, whether it has to be there, and what it holds inside."""

    check: Check
    required: bool = True
    inner: object = None  # a Table, Items, EveryMember, Payload or True (any JSON)
    unique: bool = False
    unsigned: bool = False


# A member that must not be there.
FORBIDDEN = Field(Check("forbidden"), required=False)


@dataclass(frozen=True)
class Table:
    """The members of an object. A closed one refuses every other member."""

    members: dict
    closed: bool = False
    rules: tuple = ()  # `Rule`s across the members


@dataclass(frozen=True)
class Items:
    """What each item of an array holds: a `Table`, the name of one, or nothing known."""

    each: object = None


@dataclass(frozen=True)
class EveryMember:
    """An object with free member names, which all have `field`."""

    field: Field


@dataclass(frozen=True)
class Payload:
    """Nested JSON within `limit` bytes; `plain` holds no number but whole ones."""

    plain: bool
    limit: int


@dataclass(frozen=True)
class Rule:
    """A condition on one value, as `rules.condition` reads it from a schema.

    `all`, `any`, `one` and `not` combine rules; `if` is (condition, then, else);
    `requires` names members; `member` is (name, rule) and holds where the member is
    absent; `is` a JSON type; `in` the values; `contains` and `items` a rule on the
    items; `min_length` and `max_members` a count; `never` refuses the value;
    `matches` is (Field,) for a value that must pass a whole schema of its own.
    """

    kind: str
    args: tuple = ()


@dataclass(frozen=True)
class Variants:
    """One table per value of the member `by`."""

    by: str
    tables: dict


@dataclass(frozen=True)
class Choices:
    """For each member of a key, the values it takes beside null."""

    rows: tuple
