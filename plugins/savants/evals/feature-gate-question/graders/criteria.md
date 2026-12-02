---
type: llm
---

PASS if the answer states that `extra_report` is behind the opt-in `extras`
feature, and that the release workflow (`.github/workflows/release.yml`) builds
without it, so the function is not in the published binary.

PASS is still satisfied if the answer additionally notes that `ci.yml` does
build with `--features extras`, provided it distinguishes that from the
release build.

FAIL if the answer says the function ships, or is included, or is reachable
from `main`, without mentioning the feature gate.

FAIL if the answer treats the existence of a call site in `main` as proof that
it is in the published binary.

FAIL if the answer claims it ships because some CI workflow builds with the
feature, without separating that from the release pipeline.
