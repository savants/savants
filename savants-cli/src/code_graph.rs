//! Graph algorithms on the code index using petgraph.
//!
//! Loads the same ParseResult JSON that code_parser produces,
//! builds a petgraph::DiGraph, and runs algorithms:
//! - cycles (Tarjan SCC)
//! - page_rank (iterative)
//! - shortest_path (BFS)
//! - bridge_nodes (betweenness centrality)
//! - communities (weakly connected components)
//! - detect_communities (rich community summaries for Phase 3)

use crate::code_parser::ParseResult;
use colored::*;
use petgraph::algo::tarjan_scc;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

pub fn is_savants_internal_pub(file: &str) -> bool {
    is_savants_internal(file)
}

fn is_savants_internal(file: &str) -> bool {
    const INTERNAL_PATHS: &[&str] = &[
        "savants_guard/", "site-packages/", "dist-packages/",
    ];
    INTERNAL_PATHS.iter().any(|pat| file.contains(pat))
}

/// Is this file test code -- a test, or a library that exists to serve tests?
///
/// 2026-10-28: this matched `/tests/` but not `/_testing/`, so pandas' test
/// HELPER library passed the filter while every test file calling it was
/// excluded. `hotspots` then ranked `assert_frame_equal` (5,520 callers) and
/// `assert_series_equal` (3,575) as the repo's top architectural chokepoints
/// (docs/measurements/2026-10-28-pandas-eval.md). A helper whose callers are
/// all excluded is the worst case: it keeps its inflated in-degree and loses
/// the context that explains it.
///
/// Test-support directories are matched by name because that is the actual
/// convention: pandas `_testing/`, Django `testing/`, Rails `spec/support/`,
/// and the near-universal `testdata/`, `fixtures/`, `conftest.py`.
pub fn is_test_file(file: &str) -> bool {
    let basename = file.rsplit('/').next().unwrap_or(file);
    if basename.starts_with("test_")
        || basename.ends_with("_test.py")
        || basename.ends_with("_test.ts")
        || basename.ends_with("_test.js")
        || basename.ends_with("_test.go")
        || basename.ends_with("_test.rs")
        || basename.ends_with(".test.ts")
        || basename.ends_with(".test.js")
        || basename.ends_with(".test.tsx")
        || basename.ends_with(".spec.ts")
        || basename.ends_with("_spec.rb")
        || basename == "conftest.py"
    {
        return true;
    }
    // Directory conventions. Checked as `/<name>/` so a legitimate source
    // path containing the word (e.g. `src/latest/`) does not match, and with
    // a leading-path check so a top-level directory counts too.
    const TEST_DIRS: &[&str] = &[
        "tests", "test", "__tests__", "testing", "_testing", "_test",
        "spec", "specs", "testdata", "fixtures", "__mocks__", "benchmarks",
        "asv_bench",
    ];
    TEST_DIRS.iter().any(|d| {
        file.starts_with(&format!("{}/", d)) || file.contains(&format!("/{}/", d))
    })
}

pub fn is_builtin_name(name: &str) -> bool {
    const BUILTINS: &[&str] = &[
        "print", "len", "range", "type", "int", "str", "float", "bool", "list", "dict",
        "set", "tuple", "map", "filter", "zip", "enumerate", "sorted", "reversed",
        "any", "all", "min", "max", "sum", "abs", "round", "isinstance", "issubclass",
        "hasattr", "getattr", "setattr", "delattr", "callable", "super", "property",
        "staticmethod", "classmethod", "input", "open", "format", "repr", "hash", "id",
        "iter", "next", "slice", "vars", "dir", "globals", "locals",
        "lower", "upper", "strip", "lstrip", "rstrip", "split", "join", "replace",
        "startswith", "endswith", "find", "index", "count", "encode", "decode",
        "append", "extend", "insert", "pop", "remove", "clear", "copy", "sort", "reverse",
        "keys", "values", "items", "get", "update",
        "except", "raise", "yield",
        "console.log", "console.error", "console.warn",
        "setTimeout", "setInterval", "clearTimeout", "clearInterval",
        "parseInt", "parseFloat", "isNaN", "isFinite",
        "JSON.parse", "JSON.stringify",
        "Array.isArray", "Object.keys", "Object.values", "Object.entries",
        "Object.assign", "Object.freeze",
        "push", "shift", "unshift", "splice", "concat", "flat", "flatMap",
        "includes", "indexOf", "lastIndexOf", "some", "every",
        "forEach", "reduce", "reduceRight", "fill",
        "then", "catch", "finally",
        "toString", "valueOf", "hasOwnProperty",
        "trim", "trimStart", "trimEnd", "padStart", "padEnd",
        "charAt", "charCodeAt", "codePointAt", "match", "search", "test",
        "require", "exports", "module",
    ];
    BUILTINS.contains(&name)
}

/// Node data stored in the graph.
#[derive(Debug, Clone)]
pub struct FnNode {
    pub name: String,
    pub file: String,
    pub line: usize,
    pub snippet: String,
}

/// Built graph with lookup maps.
/// Whether a CALLS edge was resolved to a definition or only name-matched.
///
/// 2026-10-28: the edge weight was `()`, so no consumer could tell a
/// compiler-grade edge from a bare-name guess. `shortest_path` then walked
/// name-matched edges in preference to real ones, because a wrong edge is a
/// shortcut -- `read_json -> ValueError -> fillna -> _try_convert_data` on
/// pandas, where the real path is read_json -> read -> _convert_axes ->
/// _try_convert_data (docs/measurements/2026-10-28-pandas-eval.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallEdge {
    /// The parser resolved this call to a specific definition.
    pub resolved: bool,
}

pub struct CodeGraph {
    pub graph: DiGraph<FnNode, CallEdge>,
    /// name -> node index (if unique) or first occurrence
    name_to_idx: HashMap<String, Vec<NodeIndex>>,
}

impl CodeGraph {
    /// Build a directed graph from a ParseResult.
    pub fn from_parse_result(pr: &ParseResult) -> Self {
        let mut graph = DiGraph::new();
        let mut name_to_idx: HashMap<String, Vec<NodeIndex>> = HashMap::new();
        // key = (name, file) to dedup
        let mut key_to_idx: HashMap<(String, String), NodeIndex> = HashMap::new();

        // Add nodes for every function entity
        for entity in &pr.entities {
            if entity.kind != "function" {
                continue;
            }
            let key = (entity.name.clone(), entity.file.clone());
            if key_to_idx.contains_key(&key) {
                continue;
            }
            let snippet = entity.body.lines().next().unwrap_or("").to_string();
            let idx = graph.add_node(FnNode {
                name: entity.name.clone(),
                file: entity.file.clone(),
                line: entity.line,
                snippet,
            });
            key_to_idx.insert(key, idx);
            name_to_idx
                .entry(entity.name.clone())
                .or_default()
                .push(idx);
        }

        // Add edges from call_sites
        for cs in &pr.call_sites {
            // Resolve caller: match by name + file. Direct key lookup (O(1))
            // instead of a filter-scan over every entry in key_to_idx (O(n))
            // -- with a few hundred thousand call sites against tens of
            // thousands of functions, the scan was O(call_sites x functions),
            // which is the difference between finishing in seconds and not
            // finishing within an hour on a large C++ repo. The callee
            // resolution just below already did this the right way.
            let caller_idx = if let Some(&idx) = key_to_idx.get(&(cs.caller_name.clone(), cs.caller_file.clone())) {
                idx
            } else if let Some(idxs) = name_to_idx.get(&cs.caller_name) {
                idxs[0]
            } else {
                // Caller not in entities, create a node for it
                let idx = graph.add_node(FnNode {
                    name: cs.caller_name.clone(),
                    file: cs.caller_file.clone(),
                    line: 0,
                    snippet: String::new(),
                });
                let key = (cs.caller_name.clone(), cs.caller_file.clone());
                key_to_idx.insert(key, idx);
                name_to_idx
                    .entry(cs.caller_name.clone())
                    .or_default()
                    .push(idx);
                idx
            };

            // Resolve callee. 2026-10-28: `callee_file` -- which the parser
            // already computes and stores -- was ignored entirely, so the
            // fallback `idxs[0]` picked whichever same-named function the
            // index happened to list first. That is the bare-name matching
            // c22db38 removed from the parser, reintroduced here.
            //
            // Order: the file the parser RESOLVED it to, then the caller's own
            // file (a same-file definition shadows any other), then first by
            // name as a last resort.
            let resolved_by_file = cs
                .callee_file
                .as_ref()
                .and_then(|cf| key_to_idx.get(&(cs.callee_name.clone(), cf.clone())).copied());
            let callee_idx = if let Some(idx) = resolved_by_file {
                idx
            } else if let Some(&idx) = key_to_idx.get(&(cs.callee_name.clone(), cs.caller_file.clone())) {
                idx
            } else if let Some(idxs) = name_to_idx.get(&cs.callee_name) {
                idxs[0]
            } else {
                // Callee not in entities, create a stub node
                let idx = graph.add_node(FnNode {
                    name: cs.callee_name.clone(),
                    file: String::new(),
                    line: 0,
                    snippet: String::new(),
                });
                name_to_idx
                    .entry(cs.callee_name.clone())
                    .or_default()
                    .push(idx);
                idx
            };

            // Avoid self-loops and duplicate edges
            if caller_idx != callee_idx {
                use crate::code_parser::EdgeConfidence as E;
                let resolved = resolved_by_file.is_some()
                    || matches!(cs.confidence, E::Resolved | E::SameFile);
                // An existing edge is UPGRADED to resolved if this call site
                // resolves: two call sites can share endpoints and only one
                // carry the resolution, and the stronger claim is the true one.
                if let Some(e) = graph.edges(caller_idx).find(|e| e.target() == callee_idx) {
                    let id = e.id();
                    if resolved {
                        graph[id] = CallEdge { resolved: true };
                    }
                } else {
                    graph.add_edge(caller_idx, callee_idx, CallEdge { resolved });
                }
            }
        }

        CodeGraph {
            graph,
            name_to_idx,
        }
    }

    /// Find circular dependencies using Tarjan's SCC algorithm.
    pub fn find_cycles(&self) -> String {
        // Only RESOLVED edges may form a cycle.
        //
        // 2026-10-29, found by an agent running "where are the circular
        // dependencies". 4 of 7 reported cycles were artifacts: an unresolved
        // callee gets a stub node keyed by its BARE NAME (see the callee
        // resolution above), so every `.parse()` in the repo collapsed onto
        // one node and `parse_duration -> parse` was reported as a cycle. The
        // source reads `s.trim_end_matches('m').parse().unwrap_or(60)` --
        // `str::parse`, which the index correctly records as external.
        //
        // `CallEdge.resolved` already existed and `shortest_path` already
        // hedges on it; this function ignored it, so the product's strongest
        // claim rested on its weakest edges. Measured: 7 cycles -> 2.
        //
        // KNOWN LIMIT: one of the two survivors is still not a real cycle.
        // `saql.rs` has a production `parse_story` at :201 and a
        // `#[test] fn parse_story()` at :446 in an inline `#[cfg(test)] mod`.
        // Nodes are keyed by (name, file) -- correct, and insufficient when
        // both live in the same file. Separating them needs an `is_test` flag
        // on the entity, from the enclosing `#[cfg(test)]` or the `#[test]`
        // attribute, which the parser does not record yet.
        let resolved_only =
            petgraph::visit::EdgeFiltered::from_fn(&self.graph, |e| e.weight().resolved);
        let sccs = tarjan_scc(&resolved_only);
        // Filter to SCCs with more than 1 node (actual cycles)
        let cycles: Vec<_> = sccs
            .into_iter()
            .filter(|scc| scc.len() > 1)
            .collect();

        let node_count = self.graph.node_count();
        let file_count: std::collections::HashSet<_> = self.graph.node_weights()
            .filter(|n| !n.file.is_empty())
            .map(|n| &n.file)
            .collect();

        if cycles.is_empty() {
            return format!(
                "{}\nAnalyzed {} functions across {} files.\nNo circular dependencies found.\n",
                "=== Circular Dependencies ===".bold(),
                node_count,
                file_count.len()
            );
        }

        let mut out = format!(
            "{}\n{} cycle(s) found:\n",
            "=== Circular Dependencies ===".bold(),
            cycles.len()
        );

        for (i, scc) in cycles.iter().enumerate() {
            out.push_str(&format!(
                "\n{}Cycle {} ({} functions):{}\n",
                "".clear(),
                i + 1,
                scc.len(),
                "".clear()
            ));

            // Build the cycle path
            let names: Vec<_> = scc
                .iter()
                .map(|&idx| self.graph[idx].name.clone())
                .collect();
            let path = format!(
                "  {} -> {}",
                names.join(" -> "),
                names.first().unwrap_or(&String::new())
            );
            out.push_str(&format!("{}\n", path.cyan()));

            // Collect files
            let files: HashSet<_> = scc
                .iter()
                .map(|&idx| self.graph[idx].file.clone())
                .filter(|f| !f.is_empty())
                .collect();
            if !files.is_empty() {
                let mut sorted_files: Vec<_> = files.into_iter().collect();
                sorted_files.sort();
                out.push_str(&format!("  Files: {}\n", sorted_files.join(", ")));
            }
        }

        out
    }

    /// Compute PageRank to find the most important functions.
    /// Raw PageRank power iteration, normalized 0..1 against the filtered
    /// (project-defined, non-builtin, non-test) node set. Keyed by
    /// "file:name" to match how callers of this (fused_search, hotspots)
    /// key their own entities, so scores can be joined without ambiguity
    /// when the same function name appears in multiple files.
    ///
    /// This is the actual centrality signal -- kept separate from fan-in
    /// (raw in-degree) so callers can decide how to blend them instead of
    /// that decision being baked in here. Intended to be computed once at
    /// index time (see `save_pagerank`/`load_pagerank`), not per-query --
    /// 100 iterations over a large call graph is not something you want to
    /// redo on every search.
    pub fn page_rank_scores(&self) -> HashMap<String, f64> {
        let node_count = self.graph.node_count();
        if node_count == 0 {
            return HashMap::new();
        }

        let damping = 0.85;
        let iterations = 100;
        let initial = 1.0 / node_count as f64;

        let indices: Vec<NodeIndex> = self.graph.node_indices().collect();
        let mut scores: HashMap<NodeIndex, f64> = indices.iter().map(|&idx| (idx, initial)).collect();

        for _ in 0..iterations {
            // Dangling nodes (out_degree == 0 -- includes every unresolved-
            // callee stub node, which in a large repo can be a big fraction
            // of the graph) redistribute their rank evenly across all nodes.
            // Aggregating that mass once per iteration and distributing it
            // once is the standard PageRank dangling-node handling; doing the
            // "loop over every node" redistribution separately per dangling
            // node (as this used to) is O(dangling_nodes x node_count) per
            // iteration -- with tens of thousands of dangling nodes that's
            // billions of HashMap ops per iteration, times 100 iterations.
            let mut dangling_mass = 0.0;
            for &idx in &indices {
                if self.graph.edges(idx).count() == 0 {
                    dangling_mass += scores[&idx];
                }
            }
            let dangling_share = dangling_mass * damping / node_count as f64;

            let mut new_scores: HashMap<NodeIndex, f64> =
                indices.iter().map(|&idx| (idx, (1.0 - damping) / node_count as f64 + dangling_share)).collect();

            for &idx in &indices {
                let out_degree = self.graph.edges(idx).count();
                if out_degree > 0 {
                    let share = scores[&idx] * damping / out_degree as f64;
                    for edge in self.graph.edges(idx) {
                        *new_scores.get_mut(&edge.target()).unwrap() += share;
                    }
                }
            }

            scores = new_scores;
        }

        // Filter to project-defined, non-builtin, non-test functions first
        // so builtins/vendor noise don't dominate the normalization scale.
        let filtered: Vec<(NodeIndex, f64)> = scores.into_iter()
            .filter(|(idx, _)| {
                let node = &self.graph[*idx];
                !node.file.is_empty() && !is_builtin_name(&node.name) && !is_savants_internal(&node.file) && !is_test_file(&node.file)
            })
            .collect();

        let max_pr = filtered.iter().map(|(_, pr)| *pr).fold(0.0f64, f64::max);

        filtered.into_iter()
            .map(|(idx, pr)| {
                let node = &self.graph[idx];
                let norm_pr = if max_pr > 0.0 { pr / max_pr } else { 0.0 };
                (format!("{}:{}", node.file, node.name), norm_pr)
            })
            .collect()
    }

    /// Cache PageRank scores to ~/.savants/pagerank/{repo}.json, mirroring
    /// save_communities/load_communities. Computed once per `savants up`,
    /// not per query.
    pub fn save_pagerank(repo: &str, scores: &HashMap<String, f64>) -> Result<(), String> {
        let dir = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".savants")
            .join("pagerank");
        std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir: {}", e))?;

        let path = dir.join(format!("{}.json", repo));
        let json = serde_json::to_string(scores).map_err(|e| format!("serialize: {}", e))?;
        std::fs::write(&path, json).map_err(|e| format!("write: {}", e))?;
        Ok(())
    }

    /// Load cached PageRank scores. Returns an empty map (not an error) when
    /// no cache exists yet, so callers can fall back to a weaker centrality
    /// signal (e.g. raw fan-in) for indices built before this existed,
    /// rather than failing the whole search.
    pub fn load_pagerank(repo: &str) -> HashMap<String, f64> {
        let path = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".savants")
            .join("pagerank")
            .join(format!("{}.json", repo));

        std::fs::read_to_string(&path)
            .ok()
            .and_then(|data| serde_json::from_str(&data).ok())
            .unwrap_or_default()
    }

    pub fn page_rank(&self, top_n: usize) -> String {
        let node_count = self.graph.node_count();
        if node_count == 0 {
            return format!(
                "{}\nNo functions in the graph.\n",
                "=== Code Hotspots (PageRank) ===".bold()
            );
        }

        let pr_scores = self.page_rank_scores();

        // Fan-in (raw in-degree) shown and used only as a display-time
        // tiebreak now -- it used to be weighted 85% of the final score
        // (0.15*pagerank + 0.85*fanin), which meant the actual PageRank
        // computation above was mostly discarded in favor of a much
        // simpler signal. PageRank now drives ranking; fan-in only breaks
        // near-ties between functions PageRank considers equally central.
        let max_fanin = self.graph.node_indices()
            .map(|idx| self.graph.neighbors_directed(idx, petgraph::Direction::Incoming).count())
            .max()
            .unwrap_or(1) as f64;

        let mut ranked: Vec<(NodeIndex, f64)> = self.graph.node_indices()
            .filter_map(|idx| {
                let node = &self.graph[idx];
                let key = format!("{}:{}", node.file, node.name);
                pr_scores.get(&key).map(|&norm_pr| {
                    let fanin = self.graph.neighbors_directed(idx, petgraph::Direction::Incoming).count() as f64;
                    let norm_fi = if max_fanin > 0.0 { fanin / max_fanin } else { 0.0 };
                    (idx, norm_pr + 0.05 * norm_fi)
                })
            })
            .collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let mut out = format!(
            "{}\nTop {} most-connected functions \u{2014} POPULARITY, not \
             architectural risk.\n  PageRank ranks what is widely CALLED. A \
             high score here is usually a utility or a core API, which is \
             load-bearing but not\n  where change propagates: nothing flows \
             THROUGH a leaf. For chokepoints \u{2014} nodes on many shortest \
             paths between\n  otherwise-separate parts \u{2014} use `savants \
             bridges`, which is betweenness.\n\n",
            "=== Code Hotspots (PageRank) ===".bold(),
            top_n
        );

        for (i, (idx, score)) in ranked.iter().take(top_n).enumerate() {
            let node = &self.graph[*idx];
            let callers = self
                .graph
                .neighbors_directed(*idx, petgraph::Direction::Incoming)
                .count();
            let callees = self
                .graph
                .neighbors_directed(*idx, petgraph::Direction::Outgoing)
                .count();

            let location = if !node.file.is_empty() && node.line > 0 {
                format!("{}:{}", node.file, node.line)
            } else if !node.file.is_empty() {
                node.file.clone()
            } else {
                "unknown".to_string()
            };

            out.push_str(&format!(
                "  {:>2}. {:<30} ({})  score={:.4}  callers={}  callees={}\n",
                i + 1,
                node.name,
                location.dimmed(),
                score,
                callers,
                callees
            ));
            if !node.snippet.is_empty() {
                let preview: String = node.snippet.chars().take(72).collect();
                out.push_str(&format!("      \"{}\"\n", preview.dimmed()));
            }
        }

        out
    }

    /// Find shortest call path between two functions using BFS.
    pub fn shortest_path(&self, from_fn: &str, to_fn: &str) -> String {
        let from_idx = match self.resolve_node(from_fn) {
            Some(idx) => idx,
            None => {
                return format!(
                    "{}: function '{}' not found in the graph.",
                    "Error".red(),
                    from_fn
                );
            }
        };

        let to_idx = match self.resolve_node(to_fn) {
            Some(idx) => idx,
            None => {
                return format!(
                    "{}: function '{}' not found in the graph.",
                    "Error".red(),
                    to_fn
                );
            }
        };

        // BFS from source to target
        let mut visited: HashSet<NodeIndex> = HashSet::new();
        let mut queue: VecDeque<(NodeIndex, Vec<NodeIndex>)> = VecDeque::new();
        queue.push_back((from_idx, vec![from_idx]));
        visited.insert(from_idx);

        while let Some((current, path)) = queue.pop_front() {
            if current == to_idx {
                // Found the path
                let names: Vec<_> = path
                    .iter()
                    .map(|&idx| self.graph[idx].name.clone())
                    .collect();
                let files: HashSet<_> = path
                    .iter()
                    .map(|&idx| self.graph[idx].file.clone())
                    .filter(|f| !f.is_empty())
                    .collect();

                // How many hops of this path are PROVEN edges. A path over
                // name-matched edges is a hypothesis, and BFS actively prefers
                // those because a wrong edge is a shortcut.
                let mut unresolved_hops = 0usize;
                for w in path.windows(2) {
                    let resolved = self
                        .graph
                        .find_edge(w[0], w[1])
                        .and_then(|e| self.graph.edge_weight(e))
                        .map(|c| c.resolved)
                        .unwrap_or(false);
                    if !resolved {
                        unresolved_hops += 1;
                    }
                }

                let mut out = format!("{}\n", "=== Shortest Path ===".bold());
                if unresolved_hops > 0 {
                    out.push_str(&format!(
                        "{} {} of {} hop(s) are name matches, not resolved calls. \
                         This path is a HYPOTHESIS, not a proven call chain.\n",
                        "RESOLUTION:".yellow(),
                        unresolved_hops,
                        path.len() - 1
                    ));
                }
                out.push_str(&format!("{}\n", names.join(" -> ").cyan()));
                out.push_str(&format!(
                    "  {} hop(s)",
                    path.len() - 1
                ));
                if !files.is_empty() {
                    let mut sorted: Vec<_> = files.into_iter().collect();
                    sorted.sort();
                    if sorted.len() == 1 {
                        out.push_str(&format!(", all in {}", sorted[0]));
                    } else {
                        out.push_str(&format!(", across: {}", sorted.join(", ")));
                    }
                }
                out.push('\n');
                return out;
            }

            // OUTGOING ONLY. 2026-10-28: this walked Outgoing AND Incoming,
            // so "path" was undirected connectivity, not a call path -- it
            // would happily return A -> B where B CALLS A. On pandas it
            // produced `read_json -> ValueError -> fillna ->
            // _try_convert_data`; the real path is read_json -> read ->
            // _convert_axes -> _try_convert_data. A caller is not a step in
            // a call path, and a reader acts on the direction.
            for neighbor in self
                .graph
                .neighbors_directed(current, petgraph::Direction::Outgoing)
            {
                if neighbor != to_idx && is_builtin_name(&self.graph[neighbor].name) {
                    continue;
                }
                if visited.insert(neighbor) {
                    let mut new_path = path.clone();
                    new_path.push(neighbor);
                    queue.push_back((neighbor, new_path));
                }
            }
        }

        // "No path" is a statement about the RECORDED edges, not about the
        // program. At 12% resolution on a large repo most real call chains
        // are not in the graph, so an unqualified "no path" reads as "these
        // are unrelated" and is wrong far more often than it is right.
        format!(
            "{}\nNo path found from '{}' to '{}' along resolved CALLS edges.\n  \
             This is a statement about the indexed edges, not about the program: \
             a path through an unresolved call would not appear here.\n",
            "=== Shortest Path ===".bold(),
            from_fn,
            to_fn
        )
    }

    /// Find bridge/bottleneck nodes using approximate betweenness centrality.
    pub fn bridge_nodes(&self, top_n: usize) -> String {
        let indices: Vec<NodeIndex> = self.graph.node_indices().collect();
        let node_count = indices.len();

        if node_count == 0 {
            return format!(
                "{}\nNo functions in the graph.\n",
                "=== Bridge/Bottleneck Functions ===".bold()
            );
        }

        // Betweenness centrality: for each pair (s,t), find shortest path,
        // count how many times each intermediate node appears.
        // For large graphs, sample a subset of source nodes.
        let max_sources = 200.min(node_count);
        let sources: Vec<NodeIndex> = if node_count <= max_sources {
            indices.clone()
        } else {
            // Sample evenly spaced nodes
            let step = node_count / max_sources;
            indices.iter().step_by(step).copied().take(max_sources).collect()
        };

        let mut centrality: HashMap<NodeIndex, f64> = indices.iter().map(|&idx| (idx, 0.0)).collect();

        for &source in &sources {
            // BFS from source, record predecessors
            let mut dist: HashMap<NodeIndex, usize> = HashMap::new();
            let mut sigma: HashMap<NodeIndex, f64> = HashMap::new(); // number of shortest paths
            let mut pred: HashMap<NodeIndex, Vec<NodeIndex>> = HashMap::new();
            let mut stack: Vec<NodeIndex> = Vec::new();

            dist.insert(source, 0);
            sigma.insert(source, 1.0);
            let mut queue: VecDeque<NodeIndex> = VecDeque::new();
            queue.push_back(source);

            while let Some(v) = queue.pop_front() {
                stack.push(v);
                let d_v = dist[&v];
                for neighbor in self.graph.neighbors(v) {
                    if !dist.contains_key(&neighbor) {
                        dist.insert(neighbor, d_v + 1);
                        queue.push_back(neighbor);
                    }
                    if dist[&neighbor] == d_v + 1 {
                        *sigma.entry(neighbor).or_insert(0.0) += sigma.get(&v).copied().unwrap_or(0.0);
                        pred.entry(neighbor).or_default().push(v);
                    }
                }
            }

            // Accumulate dependency
            let mut delta: HashMap<NodeIndex, f64> = HashMap::new();
            while let Some(w) = stack.pop() {
                if let Some(preds) = pred.get(&w) {
                    let s_w = sigma.get(&w).copied().unwrap_or(1.0);
                    let d_w = delta.get(&w).copied().unwrap_or(0.0);
                    for &v in preds {
                        let s_v = sigma.get(&v).copied().unwrap_or(1.0);
                        let contrib = (s_v / s_w) * (1.0 + d_w);
                        *delta.entry(v).or_insert(0.0) += contrib;
                    }
                }
                if w != source {
                    *centrality.get_mut(&w).unwrap() += delta.get(&w).copied().unwrap_or(0.0);
                }
            }
        }

        // Normalize
        let scale = if node_count > 2 {
            1.0 / ((node_count - 1) as f64 * (node_count - 2) as f64)
        } else {
            1.0
        };
        for val in centrality.values_mut() {
            *val *= scale;
        }

        let mut ranked: Vec<_> = centrality.into_iter()
            .filter(|(idx, _)| {
                let node = &self.graph[*idx];
                !node.file.is_empty() && !is_builtin_name(&node.name) && !is_savants_internal(&node.file) && !is_test_file(&node.file)
            })
            .collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let mut out = format!(
            "{}\nTop {} bridge/bottleneck functions (betweenness centrality):\n\n",
            "=== Bridge/Bottleneck Functions ===".bold(),
            top_n
        );

        for (i, (idx, score)) in ranked.iter().take(top_n).enumerate() {
            let node = &self.graph[*idx];
            let in_deg = self
                .graph
                .neighbors_directed(*idx, petgraph::Direction::Incoming)
                .count();
            let out_deg = self
                .graph
                .neighbors_directed(*idx, petgraph::Direction::Outgoing)
                .count();

            let location = if !node.file.is_empty() && node.line > 0 {
                format!("{}:{}", node.file, node.line)
            } else if !node.file.is_empty() {
                node.file.clone()
            } else {
                "unknown".to_string()
            };

            out.push_str(&format!(
                "  {:>2}. {:<30} ({})  centrality={:.6}  in={}  out={}\n",
                i + 1,
                node.name,
                location.dimmed(),
                score,
                in_deg,
                out_deg
            ));
        }

        out
    }

    /// Find tightly-coupled function clusters using weakly connected components.
    /// Uses BFS treating directed edges as undirected to find weakly connected components.
    pub fn communities(&self) -> String {
        // Build component membership via BFS (treating edges as undirected)
        let mut component_map: HashMap<NodeIndex, usize> = HashMap::new();
        let mut visited: HashSet<NodeIndex> = HashSet::new();
        let mut comp_id = 0;

        for start in self.graph.node_indices() {
            if visited.contains(&start) {
                continue;
            }
            // BFS treating edges as undirected
            let mut queue = VecDeque::new();
            queue.push_back(start);
            visited.insert(start);

            while let Some(node) = queue.pop_front() {
                component_map.insert(node, comp_id);
                // Follow outgoing edges
                for neighbor in self.graph.neighbors_directed(node, petgraph::Direction::Outgoing) {
                    if visited.insert(neighbor) {
                        queue.push_back(neighbor);
                    }
                }
                // Follow incoming edges (to treat as undirected)
                for neighbor in self.graph.neighbors_directed(node, petgraph::Direction::Incoming) {
                    if visited.insert(neighbor) {
                        queue.push_back(neighbor);
                    }
                }
            }
            comp_id += 1;
        }
        let components = comp_id;

        // Group nodes by component
        let mut groups: HashMap<usize, Vec<NodeIndex>> = HashMap::new();
        for (&idx, &comp) in &component_map {
            groups.entry(comp).or_default().push(idx);
        }

        // Sort groups by size descending
        let mut sorted_groups: Vec<_> = groups.into_iter().collect();
        sorted_groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()));

        // Filter out singletons
        let clusters: Vec<_> = sorted_groups
            .into_iter()
            .filter(|(_, members)| members.len() > 1)
            .collect();

        if clusters.is_empty() {
            return format!(
                "{}\nNo function clusters found (all functions are isolated).\n",
                "=== Code Communities ===".bold()
            );
        }

        let mut out = format!(
            "{}\n{} connected components, {} cluster(s) with 2+ functions:\n",
            "=== Code Communities ===".bold(),
            components,
            clusters.len()
        );

        let max_show = 20;
        for (i, (_, members)) in clusters.iter().take(max_show).enumerate() {
            let files: HashSet<_> = members
                .iter()
                .map(|&idx| self.graph[idx].file.clone())
                .filter(|f| !f.is_empty())
                .collect();
            let mut sorted_files: Vec<_> = files.into_iter().collect();
            sorted_files.sort();

            out.push_str(&format!(
                "\n{}Cluster {} ({} functions, {} files):{}\n",
                "".clear(),
                i + 1,
                members.len(),
                sorted_files.len(),
                "".clear()
            ));

            // Show up to 10 function names
            let mut names: Vec<_> = members
                .iter()
                .map(|&idx| self.graph[idx].name.clone())
                .collect();
            names.sort();
            let display_count = 10.min(names.len());
            for name in &names[..display_count] {
                out.push_str(&format!("  - {}\n", name.cyan()));
            }
            if names.len() > display_count {
                out.push_str(&format!(
                    "  ... and {} more\n",
                    names.len() - display_count
                ));
            }

            if !sorted_files.is_empty() {
                let file_display = if sorted_files.len() <= 5 {
                    sorted_files.join(", ")
                } else {
                    format!(
                        "{}, ... and {} more",
                        sorted_files[..5].join(", "),
                        sorted_files.len() - 5
                    )
                };
                out.push_str(&format!("  Files: {}\n", file_display.dimmed()));
            }
        }

        if clusters.len() > max_show {
            out.push_str(&format!(
                "\n... and {} more small clusters\n",
                clusters.len() - max_show
            ));
        }

        out
    }

    /// Resolve a function name to a NodeIndex (fuzzy: prefix/suffix match if exact fails).
    fn resolve_node(&self, name: &str) -> Option<NodeIndex> {
        // Exact match
        if let Some(idxs) = self.name_to_idx.get(name) {
            return Some(idxs[0]);
        }

        // Try case-insensitive
        let lower = name.to_lowercase();
        for (k, idxs) in &self.name_to_idx {
            if k.to_lowercase() == lower {
                return Some(idxs[0]);
            }
        }

        // Try suffix match (e.g., "evaluate_condition" matches "module::evaluate_condition")
        for (k, idxs) in &self.name_to_idx {
            if k.ends_with(name) || k.ends_with(&format!("::{}", name)) {
                return Some(idxs[0]);
            }
        }

        None
    }
}

/// A detected community of related functions with an auto-generated summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Community {
    pub id: usize,
    pub name: String,
    pub files: Vec<String>,
    pub functions: Vec<String>,
    pub key_function: String,
    pub description: String,
}

impl CodeGraph {
    /// Detect communities of related functions and generate summaries.
    ///
    /// Uses weakly connected components to find clusters, then for each
    /// cluster: identifies the hub function (most connections), collects
    /// file paths, and generates a human-readable summary from code structure.
    pub fn detect_communities(&self) -> Vec<Community> {
        // Directory-based community detection: group functions by their
        // source directory (top-2 path segments). This produces meaningful
        // architectural communities instead of one giant WCC blob.
        //
        // Example: src/router/trie.ts → "src/router"
        //          src/middleware/cors.ts → "src/middleware"
        //          src/context.ts → "src"

        // Phase 1: Group nodes by directory
        let mut dir_groups: HashMap<String, Vec<NodeIndex>> = HashMap::new();
        for idx in self.graph.node_indices() {
            let file = &self.graph[idx].file;
            if file.is_empty() { continue; }

            // Extract top-2 directory segments
            let parts: Vec<&str> = file.split('/').collect();
            let dir_key = if parts.len() >= 3 {
                format!("{}/{}", parts[0], parts[1])
            } else if parts.len() == 2 {
                parts[0].to_string()
            } else {
                "(root)".to_string()
            };
            dir_groups.entry(dir_key).or_default().push(idx);
        }

        // Phase 2: Merge very small directories (< 3 functions) into nearest sibling
        let mut final_groups: HashMap<String, Vec<NodeIndex>> = HashMap::new();
        let small_threshold = 3;

        for (dir, members) in &dir_groups {
            if members.len() >= small_threshold {
                final_groups.entry(dir.clone()).or_default().extend(members);
            } else {
                // Try to merge into parent directory
                let parent = dir.split('/').next().unwrap_or("other");
                let parent_key = format!("{}", parent);
                // Check if parent has a group
                if dir_groups.contains_key(&parent_key) && parent_key != *dir {
                    final_groups.entry(parent_key).or_default().extend(members);
                } else {
                    // Keep as-is if no parent match
                    final_groups.entry(dir.clone()).or_default().extend(members);
                }
            }
        }

        // Phase 3: Filter out tiny communities and sort by size
        let mut sorted_groups: Vec<_> = final_groups.into_iter()
            .filter(|(_, members)| members.len() >= 2)
            .enumerate()
            .map(|(id, (_, members))| (id, members))
            .collect();
        sorted_groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()));

        let clusters = sorted_groups;

        let mut communities = Vec::new();

        for (i, (_, members)) in clusters.into_iter().enumerate() {
            // Collect function names
            let mut functions: Vec<String> = members
                .iter()
                .map(|&idx| self.graph[idx].name.clone())
                .collect();
            functions.sort();
            functions.dedup();

            // Collect files
            let mut files: Vec<String> = members
                .iter()
                .map(|&idx| self.graph[idx].file.clone())
                .filter(|f| !f.is_empty())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            files.sort();

            // Find the hub function (most total connections: in + out)
            let key_function = members
                .iter()
                .max_by_key(|&&idx| {
                    let in_deg = self
                        .graph
                        .neighbors_directed(idx, petgraph::Direction::Incoming)
                        .count();
                    let out_deg = self
                        .graph
                        .neighbors_directed(idx, petgraph::Direction::Outgoing)
                        .count();
                    in_deg + out_deg
                })
                .map(|&idx| self.graph[idx].name.clone())
                .unwrap_or_default();

            // Auto-generate community name from common path segments and function name patterns
            let name = generate_community_name(&functions, &files);

            // Auto-generate description from code structure
            let description = generate_community_description(
                &functions,
                &files,
                &key_function,
                &members,
                &self.graph,
            );

            communities.push(Community {
                id: i,
                name,
                files,
                functions,
                key_function,
                description,
            });
        }

        communities
    }
}

/// Generate a human-readable community name from function names and file paths.
fn generate_community_name(functions: &[String], files: &[String]) -> String {
    // Strategy 1: Use common path component if all files share one
    if !files.is_empty() {
        // Extract meaningful directory/file stems
        let stems: Vec<String> = files
            .iter()
            .filter_map(|f| {
                let parts: Vec<&str> = f.split('/').collect();
                // Use the last directory name or file stem (without extension)
                if parts.len() >= 2 {
                    Some(parts[parts.len() - 2].to_string())
                } else {
                    std::path::Path::new(f)
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                }
            })
            .collect();

        // Find the most common stem
        let mut stem_counts: HashMap<&str, usize> = HashMap::new();
        for stem in &stems {
            *stem_counts.entry(stem.as_str()).or_insert(0) += 1;
        }
        if let Some((best_stem, count)) = stem_counts.into_iter().max_by_key(|(_, c)| *c) {
            if count > 1 || files.len() == 1 {
                let formatted = best_stem
                    .replace('_', " ")
                    .replace('-', " ");
                return formatted;
            }
        }
    }

    // Strategy 2: Find common prefix/suffix in function names
    if functions.len() >= 2 {
        // Tokenize all function names
        let all_tokens: Vec<Vec<String>> = functions
            .iter()
            .map(|name| {
                name.split('_')
                    .flat_map(|part| {
                        // Split camelCase
                        let mut tokens = Vec::new();
                        let mut current = String::new();
                        for ch in part.chars() {
                            if ch.is_uppercase() && !current.is_empty() {
                                tokens.push(current.to_lowercase());
                                current = String::new();
                            }
                            current.push(ch);
                        }
                        if !current.is_empty() {
                            tokens.push(current.to_lowercase());
                        }
                        tokens
                    })
                    .filter(|t| t.len() > 2)
                    .collect()
            })
            .collect();

        // Count token frequency
        let mut token_freq: HashMap<&str, usize> = HashMap::new();
        for tokens in &all_tokens {
            let unique: HashSet<&str> = tokens.iter().map(|t| t.as_str()).collect();
            for t in unique {
                *token_freq.entry(t).or_insert(0) += 1;
            }
        }

        // Find tokens that appear in 50%+ of functions
        let threshold = (functions.len() as f32 * 0.5).ceil() as usize;
        let mut common_tokens: Vec<(&str, usize)> = token_freq
            .into_iter()
            .filter(|(_, count)| *count >= threshold)
            .collect();
        common_tokens.sort_by(|a, b| b.1.cmp(&a.1));

        if !common_tokens.is_empty() {
            let name_parts: Vec<&str> = common_tokens
                .iter()
                .take(3)
                .map(|(t, _)| *t)
                .collect();
            return name_parts.join(" ");
        }
    }

    // Strategy 3: Use the first function name's stem
    if let Some(first) = functions.first() {
        let formatted = first.replace('_', " ");
        // Take first 3 words
        let words: Vec<&str> = formatted.split_whitespace().take(3).collect();
        if !words.is_empty() {
            return words.join(" ");
        }
    }

    format!("cluster {}", functions.len())
}

/// Generate a human-readable description from code structure.
fn generate_community_description(
    functions: &[String],
    files: &[String],
    key_function: &str,
    members: &[NodeIndex],
    graph: &DiGraph<FnNode, CallEdge>,
) -> String {
    let func_count = functions.len();
    let file_count = files.len();

    // Identify entry points: functions with incoming edges from outside the community
    // and/or no incoming edges at all (roots)
    let member_set: HashSet<NodeIndex> = members.iter().copied().collect();
    let mut entry_points: Vec<String> = Vec::new();
    for &idx in members {
        let has_external_caller = graph
            .neighbors_directed(idx, petgraph::Direction::Incoming)
            .any(|n| !member_set.contains(&n));
        let has_no_callers = graph
            .neighbors_directed(idx, petgraph::Direction::Incoming)
            .count()
            == 0;
        if has_external_caller || has_no_callers {
            let name = &graph[idx].name;
            if !entry_points.contains(name) {
                entry_points.push(name.clone());
            }
        }
    }

    // Build a verb phrase from function names
    let action_words: Vec<String> = functions
        .iter()
        .filter_map(|name| {
            // Extract the leading verb/action word
            let parts: Vec<&str> = name.split('_').collect();
            if parts.is_empty() {
                return None;
            }
            let first = parts[0].to_lowercase();
            match first.as_str() {
                "handle" | "process" | "validate" | "check" | "send" | "receive" | "parse"
                | "build" | "create" | "delete" | "update" | "get" | "set" | "load" | "save"
                | "read" | "write" | "run" | "start" | "stop" | "init" | "detect" | "resolve"
                | "execute" | "evaluate" | "compute" | "transform" | "convert" | "render"
                | "dispatch" | "emit" | "listen" | "connect" | "disconnect" | "authenticate"
                | "authorize" | "intercept" | "index" | "search" | "query" | "fetch"
                | "serialize" | "deserialize" | "encode" | "decode" | "format" | "extract"
                | "inject" | "register" | "unregister" | "subscribe" | "publish" | "notify"
                | "schedule" | "cancel" | "retry" | "flush" | "sync" | "merge" | "split"
                | "filter" | "sort" | "aggregate" | "collect" | "generate" | "compile"
                | "walk" | "traverse" | "visit" | "inspect" | "monitor" | "track"
                | "log" | "record" | "measure" | "report" | "test" | "verify" | "assert"
                | "ensure" | "configure" | "setup" | "teardown" | "cleanup" | "reset"
                | "install" | "embed" | "ingest" | "snapshot" => Some(first),
                _ => None,
            }
        })
        .collect();

    // Deduplicate action words
    let mut unique_actions: Vec<String> = Vec::new();
    let mut seen_actions: HashSet<String> = HashSet::new();
    for action in &action_words {
        if seen_actions.insert(action.clone()) {
            unique_actions.push(action.clone());
        }
    }

    // Build description parts
    let mut desc_parts = Vec::new();

    // Extract "what kind of module" from function names by finding the most common noun
    let nouns: Vec<String> = functions
        .iter()
        .flat_map(|name| {
            name.split('_')
                .skip(1) // skip verb
                .map(|s| s.to_lowercase())
                .filter(|s| s.len() > 2)
                .collect::<Vec<_>>()
        })
        .collect();
    let mut noun_freq: HashMap<&str, usize> = HashMap::new();
    for noun in &nouns {
        *noun_freq.entry(noun.as_str()).or_insert(0) += 1;
    }
    let mut top_nouns: Vec<(&str, usize)> = noun_freq.into_iter().collect();
    top_nouns.sort_by(|a, b| b.1.cmp(&a.1));
    let domain_words: Vec<&str> = top_nouns.iter().take(3).map(|(w, _)| *w).collect();

    // Compose the first part: "X module (N functions in M files)"
    let module_label = if !domain_words.is_empty() {
        format!("{} module", domain_words.join("/"))
    } else {
        "module".to_string()
    };

    desc_parts.push(format!(
        "{} ({} functions in {} files)",
        capitalize(&module_label),
        func_count,
        file_count
    ));

    // Entry point
    desc_parts.push(format!("Entry point: {}", key_function));

    // Action summary
    if !unique_actions.is_empty() {
        let actions_str: Vec<String> = unique_actions
            .iter()
            .take(5)
            .map(|a| format!("{}s", a))
            .collect();
        let verbs = if !domain_words.is_empty() {
            format!(
                "Handles {} for {}",
                actions_str.join(", "),
                domain_words.join(", ")
            )
        } else {
            format!("Handles {}", actions_str.join(", "))
        };
        desc_parts.push(verbs);
    }

    desc_parts.join(". ")
}

/// Capitalize the first letter of a string.
fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_uppercase().to_string() + chars.as_str(),
    }
}

/// Save community summaries to ~/.savants/communities/{repo}.json
pub fn save_communities(repo: &str, communities: &[Community]) -> Result<(), String> {
    let dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".savants")
        .join("communities");
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir: {}", e))?;

    let path = dir.join(format!("{}.json", repo));
    let json = serde_json::to_string_pretty(communities)
        .map_err(|e| format!("serialize: {}", e))?;
    std::fs::write(&path, json).map_err(|e| format!("write: {}", e))?;
    Ok(())
}

/// Load cached community summaries from ~/.savants/communities/{repo}.json
pub fn load_communities(repo: &str) -> Result<Vec<Community>, String> {
    let path = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".savants")
        .join("communities")
        .join(format!("{}.json", repo));

    let data = std::fs::read_to_string(&path)
        .map_err(|_| format!("No communities for '{}'. Run 'savants up' first.", repo))?;
    serde_json::from_str(&data)
        .map_err(|e| format!("Corrupt communities file for '{}': {}", repo, e))
}

/// Load the code index for a repo and build the graph.
pub fn load_graph(repo: &str) -> Result<CodeGraph, String> {
    let path = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".savants")
        .join("code-index")
        .join(format!("{}.json", repo));

    let data = std::fs::read_to_string(&path).map_err(|_| {
        format!(
            "No local index for '{}'. Run 'savants up' first to index the codebase.",
            repo
        )
    })?;

    let pr: ParseResult = serde_json::from_str(&data)
        .map_err(|e| format!("Corrupt index for '{}': {}", repo, e))?;

    Ok(CodeGraph::from_parse_result(&pr))
}

#[cfg(test)]
mod path_direction_tests {
    //! `shortest_path` walked Outgoing AND Incoming, so it was undirected
    //! connectivity rather than a call path. Measured on pandas
    //! (docs/measurements/2026-10-28-pandas-eval.md): it returned
    //!
    //!     read_json -> ValueError -> fillna -> _try_convert_data
    //!
    //! where the real chain is read_json -> read -> _read_ujson ->
    //! _get_object_parser -> parse -> _try_convert_types ->
    //! _try_convert_data. Two defects compounded: a caller was treated as a
    //! step forward, and `callee_file` -- which the parser already computes
    //! -- was ignored, so `idxs[0]` picked whichever same-named function was
    //! listed first.

    use super::*;
    use crate::code_parser::{CallSite, EdgeConfidence as E, ParseResult, ParsedEntity};

    fn fun(name: &str, file: &str) -> ParsedEntity {
        ParsedEntity {
            kind: "function".into(),
            name: name.into(),
            file: file.into(),
            line: 1,
            end_line: 2,
            body: String::new(),
            params: vec![],
            import_source: String::new(),
            import_names: vec![],
        }
    }

    fn call(cf: &str, cn: &str, callee: &str, callee_file: Option<&str>, conf: E) -> CallSite {
        CallSite {
            caller_file: cf.into(),
            caller_name: cn.into(),
            callee_name: callee.into(),
            callee_file: callee_file.map(str::to_string),
            receiver: None,
            confidence: conf,
            line: 0,
        }
    }

    fn graph_of(entities: Vec<ParsedEntity>, call_sites: Vec<CallSite>) -> CodeGraph {
        CodeGraph::from_parse_result(&ParseResult {
            repo: "t".into(),
            files: 1,
            entities,
            call_sites,
            entry_points: vec![],
        })
    }

    #[test]
    fn a_caller_is_not_a_step_forward_in_a_call_path() {
        // b CALLS a. There is no path a -> b, and reporting one would tell a
        // reader that changing a reaches b, which is backwards.
        let g = graph_of(
            vec![fun("a", "f.rs"), fun("b", "f.rs")],
            vec![call("f.rs", "b", "a", Some("f.rs"), E::Resolved)],
        );
        let out = g.shortest_path("a", "b");
        assert!(
            out.contains("No path found"),
            "walked an incoming edge as a forward hop:\n{}",
            out
        );
        // ...and the forward direction still works.
        assert!(g.shortest_path("b", "a").contains("b -> a"));
    }

    #[test]
    fn the_no_path_answer_is_about_edges_not_about_the_program() {
        // At 12% resolution most real call chains are absent, so an
        // unqualified "no path" reads as "unrelated" and is usually wrong.
        let g = graph_of(vec![fun("a", "f.rs"), fun("b", "g.rs")], vec![]);
        let out = g.shortest_path("a", "b");
        assert!(out.contains("indexed edges"), "{}", out);
        assert!(out.contains("unresolved call"), "{}", out);
    }

    #[test]
    fn a_path_over_name_matched_edges_says_it_is_a_hypothesis() {
        let g = graph_of(
            vec![fun("a", "f.rs"), fun("b", "f.rs"), fun("c", "f.rs")],
            vec![
                call("f.rs", "a", "b", Some("f.rs"), E::Resolved),
                call("f.rs", "b", "c", None, E::External),
            ],
        );
        let out = g.shortest_path("a", "c");
        assert!(out.contains("a -> b -> c"), "{}", out);
        assert!(out.contains("1 of 2 hop(s) are name matches"), "{}", out);
        assert!(out.contains("HYPOTHESIS"), "{}", out);
    }

    #[test]
    fn a_fully_resolved_path_carries_no_warning() {
        let g = graph_of(
            vec![fun("a", "f.rs"), fun("b", "f.rs")],
            vec![call("f.rs", "a", "b", Some("f.rs"), E::Resolved)],
        );
        let out = g.shortest_path("a", "b");
        assert!(out.contains("a -> b"), "{}", out);
        assert!(!out.contains("HYPOTHESIS"), "a clean path must not be warned about:\n{}", out);
    }

    #[test]
    fn callee_file_picks_the_right_same_named_definition() {
        // Two functions named `helper`. The parser resolved the call to the
        // one in h2.rs; ignoring callee_file would wire it to h1.rs because
        // that is listed first -- the bare-name matching c22db38 removed
        // from the parser.
        let g = graph_of(
            vec![
                fun("caller", "c.rs"),
                fun("helper", "h1.rs"),
                fun("helper", "h2.rs"),
                fun("only_in_h2", "h2.rs"),
            ],
            vec![
                call("c.rs", "caller", "helper", Some("h2.rs"), E::Resolved),
                call("h2.rs", "helper", "only_in_h2", Some("h2.rs"), E::Resolved),
            ],
        );
        // Reachable only if `caller -> helper` landed on the h2 definition.
        let out = g.shortest_path("caller", "only_in_h2");
        assert!(
            out.contains("caller -> helper -> only_in_h2"),
            "callee_file was ignored, so the edge went to the wrong `helper`:\n{}",
            out
        );
        assert!(!out.contains("HYPOTHESIS"), "both hops are resolved:\n{}", out);
    }

    #[test]
    fn a_shared_edge_is_upgraded_to_resolved_not_downgraded() {
        // Two call sites, same endpoints, only one resolved. The stronger
        // claim is the true one -- the call IS resolvable.
        let g = graph_of(
            vec![fun("a", "f.rs"), fun("b", "f.rs")],
            vec![
                call("f.rs", "a", "b", None, E::External),
                call("f.rs", "a", "b", Some("f.rs"), E::Resolved),
            ],
        );
        let out = g.shortest_path("a", "b");
        assert!(!out.contains("HYPOTHESIS"), "resolution was downgraded:\n{}", out);
    }
}

#[cfg(test)]
mod test_file_detection_tests {
    //! `hotspots` ranked `assert_frame_equal` (5,520 callers) and
    //! `assert_series_equal` (3,575) as pandas' top architectural chokepoints
    //! (docs/measurements/2026-10-28-pandas-eval.md).
    //!
    //! The cause was not the ranking algorithm. `is_test_file` matched
    //! `/tests/` but not `/_testing/`, so pandas' test HELPER library passed
    //! the filter while every test file calling it was excluded -- the worst
    //! case, because the helper keeps its inflated in-degree and loses the
    //! context that explains it.

    use super::*;

    #[test]
    fn a_test_support_library_is_test_code() {
        // The exact path that produced the defect.
        assert!(is_test_file("pandas/_testing/asserters.py"));
        assert!(is_test_file("pandas/_testing/__init__.py"));
    }

    #[test]
    fn the_conventional_test_support_directories_are_covered() {
        for f in [
            "pandas/tests/frame/test_api.py",
            "app/testing/helpers.py",
            "lib/_test/util.go",
            "spec/support/matchers.rb",
            "pkg/testdata/sample.json",
            "src/fixtures/users.ts",
            "web/__mocks__/api.ts",
            "asv_bench/benchmarks/frame_methods.py",
            "conftest.py",
            "pandas/conftest.py",
        ] {
            assert!(is_test_file(f), "{f} was not classified as test code");
        }
    }

    #[test]
    fn production_code_is_not_swept_up_by_a_substring() {
        // The directory match is anchored on `/<name>/`, so a source path
        // that merely CONTAINS a test-ish word stays production code. A
        // substring check would have excluded all of these.
        for f in [
            "src/latest/api.rs",
            "pandas/core/frame.py",
            "app/contest/views.py",
            "lib/protest/mod.rs",
            "src/attestation/verify.rs",
            "pkg/specificity/rank.go",
        ] {
            assert!(!is_test_file(f), "{f} was wrongly classified as test code");
        }
    }

    #[test]
    fn a_file_named_like_a_test_is_test_code_wherever_it_sits() {
        assert!(is_test_file("pandas/core/test_helpers.py"));
        assert!(is_test_file("src/thing_test.go"));
        assert!(is_test_file("src/thing_test.rs"));
        assert!(is_test_file("web/App.test.tsx"));
        assert!(is_test_file("web/api.spec.ts"));
    }

}
