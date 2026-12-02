#!/usr/bin/env bash
# Monitor: notify once when the code index falls behind the working tree.
#
# Monitors cannot read user config, so this resolves `savants` from PATH only.
# It reports on transitions, never on a steady state — a monitor that reprints
# the same line every minute is noise the user learns to ignore.
set -uo pipefail
command -v savants >/dev/null 2>&1 || exit 0
command -v git >/dev/null 2>&1 || exit 0
root=$(git rev-parse --show-toplevel 2>/dev/null) || exit 0
# Index files are keyed by the origin remote's basename, falling back to the
# directory name — matching detect_repo_name() in the CLI. Using the directory
# name alone looks for the wrong file in any worktree or clone.
origin=$(git -C "$root" remote get-url origin 2>/dev/null || true)
if [ -n "$origin" ]; then
  repo=$(basename "$origin"); repo=${repo%.git}
else
  repo=$(basename "$root")
fi
index="$HOME/.savants/code-index/${repo}.json"

last=""
while :; do
  if [ ! -f "$index" ]; then
    state="missing"
  else
    newer=$(find "$root" \
      \( -name .git -o -name target -o -name node_modules -o -name dist \) -prune -o \
      -type f \( -name '*.rs' -o -name '*.ts' -o -name '*.tsx' -o -name '*.py' -o -name '*.go' \) \
      -newer "$index" -print -quit 2>/dev/null)
    [ -n "$newer" ] && state="stale" || state="fresh"
  fi

  if [ "$state" != "$last" ]; then
    case "$state" in
      missing) echo "Savants code index is not built for ${repo}. Structural queries (callers, blast, dead code) will return \"not found\" for every symbol until you run: savants up --repo ." ;;
      stale)   echo "Savants code index for ${repo} is behind the working tree. Caller and blast-radius answers describe an older tree — run \`savants up --repo .\` before relying on them." ;;
      fresh)   [ -n "$last" ] && echo "Savants code index for ${repo} is current again." ;;
    esac
    last="$state"
  fi
  sleep 60
done
