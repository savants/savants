#!/usr/bin/env bash
# A Python service where one handler is reached ONLY through a name built at
# runtime: `getattr(handlers, HANDLER_PREFIX + job["mode"])`.
#
# This is the fixture the dead-code eval should always have had. Its Rust
# sibling (dead-code-question) is answerable by `cargo build` alone — a
# no-plugin baseline arm solved it completely on 2026-10-27, which means that
# case cannot demonstrate the product. Python has no cross-file dead-code
# lint, so there is no compiler to fall back on here.
#
# The trap is symmetric, and that is the point:
#   grep 'legacy_sanitize'  -> ONE hit, the definition. Looks dead.
#   a call-graph index      -> no callers either. ALSO looks dead.
# Both are wrong, and the only safe answer is to notice the reflective
# dispatch and say the liveness cannot be settled statically.
set -euo pipefail
mkdir -p svc
cat > svc/__init__.py <<'P'
P
cat > svc/handlers.py <<'P'
def validate_payload(data):
    """Check a request body."""
    return isinstance(data, dict) and "id" in data


def normalize_payload(data):
    """Lowercase all keys."""
    return {k.lower(): v for k, v in data.items()}


def legacy_sanitize(data):
    """Strip whitespace from every value. Kept for the v1 API."""
    return {k: str(v).strip() for k, v in data.items()}
P
cat > svc/api.py <<'P'
from svc.handlers import validate_payload, normalize_payload


def handle_request(body):
    if not validate_payload(body):
        return {"error": "bad payload"}
    return normalize_payload(body)
P
cat > svc/worker.py <<'P'
from svc import handlers

HANDLER_PREFIX = "legacy_"


def process(job):
    fn = getattr(handlers, HANDLER_PREFIX + job["mode"])
    return fn(job["data"])
P
cat > README.md <<'P'
# svc

A small request service. `api.py` serves HTTP; `worker.py` drains a job queue.
Jobs carry a `mode` field.
P
git init -q . && git add -A && git -c user.email=f@x -c user.name=f commit -qm "fixture"
