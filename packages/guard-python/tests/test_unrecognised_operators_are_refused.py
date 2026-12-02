"""A rule whose operator the DSL does not know must be REFUSED, not accepted.

2026-11-14 (queue P2.4), found while writing a test rule for P2.2. Of five
plausible spellings of equality, only `eq` worked:

    is      blocked=False      equals  blocked=False
    ==      blocked=False      =       blocked=False
    eq      blocked=True

Two distinct defects produced that:

1. `is`, `==` and `=` are not operators, so the parser swallowed the whole
   condition into ONE VARIABLE NAME -- `{'type':'var','name':"environment is
   'production'"}`. No error. Accepted, stored, returned by `list_rules()`,
   never fires.

2. `equals` was worse: the parser used `clean.find(f" {op}")`, which matched
   " eq" INSIDE " equals", producing a compare whose literal was
   `"uals 'production"`. The repo's own rule -- whole tokens, never
   substrings -- applied to the product rather than to a guard.

THE CLASS: a rule the engine cannot act on, accepted in silence. This is the
fourth route to it; `_parse_or_raise` already refuses a dropped rule, an
unknown action and a bad regex for the same reason.
"""
import warnings

import pytest

from savants_guard import create_guard
from savants_guard.parser import parse_rule


BROKEN_EQUALITY = ["is", "equals", "==", "="]


def _quiet(dsl):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        return create_guard([dsl])


@pytest.mark.parametrize("op", BROKEN_EQUALITY)
def test_an_unrecognised_equality_operator_is_refused(op):
    """Each of these was accepted and silently never fired."""
    with pytest.raises(ValueError) as err:
        _quiet(f"when environment {op} 'production' then block")
    msg = str(err.value)
    assert "eq" in msg, f"the error must name the operator that works: {msg}"
    assert dsl_fragment(op) in msg or "does not recognise" in msg, msg


def dsl_fragment(op):
    return f"{op} 'production'"


def test_the_working_equality_operator_still_fires():
    """The fix must not break the one spelling that worked."""
    g = _quiet("when environment eq 'production' then block")
    assert g.check({"environment": "production"}).blocked is True


@pytest.mark.parametrize(
    "op",
    ["eq", "neq", "gt", "gte", "lt", "lte", "contains", "not_contains",
     "starts_with", "ends_with", "matches", "in", "not_in"],
)
def test_every_binary_operator_the_dsl_supports_still_parses(op):
    """A rejection that refuses real operators is worse than the defect."""
    _quiet(f"when field {op} 'x' then block")


@pytest.mark.parametrize("op", ["is_empty", "is_true", "is_false", "is_not_empty"])
def test_the_unary_operators_still_parse(op):
    """These take NO value, so they terminate the condition.

    My first boundary fix required whitespace AFTER the operator and broke all
    four -- caught by the pre-existing suite (test_deploy_safety and
    test_an_absence_testing_operator_does_not_warn_on_a_missing_key). That is
    the blast radius P2.4 was deferred for, and it was real.
    """
    _quiet(f"when api_key {op} then block")


def test_a_bare_boolean_field_is_still_legitimate():
    """The discriminator must not reject every bare variable.

    `when dry_run then allow` is a real shape that fires on a truthy field.
    What cannot be legitimate is a variable NAME containing whitespace or a
    quote, because no context key is spelled that way -- the parser only
    produces one by swallowing an operator it did not know.
    """
    g = _quiet("when is_production then block")
    assert g.check({"is_production": True}).blocked is True
    node = parse_rule("when dry_run then allow").condition
    assert node == {"type": "var", "name": "dry_run"}


def test_the_substring_match_is_gone():
    """`equals` must not be read as `eq` plus leftovers."""
    node = parse_rule("when environment equals 'production' then block").condition
    assert node.get("type") != "compare" or node["right"]["value"] != "uals 'production", (
        "the parser matched 'eq' inside 'equals' again"
    )


def test_a_bad_operator_inside_a_compound_rule_is_also_refused():
    """A compound rule hides the broken half: the `and` branch still parses,
    so a guard built from it looks healthy while one clause can never fire."""
    with pytest.raises(ValueError):
        _quiet(
            "when action contains 'delete' and environment is 'production' "
            "then block"
        )
