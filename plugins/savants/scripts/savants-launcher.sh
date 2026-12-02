#!/usr/bin/env bash
# Resolve the savants binary for the MCP server, in priority order:
#
#   1. SAVANTS_BINARY  — set from the plugin's user config, for a developer
#                        running a local build
#   2. savants on PATH — a system install (Homebrew, install.sh, cargo)
#   3. the npm package — installed into the plugin's data directory when
#                        Claude Code caches the plugin
#
# `exec` replaces this shell, so the MCP server owns stdio directly and this
# wrapper contributes nothing to the JSON-RPC stream.
set -uo pipefail

if [ -n "${SAVANTS_BINARY:-}" ] && [ -x "${SAVANTS_BINARY}" ]; then
  exec "${SAVANTS_BINARY}" "$@"
fi

if command -v savants >/dev/null 2>&1; then
  exec savants "$@"
fi

for base in "${CLAUDE_PLUGIN_DATA:-}" "${CLAUDE_PLUGIN_ROOT:-}"; do
  [ -n "$base" ] || continue
  cand="$base/node_modules/.bin/savants"
  [ -x "$cand" ] && exec "$cand" "$@"
done

echo "savants: no binary found. Install it with one of:" >&2
echo "  npm install -g @savants.dev/cli" >&2
echo "  brew install savants/tap/savants" >&2
echo "or set the 'savants binary' path in this plugin's configuration." >&2
exit 127
