"""Runtime rule removal — the hole two independent agents reported.

2026-10-30. `remove_rule` and `clear_rules` did not exist. Nothing documented
that removal was unsupported, and because `list_rules()` returns a detached
copy, the obvious attempt

    guard.list_rules().remove("when ... then block")

mutated a throwaway list and SUCCEEDED while the rule stayed enforced. Only
`del guard._rules[i]` worked, which is private. A caller who believes a rule is
disabled and is wrong is worse off than one who gets an AttributeError.

Two agents flagged it on consecutive runs; the second voted FAIL over it while
its own evidence said add_rule/list_rules/get_log all worked.
"""
from __future__ import annotations

import warnings

import pytest

from savants_guard import create_guard

RULE = "when action contains 'delete' then block"
OTHER = "when action contains 'drop' then block"


def test_removing_a_rule_stops_it_being_enforced() -> None:
    """The point of the API: enforcement must actually change."""
    g = create_guard([RULE])
    assert g.check({"action": "delete_db"}).blocked is True

    assert g.remove_rule(RULE) is True
    r = g.check({"action": "delete_db"})
    assert r.blocked is False
    assert r.allowed is True, "with no matching rule the result is a clean allow"


def test_removing_an_absent_rule_is_false_not_an_error() -> None:
    """Idempotent by design, so teardown code need not guard the call."""
    g = create_guard([RULE])
    assert g.remove_rule("when action contains 'nope' then block") is False
    assert g.list_rules() == [RULE], "an absent removal must not disturb the set"


def test_removal_leaves_the_other_rules_alone() -> None:
    g = create_guard([RULE, OTHER])
    g.remove_rule(RULE)
    assert g.list_rules() == [OTHER]
    assert g.check({"action": "drop_table"}).blocked is True


def test_removal_matches_the_string_list_rules_returns() -> None:
    """The contract a caller can actually rely on: round-trip through
    list_rules(). Anything fuzzier would eventually remove a security rule the
    caller did not mean."""
    g = create_guard([RULE, OTHER])
    for dsl in list(g.list_rules()):
        assert g.remove_rule(dsl) is True, f"list_rules() gave {dsl!r} and it did not match"
    assert g.list_rules() == []


def test_list_rules_is_a_copy_and_mutating_it_changes_nothing() -> None:
    """The trap itself, pinned. This is what made the missing API dangerous
    rather than merely absent."""
    g = create_guard([RULE])
    g.list_rules().remove(RULE)          # appears to work
    assert g.list_rules() == [RULE], "list_rules() must keep returning a copy"
    assert g.check({"action": "delete_db"}).blocked is True, (
        "mutating the copy must NOT disable enforcement"
    )


def test_clear_rules_returns_the_count_and_warns() -> None:
    """Clearing leaves a guard that allows everything. That is legitimate and
    must never be silent."""
    g = create_guard([RULE, OTHER])
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        n = g.clear_rules()
    assert n == 2
    assert g.list_rules() == []
    assert any(w.category is RuntimeWarning for w in caught), (
        "clear_rules() must warn: the guard now allows everything"
    )
    assert any("allows everything" in str(w.message) for w in caught)


def test_clear_rules_on_an_empty_guard_is_quiet() -> None:
    """Nothing was guarded before, so nothing changed — no warning."""
    g = create_guard([])
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        assert g.clear_rules() == 0
    assert not [w for w in caught if w.category is RuntimeWarning]


def test_a_cleared_guard_allows_what_it_used_to_block() -> None:
    g = create_guard([RULE])
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        g.clear_rules()
    assert g.check({"action": "delete_db"}).allowed is True


def test_add_after_remove_works_and_is_enforced() -> None:
    """Removal must not leave the guard in a state that rejects new rules."""
    g = create_guard([RULE])
    g.remove_rule(RULE)
    g.add_rule(OTHER)
    assert g.list_rules() == [OTHER]
    assert g.check({"action": "drop_table"}).blocked is True


def test_removal_preserves_the_log() -> None:
    """Rules change; the audit trail of what was already decided does not."""
    g = create_guard([RULE])
    g.check({"action": "delete_db"})
    before = len(g.get_log())
    assert before > 0
    g.remove_rule(RULE)
    assert len(g.get_log()) == before, "removing a rule must not erase history"


@pytest.mark.parametrize("method", ["remove_rule", "clear_rules"])
def test_the_api_exists_at_all(method: str) -> None:
    """Both agents' first probe was hasattr(). Keep it true."""
    assert hasattr(create_guard([]), method), f"Guard.{method} is missing"
