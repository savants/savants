"""Execute the README's own claims against the library.

2026-10-30. Ten no-context agents installed savants-guard from PyPI and all ten
passed, while seven of them independently reported that the README's documented
gate (`if result.blocked:`) does not catch `suggest`, `rewrite` or `ask`. One
verified that the README's own `npm publish ... then ask` example runs
unchallenged under it.

The library was right; the README was incomplete -- it listed the fields and
never showed the gate, so every reader reached for the wrong one. A doc example
that does not do what it says is a defect in the product, because it is the
thing a customer copies.

These tests parse the rules out of README.md and run them. If an example is
edited into something untrue, this fails.
"""
from __future__ import annotations

import pathlib
import re
import warnings

import pytest

from savants_guard import GuardError, create_guard

README = (pathlib.Path(__file__).resolve().parents[1] / "README.md").read_text()


# Rules the README shows in order to say they are REFUSED. They must raise, not
# build. Found by this test failing on `then blokc`, which the README documents
# two lines above as raising ValueError -- a counter-example, not an example.
COUNTER_EXAMPLES = ("blokc",)


def _rules_from_readme() -> list[str]:
    """Every `when ... then ...` the README presents as a WORKING rule."""
    found = re.findall(r'"(when [^"]+then [^"]+)"', README)
    return [
        r for r in found
        if r.strip() and not any(c in r for c in COUNTER_EXAMPLES)
    ]


def _counter_examples_from_readme() -> list[str]:
    found = re.findall(r'"(when [^"]+then [^"]+)"', README)
    return [r for r in found if any(c in r for c in COUNTER_EXAMPLES)]


def test_the_readme_counter_examples_really_are_refused() -> None:
    """The README promises `then blokc` raises ValueError. Hold it to that.

    Without this, excluding counter-examples from the build check would be a
    way to hide a broken example rather than classify it.
    """
    ces = _counter_examples_from_readme()
    assert ces, "no counter-examples found; the exclusion list is now dead code"
    for rule in ces:
        with pytest.raises(ValueError):
            create_guard([rule])


def test_the_readme_contains_rules_to_check() -> None:
    """Non-vacuity: if the extraction breaks, every test below passes trivially."""
    rules = _rules_from_readme()
    assert len(rules) >= 4, f"extracted only {len(rules)} rules: {rules}"


def test_every_rule_in_the_readme_actually_builds() -> None:
    """A documented rule that will not parse is a broken example.

    This also covers the `matches` refusal added the same day: an invalid regex
    in a README example now fails here rather than silently never firing for a
    customer.
    """
    bad: list[tuple[str, str]] = []
    for rule in _rules_from_readme():
        try:
            create_guard([rule])
        except Exception as exc:  # noqa: BLE001 - reporting, not handling
            bad.append((rule, f"{type(exc).__name__}: {exc}"))
    assert not bad, "README rules that do not build:\n" + "\n".join(
        f"  {r}\n    {e}" for r, e in bad
    )


def test_the_action_table_matches_reality() -> None:
    """The README's table asserts blocked/allowed per action. Run it.

    | `suggest 'msg'` | False | False | ... |
    """
    rows = re.findall(
        r"^\|\s*`(\w+)[^`]*`\s*\|\s*`(True|False)`\s*\|\s*`(True|False)`\s*\|",
        README,
        re.M,
    )
    assert len(rows) >= 4, f"parsed only {len(rows)} table rows: {rows}"

    arg = {
        "suggest": "suggest 'alt'",
        "rewrite": "rewrite 'safer'",
        "ask": "ask 'why'",
        "block": "block",
        "require_approval": "require_approval 'why'",
    }
    wrong: list[str] = []
    for action, want_blocked, want_allowed in rows:
        if action not in arg:
            continue
        g = create_guard([f"when command contains 'x' then {arg[action]}"])
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            r = g.check({"command": "x"})
        if str(r.blocked) != want_blocked or str(r.allowed) != want_allowed:
            wrong.append(
                f"{action}: README says blocked={want_blocked} allowed={want_allowed}, "
                f"got blocked={r.blocked} allowed={r.allowed}"
            )
    assert not wrong, "the README's action table is wrong:\n" + "\n".join(wrong)


def test_the_readme_warns_against_the_wrong_gate() -> None:
    """The omission that caused this: fields documented, gate never shown.

    Seven of ten agents reached for `if result.blocked:` because nothing told
    them not to. The README must keep saying so.
    """
    assert "## Gating on the result" in README, (
        "the gating section is gone. Without it the README documents the "
        "fields and leaves the reader to guess the gate -- which seven of ten "
        "agents got wrong."
    )
    assert "not result.allowed" in README, (
        "the README no longer shows the correct gate"
    )
    assert re.search(r"WRONG", README), (
        "the README no longer marks the wrong gate as wrong"
    )


def test_the_readme_quick_start_rules_behave_as_shown() -> None:
    """Build the Quick start block verbatim and exercise each action."""
    guard = create_guard([
        "when command contains 'chmod 777' then suggest 'Use chmod 755 for directories'",
        "when command contains 'git push --force' then rewrite 'git push --force-with-lease'",
        "when command contains 'npm publish' then ask 'Publishing is permanent'",
        "when command contains 'rm -rf /' then block",
    ])
    cases = [
        ("ls -la", True, None),
        ("chmod 777 /var/www", False, "suggest"),
        ("git push --force", False, "rewrite"),
        ("npm publish --access public", False, "ask"),
        ("rm -rf / ", False, "block"),
    ]
    for cmd, want_allowed, want_action in cases:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            r = guard.check({"command": cmd})
        assert r.allowed is want_allowed, f"{cmd!r}: allowed={r.allowed}"
        assert r.action == want_action, f"{cmd!r}: action={r.action}"


def test_wrap_raises_exactly_where_the_readme_says() -> None:
    """The README: wrap raises for block and require_approval only."""
    assert "require_approval" in README
    for action, raises in [
        ("block", True),
        ("require_approval 'why'", True),
        ("ask 'why'", False),
        ("suggest 'alt'", False),
        ("rewrite 'safer'", False),
    ]:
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

# ---------------------------------------------------------------------------
# 2026-11-14 (queue P2.1). The 2026-10-30 no-context agent run was 10/10 PASS
# and every single task still recorded a `doc_gap`. Three of those gaps were
# verified to reproduce against the current library and are now documented; the
# tests below assert the DOCUMENTATION stays true, because a doc fix with no
# test is the thing that rots first.
#
# Four of the ten gaps named the `@guard.wrap` positional-args defect, which is
# FIXED in code (c6bae09) rather than documented around -- see
# tests/test_wrap_guards_positional_args.py. One gap (task 10, "README example
# create_guard(production_safety()) raises TypeError") turned out NOT to be a
# doc defect: that call appears nowhere in this repo. The README shows
# `guard = production_safety()`, which is correct. The agent constructed the
# broken call itself. Recorded because an unreproduced finding must not be
# "fixed" by changing correct docs to match a mistaken report.
# ---------------------------------------------------------------------------


def test_rewrite_suggestion_drops_arguments_exactly_as_documented() -> None:
    """The README warns that `suggestion` is the RULE's text, not your command.

    Gap reported by two agents against the README's own gating example, which
    said `run(result.suggestion)`. With a rule that rewrites a command taking
    arguments, that runs the wrong thing: the arguments are gone.
    """
    guard = create_guard([
        "when command contains 'git push --force' "
        "then rewrite 'git push --force-with-lease'"
    ])
    r = guard.check({"command": "git push --force origin main"})

    assert r.action == "rewrite"
    # The documented surprise, asserted so it cannot change silently.
    assert r.suggestion == "git push --force-with-lease"
    assert "origin main" not in (r.suggestion or ""), (
        "suggestion now carries the original arguments -- the README's "
        "substitution advice is obsolete and must be updated"
    )

    # And the substitution the README recommends instead must work.
    safe = "git push --force origin main".replace(
        "git push --force", r.suggestion
    )
    assert safe == "git push --force-with-lease origin main"


def test_the_content_field_scans_file_bodies_as_documented() -> None:
    """`content` matches the file's bytes; `file_path` matches the path string.

    `content` was undocumented and a no-context agent found it by
    introspection. The README now shows it, so these are the claims that page
    makes.
    """
    guard = create_guard([
        "when content matches 'sk_live_[A-Za-z0-9]+' then block",
    ])
    assert guard.check({"content": "key = sk_live_abc123"}).blocked is True
    assert guard.check({"content": "key = sk_test_abc123"}).blocked is False

    # A context carrying only file_path matches NOTHING -- the rule read
    # `content`, which was absent. The README says to supply both keys.
    with pytest.warns(RuntimeWarning):
        assert guard.check({"file_path": "sk_live_abc"}).blocked is False


def test_the_readme_documents_the_pep668_install_failure() -> None:
    """A bare `pip install` fails on Debian/Ubuntu/Homebrew/Nix interpreters.

    Two agents hit this and reached for --break-system-packages, which the
    README now explicitly warns against. This asserts the guidance is present,
    not that pip behaves a particular way (that is the platform's business).
    """
    readme = (pathlib.Path(__file__).resolve().parents[1] / "README.md").read_text()
    # Needles assembled at runtime: this test's own source is not what is read,
    # but the habit matters -- five guards in the parent repo matched their own
    # prose because it shipped in the artifact under inspection.
    assert "".join(["externally-managed", "-environment"]) in readme, (
        "the README no longer names the PEP 668 error, so a reader hitting it "
        "has nothing to search for"
    )
    assert "".join(["python3 -m ", "venv"]) in readme, (
        "the README no longer shows the venv remedy"
    )
    assert "".join(["--break-system-", "packages"]) in readme, (
        "the README no longer warns against --break-system-packages, which is "
        "what both agents tried"
    )
