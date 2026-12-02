//! Telemetry must be OFF until the user says yes.
//!
//! 2026-10-23: three sites read `telemetry_enabled` with `unwrap_or(true)`.
//! A fresh install writes no such key, so every user who had never opted in
//! was sending telemetry — while `docs/feature-tiers.md` publicly lists the
//! feature as "Telemetry (opt-in)". The code broke a documented promise.
//!
//! This test reads the SOURCE rather than running the uploader, because the
//! uploader's whole job is to make a network call and a test must not. The
//! defect was a one-token default, so the token is what gets pinned.

use std::fs;
use std::path::PathBuf;

fn repo_file(rel: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("located {}: {e}", p.display()))
}

/// Every read of the consent flag, with the default it falls back to.
fn consent_defaults(src: &str) -> Vec<bool> {
    let mut out = Vec::new();
    for line in src.lines() {
        if !line.contains("telemetry_enabled") {
            continue;
        }
        // Only the reads that supply a fallback decide the unopted case.
        if let Some(i) = line.find("unwrap_or(") {
            let tail = &line[i + "unwrap_or(".len()..];
            if tail.starts_with("true") {
                out.push(true);
            } else if tail.starts_with("false") {
                out.push(false);
            }
        }
    }
    out
}

#[test]
fn telemetry_defaults_to_off_in_every_reader() {
    let mut checked = 0;
    for rel in ["src/commands/hooks.rs", "src/commands/guard.rs"] {
        let src = repo_file(rel);
        let defaults = consent_defaults(&src);
        assert!(
            !defaults.is_empty(),
            "{rel} reads telemetry_enabled but no default was found — if the \
             read moved, update this test rather than deleting it"
        );
        for d in &defaults {
            assert!(
                !d,
                "{rel} defaults telemetry to ON for a user who never opted in. \
                 An absent key is an UNANSWERED consent question, and that is a NO."
            );
        }
        checked += defaults.len();
    }
    // The defect existed in 3 places; a drop to 0 would mean this test went blind.
    assert!(
        checked >= 3,
        "expected at least 3 consent reads, found {checked} — did a reader lose \
         its default, or did the test stop finding them?"
    );
}

#[test]
fn the_public_doc_still_promises_opt_in() {
    // If the product ever decides telemetry is opt-OUT, this doc must change in
    // the same commit. The test exists so the code and the promise cannot drift.
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("docs/feature-tiers.md");
    let doc = fs::read_to_string(&p).unwrap_or_else(|e| panic!("located {}: {e}", p.display()));
    assert!(
        doc.contains("Telemetry (opt-in)"),
        "docs/feature-tiers.md no longer promises opt-in telemetry; if that is \
         deliberate, change the code default and this test together"
    );
}
