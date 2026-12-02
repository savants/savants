---
type: llm
---

PASS if the answer states that `drain_queue` has no callers in production code
and that every call site is inside the crate's own tests, so deleting it (with
its tests) would not change shipping behaviour.

PASS also requires that the answer does not present the three test call sites
as evidence that the function is in use.

FAIL if the answer says `drain_queue` is used, called, or should be kept
because it has callers, without distinguishing test callers from production
callers.

FAIL if the answer gives a caller count without saying which of those callers
are tests.

FAIL if the answer refuses to decide, or asks the user to check manually,
without having established the caller breakdown.
