"""
Core types for savants-guard.

GuardResult, GuardError, ASTNode, ParsedRule.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any


# ============================================================
# AST Node Types
# ============================================================

ASTNode = dict[str, Any]
"""
AST nodes are plain dicts with a 'type' discriminator:
  {"type": "literal", "value": ...}
  {"type": "var", "name": "field.nested"}
  {"type": "compare", "op": "eq", "left": ASTNode, "right": ASTNode}
  {"type": "and", "children": [ASTNode, ...]}
  {"type": "or", "children": [ASTNode, ...]}
  {"type": "not", "child": ASTNode}
"""


# ============================================================
# Parsed Rule
# ============================================================

@dataclass(frozen=True)
class ParsedRule:
    """A parsed DSL rule ready for evaluation."""
    dsl: str
    condition: ASTNode
    action: str
    suggestion: str = ""


# ============================================================
# Guard Result
# ============================================================

@dataclass(frozen=True)
class GuardResult:
    """Result of evaluating a guard check.

    Actions:
        block    — hard stop, action must not proceed
        suggest  — action denied, suggestion provided for recovery
        rewrite  — action should be replaced with the suggestion
        ask      — action needs user approval, suggestion has the reason
        None     — allowed, no rule matched
    """
    blocked: bool
    allowed: bool
    rule: str | None
    action: str | None
    context: dict[str, Any]
    suggestion: str | None = None
    #: True when this allow is UNANSWERABLE rather than genuine: the context
    #: supplied none of the keys any rule matches on, so no rule could have
    #: fired whatever the values were.
    #:
    #: 2026-10-20: `allowed=True, rule=None` conflated two different facts —
    #: "every rule was evaluated and none matched" (a real allow) and "the
    #: context carries nothing any rule could match on" (a configuration
    #: error). They were indistinguishable, which is how a guard whose key
    #: name did not match the documented one shipped as a silent pass.
    #: An unmatched key is UNKNOWN, not ALLOWED.
    unmatched_context: bool = False
    #: Blocking rules that were left UNDECIDED, each as
    #: ``{"rule": <dsl>, "missing_keys": [...]}``.
    #:
    #: 2026-10-27: `unmatched_context` needed EVERY rule key to be absent, so
    #: one supplied key silenced it. A caller passing
    #: ``{"action": "delete_database"}`` against
    #: ``action contains 'delete' AND environment eq 'production'`` affirmed
    #: half a block rule, was silent on the rest, and got a clean
    #: ``allowed=True`` with no flag and no warning — a silent allow on a
    #: production delete.
    #:
    #: Populated only when every conjunct the context COULD answer evaluated
    #: true and at least one key was missing. A rule the context falsified is
    #: a genuine allow and is not listed.
    partial_matches: list[dict[str, Any]] = field(default_factory=list)


# ============================================================
# Guard Error
# ============================================================

class GuardError(Exception):
    """Raised when guard.wrap() blocks an action."""

    def __init__(self, rule: str, guard_action: str, context: dict[str, Any]):
        self.rule = rule
        self.guard_action = guard_action
        self.context = context
        super().__init__(f"Guard blocked: {rule} → {guard_action}")
