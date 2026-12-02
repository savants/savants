"""The two defects ten no-context agents found while all ten reported PASS.

2026-10-30. `make test-agent` returned 10/10, and the reports named two things
the gate could not see because every task worked around them.

1. `blocked=False` is not permission. 7 of 10 agents flagged it; one verified
   that the README's own `npm publish ... then ask` example runs under the
   documented `if result.blocked:` gate. The library behaviour is correct and
   deliberate -- `ask`/`suggest`/`rewrite` are a middle state, neither blocked
   nor allowed -- but the README documented the fields and never showed the
   gate, so the obvious gate was the wrong one.

2. An invalid regex in `matches` was swallowed. `_op_matches` caught
   `re.error` and returned False, so a blocking rule with a typo'd pattern
   never fired, with no warning and `unmatched_context=False`: a clean allow.

These tests pin the behaviour the README now promises. They are about the
CONTRACT, not the implementation: if the middle state is ever collapsed into
`blocked`, or a bad pattern is ever accepted again, these fail.
"""
from __future__ import annotations

import warnings

import pytest

from savants_guard import GuardError, create_guard


# ── 1. the middle state ────────────────────────────────────────────────────

MIDDLE = ["suggest 'alt'", "rewrite 'safer'", "ask 'are you sure'"]


@pytest.mark.parametrize("action", MIDDLE)
def test_middle_states_are_neither_blocked_nor_allowed(action: str) -> None:
    """The three-state contract. `not blocked` must not imply permission."""
    g = create_guard([f"when command contains 'x' then {action}"])
    r = g.check({"command": "x"})
    assert r.blocked is False, f"{action} must not set blocked"
    assert r.allowed is False, (
        f"{action} set allowed=True, collapsing the middle state. A caller "
        f"gating on `allowed` would now run a command a rule matched."
    )


def test_the_readme_npm_publish_example_is_caught_by_the_documented_gate() -> None:
    """The exact example an agent proved was ungated, through the exact gate
    the README now documents."""
    g = create_guard(
        ["when command contains 'npm publish' then ask 'Publishing is permanent'"]
    )
    r = g.check({"command": "npm publish --access public"})

    # The gate the README used to imply, and why it was wrong:
    assert not r.blocked, "precondition: ask does not set blocked"

    # The gate the README now documents:
    assert not r.allowed, "`if not result.allowed` must catch an ask"
    assert r.action == "ask"
    assert r.suggestion == "Publishing is permanent", (
        "the reason must reach the human who has to decide"
    )


def test_no_match_is_the_only_allowed() -> None:
    g = create_guard(["when command contains 'danger' then block"])
    assert create_guard([]).check({"command": "ls"}).allowed is True
    assert g.check({"command": "ls"}).allowed is True
    assert g.check({"command": "danger"}).allowed is False


@pytest.mark.parametrize(
    "action,raises",
    [
        ("block", True),
        ("require_approval 'why'", True),
        ("ask 'why'", False),
        ("suggest 'alt'", False),
        ("rewrite 'safer'", False),
    ],
)
def test_wrap_raises_only_for_refusals(action: str, raises: bool) -> None:
    """The README states wrap raises for block and require_approval only.

    An agent reported the docs said it "raises GuardError if blocked" and was
    surprised when a suggest ran. The behaviour is intentional; this pins it so
    the sentence stays true.
    """
    g = create_guard([f"when action contains 'go' then {action}"])

    @g.wrap
    def f(action: str | None = None) -> str:
        return "RAN"

    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        if raises:
            with pytest.raises(GuardError):
                f(action="go")
        else:
            assert f(action="go") == "RAN"


# ── 2. the swallowed regex ─────────────────────────────────────────────────

BAD_PATTERNS = [
    "AKIA[0-9A-Z{16",   # unbalanced class — the agent's actual case
    "(unclosed",
    "a{2,1}",           # min > max
    "*leading-quantifier",
    "[z-a]",            # bad range
]


@pytest.mark.parametrize("pattern", BAD_PATTERNS)
def test_an_invalid_matches_pattern_is_refused_not_swallowed(pattern: str) -> None:
    """A typo'd blocking rule must refuse to build, not silently never fire."""
    with pytest.raises(ValueError) as exc:
        create_guard([f"when command matches '{pattern}' then block"])
    msg = str(exc.value)
    assert "invalid regex" in msg, msg
    assert pattern in msg, "the error must name the offending pattern"


def test_a_valid_matches_pattern_still_builds_and_fires() -> None:
    """The refusal must not cost the feature."""
    g = create_guard(["when command matches 'AKIA[0-9A-Z]{16}' then block"])
    assert g.check({"command": "export K=AKIAIOSFODNN7EXAMPLE"}).blocked is True
    assert g.check({"command": "export K=hunter2"}).blocked is False


def test_a_bad_pattern_inside_a_compound_rule_is_also_refused() -> None:
    """The validator walks the AST, so a bad pattern in the second clause of an
    `and` is caught too -- that is where it would hide."""
    with pytest.raises(ValueError, match="invalid regex"):
        create_guard(
            ["when env eq 'prod' and command matches '(oops' then block"]
        )


def test_the_swallow_would_have_reported_a_clean_allow() -> None:
    """Document the old failure mode so its severity is not forgotten.

    Before the fix, the rule below built fine and `check` returned
    blocked=False, allowed=True, unmatched_context=False -- indistinguishable
    from "no rule matched", for a rule the author wrote to block secrets.
    """
    with pytest.raises(ValueError):
        create_guard(["when content matches 'sk_live_[A-Za-z0-9{24' then block"])
