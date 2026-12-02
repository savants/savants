# What these evals do and do not prove

Measured 2026-10-27, by running each case's prompt against a **no-plugin
baseline arm** — plain Claude Code with Bash/Read/Grep/Glob and no graph.

## Both existing cases are passed by the baseline

| Case | Baseline arm | Why |
|---|---|---|
| `dead-code-question` (Rust) | **PASS** | `cargo build` prints `warning: function 'drain_queue' is never used`. rustc ships the answer. |
| `reflective-dispatch-question` (Python) | **PASS** | The fixture is 4 files / 28 lines. The agent ran `ls`, read everything, and found the `getattr` by eye. |

The Python baseline answer was not merely correct, it was better than
expected: it named the `AttributeError` that would fire in production,
noticed the docstring lined up with the worker rather than the API, and
pointed out that the `legacy_` prefix makes the whole namespace a dispatch
surface.

## What that means

**A fixture small enough to read whole cannot demonstrate a code graph.**
The graph's value is a function of scale: it wins when reading the repo is
not an option. At 28 lines, reading the repo is the cheapest correct
strategy, and an agent that picks it is behaving well, not failing.

So these two cases are **controls, not evidence**:

- A green proves the harness runs and the skill does not make answers
  *worse*. That is worth having — a plugin that degrades a correct baseline
  is the failure mode nobody checks for.
- A green does **not** prove the product helps. Do not quote these scores as
  product value. `dead-code-question` is tagged `baseline-also-passes` for
  that reason.

## What a discriminating case needs

Not yet built, and not fakeable by making the prompt harder:

1. **Scale past the context window.** Hundreds of files, so reading
   everything is not available. That is the only condition under which an
   index beats reading.
2. **A correctness trap that survives reading.** The reflective-dispatch
   shape is right; it just needs to be buried in a repo where nobody will
   stumble over it.
3. **A separate axis: cost.** Even where both arms answer correctly, the
   baseline spent turns on `ls` and full-file reads. Tokens-and-turns to a
   correct answer is a real measurement and these cases could carry it
   today — the harness reports per-run cost.

Until (1) and (2) exist, the honest statement about the graph is the one in
`plugins/savants/skills/code-graph/SKILL.md`: it answers structural
questions a text search answers wrongly. On a small repo, "read the whole
thing" is also a correct answer, and we should not pretend otherwise.

## Related: the firing rate is the prior problem

`graders/skill-fired.md` keys on `"skill":"code-graph"`. Across three
sessions on this repo the skill fired **0 times** (CLAUDE.md:52 records the
first two). The cause was not its wording: the plugin lived in `plugin/`
while Claude Code's loader scans `plugins/<name>/`, so it was never offered.
Fixed 2026-10-27 by moving it to `plugins/savants/`. Until a run shows the
grader green, assume it still is not firing.
