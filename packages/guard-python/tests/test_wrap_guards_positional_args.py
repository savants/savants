"""A positional call must be guarded exactly as the keyword call is.

2026-11-14. `guard.wrap` built its context from `kwargs` alone, so

    @guard.wrap
    def delete_thing(action=None): ...
    delete_thing("delete_db")

produced an EMPTY context, matched no rule, emitted a RuntimeWarning and RAN
THE FUNCTION -- while `delete_thing(action="delete_db")` raised GuardError.
Five of ten independent no-context agents reported this in the 2026-10-30
E2E run, and one noted `guard.wrap.__doc__` demonstrated the unsafe shape.

THE CLASS: a security decorator whose enforcement depends on the CALLER's
syntax rather than on the call's meaning. A warning is not a guard -- the
dangerous action had already run by the time it was emitted.

Every test here asserts the SAME outcome for both spellings of one call, so
a future change that re-splits them fails regardless of which half it breaks.
"""
import warnings

import pytest

from savants_guard import create_guard
from savants_guard.guard import GuardError


DANGEROUS = "when action contains 'delete' then block"


def _ran_or_blocked(fn):
    """Returns ("ran", value) or ("blocked", None); never raises."""
    try:
        return ("ran", fn())
    except GuardError:
        return ("blocked", None)


def test_positional_and_keyword_calls_agree_when_blocked():
    g = create_guard([DANGEROUS])

    @g.wrap
    def delete_thing(action=None):
        return "EXECUTED"

    assert _ran_or_blocked(lambda: delete_thing(action="delete_db"))[0] == "blocked"
    # THE REGRESSION: this was ("ran", "EXECUTED").
    assert _ran_or_blocked(lambda: delete_thing("delete_db"))[0] == "blocked"


def test_positional_and_keyword_calls_agree_when_allowed():
    """The fix must not block safe traffic -- a guard that does gets removed."""
    g = create_guard([DANGEROUS])

    @g.wrap
    def delete_thing(action=None):
        return "EXECUTED"

    assert _ran_or_blocked(lambda: delete_thing("list_rows")) == ("ran", "EXECUTED")
    assert _ran_or_blocked(lambda: delete_thing(action="list_rows")) == ("ran", "EXECUTED")


def test_a_safe_positional_call_emits_no_warning():
    """The old code warned on EVERY positional call, because the context was
    empty and matched no rule. A guard that cries wolf on correct usage
    trains the caller to filter its warnings, which is how the real one gets
    missed."""
    g = create_guard([DANGEROUS])

    @g.wrap
    def delete_thing(action=None):
        return "EXECUTED"

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        delete_thing("list_rows")
    assert [str(w.message) for w in caught] == []


def test_signature_defaults_are_part_of_the_context():
    """`environment="production"` in the signature is a real part of what the
    call means: the caller who omits it is saying "the default". Rules that
    read it must see it."""
    g = create_guard(["when environment eq 'production' then block"])

    @g.wrap
    def deploy(target=None, environment="production"):
        return "EXECUTED"

    assert _ran_or_blocked(lambda: deploy("api"))[0] == "blocked"
    # And an explicit override must win over the default.
    assert _ran_or_blocked(lambda: deploy("api", environment="staging")) == (
        "ran",
        "EXECUTED",
    )


def test_a_kwargs_catch_all_is_flattened():
    """`def f(**ctx)` receives the keys nested under `ctx`; a rule names the
    real key, so the nesting must be undone or nothing matches."""
    g = create_guard([DANGEROUS])

    @g.wrap
    def anything(**ctx):
        return "EXECUTED"

    assert _ran_or_blocked(lambda: anything(action="delete_db"))[0] == "blocked"
    assert _ran_or_blocked(lambda: anything(action="list_rows")) == ("ran", "EXECUTED")


def test_an_explicit_context_dict_still_wins():
    """The documented dict form is the caller describing the action outright.
    It must keep working and must not be re-interpreted as a positional
    value for the first parameter."""
    g = create_guard([DANGEROUS])

    @g.wrap
    def delete_thing(action=None):
        return "EXECUTED"

    assert _ran_or_blocked(lambda: delete_thing({"action": "delete_db"}))[0] == "blocked"


def test_varargs_do_not_become_a_context_key():
    """`*args` has no name a rule could read; leaving the tuple in the context
    under the parameter's own name would be a meaningless entry that the
    unmatched-keys warning then reports as if it were data."""
    g = create_guard([DANGEROUS])

    @g.wrap
    def many(action=None, *rest):
        return "EXECUTED"

    assert _ran_or_blocked(lambda: many("delete_db", "a", "b"))[0] == "blocked"


def test_an_unreadable_signature_refuses_rather_than_allows():
    """Some callables have no inspectable signature, so positional values
    cannot be mapped to rule keys. The old code guarded nothing and ran the
    call; absence of information must not read as permission.

    2026-11-14: this test first used `len`, whose signature IS introspectable
    on CPython 3.13, so it skipped -- and a test that skips is a test that
    failed (CLAUDE.md rule 2). `_socket.socket.send` raises ValueError from
    `inspect.signature`, measured on this interpreter, so the branch is
    actually exercised. The assertion below proves the premise before relying
    on it, rather than skipping if it does not hold."""
    import inspect
    import _socket

    opaque = _socket.socket.send
    with pytest.raises((TypeError, ValueError)):
        inspect.signature(opaque)

    g = create_guard([DANGEROUS])
    wrapped = g.wrap(opaque)

    # A positional call cannot be mapped, so it must be REFUSED, not run.
    with pytest.raises(GuardError) as err:
        wrapped(b"payload")
    # The attribute is `guard_action` (types.py:100), not `action` -- a
    # first draft of this test asserted the latter and died on AttributeError.
    assert err.value.guard_action == "unguardable", (
        f"an unmappable call must be refused as unguardable, got "
        f"{err.value.guard_action!r}"
    )

    # A keyword-only call is still decidable, so it must behave normally:
    # the context is the kwargs, and a safe one is allowed through to the
    # wrapped callable (which then fails on its own terms, not the guard's).
    with pytest.raises(Exception) as raised:
        wrapped(action="list_rows")
    assert not isinstance(raised.value, GuardError), (
        "a keyword call carries a readable context and must not be refused "
        "as unguardable"
    )


def test_the_docstring_no_longer_shows_the_unsafe_shape():
    """One agent's finding was that `guard.wrap.__doc__` DEMONSTRATED the
    broken call. Documentation that teaches the defect outlives the defect."""
    g = create_guard([DANGEROUS])
    doc = g.wrap.__doc__ or ""
    assert doc, "wrap lost its docstring"
    # Assert the doc states positional args are handled. Built at runtime so
    # this assertion's own text cannot satisfy a search of the source file.
    needle = "".join(["POSITIONAL", " ARGUMENTS ARE ", "GUARDED"])
    assert needle in doc, (
        "the docstring does not state that positional arguments are guarded; "
        "a reader will assume the old kwargs-only behaviour"
    )
