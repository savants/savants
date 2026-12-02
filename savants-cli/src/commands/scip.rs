//! `savants scip import` — ingest a SCIP index and resolve call edges.
//!
//! Row 7 of docs/measurements/GOAL-graph-trustworthy.md. Before this,
//! `scip_import` compiled and had tests but NOTHING CALLED IT: the measured
//! 76% resolution (docs/measurements/2026-10-28-scip-resolution.md) existed
//! only as a measurement, and no consumer had ever seen a SCIP edge.

use colored::*;
use std::path::{Path, PathBuf};

use crate::code_parser::{EdgeConfidence, ParseResult};
use crate::scip_import::{self, ScipIndex};

#[derive(Default, Debug, PartialEq, Eq)]
pub struct ApplyStats {
    /// Already resolved before SCIP; untouched.
    pub already: usize,
    /// Resolved by the POSITION join -- the exact symbol SCIP recorded at the
    /// call's own source line. No name matching, no ambiguity.
    pub by_position: usize,
    /// The position join found the symbol and SCIP defines it outside the
    /// index: genuinely external, and now KNOWN to be rather than assumed.
    pub external_by_position: usize,
    /// Refused: the indexer never saw the CALLER's file, so it makes no claim
    /// about what that call meant. Counted rather than folded into `unknown`,
    /// so the refusal is visible.
    pub outside_coverage: usize,
    /// Recorded under the weaker `UniqueNameOutsideCoverage` tier: the callee
    /// has exactly one definition in the repo, but the caller's file was
    /// never indexed. Never counted as resolved.
    pub unique_outside_coverage: usize,
    /// Raised from unresolved to Resolved by a unique SCIP definition.
    pub upgraded: usize,
    /// Several SCIP definitions share the leaf name; deliberately left alone.
    pub ambiguous: usize,
    /// No SCIP definition for this name — usually genuinely external.
    pub unknown: usize,
}

impl ApplyStats {
    pub fn total(&self) -> usize {
        self.already
            + self.by_position
            + self.external_by_position
            + self.outside_coverage
            + self.unique_outside_coverage
            + self.upgraded
            + self.ambiguous
            + self.unknown
    }
    /// Resolved edges after the import, as a percentage of all call sites.
    pub fn resolved_pct(&self) -> f64 {
        let t = self.total();
        if t == 0 {
            return 0.0;
        }
        ((self.already + self.by_position + self.upgraded) as f64 / t as f64) * 100.0
    }
}

/// Resolve unresolved call edges against a SCIP index.
///
/// WHAT IT REFUSES TO DO. A callee name matching SEVERAL SCIP symbols is left
/// alone. That is the `Vec::push` trap in a new costume: 3,017 unresolved
/// edges had exactly one candidate definition in the tree-sitter index, and
/// 1,449 of them were `Vec::push`, whose single candidate was a function named
/// `push` in a TypeScript test file. Matching by leaf name across a whole
/// index carries the same hazard, so a non-unique leaf stays unresolved and is
/// counted as ambiguous rather than guessed at.
///
/// Resolving by NAME is weaker than SCIP can do — an occurrence's symbol
/// string identifies the exact callee — but a tree-sitter call site records
/// only a name and a receiver, never a symbol. Joining on source position is
/// the correct next step and a larger change. This is the honest version of
/// what the two data shapes currently share, and it reports what it left
/// behind rather than implying completeness.
pub fn apply(pr: &mut ParseResult, index: &ScipIndex) -> ApplyStats {
    use std::collections::HashMap;

    // ── POSITION JOIN (goal row 9b) ─────────────────────────────────────
    //
    // A SCIP occurrence records WHICH SYMBOL appears at WHICH source range,
    // and a call site now records its own line (code_parser.rs). So an exact
    // join exists: the reference occurrence on that line names the callee
    // precisely -- no name matching, no ambiguity.
    //
    // This is strictly better than the name join below and runs first. The
    // name join stays as a fallback for files SCIP did not cover and for
    // indexes written before `CallSite.line` existed.
    //
    // (file, line) -> the symbols REFERENCED there. A line can hold several
    // calls (`f(g(x))`), so this is a list.
    // PATH PREFIXES DIFFER, which is why the first version of this join fired
    // on NOTHING. `rust-analyzer scip` runs in a crate directory and records
    // paths relative to IT ("src/code_parser.rs"); the parse index records
    // them relative to the REPO ROOT ("savants-cli/src/code_parser.rs"). The
    // keys never matched, and 14 unit tests passed because their fixtures
    // used one convention for both sides.
    //
    // Keyed on the SUFFIX instead -- the SCIP path as written -- and matched
    // against any parse-index path ending in it. A suffix match is safe here
    // because the candidate set is then narrowed by exact line AND callee
    // name; two files whose paths both end in "src/lib.rs" would have to
    // also share a call to the same name on the same line to collide.
    let mut refs_at: HashMap<(&str, usize), Vec<&str>> = HashMap::new();
    // symbol -> defining file, for turning a joined symbol into a callee_file.
    let mut def_of: HashMap<&str, &str> = HashMap::new();
    for d in &index.documents {
        for occ in &d.occurrences {
            if occ.symbol.is_empty() {
                continue;
            }
            if occ.is_definition() {
                def_of.insert(occ.symbol.as_str(), d.relative_path.as_str());
                continue;
            }
            let line = occ.start_line();
            if line == 0 {
                continue;
            }
            refs_at
                .entry((d.relative_path.as_str(), line))
                .or_default()
                .push(occ.symbol.as_str());
        }
    }

    // Walk the occurrences directly rather than via `definition_sites()`.
    //
    // FOUND BY A TEST, 2026-10-28. `definition_sites` returns
    // HashMap<symbol, file>, so when the SAME symbol is defined in two
    // documents the second silently OVERWRITES the first -- two definitions
    // then look like one, and the ambiguity guard below never fires. A first
    // version of this function was built on that map and resolved an
    // ambiguous name anyway, which is the exact failure the guard exists to
    // prevent.
    //
    // leaf name -> the single file defining it, or None when several do.
    let mut by_leaf: HashMap<String, Option<String>> = HashMap::new();
    for d in &index.documents {
        for occ in &d.occurrences {
            if !occ.is_definition() || occ.symbol.is_empty() {
                continue;
            }
            let Some(leaf) = scip_import::symbol_leaf_name(&occ.symbol) else {
                continue;
            };
            // Guard at CONSTRUCTION, not at lookup: a runtime-owned name must
            // never enter the table, so no consumer can resolve one even by
            // accident. A definition named `list` somewhere in the tree is a
            // real definition -- it just is not what a call to `list()` meant.
            if is_runtime_owned(&leaf) {
                continue;
            }
            match by_leaf.get(&leaf) {
                None => {
                    by_leaf.insert(leaf, Some(d.relative_path.clone()));
                }
                Some(Some(prev)) if *prev != d.relative_path => {
                    by_leaf.insert(leaf, None); // several definitions
                }
                _ => {}
            }
        }
    }

    // Distinct SCIP document paths, and a per-file cache of which one a
    // parse-index path maps to (or None).
    let scip_paths: Vec<&str> = index
        .documents
        .iter()
        .map(|d| d.relative_path.as_str())
        .collect();
    let mut path_cache: HashMap<String, Option<&str>> = HashMap::new();

    let mut stats = ApplyStats::default();
    for cs in pr.call_sites.iter_mut() {
        if matches!(cs.confidence, EdgeConfidence::Resolved | EdgeConfidence::SameFile) {
            stats.already += 1;
            continue;
        }
        // Try the position join first. `line == 0` means the index predates
        // the field and must NOT be read as line 1.
        // `cs.line == 0` means "not recorded" (an index predating the
        // field). The guard is DEFENCE IN DEPTH and deliberately redundant:
        // `refs_at` is keyed by `start_line()`, which is 1-based, so key 0
        // can never exist and a 0 would miss anyway. Mutation M3 relaxed this
        // to `>= 0` and nothing failed, which is the correct outcome for an
        // unobservable guard -- recorded here rather than deleting the check
        // or writing a test that cannot fail.
        if cs.line > 0 {
            // Resolve this file's SCIP path ONCE and cache it. The first
            // version scanned every (path, line) key per call site -- O(call
            // sites x scip refs), 26 seconds on this repo. The suffix match
            // only depends on the FILE, so it belongs in a per-file cache.
            let scip_path = match path_cache.get(cs.caller_file.as_str()) {
                Some(v) => *v,
                None => {
                    let found = scip_paths.iter().copied().find(|p| {
                        cs.caller_file == *p || cs.caller_file.ends_with(&format!("/{p}"))
                    });
                    path_cache.insert(cs.caller_file.clone(), found);
                    found
                }
            };
            if let Some(syms) = scip_path.and_then(|p| refs_at.get(&(p, cs.line))) {
                // Several calls can share a line (`f(g(x))`). Narrow by the
                // callee NAME matching the symbol's leaf -- which is not weak
                // name matching, because the candidate set is already the
                // symbols SCIP put at this exact position.
                let matching: Vec<&&str> = syms
                    .iter()
                    .filter(|sym| {
                        scip_import::symbol_leaf_name(sym).as_deref()
                            == Some(cs.callee_name.as_str())
                    })
                    .collect();
                if matching.len() == 1 {
                    let sym = *matching[0];
                    if let Some(file) = def_of.get(sym) {
                        cs.callee_file = Some((*file).to_string());
                        cs.confidence = EdgeConfidence::Resolved;
                        stats.by_position += 1;
                        continue;
                    }
                    // SCIP knows the symbol at this position and defines it
                    // OUTSIDE the index: genuinely external, and now known to
                    // be rather than assumed.
                    stats.external_by_position += 1;
                    continue;
                }
            }
        }

        // THE COVERAGE BOUNDARY (row 10b, second half).
        //
        // Measured on pandas: of 69,651 edges this import newly resolved,
        // 64,403 (92%) had a caller the indexer NEVER SAW. SCIP indexed the
        // package (337 files); the callers were in tests, benchmarks and
        // scripts. Matching those calls against SCIP's symbol table is a
        // guess dressed as a resolution -- the indexer made no claim about
        // that file, so nothing it knows constrains what the call meant.
        //
        // An unindexed caller gets no name-join resolution. It is counted
        // separately so the refusal is visible rather than hidden in
        // `unknown`, and the position join above is unaffected: that one
        // requires SCIP to have recorded a symbol at the call's own line,
        // which can only happen inside coverage.
        if !caller_is_covered(cs.caller_file.as_str(), &scip_paths, &mut path_cache) {
            // ROW 10d: a UNIQUELY-defined callee is still worth recording,
            // under a weaker tier that states its own reason.
            //
            // The guard above refuses a name match because the indexer made
            // no claim about this file. That refusal discarded 33,778 pandas
            // edges (20% of refusals) whose callee has exactly one definition
            // in the repo -- `assert_frame_equal` 8,179, `date_range` 2,136 --
            // and spot-checking proved them right: test_sql.py:46 really does
            // `from pandas import read_sql_query`.
            //
            // So record them as `UniqueNameOutsideCoverage`, never as
            // `Resolved`. It is an argument from ABSENCE (no other candidate
            // exists), which holds only while the index is complete, and the
            // index excludes whatever the caller imports from outside the
            // repo. Every consumer counts it separately -- the compiler
            // enforces that, since the enum match is exhaustive.
            if let Some(Some(file)) = by_leaf.get(&cs.callee_name) {
                cs.callee_file = Some(file.clone());
                cs.confidence = EdgeConfidence::UniqueNameOutsideCoverage;
                stats.unique_outside_coverage += 1;
            } else {
                stats.outside_coverage += 1;
            }
            continue;
        }

        match by_leaf.get(&cs.callee_name) {
            Some(Some(file)) => {
                cs.callee_file = Some(file.clone());
                cs.confidence = EdgeConfidence::Resolved;
                stats.upgraded += 1;
            }
            Some(None) => stats.ambiguous += 1,
            None => stats.unknown += 1,
        }
    }
    stats
}

/// Names a language's RUNTIME owns, which a repository can never define.
///
/// 2026-10-28, goal row 10b. Measured on pandas: after a SCIP import, 4,352
/// resolved edges (4.3%) pointed at one of these -- `list` 2,801 times, `str`
/// 830, `open` 267. Every one is wrong by construction: a Python builtin is
/// not defined in pandas, so an edge "resolving" it names some same-named
/// method elsewhere in the tree.
///
/// DELIBERATELY NARROWER than `code_graph::is_builtin_name`, which also lists
/// method names (`append`, `get`, `keys`, `push`). A repo CAN define a method
/// called `get`, and excluding those would refuse real resolutions -- measured
/// at 3.4% of pandas call sites versus 13.8% for true builtins. The rule here
/// is only "the runtime owns this name", never "this name is common".
///
/// Keyword-like entries (`except`, `raise`, `yield`) are absent on purpose:
/// those are parser artifacts, not callees, and belong in the parser rather
/// than in a resolution stoplist.
/// Did the indexer see this file at all?
///
/// Shares the position join's per-file cache: the suffix resolution is the
/// same question ("which SCIP document is this file"), and doing it twice
/// per call site was the 26-second regression once already.
fn caller_is_covered<'a>(
    caller_file: &str,
    scip_paths: &[&'a str],
    cache: &mut std::collections::HashMap<String, Option<&'a str>>,
) -> bool {
    if let Some(v) = cache.get(caller_file) {
        return v.is_some();
    }
    let found = scip_paths
        .iter()
        .copied()
        .find(|p| caller_file == *p || caller_file.ends_with(&format!("/{p}")));
    cache.insert(caller_file.to_string(), found);
    found.is_some()
}

fn is_runtime_owned(name: &str) -> bool {
    const PY: &[&str] = &[
        "abs", "all", "any", "ascii", "bin", "bool", "bytearray", "bytes",
        "callable", "chr", "classmethod", "compile", "complex", "delattr",
        "dict", "dir", "divmod", "enumerate", "eval", "exec", "filter",
        "float", "format", "frozenset", "getattr", "globals", "hasattr",
        "hash", "help", "hex", "id", "input", "int", "isinstance",
        "issubclass", "iter", "len", "list", "locals", "map", "max",
        "memoryview", "min", "next", "object", "oct", "open", "ord", "pow",
        "print", "property", "range", "repr", "reversed", "round", "set",
        "setattr", "slice", "sorted", "staticmethod", "str", "sum", "super",
        "tuple", "type", "vars", "zip",
    ];
    const JS: &[&str] = &[
        "parseInt", "parseFloat", "isNaN", "isFinite", "encodeURIComponent",
        "decodeURIComponent", "setTimeout", "setInterval", "clearTimeout",
        "clearInterval", "requireNonNull",
    ];
    PY.contains(&name) || JS.contains(&name)
}

fn index_path(repo: &str) -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".savants")
        .join("code-index")
        .join(format!("{}.json", repo))
}

/// Files the SCIP index did not cover, which must read as UNMEASURED.
///
/// rust-analyzer indexed 82 of 99 .rs files on this repo and every one of the
/// 17 it skipped was `router-ee` feature-gated. A consumer reading "absent
/// from the index" as "unreachable" reports that whole router as dead — the
/// empty-root-set bug one layer up, and a CI configuration question rather
/// than a parser one. Rule 1: absence is not negation.
fn uncovered(pr: &ParseResult, index: &ScipIndex) -> Vec<String> {
    let mut on_disk: Vec<String> = pr
        .entities
        .iter()
        .filter(|e| e.kind == "function")
        .map(|e| e.file.clone())
        .collect();
    on_disk.sort();
    on_disk.dedup();
    scip_import::files_not_covered(index, &on_disk)
}

pub fn import(scip_file: &str, repo: &str, dry_run: bool) {
    let path = Path::new(scip_file);

    let index = match scip_import::read_index(path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("{}: {}", "Error".red(), e);
            std::process::exit(2);
        }
    };

    let idx_path = index_path(repo);
    let data = match std::fs::read_to_string(&idx_path) {
        Ok(d) => d,
        Err(_) => {
            eprintln!(
                "{}: no local index for '{}' at {}.\n  Run `savants up` first — \
                 a SCIP index resolves edges in an existing parse, it does not \
                 replace one.",
                "Error".red(),
                repo,
                idx_path.display()
            );
            std::process::exit(2);
        }
    };
    let mut pr: ParseResult = match serde_json::from_str(&data) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}: corrupt index for '{}': {}", "Error".red(), repo, e);
            std::process::exit(2);
        }
    };

    let before = pr
        .call_sites
        .iter()
        .filter(|c| {
            matches!(
                c.confidence,
                EdgeConfidence::Resolved | EdgeConfidence::SameFile
            )
        })
        .count();
    let total = pr.call_sites.len();

    println!("{}", "=== SCIP import ===".bold());
    // The protobuf decoder skips Index.metadata (field 1) by design -- it
    // reads only the fields this crate uses -- so tool_info is populated for
    // a JSON payload and empty for protobuf. Saying "not recorded" is
    // accurate; "(unnamed)" would imply the index failed to name its indexer.
    if index.metadata.tool_info.name.is_empty() {
        println!("  indexer: not recorded (protobuf metadata is not decoded)");
    } else {
        println!(
            "  indexer: {} {}",
            index.metadata.tool_info.name, index.metadata.tool_info.version
        );
    }
    println!("  documents: {}", index.documents.len());
    println!("  external symbols: {}", index.external_symbols.len());

    let stats = apply(&mut pr, &index);

    // PER-SCOPE RESOLUTION (row 10c). One percentage averaged a measured rate
    // over files the indexer covered with a largely unfounded one over files
    // it never saw -- 41.8% and 8.3% on pandas, reported as 43.8%. The two
    // are different claims and belong on separate lines.
    {
        let mut in_tot = 0usize;
        let mut in_res = 0usize;
        let mut out_tot = 0usize;
        let mut out_res = 0usize;
        let paths: Vec<&str> = index
            .documents
            .iter()
            .map(|d| d.relative_path.as_str())
            .collect();
        let mut cache2: std::collections::HashMap<String, Option<&str>> =
            std::collections::HashMap::new();
        for cs in pr.call_sites.iter() {
            let resolved = matches!(
                cs.confidence,
                EdgeConfidence::Resolved | EdgeConfidence::SameFile
            );
            if caller_is_covered(cs.caller_file.as_str(), &paths, &mut cache2) {
                in_tot += 1;
                in_res += resolved as usize;
            } else {
                out_tot += 1;
                out_res += resolved as usize;
            }
        }
        let pc = |n: usize, d: usize| if d == 0 { 0.0 } else { (n as f64 / d as f64) * 100.0 };
        println!(
            "\n  inside indexer coverage:  {:>7} / {:>7} = {:>5.1}%   (the defensible rate)",
            in_res, in_tot, pc(in_res, in_tot)
        );
        println!(
            "  outside coverage:         {:>7} / {:>7} = {:>5.1}%   (parser only; the \
             indexer made no claim)",
            out_res, out_tot, pc(out_res, out_tot)
        );
    }

    let pct_before = if total == 0 {
        0.0
    } else {
        (before as f64 / total as f64) * 100.0
    };
    println!(
        "\n  resolved: {} -> {} of {} call sites ({:.1}% -> {:.1}%)",
        before,
        stats.already + stats.upgraded,
        total,
        pct_before,
        stats.resolved_pct()
    );
    println!("    by POSITION join (exact): {}", stats.by_position);
    println!(
        "    external, confirmed by position: {}",
        stats.external_by_position
    );
    println!("    upgraded by name match: {}", stats.upgraded);
    println!(
        "    refused, caller outside indexer coverage: {}",
        stats.outside_coverage
    );
    println!(
        "    unique name, caller outside coverage (weaker tier): {}",
        stats.unique_outside_coverage
    );
    println!(
        "    left ambiguous (several SCIP definitions share the name): {}",
        stats.ambiguous
    );
    if stats.ambiguous > stats.upgraded {
        println!(
            "      ^ more edges were left alone than resolved. This import matches a call"
        );
        println!(
            "        site to a SCIP symbol by NAME, and a name shared by several"
        );
        println!(
            "        definitions is not resolvable that way -- guessing one would be the"
        );
        println!(
            "        `Vec::push` trap. Joining on source position instead is the fix,"
        );
        println!("        and is not implemented.");
    }

    // Coverage, before anything downstream treats an absent file as dead.
    let missing = uncovered(&pr, &index);
    if !missing.is_empty() {
        println!(
            "\n{} {} file(s) with functions are NOT in the SCIP index. Their \
             edges are UNMEASURED, never dead:",
            "COVERAGE:".yellow(),
            missing.len()
        );
        for f in missing.iter().take(8) {
            println!("    {}", f);
        }
        if missing.len() > 8 {
            println!("    ... +{} more", missing.len() - 8);
        }
        println!(
            "  An indexer sees only the configuration it ran under. Build the \
             index with the same features as the code being judged, or treat \
             these files as unknown."
        );
    }

    if dry_run {
        println!("\n{} nothing written (--dry-run).", "DRY RUN:".yellow());
        return;
    }

    match serde_json::to_string(&pr).and_then(|j| {
        std::fs::write(&idx_path, j).map_err(serde_json::Error::io)
    }) {
        Ok(()) => println!("\n  {} {}", "wrote".green(), idx_path.display()),
        Err(e) => {
            eprintln!("{}: could not write the index: {}", "Error".red(), e);
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_parser::{CallSite, ParsedEntity};
    use crate::scip_import::{ScipDocument, ScipOccurrence};

    fn occ(symbol: &str, definition: bool) -> ScipOccurrence {
        ScipOccurrence {
            symbol: symbol.into(),
            symbol_roles: if definition { 1 } else { 0 },
            range: vec![1, 0, 1, 4],
        }
    }

    fn doc(path: &str, occs: Vec<ScipOccurrence>) -> ScipDocument {
        ScipDocument {
            relative_path: path.into(),
            language: "rust".into(),
            occurrences: occs,
            ..Default::default()
        }
    }

    fn idx(docs: Vec<ScipDocument>) -> ScipIndex {
        ScipIndex { documents: docs, ..Default::default() }
    }

    /// A call site whose caller file IS covered by the fixtures below --
    /// these tests exercise the name join, and an uncovered caller is refused
    /// by the boundary guard before the name join is reached (row 10b).
    /// Tests that mean to exercise the boundary use `cs_at` with an
    /// explicitly uncovered path.
    fn cs(callee: &str, conf: EdgeConfidence) -> CallSite {
        CallSite {
            caller_file: "src/caller.py".into(),
            caller_name: "caller".into(),
            callee_name: callee.into(),
            callee_file: None,
            receiver: None,
            confidence: conf,
            line: 0,
        }
    }

    fn pr(call_sites: Vec<CallSite>, entities: Vec<ParsedEntity>) -> ParseResult {
        ParseResult {
            repo: "t".into(),
            files: 1,
            entities,
            call_sites,
            entry_points: vec![],
        }
    }

    fn cs_at(callee: &str, line: usize, caller_file: &str) -> CallSite {
        CallSite {
            caller_file: caller_file.into(),
            caller_name: "caller".into(),
            callee_name: callee.into(),
            callee_file: None,
            receiver: None,
            confidence: EdgeConfidence::External,
            line,
        }
    }

    fn ref_occ(symbol: &str, line_0based: i64) -> ScipOccurrence {
        ScipOccurrence {
            symbol: symbol.into(),
            symbol_roles: 0, // a reference, not a definition
            range: vec![line_0based, 0, line_0based, 8],
        }
    }

    #[test]
    fn the_position_join_resolves_a_name_that_is_ambiguous_everywhere_else() {
        // THE POINT OF ROW 9b. `push` is defined in two files, so the name
        // join must leave it alone (the Vec::push trap). The POSITION join
        // resolves it exactly, because SCIP recorded which symbol sits on
        // that line.
        let mut p = pr(vec![cs_at("push", 7, "src/a.rs")], vec![]);
        let i = idx(vec![
            doc("src/a.rs", vec![ref_occ("scip cargo c 1 vecstore/Store#push().", 6)]),
            doc("src/store.rs", vec![occ("scip cargo c 1 vecstore/Store#push().", true)]),
            doc("src/other.rs", vec![occ("scip cargo c 1 other/Thing#push().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.by_position, 1, "the position join did not fire");
        assert_eq!(s.ambiguous, 0, "it fell through to the name join");
        assert_eq!(p.call_sites[0].callee_file.as_deref(), Some("src/store.rs"));
        assert_eq!(p.call_sites[0].confidence, EdgeConfidence::Resolved);
    }

    #[test]
    fn the_scip_path_is_a_suffix_of_the_parse_index_path() {
        // THE BUG 14 TESTS MISSED. `rust-analyzer scip` runs in a crate dir
        // and records "src/code_parser.rs"; the parse index records
        // "savants-cli/src/code_parser.rs" from the repo root. The first
        // version keyed the join on path EQUALITY and fired on NOTHING
        // against the real index -- while every unit test passed, because
        // each fixture used one convention on both sides.
        let mut p = pr(vec![cs_at("helper", 9, "savants-cli/src/a.rs")], vec![]);
        let i = idx(vec![
            // SCIP's path is crate-relative; the call site's is repo-relative.
            doc("src/a.rs", vec![ref_occ("scip cargo c 1 helper().", 8)]),
            doc("src/lib.rs", vec![occ("scip cargo c 1 helper().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.by_position, 1, "the crate-relative SCIP path did not match");
        assert_eq!(p.call_sites[0].callee_file.as_deref(), Some("src/lib.rs"));
    }

    #[test]
    fn a_suffix_match_requires_a_path_boundary() {
        // "src/a.rs" must not match "othersrc/a.rs" -- the suffix check is
        // anchored on "/" for exactly this reason.
        let mut p = pr(vec![cs_at("helper", 9, "othersrc/a.rs")], vec![]);
        let i = idx(vec![
            doc("rc/a.rs", vec![ref_occ("scip cargo c 1 helper().", 8)]),
            doc("src/lib.rs", vec![occ("scip cargo c 1 helper().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.by_position, 0, "matched across a path boundary");
    }

    #[test]
    fn line_zero_means_not_recorded_and_never_line_one() {
        // An index written before CallSite carried a line deserializes to 0.
        // Reading that as line 1 would join every such edge to whatever
        // happens to sit on the first line of the file.
        let mut p = pr(vec![cs_at("helper", 0, "src/a.rs")], vec![]);
        let i = idx(vec![
            doc("src/a.rs", vec![ref_occ("scip cargo c 1 helper().", 0)]),
            doc("src/lib.rs", vec![occ("scip cargo c 1 helper().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.by_position, 0, "line 0 was treated as a real position");
        // It may still resolve by NAME, which is correct -- just not by position.
        assert_eq!(s.upgraded, 1);
    }

    #[test]
    fn two_calls_on_one_line_are_left_to_the_name_join() {
        // `f(g(x))` puts two references on one line. The position alone does
        // not disambiguate, so narrowing by callee name must leave exactly
        // one candidate or the join declines.
        let mut p = pr(vec![cs_at("g", 5, "src/a.rs")], vec![]);
        let i = idx(vec![
            doc("src/a.rs", vec![
                ref_occ("scip cargo c 1 mod_one/g().", 4),
                ref_occ("scip cargo c 1 mod_two/g().", 4),
            ]),
            doc("src/one.rs", vec![occ("scip cargo c 1 mod_one/g().", true)]),
            doc("src/two.rs", vec![occ("scip cargo c 1 mod_two/g().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.by_position, 0, "two same-named symbols on a line were resolved anyway");
    }

    #[test]
    fn a_position_hit_whose_symbol_is_external_is_counted_not_guessed() {
        // SCIP names the symbol at this position but defines it nowhere in
        // the index: genuinely external, and now KNOWN rather than assumed.
        let mut p = pr(vec![cs_at("push", 3, "src/a.rs")], vec![]);
        let i = idx(vec![doc("src/a.rs", vec![ref_occ("scip cargo std 1 vec/Vec#push().", 2)])]);
        let s = apply(&mut p, &i);
        assert_eq!(s.external_by_position, 1);
        assert_eq!(s.by_position, 0);
        assert!(p.call_sites[0].callee_file.is_none(), "an external symbol was given a file");
        assert_eq!(p.call_sites[0].confidence, EdgeConfidence::External);
    }

    #[test]
    fn a_definition_occurrence_is_not_a_reference_for_the_position_join() {
        // The line of a DEFINITION is not a call site. Treating it as one
        // would make every function resolve to itself.
        let mut p = pr(vec![cs_at("helper", 3, "src/lib.rs")], vec![]);
        let i = idx(vec![doc("src/caller.py", vec![]), doc("src/lib.rs", vec![occ("scip cargo c 1 helper().", true)])]);
        let s = apply(&mut p, &i);
        assert_eq!(s.by_position, 0);
    }

    #[test]
    fn a_wrong_file_does_not_join_even_at_the_right_line() {
        let mut p = pr(vec![cs_at("helper", 7, "src/OTHER.rs")], vec![]);
        let i = idx(vec![
            doc("src/a.rs", vec![ref_occ("scip cargo c 1 helper().", 6)]),
            doc("src/lib.rs", vec![occ("scip cargo c 1 helper().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.by_position, 0, "joined across files");
    }

    #[test]
    fn a_unique_scip_definition_resolves_an_unresolved_edge() {
        let mut p = pr(vec![cs("helper", EdgeConfidence::External)], vec![]);
        let i = idx(vec![doc("src/caller.py", vec![]), doc("src/lib.rs", vec![occ("scip cargo c 1 helper().", true)])]);
        let s = apply(&mut p, &i);
        assert_eq!(s.upgraded, 1);
        assert_eq!(p.call_sites[0].callee_file.as_deref(), Some("src/lib.rs"));
        assert_eq!(p.call_sites[0].confidence, EdgeConfidence::Resolved);
    }

    #[test]
    fn a_unique_callee_outside_coverage_gets_the_weaker_tier() {
        // ROW 10d. The boundary guard refused 33,778 pandas edges (20% of
        // refusals) whose callee is uniquely defined, and spot-checking
        // proved them right -- test_sql.py:46 does
        // `from pandas import read_sql_query`. Record them, under a tier
        // that states its own reason.
        let mut p = pr(vec![cs_at("read_sql_query", 7, "tests/test_sql.py")], vec![]);
        let i = idx(vec![
            doc("src/sql.py", vec![occ("scip pypi p 1 read_sql_query().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.unique_outside_coverage, 1);
        assert_eq!(s.outside_coverage, 0, "it was refused instead of recorded");
        assert_eq!(p.call_sites[0].callee_file.as_deref(), Some("src/sql.py"));
        assert_eq!(
            p.call_sites[0].confidence,
            EdgeConfidence::UniqueNameOutsideCoverage,
            "a weak claim was recorded as Resolved"
        );
    }

    #[test]
    fn the_weaker_tier_is_never_counted_as_resolved() {
        // The whole point: `resolved_pct` must not reinflate by this tier.
        // Counting it would undo the coverage-boundary guard (row 10b) while
        // appearing to add precision.
        let mut p = pr(
            vec![
                cs_at("unique_fn", 3, "tests/t.py"),   // -> weaker tier
                cs_at("other_fn", 4, "src/covered.py"), // -> Resolved
            ],
            vec![],
        );
        let i = idx(vec![
            doc("src/covered.py", vec![]),
            doc("src/lib.py", vec![
                occ("scip pypi p 1 unique_fn().", true),
                occ("scip pypi p 1 other_fn().", true),
            ]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.unique_outside_coverage, 1);
        assert_eq!(s.upgraded, 1);
        assert_eq!(s.total(), 2);
        // 1 of 2 resolved -- the weak one must NOT count toward it.
        assert!((s.resolved_pct() - 50.0).abs() < 0.01, "{}", s.resolved_pct());
    }

    #[test]
    fn an_ambiguous_callee_outside_coverage_is_still_refused() {
        // The tier rests on UNIQUENESS. Several definitions and an unindexed
        // caller is two uncertainties stacked, and must stay refused.
        let mut p = pr(vec![cs_at("push", 3, "tests/t.py")], vec![]);
        let i = idx(vec![
            doc("src/a.py", vec![occ("scip pypi p 1 A#push().", true)]),
            doc("src/b.py", vec![occ("scip pypi p 1 B#push().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.unique_outside_coverage, 0, "an ambiguous name got the tier");
        assert_eq!(s.outside_coverage, 1);
        assert_eq!(p.call_sites[0].callee_file, None);
    }

    #[test]
    fn a_builtin_outside_coverage_does_not_get_the_tier_either() {
        // The runtime-owned guard (row 10b, first half) runs at map
        // CONSTRUCTION, so `list` is not a key -- which means the weaker tier
        // cannot resurrect it. Pins that the two guards compose.
        let mut p = pr(vec![cs_at("list", 3, "tests/t.py")], vec![]);
        let i = idx(vec![doc("src/a.py", vec![occ("scip pypi p 1 Weird#list().", true)])]);
        let s = apply(&mut p, &i);
        assert_eq!(s.unique_outside_coverage, 0, "a builtin got the weaker tier");
        assert_eq!(s.outside_coverage, 1);
        assert_eq!(p.call_sites[0].callee_file, None);
    }

    #[test]
    fn the_name_join_refuses_a_caller_the_indexer_never_saw() {
        // ROW 10b, second half. Measured on pandas: of 69,651 edges the
        // import newly resolved, 64,403 (92%) had a caller SCIP never
        // indexed -- tests, benchmarks, scripts. Matching those against
        // SCIP's symbol table is a guess dressed as a resolution: the
        // indexer made no claim about that file.
        let mut p = pr(
            vec![
                cs_at("helper", 5, "tests/test_thing.py"),   // uncovered caller
                cs_at("helper", 5, "src/covered.py"),        // covered caller
            ],
            vec![],
        );
        let i = idx(vec![
            doc("src/covered.py", vec![]),
            doc("src/lib.py", vec![occ("scip pypi p 1 helper().", true)]),
        ]);
        let s = apply(&mut p, &i);
        // Since row 10d, an uncovered caller whose callee is UNIQUE gets the
        // weaker tier rather than a flat refusal -- `helper` is unique here,
        // so this asserts the tier, not `outside_coverage`. What still must
        // hold: the uncovered caller is NOT `Resolved`.
        assert_eq!(s.unique_outside_coverage, 1, "the uncovered caller was not tiered");
        assert_eq!(s.upgraded, 1, "the covered caller should still resolve");
        assert_eq!(
            p.call_sites[0].confidence,
            EdgeConfidence::UniqueNameOutsideCoverage,
            "the uncovered caller was recorded as proven"
        );
        assert_eq!(p.call_sites[1].confidence, EdgeConfidence::Resolved);
        assert_eq!(p.call_sites[1].callee_file.as_deref(), Some("src/lib.py"));
    }

    #[test]
    fn the_refusal_is_counted_not_hidden_in_unknown() {
        // Folding it into `unknown` would make the refusal invisible, and
        // "we declined to guess" is a different fact from "no definition
        // exists". The totals must still add up.
        let mut p = pr(vec![cs_at("whatever", 3, "bench/b.py")], vec![]);
        let i = idx(vec![doc("src/a.py", vec![occ("scip pypi p 1 x().", true)])]);
        let s = apply(&mut p, &i);
        assert_eq!(s.outside_coverage, 1);
        assert_eq!(s.unknown, 0, "the refusal leaked into unknown");
        assert_eq!(s.total(), 1, "totals must account for every call site");
    }

    #[test]
    fn the_position_join_and_the_boundary_guard_agree_on_coverage() {
        // THE ORDER OF THESE TWO IS UNOBSERVABLE, and that is a fact about
        // the design rather than a gap in the test. Both use the same suffix
        // rule, so any caller the position join can resolve is also a caller
        // `caller_is_covered` admits -- mutation M3 moved the guard above the
        // position join and nothing changed, correctly. Two attempts at a
        // discriminating fixture failed for that reason.
        //
        // What IS worth pinning: the two never disagree. A position-joinable
        // caller is never refused, and an uncovered caller is never
        // position-joined.
        let mut p = pr(
            vec![
                cs_at("helper", 9, "pkg/src/a.py"),  // position-joinable
                cs_at("other", 4, "tests/t.py"),     // uncovered, must refuse
            ],
            vec![],
        );
        let i = idx(vec![
            doc("src/a.py", vec![ref_occ("scip pypi p 1 helper().", 8)]),
            doc("src/lib.py", vec![occ("scip pypi p 1 helper().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.by_position, 1, "the position join did not run");
        assert_eq!(s.outside_coverage, 1, "the uncovered caller was not refused");
        assert_eq!(p.call_sites[0].callee_file.as_deref(), Some("src/lib.py"));
        assert_eq!(p.call_sites[1].callee_file, None);
    }

    #[test]
    fn a_runtime_owned_name_never_resolves_by_name_match() {
        // ROW 10b. Measured on pandas: 4,352 resolved edges (4.3%) pointed at
        // a Python builtin -- `list` 2,801, `str` 830, `open` 267. Every one
        // is wrong by construction: a builtin is not defined in pandas, so
        // the edge named some same-named method elsewhere in the tree.
        //
        // `dtypes.py:785` really does contain `def str(self)`, which is
        // exactly why the name join cannot be trusted here: a real definition
        // exists, and it is still not what `str(dependency)` meant.
        for name in ["list", "str", "len", "open", "isinstance", "range", "type"] {
            // The caller must be COVERED, or the boundary guard refuses it
            // first and this would pass for the wrong reason.
            let mut p = pr(vec![cs_at(name, 3, "src/thing.py")], vec![]);
            let i = idx(vec![doc(
                "src/thing.py",
                vec![occ(&format!("scip pypi pandas 1 Thing#{name}()."), true)],
            )]);
            let s = apply(&mut p, &i);
            assert_eq!(s.upgraded, 0, "{name} resolved by name match");
            assert_eq!(p.call_sites[0].callee_file, None, "{name} got a file");
            assert_eq!(p.call_sites[0].confidence, EdgeConfidence::External);
        }
    }

    #[test]
    fn a_method_name_is_not_runtime_owned_and_still_resolves() {
        // DELIBERATELY NARROWER than code_graph::is_builtin_name, which also
        // lists `append`, `get`, `keys`, `push`. A repo CAN define a method
        // called `get`, and refusing those would discard real resolutions --
        // measured at 3.4% of pandas call sites versus 13.8% for true
        // builtins. The rule is "the runtime owns this name", never "this
        // name is common".
        for name in ["get", "append", "keys", "push", "items", "update"] {
            let mut p = pr(vec![cs_at(name, 3, "src/store.py")], vec![]);
            let i = idx(vec![doc(
                "src/store.py",
                vec![occ(&format!("scip pypi pandas 1 Store#{name}()."), true)],
            )]);
            let s = apply(&mut p, &i);
            assert_eq!(s.upgraded, 1, "{name} was wrongly refused");
            assert_eq!(p.call_sites[0].callee_file.as_deref(), Some("src/store.py"));
        }
    }

    #[test]
    fn the_guard_holds_even_when_a_real_definition_exists() {
        // `dtypes.py:785` in pandas really does contain `def str(self)`, so
        // the guard has to hold against a REAL definition, not just against
        // an absent one. That is the case this pins.
        //
        // The guard sits at map CONSTRUCTION rather than at lookup, which is
        // behaviourally identical today -- mutation M3 moved it to the lookup
        // and nothing failed, correctly, because there is only one consumer.
        // Construction is still the right place: it means a future consumer
        // of `by_leaf` cannot resolve a builtin by forgetting a check. That
        // is a maintainability argument, not an observable one, and it is
        // recorded here rather than defended with a test that cannot fail.
        let mut p = pr(
            vec![cs_at("list", 3, "src/a.py"), cs_at("helper", 4, "src/a.py")],
            vec![],
        );
        let i = idx(vec![doc(
            "src/a.py",
            vec![
                occ("scip pypi p 1 Weird#list().", true),
                occ("scip pypi p 1 helper().", true),
            ],
        )]);
        let s = apply(&mut p, &i);
        assert_eq!(s.upgraded, 1, "exactly one of the two should resolve");
        assert_eq!(p.call_sites[0].callee_file, None, "list resolved anyway");
        assert_eq!(p.call_sites[1].callee_file.as_deref(), Some("src/a.py"));
    }

    #[test]
    fn a_name_defined_in_several_files_is_left_alone_not_guessed() {
        // THE TRAP, in a new costume. 1,449 unresolved edges in this repo were
        // `Vec::push` whose single tree-sitter candidate was a TypeScript
        // `push`. Matching a SCIP leaf name across a whole index has the same
        // hazard, so a non-unique leaf must stay unresolved.
        let mut p = pr(vec![cs("push", EdgeConfidence::External)], vec![]);
        let i = idx(vec![
            doc("src/caller.py", vec![]),
            doc("a.rs", vec![occ("scip cargo c 1 push().", true)]),
            doc("b.rs", vec![occ("scip cargo c 1 push().", true)]),
        ]);
        let s = apply(&mut p, &i);
        assert_eq!(s.upgraded, 0, "an ambiguous name was resolved anyway");
        assert_eq!(s.ambiguous, 1);
        assert!(p.call_sites[0].callee_file.is_none());
        assert_eq!(p.call_sites[0].confidence, EdgeConfidence::External);
    }

    #[test]
    fn an_already_resolved_edge_is_not_touched() {
        let mut c = cs("helper", EdgeConfidence::Resolved);
        c.callee_file = Some("original.rs".into());
        let mut p = pr(vec![c], vec![]);
        let i = idx(vec![doc("src/caller.py", vec![]),
                         doc("other.rs", vec![occ("scip cargo c 1 helper().", true)])]);
        let s = apply(&mut p, &i);
        assert_eq!(s.already, 1);
        assert_eq!(s.upgraded, 0);
        assert_eq!(
            p.call_sites[0].callee_file.as_deref(),
            Some("original.rs"),
            "SCIP overwrote a resolution the parser already had"
        );
    }

    #[test]
    fn a_reference_occurrence_is_not_a_definition() {
        // Only DEFINITION occurrences (symbol_roles & 1) locate a symbol. A
        // reference says where it is USED, and treating one as a definition
        // would point every caller at its own file.
        let mut p = pr(vec![cs("helper", EdgeConfidence::External)], vec![]);
        let i = idx(vec![doc("src/caller.py", vec![]), doc("caller.rs", vec![occ("scip cargo c 1 helper().", false)])]);
        let s = apply(&mut p, &i);
        assert_eq!(s.upgraded, 0);
        assert_eq!(s.unknown, 1);
    }

    #[test]
    fn a_name_with_no_scip_definition_counts_as_unknown_not_resolved() {
        let mut p = pr(vec![cs("println", EdgeConfidence::External)], vec![]);
        let i = idx(vec![doc("src/caller.py", vec![]), doc("src/lib.rs", vec![occ("scip cargo c 1 helper().", true)])]);
        let s = apply(&mut p, &i);
        assert_eq!(s.unknown, 1);
        assert_eq!(s.upgraded, 0);
    }

    #[test]
    fn the_percentage_counts_both_pre_existing_and_upgraded_resolutions() {
        let mut p = pr(
            vec![
                cs("a", EdgeConfidence::Resolved),
                cs("b", EdgeConfidence::External),
                cs("c", EdgeConfidence::External),
                cs("d", EdgeConfidence::External),
            ],
            vec![],
        );
        let i = idx(vec![doc("src/caller.py", vec![]),
                         doc("x.rs", vec![occ("scip cargo c 1 b().", true)])]);
        let s = apply(&mut p, &i);
        assert_eq!((s.already, s.upgraded, s.unknown), (1, 1, 2));
        assert_eq!(s.total(), 4);
        assert!((s.resolved_pct() - 50.0).abs() < 0.01, "{}", s.resolved_pct());
    }

    #[test]
    fn an_empty_index_resolves_nothing_and_does_not_panic() {
        // An index with NO documents covers nothing, so every caller is
        // outside coverage and the refusal is the correct outcome -- it was
        // `unknown` before the boundary guard (row 10b).
        let mut p = pr(vec![cs("a", EdgeConfidence::External)], vec![]);
        let s = apply(&mut p, &idx(vec![]));
        assert_eq!(s.upgraded, 0);
        assert_eq!(s.outside_coverage, 1);
        assert_eq!(s.total(), 1);
        assert_eq!(p.call_sites[0].confidence, EdgeConfidence::External);
    }

    #[test]
    fn files_with_functions_but_no_scip_document_are_reported_uncovered() {
        // rust-analyzer indexed 82 of 99 .rs files here and all 17 it skipped
        // were router-ee gated. A consumer reading "absent" as "unreachable"
        // calls that whole router dead, so the import must surface it.
        let ent = |f: &str| ParsedEntity {
            kind: "function".into(),
            name: "f".into(),
            file: f.into(),
            line: 1,
            end_line: 2,
            body: String::new(),
            params: vec![],
            import_source: String::new(),
            import_names: vec![],
        };
        let p = pr(vec![], vec![ent("covered.rs"), ent("gated.rs")]);
        let i = idx(vec![doc("covered.rs", vec![])]);
        let missing = uncovered(&p, &i);
        assert_eq!(missing, vec!["gated.rs".to_string()]);
    }
}
