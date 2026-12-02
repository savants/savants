# Third-Party Notices

Savants includes third-party software. Each component remains under its own
license; the Savants licenses do not alter those terms.

The authoritative dependency sets are:
- `savants-cli/Cargo.lock` for Rust crates;
- `package-lock.json` for public Node packages;
- `packages/*/package.json` and `packages/guard-python/pyproject.toml` for
  published SDK dependencies.

Release artifacts must ship a generated notice bundle covering the exact
versions in those lockfiles. Direct runtime dependencies include (non-exhaustive
at source level): Tokio, Axum, Reqwest, Serde, Clap, Hono, Astro, React,
better-sqlite3, tree-sitter grammars, and their transitive dependencies.

Do not remove third-party copyright or license notices. For a release-specific
notice bundle, contact hello@savants.dev.
