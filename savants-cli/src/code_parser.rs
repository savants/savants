//! Code parser - tree-sitter based source code parser.
//!
//! This module ONLY parses files and extracts structured metadata.
//! It does NOT touch any database, graph, or network resource.
//! The output is serializable JSON that can be sent to the cloud API
//! for graph construction.
//!
//! This is the module that ships in the binary. The graph construction
//! (Cypher queries, edge resolution, schema) stays server-side.

use serde::{Serialize, Deserialize};
use std::collections::HashMap;
use std::path::Path;
use walkdir::WalkDir;

/// Parsed entity from source code - serializable, no graph references.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ParsedEntity {
    pub kind: String,       // "function", "class", "interface", "import"
    pub name: String,
    pub file: String,       // relative path
    pub line: usize,
    pub end_line: usize,
    pub body: String,       // first 2000 chars
    pub params: Vec<String>,
    pub import_source: String,
    pub import_names: Vec<String>,
}

/// Result of parsing a repository - serializable JSON.
#[derive(Debug, Serialize, Deserialize)]
pub struct ParseResult {
    pub repo: String,
    pub files: usize,
    pub entities: Vec<ParsedEntity>,
    pub call_sites: Vec<CallSite>,
    /// Functions the runtime can enter with no in-repo caller. Empty on an
    /// index written before 2026-10-28, which reads as "not measured" rather
    /// than "none exist" (rule 1) — see `entry_points_were_measured`.
    #[serde(default)]
    pub entry_points: Vec<EntryPoint>,
}

/// How a function can be entered without any in-repo caller.
///
/// 2026-10-28. `dead_code` used an 11-name hardcoded entry-point list — one
/// of which (`poll_telegram`) belongs to a different project and occurs zero
/// times here. Framework entry points are never called by your code: a
/// `#[tokio::main]`, an axum route handler, a `#[test]`, a `pub extern "C"`.
/// Those markers sit ABOVE the function, and the stored `body` starts AT
/// `fn`, so the index structurally could not see them.
///
/// Published dead-code research puts this precisely: the hard part is the
/// entry points, not the graph. A reachability answer is only as good as its
/// root set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// `fn main`, `#[tokio::main]`, a `main` in any language.
    ProcessMain,
    /// A test the harness invokes: `#[test]`, `#[tokio::test]`, `test_*`,
    /// `describe`/`it`. Reachable, but NOT a reason to call production code
    /// live — callers of this are test-only.
    Test,
    /// A route or framework callback: `#[get(...)]`, `app.get(...)`,
    /// `@app.route`, an axum/express handler.
    Route,
    /// Exported across an FFI or module boundary: `pub extern`,
    /// `#[no_mangle]`, `#[wasm_bindgen]`, `export default`.
    Exported,
    /// A trait/interface method an external caller dispatches to, including
    /// `Drop::drop` and `Default::default`.
    TraitImpl,
}

/// A function the runtime can enter without an in-repo call edge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryPoint {
    pub file: String,
    pub name: String,
    pub kind: EntryKind,
    /// The text that proved it — the attribute or construct, so a reader can
    /// check the classification instead of trusting it.
    pub evidence: String,
}

/// A call site: function A calls function B.
///
/// 2026-10-27: `callee_file` and `confidence` were added so resolution
/// happens ONCE at index time instead of on every query. Before this, the
/// callee was a bare name and any two functions sharing it were the same
/// node — 7% of single-target edges crossed a language boundary (Python
/// "calling" TypeScript) and 18% had several same-language candidates the
/// graph picked among arbitrarily.
///
/// Both new fields carry `#[serde(default)]` so an index written by an older
/// build still deserializes. An old index therefore reports
/// `EdgeConfidence::Unresolved` for every edge, which is honest: that build
/// did not measure this, and absence must not read as "resolved" (rule 1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallSite {
    pub caller_file: String,
    pub caller_name: String,
    pub callee_name: String,
    /// The definition this edge was resolved to, when exactly one plausible
    /// candidate exists. `None` means unresolved — external, ambiguous, or
    /// written by a build that predates resolution. Never a guess.
    #[serde(default)]
    pub callee_file: Option<String>,
    /// The receiver the call was made through, as the AST reports it: `s` in
    /// `s.as_str()`, `Vec` in `Vec::new()`, `self` in `self.helper()`.
    /// `None` for a bare `foo()`.
    ///
    /// 2026-10-27: calls were extracted by `(\w+)\s*\(` over body text,
    /// which DISCARDED the receiver — so `s.as_str()` became an edge to a
    /// bare `as_str` matching every same-named definition in the repo. That
    /// single omission produced the whole ambiguous bucket: 5,668 edges, led
    /// by `as_str` (1,199), `len` (1,156), `is_empty` (896).
    ///
    /// The crate already parsed a full tree-sitter AST for 10 languages and
    /// threw it away here. `call_expression` exposes the receiver directly,
    /// so this is read from the tree, never inferred.
    #[serde(default)]
    pub receiver: Option<String>,
    /// How the target was determined. Defaults to `Unresolved` on an old
    /// index rather than claiming a confidence that was never computed.
    #[serde(default)]
    pub confidence: EdgeConfidence,
    /// 1-based source line of the call, for joining against a SCIP
    /// occurrence's range.
    ///
    /// 2026-10-28, goal row 9b. `calls_for_file` already computed this -- it
    /// attributes each call to its innermost enclosing function by line
    /// range -- and then DISCARDED it when building the CallSite. Without a
    /// position, SCIP import can only match by callee NAME, which leaves 706
    /// edges ambiguous and cannot resolve the common case at all: a name
    /// shared by several definitions. With it, a call joins to the exact
    /// symbol SCIP recorded at that position.
    ///
    /// `0` means "not recorded" -- the value an index written before this
    /// field deserializes to. A real line is always >= 1, so 0 is
    /// unambiguous and must never be treated as line 1.
    #[serde(default)]
    pub line: usize,
}

/// How confidently a call edge's target was identified, decided at index
/// time while the whole entity set is in scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EdgeConfidence {
    /// Not computed. The value an index from an older build deserializes to.
    #[default]
    Unresolved,
    /// Exactly one same-language definition in the repo.
    Resolved,
    /// The caller's own file defines the callee. A same-file definition
    /// shadows any other, so this is a fact, not a heuristic.
    SameFile,
    /// Several same-language candidates and no local one. Deliberately NOT
    /// narrowed further: 40% of these are calls to common methods (`len`,
    /// `as_str`, `default`) where the real target is a stdlib method on a
    /// local variable and no repo definition is correct. Picking a winner
    /// would invent a caller relationship.
    Ambiguous,
    /// No definition anywhere in the index — a crate, stdlib or runtime
    /// function. The caller is still a real caller of something.
    External,
    /// The callee has exactly ONE definition in the repo, but the indexer
    /// never saw the CALLER's file — so no compiler-grade evidence connects
    /// them, and the only thing supporting the edge is that no other
    /// candidate exists.
    ///
    /// 2026-10-28, goal row 10d. The coverage-boundary guard refuses a
    /// name match when the caller is unindexed, and that refusal discards
    /// 33,778 pandas edges (20% of all refusals) whose callee is uniquely
    /// defined — `assert_frame_equal` 8,179, `assert_series_equal` 5,587,
    /// `date_range` 2,136. Spot-checked and CORRECT:
    /// `pandas/tests/io/test_sql.py:46` really does
    /// `from pandas import read_sql_query`, so all 70 of its calls were
    /// right.
    ///
    /// This is a WEAKER claim than `Resolved` on purpose and must never be
    /// counted as proven. A unique definition is an argument from absence:
    /// it holds only while the index is complete, and the index excludes
    /// whatever the caller's own file imports from outside the repo. A test
    /// file calling `date_range` almost certainly means pandas'; a test file
    /// calling a name that also exists in a vendored dependency does not.
    UniqueNameOutsideCoverage,
}

pub struct CodeParser {
    repo_name: String,
    workspace_map: HashMap<String, String>,
}

impl CodeParser {
    pub fn new(repo_name: &str) -> Self {
        Self { repo_name: repo_name.to_string(), workspace_map: HashMap::new() }
    }

    /// Which language family a path belongs to, for edge resolution.
    ///
    /// Families, not extensions: ts/tsx/js/jsx/mjs/cjs genuinely call each
    /// other, c/h/cpp/hpp are one unit, java/kt/scala interoperate. An
    /// unrecognised extension yields `None`, which the caller treats as
    /// "cannot claim a boundary" rather than "different language".
    pub fn language_family(path: &str) -> Option<&'static str> {
        let ext = path.rsplit_once('.').map(|(_, e)| e)?;
        Some(match ext {
            "rs" => "rust",
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => "js",
            "py" | "pyi" => "python",
            "go" => "go",
            "rb" => "ruby",
            "java" | "kt" | "kts" | "scala" => "jvm",
            "c" | "h" | "cc" | "cpp" | "hpp" | "cxx" => "c",
            "cs" => "dotnet",
            "php" => "php",
            "swift" => "swift",
            "sh" | "bash" | "zsh" => "shell",
            _ => return None,
        })
    }

    /// Can a call in `caller_file` plausibly reach a definition in
    /// `callee_file`? True when unknown — suppressing a true caller is worse
    /// than keeping a false one, because "no callers" reads as "safe to
    /// delete" (rule 1).
    pub fn same_language_family(caller_file: &str, callee_file: &str) -> bool {
        match (
            Self::language_family(caller_file),
            Self::language_family(callee_file),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }

    /// Find functions the runtime can enter with no in-repo caller.
    ///
    /// Reads the LINES ABOVE each function, which is where the proof lives:
    /// `#[tokio::main]`, `#[test]`, `#[get("/x")]`, `#[no_mangle]`,
    /// `@app.route`, a decorator. The stored `body` begins at `fn`, so none of
    /// this was visible to the old name-matching approach.
    ///
    /// Classification carries its evidence so a reader can check it. A
    /// function with no marker is NOT an entry point here — absence of a
    /// marker is unknown, and `dead_code` must say so rather than treat an
    /// unmeasured root set as a complete one (rule 1).
    fn detect_entry_points(
        entities: &[ParsedEntity],
        sources: &std::collections::HashMap<String, Vec<String>>,
    ) -> Vec<EntryPoint> {
        // (marker, kind). Checked as substrings of the attribute/decorator
        // lines above a function, not of its body.
        const MARKERS: &[(&str, EntryKind)] = &[
            ("#[tokio::main]", EntryKind::ProcessMain),
            ("#[actix_web::main]", EntryKind::ProcessMain),
            ("#[test]", EntryKind::Test),
            ("#[tokio::test]", EntryKind::Test),
            ("#[bench]", EntryKind::Test),
            ("@pytest", EntryKind::Test),
            ("#[get(", EntryKind::Route),
            ("#[post(", EntryKind::Route),
            ("#[put(", EntryKind::Route),
            ("#[delete(", EntryKind::Route),
            ("#[route(", EntryKind::Route),
            ("@app.route", EntryKind::Route),
            ("@router.", EntryKind::Route),
            ("@app.get", EntryKind::Route),
            ("@app.post", EntryKind::Route),
            ("#[no_mangle]", EntryKind::Exported),
            ("#[wasm_bindgen]", EntryKind::Exported),
            ("#[pyfunction]", EntryKind::Exported),
            ("#[napi]", EntryKind::Exported),
        ];

        let mut out = Vec::new();
        for e in entities {
            if e.kind != "function" {
                continue;
            }
            let Some(lines) = sources.get(&e.file) else {
                continue;
            };

            // `fn main` is a process entry in every language that has one.
            if e.name == "main" {
                out.push(EntryPoint {
                    file: e.file.clone(),
                    name: e.name.clone(),
                    kind: EntryKind::ProcessMain,
                    evidence: "fn main".to_string(),
                });
                continue;
            }

            // Walk upward over attributes, decorators, comments and blanks.
            // Stop at the first line that is none of those: anything further
            // up belongs to a different item.
            let start = e.line.saturating_sub(1);
            let mut found: Option<(EntryKind, String)> = None;
            for k in (0..start).rev() {
                let raw = lines.get(k).map(|s| s.trim()).unwrap_or("");
                let is_attr = raw.starts_with("#[")
                    || raw.starts_with("@")
                    || raw.starts_with("//")
                    || raw.starts_with("///")
                    || raw.starts_with("#")
                    || raw.is_empty();
                if !is_attr {
                    break;
                }
                if let Some((m, kind)) = MARKERS
                    .iter()
                    .find(|(m, _)| raw.contains(m))
                    .map(|(m, k)| (*m, *k))
                {
                    found = Some((kind, m.to_string()));
                    break;
                }
            }

            // `pub extern` / `export default` are on the signature line.
            if found.is_none() {
                let sig = lines.get(start).map(|s| s.trim()).unwrap_or("");
                for m in ["pub extern", "export default", "pub unsafe extern"] {
                    if sig.contains(m) {
                        found = Some((EntryKind::Exported, m.to_string()));
                        break;
                    }
                }
            }

            // A trait method is dispatched externally: `drop`, `default`,
            // `fmt`, `next`, `from`, `try_from`, `poll`. Named conservatively
            // -- a false entry point hides dead code, which is the safer
            // error here, but a long list hides a lot of it.
            if found.is_none()
                && matches!(
                    e.name.as_str(),
                    "drop" | "default" | "fmt" | "poll" | "from" | "try_from" | "into"
                )
            {
                found = Some((EntryKind::TraitImpl, format!("trait method `{}`", e.name)));
            }

            if let Some((kind, evidence)) = found {
                out.push(EntryPoint {
                    file: e.file.clone(),
                    name: e.name.clone(),
                    kind,
                    evidence,
                });
            }
        }
        out
    }

    /// Names the language runtime owns, which a repo cannot define even when
    /// it defines a method of the same name.
    ///
    /// GOAL-operability row 4. Measured on pandas: 830 edges pointed `str` at
    /// `pandas/core/dtypes/dtypes.py:785`, which really does contain
    /// `def str(self)` — while the call site was
    /// `scripts/validate_min_versions_in_sync.py:148`,
    /// `search_text = str(dependency)`, the builtin. So this is not a missing
    /// definition: it is the parser resolving a builtin call to a same-named
    /// METHOD, which is the `Vec::push` trap in Python.
    ///
    /// A BARE call decides it. `str(x)` is the builtin; `obj.str()` is the
    /// method, and the receiver path already handles that — so the guard
    /// applies only when there is no receiver, and a genuine method call on
    /// the same name still resolves.
    ///
    /// DELIBERATELY the same narrow rule as `commands::scip::is_runtime_owned`
    /// and NOT `code_graph::is_builtin_name`, which also lists method names
    /// (`append`, `get`, `keys`, `push`). A repo CAN define `get` — measured
    /// at 3.4% of pandas call sites against 13.8% for true builtins — so
    /// refusing those would discard real resolutions. The rule is "the
    /// runtime owns this name", never "this name is common".
    fn runtime_owns_bare_name(name: &str) -> bool {
        // Python builtins that are callable as a bare name. Keyword-like
        // entries are absent on purpose: `except`/`raise`/`yield` are parser
        // artifacts rather than callees.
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
            // Added 2026-10-29 after an adversarial test resolved a bare
            // `breakpoint()` to a repo `def breakpoint(self)` — the exact
            // wrong-edge class this guard fixes for `str`. `aiter`/`anext`
            // are the 3.10 async pair and were missing for the same reason:
            // the list was written from memory rather than from the language
            // reference.
            "breakpoint", "aiter", "anext", "exit", "quit",
        ];
        const JS: &[&str] = &[
            "parseInt", "parseFloat", "isNaN", "isFinite", "encodeURIComponent",
            "decodeURIComponent", "setTimeout", "setInterval", "clearTimeout",
            "clearInterval",
            // Same finding: a bare `fetch()` resolved to a repo class method.
            // These are globals in every modern runtime (browser, Node 18+,
            // Deno, workers), so a repo cannot own the bare name.
            "fetch", "alert", "confirm", "prompt", "atob", "btoa",
            "structuredClone", "queueMicrotask", "requestAnimationFrame",
            "cancelAnimationFrame", "require",
        ];
        PY.contains(&name) || JS.contains(&name)
    }

    /// Resolve every call edge's target, once, with the whole entity set in
    /// scope.
    ///
    /// 2026-10-27. This logic lived in the MCP query path, where it ran on
    /// every `callers`/`where_used`/`blast_radius` call and re-derived the
    /// same answer each time. Moving it here makes the stored index
    /// self-describing: a consumer reads `confidence` instead of
    /// recomputing it, and a stale index says `Unresolved` rather than
    /// implying it measured something.
    ///
    /// Imports are excluded from definition sites: an import names a
    /// symbol, it does not define one.
    fn resolve_call_sites(entities: &[ParsedEntity], call_sites: &mut [CallSite]) {
        let mut defs: HashMap<&str, Vec<&str>> = HashMap::new();
        for e in entities {
            if e.kind != "import" {
                defs.entry(e.name.as_str())
                    .or_default()
                    .push(e.file.as_str());
            }
        }
        for v in defs.values_mut() {
            v.sort_unstable();
            v.dedup();
        }

        // Types defined in THIS repo. A receiver naming one of these can
        // reach a local method; a receiver naming anything else is a method
        // call on a foreign value, whatever same-named functions exist here.
        let local_types: std::collections::HashSet<&str> = entities
            .iter()
            .filter(|e| e.kind == "class" || e.kind == "interface")
            .map(|e| e.name.as_str())
            .collect();

        for cs in call_sites.iter_mut() {
            // An UPPERCASE receiver is a type path: `Vec::new()`,
            // `Command::new()`, `String::from()`. If that type is not defined
            // here, the call leaves the repo and must not resolve to a
            // same-named local function. This is the fabrication the regex
            // produced for `as_str` (1,199 edges), `len` (1,156) and
            // `is_empty` (896) — measured: ZERO of them have a receiver
            // naming a local type.
            //
            // A lowercase receiver (`s.as_str()`) is a variable whose type the
            // AST does not give us. That is genuinely unknown, so it falls
            // through to the candidate logic rather than being guessed either
            // way (rule 1). Resolving those needs type inference, which is
            // what a SCIP indexer provides and this parser does not.
            if let Some(recv) = cs.receiver.as_deref() {
                // `self`/`Self` resolve locally by definition.
                let is_self = recv == "self" || recv == "Self";
                // An uppercase receiver is a type path (`Vec::new()`); it is
                // local only if that type is defined here.
                let starts_upper = recv.chars().next().is_some_and(|c| c.is_uppercase());
                let local_type_path = starts_upper && local_types.contains(recv);
                if !is_self && !local_type_path {
                    // Everything else is a method call on a value whose type
                    // the AST does not give us. `state.get()` is NOT a call
                    // to a local `get` just because one exists in the same
                    // file — matching by name there is a guess, and it
                    // produced 624 of 772 fabricated edges in this repo.
                    //
                    // Resolving these needs type inference. That is what a
                    // SCIP indexer provides (rust-analyzer, scip-typescript)
                    // and this tree-sitter pass deliberately does not: an
                    // unresolved edge is honest, a guessed one is not
                    // (rule 1).
                    cs.confidence = EdgeConfidence::External;
                    cs.callee_file = None;
                    continue;
                }
            }
            // Row 4: a BARE call to a runtime-owned name is the builtin, even
            // when the repo defines a method of that name. `str(x)` is never
            // `SomeClass.str`. With a receiver this does not apply — the
            // receiver path above already decided it — so `obj.str()` still
            // resolves normally.
            if cs.receiver.is_none() && Self::runtime_owns_bare_name(&cs.callee_name) {
                cs.confidence = EdgeConfidence::External;
                cs.callee_file = None;
                continue;
            }
            let Some(candidates) = defs.get(cs.callee_name.as_str()) else {
                // No definition in the repo: a crate, stdlib or runtime
                // function. 59% of edges here. The caller is still real.
                cs.confidence = EdgeConfidence::External;
                cs.callee_file = None;
                continue;
            };
            let same_lang: Vec<&str> = candidates
                .iter()
                .copied()
                .filter(|d| Self::same_language_family(&cs.caller_file, d))
                .collect();

            match same_lang.len() {
                // Every candidate is in another language, so none of them is
                // what was called. Treated as external rather than resolved
                // to a foreign file.
                0 => {
                    cs.confidence = EdgeConfidence::External;
                    cs.callee_file = None;
                }
                1 => {
                    cs.confidence = EdgeConfidence::Resolved;
                    cs.callee_file = Some(same_lang[0].to_string());
                }
                _ => {
                    if let Some(local) = same_lang.iter().find(|d| **d == cs.caller_file) {
                        // A same-file definition shadows any other.
                        cs.confidence = EdgeConfidence::SameFile;
                        cs.callee_file = Some((*local).to_string());
                    } else {
                        // Several plausible targets and no local one. Record
                        // the ambiguity; do NOT pick. See the enum docs.
                        cs.confidence = EdgeConfidence::Ambiguous;
                        cs.callee_file = None;
                    }
                }
            }
        }
    }

    /// Parse a repository and return structured metadata as serializable JSON.
    /// No database, no graph, no network calls.
    pub fn parse_repo(&mut self, repo_path: &str) -> ParseResult {
        self.workspace_map = Self::build_workspace_map(repo_path);
        let mut entities = vec![];
        let mut call_sites = vec![];
        let mut file_count = 0;
        // Per-file source lines, kept so entry-point detection can read the
        // ATTRIBUTES ABOVE each function -- which the stored `body` (starting
        // at `fn`) can never contain.
        let mut file_sources: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();

        let skip_dirs = [
            "node_modules", ".git", "dist", "build", ".next", "target",
            "__pycache__", ".venv", "venv", "coverage", ".turbo",
            "site-packages", "dist-packages", ".eggs", ".savants",
            "savants_guard", ".tox", "egg-info",
        ];

        let savants_own_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));


        for entry in WalkDir::new(repo_path)
            .into_iter()
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                if skip_dirs.iter().any(|d| name == *d) { return false; }
                if name.ends_with(".egg-info") { return false; }
                if let Some(ref own_dir) = savants_own_dir {
                    if e.path().starts_with(own_dir) { return false; }
                }
                true
            })
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() { continue; }

            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");

            let parsed = match ext {
                "ts" | "tsx" => self.parse_file(path, repo_path, tree_sitter_typescript::language_tsx()),
                "js" | "jsx" | "mjs" | "cjs" => self.parse_file_with_fallback(
                    path, repo_path, tree_sitter_javascript::language(), Some(tree_sitter_typescript::language_tsx())
                ),
                "py" | "pyi" => self.parse_file(path, repo_path, tree_sitter_python::language()),
                "rs" => self.parse_file(path, repo_path, tree_sitter_rust::language()),
                "go" => self.parse_file(path, repo_path, tree_sitter_go::language()),
                "java" => self.parse_file(path, repo_path, tree_sitter_java::language()),
                "c" | "h" => self.parse_file(path, repo_path, tree_sitter_c::language()),
                "cpp" | "cc" | "cxx" | "hpp" | "hxx" => self.parse_file(path, repo_path, tree_sitter_cpp::language()),
                "rb" => self.parse_file(path, repo_path, tree_sitter_ruby::language()),
                "cs" => self.parse_file(path, repo_path, tree_sitter_c_sharp::language()),
                _ => continue,
            };

            if let Some(file_entities) = parsed {
                // Extract call sites from function bodies using FULL source text.
                // We read the file again to get the full body (entities have truncated bodies).
                let full_source = std::fs::read_to_string(entry.path()).unwrap_or_default();
                // Calls come from the AST now, not a regex over body text.
                // The tree is already built above; `calls_for_file` re-parses
                // with the same grammar and reads `call_expression` nodes,
                // which carry the receiver the regex discarded.
                if let Some(first) = file_entities.first() {
                    file_sources.insert(
                        first.file.clone(),
                        full_source.lines().map(|l| l.to_string()).collect(),
                    );
                }
                if let Some(lang) = Self::language_for_ext(ext) {
                    call_sites.extend(Self::calls_for_file(
                        &full_source,
                        lang,
                        &file_entities
                            .first()
                            .map(|e| e.file.clone())
                            .unwrap_or_default(),
                        &file_entities,
                    ));
                }

                entities.extend(file_entities);
                file_count += 1;
            }
        }

        // Resolve every edge now that the whole entity set is known. This
        // is the only point in parsing where that is true.
        Self::resolve_call_sites(&entities, &mut call_sites);
        let entry_points = Self::detect_entry_points(&entities, &file_sources);

        ParseResult {
            repo: self.repo_name.clone(),
            files: file_count,
            entities,
            call_sites,
            entry_points,
        }
    }

    /// Parse a single file and return its entities and call sites.
    /// Used for incremental indexing — avoids re-parsing the entire repo.
    pub fn parse_single_file(&mut self, file_path: &Path, repo_root: &str) -> Option<ParseResult> {
        let ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");

        let file_entities = match ext {
            "ts" | "tsx" => self.parse_file(file_path, repo_root, tree_sitter_typescript::language_tsx()),
            "js" | "jsx" | "mjs" | "cjs" => self.parse_file_with_fallback(
                file_path, repo_root, tree_sitter_javascript::language(), Some(tree_sitter_typescript::language_tsx())
            ),
            "py" | "pyi" => self.parse_file(file_path, repo_root, tree_sitter_python::language()),
            "rs" => self.parse_file(file_path, repo_root, tree_sitter_rust::language()),
            "go" => self.parse_file(file_path, repo_root, tree_sitter_go::language()),
            "java" => self.parse_file(file_path, repo_root, tree_sitter_java::language()),
            "c" | "h" => self.parse_file(file_path, repo_root, tree_sitter_c::language()),
            "cpp" | "cc" | "cxx" | "hpp" | "hxx" => self.parse_file(file_path, repo_root, tree_sitter_cpp::language()),
            "rb" => self.parse_file(file_path, repo_root, tree_sitter_ruby::language()),
            "cs" => self.parse_file(file_path, repo_root, tree_sitter_c_sharp::language()),
            _ => return None,
        }?;

        // Extract call sites from function bodies
        let full_source = std::fs::read_to_string(file_path).unwrap_or_default();
        // Calls from the AST, same as the repo-wide path.
        let mut call_sites = Self::language_for_ext(ext)
            .map(|lang| {
                Self::calls_for_file(
                    &full_source,
                    lang,
                    &file_entities
                        .first()
                        .map(|e| e.file.clone())
                        .unwrap_or_default(),
                    &file_entities,
                )
            })
            .unwrap_or_default();

        // Single-file parse: resolution can only see this file's entities,
        // so cross-file targets correctly come out External/Ambiguous rather
        // than falsely Resolved.
        Self::resolve_call_sites(&file_entities, &mut call_sites);
        let mut one: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        if let Some(first) = file_entities.first() {
            one.insert(
                first.file.clone(),
                full_source.lines().map(|l| l.to_string()).collect(),
            );
        }
        let entry_points = Self::detect_entry_points(&file_entities, &one);

        Some(ParseResult {
            repo: self.repo_name.clone(),
            files: 1,
            entities: file_entities,
            call_sites,
            entry_points,
        })
    }

    fn parse_file(&self, path: &Path, repo_root: &str, language: tree_sitter::Language) -> Option<Vec<ParsedEntity>> {
        self.parse_file_with_fallback(path, repo_root, language, None)
    }

    /// Parse a file, retrying with `fallback` if the primary grammar produces
    /// an ERROR node anywhere in the tree. Some `.js`/`.jsx` files use Flow type
    /// syntax (e.g. `class Foo extends Bar<Rect> {}`) that the plain JavaScript
    /// grammar can't parse -- tree-sitter's error recovery doesn't reliably
    /// resync afterward, so every entity past the error point in the file goes
    /// missing with no warning. The TSX grammar accepts that same syntax (it's
    /// valid TypeScript), so it's used as the fallback for JS-family files.
    fn parse_file_with_fallback(
        &self,
        path: &Path,
        repo_root: &str,
        language: tree_sitter::Language,
        fallback: Option<tree_sitter::Language>,
    ) -> Option<Vec<ParsedEntity>> {
        let source = std::fs::read_to_string(path).ok()?;
        let is_js_family = fallback.is_some();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let is_c_family = matches!(ext, "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hxx");
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).ok()?;
        let mut tree = parser.parse(&source, None)?;
        let had_error = tree.root_node().has_error();

        if had_error {
            if let Some(fallback_lang) = fallback {
                let mut fallback_parser = tree_sitter::Parser::new();
                if fallback_parser.set_language(&fallback_lang).is_ok() {
                    if let Some(fallback_tree) = fallback_parser.parse(&source, None) {
                        tree = fallback_tree;
                    }
                }
            }
        }

        let rel_path = path.strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        let mut entities = vec![];
        let mut cursor = tree.root_node().walk();
        self.walk_tree(&mut cursor, source.as_bytes(), &rel_path, &mut entities, 0);

        // Safety net for JS-family files (fallback.is_some() marks those call
        // sites): even the TSX fallback doesn't parse every exotic Flow
        // construct cleanly (e.g. a multi-line union-type cast), and when
        // tree-sitter's error recovery desyncs on one of those it can drop
        // top-level declarations well past the actual trigger -- functions
        // with no problematic syntax of their own still go missing, because
        // the corruption is inherited from something earlier in the file.
        // Rather than chase every individual Flow construct that can cause
        // this, recover whatever the AST walk missed directly from the
        // source text: any top-level `function`/`class` declaration not
        // already captured gets added here on a best-effort basis.
        if is_js_family {
            Self::recover_missed_top_level_entities(&source, &rel_path, &mut entities);
        } else if is_c_family {
            // C/C++ has no alternate grammar to fall back to (unlike JS's TSX
            // fallback), so a single ERROR node anywhere in a large translation
            // unit -- common in codebases leaning on heavy macros (GDCLASS,
            // BIND_ENUM_CONSTANT) or nested-scope destructors like
            // `Outer::Inner::~Inner()` -- silently drops every entity past that
            // point with no warning. Runs unconditionally (not gated on
            // had_error, matching the JS path): the AST walker can miss
            // methods even in an error-free parse (templated params, macro
            // bodies confusing node-kind matching), and now that graph
            // construction/PageRank are O(n) instead of O(n^2) downstream,
            // recovering extra entities here is no longer what makes a large
            // index slow -- two linear regex scans per file is cheap.
            Self::recover_missed_cpp_entities(&source, &rel_path, &mut entities);
        }

        Some(entities)
    }

    /// Text-level fallback pass: find top-level `function`/`class`
    /// declarations the AST walk didn't capture and add them with a
    /// best-effort body/end-line (via brace-depth tracking) so a search/
    /// skeleton/xray at least has the name, location, and params even when
    /// full structural extraction failed for that region.
    fn recover_missed_top_level_entities(source: &str, file: &str, entities: &mut Vec<ParsedEntity>) {
        let existing_ranges: Vec<(usize, usize)> = entities.iter()
            .map(|e| (e.line, e.end_line.max(e.line)))
            .collect();
        let already_named: std::collections::HashSet<&str> = entities.iter()
            .filter(|e| e.kind == "function" || e.kind == "class")
            .map(|e| e.name.as_str())
            .collect();

        let func_re = regex::Regex::new(
            r"(?m)^(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*\("
        ).unwrap();
        let class_re = regex::Regex::new(
            r"(?m)^(?:export\s+)?(?:default\s+)?class\s+([A-Za-z_$][A-Za-z0-9_$]*)"
        ).unwrap();

        let mut found: Vec<(String, usize, usize, bool)> = vec![]; // name, byte_offset, line, is_class

        for m in func_re.captures_iter(source) {
            let name = m.get(1).unwrap().as_str();
            if already_named.contains(name) { continue; }
            let start = m.get(0).unwrap().start();
            let line = source[..start].matches('\n').count() + 1;
            if existing_ranges.iter().any(|(s, e)| line > *s && line <= *e) { continue; }
            found.push((name.to_string(), start, line, false));
        }
        for m in class_re.captures_iter(source) {
            let name = m.get(1).unwrap().as_str();
            if already_named.contains(name) { continue; }
            let start = m.get(0).unwrap().start();
            let line = source[..start].matches('\n').count() + 1;
            if existing_ranges.iter().any(|(s, e)| line > *s && line <= *e) { continue; }
            found.push((name.to_string(), start, line, true));
        }

        for (name, start_byte, line, is_class) in found {
            let end_line = Self::find_block_end_line(source, start_byte, line);
            let params = if is_class {
                vec![]
            } else {
                Self::extract_params_from_source(source, start_byte)
            };
            let body: String = if is_class {
                String::new()
            } else {
                source.lines()
                    .skip(line.saturating_sub(1))
                    .take(end_line.saturating_sub(line) + 1)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .chars()
                    .take(2000)
                    .collect()
            };
            entities.push(ParsedEntity {
                kind: if is_class { "class".to_string() } else { "function".to_string() },
                name,
                file: file.to_string(),
                line,
                end_line,
                body,
                params,
                import_source: String::new(),
                import_names: vec![],
            });
        }
    }

    /// Text-level fallback pass for C/C++: recover qualified method
    /// definitions (`ClassName::method(...) {`, including nested scopes and
    /// constructors/destructors) and top-level class declarations that the
    /// AST walk missed. Deliberately narrow -- only qualified (`::`)
    /// definitions are matched, not free functions, since a bare-name regex
    /// would false-positive on `if`/`for`/`while` control flow. That covers
    /// the actual loss pattern (whole .cpp implementation files going dark
    /// after one early parse error) without chasing every C++ syntax gap.
    fn recover_missed_cpp_entities(source: &str, file: &str, entities: &mut Vec<ParsedEntity>) {
        let existing_ranges: Vec<(usize, usize)> = entities.iter()
            .map(|e| (e.line, e.end_line.max(e.line)))
            .collect();
        let already_named: std::collections::HashSet<&str> = entities.iter()
            .filter(|e| e.kind == "function" || e.kind == "class")
            .map(|e| e.name.as_str())
            .collect();

        // Zero-or-more leading qualifier/return-type tokens (e.g. `static`,
        // `virtual`, `_FORCE_INLINE_ float` -- macro qualifiers and the
        // return type are separate tokens, so this must repeat, not just
        // optionally match one), then one-or-more `Scope::` segments ending
        // in the method/ctor/dtor name, then a param list (may span lines),
        // then an opening brace (with optional const/override/initializer-
        // list between the params and the brace). Anchored to column 0:
        // top-level definitions in C++ start at the left margin by convention.
        let method_re = regex::Regex::new(
            r"(?m)^(?:[A-Za-z_]\w*(?:<[^>\n]*>)?[\s\*&]+)*((?:[A-Za-z_]\w*::)+~?[A-Za-z_]\w*)\s*\([^;{}]*\)\s*(?:const\s*)?(?:override\s*)?(?:[^;{]*)?\{"
        ).unwrap();
        let class_re = regex::Regex::new(
            r"(?m)^class\s+([A-Za-z_]\w*)\s*(?:final\s*)?(?::[^{;]*)?\{"
        ).unwrap();

        // One O(N) pass to collect newline offsets, then O(log N) per match
        // instead of rescanning from file-start for every candidate -- with
        // hundreds of matches in an 8000-line file, the naive rescan is the
        // difference between indexing this file in milliseconds and seconds.
        let newline_offsets: Vec<usize> = source.match_indices('\n').map(|(i, _)| i).collect();
        let line_at = |byte_offset: usize| newline_offsets.partition_point(|&p| p < byte_offset) + 1;

        let mut found: Vec<(String, usize, usize, bool)> = vec![]; // name, byte_offset, line, is_class

        for m in method_re.captures_iter(source) {
            let qualified = m.get(1).unwrap().as_str();
            let name = qualified.rsplit("::").next().unwrap_or(qualified);
            if already_named.contains(name) { continue; }
            let start = m.get(0).unwrap().start();
            let line = line_at(start);
            if existing_ranges.iter().any(|(s, e)| line > *s && line <= *e) { continue; }
            found.push((name.to_string(), start, line, false));
        }
        for m in class_re.captures_iter(source) {
            let name = m.get(1).unwrap().as_str();
            if already_named.contains(name) { continue; }
            let start = m.get(0).unwrap().start();
            let line = line_at(start);
            if existing_ranges.iter().any(|(s, e)| line > *s && line <= *e) { continue; }
            found.push((name.to_string(), start, line, true));
        }

        for (name, start_byte, line, is_class) in found {
            let end_line = Self::find_block_end_line(source, start_byte, line);
            let params = if is_class {
                vec![]
            } else {
                Self::extract_params_from_source(source, start_byte)
            };
            let body: String = if is_class {
                String::new()
            } else {
                source.lines()
                    .skip(line.saturating_sub(1))
                    .take(end_line.saturating_sub(line) + 1)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .chars()
                    .take(2000)
                    .collect()
            };
            entities.push(ParsedEntity {
                kind: if is_class { "class".to_string() } else { "function".to_string() },
                name,
                file: file.to_string(),
                line,
                end_line,
                body,
                params,
                import_source: String::new(),
                import_names: vec![],
            });
        }
    }

    /// Find the line of the closing `}` matching the first `{` at/after
    /// `start_byte`, tracking brace depth while skipping over string/
    /// template literals and comments so braces inside those don't throw
    /// off the count. Falls back to `start_line` if no balanced close is
    /// found (e.g. the declaration itself sits inside unrecoverable syntax).
    fn find_block_end_line(source: &str, start_byte: usize, start_line: usize) -> usize {
        let bytes = source.as_bytes();
        let mut i = start_byte;
        // Advance to the first top-level '{' (the block body's opening brace).
        while i < bytes.len() && bytes[i] != b'{' {
            i += 1;
        }
        if i >= bytes.len() {
            return start_line;
        }
        let mut depth: i32 = 0;
        let mut in_line_comment = false;
        let mut in_block_comment = false;
        let mut in_string: Option<u8> = None; // Some(quote_char) while inside a string/template
        let mut escaped = false;

        while i < bytes.len() {
            let c = bytes[i];
            if in_line_comment {
                if c == b'\n' { in_line_comment = false; }
            } else if in_block_comment {
                if c == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    in_block_comment = false;
                    i += 1;
                }
            } else if let Some(q) = in_string {
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == q {
                    in_string = None;
                }
            } else {
                match c {
                    b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => { in_line_comment = true; i += 1; }
                    b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => { in_block_comment = true; i += 1; }
                    b'"' | b'\'' | b'`' => in_string = Some(c),
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            let end_line = start_line + source[start_byte..=i].matches('\n').count();
                            return end_line;
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        start_line
    }

    /// Best-effort parameter list extraction: grab the text between the
    /// first balanced `(...)` at/after `start_byte` and split on top-level
    /// commas (ignoring commas nested inside `<>`/`{}`/`[]`/`()` from
    /// default values or generic type parameters).
    fn extract_params_from_source(source: &str, start_byte: usize) -> Vec<String> {
        let bytes = source.as_bytes();
        let mut i = start_byte;
        while i < bytes.len() && bytes[i] != b'(' {
            i += 1;
        }
        if i >= bytes.len() {
            return vec![];
        }
        let params_start = i + 1;
        let mut depth: i32 = 1;
        let mut j = params_start;
        while j < bytes.len() && depth > 0 {
            match bytes[j] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            if depth == 0 { break; }
            j += 1;
        }
        if j >= bytes.len() {
            return vec![];
        }
        let params_text = &source[params_start..j];

        let mut params = vec![];
        let mut nest = 0_i32;
        let mut current = String::new();
        for ch in params_text.chars() {
            match ch {
                '(' | '[' | '{' | '<' => { nest += 1; current.push(ch); }
                ')' | ']' | '}' | '>' => { nest -= 1; current.push(ch); }
                ',' if nest == 0 => {
                    let trimmed = current.trim();
                    if !trimmed.is_empty() { params.push(trimmed.to_string()); }
                    current.clear();
                }
                _ => current.push(ch),
            }
        }
        let trimmed = current.trim();
        if !trimmed.is_empty() { params.push(trimmed.to_string()); }
        params
    }

    /// The tree-sitter grammar for a file extension, if this build has one.
    ///
    /// Mirrors the `match ext` in `parse_repo` so the call pass can re-parse
    /// with the same grammar the entity pass used.
    fn language_for_ext(ext: &str) -> Option<tree_sitter::Language> {
        Some(match ext {
            "ts" | "tsx" => tree_sitter_typescript::language_tsx(),
            "js" | "jsx" | "mjs" | "cjs" => tree_sitter_typescript::language_tsx(),
            "py" | "pyi" => tree_sitter_python::language(),
            "rs" => tree_sitter_rust::language(),
            "go" => tree_sitter_go::language(),
            "java" => tree_sitter_java::language(),
            "c" | "h" => tree_sitter_c::language(),
            "cpp" | "cc" | "cxx" | "hpp" | "hxx" => tree_sitter_cpp::language(),
            "rb" => tree_sitter_ruby::language(),
            "cs" => tree_sitter_c_sharp::language(),
            _ => return None,
        })
    }

    /// Every call in a file, attributed to the function that contains it.
    ///
    /// Replaces the regex loop in `parse_repo`. Parses once, walks for call
    /// nodes, and assigns each to the innermost entity whose line range
    /// contains it — so the caller attribution comes from the same tree as
    /// the call, not from a line-slice of body text.
    fn calls_for_file(
        source: &str,
        language: tree_sitter::Language,
        file: &str,
        entities: &[ParsedEntity],
    ) -> Vec<CallSite> {
        let mut parser = tree_sitter::Parser::new();
        if parser.set_language(&language).is_err() {
            return Vec::new();
        }
        let Some(tree) = parser.parse(source, None) else {
            return Vec::new();
        };

        // Call sites with their source line, so each can be attributed.
        let mut found: Vec<(usize, Option<String>, String)> = Vec::new();
        Self::collect_calls_located(&mut tree.root_node().walk(), source.as_bytes(), &mut found, 0);

        // Innermost containing function wins: a closure inside a method
        // should attribute to the method, and the narrowest range is the
        // closest enclosing definition.
        let mut fns: Vec<&ParsedEntity> = entities
            .iter()
            .filter(|e| e.kind == "function" && e.file == file)
            .collect();
        fns.sort_by_key(|e| e.end_line.saturating_sub(e.line));

        let mut out = Vec::new();
        for (line, receiver, callee) in found {
            // A call to the enclosing function itself is recursion, not an
            // edge worth recording — the regex path skipped these too.
            let Some(owner) = fns
                .iter()
                .find(|e| e.line <= line && line <= e.end_line)
            else {
                continue;
            };
            if callee == owner.name {
                continue;
            }
            out.push(CallSite {
                caller_file: file.to_string(),
                caller_name: owner.name.clone(),
                callee_name: callee,
                callee_file: None,
                receiver,
                confidence: EdgeConfidence::Unresolved,
                line,
            });
        }
        out
    }

    /// `collect_calls` plus the 1-based source line of each call.
    fn collect_calls_located(
        cursor: &mut tree_sitter::TreeCursor,
        source: &[u8],
        out: &mut Vec<(usize, Option<String>, String)>,
        depth: usize,
    ) {
        if depth > 40 {
            return;
        }
        let node = cursor.node();
        if matches!(
            node.kind(),
            "call_expression"
                | "call"
                | "new_expression"
                | "method_invocation"
                | "invocation_expression"
                | "method_call"
                | "macro_invocation"
        ) {
            let line = node.start_position().row + 1;
            if let Some(func) = node
                .child_by_field_name("function")
                .or_else(|| node.child_by_field_name("method"))
                .or_else(|| node.child_by_field_name("constructor"))
                .or_else(|| node.child_by_field_name("macro"))
            {
                if let Some((r, c)) = Self::split_callee(func, source) {
                    out.push((line, r, c));
                }
            } else if let Some((r, c)) = node
                .child_by_field_name("name")
                .and_then(|n| Self::split_callee(n, source))
            {
                let r = node
                    .child_by_field_name("object")
                    .and_then(|o| Self::node_text(o, source))
                    .or(r);
                out.push((line, r, c));
            }
        }
        if cursor.goto_first_child() {
            loop {
                Self::collect_calls_located(cursor, source, out, depth + 1);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
            cursor.goto_parent();
        }
    }

    /// Collect call edges from the AST instead of a regex over body text.
    ///
    /// 2026-10-27. The parser already builds a full tree-sitter AST for 10
    /// languages, then threw it away and extracted calls with
    /// `(\w+)\s*\(` over the function body. Every edge defect fixed today
    /// traces to that one decision:
    ///
    ///   - the receiver in `s.as_str()` was discarded, so the edge pointed at
    ///     a bare `as_str` and matched every same-named definition in the
    ///     repo. That is the entire ambiguous bucket: 5,668 edges, led by
    ///     `as_str` (1,199), `len` (1,156), `is_empty` (896).
    ///   - `impl_item` was never visited, so a method and a free function
    ///     were indistinguishable and ownership could not be checked.
    ///   - a regex has no module scope, which is how 463 edges came to cross
    ///     a language boundary.
    ///
    /// The AST has all three: `call_expression` exposes its function child,
    /// `field_expression`/`member_expression`/`attribute` expose the
    /// receiver, and enclosing `impl_item`/`class_declaration` gives the
    /// owning type. This walks for calls and reports the receiver as the AST
    /// sees it, with no inference.
    ///
    /// Returns `(receiver, callee)` pairs in source order.
    fn collect_calls(
        cursor: &mut tree_sitter::TreeCursor,
        source: &[u8],
        out: &mut Vec<(Option<String>, String)>,
        depth: usize,
    ) {
        if depth > 40 {
            return;
        }
        let node = cursor.node();
        // Call-node kinds across the grammars this crate loads. Rust/C/C++/Go
        // use `call_expression`; JS/TS add `new_expression`; Python uses `call`;
        // Java/C# use `method_invocation` / `invocation_expression`; Ruby uses
        // `call` and `method_call`.
        let is_call = matches!(
            node.kind(),
            "call_expression"
                | "call"
                | "new_expression"
                | "method_invocation"
                | "invocation_expression"
                | "method_call"
                | "macro_invocation"
        );
        if is_call {
            if let Some(func) = node
                .child_by_field_name("function")
                .or_else(|| node.child_by_field_name("method"))
                .or_else(|| node.child_by_field_name("constructor"))
                .or_else(|| node.child_by_field_name("macro"))
            {
                if let Some((recv, callee)) = Self::split_callee(func, source) {
                    out.push((recv, callee));
                }
            } else if let Some((recv, callee)) = node
                .child_by_field_name("name")
                .and_then(|n| Self::split_callee(n, source))
            {
                // Java's method_invocation puts the bare name in `name` and the
                // receiver in `object`.
                let recv = node
                    .child_by_field_name("object")
                    .and_then(|o| Self::node_text(o, source))
                    .or(recv);
                out.push((recv, callee));
            }
        }

        if cursor.goto_first_child() {
            loop {
                Self::collect_calls(cursor, source, out, depth + 1);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
            cursor.goto_parent();
        }
    }

    /// Split a call's function expression into `(receiver, callee)`.
    ///
    /// `foo` -> `(None, "foo")`
    /// `s.as_str` -> `(Some("s"), "as_str")`
    /// `Vec::new` -> `(Some("Vec"), "new")`
    /// `a.b.c` -> `(Some("b"), "c")` — the immediate receiver, which is what
    /// decides whether the call can land on a local method.
    fn split_callee(
        func: tree_sitter::Node,
        source: &[u8],
    ) -> Option<(Option<String>, String)> {
        match func.kind() {
            // A plain name: `foo()`.
            "identifier" | "field_identifier" | "type_identifier" => {
                Self::node_text(func, source).map(|n| (None, n))
            }
            // `s.as_str()` (Rust field_expression, JS member_expression,
            // Python attribute), `Vec::new()` (Rust scoped_identifier).
            "field_expression" | "member_expression" | "attribute" | "scoped_identifier"
            | "selector_expression" | "qualified_identifier" | "scoped_type_identifier" => {
                let callee = func
                    .child_by_field_name("field")
                    .or_else(|| func.child_by_field_name("property")
                        .or_else(|| func.child_by_field_name("attribute"))
                        .or_else(|| func.child_by_field_name("name")))
                    .and_then(|n| Self::node_text(n, source))
                    // Fall back to the last named child: grammars disagree on
                    // field names more than on shape.
                    .or_else(|| {
                        let c = func.child(func.child_count().saturating_sub(1))?;
                        Self::node_text(c, source)
                    })?;
                let recv = func
                    .child_by_field_name("value")
                    .or_else(|| func.child_by_field_name("object"))
                    .or_else(|| func.child_by_field_name("operand"))
                    .or_else(|| func.child_by_field_name("path"))
                    .or_else(|| func.child(0))
                    .and_then(|n| Self::node_text(n, source))
                    // `a.b.c` yields `a.b` as the receiver text; keep only the
                    // immediate segment.
                    .map(|t| {
                        t.rsplit(|c| c == '.' || c == ':')
                            .next()
                            .unwrap_or(&t)
                            .to_string()
                    })
                    .filter(|t| !t.is_empty());
                Some((recv, callee))
            }
            _ => None,
        }
    }

    /// A node's source text, when it is a single clean token.
    fn node_text(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
        let t = node.utf8_text(source).ok()?.trim();
        if t.is_empty() || t.len() > 128 {
            return None;
        }
        Some(t.to_string())
    }

    fn walk_tree(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &[u8],
        file: &str,
        entities: &mut Vec<ParsedEntity>,
        depth: usize,
    ) {
        if depth > 20 { return; }

        let node = cursor.node();
        let kind = node.kind();

        match kind {
            // Functions across all languages
            "function_declaration" | "function_definition" | "method_definition" | "function_item"
            // Go
            | "func_literal"
            // Java/C#
            | "method_declaration" | "constructor_declaration"
            // Ruby
            | "method" | "singleton_method"
            // C/C++
            | "preproc_function_def" => {
                // Skip nodes whose own subtree contains a parse error. Without
                // this, tree-sitter's error recovery can produce a garbage
                // "function_definition" spanning a large malformed region
                // (observed: an entire namespace body reduced to one such
                // node after a nearby parse error), and the declarator
                // fallback below will happily extract *some* identifier from
                // it -- a wrong entity with a huge bogus line range is worse
                // than no entity. Real content in an error region is what
                // recover_missed_cpp_entities' text-level regex pass (immune
                // to AST corruption) is for.
                // tree-sitter-cpp 0.22 misparses a top-level `namespace X { ... }`
                // (at least when nothing else precedes it) as a function_definition
                // with `type: namespace` (literally the keyword, misread as a type
                // name) and `declarator: X` -- has_error() is false because the
                // grammar considers this a valid parse, it's just the wrong one.
                // Detect and reject that specific signature so we don't manufacture
                // a fake function named after the namespace; recursion into this
                // node's children (below, unconditional) still reaches whatever
                // real declarations are inside the namespace body.
                let is_misparsed_namespace = node.child_by_field_name("type")
                    .and_then(|t| t.utf8_text(source).ok())
                    == Some("namespace");

                let name = if node.has_error() || is_misparsed_namespace {
                    None
                } else {
                    node.child_by_field_name("name")
                        .and_then(|n| n.utf8_text(source).ok())
                        .map(|s| s.to_string())
                        .or_else(|| {
                            // C/C++'s function_definition node has no direct "name"
                            // field (confirmed against tree-sitter-cpp's own
                            // node-types.json) -- the identifier is nested inside a
                            // (possibly multiply-wrapped) declarator, e.g. for a
                            // one-line inline struct method like
                            // `real_t get_angle(Vector2 p_up) const { ... }`:
                            // function_definition -> declarator: function_declarator
                            //   -> declarator: field_identifier "get_angle".
                            // Without this fallback, child_by_field_name("name")
                            // always returns None for every C/C++ function --
                            // free or member, inline or out-of-line -- and this
                            // walker silently contributes zero C/C++ entities.
                            node.child_by_field_name("declarator")
                                .and_then(|d| Self::extract_cpp_declarator_name(d, source))
                        })
                };
                if let Some(name) = name {
                    let body_text = node.utf8_text(source).unwrap_or("");
                    let body: String = body_text.chars().take(2000).collect();
                    let params = Self::extract_params(&node, source);
                    entities.push(ParsedEntity {
                        kind: "function".to_string(), name, file: file.to_string(),
                        line: node.start_position().row + 1, end_line: node.end_position().row + 1,
                        body, params, import_source: String::new(), import_names: vec![],
                    });
                }
            }
            "arrow_function" | "function_expression" => {
                // Check for variable assignment: const foo = () => {}
                if let Some(parent) = node.parent() {
                    // Covers `const foo = () => {}` (variable_declarator), `{foo: () => {}}`
                    // (pair), and a Flow/TS-typed class field bound to an arrow function --
                    // e.g. `onBridgeOperations: (ops: Array<number>) => void = ops => {...}`
                    // (public_field_definition) -- a very common React/Flow pattern for
                    // pre-bound class methods that was previously dropped entirely.
                    if parent.kind() == "variable_declarator" || parent.kind() == "pair" || parent.kind() == "public_field_definition" || parent.kind() == "field_definition" {
                        if let Some(name_node) = parent.child_by_field_name("name").or_else(|| parent.child_by_field_name("key")) {
                            let name = name_node.utf8_text(source).unwrap_or("").to_string();
                            if !name.is_empty() {
                                let body_text = node.utf8_text(source).unwrap_or("");
                                let body: String = body_text.chars().take(2000).collect();
                                let params = Self::extract_params(&node, source);
                                entities.push(ParsedEntity {
                                    kind: "function".to_string(), name, file: file.to_string(),
                                    line: node.start_position().row + 1, end_line: node.end_position().row + 1,
                                    body, params, import_source: String::new(), import_names: vec![],
                                });
                            }
                        }
                    }
                }
            }
            // Classes/structs across all languages
            "class_declaration" | "class_definition" | "struct_item" | "enum_item"
            // Go
            | "type_declaration"
            // Java/C#
            | "enum_declaration" | "record_declaration"
            // Ruby
            | "class" | "module" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = name_node.utf8_text(source).unwrap_or("").to_string();
                    entities.push(ParsedEntity {
                        kind: "class".to_string(), name, file: file.to_string(),
                        line: node.start_position().row + 1, end_line: node.end_position().row + 1,
                        body: String::new(), params: vec![], import_source: String::new(), import_names: vec![],
                    });
                }
            }
            // Interfaces/traits/types across all languages
            "interface_declaration" | "type_alias_declaration" | "trait_item" | "type_item"
            // Java/C#
            | "annotation_type_declaration"
            // Go
            | "type_spec" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = name_node.utf8_text(source).unwrap_or("").to_string();
                    entities.push(ParsedEntity {
                        kind: "interface".to_string(), name, file: file.to_string(),
                        line: node.start_position().row + 1, end_line: node.end_position().row + 1,
                        body: String::new(), params: vec![], import_source: String::new(), import_names: vec![],
                    });
                }
            }
            // Imports across all languages
            "import_statement" | "use_declaration"
            // Go / Java / C#
            | "import_declaration" | "import_spec"
            // C/C++
            | "preproc_include" => {
                let text = node.utf8_text(source).unwrap_or("");
                let (source_mod, names) = Self::parse_import(text);
                if !source_mod.is_empty() {
                    entities.push(ParsedEntity {
                        kind: "import".to_string(), name: String::new(), file: file.to_string(),
                        line: node.start_position().row + 1, end_line: node.end_position().row + 1,
                        body: String::new(), params: vec![],
                        import_source: source_mod, import_names: names,
                    });
                }
            }
            _ => {}
        }

        // Recurse into children
        if cursor.goto_first_child() {
            loop {
                self.walk_tree(cursor, source, file, entities, depth + 1);
                if !cursor.goto_next_sibling() { break; }
            }
            cursor.goto_parent();
        }
    }

    /// Recursively unwrap a C/C++ declarator to find the actual name-bearing
    /// leaf. tree-sitter-cpp nests declarators for pointers, references, and
    /// function parameter lists rather than exposing a flat "name" field --
    /// e.g. `Control *Node::get_parent_control() const` is
    /// pointer_declarator -> function_declarator -> declarator:
    /// qualified_identifier(scope: Node, name: field_identifier
    /// "get_parent_control"). Depth-capped defensively; real declarator
    /// nesting in this codebase is at most a handful of levels.
    fn extract_cpp_declarator_name(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
        Self::extract_cpp_declarator_name_inner(node, source, 0)
    }

    fn extract_cpp_declarator_name_inner(node: tree_sitter::Node, source: &[u8], depth: usize) -> Option<String> {
        if depth > 12 { return None; }
        match node.kind() {
            "field_identifier" | "identifier" | "destructor_name" | "operator_name" | "type_identifier" => {
                node.utf8_text(source).ok().map(|s| s.to_string())
            }
            "operator_cast" => Some("operator".to_string()),
            "qualified_identifier" => {
                // Only the final segment -- `Outer::Inner::method` is keyed
                // by "method", matching how every other lookup in this
                // codebase (xray, search, callers) keys C++ entities by
                // leaf name and disambiguates by file separately.
                node.child_by_field_name("name")
                    .and_then(|n| Self::extract_cpp_declarator_name_inner(n, source, depth + 1))
            }
            // Wrapper kinds that carry the nested declarator in a named field.
            "function_declarator" | "pointer_declarator" | "abstract_function_declarator"
            | "abstract_pointer_declarator" => {
                node.child_by_field_name("declarator")
                    .and_then(|n| Self::extract_cpp_declarator_name_inner(n, source, depth + 1))
            }
            // Wrapper kinds with no named field -- the nested declarator is
            // an unnamed positional child instead.
            "reference_declarator" | "abstract_reference_declarator" | "parenthesized_declarator" => {
                node.named_child(0)
                    .and_then(|n| Self::extract_cpp_declarator_name_inner(n, source, depth + 1))
            }
            _ => None,
        }
    }

    fn extract_params(node: &tree_sitter::Node, source: &[u8]) -> Vec<String> {
        let mut params = vec![];
        if let Some(params_node) = node.child_by_field_name("parameters") {
            let text = params_node.utf8_text(source).unwrap_or("()");
            let inner = text.trim_start_matches('(').trim_end_matches(')');
            if !inner.is_empty() {
                params = inner.split(',').map(|p| p.trim().to_string()).collect();
            }
        }
        params
    }

    fn parse_import(text: &str) -> (String, Vec<String>) {
        // import { foo, bar } from './module'
        let from_re = regex::Regex::new(r#"from\s+['"]([^'"]+)['"]"#).unwrap();
        let names_re = regex::Regex::new(r#"\{([^}]+)\}"#).unwrap();

        let source = from_re.captures(text)
            .map(|c| c[1].to_string())
            .unwrap_or_default();

        let names = names_re.captures(text)
            .map(|c| c[1].split(',').map(|n| {
                let n = n.trim();
                // Handle "foo as bar" → "foo"
                n.split(" as ").next().unwrap_or(n).trim().to_string()
            }).filter(|n| !n.is_empty()).collect())
            .unwrap_or_default();

        (source, names)
    }

    fn build_workspace_map(repo_path: &str) -> HashMap<String, String> {
        let mut map = HashMap::new();
        // Walk looking for package.json files to build workspace map
        for entry in WalkDir::new(repo_path).max_depth(4).into_iter().filter_map(|e| e.ok()) {
            if entry.file_name() == "package.json" && !entry.path().to_string_lossy().contains("node_modules") {
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    if let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&content) {
                        if let Some(name) = pkg.get("name").and_then(|n| n.as_str()) {
                            let dir = entry.path().parent()
                                .unwrap_or(Path::new("."))
                                .strip_prefix(repo_path)
                                .unwrap_or(Path::new("."))
                                .to_string_lossy()
                                .to_string();
                            map.insert(name.to_string(), dir);
                        }
                    }
                }
            }
        }
        map
    }
}


#[cfg(test)]
mod index_time_edge_resolution {
    use super::*;

    fn entity(name: &str, file: &str, kind: &str) -> ParsedEntity {
        ParsedEntity {
            kind: kind.to_string(),
            name: name.to_string(),
            file: file.to_string(),
            line: 1,
            end_line: 2,
            body: String::new(),
            params: vec![],
            import_source: String::new(),
            import_names: vec![],
        }
    }

    fn call(caller_file: &str, caller: &str, callee: &str) -> CallSite {
        CallSite {
            caller_file: caller_file.to_string(),
            caller_name: caller.to_string(),
            callee_name: callee.to_string(),
            callee_file: None,
            receiver: None,
            confidence: EdgeConfidence::Unresolved,
            line: 0,
        }
    }

    /// THE COMPATIBILITY CONTRACT. An index written before these fields
    /// existed must still deserialize, and every edge in it must read as
    /// `Unresolved` — never `Resolved`. That build did not measure this, and
    /// absence must not become a confident answer (rule 1).
    #[test]
    fn an_index_from_an_older_build_deserializes_as_unresolved() {
        let old = r#"{
            "repo": "legacy",
            "files": 1,
            "entities": [],
            "call_sites": [
                {"caller_file":"a.rs","caller_name":"f","callee_name":"g"}
            ]
        }"#;
        let pr: ParseResult =
            serde_json::from_str(old).expect("an old index must still load");
        assert_eq!(pr.call_sites.len(), 1);
        assert_eq!(
            pr.call_sites[0].confidence,
            EdgeConfidence::Unresolved,
            "an edge with no stored confidence is UNMEASURED, not resolved"
        );
        assert_eq!(
            pr.call_sites[0].callee_file, None,
            "no stored target means no target, not a guessed one"
        );
    }

    #[test]
    fn the_default_confidence_is_unresolved_not_resolved() {
        // Guards the #[default] attribute directly: if someone reorders the
        // variants, serde's default would silently become whichever is
        // first, and every legacy edge would claim to be resolved.
        assert_eq!(EdgeConfidence::default(), EdgeConfidence::Unresolved);
    }

    #[test]
    fn a_single_same_language_definition_resolves_with_its_file() {
        let ents = vec![
            entity("caller", "a.rs", "function"),
            entity("target", "b.rs", "function"),
        ];
        let mut cs = vec![call("a.rs", "caller", "target")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(cs[0].confidence, EdgeConfidence::Resolved);
        assert_eq!(
            cs[0].callee_file.as_deref(),
            Some("b.rs"),
            "the whole point of the schema change is storing WHERE"
        );
    }

    #[test]
    fn no_definition_in_the_repo_is_external_and_keeps_no_target() {
        let ents = vec![entity("caller", "a.rs", "function")];
        let mut cs = vec![call("a.rs", "caller", "unwrap")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(cs[0].confidence, EdgeConfidence::External);
        assert_eq!(cs[0].callee_file, None);
    }

    #[test]
    fn a_definition_in_the_callers_own_file_wins_and_is_recorded() {
        let ents = vec![
            entity("main", "a.py", "function"),
            entity("load_state", "a.py", "function"),
            entity("load_state", "other.py", "function"),
        ];
        let mut cs = vec![call("a.py", "main", "load_state")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(cs[0].confidence, EdgeConfidence::SameFile);
        assert_eq!(cs[0].callee_file.as_deref(), Some("a.py"));
    }

    /// Several candidates and no local one: record the ambiguity and store
    /// NO target. A `callee_file` here would be a fabricated edge with a
    /// file path attached, which is worse than a bare name.
    #[test]
    fn several_candidates_stay_ambiguous_with_no_stored_target() {
        // `tally` rather than `len`: row 4's guard now classifies a BARE call
        // to a runtime-owned name as External before any candidate lookup, so
        // `len` no longer reaches the ambiguity arm at all. The property under
        // test here is "several candidates and no local one stays ambiguous",
        // which needs a name the runtime does NOT own.
        let ents = vec![
            entity("caller", "a.rs", "function"),
            entity("tally", "b.rs", "function"),
            entity("tally", "c.rs", "function"),
        ];
        let mut cs = vec![call("a.rs", "caller", "tally")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(cs[0].confidence, EdgeConfidence::Ambiguous);
        assert_eq!(
            cs[0].callee_file, None,
            "an ambiguous edge must not carry a target; a path makes the \
             guess look like a measurement"
        );
    }

    /// The cross-language case: only foreign candidates means none of them
    /// is what was called, so External — and critically NOT resolved to the
    /// foreign file.
    #[test]
    fn only_foreign_candidates_is_external_never_resolved_across_languages() {
        let ents = vec![
            entity("main", "supervisor.py", "function"),
            entity("success", "src/update_exec.rs", "function"),
        ];
        let mut cs = vec![call("supervisor.py", "main", "success")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(cs[0].confidence, EdgeConfidence::External);
        assert_eq!(
            cs[0].callee_file, None,
            "a Python caller must never be resolved to a Rust definition"
        );
    }

    #[test]
    fn a_same_language_candidate_beats_foreign_ones() {
        let ents = vec![
            entity("caller", "a.py", "function"),
            entity("stat", "b.py", "function"),
            entity("stat", "c.ts", "function"),
            entity("stat", "d.ts", "function"),
        ];
        let mut cs = vec![call("a.py", "caller", "stat")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(cs[0].confidence, EdgeConfidence::Resolved);
        assert_eq!(cs[0].callee_file.as_deref(), Some("b.py"));
    }

    #[test]
    fn imports_are_not_definition_sites() {
        let ents = vec![
            entity("caller", "a.rs", "function"),
            entity("load", "b.rs", "function"),
            entity("load", "c.rs", "import"),
        ];
        let mut cs = vec![call("a.rs", "caller", "load")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(cs[0].confidence, EdgeConfidence::Resolved);
        assert_eq!(cs[0].callee_file.as_deref(), Some("b.rs"));
    }

    /// An unrecognised extension must not suppress or misroute an edge.
    #[test]
    fn an_unknown_extension_does_not_claim_a_language_boundary() {
        assert_eq!(CodeParser::language_family("a.zig"), None);
        assert!(CodeParser::same_language_family("a.zig", "b.rs"));
        assert!(CodeParser::same_language_family("Makefile", "b.rs"));
        let ents = vec![
            entity("caller", "a.zig", "function"),
            entity("target", "b.rs", "function"),
        ];
        let mut cs = vec![call("a.zig", "caller", "target")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(
            cs[0].confidence,
            EdgeConfidence::Resolved,
            "an unknown caller language must not drop the only candidate"
        );
    }

    /// Invariants that must hold for every edge in a real on-disk index.
    /// These are the checks I ran by hand after the 2026-10-27 reindex;
    /// keeping them as a test means the next reindex cannot quietly break
    /// them.
    #[test]
    fn the_real_index_satisfies_the_resolution_invariants() {
        let path = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".savants/code-index/savants.json");
        if !path.exists() {
            // Not a silent skip: every fixture case above already asserted
            // the contract (rule 2).
            eprintln!("note: {} absent, live arm not exercised", path.display());
            return;
        }
        let data = std::fs::read_to_string(&path).expect("read the index");
        let pr: ParseResult = match serde_json::from_str(&data) {
            Ok(p) => p,
            Err(e) => panic!("the on-disk index must deserialize: {e}"),
        };
        assert!(!pr.call_sites.is_empty(), "the index has edges");

        // 1. A target is stored exactly when the verdict is confident.
        //    An ambiguous edge carrying a path would make a guess look like
        //    a measurement.
        for cs in &pr.call_sites {
            let confident = matches!(
                cs.confidence,
                EdgeConfidence::Resolved | EdgeConfidence::SameFile
            );
            assert_eq!(
                confident,
                cs.callee_file.is_some(),
                "{} -> {} has confidence {:?} but callee_file {:?}",
                cs.caller_name,
                cs.callee_name,
                cs.confidence,
                cs.callee_file
            );
        }

        // 2. No resolved edge may cross a language boundary. 463 did before
        //    this work.
        for cs in &pr.call_sites {
            if let Some(target) = cs.callee_file.as_deref() {
                assert!(
                    CodeParser::same_language_family(&cs.caller_file, target),
                    "resolved {} in {} to {} across languages",
                    cs.callee_name,
                    cs.caller_file,
                    target
                );
            }
        }

        // 3. Ambiguity must still be present. Finding none would mean the
        //    classifier started guessing, which is the defect, not progress.
        let ambiguous = pr
            .call_sites
            .iter()
            .filter(|c| c.confidence == EdgeConfidence::Ambiguous)
            .count();
        assert!(
            ambiguous > 0,
            "this repo has unresolvable common-method edges (len, as_str); \
             zero means they were silently resolved"
        );
    }

    /// A resolution pass that nothing calls is dead code. This asserts the
    /// parser's own output is resolved — the production path, not the helper
    /// in isolation (rule 4).
    #[test]
    fn parse_repo_leaves_no_edge_unresolved() {
        let dir = std::env::temp_dir().join("savants-resolve-selftest");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("created the fixture dir");
        std::fs::write(
            dir.join("lib.rs"),
            "fn helper() -> usize { 1 }
fn caller() -> usize { helper() + 1 }
",
        )
        .expect("wrote the fixture");

        let mut p = CodeParser::new("selftest");
        let pr = p.parse_repo(dir.to_str().expect("utf8 path"));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            !pr.call_sites.is_empty(),
            "the fixture contains a call; finding none means the parser \
             changed and this test no longer measures resolution"
        );
        let unresolved = pr
            .call_sites
            .iter()
            .filter(|c| c.confidence == EdgeConfidence::Unresolved)
            .count();
        assert_eq!(
            unresolved, 0,
            "parse_repo must run resolve_call_sites; {unresolved} edge(s) \
             came back Unresolved, which means the pass was not invoked"
        );
        let resolved = pr
            .call_sites
            .iter()
            .find(|c| c.callee_name == "helper")
            .expect("the helper() call was indexed");
        // Resolved, not SameFile: there is exactly ONE definition of
        // `helper`, so the single-candidate arm wins. SameFile only applies
        // when several candidates exist and one of them is local — my first
        // version of this assertion confused "the definition happens to be
        // in this file" with "a local definition shadowed others", and the
        // classifier was right.
        assert_eq!(resolved.confidence, EdgeConfidence::Resolved);
        assert_eq!(
            resolved.callee_file.as_deref(),
            Some("lib.rs"),
            "the resolved target must be stored, not just the verdict"
        );
    }
}


#[cfg(test)]
mod ast_call_extraction {
    use super::*;

    /// Run the real AST collector over a snippet and return `(recv, callee)`.
    fn calls(src: &str, lang: tree_sitter::Language) -> Vec<(Option<String>, String)> {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&lang).expect("grammar loaded");
        let tree = parser.parse(src, None).expect("parsed");
        let mut out = vec![];
        let mut cursor = tree.root_node().walk();
        CodeParser::collect_calls(&mut cursor, src.as_bytes(), &mut out, 0);
        out
    }

    fn find<'a>(
        v: &'a [(Option<String>, String)],
        callee: &str,
    ) -> Option<&'a (Option<String>, String)> {
        v.iter().find(|(_, c)| c == callee)
    }

    /// THE CASE THIS EXISTS FOR. The regex extractor matched
    /// `(\w+)\s*\(` and discarded the receiver, so `s.as_str()` became an
    /// edge to a bare `as_str` that matched every same-named definition in
    /// the repo — 1,199 such edges, all ambiguous, none resolvable.
    #[test]
    fn a_method_call_keeps_its_receiver() {
        let v = calls(
            "fn f(s: String) { let _ = s.as_str(); }",
            tree_sitter_rust::language(),
        );
        let (recv, callee) = find(&v, "as_str").expect("as_str call found");
        assert_eq!(callee, "as_str");
        assert_eq!(
            recv.as_deref(),
            Some("s"),
            "the receiver is what distinguishes a String method from a local \
             fn of the same name; discarding it produced the entire ambiguous \
             bucket"
        );
    }

    #[test]
    fn an_associated_call_keeps_its_type() {
        let v = calls("fn f() { let _ = Vec::new(); }", tree_sitter_rust::language());
        let (recv, _) = find(&v, "new").expect("new call found");
        assert_eq!(
            recv.as_deref(),
            Some("Vec"),
            "`Vec::new()` must not look like a call to a local `new`"
        );
    }

    #[test]
    fn a_bare_call_has_no_receiver() {
        let v = calls("fn f() { helper(); }", tree_sitter_rust::language());
        let (recv, callee) = find(&v, "helper").expect("helper call found");
        assert_eq!(callee, "helper");
        assert_eq!(
            *recv, None,
            "a free-function call must report no receiver, or every call \
             would look like a method"
        );
    }

    #[test]
    fn self_is_reported_as_the_receiver() {
        let v = calls(
            "impl T { fn f(&self) { self.helper(); } }",
            tree_sitter_rust::language(),
        );
        let (recv, _) = find(&v, "helper").expect("helper call found");
        assert_eq!(recv.as_deref(), Some("self"));
    }

    /// `a.b.c()` must report `b`, the IMMEDIATE receiver — that is what
    /// decides whether the call can land on a local method. Reporting `a.b`
    /// would match no type name at all.
    #[test]
    fn a_chained_receiver_reports_only_the_immediate_segment() {
        let v = calls(
            "fn f(cfg: C) { cfg.inner.load(); }",
            tree_sitter_rust::language(),
        );
        let (recv, _) = find(&v, "load").expect("load call found");
        assert_eq!(recv.as_deref(), Some("inner"));
    }

    #[test]
    fn python_attribute_calls_keep_the_receiver() {
        let v = calls(
            "def f(handlers):\n    handlers.legacy_sanitize(x)\n    bare()\n",
            tree_sitter_python::language(),
        );
        let (recv, _) = find(&v, "legacy_sanitize").expect("attribute call found");
        assert_eq!(recv.as_deref(), Some("handlers"));
        let (recv, _) = find(&v, "bare").expect("bare call found");
        assert_eq!(*recv, None);
    }

    #[test]
    fn typescript_member_calls_keep_the_receiver() {
        let v = calls(
            "function f(c: Client) { c.send(1); plain(2); }",
            tree_sitter_typescript::language_tsx(),
        );
        let (recv, _) = find(&v, "send").expect("member call found");
        assert_eq!(recv.as_deref(), Some("c"));
        let (recv, _) = find(&v, "plain").expect("bare call found");
        assert_eq!(*recv, None);
    }

    /// The regex matched any `word(` — including `if (`, `match (`, and a
    /// function's own declaration. The AST only yields real call nodes, so
    /// the keyword skip-list the regex path needs becomes unnecessary.
    #[test]
    fn control_flow_keywords_are_not_calls() {
        let v = calls(
            "fn f(x: u8) { if (x > 1) { while (x > 0) { g(); } } }",
            tree_sitter_rust::language(),
        );
        let names: Vec<&str> = v.iter().map(|(_, c)| c.as_str()).collect();
        for kw in ["if", "while", "for", "match", "f"] {
            assert!(
                !names.contains(&kw),
                "{kw} is not a call; the AST must not report it. Got: {names:?}"
            );
        }
        assert!(names.contains(&"g"), "the real call must survive: {names:?}");
    }

    /// A call inside a nested closure or block must still be found: the
    /// collector recurses, and a depth cap that is too low would silently
    /// drop edges.
    #[test]
    fn calls_nested_in_closures_are_found() {
        let v = calls(
            "fn f() { let c = || { inner_fn(); }; c(); }",
            tree_sitter_rust::language(),
        );
        let names: Vec<&str> = v.iter().map(|(_, c)| c.as_str()).collect();
        assert!(
            names.contains(&"inner_fn"),
            "a call inside a closure is still a call: {names:?}"
        );
    }
}


#[cfg(test)]
mod row_4_bare_builtins {
    use super::*;

    fn ent(name: &str, file: &str, kind: &str) -> ParsedEntity {
        ParsedEntity {
            kind: kind.into(), name: name.into(), file: file.into(),
            line: 1, end_line: 2, body: String::new(), params: vec![],
            import_source: String::new(), import_names: vec![],
        }
    }
    fn call(caller_file: &str, caller: &str, recv: Option<&str>, callee: &str) -> CallSite {
        CallSite {
            caller_file: caller_file.into(), caller_name: caller.into(),
            callee_name: callee.into(), callee_file: None,
            receiver: recv.map(|r| r.to_string()),
            confidence: EdgeConfidence::Unresolved,
            line: 1,
        }
    }

    /// THE MEASURED DEFECT. 830 pandas edges pointed `str` at
    /// `pandas/core/dtypes/dtypes.py:785`, which really does define
    /// `def str(self)`. The call site was `search_text = str(dependency)` —
    /// the builtin. Reproduced in a fixture before the fix: the edge resolved
    /// to `core/dtypes.py` with confidence `resolved`.
    #[test]
    fn a_bare_builtin_call_does_not_resolve_to_a_same_named_method() {
        let ents = vec![
            ent("check", "validate.py", "function"),
            // A real method genuinely named `str`, as pandas has.
            ent("str", "core/dtypes.py", "function"),
        ];
        let mut cs = vec![call("validate.py", "check", None, "str")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(
            cs[0].callee_file, None,
            "`str(dependency)` is the builtin; a repo method named `str` is \
             not its target even though it exists"
        );
        assert_eq!(cs[0].confidence, EdgeConfidence::External);
    }

    /// The boundary that makes the guard safe: WITH a receiver it is a real
    /// method call and must still resolve. A guard that refused `obj.str()`
    /// would trade one wrong answer for another.
    #[test]
    fn a_method_call_on_the_same_name_still_resolves() {
        let ents = vec![
            ent("check", "validate.py", "function"),
            ent("str", "validate.py", "function"),
        ];
        // `self.str()` — a genuine method call on a local definition.
        let mut cs = vec![call("validate.py", "check", Some("self"), "str")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(
            cs[0].callee_file.as_deref(),
            Some("validate.py"),
            "`self.str()` IS the method; the guard applies only to bare calls"
        );
    }

    /// Rule from row 10b, carried forward: "the runtime owns this name",
    /// never "this name is common". A repo CAN define `get`, `append`, `keys`
    /// or `push` — measured at 3.4% of pandas call sites against 13.8% for
    /// true builtins — so refusing those would discard real resolutions.
    #[test]
    fn common_method_names_are_not_treated_as_builtins() {
        for name in ["get", "append", "keys", "push", "values", "items",
                     "update", "pop", "insert", "remove", "copy", "split",
                     "join", "strip", "replace", "count", "index"] {
            assert!(
                !CodeParser::runtime_owns_bare_name(name),
                "`{name}` is a common METHOD name, not a runtime-owned \
                 builtin; refusing it would discard real resolutions"
            );
        }
    }

    /// And the true builtins must be covered, or the defect returns for them.
    #[test]
    fn the_measured_offenders_are_covered() {
        // `list` 2,801 edges, `str` 830, `open` 267 on pandas.
        for name in ["str", "list", "open", "int", "float", "dict", "set",
                     "type", "len", "print", "range", "bool", "tuple"] {
            assert!(
                CodeParser::runtime_owns_bare_name(name),
                "`{name}` is a Python builtin and was measured creating \
                 wrong edges"
            );
        }
    }

    /// The two guards claim to be the same rule, so they must stay in step.
    ///
    /// Finding 3 of the 2026-10-29 adversarial test: `code_parser.rs`'s doc
    /// says "DELIBERATELY the same narrow rule as
    /// `commands::scip::is_runtime_owned`", and they had already diverged by
    /// one entry (`requireNonNull`, a Java name, present there and not here)
    /// with nothing pinning them. A doc comment is not a constraint.
    ///
    /// This asserts the PARSER list is a superset of the SCIP one for every
    /// name the parser is responsible for. Not exact equality: the SCIP
    /// import sees Java symbols this parser has no grammar for, so it may
    /// legitimately carry names the parser never encounters. The direction
    /// that matters is that the parser does not MISS one the import catches —
    /// that gap is a wrong edge created before the import can refuse it,
    /// which is exactly what row 4 fixed for `str`.
    #[test]
    fn the_parser_guard_does_not_miss_a_name_the_scip_guard_catches() {
        let scip = std::fs::read_to_string("src/commands/scip.rs")
            .expect("located src/commands/scip.rs");
        let i = scip
            .find("fn is_runtime_owned")
            .expect("the scip guard exists");
        let body = &scip[i..scip[i..]
            .find("PY.contains(&name)")
            .map(|j| i + j)
            .expect("the scip guard ends")];

        let mut missing = Vec::new();
        for cap in body.split('"').skip(1).step_by(2) {
            if !cap.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || cap.is_empty() {
                continue;
            }
            // Java/JVM names the parser has no grammar for are exempt: the
            // import can see them, this parser cannot.
            const JVM_ONLY: &[&str] = &["requireNonNull"];
            if JVM_ONLY.contains(&cap) {
                continue;
            }
            if !CodeParser::runtime_owns_bare_name(cap) {
                missing.push(cap.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "these names are runtime-owned per commands::scip::is_runtime_owned \
             but not per the parser guard, so the parser will create a wrong \
             edge the import can only refuse afterwards: {missing:?}"
        );
    }

    /// The names an adversarial test caught the list missing. Each resolved a
    /// bare builtin call to a same-named repo method — the row-4 defect,
    /// surviving for a name the list did not happen to contain.
    #[test]
    fn the_builtins_found_missing_by_review_are_covered() {
        for name in ["breakpoint", "aiter", "anext", "exit", "quit"] {
            assert!(
                CodeParser::runtime_owns_bare_name(name),
                "`{name}` is a Python builtin; a bare call to it must not \
                 resolve to a repo method"
            );
        }
        for name in [
            "fetch", "alert", "atob", "btoa", "structuredClone",
            "queueMicrotask", "requestAnimationFrame", "require",
        ] {
            assert!(
                CodeParser::runtime_owns_bare_name(name),
                "`{name}` is a JS runtime global; a repo cannot own the bare name"
            );
        }
    }

    /// Keyword-like entries belong in the parser, not a resolution stoplist —
    /// they are parser artifacts rather than callees, and listing them here
    /// would hide a parser bug instead of fixing it.
    #[test]
    fn parser_artifacts_are_not_in_the_stoplist() {
        for kw in ["except", "raise", "yield", "if", "while", "return", "match"] {
            assert!(
                !CodeParser::runtime_owns_bare_name(kw),
                "`{kw}` is a keyword the parser should never emit as a \
                 callee; suppressing it here would mask that"
            );
        }
    }

    /// A bare call to a name the repo defines and the runtime does NOT own
    /// must still resolve — the guard must not become a general refusal.
    #[test]
    fn an_ordinary_bare_call_still_resolves() {
        let ents = vec![
            ent("caller", "a.py", "function"),
            ent("my_helper", "b.py", "function"),
        ];
        let mut cs = vec![call("a.py", "caller", None, "my_helper")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(cs[0].callee_file.as_deref(), Some("b.py"));
        assert_eq!(cs[0].confidence, EdgeConfidence::Resolved);
    }
}

#[cfg(test)]
mod the_one_candidate_trap {
    use super::*;

    fn ent(name: &str, file: &str, kind: &str) -> ParsedEntity {
        ParsedEntity {
            kind: kind.into(), name: name.into(), file: file.into(),
            line: 1, end_line: 2, body: String::new(), params: vec![],
            import_source: String::new(), import_names: vec![],
        }
    }
    fn call(caller_file: &str, caller: &str, recv: Option<&str>, callee: &str) -> CallSite {
        CallSite {
            caller_file: caller_file.into(), caller_name: caller.into(),
            callee_name: callee.into(), callee_file: None,
            receiver: recv.map(|r| r.to_string()),
            confidence: EdgeConfidence::Unresolved,
            line: 0,
        }
    }

    /// THE TRAP I ALMOST SHIPPED, 2026-10-28.
    ///
    /// 24% of unresolved edges are a method on a variable whose type we
    /// cannot infer, and 3,017 of those have exactly ONE candidate definition
    /// in the repo — which looks resolvable with no type inference at all.
    /// Measured before acting on it:
    ///
    ///     push   1,449 edges -> only def in webhook-routing-pure.test.ts
    ///
    /// Those are `Vec::push`. Resolving by "there is only one candidate"
    /// would have pointed 1,449 Rust edges at a TypeScript test file — the
    /// original regex defect with extra steps.
    ///
    /// This test pins the rule: a lowercase receiver means UNKNOWN TYPE, and
    /// a single candidate does not make it known. If it ever goes green with
    /// `callee_file` set, someone has re-introduced the shortcut.
    #[test]
    fn a_single_candidate_does_not_resolve_a_variable_receiver() {
        let ents = vec![
            ent("caller", "app.rs", "function"),
            // Exactly one definition named `push` anywhere in the repo, and
            // it is in another language entirely.
            ent("push", "web/routing.test.ts", "function"),
        ];
        let mut cs = vec![call("app.rs", "caller", Some("v"), "push")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(
            cs[0].callee_file, None,
            "`v.push(x)` is Vec::push. One same-named definition elsewhere \
             is not evidence; resolving it fabricates the edge."
        );
        assert_eq!(cs[0].confidence, EdgeConfidence::External);
    }

    /// Same shape, same language — still must not resolve. The language
    /// filter is not what protects this case; the unknown receiver type is.
    #[test]
    fn a_single_same_language_candidate_also_does_not_resolve() {
        let ents = vec![
            ent("caller", "app.rs", "function"),
            ent("insert", "cache.rs", "function"),
        ];
        let mut cs = vec![call("app.rs", "caller", Some("map"), "insert")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(
            cs[0].callee_file, None,
            "`map.insert(k, v)` is HashMap::insert even though the repo \
             defines one `insert`. A same-language single candidate is still \
             a guess about a type we cannot see."
        );
    }

    /// The boundary: `self` and a repo-local TYPE path are knowable, so those
    /// must still resolve. A rule that refuses everything is not a fix.
    #[test]
    fn self_and_local_type_receivers_still_resolve() {
        let ents = vec![
            ent("caller", "app.rs", "function"),
            ent("helper", "app.rs", "function"),
            ent("Catalog", "catalog.rs", "class"),
            ent("load", "catalog.rs", "function"),
        ];
        let mut cs = vec![
            call("app.rs", "caller", Some("self"), "helper"),
            call("app.rs", "caller", Some("Catalog"), "load"),
        ];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(
            cs[0].callee_file.as_deref(), Some("app.rs"),
            "`self.helper()` is knowable without inference"
        );
        assert_eq!(
            cs[1].callee_file.as_deref(), Some("catalog.rs"),
            "`Catalog::load()` names a repo-local type, so the target is known"
        );
    }

    /// Rule 5: scope the claim to the evidence. An external callee has no
    /// definition here, so it is External — not Ambiguous, and never
    /// resolved.
    #[test]
    fn a_stdlib_callee_with_no_repo_definition_is_external() {
        let ents = vec![ent("caller", "app.rs", "function")];
        let mut cs = vec![call("app.rs", "caller", Some("s"), "to_string")];
        CodeParser::resolve_call_sites(&ents, &mut cs);
        assert_eq!(cs[0].confidence, EdgeConfidence::External);
        assert_eq!(cs[0].callee_file, None);
    }
}

#[cfg(test)]
mod entry_point_detection {
    use super::*;
    use std::collections::HashMap;

    fn ent(name: &str, line: usize) -> ParsedEntity {
        ParsedEntity {
            kind: "function".into(), name: name.into(), file: "a.rs".into(),
            line, end_line: line + 2, body: String::new(), params: vec![],
            import_source: String::new(), import_names: vec![],
        }
    }
    fn src(text: &str) -> HashMap<String, Vec<String>> {
        let mut m = HashMap::new();
        m.insert("a.rs".to_string(), text.lines().map(|l| l.to_string()).collect());
        m
    }

    /// THE CASE THIS EXISTS FOR. The marker sits ABOVE the function, and the
    /// stored `body` starts AT `fn` — so name matching could never see it.
    #[test]
    fn an_attribute_above_the_function_is_found() {
        let text = "#[tokio::main]\nasync fn serve_forever() {}\n";
        let eps = CodeParser::detect_entry_points(&[ent("serve_forever", 2)], &src(text));
        assert_eq!(eps.len(), 1, "got {eps:?}");
        assert_eq!(eps[0].kind, EntryKind::ProcessMain);
        assert_eq!(eps[0].evidence, "#[tokio::main]");
    }

    #[test]
    fn route_handlers_are_entry_points_in_several_frameworks() {
        for (text, name) in [
            ("#[get(\"/health\")]\nfn health() {}\n", "health"),
            ("#[post(\"/x\")]\nfn create() {}\n", "create"),
        ] {
            let eps = CodeParser::detect_entry_points(&[ent(name, 2)], &src(text));
            assert_eq!(eps.len(), 1, "{name}: {eps:?}");
            assert_eq!(eps[0].kind, EntryKind::Route);
        }
    }

    #[test]
    fn tests_are_entry_points_but_kept_distinguishable() {
        let text = "#[test]\nfn it_works() {}\n";
        let eps = CodeParser::detect_entry_points(&[ent("it_works", 2)], &src(text));
        assert_eq!(eps[0].kind, EntryKind::Test,
            "a test is reachable, but callers reached ONLY through it are \
             test-only — the kind has to survive so a consumer can separate them");
    }

    #[test]
    fn ffi_exports_on_the_signature_line_are_found() {
        let text = "pub extern \"C\" fn ffi_entry() {}\n";
        let eps = CodeParser::detect_entry_points(&[ent("ffi_entry", 1)], &src(text));
        assert_eq!(eps.len(), 1, "got {eps:?}");
        assert_eq!(eps[0].kind, EntryKind::Exported);
    }

    #[test]
    fn main_is_a_process_entry_without_any_attribute() {
        let eps = CodeParser::detect_entry_points(&[ent("main", 1)], &src("fn main() {}\n"));
        assert_eq!(eps[0].kind, EntryKind::ProcessMain);
    }

    /// An attribute belonging to a DIFFERENT item must not leak downward.
    /// The upward walk stops at the first non-attribute line.
    #[test]
    fn an_attribute_on_a_previous_item_does_not_leak() {
        let text = "#[test]\nfn earlier() {}\n\nfn unrelated() {}\n";
        let eps = CodeParser::detect_entry_points(&[ent("unrelated", 4)], &src(text));
        assert!(eps.is_empty(), "`#[test]` belongs to `earlier`, got {eps:?}");
    }

    /// The false-positive floor. Over-detecting entry points HIDES dead code,
    /// so a plain function must not be classified.
    #[test]
    fn a_plain_function_is_not_an_entry_point() {
        for text in [
            "fn helper() {}\n",
            "// a comment\nfn helper() {}\n",
            "#[derive(Debug)]\nfn helper() {}\n",
            "#[inline]\nfn helper() {}\n",
            "#[allow(dead_code)]\nfn helper() {}\n",
        ] {
            let eps = CodeParser::detect_entry_points(&[ent("helper", 2)], &src(text));
            assert!(eps.is_empty(), "must not classify: {text:?} -> {eps:?}");
        }
    }

    #[test]
    fn non_functions_are_never_entry_points() {
        let mut e = ent("Config", 2);
        e.kind = "class".into();
        let eps = CodeParser::detect_entry_points(&[e], &src("#[test]\nstruct Config;\n"));
        assert!(eps.is_empty());
    }

    /// Rule 1 at the schema level: a real parse must RECORD entry points, or
    /// every reachability answer downstream is computed from an empty root
    /// set and reports the whole repo as dead.
    #[test]
    fn parse_repo_records_entry_points() {
        let dir = std::env::temp_dir().join("savants-entrypoint-selftest");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        std::fs::write(
            dir.join("main.rs"),
            "fn helper() -> u8 { 1 }\nfn main() { let _ = helper(); }\n",
        )
        .expect("fixture");
        let mut p = CodeParser::new("selftest");
        let pr = p.parse_repo(dir.to_str().expect("utf8"));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            pr.entry_points.iter().any(|e| e.name == "main"),
            "parse_repo must detect `main`; got {:?}",
            pr.entry_points
        );
    }
}
