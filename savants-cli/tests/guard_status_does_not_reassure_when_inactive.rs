//! A 0% block rate means opposite things depending on whether rules ran.
//!
//! 2026-10-27, found by running `/savants` against a real machine: the status
//! output said
//!
//!     Guard: INACTIVE (no rules loaded)
//!     ...
//!     Note: 0 blocks in 4456 events. Your guard rules are active but
//!     no dangerous actions have been attempted. This is normal for safe workflows.
//!
//! Both cannot be true, and a customer who read the second sentence would
//! believe they were protected while nothing was loaded. The note fired on
//! `blocks == 0 && total > 50` with no check that any rule existed.
//!
//! Absence of blocks is not evidence of safety when there is no rule to fire —
//! the same shape as ENGINEERING-FINDINGS rule 1, applied to a status line.
//!
//! Three states reach that note and only ONE of them means protected:
//! ACTIVE, PAUSED (rules exist, not evaluated), INACTIVE (no rules).
//!
//! Source-level because the branch is a `println!` inside a long command
//! function; asserting on the shipped strings and their guards is what keeps
//! the three apart.

use std::fs;
use std::path::PathBuf;

fn guard_source() -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/commands/guard.rs");
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("located {}: {e}", p.display()))
}

/// The body of the `blocks == 0 && total > 50` note.
fn note_block(src: &str) -> String {
    let i = src
        .find("if blocks == 0 && total > 50 {")
        .expect("the zero-block note must still exist");
    // Through the end of its else-chain: the next de-dented closing brace run.
    let rest = &src[i..];
    let end = rest
        .find("\n            }")
        .map(|j| i + j)
        .unwrap_or(src.len());
    src[i..end].to_string()
}

#[test]
fn the_reassurance_is_gated_on_the_guard_actually_running() {
    let src = guard_source();
    let note = note_block(&src);
    assert!(
        note.contains("if guard_is_active {"),
        "the reassuring sentence must be reachable ONLY when the guard is \
         active; it fired unconditionally and contradicted \"INACTIVE\""
    );
    // The reassurance itself must be inside that arm, not before it.
    let reassure = note
        .find("no dangerous actions have been attempted")
        .expect("the reassuring sentence should still exist for the ACTIVE case");
    let gate = note.find("if guard_is_active {").unwrap();
    assert!(
        gate < reassure,
        "the reassurance appears before its gate, so it is not gated"
    );
}

#[test]
fn each_of_the_three_states_says_something_different() {
    let src = guard_source();
    let note = note_block(&src);
    // ACTIVE: reassures.
    assert!(note.contains("no dangerous actions have been attempted"));
    // INACTIVE: names the real reason.
    assert!(
        note.contains("NO RULES ARE LOADED"),
        "an inactive guard must say WHY there were no blocks"
    );
    // PAUSED: rules exist but were not evaluated — saying "no rules loaded"
    // here would be a different wrong answer.
    assert!(
        note.contains("PAUSED"),
        "a paused guard has rules; it must not be told it has none"
    );
    assert!(
        note.contains("guard_is_paused"),
        "the paused case must be distinguished by its own flag"
    );
}

#[test]
fn the_flag_defaults_to_not_running() {
    // Fail closed: a state nobody thought about must not inherit "protected".
    let src = guard_source();
    assert!(
        src.contains("let mut guard_is_active = false;"),
        "guard_is_active must default to false so an unhandled state does not \
         claim protection"
    );
    assert!(src.contains("let mut guard_is_paused = false;"));
}

#[test]
fn only_the_active_branch_sets_the_flag() {
    // If any other branch set it true, the gate would be decorative.
    let src = guard_source();
    let sets: Vec<&str> = src
        .lines()
        .filter(|l| l.contains("guard_is_active = true"))
        .collect();
    assert_eq!(
        sets.len(),
        1,
        "exactly one branch may claim the guard is active, found {}: {:?}",
        sets.len(),
        sets
    );
    // And it must sit with the ACTIVE print.
    let i = src.find("guard_is_active = true").unwrap();
    let j = src.find("\"ACTIVE\".green()").expect("the ACTIVE print");
    assert!(
        j.saturating_sub(i) < 200,
        "the flag must be set where ACTIVE is printed, not elsewhere"
    );
}
