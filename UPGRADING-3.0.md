# Upgrading to 3.0.0

`3.0.0` is the first release of the unified CLI. It carries **19 breaking
changes** accumulated over 155 commits since `2.23.22`, which is why the major
digit moved — several of them change a default that was wrong, and you should
know which ones touch you before you upgrade.

Most of these are corrections. Three of them change behaviour you may have been
relying on without knowing it, and those are first.

## Read these three

### Telemetry is now off unless you turned it on

The code read `telemetry_enabled` with `.unwrap_or(true)` in three places, and a
fresh install never wrote that key — so the effective setting was ENABLED for
everyone, while `docs/feature-tiers.md` published "Telemetry (opt-in)".

An absent key is an unanswered consent question, and an unanswered consent
question is a no. After upgrading, telemetry is **off** unless
`~/.savants/state.json` explicitly contains `"telemetry_enabled": true`.

If you were (unknowingly) sending telemetry and want to keep doing so:

```sh
savants config telemetry status   # what it is now
savants config telemetry on       # explicit opt-in
```

No action needed if you want it off. **(`80b67f1`)**

`config telemetry status` also had the wrong default and reported
`State: enabled` for an install that had never opted in — the collectors said
no while the display said yes. Fixed in this release, so the status you read is
the state that applies.

### Two client-supplied free-text fields are no longer collected

`POST /api/v1/telemetry` is unauthenticated and `telemetry_events` has no
trustworthy `org_id`, yet it persisted your guard rule DSL text and a redacted
snippet of the shell command that fired the rule. Client-side redaction reduced
that exposure; it did not remove it. Both fields are gone.

If you built dashboards on either column, they will now be empty. **(`161a1bb`)**

### `BackendKind::Byo` is removed

`{"kind": "byo", "endpoint": "..."}` deserialized straight out of
`~/.savants/router.json`. Nothing in the CLI ever offered it — `savants router
--help` has never had an endpoint flag — but a hand-edited config could point
this router's failover, health checking, API translation and limit detection at
any upstream.

**If your `router.json` contains a `byo` backend, the router will not start.**
Remove that entry and select a configured backend instead:

```sh
savants router status          # lists the backends available to you
savants router use <backend>
```

**(`15beefb`)**

## Guard

Three guard fixes change what a rule *does*. If you wrote custom rules, re-read
them after upgrading — a rule that silently did nothing may now take effect.

| Change | Effect | Commit |
|---|---|---|
| `then allow` was inert | An `allow` rule now actually allows. A malformed rule used to vanish silently; it is now reported. | `21fccfd` |
| A half-answered blocking rule was a silent allow | A rule that could not be fully evaluated now fails closed instead of permitting the command. | `df6a663` |
| `production_safety()` was inert as documented | The preset now applies when used the documented way. | `9fdb9ff` |
| Guard rules bumped to 0.5.0 | The preset key the loader reads was wrong; presets now load. Re-run `savants guard preset <name>` to pick up the current ruleset. | `cc5baaa` |

### The dry-run preview is gone

Destructive commands with a "safe" preview mode (`kubectl apply`,
`terraform apply`, `helm upgrade`, `pulumi up`, `ansible-playbook`) used to
show a plan/diff and ask before proceeding. That feature executed the command
under inspection through `sh -c`, which made the component whose only job is to
*prevent* execution into an execution primitive — verb substitution does not
neutralise `; payload`, `&&`, `$( )` or a backtick.

It was removed rather than escaped. Those commands now go straight to the guard
rules, which block or allow them per your active preset. **If you relied on the
preview as a confirmation step, add an explicit rule instead:**

```
when tool eq 'Bash' and command contains 'terraform apply' then ask
```

**(`9cd3846`)**

## Graph and indexing

These change the **numbers** the graph commands report. Earlier values were, in
several cases, wrong.

| Change | Effect | Commit |
|---|---|---|
| Call edges resolved at index time, with stored confidence | **Re-index required**: `savants reindex` once per repo after upgrading. Older indexes lack the confidence field and will under-report. | `c2b172e` |
| Calls extracted from the AST, not a regex | Fewer false edges. Counts will drop; the new ones are provable. | `c22db38` |
| `callers` reported 167 where 2 were provable | `callers` now distinguishes provable from candidate matches instead of reporting a single confident number. | `190fb8a` |
| `path` walked edges backwards | `path` output was not a call path. It is now. | `b10946a` |

If a dashboard or script asserts on specific graph counts, expect them to move.

## Packaging and licence

| Change | Effect | Commit |
|---|---|---|
| Published CLI artifacts said Apache-2.0 while the repo said FSL | Artifact metadata now matches the repository licence. Check this if your compliance tooling pinned the old string. | `1c977cd` |
| Open-core boundary drawn | The public package is the client. Server-side components are not in the published artifact. | `8cafab4` |
| Default-features build was broken | `cargo build` with no feature flags now works. | `ba5d448` |
| EE router engine grafted onto the unified tree | One binary, edition-tagged. `--version` prints e.g. `3.0.0+oss` or `3.0.0+ee`. | `eb6ca18` |

### `--version` now carries build metadata

If you parse `savants --version`, strip the `+edition` suffix before comparing —
SemVer §10 excludes build metadata from version equality:

```sh
savants --version | cut -d' ' -f2 | cut -d+ -f1
```

The repo installers and the release gate had this exact bug: they compared the
raw string and so never recognised a current install. **(`403ee06`)**

## Router privacy

Three changes stop the router naming its upstream provider to a customer, in
responses and in two previously-unauthenticated error bodies. Backends are
advertised as hashed aliases. If you keyed logic off a provider name in router
output, it is no longer there. **(`40adcac`, `8ad2ea8`, `e814bf3`)**

## Known limitations shipping in 3.0.0

Stated plainly so you can judge what to trust:

- **`hotspots` and the Hub Functions section of `overview` are unreliable.**
  They rank over roughly 11% edge resolution and attribute precise but wrong
  `file:line` locations — e.g. a function reported with hundreds of callers that
  grep shows has none, because unresolved callees collapse onto one node keyed
  by bare name. Do not act on their rankings.
- **`cycles` is fixed but not exact.** It now walks resolved edges only (7
  reported cycles → 2 on this repository). Nodes are keyed by `(name, file)`, so
  a production function and a `#[test] fn` of the same name in the same file's
  inline test module cannot be separated and can still read as a cycle.
- **A third-party guard profile path can traverse** (`@evil/../guard-rules`) and
  overwrite the active ruleset while `savants guard status` still reports
  ACTIVE. Only install profiles you trust.
- **Some commands exit 0 on failure**: `plan` can report ready, and `usage` can
  exit successfully, when the underlying operation did not work. Do not gate
  automation on their exit codes alone.
- **`mcp install` writes a config that exits 1.** Run `savants doctor` after
  installing; it names the remedy.

## After upgrading

```sh
savants doctor        # checks the things that break silently; non-zero if any fail
savants reindex       # required per repo: graph schema changed
savants guard status  # confirm your preset still loads
savants router status # confirm no `byo` backend remains
```

`savants doctor` is new in this release and is the fastest way to find out
whether your install is in one of the states above.
