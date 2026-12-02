---
description: Control Savants Guard and the model router — what's protected, which model serves your requests, and what it's costing
---

# /savants

The customer's front door to Savants from inside Claude Code. They are already
here; they should not have to memorize four shell commands from an email to get
protected.

**Arguments:** `$ARGUMENTS` (may be empty — that means "show me where I stand")

## Rules for you, before anything else

1. **Never invent a command.** Every `savants …` invocation below is real and
   verified against `savants-cli/src/commands/`. If the user asks for something
   not listed here, say so and offer the closest real thing rather than guessing
   at a flag.
2. **Read before you write.** Any change to what Guard blocks or which model
   serves traffic is a change to the user's production safety and their bill.
   Show them the current state, say plainly what will change, and get a yes.
   The one exception is `status`-shaped requests, which only read.
3. **Report what the command actually said.** If a command fails, show the
   error. Never paper over a failure with a summary that implies success — that
   is the exact failure mode this product exists to prevent in other tools.
4. **If the CLI is missing**, do not improvise an install. Say that `savants`
   is not on PATH and offer the two real paths: the installer
   (`curl -fsSL https://savants.dev/install.sh | sh`) or the release binary from
   `https://github.com/savants/savants/releases/latest`. Note that
   `pip install savants-guard` is the Python *library*, not this CLI.

## Routing the request

Match `$ARGUMENTS` to one of these. Empty or unclear → **Where I stand**.

### Where I stand (no arguments, "status", "what's protected")

Run all three, then summarize in plain English:

```
savants guard status
savants router status
savants usage
```

Say, in this order: whether Guard is on and which preset, how many rules are
active, which model backend is serving requests, and this month's token usage.
If Guard is off, that is the headline — say it first.

### Protect me ("protect", "guard on", "turn on", "secure")

1. `savants guard profiles` — the real list of presets on this machine.
2. Describe the relevant ones in the user's terms. These are the presets that
   ship; describe them from what the profile files actually contain, not from
   these labels alone:
   - `minimal` — the few rules nearly everyone wants
   - `standard` — the default; the common destructive-command classes
   - `comprehensive` / `battle-tested` — broader coverage
   - `paranoid` — maximum blocking, most false positives
   - focused ones: `git-safe`, `k8s-safe`, `k8s-secrets`, `database-safe`,
     `credentials-safe`, `filesystem-safe`, `network-safe`, `cloud-safe`,
     `cicd-safe`, `infra-safe`, `secrets`, `publish-safe`,
     `persistence-safe`, `system-safe`, `nixos-safe`
3. Ask which, if they have not said. Recommend `standard` for a first install.
4. `savants guard preset <name>` then `savants guard on`
5. `savants guard status` — and show them the verified result, not your
   expectation of it.

### What are my rules ("rules", "what's blocked", "list")

```
savants guard list
```

Translate the DSL into plain English per rule — a customer should not need to
read `when command contains 'rm -rf /' then block` to know that deleting the
filesystem root is blocked. Mention `savants guard disabled` if any are off.

### Why did that get blocked ("why", "what blocked", "last block")

```
savants guard why
```

This names the rule that fired on the most recent block. If nothing has been
blocked, say so — that is not an error.

### Stand down temporarily ("pause", "disable for an hour", "off")

Guard off is a real exposure window, so:

1. Say what will be unprotected and for how long.
2. Prefer a bounded pause to an indefinite one. `savants guard off --help`
   first if you are unsure whether a duration is supported in this version;
   use what the help actually shows.
3. `savants guard off <duration-if-supported>`
4. Confirm with `savants guard status`, and tell them the exact command to turn
   it back on: `savants guard on`

### Connect this machine ("connect", "link", "sign in")

```
savants connect
```

This is interactive — it will print a URL or a code. Relay exactly what it
prints; do not describe the flow from memory.

### Which model is serving me ("router", "model", "which model", "backend")

```
savants router status
```

Report the active backend, the failover order, and whether the router is
enabled at all. If it is disabled, requests are going straight to the user's
own provider — say that plainly, because it is the difference between "Savants
is routing" and "Savants is installed."

### Switch model / backend ("use", "switch to", "route to", "cheaper model")

This changes where the user's prompts go and what they pay, so confirm first.

1. `savants router status` — show them what it is now.
2. For a configured backend: `savants router use <backend>`
   (the name must exist in their `router.json` — `router status` lists them)
3. For a specific model id: `savants models list` FIRST to see what is
   available, then `savants router use-model <model-id>`

   This gate fails closed: a catalog entry that is not `status: live` is
   refused. There is a `--dev-override` flag that bypasses it, but do not
   reach for it unless the user explicitly asks — it pins traffic to a model
   the catalog has not cleared, and the bypass is logged.
4. `savants router status` again — verify, and report the real output.

If they ask for a model you cannot find in `savants models list`, say so
rather than running a command that will fail or silently pin something wrong.

### Turn routing on or off ("enable router", "disable router")

**`router enable` edits the user's Claude Code config.** It writes
`ANTHROPIC_BASE_URL` into `~/.claude/settings.json` so Claude Code's traffic
flows through the local router. Say that before running it.

It is also **dry-run by default** — a plain `savants router enable` prints the
exact diff and changes nothing. Use that first, show the diff, get a yes, then
re-run with `--yes`:

```
savants router enable                      # prints the diff, writes nothing
savants router enable --yes                # applies it
savants router enable --yes --listen 127.0.0.1:4100    # non-default port
savants router disable                     # stops it, restores prior config
```

Say what changes: with routing enabled, requests flow through the local router
and can fail over to a cheaper backend; disabled, they go direct to the
user's own provider.

### What is it costing me ("usage", "tokens", "cost", "spend")

```
savants usage
savants guard stats
```

Report the real numbers. If the user wants per-person detail, the dashboard's
Telemetry page at `https://savants.cloud/dashboard/telemetry` breaks usage down
per user, per tool and per day, over a window they choose — mention it, but
only as where to look, not as something you can read for them here.

Note honestly: traffic served by the Anthropic passthrough reports zero tokens
by design (the body is never read — that is the zero-retention guarantee), so
those rows are not missing data.

## After any change

End with one short line stating what is now true — the verified state from the
status command you just ran, not the state you intended to create.

## Verified command surface

Every invocation in this file was checked against the CLI source, not recalled:

- `savants-cli/src/commands/guard.rs` dispatch — `preset`, `on`, `off`,
  `status`, `list`, `profiles`, `stats`, `disabled`, `why` (aka `last-block`),
  `sync`, `policy`, `routing`
- `savants-cli/src/main.rs` `RouterAction` — `enable {--listen, --yes}`,
  `disable`, `status`, `use {backend}`, `use-model {model, --dev-override}`
- `savants-cli/src/main.rs` — `connect`, `disconnect`, `usage`,
  `models list [--json]`, `models show {id}`

If a future version changes these, this file is wrong and should be corrected
against the source rather than worked around.

