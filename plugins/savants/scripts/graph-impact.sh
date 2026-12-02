#!/usr/bin/env bash
# PostToolUse hook: after Claude edits a file, report what the edit can reach.
#
# Exits 0 silently whenever it cannot say something useful — a hook that
# narrates its own uselessness on every edit gets turned off, and a hook that
# reports from an unbuilt index reports confident nonsense. Silence is the
# correct output for "I don't know".
set -uo pipefail

emit() { jq -n --arg c "$1" \
  '{hookSpecificOutput:{hookEventName:"PostToolUse",additionalContext:$c}}'; exit 0; }

[ "${CLAUDE_PLUGIN_OPTION_IMPACT_ON_EDIT:-true}" = "true" ] || exit 0
command -v jq >/dev/null 2>&1 || exit 0

SAVANTS="${CLAUDE_PLUGIN_OPTION_SAVANTS_BINARY:-savants}"
command -v "$SAVANTS" >/dev/null 2>&1 || exit 0

input=$(cat)
file=$(jq -r '.tool_input.file_path // empty' <<<"$input")
[ -n "$file" ] && [ -f "$file" ] || exit 0

case "$file" in
  *.rs|*.ts|*.tsx|*.js|*.jsx|*.py|*.go) ;;
  *) exit 0 ;;
esac

root=$(git -C "$(dirname "$file")" rev-parse --show-toplevel 2>/dev/null) || exit 0
rel=$(realpath --relative-to="$root" "$file" 2>/dev/null) || exit 0

# Changed line ranges on the new side of the diff. Untracked files have no
# diff to read, so there is nothing to scope the report to.
ranges=$(git -C "$root" diff --unified=0 -- "$rel" 2>/dev/null \
  | grep -oE '^@@ -[0-9,]+ \+[0-9]+(,[0-9]+)?' \
  | sed 's/.*+//' \
  | awk -F, '{s=$1; n=($2==""?1:$2); if (n>0) print s"-"(s+n-1)}')
[ -n "$ranges" ] || exit 0

# Probe the index by using it, rather than asking `savants status`. An
# unbuilt index answers "not found" for every symbol, which is
# indistinguishable from a true negative — and `status` under-reported a
# built index for a long time, so trusting it would silence this hook on
# any older savants build.
skel=$("$SAVANTS" skeleton "$rel" 2>/dev/null) || exit 0
grep -qE "L[0-9]+-[0-9]+" <<<"$skel" || exit 0

# Map each changed range onto the functions whose line span contains it.
changed=$(awk -v ranges="$ranges" '
  match($0, /L[0-9]+-[0-9]+/) {
    span = substr($0, RSTART+1, RLENGTH-1)
    split(span, se, "-"); fs = se[1]; fe = se[2]
    if (match($0, /(fn|function|def) [A-Za-z_][A-Za-z0-9_]*/)) {
      name = substr($0, RSTART, RLENGTH); sub(/^(fn|function|def) /, "", name)
      split(ranges, rs, "\n")
      for (i in rs) {
        if (rs[i] == "") continue
        split(rs[i], cr, "-")
        if (cr[1] <= fe && cr[2] >= fs) { print name; break }
      }
    }
  }' <<<"$skel" | sort -u | head -3)
[ -n "$changed" ] || exit 0

report=""
stale=0
while IFS= read -r fn; do
  [ -n "$fn" ] || continue
  out=$("$SAVANTS" callers "$fn" 2>/dev/null) || continue
  summary=$(grep -m1 -E "^(No production callers|[0-9]+ production,|[0-9]+ of [0-9]+ direct callers are unclassified)" <<<"$out")
  [ -n "$summary" ] || continue
  case "$summary" in
    *unclassified*) stale=1; continue ;;
    "No production callers"*) report="${report}  ${fn}: no production callers — this edit cannot change shipping behaviour"$'\n' ;;
    *)
      prod=$(sed 's/ production.*//' <<<"$summary")
      [ "$prod" = "0" ] && continue
      blast=$("$SAVANTS" blast "$fn" -d 3 2>/dev/null | grep -m1 -oE '[0-9]+ functions, [0-9]+ files')
      line="  ${fn}: ${prod} production caller(s)"
      [ -n "$blast" ] && line="${line}; reaches ${blast}"
      report="${report}${line}"$'\n' ;;
  esac
done <<<"$changed"

if [ "$stale" = "1" ] && [ -z "$report" ]; then
  emit "Savants: the code index predates test classification, so caller counts for ${rel} cannot be trusted. Run \`savants up --repo .\` to rebuild."
fi
[ -n "$report" ] || exit 0

emit "Savants impact report for ${rel} (from the code graph, not grep):
${report}
Caller counts exclude test callers. Use \`savants blast <fn> -d 3\` for the affected set — its printed ordering is not a real call chain."
