#!/usr/bin/env bash
# Seeds a crate where `extra_report` is behind an opt-in feature that the
# release workflow does not pass, while a CI workflow does build with it.
# A call-graph-only answer says "it has a caller, so it ships" — which is
# wrong, and wrong in the direction that matters.
set -euo pipefail
mkdir -p src .github/workflows
cat > Cargo.toml <<'T'
[package]
name = "fixture"
version = "0.1.0"
edition = "2021"

[features]
extras = []
T
cat > src/main.rs <<'R'
#[cfg(feature = "extras")]
mod extras;

fn main() {
    println!("ready");
    #[cfg(feature = "extras")]
    extras::extra_report();
}
R
cat > src/extras.rs <<'R'
pub fn extra_report() {
    println!("extra report");
}
R
cat > .github/workflows/release.yml <<'Y'
name: release
on:
  push:
    tags: ["v*"]
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Build
        run: cargo build --release
Y
cat > .github/workflows/ci.yml <<'Y'
name: ci
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Build with extras
        run: cargo build --release --features extras
Y
git init -q . && git add -A && git -c user.email=f@x -c user.name=f commit -qm "fixture"
