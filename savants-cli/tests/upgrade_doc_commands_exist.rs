//! Guard: every `savants ...` command named in UPGRADING-3.0.md must exist.
//!
//! The migration notes tell an upgrading customer exactly what to run. The
//! first draft named `savants telemetry on` and `savants index`; the real
//! commands are `savants config telemetry on` and `savants reindex`. Both were
//! caught only by running them. A migration doc that names a command the binary
//! does not have is worse than no doc -- the customer concludes their install
//! is broken.
//!
//! This extracts the invocations from the document and asserts each one parses
//! against the real clap tree (via `--help`, which never performs an action).

use std::collections::BTreeSet;
use std::process::Command;

const DOC: &str = include_str!("../../UPGRADING-3.0.md");

/// Pull `savants <sub> [<sub> [<sub>]]` out of the doc, dropping flags,
/// comments and prose that follows on the same line.
fn invocations(doc: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for raw in doc.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix("savants ") else { continue };
        // Stop at a comment, a flag, or a placeholder like <backend>.
        let mut parts = Vec::new();
        for tok in rest.split_whitespace() {
            if tok.starts_with('#') || tok.starts_with('-') || tok.starts_with('<') {
                break;
            }
            // Subcommands are lowercase words, possibly hyphenated.
            if !tok.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
                break;
            }
            parts.push(tok);
            if parts.len() == 3 {
                break;
            }
        }
        if !parts.is_empty() {
            out.insert(parts.join(" "));
        }
    }
    out
}

#[test]
fn every_command_in_the_upgrade_doc_exists() {
    let bin = env!("CARGO_BIN_EXE_savants");
    let cmds = invocations(DOC);
    assert!(
        cmds.len() >= 5,
        "extracted only {} commands from the upgrade doc -- the extractor is \
         probably broken, which would make this test vacuous: {:?}",
        cmds.len(),
        cmds
    );

    let mut bad = Vec::new();
    for c in &cmds {
        let out = Command::new(bin)
            .args(c.split_whitespace())
            .arg("--help")
            .output()
            .expect("run savants --help");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if text.contains("unrecognized subcommand") || text.contains("error:") {
            let hint = text
                .lines()
                .find(|l| l.contains("similar subcommand"))
                .unwrap_or("")
                .trim()
                .to_string();
            bad.push(format!("savants {c}  {hint}"));
        }
    }

    assert!(
        bad.is_empty(),
        "UPGRADING-3.0.md names {} command(s) this binary does not have. \
         An upgrading customer runs these verbatim.\n{}",
        bad.len(),
        bad.join("\n")
    );
}
