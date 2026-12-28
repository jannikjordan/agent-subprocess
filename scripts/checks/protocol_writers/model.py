"""The protocol frames described without any language; each writer only spells them.

A `Check` is a named test of one value with its arguments. A `Field` is one member
of an object, a `Table` the members of an object with the constraints that hold
across them, and the other shapes say what a value holds inside.

How a reader judges a value; `tests/sdks/python/_description.py` does exactly this
and is compared with the protocol schemas.

- Numbers are exact: no rounding, an unsigned 64-bit count stays whole. A whole or
  integer value is mathematical (1.0 and 1e0 are 1); a token is one written without
  fraction or exponent. A boolean is never a number.
- Text lengths count Unicode scalars, not UTF-16 units. A pattern matches the whole
  text (`\\A` and `\\z`), except the one of `lacking`, which is searched for.
- Values are equal as JSON: 1 equals 1.0, 1 does not equal true.
- A table admits an object only. Each member of `head` and `members` is checked;
  a required one must be there. A closed table refuses every other member, an open
  one ignores it, and no rule of it sees an ignored member, at any depth.
- So numbers are read from the raw JSON: a double loses both the token form and digits.
- A member written twice is refused where its field is `unique` or holds a `Payload`,
  anywhere inside a `Payload`, and for `type`; elsewhere the last one counts.
- A member passes its check and then what it holds `inner`; null holds nothing.
- Every rule must hold.

What the description leaves to later steps or says more strictly than the schema:

- A time (`resets_at`) is any string here; the SDK parses it where it uses it.
- `operation_facts_v1` and `feature_checks` of an inventory entry have no shape: a reader
  hands them back to the core as it got them, and the core judges them. It reads three
  things of them: `install_cli`, judged by `INSTALLER_AVAILABILITY` of the entry's provider;
  which members are there for the operation asked (`INVENTORY_OPERATION_FACTS`); and an
  `auth.reason` that is the public code of the entry's error (`PUBLIC_AUTH_REASONS`).
- `tool`, `remedy` and `reason` of a session error come together as the schema says. The
  Python SDK checks only that the reason fits the code; CS1 confirms what the core sends
  before it refuses a lone member.
- A model sent as written (`model_literal` false) may answer with the errors of a family
  only from a core that implements the check: `x-literal-model` says which.
"""

from dataclasses import dataclass, field


@dataclass(frozen=True)
class Check:
    """The test `kind` of one value. A None, False or zero argument is left unset.

    `is_protocol_token` is an integer token; `whole` without a most is bounded by the
    unsigned 64-bit maximum; `uint` wants a token; `number` any number; `equals` JSON
    equality; `array` distinct items by JSON equality; `content` characters and UTF-8
    bytes; `optional` also admits null. `display_path` is an absolute path without a
    control or bidirectional character, `executable_path` an absolute path without a
    control character, `prompt_text` nonempty text without NUL of at most 1,048,576
    characters and UTF-8 bytes, `text_map` an object of strings, `is_scalar` a string,
    number or boolean.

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
    """The members of an object. A closed one refuses every other member.

    `head` holds the members a reader picks the table by, or an encoder writes itself.
    """

    members: dict
    closed: bool = False
    rules: tuple = ()  # `Rule`s across the members
    head: dict = field(default_factory=dict)  # members the reader picks the table by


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
    """Nested JSON of at most `limit` bytes, written compactly: no spaces, text unescaped
    beyond what JSON needs, each number as its token and a zero as `0`. A `plain` one holds
    number tokens without fraction or exponent only. `shape` says what it holds; without
    one its own reader does."""

    plain: bool
    limit: int
    shape: object = None  # a Table


@dataclass(frozen=True)
class Rule:
    """A condition on one value, as `rules.condition` reads it from a schema.

    A rule about objects, arrays or text holds for a value of another type; only `is`
    asks for the type.

    - `all`, `any`, `one` (exactly one) and `not` combine rules; `if` is
      (condition, then, else).
    - `requires` names members an object has; `member` is (name, rule), and holds
      where the member is absent; `names` is a rule on every member name;
      `max_members` counts them.
    - `items` is a rule every item passes, `contains` one that some item passes (none
      does in an empty array); `prefix` one rule per position, as far as both go;
      `min_items` and `max_items` count them; `distinct` refuses two equal ones.
    - `min_length` counts text; `is` a JSON type (`integer` and `number` as above);
      `in` the values, by JSON equality; `never` refuses every value.
    - `matches` is (Field,): the value passes its check and what it holds inside.
    - `rows` is (member,): an array of at least one object, no two with an equal `member`.

    On an object with arrays among its members, where each item of `source` is an array:
    - `distinct_at` is (source, position): no two items hold an equal value there.
    - `indexes` is (source, position, target): each item holds there a list of numbers,
      each below the length of `target`.
    - `picked_rows` is (source, position, target, member): the items of `target` that
      each of those lists picks pass `rows`.
    """

    kind: str
    args: tuple = ()


@dataclass(frozen=True)
class Variants:
    """One table per value of the member `by`."""

    by: str
    tables: dict


@dataclass(frozen=True)
class Positions:
    """An array of exactly these members, one `Field` per position."""

    fields: tuple
