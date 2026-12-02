//! A stale local index must say so, and the repo we develop in must be
//! configured for automatic reindex.
//!
//! 2026-10-27, found by using the graph for a real refactor. Two indexes
//! exist and only one had a freshness check:
//!
//!   cloud graph  — `graph_freshness` covers it, and it behaved correctly:
//!                  it REFUSED to answer while stale and said so.
//!   local index  — what `where_used`, `callers`, `file_skeleton` and
//!                  `semantic_search` actually read. No freshness check at
//!                  all, and 14 days behind HEAD.
//!
//! The observed failure: `where_used("RouterPaths")` returned ZERO callers.
//! `local_where_used` does scan entity bodies for references, so the query
//! was right — the Oct 13 index simply contained 0 entities named
//! `RouterPaths` and 0 bodies mentioning it, because the type did not exist
//! yet. The answer was truthful about its data and silent about its data's
//! age, which is the worst combination: an agent reads "no callers" as "safe
//! to move" and deletes something load-bearing.
//!
//! These tests pin the two halves of the fix: the staleness note, and the
//! reindex allowlist actually covering this repo.

use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("located {}: {e}", p.display()))
}

#[test]
fn the_local_index_has_a_staleness_check_at_all() {
    let src = read("savants-cli/src/mcp/server.rs");
    assert!(
        src.contains("fn local_index_staleness_note"),
        "the local index served every graph tool with no freshness check; \
         the cloud graph had one and correctly refused to answer while stale"
    );
    assert!(
        src.contains("fn local_index_drift"),
        "staleness must be measured in commits behind HEAD, not guessed"
    );
}

#[test]
fn an_unmeasurable_index_is_unknown_never_fresh() {
    // Rule 1 in the freshness path: if the indexed sha is absent or git
    // cannot answer, say so. Silence would be read as "current".
    let src = read("savants-cli/src/mcp/server.rs");
    let i = src
        .find("fn local_index_staleness_note")
        .expect("the note function");
    let body = &src[i..i + 2600.min(src.len() - i)];
    assert!(
        body.contains("could not be measured") || body.contains("unknown"),
        "an index whose drift cannot be measured must report unknown, not \
         fall through silently to a clean answer"
    );
    assert!(
        body.contains("not trustworthy") || body.contains("NOT trustworthy"),
        "the warning has to say that an empty result is untrustworthy — that \
         is the sentence that would have stopped me reading 0 callers as 0 \
         callers"
    );
}

#[test]
fn the_tools_that_read_the_local_index_carry_the_warning() {
    // A check nothing calls is not a check. These are the two handlers whose
    // emptiness is most dangerous: both answer "nothing uses this".
    let src = read("savants-cli/src/mcp/server.rs");
    for handler in ["fn tool_where_used", "fn tool_callers"] {
        let i = src.find(handler).unwrap_or_else(|| panic!("{handler} exists"));
        // Bound the window to THIS function. A fixed byte window bled into
        // the next handler, so deleting the call from tool_where_used still
        // found tool_callers' copy and the mutation passed. Caught by
        // mutation-testing the test itself.
        let rest = &src[i + handler.len()..];
        let end = rest.find("\n    fn ").map(|j| i + handler.len() + j).unwrap_or(src.len());
        let body = &src[i..end];
        // Match the CALL, not the name. The first version of this assertion
        // accepted the explanatory comment above the call, so removing the
        // call entirely still passed. Two mutation rounds to get one
        // assertion honest.
        assert!(
            body.contains("Self::local_index_staleness_note("),
            "{handler} answers from the local index and must prepend the \
             staleness note; an empty result from a stale index reads as \
             'not present'"
        );
    }
}

#[test]
fn this_repo_is_covered_by_automatic_cloud_reindex() {
    // THE SYSTEMIC HALF. cloud_freshness.rs already has the whole decision
    // layer and 7 tests proving that a CONFIGURED repo with new commits gets
    // reindexed. Nothing tested whether the repo we develop in is configured
    // — and it was not: the default allowlist did not include this repo.
    //
    // So the graph went 58 commits and 1,021 lines stale on its own product's
    // repository, and the first thing it told me was that it could not be
    // trusted. Correct, and avoidable.
    let src = read("savants-cli/src/cloud_freshness.rs");
    let i = src
        .find("DEFAULT_CLOUD_REINDEX_REPOS")
        .expect("the default allowlist");
    let decl = &src[i..src[i..].find(';').map(|j| i + j).unwrap_or(src.len())];
    assert!(
        decl.contains("\"savants\""),
        "the default reindex allowlist must include this repo. Found: {decl}"
    );
}

#[test]
fn the_public_default_contains_only_savants() {
    // The public default must not name private sibling repos. This assertion
    // intentionally does not spell those names here.
    let src = read("savants-cli/src/cloud_freshness.rs");
    let i = src.find("DEFAULT_CLOUD_REINDEX_REPOS").expect("the allowlist");
    let decl = &src[i..src[i..].find(';').map(|j| i + j).unwrap_or(src.len())];
    assert!(decl.contains("\"savants\""), "the default must include this repo: {decl}");
    assert_eq!(
        decl.matches('"').count(),
        2,
        "the public default must contain exactly one repo: {decl}"
    );
}
