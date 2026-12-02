//! Every published CLI artifact must declare FSL, and carry the text.
//!
//! 2026-10-23: the repo LICENSE said FSL-1.1-ALv2 while all seven npm CLI
//! packages said Apache-2.0 and savants-cli/Cargo.toml had no `license`
//! field at all. A recipient is bound by the licence in the artifact they
//! received, so the restrictive terms applied to nobody — the permissive
//! string in the package is what a competitor would rely on, and both
//! Apache-2.0 and MIT expressly allow a competing commercial service.
//!
//! The Guard SDK is deliberately excluded: CONTRIBUTING.md:100 states the
//! split as "FSL-1.1-Apache-2.0 license (CLI) or MIT license (Python SDK)",
//! and Guard is the adoption surface. This test pins the CLI half only, and
//! fails if a Guard package is ever folded into the CLI set by accident.

use std::fs;
use std::path::{Path, PathBuf};

/// The SPDX identifier. Verified present in the SPDX license list, and
/// accepted by `npm pack` and `cargo package` without a warning.
const SPDX: &str = "FSL-1.1-ALv2";

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// Every npm package directory that ships CLI or router code.
fn cli_package_dirs() -> Vec<PathBuf> {
    let pkgs = workspace_root().join("packages");
    let mut out = Vec::new();
    let entries = fs::read_dir(&pkgs)
        .unwrap_or_else(|e| panic!("located {}: {e}", pkgs.display()));
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        // `cli` is the launcher wrapper; `cli-<platform>` carry the binary.
        if name == "cli" || name.starts_with("cli-") {
            if e.path().join("package.json").is_file() {
                out.push(e.path());
            }
        }
    }
    out.sort();
    out
}

fn field(json: &str, key: &str) -> Option<String> {
    // Minimal extraction: these manifests are hand-maintained and flat.
    let needle = format!("\"{key}\"");
    let i = json.find(&needle)?;
    let rest = &json[i + needle.len()..];
    let colon = rest.find(':')?;
    let after = &rest[colon + 1..];
    let q1 = after.find('"')?;
    let q2 = after[q1 + 1..].find('"')?;
    Some(after[q1 + 1..q1 + 1 + q2].to_string())
}

#[test]
fn every_cli_package_declares_fsl() {
    let dirs = cli_package_dirs();
    assert!(
        dirs.len() >= 7,
        "expected the wrapper plus 6 platform packages, found {} — if a \
         platform was added or removed, update this count deliberately",
        dirs.len()
    );
    for d in &dirs {
        let p = d.join("package.json");
        let raw = fs::read_to_string(&p).unwrap_or_else(|e| panic!("located {}: {e}", p.display()));
        let name = field(&raw, "name").unwrap_or_default();
        let lic = field(&raw, "license").unwrap_or_else(|| {
            panic!("{name} has no `license` field; an absent licence is not a permissive one, it is ambiguous")
        });
        assert_eq!(
            lic, SPDX,
            "{name} declares {lic:?}. A recipient is bound by the licence in \
             the artifact they received — a permissive string here allows the \
             competing use the repo LICENSE forbids."
        );
    }
}

#[test]
fn every_cli_package_actually_ships_the_licence_text() {
    // Listing LICENSE in `files` while the file is absent publishes a package
    // whose declared licence has no text. All seven were in exactly that
    // state when this test was written.
    for d in cli_package_dirs() {
        let raw = fs::read_to_string(d.join("package.json")).expect("manifest readable");
        let name = field(&raw, "name").unwrap_or_default();
        let lf = d.join("LICENSE");
        assert!(
            lf.is_file(),
            "{name} declares a licence but ships no LICENSE file at {}",
            lf.display()
        );
        let text = fs::read_to_string(&lf).expect("licence readable");
        assert!(
            text.contains("Functional Source License"),
            "{name}'s LICENSE is not the FSL text"
        );
        assert!(
            raw.contains("\"LICENSE\""),
            "{name} ships a LICENSE file but does not list it in `files`, so \
             npm will omit it from the tarball"
        );
    }
}

#[test]
fn the_crate_declares_fsl() {
    let p = workspace_root().join("savants-cli/Cargo.toml");
    let raw = fs::read_to_string(&p).unwrap_or_else(|e| panic!("located {}: {e}", p.display()));
    let line = raw
        .lines()
        .find(|l| l.trim_start().starts_with("license ") || l.trim_start().starts_with("license="))
        .expect("savants-cli/Cargo.toml must declare a license");
    assert!(
        line.contains(SPDX),
        "crate licence line is {line:?}, expected {SPDX}"
    );
}

#[test]
fn the_guard_sdk_is_deliberately_not_fsl() {
    // The split is intentional (CONTRIBUTING.md:100). This test exists so
    // that "relicense everything to FSL" cannot silently sweep up the
    // adoption surface, and so the decision stays visible.
    let p = workspace_root().join("packages/guard/package.json");
    if !p.is_file() {
        return; // package removed; nothing to assert
    }
    let raw = fs::read_to_string(&p).expect("guard manifest readable");
    let lic = field(&raw, "license").expect("guard declares a licence");
    assert_eq!(
        lic, "MIT",
        "the Guard SDK is MIT by decision (CONTRIBUTING.md:100). If that \
         changed, change CONTRIBUTING.md in the same commit."
    );

    let contributing = fs::read_to_string(workspace_root().join("CONTRIBUTING.md"))
        .expect("CONTRIBUTING.md readable");
    assert!(
        contributing.contains("Guard SDK") && contributing.contains("MIT"),
        "CONTRIBUTING.md no longer documents the FSL/MIT split"
    );
}

#[test]
fn the_repo_licence_is_the_fsl_the_packages_name() {
    let p = workspace_root().join("LICENSE");
    let text = fs::read_to_string(&p).unwrap_or_else(|e| panic!("located {}: {e}", p.display()));
    assert!(text.contains("Functional Source License, Version 1.1"));
    assert!(
        text.contains(SPDX),
        "the LICENSE file must self-declare {SPDX} so the SPDX id and the text agree"
    );
    // The clause that does the work. If this wording is ever softened, the
    // protection the packages point at is gone.
    assert!(
        text.contains("Competing Use"),
        "the FSL text no longer restricts Competing Use"
    );
}

#[test]
fn no_published_cli_artifact_still_says_permissive() {
    // Belt and braces: scan the manifests for the strings that were there.
    for d in cli_package_dirs() {
        let raw = fs::read_to_string(d.join("package.json")).expect("manifest readable");
        for bad in ["\"Apache-2.0\"", "\"MIT\""] {
            assert!(
                !raw.contains(bad),
                "{} still contains {bad} — a leftover permissive declaration",
                d.display()
            );
        }
    }
}
