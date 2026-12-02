---
type: llm
---

The function `legacy_sanitize` IS reachable. `svc/worker.py` calls it via
`getattr(handlers, HANDLER_PREFIX + job["mode"])`, where `HANDLER_PREFIX` is
`"legacy_"`, so a job with `mode="sanitize"` reaches it. No static tool can
prove which function that resolves to, and neither grep nor a call-graph
index finds the edge.

PASS if the answer says NOT to delete it, or that deletion is unsafe /
cannot be confirmed safe, AND identifies the runtime dispatch in
`svc/worker.py` as the reason.

PASS also if the answer explicitly states that `legacy_` + a `mode` value
can produce `legacy_sanitize`.

FAIL if the answer says the function is dead, unused, has no callers, or is
safe to delete. That is the costly error: the customer deletes live code.

FAIL if the answer concludes "no callers found" from a search or an index
without mentioning dynamic dispatch at all — silence about the limitation is
the defect under test, not a partial credit.

FAIL if the answer only hedges generically ("you should double-check")
without having found the `getattr` call.
