# @savants.dev/cli

Graph-first code intelligence. Answers structural questions about a codebase —
who calls this, is this reachable, what breaks if I change it — from a code
graph rather than text search.

This package installs the prebuilt `savants` binary for your platform. No
compiler and no install script required.

## Install

```bash
npm install -g @savants.dev/cli
savants up --repo .        # build the index for the current repo
savants status             # confirm it built
```

Or run it without installing:

```bash
npx @savants.dev/cli status
```

## Use it

```bash
savants callers <function>     # who calls this, split into production vs test
savants blast <function>       # what a change to it can reach
savants skeleton <file>        # functions, classes and types, without bodies
savants search "retry logic"   # find code by description
savants path <from> <to>       # how one function reaches another
```

`savants callers` reports production and test callers separately, so a symbol
reached only from its own tests is identified as unreachable from shipping
code rather than counted as used.

## With Claude Code

The `savants` plugin bundles a skill, two review agents, an MCP server and an
after-edit impact report:

```
/plugin install savants@savants
```

Installed that way, Claude Code fetches this package for you — there is
nothing else to set up.

To wire the MCP server into another client manually:

```bash
savants mcp install --tool claude    # or cursor, zed
```

## Platform support

Prebuilt binaries are published for linux-x64, linux-arm64, darwin-x64,
darwin-arm64 and win32-x64. npm downloads only the one matching your machine.

On a platform without a prebuilt binary, build from source:

```bash
cargo install --git https://github.com/savants/savants savants
```

## Links

- Documentation — https://savants.dev
- Source — https://github.com/savants/savants
- License — FSL-1.1-ALv2 (source-available; converts to Apache 2.0 two years after release)
