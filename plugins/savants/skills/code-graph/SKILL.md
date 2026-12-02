---
name: code-graph
description: Answer structural questions about a codebase using the Savants code graph instead of grep. Use when asked who calls a function, whether code is dead or reachable, where something is implemented, what breaks if a symbol changes, how many implementations of a thing exist, or what changed recently — and before any broad grep/find sweep across an unfamiliar repo.
---

# Code graph queries

Grep answers "where does this string appear". Most structural questions are
not string questions, and grep answers them wrongly in a way that looks right:
it finds definitions you already knew about and misses call sites behind
re-exports, trait impls, dynamic dispatch, and macro expansion.

This skill routes structural questions to the graph, which resolves them.

## Step 0 — always do this first

**Never query the graph without checking it exists.** An unbuilt index returns
"not found" for everything, which is indistinguishable from a true negative.
Concluding "nothing calls this, it's dead" from an unbuilt index is the single
most expensive mistake available here.

```bash
savants status
```

Read the `Code index` line:

| Reports | Do this |
|---|---|
| `not built` | `savants up --repo <path>` — then proceed. Do **not** fall through to grep and answer anyway. |
| built | run the empirical staleness check below |
| `savants: command not found` | see *No binary* below |

**Staleness check.** `status` telling you an index exists does not tell you it
is current. Pick one symbol you know is recent — something from the newest
commit (`git log -1 --name-only`) — and look it up:

```bash
savants xray <recent_symbol>
```

Found → the index covers current HEAD, trust it. Not found → the index predates
your working tree; rebuild before answering (`savants up --repo <path>`, or the
`reindex` MCP tool). A stale index is more dangerous than no index, because it
answers confidently about a tree that no longer exists.

## Surface selection

Two surfaces expose the same graph. Prefer whichever is actually present —
checking takes one call and absence is silent:

1. **MCP tools** — if `savants` MCP tools appear in your available tools, use
   them. Structured results, no shell parsing.
2. **CLI** — if MCP is absent, the `savants` binary still answers everything.
   **This is the common case and it is easy to miss**: an unconfigured MCP
   server shows up as no tools at all, not as an error, so the usual failure is
   to conclude the graph is unavailable and reach for grep while a working
   binary sits on PATH.
3. **Grep** — only for the cases listed under *When grep is correct*.

## Question → query

| Question | MCP tool | CLI |
|---|---|---|
| Who calls this? | `callers` | `savants callers <fn>` |
| Where is this symbol used? | `where_used` | `savants callers <fn>` |
| **Is this dead / unreachable?** | `dead_code` | `savants callers <fn>` (no callers + not an entry point) |
| Find code that does X | `semantic_search` | `savants search "<description>"` |
| What's in this file? | `file_skeleton` | `savants skeleton <file>` |
| Full profile of a function | `function_xray` | `savants xray <fn> [-f <file>]` |
| What breaks if I change this? | `blast_radius` | `savants blast <fn> [-d <depth>]` |
| What caused this error? | `diagnose` | — |
| How does A reach B? | — | `savants path <from> <to>` |
| Circular dependencies | `import_tree` | `savants cycles` |
| Most-connected functions | `risk_score`, `radar` | `savants hotspots -n <n>` |
| Coupling between modules | `coupling_check` | — |
| What changed recently? | `recall_history` | `savants brief --since "1 day ago"` |
| Index size / coverage | `graph_stats` | `savants status` |
| Docs question | — | `savants ask "<question>"` |

Scope a search to recent work with `--since`: `savants search "retry logic" --since 2w`.

## Reachability has two axes

`callers` answers "what calls this". That is not the same question as "is this
in the artifact a customer runs", and the gap between them is where confident
wrong answers come from.

**Axis 1 — production vs test.** A symbol whose only callers are its own tests
has callers and is still dead. `callers` prints the split; read the summary
line, not the count.

**Axis 2 — build configuration.** A symbol behind an opt-in Cargo feature is
absent from any build that does not pass it, no matter how many callers it has.
`callers` reports this above the caller breakdown:

```
Requires feature(s): extras - not in a default-features build.
  'extras' is passed by: .github/workflows/ci.yml:9; omitted by: .github/workflows/release.yml:11
1 production, 0 test (direct callers)
```

Both halves are needed to answer the question that was asked. Here the call
graph says the symbol is reached from `main`, and the build config says the
release pipeline compiles without it. "It ships" would be wrong.

Read the workflow names rather than looking for a verdict: a release-profile
build in a test workflow is not the published artifact, so `callers` names
which builds pass the feature and which omit it instead of claiming whether it
ships. Deciding that requires knowing which pipeline publishes, which is yours
to judge.

If the line reads `Feature gating unknown for this symbol`, the index predates
gating capture — run `savants up` and ask again rather than treating the
absence of a gate as proof there isn't one.

## Two questions that need care

**"Is this dead code?"** Compiler dead-code warnings are not an answer in a
crate that already carries hundreds of them — new ones are invisible in the
noise, and the warning only means *unreachable from this crate's roots*, not
*unused*. Use `dead_code`, or `callers` plus a deliberate check of whether the
symbol is an entry point: `pub` API, test-only, trait impl, `#[no_mangle]`,
feature-gated, or called from another crate. A symbol with zero callers that is
re-exported in a public API is not dead.

Conversely, a symbol with production callers may still be absent from every
shipped build if it is feature-gated - check the `Requires feature(s)` line
before reporting it as live.

**"How many implementations of X are there?"** Ask `semantic_search` /
`savants search`, not grep. Grep finds the ones whose names you guessed. The
graph finds the one named differently — which is the one that matters, because
it's the one you didn't know about.

## Measured sharp edges

These were verified against a real index on 2026-10-12. They are not
hypothetical; account for them or you will report a wrong answer confidently.

- **`callers` separates production from test callers** — read the summary
  line, not the raw count. `No production callers. All 3 direct caller(s) are
  test code` is the dead-code answer; `1 production, 3 test` means it is live.
  Individual test callers carry a `[test]` tag. If callers come back
  `[unclassified]`, the index predates classification — run `savants up` and
  ask again rather than trusting the counts.
- **The snippet `callers` prints is the definition line, not the call site.**
  It will sometimes show the target's own signature, or a nearby doc comment,
  under a caller's name. Do not quote it as evidence that a call exists; cite
  the caller's `file:line` instead, or open that line to see the real call.
- **`blast` presents the caller set as a call chain.** Independent siblings get
  printed as `a -> b -> c` as though each called the next, and the `Risk:`
  verdict is derived from that chain. Use `blast` for the *set* of affected
  symbols; disregard the ordering and the risk label.
- **Semantic search (`search` / `semantic_search`) is unreliable for
  architectural questions.** Asked which implementations of a subsystem exist,
  it returned unrelated test functions at mid-range scores. Use it to find a
  *concept* when you lack a symbol name, then switch to exact-symbol queries.
  For "how many implementations of X are there", grep plus directory reading
  currently beats it.
- **Module summaries can be stopword artifacts.** Headings like
  "And/the/when module" with an "Entry point" that is a trait method are
  generated noise. Ignore them.

## When grep is correct

Use grep without apology for:

- **Exact literals** — an error string, a config key, a URL, a magic number.
- **Non-code files** — markdown, YAML, lockfiles, CI config, JSON fixtures.
- **Things that aren't symbols** — a comment, a `TODO`, a license header.
- **Languages the index doesn't cover** — check `savants status`; if a file's
  language isn't indexed, grep is the only option.
- **Verifying a graph answer** — if the graph says a symbol has one caller and
  the blast radius matters, grepping the name is a cheap second opinion.

The rule is not "never grep". It is: don't use grep to answer a reachability,
call-structure, or "does this exist anywhere" question, because for those it
returns a confident wrong answer.

## Trust rules

- **"Not found" after Step 0 is a real negative.** Before Step 0 it means
  nothing. Keep the distinction; it is the whole point of Step 0.
- **State which surface answered.** Write "`callers` reports 3 call sites" or
  "grep found 3 matches" — not a bare "there are 3 callers". The two have
  different failure modes and a reader needs to know which one they're
  trusting.
- **Don't launder a grep result as a graph result.** If the graph was
  unavailable and you fell back, say so in the answer. An unqualified
  structural claim backed by grep is the error this skill exists to prevent.
- **Partial index, partial claim.** If `status` shows the index covers a subset
  of the repo, scope the conclusion to that subset rather than generalising.

## No binary

If `savants` is not on PATH, the graph is unavailable — say so, use grep, and
label the answer as grep-derived. Do not build the tool from source as a side
effect of answering a question. In a Savants checkout a debug build may exist
at `savants-cli/target/debug/savants` and is fine to use directly.
