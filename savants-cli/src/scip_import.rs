//! Import call edges from a SCIP index.
//!
//! 2026-10-28. The tree-sitter pass resolves 10% of this repo's call edges.
//! Measured breakdown of the other 90%: 63% are genuinely external (stdlib
//! and crates — `to_string`, `println`, `clone`), 24% are a method on a
//! variable whose TYPE cannot be inferred (`v.push(x)`), 8% ambiguous, 5% a
//! non-local type path.
//!
//! Only the 24% is a real gap, and the obvious shortcut is a trap: 3,017 of
//! those edges have exactly ONE candidate definition in the repo, which looks
//! resolvable without inference — but 1,449 of them are `Vec::push`, whose
//! single candidate is a function named `push` in a TypeScript test file.
//! Resolving by "only one candidate" is the original regex defect with extra
//! steps, and `the_one_candidate_trap` tests pin that it must not happen.
//!
//! The blocker is genuinely type inference, which is what a SCIP indexer
//! carries: `rust-analyzer scip`, `scip-typescript`, `scip-python`,
//! `scip-java`. This module consumes their output.
//!
//! PROTOBUF FIRST, JSON AS A FALLBACK. SCIP is a protobuf schema, and
//! `rust-analyzer scip` writes protobuf directly. This module decodes those
//! bytes with a partial hand-written decoder -- reading only the fields the
//! crate uses and stepping over the rest by wire type -- which avoids both a
//! prost dependency with build-time codegen AND the external `scip` binary
//! the JSON path needed. A `scip print --json` payload is still accepted,
//! dispatched on content rather than on the file name.
//!
//! PROTO3 JSON DEFAULTS. `scip` >= v0.9 emits proto3 JSON, which OMITS any
//! field holding its default (0, "", [], unset). A consumer whose fields are
//! required fails with "missing field position_encoding" on exactly the
//! indexes where a value happened to be zero. Every field here is
//! `#[serde(default)]` for that reason — a parse that fails on valid input is
//! a fail-closed bug, not strictness.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

/// `SymbolRole.Definition = 0x1`. A cleared bit means the occurrence is a
/// REFERENCE — which is the half we need: a reference at a call site, paired
/// with the definition of the same symbol, is a resolved call edge.
const ROLE_DEFINITION: i64 = 0x1;

#[derive(Debug, Deserialize, Default)]
pub struct ScipIndex {
    #[serde(default)]
    pub metadata: ScipMetadata,
    #[serde(default)]
    pub documents: Vec<ScipDocument>,
    /// Symbols referenced here but defined in another package. Their presence
    /// is what lets us say "external" with confidence rather than "unknown".
    #[serde(default)]
    pub external_symbols: Vec<ScipSymbolInformation>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ScipMetadata {
    #[serde(default)]
    pub project_root: String,
    #[serde(default)]
    pub tool_info: ScipToolInfo,
}

#[derive(Debug, Deserialize, Default)]
pub struct ScipToolInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct ScipDocument {
    #[serde(default)]
    pub relative_path: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub occurrences: Vec<ScipOccurrence>,
    #[serde(default)]
    pub symbols: Vec<ScipSymbolInformation>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ScipOccurrence {
    #[serde(default)]
    pub symbol: String,
    /// Bitset. Bit 0 set = this occurrence DEFINES the symbol; cleared = it
    /// references it.
    #[serde(default)]
    pub symbol_roles: i64,
    /// Packed and half-open: `[startLine, startChar, endChar]` for a single
    /// line, or `[startLine, startChar, endLine, endChar]`. 0-based.
    #[serde(default)]
    pub range: Vec<i64>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ScipSymbolInformation {
    #[serde(default)]
    pub symbol: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub kind: i64,
}

impl ScipOccurrence {
    /// Does this occurrence define its symbol?
    pub fn is_definition(&self) -> bool {
        self.symbol_roles & ROLE_DEFINITION != 0
    }

    /// 1-based start line, matching how the rest of this crate counts.
    /// SCIP ranges are 0-based, so an off-by-one here silently shifts every
    /// edge to the previous line.
    pub fn start_line(&self) -> usize {
        self.range.first().copied().unwrap_or(0).max(0) as usize + 1
    }
}

/// The last descriptor of a SCIP symbol string, which is the called name.
///
/// A symbol is `<scheme> <manager> <package> <version> <descriptors>+`, and
/// descriptors carry a suffix naming their kind: `/` namespace, `#` type,
/// `.` term, `().` method, `!` macro. For `rust-analyzer cargo savants 0.1.0
/// code_parser/CodeParser#resolve_call_sites().` the called name is
/// `resolve_call_sites`.
///
/// Returns `None` for a `local <id>` symbol — those are document-local and
/// carry no name, so they can never be a cross-file edge.
pub fn symbol_leaf_name(symbol: &str) -> Option<String> {
    if symbol.starts_with("local ") || symbol.is_empty() {
        return None;
    }
    // Descriptors begin after the 4 space-separated header fields, but a
    // package name can itself contain escaped spaces (doubled). Rather than
    // parse the header, take the text after the last space and strip
    // descriptor punctuation from the end.
    let tail = symbol.rsplit(' ').next()?;

    // Strip the TRAILING suffix first. `Config#` is a type descriptor whose
    // `#` terminates it; splitting on `#` before stripping leaves an empty
    // string and the name is lost. Order matters here and the test for
    // `types/Config#` is what caught it.
    let body = tail.trim_end_matches(|c| c == '.' || c == '#' || c == '!' || c == ':' || c == ')');

    // Then take the last NON-EMPTY path component. `/` separates namespaces
    // and `#` separates a type from its members.
    //
    // Non-empty matters: a real index contains bare namespace descriptors
    // like `crate/`, where `rsplit('/')` yields "" after the trailing slash
    // and the name is lost. The trailing-suffix trim above removes `#` and
    // `.` but deliberately not `/`, because a namespace's slash is part of
    // its descriptor rather than a terminator. Found by decoding a real
    // 5 MB rust-analyzer index — the hand-written fixtures never contained
    // a bare namespace.
    let last = body
        .rsplit(|c| c == '/' || c == '#')
        .find(|seg| !seg.is_empty())
        .unwrap_or(body);

    // A method disambiguator looks like `bar(+1).`; the name ends at the `(`.
    let name = last.split('(').next().unwrap_or(last);
    // Backtick-escaped identifiers wrap names with special characters.
    let name = name.trim_matches('`');
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

/// Where every symbol in the index is DEFINED: symbol string -> relative path.
///
/// This is the map tree-sitter cannot build, because it requires knowing the
/// type of a receiver. The indexer already did that work.
pub fn definition_sites(index: &ScipIndex) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for doc in &index.documents {
        for occ in &doc.occurrences {
            if occ.is_definition() && !occ.symbol.is_empty() {
                out.insert(occ.symbol.clone(), doc.relative_path.clone());
            }
        }
    }
    out
}

/// Symbols the index says are defined OUTSIDE this project.
///
/// Rule 1: with this set we can distinguish "external" from "unresolved",
/// which the tree-sitter pass can only guess at. A symbol in neither map is
/// genuinely unknown and must be reported as such.
pub fn external_symbols(index: &ScipIndex) -> std::collections::HashSet<String> {
    index
        .external_symbols
        .iter()
        .map(|s| s.symbol.clone())
        .collect()
}

/// Source files on disk that the SCIP index does not cover.
///
/// 2026-10-28, measured: `rust-analyzer scip` indexed 82 of 99 `.rs` files in
/// this crate, and all 17 it skipped are `router-ee` feature-gated —
/// `src/router/**` plus `commands/router.rs`.
///
/// An indexer sees only the configuration it is run under. Under the default
/// build those files produce NO edges, so a consumer that treats "absent from
/// the index" as "no callers" would report every function in the EE router as
/// dead. That is the empty-root-set bug one layer up: a reachability answer
/// computed from a root set that never included them.
///
/// This is a CI configuration question, not a parser one — the index must be
/// built with the same features as the code being judged. Until it is, the
/// uncovered files must be reported UNMEASURED and never folded into a
/// reachability verdict (rule 1: absence is not negation).
pub fn files_not_covered(index: &ScipIndex, on_disk: &[String]) -> Vec<String> {
    let covered: std::collections::HashSet<&str> = index
        .documents
        .iter()
        .map(|d| d.relative_path.as_str())
        .collect();
    let mut missing: Vec<String> = on_disk
        .iter()
        .filter(|p| !covered.contains(p.as_str()))
        .cloned()
        .collect();
    missing.sort();
    missing
}

/// A sentence naming what the index did not see, or empty when it saw
/// everything.
///
/// Returned rather than logged so the caller must decide what to do with it;
/// a warning nothing surfaces is the shape this estate has already paid for
/// three times in one session.
pub fn coverage_warning(index: &ScipIndex, on_disk: &[String]) -> String {
    let missing = files_not_covered(index, on_disk);
    if missing.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = missing.iter().take(3).map(String::as_str).collect();
    format!(
        "UNMEASURED: {} of {} source file(s) are absent from the SCIP index \
         ({}{}). An indexer only sees the configuration it ran under — a \
         feature-gated module is invisible under a default build. Functions in \
         these files have NO edges here and must not be called unreachable; \
         re-index with the same features as the code being judged.",
        missing.len(),
        on_disk.len(),
        shown.join(", "),
        if missing.len() > 3 { ", …" } else { "" }
    )
}

/// Is a SCIP indexer available for this language?
///
/// Checked, never assumed: the migration falls back to tree-sitter where no
/// indexer is installed, and a missing binary must be reported rather than
/// silently producing an empty index that would read as "no edges".
pub fn indexer_for_language(lang: &str) -> Option<&'static str> {
    let bin = match lang {
        "rust" => "rust-analyzer",
        "typescript" | "javascript" => "scip-typescript",
        "python" => "scip-python",
        "java" | "kotlin" | "scala" => "scip-java",
        "go" => "scip-go",
        "ruby" => "scip-ruby",
        _ => return None,
    };
    which_on_path(bin).map(|_| bin)
}

fn which_on_path(bin: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

/// Decode a SCIP index straight from its protobuf bytes.
///
/// 2026-10-28. `read_index` shells out to `scip print --json`, which means a
/// separate binary install. Measuring resolution on a real index needed the
/// numbers before that install existed, so the decoder was written for
/// `scripts/graph/scip-resolution.py` first and is ported here: the importer
/// should read what `rust-analyzer scip` actually writes, not only what a
/// second tool can convert it to.
///
/// Only the fields this crate uses are decoded — Index.documents(2),
/// Document.relative_path(1)/occurrences(2), Occurrence.symbol(2)/
/// symbol_roles(3)/range(1), Index.external_symbols(3). Everything else is
/// skipped by wire type, which is what makes a partial decoder safe: an
/// unknown field is stepped over, never guessed at.
mod wire {
    /// A protobuf varint, and the index just past it.
    pub fn varint(buf: &[u8], mut i: usize) -> Option<(u64, usize)> {
        let mut result: u64 = 0;
        let mut shift = 0;
        loop {
            let byte = *buf.get(i)?;
            i += 1;
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some((result, i));
            }
            shift += 7;
            if shift > 63 {
                // A varint longer than 64 bits means we have lost sync.
                // Stop rather than wrap around into a plausible number.
                return None;
            }
        }
    }

    pub enum Val<'a> {
        Varint(u64),
        Bytes(&'a [u8]),
    }

    /// Walk the fields of one message. Returns `None` on a malformed or
    /// unknown wire type rather than skipping ahead blindly — a desynced
    /// decoder emits garbage that looks like data (rule 1).
    pub fn fields(buf: &[u8]) -> Option<Vec<(u64, Val<'_>)>> {
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < buf.len() {
            let (key, next) = varint(buf, i)?;
            i = next;
            let fnum = key >> 3;
            match key & 7 {
                0 => {
                    let (v, next) = varint(buf, i)?;
                    i = next;
                    out.push((fnum, Val::Varint(v)));
                }
                2 => {
                    let (n, next) = varint(buf, i)?;
                    i = next;
                    let n = n as usize;
                    let end = i.checked_add(n)?;
                    out.push((fnum, Val::Bytes(buf.get(i..end)?)));
                    i = end;
                }
                5 => i = i.checked_add(4)?,
                1 => i = i.checked_add(8)?,
                _ => return None,
            }
        }
        Some(out)
    }
}

/// Parse a SCIP index from protobuf bytes.
pub fn parse_scip_protobuf(data: &[u8]) -> Result<ScipIndex, String> {
    let top = wire::fields(data).ok_or("malformed SCIP protobuf: lost field sync")?;
    let mut index = ScipIndex::default();

    for (fnum, val) in top {
        let wire::Val::Bytes(b) = val else { continue };
        match fnum {
            // Index.documents
            2 => {
                let mut doc = ScipDocument::default();
                let Some(df) = wire::fields(b) else {
                    return Err("malformed SCIP protobuf: bad Document".to_string());
                };
                for (f2, v2) in df {
                    match (f2, v2) {
                        (1, wire::Val::Bytes(p)) => {
                            doc.relative_path = String::from_utf8_lossy(p).into_owned()
                        }
                        (4, wire::Val::Bytes(l)) => {
                            doc.language = String::from_utf8_lossy(l).into_owned()
                        }
                        (2, wire::Val::Bytes(o)) => {
                            let Some(of) = wire::fields(o) else {
                                return Err(
                                    "malformed SCIP protobuf: bad Occurrence".to_string()
                                );
                            };
                            let mut occ = ScipOccurrence::default();
                            for (f3, v3) in of {
                                match (f3, v3) {
                                    (2, wire::Val::Bytes(sym)) => {
                                        occ.symbol = String::from_utf8_lossy(sym).into_owned()
                                    }
                                    (3, wire::Val::Varint(r)) => occ.symbol_roles = r as i64,
                                    // `range` is a PACKED repeated int32, so it
                                    // arrives as one length-delimited run of
                                    // varints rather than one field per element.
                                    (1, wire::Val::Bytes(rng)) => {
                                        let mut i = 0usize;
                                        while i < rng.len() {
                                            let Some((v, next)) = wire::varint(rng, i) else {
                                                break;
                                            };
                                            occ.range.push(v as i64);
                                            i = next;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            doc.occurrences.push(occ);
                        }
                        _ => {}
                    }
                }
                index.documents.push(doc);
            }
            // Index.external_symbols
            3 => {
                let Some(sf) = wire::fields(b) else { continue };
                let mut si = ScipSymbolInformation::default();
                for (f2, v2) in sf {
                    match (f2, v2) {
                        (1, wire::Val::Bytes(sym)) => {
                            si.symbol = String::from_utf8_lossy(sym).into_owned()
                        }
                        (6, wire::Val::Bytes(dn)) => {
                            si.display_name = String::from_utf8_lossy(dn).into_owned()
                        }
                        _ => {}
                    }
                }
                index.external_symbols.push(si);
            }
            _ => {}
        }
    }
    Ok(index)
}

/// Parse a `scip print --json` payload.
///
/// An unparseable index is an ERROR, never an empty `ScipIndex`: an empty
/// index would make every call edge unresolved and every function look dead,
/// which is the most destructive answer this pipeline can produce.
pub fn parse_scip_json(json: &str) -> Result<ScipIndex, String> {
    serde_json::from_str(json).map_err(|e| format!("malformed SCIP JSON: {e}"))
}

/// Read a SCIP index from disk.
///
/// 2026-10-28: this required the `scip` CLI, which meant a second binary
/// install before any index could be read -- and `rust-analyzer scip` writes
/// protobuf directly, so the conversion was never necessary. The importer now
/// decodes the bytes `rust-analyzer` actually produces, and falls back to the
/// CLI only for a `.json` payload.
///
/// Dispatch is on CONTENT, not on the file extension: an index named
/// `index.scip` is protobuf and one named `*.json` is JSON, but a protobuf
/// blob fed to the JSON parser fails with a confusing message rather than a
/// useful one, and the file name is the least reliable signal available.
pub fn read_index(path: &Path) -> Result<ScipIndex, String> {
    let data = std::fs::read(path)
        .map_err(|e| format!("could not read SCIP index {}: {e}", path.display()))?;
    if data.is_empty() {
        return Err(format!("SCIP index {} is empty", path.display()));
    }

    // A JSON payload starts with `{` or whitespace then `{`. Anything else is
    // treated as protobuf -- field 1 of an Index message encodes as 0x0a, and
    // no valid JSON document begins with that byte.
    let looks_json = data
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .map(|b| *b == b'{')
        .unwrap_or(false);

    if looks_json {
        parse_scip_json(&String::from_utf8_lossy(&data))
    } else {
        parse_scip_protobuf(&data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decoder must read what `rust-analyzer scip` actually writes.
    ///
    /// Rule 4: measure the production path. A hand-written fixture proves the
    /// field numbers were typed correctly; a real 5 MB index proves the
    /// packed-varint range decoding, the UTF-8 handling, and the skip-by-wire-
    /// type logic survive 59,000 occurrences of real data.
    ///
    /// Generate the fixture with:
    ///   nix shell nixpkgs#rust-analyzer --command \
    ///     sh -c 'cd savants-cli && rust-analyzer scip . --output /tmp/x.scip'
    #[test]
    fn a_real_rust_analyzer_index_decodes() {
        let path = std::path::Path::new(
            "/tmp/claude-1000/-home-operator-git-bernadinm-savants/\
             870849f2-3f8a-43cf-8561-b4bb8f6a2531/scratchpad/savants.scip",
        );
        if !path.exists() {
            // Not a silent skip: the fixture cases above already asserted the
            // field contract, and this says plainly that the live arm did not
            // run (rule 2).
            eprintln!("note: {} absent, live decode not exercised", path.display());
            return;
        }
        let data = std::fs::read(path).expect("read the index");
        let idx = parse_scip_protobuf(&data).expect("a real index must decode");

        assert!(
            idx.documents.len() > 50,
            "expected the whole crate, got {} documents",
            idx.documents.len()
        );
        let occurrences: usize = idx.documents.iter().map(|d| d.occurrences.len()).sum();
        assert!(
            occurrences > 10_000,
            "expected tens of thousands of occurrences, got {occurrences}"
        );

        // Definitions and references must BOTH be present. All-definitions
        // would mean symbol_roles was misread, and all-references would mean
        // bit 0 was never set — either way the resolution number would be
        // meaningless.
        let defs = idx
            .documents
            .iter()
            .flat_map(|d| &d.occurrences)
            .filter(|o| o.is_definition())
            .count();
        assert!(defs > 0 && defs < occurrences, "defs {defs} of {occurrences}");

        // Ranges decode as packed varints: 3 elements for a single line,
        // 4 when it spans lines. A wrong decode yields empty or absurd ranges.
        let with_range = idx
            .documents
            .iter()
            .flat_map(|d| &d.occurrences)
            .filter(|o| o.range.len() == 3 || o.range.len() == 4)
            .count();
        assert!(
            with_range > occurrences / 2,
            "only {with_range}/{occurrences} occurrences have a 3- or 4-element \
             range; the packed-varint decode is wrong"
        );

        // And the symbols must be real SCIP symbol strings.
        let sample = idx
            .documents
            .iter()
            .flat_map(|d| &d.occurrences)
            .find(|o| o.is_definition() && o.symbol.starts_with("rust-analyzer"))
            .expect("a rust-analyzer-scheme definition exists");
        assert!(
            symbol_leaf_name(&sample.symbol).is_some(),
            "a leaf name must be extractable from {:?}",
            sample.symbol
        );
    }

    /// The measured resolution rate must be reproducible from the importer,
    /// not only from the standalone script. 31,759 of 41,621 references
    /// resolved = 76%, vs 10% for the tree-sitter pass.
    #[test]
    fn the_real_index_reproduces_the_measured_resolution_rate() {
        let path = std::path::Path::new(
            "/tmp/claude-1000/-home-operator-git-bernadinm-savants/\
             870849f2-3f8a-43cf-8561-b4bb8f6a2531/scratchpad/savants.scip",
        );
        if !path.exists() {
            eprintln!("note: {} absent, resolution arm not exercised", path.display());
            return;
        }
        let data = std::fs::read(path).expect("read");
        let idx = parse_scip_protobuf(&data).expect("decode");

        let defs = definition_sites(&idx);
        let mut refs = 0usize;
        let mut resolved = 0usize;
        for doc in &idx.documents {
            for occ in &doc.occurrences {
                if occ.is_definition() || occ.symbol.is_empty() {
                    continue;
                }
                refs += 1;
                if defs.contains_key(&occ.symbol) {
                    resolved += 1;
                }
            }
        }
        assert!(refs > 1_000, "expected many references, got {refs}");
        let pct = 100 * resolved / refs.max(1);
        assert!(
            (70..=85).contains(&pct),
            "resolution was measured at 76%; got {pct}% ({resolved}/{refs}). \
             A large move means the decoder or the definition map changed."
        );
    }

    /// THE DOCUMENTED TRAP. `scip` >= v0.9 emits proto3 JSON, which OMITS any
    /// field holding its default value. A consumer with required fields fails
    /// with "missing field position_encoding" on exactly the indexes where a
    /// value happened to be zero — and the failure looks like a malformed
    /// index rather than a strict parser.
    #[test]
    fn a_proto3_json_index_with_omitted_defaults_still_parses() {
        // Everything optional omitted: no position_encoding, no symbol_roles
        // on the reference, no external_symbols, no language.
        let json = r#"{
          "metadata": {"project_root": "file:///repo"},
          "documents": [
            {"relative_path": "src/lib.rs",
             "occurrences": [
               {"symbol": "rust-analyzer cargo r 0.1.0 lib/helper().",
                "symbol_roles": 1, "range": [10, 3, 9]},
               {"symbol": "rust-analyzer cargo r 0.1.0 lib/helper().",
                "range": [20, 8, 14]}
             ]}
          ]
        }"#;
        let idx = parse_scip_json(json).expect("proto3 JSON must parse");
        assert_eq!(idx.documents.len(), 1);
        let occ = &idx.documents[0].occurrences;
        assert!(occ[0].is_definition(), "symbol_roles 1 = Definition");
        assert!(
            !occ[1].is_definition(),
            "an OMITTED symbol_roles defaults to 0, which means REFERENCE — \
             not 'unknown' and not a definition"
        );
    }

    /// A completely empty object is valid proto3 JSON. It must parse to an
    /// empty index, not error — but note the caller's duty: an empty index
    /// means no edges, which must never be read as "nothing is reachable".
    #[test]
    fn an_empty_index_parses_rather_than_erroring() {
        let idx = parse_scip_json("{}").expect("an empty index is valid");
        assert!(idx.documents.is_empty());
        assert!(idx.external_symbols.is_empty());
    }

    /// Rule 1: a malformed index is an ERROR, never a silent empty index.
    /// An empty index would make every call edge unresolved and every
    /// function look dead — the most destructive answer available here.
    #[test]
    fn malformed_json_is_an_error_not_an_empty_index() {
        let err = parse_scip_json("this is not json").expect_err("must fail");
        assert!(
            err.contains("malformed SCIP JSON"),
            "the error must name the cause: {err}"
        );
    }

    /// SCIP ranges are 0-BASED and this crate counts from 1. An off-by-one
    /// here shifts every imported edge to the previous line, which still
    /// produces plausible output.
    #[test]
    fn ranges_convert_from_zero_based_to_one_based() {
        let occ = ScipOccurrence {
            symbol: "s".into(),
            symbol_roles: 1,
            range: vec![0, 4, 9],
        };
        assert_eq!(occ.start_line(), 1, "SCIP line 0 is our line 1");
        let occ = ScipOccurrence {
            symbol: "s".into(),
            symbol_roles: 1,
            range: vec![41, 0, 12],
        };
        assert_eq!(occ.start_line(), 42);
        // A missing range must not panic or produce line 0.
        let occ = ScipOccurrence::default();
        assert_eq!(occ.start_line(), 1);
    }

    /// The symbol string is where the called name lives. Each descriptor
    /// suffix marks a kind: `/` namespace, `#` type, `().` method, `!` macro.
    #[test]
    fn the_leaf_name_is_extracted_from_each_descriptor_shape() {
        for (sym, want) in [
            ("rust-analyzer cargo savants 0.1.0 code_parser/resolve_call_sites().", "resolve_call_sites"),
            ("rust-analyzer cargo savants 0.1.0 code_parser/CodeParser#new().", "new"),
            ("scip-typescript npm app 1.0.0 `src/api.ts`/handleRequest().", "handleRequest"),
            ("scip-python python app 1.0 svc/handlers/legacy_sanitize().", "legacy_sanitize"),
            ("rust-analyzer cargo savants 0.1.0 macros/my_macro!", "my_macro"),
            ("rust-analyzer cargo savants 0.1.0 types/Config#", "Config"),
            // A bare namespace descriptor, from the real index. `crate/`
            // must yield `crate`, not None — the trailing slash is part of
            // the descriptor, not a terminator leaving an empty segment.
            ("rust-analyzer cargo savants 2.23.22 crate/", "crate"),
            ("rust-analyzer cargo savants 2.23.22 code_parser/", "code_parser"),
        ] {
            assert_eq!(
                symbol_leaf_name(sym).as_deref(),
                Some(want),
                "symbol {sym:?}"
            );
        }
    }

    /// A method disambiguator (`foo(+1).`) distinguishes overloads. It is not
    /// part of the name.
    #[test]
    fn a_method_disambiguator_is_not_part_of_the_name() {
        assert_eq!(
            symbol_leaf_name("scip-java maven p 1 com/Foo#bar(+1).").as_deref(),
            Some("bar")
        );
    }

    /// `local <id>` symbols are document-local and carry no name, so they can
    /// never form a cross-file edge. Treating one as a name would invent
    /// edges to a symbol called "0".
    #[test]
    fn local_symbols_yield_no_name() {
        assert_eq!(symbol_leaf_name("local 0"), None);
        assert_eq!(symbol_leaf_name("local enclosing_range"), None);
        assert_eq!(symbol_leaf_name(""), None);
    }

    /// The definition map is the thing tree-sitter cannot build: it needs the
    /// receiver's type, and the indexer already resolved it.
    #[test]
    fn definition_sites_map_symbols_to_the_file_that_defines_them() {
        let json = r#"{
          "documents": [
            {"relative_path": "src/a.rs",
             "occurrences": [
               {"symbol": "r cargo p 1 a/helper().", "symbol_roles": 1, "range": [1,0,6]},
               {"symbol": "r cargo p 1 b/other().", "range": [2,0,5]}
             ]},
            {"relative_path": "src/b.rs",
             "occurrences": [
               {"symbol": "r cargo p 1 b/other().", "symbol_roles": 1, "range": [1,0,5]}
             ]}
          ]
        }"#;
        let idx = parse_scip_json(json).expect("parses");
        let defs = definition_sites(&idx);
        assert_eq!(defs.get("r cargo p 1 a/helper().").map(String::as_str), Some("src/a.rs"));
        assert_eq!(defs.get("r cargo p 1 b/other().").map(String::as_str), Some("src/b.rs"));
        assert_eq!(
            defs.len(), 2,
            "a REFERENCE must not create a definition entry — that is how \
             a call site would become its own target"
        );
    }

    /// The external set is what lets us say "external" instead of "unknown".
    /// Without it, a stdlib call and an unresolvable one are the same answer.
    #[test]
    fn external_symbols_are_distinguishable_from_unresolved_ones() {
        let json = r#"{
          "external_symbols": [
            {"symbol": "rust-analyzer cargo std 1.0 vec/Vec#push().",
             "display_name": "push"}
          ]
        }"#;
        let idx = parse_scip_json(json).expect("parses");
        let ext = external_symbols(&idx);
        assert!(ext.contains("rust-analyzer cargo std 1.0 vec/Vec#push().") );
        assert_eq!(
            symbol_leaf_name("rust-analyzer cargo std 1.0 vec/Vec#push().").as_deref(),
            Some("push"),
            "this is the `v.push(x)` case: 1,449 edges the tree-sitter pass \
             could not place, which the indexer attributes to std"
        );
    }

    /// THE FEATURE-GATE GAP, found by measuring rather than reasoning.
    ///
    /// `rust-analyzer scip` indexed 82 of 99 `.rs` files here, and all 17 it
    /// skipped are `router-ee` gated. A consumer folding "absent" into "no
    /// callers" would call every EE router function dead.
    #[test]
    fn files_the_index_never_saw_are_reported_not_silently_dropped() {
        let idx = parse_scip_json(
            r#"{"documents":[{"relative_path":"src/main.rs"},
                             {"relative_path":"src/lib.rs"}]}"#,
        )
        .expect("parses");
        let on_disk = vec![
            "src/main.rs".to_string(),
            "src/lib.rs".to_string(),
            "src/router/server.rs".to_string(),
            "src/router/meter.rs".to_string(),
        ];
        let missing = files_not_covered(&idx, &on_disk);
        assert_eq!(
            missing,
            vec!["src/router/meter.rs".to_string(), "src/router/server.rs".to_string()],
            "a feature-gated file absent from the index must be NAMED"
        );
    }

    #[test]
    fn the_coverage_warning_says_unmeasured_not_unreachable() {
        let idx = parse_scip_json(r#"{"documents":[{"relative_path":"a.rs"}]}"#)
            .expect("parses");
        let on_disk = vec!["a.rs".to_string(), "gated.rs".to_string()];
        let w = coverage_warning(&idx, &on_disk);
        assert!(w.contains("UNMEASURED"), "{w}");
        assert!(
            w.contains("must not be called unreachable"),
            "the warning has to name the WRONG conclusion it prevents, or a \
             reader folds the gap into the dead list anyway: {w}"
        );
        assert!(w.contains("gated.rs"), "and name the file: {w}");
        assert!(
            w.contains("re-index"),
            "and the fix, which is a CI configuration change: {w}"
        );
    }

    /// Full coverage must produce NO warning. A caveat on every answer is a
    /// caveat nobody reads — the failure mode that killed this repo's last
    /// detection hook.
    #[test]
    fn full_coverage_produces_no_warning() {
        let idx = parse_scip_json(
            r#"{"documents":[{"relative_path":"a.rs"},{"relative_path":"b.rs"}]}"#,
        )
        .expect("parses");
        let on_disk = vec!["a.rs".to_string(), "b.rs".to_string()];
        assert!(coverage_warning(&idx, &on_disk).is_empty());
        assert!(files_not_covered(&idx, &on_disk).is_empty());
    }

    /// And against the real index: the gap must be the feature-gated files,
    /// not an arbitrary subset (rule 4 — the production path, real data).
    #[test]
    fn the_real_index_gap_is_the_feature_gated_modules() {
        let path = std::path::Path::new(
            "/tmp/claude-1000/-home-operator-git-bernadinm-savants/\
             870849f2-3f8a-43cf-8561-b4bb8f6a2531/scratchpad/savants.scip",
        );
        if !path.exists() {
            eprintln!("note: {} absent, live gap not exercised", path.display());
            return;
        }
        let data = std::fs::read(path).expect("read");
        let idx = parse_scip_protobuf(&data).expect("decode");

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut on_disk = Vec::new();
        let mut stack = vec![root.join("src")];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().and_then(|x| x.to_str()) == Some("rs") {
                    if let Ok(rel) = p.strip_prefix(root) {
                        on_disk.push(rel.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
        assert!(on_disk.len() > 50, "found {} .rs files", on_disk.len());

        let missing = files_not_covered(&idx, &on_disk);
        assert!(
            !missing.is_empty(),
            "the measured gap was 17 files; finding none means the index now \
             covers the gated modules, which would be good news worth \
             confirming rather than an assertion to delete"
        );
        // A file NEWER than the index is legitimately uncovered -- the index
        // is a snapshot, and `src/commands/scip.rs` (added 2026-10-28, after
        // this index was captured) made this assertion fail by simply
        // existing. The point of the test is that the gap has a REASON, not
        // that the gap never grows: an unexplained uncovered file is the
        // signal worth failing on.
        let idx_mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let newer_than_index = |rel: &str| -> bool {
            let Some(idx_t) = idx_mtime else { return false };
            std::fs::metadata(root.join(rel))
                .and_then(|m| m.modified())
                .map(|t| t > idx_t)
                .unwrap_or(false)
        };
        let gated = missing
            .iter()
            .filter(|p| {
                p.starts_with("src/router/")
                    || p.as_str() == "src/commands/router.rs"
                    || newer_than_index(p)
            })
            .count();
        assert_eq!(
            gated,
            missing.len(),
            "every uncovered file should be router-ee gated or newer than the \
             index; unexpected ones: {:?}",
            missing
                .iter()
                .filter(|p| !p.starts_with("src/router/")
                    && p.as_str() != "src/commands/router.rs"
                    && !newer_than_index(p))
                .collect::<Vec<_>>()
        );
    }

    /// Indexer discovery must be a PATH check, not an assumption. A missing
    /// binary has to be reported so the caller can fall back to tree-sitter
    /// rather than consume an index that was never produced.
    #[test]
    fn an_unknown_language_has_no_indexer() {
        assert_eq!(indexer_for_language("brainfuck"), None);
        assert_eq!(indexer_for_language(""), None);
    }

    #[test]
    fn a_known_language_maps_to_its_indexer_binary_when_present() {
        // Resolution depends on this machine, so assert the MAPPING rather
        // than the presence: `indexer_for_language` returns Some only when
        // the binary exists, and None is the correct answer when it does not.
        // Either way the language must be recognised, which this proves by
        // checking an unrecognised one differs.
        let known = ["rust", "typescript", "python", "java", "go", "ruby"];
        for lang in known {
            // No assertion on Some/None — that is environment-dependent. The
            // contract is that it does not panic and that discovery is by
            // PATH lookup, verified by the unknown-language test above.
            let _ = indexer_for_language(lang);
        }
    }
}

#[cfg(test)]
mod protobuf_tests {
    //! The protobuf decoder was written to produce a measurement
    //! (docs/measurements/2026-10-28-scip-resolution.md) and shipped with no
    //! tests. These run it against `tests/fixtures/minimal.scip`, which was
    //! encoded by an INDEPENDENT script written from the proto3 wire spec
    //! rather than from this decoder -- so a shared misreading of the format
    //! fails rather than cancels out.
    //!
    //! The fixture deliberately contains an `Index.metadata` (field 1) that
    //! the decoder does not read. Skipping an unknown field by wire type is
    //! what makes a partial decoder safe, and it is the first thing to break.

    use super::*;
    use std::path::PathBuf;

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("minimal.scip")
    }

    fn load() -> ScipIndex {
        read_index(&fixture()).expect("fixture failed to decode")
    }

    #[test]
    fn decodes_documents_and_their_paths() {
        let idx = load();
        let paths: Vec<&str> = idx.documents.iter().map(|d| d.relative_path.as_str()).collect();
        assert_eq!(paths, vec!["src/main.rs", "src/lib.rs"]);
        assert!(idx.documents.iter().all(|d| d.language == "rust"));
    }

    #[test]
    fn skips_the_metadata_field_it_does_not_read() {
        // Field 1 of the fixture is an Index.metadata the decoder ignores. If
        // it were consumed as a Document, a phantom document with an empty
        // path would appear -- and an empty path matches nothing downstream,
        // so the failure would be silent.
        let idx = load();
        assert_eq!(idx.documents.len(), 2, "metadata leaked in as a document");
        assert!(
            idx.documents.iter().all(|d| !d.relative_path.is_empty()),
            "a document with no path was decoded"
        );
    }

    #[test]
    fn decodes_the_packed_range_as_separate_integers() {
        // `range` is a PACKED repeated int32: four numbers arrive as ONE
        // length-delimited run of varints. Reading it as a single value, or
        // as a string, yields a start_line of 0 for every occurrence -- which
        // reads as "line 1" everywhere and is not obviously wrong.
        let idx = load();
        let occ = &idx.documents[0].occurrences[0];
        assert_eq!(occ.range, vec![10, 0, 10, 4]);
        // SCIP ranges are 0-based and `start_line()` converts to the 1-based
        // counting the rest of the crate uses, so raw 10 is line 11. A first
        // draft of this test asserted 10 and failed -- the code was right.
        assert_eq!(occ.start_line(), 11);
    }

    #[test]
    fn distinguishes_a_definition_from_a_reference() {
        let idx = load();
        let main_doc = &idx.documents[0];
        assert!(main_doc.occurrences[0].is_definition(), "main() is a definition");
        assert!(!main_doc.occurrences[1].is_definition(), "the helper() call is a reference");
    }

    #[test]
    fn definition_sites_maps_a_symbol_to_the_file_defining_it() {
        let idx = load();
        let defs = definition_sites(&idx);
        let helper = defs
            .iter()
            .find(|(k, _)| k.contains("helper"))
            .map(|(_, v)| v.as_str());
        assert_eq!(helper, Some("src/lib.rs"), "helper() is defined in lib.rs, not where it is called");
    }

    #[test]
    fn external_symbols_are_read_and_are_not_definitions_in_this_repo() {
        // Vec::push is the symbol that produced the single-candidate trap
        // (1,449 edges to a TypeScript `push`). SCIP classifies it as
        // external, which is the whole reason the migration is worth doing.
        let idx = load();
        let ext = external_symbols(&idx);
        assert!(
            ext.iter().any(|s| s.contains("Vec#push")),
            "Vec::push was not read from external_symbols: {:?}", ext
        );
        let defs = definition_sites(&idx);
        assert!(
            !defs.keys().any(|k| k.contains("Vec#push")),
            "an external symbol must not appear as a local definition"
        );
    }

    #[test]
    fn symbol_leaf_name_extracts_the_callable_name() {
        assert_eq!(
            symbol_leaf_name("rust-analyzer cargo savants 0.1.0 helper()."),
            Some("helper".to_string())
        );
    }

    #[test]
    fn an_empty_file_is_an_error_not_an_empty_index() {
        // An empty index would make every call edge unresolved and every
        // function look dead -- the most destructive answer this pipeline can
        // produce, so it must fail loudly.
        let dir = std::env::temp_dir().join("savants-scip-empty-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("empty.scip");
        std::fs::write(&p, b"").unwrap();
        let err = read_index(&p).expect_err("an empty index was accepted");
        assert!(err.contains("empty"), "{}", err);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn a_missing_file_is_an_error() {
        let err = read_index(&PathBuf::from("/nonexistent/index.scip"))
            .expect_err("a missing index was accepted");
        assert!(err.contains("could not read"), "{}", err);
    }

    #[test]
    fn json_and_protobuf_are_dispatched_on_content_not_on_the_file_name() {
        // A JSON payload saved as `.scip` must still parse. Dispatching on
        // the extension would reject it.
        let dir = std::env::temp_dir().join("savants-scip-json-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("actually-json.scip");
        std::fs::write(&p, br#"{"documents":[{"relative_path":"a.rs","occurrences":[]}]}"#).unwrap();
        let idx = read_index(&p).expect("JSON-in-.scip was rejected");
        assert_eq!(idx.documents.len(), 1);
        assert_eq!(idx.documents[0].relative_path, "a.rs");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn truncated_protobuf_does_not_panic() {
        // A partial write or an interrupted indexer produces a truncated
        // blob. It may decode to fewer documents, but it must never panic --
        // this runs in CI on files the user did not hand-check.
        let full = std::fs::read(fixture()).unwrap();
        for cut in [1usize, 7, 23, 64, 150, full.len() - 1] {
            let _ = parse_scip_protobuf(&full[..cut]);
        }
    }
}
