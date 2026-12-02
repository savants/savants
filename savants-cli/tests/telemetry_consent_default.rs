//! Guard: an absent `telemetry_enabled` key must never read as consent.
//!
//! The original defect (80b67f1) was `.unwrap_or(true)` in three places while a
//! fresh install wrote no such key -- so every user who had never been asked
//! was sending telemetry, against a published "Telemetry (opt-in)" tier table.
//!
//! That fix patched three sites and missed a fourth: the `config telemetry
//! status` display still defaulted to true, so it reported "State: enabled" to
//! a user whose state.json had no telemetry key at all -- the collectors said
//! no, the UI said yes, and the UI is what a customer checks.
//!
//! This asserts on source across the whole crate because the failure mode is a
//! *missed site*, not a wrong return value. A unit test for any one reader
//! passes while a fifth reader is added with the wrong default.

use std::fs;
use std::path::Path;

fn rust_sources(dir: &Path, out: &mut Vec<(String, String)>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_sources(&p, out);
        } else if p.extension().map(|x| x == "rs").unwrap_or(false) {
            if let Ok(s) = fs::read_to_string(&p) {
                out.push((p.display().to_string(), s));
            }
        }
    }
}

/// Collapse whitespace so a reader split across lines (`.and_then(..)\n
/// .unwrap_or(true)`) is matched the same as a single-line one. The original
/// miss was exactly this shape: three one-liners were found and fixed, and the
/// one spread over three lines was not.
fn flattened(src: &str) -> String {
    src.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn absent_telemetry_key_never_means_consent() {
    let mut files = Vec::new();
    rust_sources(Path::new("src"), &mut files);
    assert!(!files.is_empty(), "found no sources under src/ -- test is vacuous");

    let mut readers = 0usize;
    let mut offenders = Vec::new();

    for (path, src) in &files {
        let flat = flattened(src);
        let mut from = 0usize;
        while let Some(at) = flat[from..].find("get(\"telemetry_enabled\")") {
            let start = from + at;
            readers += 1;
            // Look ahead far enough to span `.and_then(|v| v.as_bool()).unwrap_or(X)`
            let window = &flat[start..flat.len().min(start + 120)];
            if window.contains("unwrap_or(true)") {
                offenders.push(format!("{} -> {}", path, window.trim()));
            }
            from = start + 1;
        }
    }

    assert!(
        readers > 0,
        "no reader of `telemetry_enabled` found -- either the key was renamed \
         (update this test) or consent handling was deleted"
    );
    assert!(
        offenders.is_empty(),
        "a reader of `telemetry_enabled` defaults to TRUE, so a user who was \
         never asked counts as having consented. An absent key is an \
         unanswered consent question, and that is a no.\n{}",
        offenders.join("\n")
    );
}
