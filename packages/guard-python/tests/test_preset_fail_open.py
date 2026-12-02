"""The 2026-10-20 fail-open: production_safety() was inert as documented.

A zero-context agent in tests/agent-e2e found it on task 1; it reproduced
against the published 0.4.0 wheel in a clean venv:

    check({"action": "delete_database", "env": "production"})
      -> allowed=True, rule=None

The preset's rules matched only `environment`. The README's one worked
example passed `env`. An unmatched key does not match, so the guard a
customer installed to stop production deletes silently permitted them.

Every test here fails against the pre-fix code. That is the only reason to
keep them.
"""
from __future__ import annotations

import re
import warnings
from pathlib import Path

import pytest

from savants_guard import Guard, business_hours, create_guard, production_safety, spend_limit


# --- 1. the defect itself -------------------------------------------------

def test_production_safety_blocks_with_the_readme_key():
    """`env` is what the README documents; it must block.

    Pre-fix this returned allowed=True, rule=None.
    """
    g = production_safety()
    r = g.check({"action": "delete_database", "env": "production"})
    assert not r.allowed, "env=production must block — the README documents this key"
    assert r.blocked
    assert r.rule and "env" in r.rule


# --- 2. the key that always worked must not regress -----------------------

def test_production_safety_still_blocks_with_the_canonical_key():
    g = production_safety()
    r = g.check({"action": "delete_database", "environment": "production"})
    assert not r.allowed
    assert r.rule and "environment" in r.rule


@pytest.mark.parametrize("verb", ["delete", "terminate", "drop", "remove"])
@pytest.mark.parametrize("key", ["environment", "env"])
def test_every_destructive_verb_blocks_under_both_keys(verb: str, key: str):
    """The alias must cover all four verbs, not just the one that was reported."""
    g = production_safety()
    r = g.check({"action": f"{verb}_the_thing", key: "production"})
    assert not r.allowed, f"{verb} with {key}=production must block"


def test_non_production_is_still_allowed():
    """The fix must not turn the preset into a blanket deny."""
    g = production_safety()
    for key in ("environment", "env"):
        r = g.check({"action": "delete_database", key: "staging"})
        assert r.allowed, f"{key}=staging must stay allowed"
        assert not r.unmatched_context, "keys were present, so this is a real allow"


# --- 3. an unanswerable check must be visible -----------------------------

def test_a_context_matching_no_rule_key_is_flagged_not_silently_allowed():
    """allowed=True must stop meaning two different things.

    A context carrying none of the keys the rules read cannot be evaluated.
    Pre-fix this was indistinguishable from a genuine allow, which is the
    mechanism that let a mis-keyed preset ship.
    """
    g = production_safety()
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        r = g.check({"thing": "delete_everything", "where": "production"})
    assert r.allowed, "still permissive — a guard that blocks unknown traffic gets uninstalled"
    assert r.unmatched_context, "but the caller must be able to tell this was unanswerable"
    assert caught, "and it must warn"
    msg = str(caught[0].message)
    assert "unanswerable" in msg
    assert "environment" in msg, "the warning must name the keys the rules actually read"


def test_a_genuine_allow_is_not_flagged():
    """The flag must not cry wolf: keys present, values safe, no warning."""
    g = production_safety()
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        r = g.check({"action": "read_table", "environment": "production"})
    assert r.allowed
    assert not r.unmatched_context
    assert not caught, "a real allow must stay quiet"


# --- 4. the test whose absence let this ship ------------------------------

PRESETS = {
    "production_safety": production_safety,
    "spend_limit": lambda: spend_limit(100),
    "business_hours": business_hours,
}

README = Path(__file__).resolve().parent.parent / "README.md"


def _documented_checks() -> list[tuple[str, str, bool]]:
    """Every `guard.check({...}).blocked  # True|False` line in the README.

    Returns (preset_name, context_literal, expected_blocked).
    """
    text = README.read_text()
    out: list[tuple[str, str, bool]] = []
    current: str | None = None
    for line in text.splitlines():
        m = re.search(r"guard = (\w+)\(", line)
        if m:
            current = m.group(1)
            continue
        m = re.search(r"guard\.check\((\{.*?\})\)\.blocked\s*#\s*(True|False)", line)
        if m and current:
            out.append((current, m.group(1), m.group(2) == "True"))
    return out


def test_the_readme_has_executable_examples():
    """Guard against the examples silently disappearing."""
    assert len(_documented_checks()) >= 4, (
        "README must keep worked check() examples — their absence is why the "
        "fail-open shipped: code and docs were each correct in isolation and "
        "never checked against each other"
    )


@pytest.mark.parametrize("preset,ctx_literal,expected_blocked", _documented_checks())
def test_readme_examples_behave_as_documented(preset: str, ctx_literal: str, expected_blocked: bool):
    """Run every README example against the preset it is documented under.

    This is the test that prevents recurrence. The fail-open existed because
    nothing executed the documentation.
    """
    assert preset in PRESETS, f"README documents an unknown preset: {preset}"
    ctx = eval(ctx_literal)  # noqa: S307 — a literal dict from our own README
    g = PRESETS[preset]()
    r = g.check(ctx)
    assert r.blocked is expected_blocked, (
        f"README says {preset}.check({ctx_literal}).blocked is {expected_blocked}, "
        f"got {r.blocked}"
    )


# ===========================================================================
# Partial-match fail-open (2026-10-27)
#
# `unmatched_context` required EVERY rule key to be absent, so one supplied
# key silenced it. A caller passing {"action": "delete_database"} against
# "action contains 'delete' AND environment eq 'production'" affirmed half a
# block rule, was silent on the rest, and got a clean allowed=True with no
# flag and no warning — a silent allow on a production delete.
# ===========================================================================


def _check_capturing(guard, context):
    """Run a check and return (result, [warning messages])."""
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        result = guard.check(context)
    return result, [str(w.message) for w in caught]


def test_partial_match_is_flagged_not_silently_allowed():
    """THE REPRO. Action affirms the verb; environment is unanswerable."""
    result, msgs = _check_capturing(production_safety(), {"action": "delete_database"})
    assert result.blocked is False, "the rule genuinely cannot fire without the key"
    assert result.unmatched_context is True, (
        "an undecided block rule is an UNANSWERABLE allow, not a safe one"
    )
    assert result.partial_matches, "the undecided rule must be named"
    assert any(
        "environment" in pm["missing_keys"] or "env" in pm["missing_keys"]
        for pm in result.partial_matches
    ), f"the missing key must be reported: {result.partial_matches}"
    assert msgs, "a silent allow on a production delete must warn"
    assert "undecided" in msgs[0]


def test_a_falsified_rule_with_a_present_key_stays_quiet():
    """The legitimate-allow case the first attempt at this fix regressed on.

    `read_table` falsifies the verb conjunct on data the caller DID supply,
    so the rule is decided and no warning is owed.
    """
    result, msgs = _check_capturing(production_safety(), {"action": "read_table"})
    assert result.blocked is False
    assert result.partial_matches == [], f"nothing is undecided: {result.partial_matches}"
    assert msgs == [], f"a decided allow must be silent, got: {msgs}"


def test_a_fully_answered_staging_allow_stays_quiet():
    """Alias duplication must not manufacture a warning.

    production_safety() expresses "environment or env" as EIGHT rules (4
    verbs x 2 spellings). A caller supplying `environment` leaves all four
    `env` rules permanently undecided BY CONSTRUCTION — measured, not
    assumed. Warning there fires on a correct, complete staging allow.
    """
    for key in ("environment", "env"):
        result, msgs = _check_capturing(
            production_safety(), {"action": "delete_database", key: "staging"}
        )
        assert result.blocked is False
        assert msgs == [], f"{key}=staging is fully answered; got: {msgs}"
        assert result.partial_matches == []


def test_both_key_spellings_still_block_in_production():
    """The 0.5.0 alias fix must survive this change."""
    for key in ("environment", "env"):
        result = production_safety().check({"action": "delete_database", key: "production"})
        assert result.blocked is True, f"{key}=production must block"


def test_an_absence_testing_operator_does_not_warn_on_a_missing_key():
    """`is_empty` is ANSWERABLE when the key is absent — absence is the test.

    Verified: `when api_key is_empty then block` fires on a context with no
    api_key. Treating that conjunct as unanswerable would warn on a rule
    that worked perfectly.
    """
    # First: such a rule FIRES on an absent key, so it never reaches the
    # partial logic at all.
    guard = create_guard(["when api_key is_empty then block"])
    result, _ = _check_capturing(guard, {"action": "deploy"})
    assert result.blocked is True, "is_empty fires on an absent key"

    # The case that actually exercises the operator exclusion: `api_key` is
    # absent but ANSWERABLE by is_empty, while `environment` is genuinely
    # unanswerable. Only `environment` may be reported. Without the exclusion
    # the caller is told to supply api_key, which would make the rule STOP
    # matching — advice that breaks their guard.
    guard = create_guard(
        [
            "when action contains 'delete' and api_key is_empty "
            "and environment eq 'production' then block"
        ]
    )
    result, msgs = _check_capturing(guard, {"action": "delete_thing"})
    assert result.blocked is False
    assert len(result.partial_matches) == 1, result.partial_matches
    assert result.partial_matches[0]["missing_keys"] == ["environment"], (
        "api_key is answerable by is_empty and must NOT be listed as missing: "
        f"{result.partial_matches[0]['missing_keys']}"
    )
    assert msgs, "environment really is unanswerable, so the warning is owed"


def test_an_empty_context_still_reports_the_global_unmatched_case():
    """The pre-existing signal must not be lost."""
    result, msgs = _check_capturing(production_safety(), {})
    assert result.unmatched_context is True
    assert msgs, "a context answering nothing must still warn"


def test_a_risk_derived_key_counts_as_supplied():
    """RiskContext derives keys; a caller who supplies the source has answered.

    `change_size` is computed from `diff`. An earlier draft compared against
    the raw context only and warned on a legitimate allow — caught by
    test_risk.py, not by review.
    """
    from savants_guard import RiskContext
    from savants_guard.parser import parse_rule

    # create_guard() attaches no RiskContext, so `diff` genuinely cannot
    # answer `change_size` there and the warning is CORRECT. The derived-key
    # case only applies when a RiskContext is present — an earlier version of
    # this test asserted silence without one and was simply wrong.
    # Guard takes PARSED rules, not DSL strings (create_guard does the
    # parsing). Passing strings fails at rule.condition, not at the assertion.
    parsed = [parse_rule("when change_size gt 1000000 then block")]
    guard = Guard([r for r in parsed if r], risk_context=RiskContext())
    result, msgs = _check_capturing(guard, {"diff": "small change"})
    assert result.blocked is False
    assert msgs == [], f"with a RiskContext, diff answers change_size; got: {msgs}"


# ===========================================================================
# G6: `then allow` was a silent no-op (2026-10-27)
#
# The README documents "First match wins" and shows
#   "when environment eq 'staging' or environment eq 'development' then allow"
# but `allow` was in neither BLOCKING_ACTIONS nor SOFT_ACTIONS, so a matching
# allow rule did NOTHING and a later block still fired. A customer putting an
# allowlist rule first reasonably believed staging was exempt. It was not.
# ===========================================================================


def test_an_allow_rule_short_circuits_a_later_block():
    """The README's own example must work as the README describes it."""
    guard = create_guard(
        [
            "when environment eq 'staging' then allow",
            "when action contains 'delete' then block",
        ]
    )
    result = guard.check({"action": "delete_db", "environment": "staging"})
    assert result.blocked is False, (
        "an allow rule placed first must exempt staging — first match wins"
    )
    assert result.allowed is True
    assert result.rule is not None, "the allow rule that matched must be named"
    assert "allow" in result.action


def test_rule_order_decides_between_allow_and_block():
    """'First match wins' is only meaningful if order changes the outcome."""
    allow_first = create_guard(
        [
            "when environment eq 'staging' then allow",
            "when action contains 'delete' then block",
        ]
    )
    block_first = create_guard(
        [
            "when action contains 'delete' then block",
            "when environment eq 'staging' then allow",
        ]
    )
    ctx = {"action": "delete_db", "environment": "staging"}
    assert allow_first.check(ctx).blocked is False
    assert block_first.check(ctx).blocked is True, (
        "a block listed first still wins; otherwise order means nothing"
    )


def test_an_allow_rule_that_does_not_match_leaves_the_block_intact():
    """The exemption must be scoped to what it actually matches."""
    guard = create_guard(
        [
            "when environment eq 'staging' then allow",
            "when action contains 'delete' then block",
        ]
    )
    result = guard.check({"action": "delete_db", "environment": "production"})
    assert result.blocked is True, "production is not exempt"


def test_a_matching_allow_is_not_reported_as_undecided():
    """An allow MATCH is a decision, so the partial-match machinery from the
    2026-10-27 fail-open fix must stay quiet."""
    guard = create_guard(
        [
            "when environment eq 'staging' then allow",
            "when action contains 'delete' and region eq 'us' then block",
        ]
    )
    result, msgs = _check_capturing(guard, {"action": "delete_db", "environment": "staging"})
    assert result.blocked is False
    assert result.partial_matches == [], (
        f"a matched allow decided this check: {result.partial_matches}"
    )
    assert msgs == [], f"a decided check must not warn, got: {msgs}"
