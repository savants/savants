# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [3.7.3] - 2026-11-29 — CLI

### Added

- **`savants down`** — the inverse of `savants up`. It is idempotent, removes
  only Savants-owned hooks and permissions, keeps the local index unless
  `--purge` is explicit, and can emit a machine-readable report with `--json`.
- **Bare `savants`** now prints the core command map instead of clap's help
  wall; `savants advanced` lists the intentionally hidden commands.
- The public Pro Coder and Ludicrous rate card now matches the published
  `$0.35 / $0.007 / $1.38` and `$1.38 / $0.028 / $5.52` per 1M stickers.

### Changed

- The short command surface is now `up`, `down`, `status`, `doctor`, `advanced`
  and the existing connect/guard/model tools. Long-tail commands moved behind
  `savants advanced` without losing their entry points.
- The statusline retains the Savants tier label and handles narrow terminal
  widths without dropping the model.

### Fixed

- `up` writes a teardown manifest so `down` can distinguish files it created
  from files that already existed.
- Router meter pricing covers the named 1017 model aliases and Ultra-fast mode.

## [3.0.0] - 2026-10-29 — CLI

The versions below this entry are the `savants-guard` **Python SDK**. This is
the first CLI release recorded here; the CLI had no changelog before 3.0.0,
which is why nothing documented the breaking changes between `2.x` and this
release.

**Full upgrade notes, including what to run: [UPGRADING-3.0.md](UPGRADING-3.0.md)**

### Security

- **The PreToolUse hook executed the commands it was blocking.** A "dry-run
  preview" substituted the verb of a destructive command (`kubectl apply` →
  `kubectl diff`) and ran the result through `sh -c`, so
  `kubectl apply -f x.yaml; touch /tmp/PROOF` created the file — from inside
  the component whose only job is to decide whether a command may run. Verb
  substitution cannot neutralise `;`, `&&`, `$( )` or a backtick. The preview
  is **removed**, not escaped: a guard cannot execute the thing it is deciding
  about.
- It also swallowed real blocks: a command the preset must block returned
  `permissionDecision: ask`, exit 0, because the preview short-circuited ahead
  of the rule.

### Removed

- **The dry-run preview.** `terraform apply`, `kubectl apply`, `helm
  upgrade`/`install`, `pulumi up` and `ansible-playbook` no longer show a
  plan/diff. The `standard` preset now carries `ask` rules for all of them, so
  you are still prompted — without anything being executed to produce the
  prompt.
- **`BackendKind::Byo`.** A hand-edited `router.json` could point this router's
  failover, health checking and API translation at any upstream. **If your
  `router.json` contains a `byo` backend, remove it** — see the upgrade notes.

### Changed — defaults you may be relying on

- **Telemetry is off unless you explicitly opted in.** The code read
  `telemetry_enabled` with `.unwrap_or(true)` and a fresh install never wrote
  the key, so it was effectively ENABLED for everyone while the published tier
  table promised opt-in. An absent key is an unanswered consent question, and
  that is a no. The installer no longer writes the key either — it previously
  set it to `true` on every fresh install, and could flip a user who had
  explicitly opted out.
- Two client-supplied free-text fields (your guard rule DSL text and a redacted
  command snippet) are **no longer collected**.
- Guard: `then allow` now actually allows; a malformed rule is reported instead
  of vanishing; a half-evaluated blocking rule fails closed instead of
  permitting; `production_safety()` applies when used as documented.

### Fixed

- `savants --version` carries edition build metadata (`3.0.0+oss`). If you parse
  it, strip the `+suffix` before comparing — SemVer §10 excludes build metadata
  from equality. Both installers and the release gate had this bug and so never
  recognised a current install; the Windows installer hard-failed on it.
- Graph: call edges are resolved at index time with stored confidence, calls are
  extracted from the AST rather than a regex, `callers` distinguishes provable
  from candidate matches, `path` no longer walks edges backwards, and `cycles`
  walks resolved edges only. **`savants reindex` is required once per repo.**
- Published artifact metadata now matches the repository licence.
- `savants doctor` is new: it checks what breaks silently and exits non-zero.

### Known limitations

`hotspots` and the Hub Functions section of `overview` rank over roughly 11%
edge resolution and can attribute precise but wrong `file:line` locations — do
not act on their rankings. `cycles` is fixed but inexact. Some commands exit 0
on failure. See the upgrade notes for the full list.

## [0.4.0] - 2026-06-25

### Added
- **Framework integrations**: LangChain callback, CrewAI hook, OpenAI Agents SDK guardrail (`savants_guard.integrations`)
- **Risk scoring**: `RiskContext`, `file_risk()`, `change_size()`, `risk_aware_safety()` preset
- **Audit trail API**: `GET /api/v1/guard/export` (CSV/JSON), `GET /api/v1/guard/stats`
- **Analytics dashboard**: `savants.cloud/dashboard/guard-analytics` with metrics, top rules, daily chart
- **MCP Security Monitor**: `savants mcp audit`, `savants mcp stats`, MCP call logging
- **Cloud sync**: `savants guard sync` pushes local events to Savants Cloud
- **Enforcement log**: events written to `guard_enforcement_log` table for compliance

### Changed
- Guard profiles use soft actions: `suggest`, `rewrite`, `ask` alongside `block`
- Standard profile: `git push --force` rewrites to `--force-with-lease`, `chmod 777` suggests `755`
- PyPI README now includes full documentation (action types, presets, DSL operators, integrations)

## [0.3.0] - 2026-06-25

### Added
- **PyPI README**: comprehensive documentation visible on pypi.org/project/savants-guard
- Fixed GitHub repo URLs (savants-dev → savants)
- Fixed Cloudflare AI bot protection blocking docs access

## [0.2.0] - 2026-06-25

### Added
- **Soft actions**: `suggest`, `rewrite`, `ask` in addition to `block`
- **Session memory**: user approvals remembered for 8 hours
- **Cooloff**: rules escalate from block → ask after 3 blocks in 5 minutes
- **Pause/resume**: `savants guard off 10m`, `savants guard on`, `SAVANTS_GUARD=off`
- **Disable rules**: `savants guard disable 3` (by number or keyword)
- **Guard status**: `savants guard status` shows active/paused/inactive
- **Secret detection**: content-level scanning for API key patterns (sk_live_, ghp_, AKIA)
- **GuardResult.suggestion**: carries message from suggest/rewrite/ask actions

## [0.1.0] - 2026-06-20

### Added
- Initial release of savants-guard Python SDK
- DSL parser with 16 operators (eq, neq, gt, contains, starts_with, etc.)
- `create_guard()`, `guard.check()`, `guard.wrap()` decorator
- Presets: `production_safety()`, `spend_limit()`, `business_hours()`, `deploy_safety()`
- Managed mode with cloud rule sync and event batching
- 9 composable guard profiles (minimal, standard, paranoid, secrets, git-safe, infra-safe, publish-safe, k8s-safe, k8s-secrets)
- Claude Code PreToolUse hook integration
- Auto-install via `curl -fsSL savants.sh | sh`
