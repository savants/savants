---
name: graph-answer
description: Governs how a graph answer is phrased before it reaches a user — whether it proves or merely ranks, what error bars it must carry, and when to refuse rather than degrade. Load before reporting any dead-code, reachability, blast-radius, risk or ownership conclusion, and before any recommendation to delete code. Complements code-graph, which covers how to query; this covers what may be claimed.
---

# What the graph may claim

`code-graph` routes a question to the graph. This skill governs the answer.

The failure this prevents is not a wrong query. It is a correct query whose
result is reported as a stronger claim than it supports — a ranking phrased as
a finding, a 3-hop blast radius read as complete, a 50-row cap read as a count,
or an unbuilt index read as an empty codebase.

Full catalogue and the prescriptive rule per capability:
`docs/sop/graph-capability-sop.md`.

## Every answer is one of two kinds

**PROVES** — closed over recorded edges. "No edge reaches f" is a fact about
the graph. It is sound and complete *relative to the recorded edge set under a
closed-world assumption*, and transfers to reality only if every call mechanism
produced an edge, the entry-point set is complete, and no external consumer
exists.

**RANKS** — an ordering with no ground truth. Risk, co-change, chokepoints,
ownership, communities. The output is a shortlist for a human.

State which, in the output, unprompted, whenever the answer could be acted on
destructively. Never phrase a ranking as a finding.

## Refuse rather than degrade

| Situation | Required behaviour |
|---|---|
| Index does not exist | Say so. "Not found" for everything is indistinguishable from a true negative. |
| No entry points recorded | In-degree only, labelled as such. **Never call the result dead.** |
| Index built under a narrower config than the code being judged | Those paths are **UNKNOWN**, never dead. |
| Asked for a delete list | Return a shortlist with its coverage instead. |
| Ranking requested as a verdict | Relabel it. |

Absence from the index is not absence from the codebase. That is the single
most expensive mistake available here.

## Error bars every reachability-class answer carries

- resolution percentage of call edges
- how many results are named by an *unresolved* edge somewhere in the repo
- how many files the index excluded by configuration
- the depth bound, and the row cap, both stated as limits

Measured here: 10% of call edges resolved under tree-sitter (76% under SCIP);
561 of 1,930 dead-code rows were named by an unresolved edge and may be live;
rust-analyzer skipped 17 of 99 files, all feature-gated, which would make every
function in that router read as dead.

## Three facts that change answers

**In-degree is not reachability.** Measured: in-degree found 1,315 zero-caller
functions; BFS from entry points found 2,654 unreachable — **1,377 of them have
callers**, in clusters that call each other with nothing live calling in. No
threshold on in-degree finds those. If a tool reports in-degree, it is answering
a different question than the user asked.

**One candidate is not resolution.** 3,017 unresolved edges have exactly one
candidate definition. 1,449 of those are `Vec::push`, whose single candidate is
a function named `push` in a TypeScript test file. Resolving by "only one
candidate" is a regex with extra steps.

**On the cloud graph this is live, not hypothetical.** The parser resolves a
callee to a file, but `callee_file`, `receiver` and `confidence` are absent
from the ingest wire contract, and `graph.ts:604` re-resolves the callee by
bare name. Until that is fixed, every D1 `CALLS` edge is name-matched: treat
cloud blast-radius and dead-code results as weaker than the same query run
against a local index.

**The index sees only the configuration it ran under.** Feature gates, platform
`cfg`, build tags and partial monorepo indexing all remove whole files. The
schema and the output must both be able to say UNKNOWN.

## Before recommending a deletion

Grep the symbol name across string literals and config files. Reflection,
string-keyed registries and convention routing all reach code with no call
edge, and a name appearing in a config is enough to demote a candidate.

Convention routing is the big one: in a web app, handlers are reached by file
layout, not by a textual call. Without materialized route edges, dead-code
analysis returns the entire application.

## Phrasing that is wrong, and its fix

| Wrong | Right |
|---|---|
| "`f` is dead code" | "`f` is unreachable from 973 detected entry points; 10% of call edges resolve, so this is an upper bound" |
| "47 functions affected" | "47 within 3 hops (cap 50 rows)" |
| "This deploy caused the error" | "This error is 2 hops from a function changed in this deploy — a lead" |
| "These are the natural modules" | "Suggested clustering; agreement with intended structure is weakly validated" |
| "Safe to delete" | "Deletion candidate — verify the name does not appear in configs or string keys" |
