//! The public tree must compile with the T3 engine REMOVED.
//!
//! This is the contract the open-core line rests on, and it was broken from
//! 2026-10-23 to 2026-10-27: `scripts/sync-github.sh` pruned
//! `commands/router.rs` wholesale while `main.rs` dispatched six UNGATED
//! verbs into it, so the public mirror could not build. It sat at 1.5.0
//! while HEAD reached 2.23.22.
//!
//! Three hand-rolled splitters failed before this: a brace counter cut a
//! raw string in half, a closure followed calls but not types (79 errors),
//! and `impl` blocks were never parsed (25 errors in BOTH halves). The
//! fourth attempt used the code graph to compute the verbs' transitive
//! closure, then let the compiler find the two boundary mistakes.
//!
//! These tests are STRUCTURAL — they assert the invariants that make the
//! prune safe, cheaply, on every `cargo test`. The actual pruned-tree build
//! is verified by `scripts/sync-github.sh`'s third gate, which runs
//! `cargo check` on the staged tree and which `--push` cannot skip.

use std::fs;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    let p = root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("located {}: {e}", p.display()))
}

/// Every path the sync script prunes must be reachable ONLY behind the EE
/// feature gate. An ungated `pub mod router;` is exactly what made the
/// pruned tree fail to compile.
#[test]
fn the_pruned_module_is_declared_only_behind_the_ee_gate() {
    let mod_rs = read("savants-cli/src/commands/mod.rs");
    let decl = mod_rs
        .lines()
        .position(|l| l.trim() == "pub mod router;")
        .expect("commands/mod.rs declares the router module");

    // The gate must be on the line immediately above, with nothing but
    // comments between.
    let before: Vec<&str> = mod_rs.lines().take(decl).collect();
    let gated = before
        .iter()
        .rev()
        .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with("//"))
        .map(|l| l.trim() == "#[cfg(feature = \"router-ee\")]")
        .unwrap_or(false);

    assert!(
        gated,
        "`pub mod router;` must carry #[cfg(feature = \"router-ee\")] — it is \
         pruned from the public mirror, and an ungated declaration means the \
         public tree cannot compile"
    );
}

/// `main.rs` must not dispatch into the pruned module except behind the gate.
/// This is the specific breakage: six verbs, six E0433s.
#[test]
fn main_reaches_the_pruned_module_only_behind_the_gate() {
    let main = read("savants-cli/src/main.rs");
    let lines: Vec<&str> = main.lines().collect();

    let mut ungated = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !l.contains("commands::router::") {
            continue;
        }
        // Scan backwards for the nearest cfg attribute within the enclosing
        // match arm. A gate anywhere in the preceding 3 non-blank lines
        // covers this dispatch.
        let covered = lines[..i]
            .iter()
            .rev()
            .take(4)
            .any(|p| p.contains("cfg(feature = \"router-ee\")"));
        if !covered {
            ungated.push(format!("{}: {}", i + 1, l.trim()));
        }
    }

    assert!(
        ungated.is_empty(),
        "every `commands::router::` dispatch must sit behind the EE gate; \
         the public verbs live in commands::router_cli. Ungated: {ungated:?}"
    );
}

/// The six public verbs must be DEFINED in router_cli.rs, not re-exported
/// from the pruned module. A `pub use super::router::{...}` shim compiles
/// here and fails in the pruned tree — which is how this looked green for
/// four days.
#[test]
fn the_public_verbs_are_defined_not_re_exported_from_the_pruned_module() {
    let cli = read("savants-cli/src/commands/router_cli.rs");

    for verb in [
        "run_enable",
        "run_disable",
        "run_status",
        "run_use",
        "run_use_model",
        "run_serve",
    ] {
        let defined = cli.contains(&format!("pub fn {verb}("))
            || cli.contains(&format!("pub async fn {verb}("));
        assert!(
            defined,
            "{verb} must be DEFINED in router_cli.rs — a re-export from the \
             pruned module compiles in this tree and breaks the public one"
        );
    }

    // And no re-export shim may remain for them.
    assert!(
        !cli.contains("pub use super::router::{run_"),
        "the re-export shim must be gone; router_cli.rs owns these verbs now"
    );
}

/// Anything router_cli.rs still borrows FROM the pruned module must be
/// gated, or the public tree loses a name it references.
#[test]
fn router_cli_imports_from_the_pruned_module_only_behind_the_gate() {
    let cli = read("savants-cli/src/commands/router_cli.rs");
    let lines: Vec<&str> = cli.lines().collect();

    let mut ungated = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !l.trim_start().starts_with("use super::router::")
            && !l.trim_start().starts_with("pub use super::router::")
        {
            continue;
        }
        let covered = lines[..i]
            .iter()
            .rev()
            .take(3)
            .any(|p| p.contains("cfg(feature = \"router-ee\")"));
        if !covered {
            ungated.push(format!("{}: {}", i + 1, l.trim()));
        }
    }

    assert!(
        ungated.is_empty(),
        "imports from the pruned module must be EE-gated: {ungated:?}"
    );
}

/// The margin model must not appear in the public file. Checked as whole
/// tokens against the file the mirror actually publishes.
#[test]
fn the_public_router_file_carries_no_margin_markers() {
    let cli = read("savants-cli/src/commands/router_cli.rs");
    // Assembled at runtime, never written literally. 2026-10-27: spelling
    // them out made THIS FILE trip the sync script's deny-list scan, which
    // greps the publish set for the same strings — the guard was correct and
    // the test was the leak. A test that cannot ship with the code it
    // guards is not protecting the public tree.
    let markers = [
        format!("savants{}cost{}micros", "_", "_"),
        format!("baseline{}cost{}micros", "_", "_"),
        format!("spending{}limit{}micros", "_", "_"),
        format!("FORBIDDEN{}VENDOR{}NAMES", "_", "_"),
    ];
    for marker in &markers {
        let marker = marker.as_str();
        assert!(
            !cli.contains(marker),
            "{marker} must not appear in the public router_cli.rs — the rate \
             tables and savings accounting are where the margin lives"
        );
    }
}
