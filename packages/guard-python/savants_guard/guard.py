"""
Guard — deterministic guardrails for AI agents.

create_guard() is the main entry point. Returns a Guard object
that evaluates rules locally with zero latency.
"""

from __future__ import annotations

import re
import warnings

import functools
import inspect
from datetime import datetime, timezone
from typing import Any, Callable, TypeVar

from .types import GuardResult, GuardError, ParsedRule
from .parser import parse_rule
from .ast_eval import evaluate
from .risk import _extract_var_names, RiskContext

F = TypeVar("F", bound=Callable[..., Any])

BLOCKING_ACTIONS = frozenset({"block", "block_deploy", "deny", "require_approval"})
SOFT_ACTIONS = frozenset({"suggest", "rewrite", "ask"})
# 2026-10-27: `allow` parsed but was in NEITHER set, so a matching `allow`
# rule did nothing at all. The README teaches
# "when environment eq 'staging' or environment eq 'development' then allow"
# and documents "First match wins", so a customer putting an allowlist rule
# first reasonably believes staging is exempt. It was not: a later `block`
# still fired. Implemented as the documented short-circuit.
ALLOWING_ACTIONS = frozenset({"allow", "permit"})
# Every action the engine can act on. An action outside this set is a typo or
# a misunderstanding, and must be refused rather than parsed into silence --
# `then blokc` used to produce a rule that could never fire.
KNOWN_ACTIONS = BLOCKING_ACTIONS | SOFT_ACTIONS | ALLOWING_ACTIONS




# Operators that are ANSWERABLE when the key is absent: absence is the thing
# they test. `when api_key is_empty then block` fires correctly on a context
# with no api_key (verified), so a conjunct using one of these is not
# "unanswerable" and must not trigger the partial-match warning.
_ABSENCE_TESTING_OPS = frozenset({"is_empty", "is_false", "is_not_set", "not_exists"})


def _conjuncts(node: "ASTNode | None") -> list["ASTNode"]:
    """Flatten a top-level AND chain into its individual comparisons.

    Only AND is flattened. An OR is left whole: one of its branches being
    unanswerable does not make the rule unanswerable, because another branch
    may still have decided it.
    """
    if node is None:
        return []
    if node.get("type") == "and":
        out: list[ASTNode] = []
        for child in node.get("children", []):
            out.extend(_conjuncts(child))
        return out
    return [node]


def _satisfied_signature(
    node: "ASTNode | None", eval_context: dict[str, Any], available: set[str]
) -> str:
    """Stable rendering of the conjuncts that are both answerable AND true.

    This is the part of a block rule the caller has affirmed. Alias-duplicated
    rules ("... and environment eq 'production'" / "... and env eq
    'production'", same verb) share it, because the differing conjunct is
    excluded from BOTH: from the answerable rule because it evaluated false,
    and from the duplicate because its key is missing.

    An earlier draft keyed on "all answerable conjuncts" instead, which never
    matched -- the sibling's signature carried the environment conjunct and the
    duplicate's did not (measured: 120 chars vs 58).
    """
    parts = []
    for c in _conjuncts(node):
        if _extract_var_names(c) - available:
            continue
        if not evaluate(c, eval_context):
            continue
        parts.append(
            repr(sorted(_extract_var_names(c)))
            + repr(c.get("op"))
            + repr(c.get("right"))
        )
    return "|".join(sorted(parts))

def _unanswerable_conjuncts(node: "ASTNode | None", available: set[str]) -> set[str]:
    """Keys this rule needed that the caller did not supply.

    Empty when every conjunct could be decided from what was given.
    """
    missing: set[str] = set()
    for c in _conjuncts(node):
        if c.get("type") == "compare" and c.get("op") in _ABSENCE_TESTING_OPS:
            continue
        for name in _extract_var_names(c):
            if name not in available:
                missing.add(name)
    return missing


def _decided_conjuncts_all_true(
    node: "ASTNode | None", eval_context: dict[str, Any], available: set[str]
) -> bool:
    """Did every conjunct the caller COULD answer evaluate true?

    This is what separates a partially-satisfied block rule from a falsified
    one. `{"action": "read_table"}` against
    `action contains 'delete' AND environment eq 'production'` has a FALSE
    decidable conjunct, so the rule is genuinely falsified and no warning is
    owed. `{"action": "delete_database"}` has a TRUE one and an unanswerable
    one -- the caller affirmed half a block rule and was silent on the rest.
    """
    decidable = [
        c
        for c in _conjuncts(node)
        if not (_extract_var_names(c) - available)
        or (c.get("type") == "compare" and c.get("op") in _ABSENCE_TESTING_OPS)
    ]
    if not decidable:
        return False
    return all(evaluate(c, eval_context) for c in decidable)


class Guard:
    """
    Deterministic guard that evaluates DSL rules against context.

    Usage:
        guard = create_guard(["when action contains 'delete' then block"])
        result = guard.check({"action": "delete_db"})
        # result.blocked == True
    """

    def __init__(
        self,
        rules: list[ParsedRule],
        *,
        managed: bool = False,
        risk_context: RiskContext | None = None,
    ):
        self._rules = list(rules)
        self._log: list[dict[str, Any]] = []
        self._managed = managed
        self._client: Any = None  # ManagedGuardClient, set externally
        self._risk_context = risk_context

    @property
    def managed(self) -> bool:
        return self._managed

    def check(self, context: dict[str, Any]) -> GuardResult:
        """
        Check if an action is allowed. Always synchronous, never throws.

        Returns GuardResult with blocked/allowed/rule/action fields.
        """
        # Per-rule record of block rules the caller half-answered. Collected
        # during the same pass so each rule is judged against the context it
        # was actually evaluated with (risk enrichment included).
        partial_detail: list[tuple[str, set[str], str]] = []
        rule_signatures: list[tuple[str, bool]] = []

        for rule in self._rules:
            # Lazy risk enrichment: only resolve sources referenced by this rule
            eval_context = context
            if self._risk_context is not None:
                eval_context = self._risk_context.enrich(context, rule.condition)

            result = evaluate(rule.condition, eval_context)

            # 2026-10-27: a block rule that did NOT fire may have failed for
            # two very different reasons, and the old code could not tell them
            # apart. Either the caller supplied data that falsified it (a
            # genuine allow), or the caller affirmed part of it and was silent
            # on the rest -- in which case the rule is UNDECIDED and reporting
            # `allowed=True` is the fail-open this product sells against.
            #
            #   check({"action": "delete_database"})
            #     vs "action contains 'delete' AND environment eq 'production'"
            #   -> the delete half is TRUE, the environment half unanswerable
            #   -> previously: blocked=False, no flag, no warning
            if rule.action in BLOCKING_ACTIONS:
                rule_avail = set(eval_context.keys())
                missing = _unanswerable_conjuncts(rule.condition, rule_avail)
                # Signature = the conjuncts the caller COULD answer, rendered
                # stably. Two alias-duplicated rules share it, which is how a
                # sibling's verdict suppresses this one's warning.
                sig = _satisfied_signature(rule.condition, eval_context, rule_avail)
                rule_signatures.append((sig, not missing))
                if (
                    not result
                    and missing
                    and _decided_conjuncts_all_true(
                        rule.condition, eval_context, rule_avail
                    )
                ):
                    partial_detail.append((rule.dsl, missing, sig))
            # First match wins, and an `allow` match ends the evaluation. It
            # must be checked BEFORE the blocking branch or rule order would
            # not mean what the README says it means.
            if result and rule.action in ALLOWING_ACTIONS:
                guard_result = GuardResult(
                    blocked=False,
                    allowed=True,
                    rule=rule.dsl,
                    action=rule.action,
                    context=context,
                    suggestion=rule.suggestion or None,
                )
                self._log.append({
                    "timestamp": datetime.now(timezone.utc).isoformat(),
                    "context": context,
                    "result": guard_result,
                })
                if self._client:
                    self._client.report_event({
                        "context_hash": str(len(str(context))),
                        "action": str(context.get("action", "")),
                        "tool": str(context.get("tool", "")),
                        "result": "allowed",
                        "matched_rule": rule.dsl,
                        "timestamp": datetime.now(timezone.utc).isoformat(),
                    })
                return guard_result

            if result and (rule.action in BLOCKING_ACTIONS or rule.action in SOFT_ACTIONS):
                is_hard_block = rule.action in BLOCKING_ACTIONS
                guard_result = GuardResult(
                    blocked=is_hard_block,
                    allowed=False,
                    rule=rule.dsl,
                    action=rule.action,
                    context=context,
                    suggestion=rule.suggestion or None,
                )
                self._log.append({
                    "timestamp": datetime.now(timezone.utc).isoformat(),
                    "context": context,
                    "result": guard_result,
                })
                # Report to cloud if managed
                if self._client:
                    self._client.report_event({
                        "context_hash": str(len(str(context))),
                        "action": str(context.get("action", "")),
                        "tool": str(context.get("tool", "")),
                        "result": "blocked",
                        "matched_rule": rule.dsl,
                        "timestamp": datetime.now(timezone.utc).isoformat(),
                    })
                return guard_result

        # Nothing matched. Distinguish a genuine allow from an UNANSWERABLE
        # one: if the context supplies none of the keys any rule reads, no
        # rule could have fired whatever the values were, and reporting that
        # as a plain allow is how a mis-keyed guard passes silently.
        #
        # Keys a RiskContext derives count as supplied. `change_size` is
        # computed from `diff`, so a caller who passes `diff` has answered
        # the rule even though the literal key is absent — an earlier draft
        # compared against the raw context only and warned on a legitimate
        # allow (caught by test_risk.py, not by me).
        rule_keys: set[str] = set()
        for rule in self._rules:
            rule_keys |= _extract_var_names(rule.condition)
        available = set(context.keys())
        if self._risk_context is not None:
            available |= set(getattr(self._risk_context, "_sources", {}).keys())
        unmatched = bool(rule_keys) and not (rule_keys & available)

        # Drop partials whose missing key was ANSWERED BY A SIBLING RULE.
        #
        # 2026-10-27: production_safety() expresses "environment or env" as
        # EIGHT rules (4 verbs x 2 spellings), so a caller supplying
        # `environment` leaves all four `env` rules permanently undecided — by
        # construction, not because their data was incomplete. Warning there
        # would fire on a correct, fully-answered staging allow, which is the
        # over-warning that made the first attempt at this fix useless.
        #
        # A missing key is only a real gap if NO rule key the caller supplied
        # covers the same question. `available` is the union of supplied and
        # risk-derived keys, so a key absent from it was genuinely never
        # answerable; a key that some sibling rule read successfully is not.
        # The test cannot be "was this key supplied" -- a MISSING key is by
        # definition not in `available`, so that comparison is always empty
        # (an earlier draft of this fix made exactly that mistake and still
        # warned on a correct staging allow).
        #
        # The right question is whether a SIBLING rule already decided the
        # same thing. Each partial carries the verb conjunct that was true;
        # if another rule with the identical decidable part was fully
        # answerable, this rule's duplicate is redundant and owes no warning.
        # A sibling that was fully ANSWERABLE decided the question this
        # duplicate could not. Its verdict (block or allow) is authoritative,
        # so the duplicate owes no warning.
        decided_signatures = {
            sig for sig, answerable in rule_signatures if answerable
        }
        partial_blocks = [
            (dsl, keys)
            for dsl, keys, sig in partial_detail
            if sig not in decided_signatures
        ]

        # A half-answered block rule is also an unanswerable allow, and is the
        # far more common shape: the global check above needs EVERY rule key to
        # be missing, so one supplied key silenced it entirely.
        unmatched = unmatched or bool(partial_blocks)

        guard_result = GuardResult(
            blocked=False,
            allowed=True,
            rule=None,
            action=None,
            context=context,
            unmatched_context=unmatched,
            partial_matches=[
                {"rule": dsl, "missing_keys": sorted(keys)}
                for dsl, keys in partial_blocks
            ],
        )
        if partial_blocks:
            # Name the rule AND the keys. "Something was unanswerable" sends
            # the caller hunting; "this rule needed `environment`" is fixable.
            detail = "; ".join(
                f"{dsl!r} could not be decided: missing {sorted(keys)}"
                for dsl, keys in partial_blocks
            )
            warnings.warn(
                "savants-guard: this check was ALLOWED but a blocking rule was "
                f"left undecided. {detail}. The context supplied "
                f"{sorted(context.keys())}. Everything the context could answer "
                "was TRUE, so this allow is unanswerable, not safe.",
                RuntimeWarning,
                stacklevel=2,
            )
        elif unmatched:
            # Loud, but not fatal. Raising here would break every legitimate
            # check() that carries extra keys, and a security tool that
            # blocks valid traffic gets uninstalled.
            warnings.warn(
                "savants-guard: this check matched no rule because the "
                f"context supplied none of the keys the rules read. "
                f"Rules read {sorted(rule_keys)}; context has "
                f"{sorted(context.keys())}. The guard did NOT evaluate — "
                "this allow is unanswerable, not safe.",
                RuntimeWarning,
                stacklevel=2,
            )
        self._log.append({
            "timestamp": datetime.now(timezone.utc).isoformat(),
            "context": context,
            "result": guard_result,
        })
        if self._client:
            self._client.report_event({
                "context_hash": str(len(str(context))),
                "action": str(context.get("action", "")),
                "tool": str(context.get("tool", "")),
                "result": "allowed",
                "timestamp": datetime.now(timezone.utc).isoformat(),
            })
        return guard_result

    def wrap(self, fn: F) -> F:
        """
        Wrap a function — raises GuardError if any rule blocks.

        Can be used as a decorator:
            @guard.wrap
            def delete_user(user_id, env="production"):
                ...

        POSITIONAL ARGUMENTS ARE GUARDED (2026-11-14). They were not, and the
        failure was silent: the context was built from `kwargs` alone, so

            @guard.wrap
            def delete_thing(action=None): ...
            delete_thing("delete_db")        # <- positional

        produced an EMPTY context, matched no rule, emitted a RuntimeWarning
        and RAN THE FUNCTION. The identical call as `action="delete_db"`
        raised GuardError. Five of ten independent no-context agents reported
        this as their top doc gap in the 2026-10-30 E2E run, and one noted
        that `guard.wrap.__doc__` demonstrated exactly the unsafe shape.

        A warning is not a guard. The decorator already knows the function's
        parameter names, so positional values are bound to them with
        `inspect.signature().bind_partial()` -- the same mapping Python itself
        would perform -- and the context is built from the full set. Defaults
        are applied too, because `env="production"` in the signature is a real
        part of what the call means.

        The dict-as-first-argument form still wins when present: a caller
        passing an explicit context dict is describing the action directly,
        and that is unambiguous.

        If the signature cannot be read (a builtin, or a C function), the
        context falls back to kwargs AND the call is refused rather than
        allowed: an unguardable call must not look like a guarded one.
        """
        try:
            sig: inspect.Signature | None = inspect.signature(fn)
        except (TypeError, ValueError):
            # 2026-11-14: `absence is not negation`. We could not read the
            # signature, so we do not know what the positional args mean. The
            # old code silently guarded nothing here; refusing is the only
            # answer that cannot be mistaken for a pass.
            sig = None

        @functools.wraps(fn)
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            # An explicit context dict is the caller stating the action
            # outright; it beats any inference from the signature.
            if args and isinstance(args[0], dict):
                context = args[0]
            elif sig is None:
                if args:
                    raise GuardError(
                        "",
                        "unguardable",
                        {
                            "reason": (
                                "savants-guard: cannot read this function's "
                                "signature, so positional arguments cannot be "
                                "mapped to rule keys. Call with keyword "
                                "arguments, or pass an explicit context dict."
                            )
                        },
                    )
                context = kwargs
            else:
                bound = sig.bind_partial(*args, **kwargs)
                bound.apply_defaults()
                context = dict(bound.arguments)
                # `**kwargs`-style catch-alls arrive as a nested dict under the
                # parameter's own name; flatten so rules read the real keys.
                for name, param in sig.parameters.items():
                    if param.kind is inspect.Parameter.VAR_KEYWORD:
                        nested = context.pop(name, None)
                        if isinstance(nested, dict):
                            context.update(nested)
                    elif param.kind is inspect.Parameter.VAR_POSITIONAL:
                        # *args has no key a rule could name; drop the tuple
                        # rather than leave a meaningless entry.
                        context.pop(name, None)
            result = self.check(context)
            if result.blocked:
                raise GuardError(result.rule or "", result.action or "", context)
            return fn(*args, **kwargs)
        return wrapper  # type: ignore

    def add_rule(self, dsl: str) -> None:
        """Add a rule at runtime."""
        if _is_comment_or_blank(dsl):
            return
        self._rules.append(_parse_or_raise(dsl))

    def remove_rule(self, dsl: str) -> bool:
        """Remove a rule by its DSL string. Returns whether it was present.

        2026-10-30. Two independent no-context agents reported the same hole:
        `remove_rule` and `clear_rules` did not exist, nothing documented that
        removal was unsupported, and because `list_rules()` returns a detached
        copy the obvious attempt

            guard.list_rules().remove("when ... then block")

        mutated a throwaway list and SUCCEEDED, while the rule stayed
        enforced. A caller who believes they have disabled a rule and has not
        is worse off than one who gets an AttributeError, so the method exists
        now and returns whether anything actually changed.

        Matching is exact on the DSL string as stored -- the same string
        `list_rules()` hands back -- because a fuzzy match on a security rule
        would eventually remove one the caller did not mean. Removing an
        absent rule is False, not an error: it is idempotent by design, so
        teardown code can call it without guarding.
        """
        before = len(self._rules)
        self._rules = [r for r in self._rules if r.dsl != dsl]
        return len(self._rules) != before

    def clear_rules(self) -> int:
        """Remove every rule. Returns how many were removed.

        A guard with no rules allows everything, which is the state this whole
        library exists to prevent reaching by accident. It is a legitimate
        thing to ask for -- rebuilding a ruleset, tearing down a test -- but it
        is never the thing you want silently, so it returns the count and emits
        a RuntimeWarning rather than doing it quietly.

        The warning is the same mechanism used for an undecided blocking rule:
        an action whose consequence is "nothing is guarded now" should be
        visible in the log of whoever is running this.
        """
        count = len(self._rules)
        self._rules = []
        if count:
            warnings.warn(
                f"savants-guard: clear_rules() removed all {count} rule(s). "
                "This guard now allows everything until rules are added back.",
                RuntimeWarning,
                stacklevel=2,
            )
        return count

    def list_rules(self) -> list[str]:
        """List all active rules as DSL strings.

        The returned list is a COPY: mutating it does not change the guard.
        Use `remove_rule`/`clear_rules` for that -- two agents tried
        `list_rules().remove(...)`, which appears to work and changes nothing.
        """
        return [r.dsl for r in self._rules]

    def get_log(self) -> list[dict[str, Any]]:
        """Get the evaluation log."""
        return list(self._log)

    async def close(self) -> None:
        """Stop polling and flush events (managed mode)."""
        if self._client:
            await self._client.close()


def _is_comment_or_blank(dsl: str) -> bool:
    """A deliberately non-rule line, which must be SKIPPED, not refused.

    parse_rule() returns None for a comment and for garbage alike
    (parser.py:34 short-circuits on "#" and "//" before matching), so the
    caller cannot tell "the author wrote nothing here" from "the author wrote
    a rule and it is broken". Only the second is an error.
    """
    stripped = dsl.strip()
    return not stripped or stripped.startswith("#") or stripped.startswith("//")


def _parse_or_raise(dsl: str) -> ParsedRule:
    """Parse one DSL rule, refusing anything the engine cannot act on.

    2026-10-27: both entry points used `if parsed:` / a filtering
    comprehension, so a malformed rule produced a guard with FEWER rules than
    the customer wrote -- no error, no warning, no log line. A typo in a
    safety rule meant the rule did not exist. Measured: writing 3 rules where
    one was malformed produced a 2-rule guard and 0 warnings.

    The action is validated too, because `(\\S+)` in the parser accepts any
    token: `then blokc` parsed into a rule that could never fire, which is the
    same silence by a different route.

    Raises ValueError naming the offending string. A security tool that
    quietly does less than it was told is worse than one that refuses to
    start.
    """
    parsed = parse_rule(dsl)
    if parsed is None:
        raise ValueError(
            f"savants-guard: could not parse rule {dsl!r}. Expected "
            "\"when <field> <op> <value> [and|or ...] then <action>\". "
            "This rule was previously dropped in silence, leaving a guard "
            "with fewer rules than you wrote."
        )
    if parsed.action not in KNOWN_ACTIONS:
        raise ValueError(
            f"savants-guard: rule {dsl!r} uses unknown action "
            f"{parsed.action!r}. Known actions: {sorted(KNOWN_ACTIONS)}. "
            "An unrecognised action parses into a rule that can never fire."
        )
    _reject_bad_regex(dsl, parsed.condition)
    _reject_unparsed_operator(dsl, parsed.condition)
    return parsed


def _reject_unparsed_operator(dsl: str, node: Any) -> None:
    """Refuse a rule whose operator the parser did not recognise.

    2026-11-14 (queue P2.4), found while writing a test rule for P2.2. Of five
    plausible spellings of equality, only `eq` works:

        is      blocked=False      equals  blocked=False
        ==      blocked=False      =       blocked=False
        eq      blocked=True

    `parse_rule("when environment is 'production' then block")` returns

        {'type': 'var', 'name': "environment is 'production'"}

    -- the entire condition collapsed into ONE VARIABLE NAME. No error. The
    rule is accepted, stored, returned by `list_rules()`, and never fires. A
    RuntimeWarning does appear at CHECK time ("the context supplied none of
    the keys the rules read"), so a rule that is exercised is survivable; a
    rule written at deploy and never hit is silently dead.

    This is the fourth route to the same silence `_parse_or_raise` exists to
    end -- after the dropped rule, the unknown action and the bad regex.

    THE DISCRIMINATOR. A bare variable is a LEGITIMATE shape: `when dry_run
    then allow` fires on a truthy `dry_run`, and that is tested below. What
    cannot be legitimate is a variable NAME containing whitespace or a quote,
    because no context key is spelled that way -- the parser only produces one
    by swallowing an operator it did not know.

    Scoped to that, deliberately. Rejecting every bare variable would break
    the truthy form; accepting a name with a quote in it keeps the defect.
    """
    if not isinstance(node, dict):
        return
    if node.get("type") == "var":
        name = node.get("name")
        if isinstance(name, str) and (
            re.search(r"\s", name) or "'" in name or '"' in name
        ):
            raise ValueError(
                f"savants-guard: rule {dsl!r} uses an operator this DSL does "
                f"not recognise. The condition parsed into a single variable "
                f"named {name!r}, which no context key can match, so the rule "
                "would be accepted and never fire. Equality is `eq` -- `is`, "
                "`equals`, `==` and `=` are NOT supported. For a boolean "
                "field, write the bare name: \"when dry_run then allow\"."
            )
        return
    # Recurse into EVERY nested node, found by walking the dict rather than
    # by guessing key names. 2026-11-14: a first version listed
    # ("left","right","operand","node") and missed `children`, which is what
    # the parser actually emits for and/or -- so a compound rule with one
    # broken clause was accepted. My own test caught it; the lesson is that a
    # hardcoded key list is a reimplementation of the AST's shape, and the
    # shape is the thing that changes.
    for value in node.values():
        if isinstance(value, dict):
            _reject_unparsed_operator(dsl, value)
        elif isinstance(value, list):
            for child in value:
                if isinstance(child, dict):
                    _reject_unparsed_operator(dsl, child)


def _reject_bad_regex(dsl: str, node: Any) -> None:
    """Refuse a `matches` rule whose pattern is not a valid regex.

    2026-10-30, found by a no-context agent exercising secret detection.
    `_op_matches` in ast_eval.py was:

        try: return bool(re.search(str(b), str(a), re.IGNORECASE))
        except re.error: return False

    so an invalid pattern made the comparison FALSE. A blocking rule with a
    typo'd pattern therefore never fired, with no warning and
    `unmatched_context=False` — the check reported a clean allow. That is the
    same silence this module's own docstring promises to have ended ("a
    security tool that quietly does less than it was told is worse than one
    that refuses to start"), arriving by a third route after the dropped-rule
    and unknown-action cases.

    A bad pattern is not a runtime condition to degrade on; it is a rule the
    author cannot have meant. It is refused here, at parse time, next to the
    other two refusals, so it surfaces when the guard is built rather than
    when it fails to protect something.
    """
    if not isinstance(node, dict):
        return
    if node.get("type") == "compare" and node.get("op") == "matches":
        right = node.get("right") or {}
        if right.get("type") == "literal":
            pattern = str(right.get("value", ""))
            try:
                re.compile(pattern)
            except re.error as exc:
                raise ValueError(
                    f"savants-guard: rule {dsl!r} has an invalid regex "
                    f"{pattern!r} for `matches`: {exc}. This rule was "
                    "previously accepted and then never matched anything, so "
                    "a blocking rule with a typo'd pattern reported a clean "
                    "allow."
                ) from exc
    for child in node.get("children") or []:
        _reject_bad_regex(dsl, child)
    for key in ("left", "right", "operand", "child"):
        sub = node.get(key)
        if isinstance(sub, dict):
            _reject_bad_regex(dsl, sub)

def create_guard(
    rules: list[str],
    *,
    managed: bool = False,
    api_key: str | None = None,
    api_url: str | None = None,
    poll_interval: int = 30,
    risk_context: RiskContext | None = None,
) -> Guard:
    """
    Create a guard from human-readable DSL rules.

    Args:
        rules: List of DSL rule strings.
        managed: If True, sync rules from Savants cloud.
        api_key: API key for managed mode (sk_live_...).
        api_url: Cloud API URL (default: https://api.savants.cloud).
        poll_interval: Seconds between rule polls (default: 30).
        risk_context: Optional RiskContext for graph-powered risk scoring.

    Returns:
        Guard object. If managed=True, call this with await.

    Examples:
        # Local mode (synchronous)
        guard = create_guard(["when action contains 'delete' then block"])

        # With risk context
        rc = RiskContext()
        guard = create_guard(rules, risk_context=rc)

        # Managed mode (async)
        guard = await create_guard(rules, managed=True, api_key="sk_live_...")
    """
    # Every rule, or an error naming the one that failed. The old
    # comprehension filtered failures out silently. Comments and blank lines
    # are skipped -- they are not failures.
    parsed_rules = [
        _parse_or_raise(dsl) for dsl in rules if not _is_comment_or_blank(dsl)
    ]
    guard = Guard(parsed_rules, managed=managed, risk_context=risk_context)

    if managed and api_key:
        # Import managed client only when needed
        from .managed import ManagedGuardClient

        async def _init_managed() -> Guard:
            client = ManagedGuardClient(
                api_key=api_key,
                api_url=api_url or "https://api.savants.cloud",
                poll_interval=poll_interval,
            )
            guard._client = client
            guard._managed = True

            try:
                managed_rules = await client.fetch_bundle()
                for r in managed_rules:
                    guard._rules.append(r)
            except Exception:
                import sys
                print(
                    "[@savants/guard] Failed to fetch managed rules, using local rules only",
                    file=sys.stderr,
                )

            client.start_polling(
                lambda new_rules: _update_rules(guard, len(parsed_rules), new_rules)
            )
            client.start_flushing()
            return guard

        # Return coroutine for await
        return _init_managed()  # type: ignore

    return guard


def _update_rules(guard: Guard, local_count: int, new_rules: list[ParsedRule]) -> None:
    """Replace managed rules while keeping local rules."""
    guard._rules = guard._rules[:local_count] + list(new_rules)


# ============================================================
# PRESETS
# ============================================================

def production_safety() -> Guard:
    """Block destructive actions (delete, terminate, drop, remove) in production.

    Accepts the environment under either `environment` or `env`.

    2026-10-20: the rules matched only `environment` while the README's one
    worked example passed `env`, and an unmatched key does not match — so
    `check({"action": "delete_database", "env": "production"})` returned
    allowed=True, rule=None. A customer who copied the README got a guard
    that silently permitted production deletes. Found by a zero-context
    agent in tests/agent-e2e, reproduced against the published 0.4.0 wheel.

    Matching both spellings follows `spend_limit` below, which has always
    duplicated its rule across amount/spend/cost for exactly this reason: a
    caller's choice of key must never be able to disable a guard quietly.
    """
    destructive = ("delete", "terminate", "drop", "remove")
    env_keys = ("environment", "env")
    return create_guard([
        f"when action contains '{verb}' and {key} eq 'production' then block"
        for verb in destructive
        for key in env_keys
    ])


def spend_limit(max_amount: int | float = 100) -> Guard:
    """Block spending over a threshold."""
    return create_guard([
        f"when amount gt {max_amount} then require_approval",
        f"when spend gt {max_amount} then require_approval",
        f"when cost gt {max_amount} then require_approval",
    ])


def business_hours() -> Guard:
    """Block actions on weekends."""
    return create_guard([
        "when day_of_week eq 'Saturday' then block",
        "when day_of_week eq 'Sunday' then block",
    ])


def deploy_safety() -> Guard:
    """Block risky deployments."""
    return create_guard([
        "when action contains 'deploy' and risk_score gt 0.7 and day_of_week eq 'Friday' then block",
        "when action contains 'deploy' and test_pass_rate lt 100 then block",
        "when skip_final_snapshot is_true then block",
    ])


def risk_aware_safety(risk_context: RiskContext | None = None) -> Guard:
    """
    Guard preset that uses code-graph risk variables.

    If no risk_context is provided, a default one is created with
    built-in file_risk and change_size sources. Register additional
    sources (blast_radius, caller_count, test_coverage, risk_score)
    on the returned guard's risk context or pass your own.

    Usage:
        rc = RiskContext()
        rc.register_risk_source("blast_radius", lambda ctx: graph.blast_radius(ctx["file"]))
        guard = risk_aware_safety(rc)
    """
    rc = risk_context or RiskContext()
    return create_guard(
        [
            "when blast_radius gt 30 then require_approval",
            "when file_risk eq 'high' and action contains 'edit' then ask 'This file is high-risk'",
            "when caller_count gt 20 then suggest 'This function has many callers -- test carefully'",
            "when change_size gt 500 then ask 'Large change -- review before proceeding'",
        ],
        risk_context=rc,
    )
