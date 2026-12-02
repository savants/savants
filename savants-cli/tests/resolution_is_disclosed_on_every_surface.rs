//! Every surface that reports a caller count must disclose its resolution.
//!
//! 2026-10-28, found by RE-RUNNING the pandas evaluation after fixing
//! `callers`. The fix landed on one surface and `xray` -- the more-used
//! command -- still printed "Callers (167)" in silence where 2 of 298 call
//! sites resolve. Measured, not supposed
//! (docs/measurements/2026-10-28-pandas-eval.md).
//!
//! WHY THIS IS A SOURCE-LEVEL TEST AND NOT A UNIT TEST.
//! The unit tests around `resolution_disclosure` verify that it RENDERS the
//! right text, and all nine of them stayed green when the xray call site was
//! deleted -- because the function was still correct, just never called. A
//! mutation round proved that gap: removing `lines.extend(resolution_
//! disclosure(..))` from xray failed nothing. The defect is the WIRING, so
//! the test has to assert the wiring exists.
//!
//! Adding a new caller-reporting surface without a disclosure call will fail
//! here, which is the point: this is the second time the same omission
//! shipped.

use std::fs;
use std::path::PathBuf;

fn tools_src() -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("commands")
        .join("tools.rs");
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("located {}: {e}", p.display()))
}

#[test]
fn the_disclosure_helper_exists_and_is_not_dead_code() {
    let src = tools_src();
    assert!(
        src.contains("fn resolution_disclosure("),
        "the disclosure helper is gone; every caller count is now unqualified"
    );
    let calls = src.matches("resolution_disclosure(&").count();
    assert!(
        calls >= 2,
        "expected the disclosure to be wired into BOTH callers and xray, \
         found {calls} call site(s). Fixing one surface and not its sibling \
         is exactly how this shipped twice."
    );
}

#[test]
fn every_caller_count_is_preceded_by_a_disclosure_call() {
    // Each surface that prints a caller count must call the disclosure
    // BEFORE it. Checked positionally in the source: a disclosure emitted
    // after the count gets skimmed past, which is how the pandas evaluation
    // mis-scored two xray results in the first place.
    let src = tools_src();

    // Scoped to each function's OWN body. A first draft searched the whole
    // file before the count marker and both mutations survived: `rfind`
    // found the OTHER surface's call site and passed while xray's was
    // deleted. Search inside the function that prints the count, or the test
    // proves nothing.
    for (surface, fn_sig, count_marker) in [
        ("callers", "fn callers_local(", "\"\\nDirect callers ({}):\""),
        ("xray", "fn xray_local(", "\"Callers ({}):\""),
        // blast derives a RISK LABEL from the caller count, so an inflated
        // count becomes an inflated risk -- "Critical (399 callers)" on
        // pandas where 12 of 202 resolve and the callers are benchmarks.
        ("blast", "fn blast_local(", "\"Risk: {} ({} callers"),
    ] {
        let fn_at = src
            .find(fn_sig)
            .unwrap_or_else(|| panic!("{surface}: no {fn_sig} in tools.rs"));
        // The next top-level `fn ` at column 0 ends this function's body.
        let rest = &src[fn_at + fn_sig.len()..];
        let body_end = rest.find("\nfn ").unwrap_or(rest.len());
        let body = &rest[..body_end];

        let count_at = body.find(count_marker).unwrap_or_else(|| {
            panic!("{surface}: no caller-count line matching {count_marker} in its own body")
        });
        let disclosure_at = body[..count_at]
            .rfind("resolution_disclosure(&")
            .unwrap_or_else(|| {
                panic!(
                    "{surface} prints a caller count with no preceding \
                     resolution_disclosure() call IN ITS OWN BODY -- the count \
                     reads as authoritative when most edges are name matches"
                )
            });
        assert!(
            disclosure_at < count_at,
            "{surface}: the disclosure must be emitted before the count"
        );
    }
}

#[test]
fn the_disclosure_names_an_upper_bound_rather_than_a_count() {
    // The wording is load-bearing. "167 callers" with a footnote reads as a
    // count; the fix is that the number is an UPPER BOUND and says so.
    let src = tools_src();
    assert!(
        src.contains("UPPER BOUND"),
        "the disclosure no longer tells the reader the number is an upper bound"
    );
    assert!(
        src.contains("provably calling the definition in"),
        "the --file case must report how many callers provably reach THAT \
         definition; that is the number a reader actually wants"
    );
}


#[test]
fn blast_labels_both_directions_explicitly() {
    // 2026-10-28: the caller tree was headed "Call chain:" while walking
    // UPWARD, so it read as the downstream chain. `blast read_json` for an
    // issue about what read_json CALLS presented 399 benchmark callers under
    // a heading that implied the opposite
    // (docs/measurements/2026-10-28-pandas-eval.md). Direction is a property
    // of the question and the reader acts on it, so each half says which it
    // is.
    let src = tools_src();
    // Assert on the PUSHED heading, not on any occurrence of the string: a
    // first draft matched the explanatory comment that quotes the old
    // heading, i.e. it matched its own evidence.
    assert!(
        !src.contains("lines.push(\"Call chain:\".to_string())"),
        "the ambiguous \"Call chain:\" heading is back; it reads as downstream \
         while showing callers"
    );
    assert!(
        src.contains("Callers (upstream"),
        "the caller tree must say it is upstream"
    );
    assert!(
        src.contains("Calls (downstream"),
        "the callee list must say it is downstream"
    );
}


#[test]
fn hotspots_says_it_ranks_popularity_and_names_the_alternative() {
    // 2026-10-28: `hotspots` is PageRank, which ranks what is widely CALLED.
    // Nothing flows THROUGH a leaf, so a high score is load-bearing but not
    // where change propagates -- on pandas the top entry is `array` with
    // 3,400 callers and ZERO callees. Presenting that as a "hotspot" invites
    // a reader to act on it as architectural risk.
    //
    // `savants bridges` is betweenness and is the chokepoint query, so the
    // output names it rather than leaving the reader to guess.
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("code_graph.rs");
    let src = fs::read_to_string(&p).expect("code_graph.rs");
    assert!(
        src.contains("POPULARITY, not"),
        "hotspots must not present PageRank as architectural risk"
    );
    assert!(
        src.contains("bridges`"),
        "hotspots must name `savants bridges` (betweenness) as the chokepoint query"
    );
}
