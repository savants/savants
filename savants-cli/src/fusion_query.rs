//! Fusion Query Engine (Phase 4) — combines vector similarity, graph traversal,
//! and temporal filtering into a single ranked result set.
//!
//! Instead of running 3 separate searches, `fused_search` produces one merged,
//! deduplicated, scored list that includes:
//! - Embedding cosine similarity
//! - Graph context (callers/callees)
//! - Git recency boost
//! - Community membership

use crate::code_parser::ParseResult;
use crate::embedding_store::EmbeddingStore;
use crate::embeddings::EmbeddingEngine;
use colored::*;
use std::collections::{HashMap, HashSet};

/// Input query for fused search.
pub struct FusionQuery {
    pub text: String,
    pub repo: String,
    pub max_results: usize,
    pub include_docs: bool,
    pub since: Option<String>, // temporal filter: "7d", "2w", "1m"
}

/// A single fused search result.
pub struct FusionResult {
    pub name: String,
    pub file: String,
    pub line: usize,
    pub kind: String,
    pub score: f32,
    pub snippet: String,
    pub graph_context: String,
    pub recency: Option<String>,
}

/// Returns a score multiplier for a file path.
/// Test/fixture/mock files get 0.5 (penalized but not filtered).
/// Source files get 1.0 (unchanged).
fn test_file_penalty(file: &str) -> f32 {
    let test_dirs = [
        "/__tests__/", "/__mocks__/", "/test/", "/tests/",
        "/fixtures/", "/mocks/", "/spec/", "/specs/",
    ];
    let test_patterns = [".test.", ".spec.", "_test.", "_spec."];
    let test_prefixes = ["test_"];

    for d in &test_dirs {
        if file.contains(d) { return 0.5; }
    }
    let filename = file.rsplit('/').next().unwrap_or(file);
    for p in &test_patterns {
        if filename.contains(p) { return 0.5; }
    }
    for p in &test_prefixes {
        if filename.starts_with(p) { return 0.5; }
    }
    1.0
}

/// Check if a file path exists relative to the repo root.
/// Prevents cross-project index leakage — results from other repos are filtered out.
fn file_exists_in_repo(file: &str, repo_path: &std::path::Path) -> bool {
    if file.is_empty() { return false; }
    repo_path.join(file).exists()
}

fn expand_query_terms(query: &str) -> String {
    let mut expanded = Vec::new();
    for word in query.split_whitespace() {
        let lower = word.to_lowercase();
        if let Some(full) = crate::semantic_search::abbreviation_expand(&lower) {
            expanded.push(full.to_string());
        } else {
            expanded.push(word.to_string());
        }
    }
    expanded.join(" ")
}

/// Run a fused search combining vectors + graph + temporal signals.
pub fn fused_search(query: &FusionQuery) -> Result<Vec<FusionResult>, String> {
    let repo = &query.repo;

    // Load required data
    let store = EmbeddingStore::load(repo)
        .map_err(|e| format!("No local index for '{}': {}", repo, e))?;
    let parse_result = load_parse_index(repo)?;
    let repo_path = std::env::current_dir().unwrap_or_default();

    // -- Phase 1: Vector search --
    let mut engine = EmbeddingEngine::new()
        .map_err(|e| format!("Embedding engine: {}", e))?;
    let expanded_query = expand_query_terms(&query.text);
    let query_emb = engine.embed_one(&expanded_query)
        .map_err(|e| format!("Embedding query: {}", e))?;

    // Grab more candidates than needed so we can re-rank
    let candidate_count = query.max_results * 3;
    let semantic_hits = store.search(&query_emb, candidate_count);

    // Also do name matching against the parse index
    let name_hits = name_match_candidates(&query.text, &parse_result, 20);

    // Body-content matching: find functions whose body contains query terms
    let body_hits = body_match_candidates(&query.text, &parse_result, 100, repo);

    // -- Phase 2: Build git recency cache (batch for all candidate files) --
    let mut candidate_files: HashSet<String> = HashSet::new();
    for (idx, _) in &semantic_hits {
        if let Some(entry) = store.entries.get(*idx) {
            candidate_files.insert(entry.file.clone());
        }
    }
    for (_, file, _, _) in &name_hits {
        candidate_files.insert(file.clone());
    }
    for (_, file, _, _, _, _, _) in &body_hits {
        candidate_files.insert(file.clone());
    }
    let recency_cache = build_recency_cache(&candidate_files, &repo_path);

    // -- Phase 3: Build graph context --
    let caller_counts = build_caller_counts(&parse_result);
    let max_callers = caller_counts.values().copied().max().unwrap_or(1) as f32;

    // Real PageRank, precomputed at index time (see CodeGraph::page_rank_scores/
    // save_pagerank in code_graph.rs -- called from `savants up`). Falls back to
    // raw fan-in (caller_counts) when a repo hasn't been re-indexed since this
    // cache was introduced, so older indices keep working rather than erroring.
    let pr_scores = crate::code_graph::CodeGraph::load_pagerank(repo);
    let centrality_of = |name: &str, file: &str| -> f32 {
        let key = format!("{}:{}", file, name);
        pr_scores.get(&key).map(|&pr| pr as f32).unwrap_or_else(|| {
            caller_counts.get(name).map(|&c| c as f32 / max_callers).unwrap_or(0.0)
        })
    };

    // Parse the --since filter into a cutoff
    let since_cutoff_days = query.since.as_ref().and_then(|s| parse_since_to_days(s));

    // Build callee text for body augmentation (helps large truncated functions)
    let mut fusion_callee_text: HashMap<(String, String), String> = HashMap::new();
    for cs in &parse_result.call_sites {
        let key = (cs.caller_name.clone(), cs.caller_file.clone());
        let tokens = tokenize_name(&cs.callee_name.to_lowercase()).join(" ");
        fusion_callee_text.entry(key).or_default().push_str(&format!(" {}", tokens));
    }

    // -- Phase 4: Merge and score --
    let mut seen: HashSet<String> = HashSet::new(); // dedup key: "file:name"
    let mut results: Vec<FusionResult> = Vec::new();

    // Process name-matched candidates first (they get a similarity floor of 0.8)
    for (name, file, line, name_score) in &name_hits {
        let key = format!("{}:{}", file, name);
        if !seen.insert(key) { continue; }

        let recency_info = recency_cache.get(file.as_str());
        let recency_boost = recency_info
            .map(|(days, _)| recency_score(*days))
            .unwrap_or(0.6);

        // Apply temporal filter
        if let Some(cutoff) = since_cutoff_days {
            if let Some((days, _)) = recency_info {
                if *days > cutoff { continue; }
            } else {
                continue; // no git info, skip when filtering
            }
        }

        let graph_centrality = centrality_of(name, file);
        // Cross-repo validation: skip results whose files don't exist in this repo
        if !file_exists_in_repo(file, &repo_path) { continue; }

        let similarity = name_score.max(0.80);
        let test_penalty = test_file_penalty(file);

        // Boost when a query word exactly equals the function name
        let query_lower = query.text.to_lowercase();
        let name_lower = name.to_lowercase();
        let exact_name_boost = if query_lower.split_whitespace().any(|w| w == name_lower) { 0.12 } else { 0.0 };

        // Token match boost: query word appears as an exact token in the function name
        let fn_name_tokens = tokenize_name(&name_lower);
        let token_match_boost = query_lower.split_whitespace()
            .filter(|w| w.len() >= 3 && fn_name_tokens.iter().any(|nt| words_similar(nt, w)))
            .count() as f32 * 0.12;

        // Body keyword bonus: name-matched functions that also have other query words in body+callees
        let body_keyword_bonus = if let Some(entity) = parse_result.entities.iter().find(|e| e.name == *name && e.file == *file) {
            let bkb_func_len = entity.end_line.saturating_sub(entity.line);
            let callees = if bkb_func_len > 100 {
                fusion_callee_text.get(&(name.clone(), file.clone()))
                    .map(|s| s.as_str()).unwrap_or("")
            } else { "" };
            let body = format!("{} {}", entity.body.to_lowercase(), callees);
            let non_name_query_words = query_lower.split_whitespace()
                .filter(|w| w.len() >= 3)
                .filter(|w| !fn_name_tokens.iter().any(|nt| words_similar(nt, w)))
                .filter(|w| contains_word(&body, w))
                .count();
            non_name_query_words as f32 * 0.06
        } else { 0.0 };

        // Penalize weak name matches whose only callers are test functions
        let test_caller_penalty = if *name_score < 0.5 {
            let callers: Vec<&str> = parse_result.call_sites.iter()
                .filter(|cs| cs.callee_name == *name)
                .map(|cs| cs.caller_name.as_str())
                .collect();
            if !callers.is_empty() && callers.iter().all(|c| c.starts_with("test_") || c.starts_with("Test")) {
                0.4
            } else { 1.0 }
        } else { 1.0 };
        let final_score = ((similarity * 0.6 + recency_boost * 0.2 + graph_centrality * 0.2) * test_penalty + exact_name_boost + token_match_boost + body_keyword_bonus) * test_caller_penalty;

        let graph_ctx = build_graph_context_for(name, file, &parse_result);
        let recency_label = recency_info.map(|(_, label)| label.clone());
        let snippet = get_snippet(name, file, *line, &parse_result, &repo_path);

        let kind = parse_result.entities.iter()
            .find(|e| e.name == *name && e.file == *file)
            .map(|e| e.kind.clone())
            .unwrap_or_else(|| "function".to_string());

        results.push(FusionResult {
            name: name.clone(),
            file: file.clone(),
            line: *line,
            kind,
            score: final_score,
            snippet,
            graph_context: graph_ctx,
            recency: recency_label,
        });
    }

    // Process body-matched candidates (similarity floor of 0.5)
    for (name, file, line, body_score, eff_score, err_density, has_exact_body) in &body_hits {
        let key = format!("{}:{}", file, name);
        if !seen.insert(key) { continue; }

        let recency_info = recency_cache.get(file.as_str());
        let recency_boost = recency_info
            .map(|(days, _)| recency_score(*days))
            .unwrap_or(0.6);

        if let Some(cutoff) = since_cutoff_days {
            if let Some((days, _)) = recency_info {
                if *days > cutoff { continue; }
            } else {
                continue;
            }
        }

        let graph_centrality = centrality_of(name, file);
        if !file_exists_in_repo(file, &repo_path) { continue; }

        let similarity = if *eff_score >= 0.8 && *has_exact_body { body_score.max(0.90) }
            else if *eff_score >= 0.8 { body_score.max(0.80) }
            else if *eff_score >= 0.6 && *has_exact_body { body_score.max(0.80) }
            else if *eff_score >= 0.6 { body_score.max(0.65) }
            else if *eff_score >= 0.4 { body_score.max(0.55) }
            else { body_score.max(0.5) };
        let test_penalty = test_file_penalty(file);
        // Coverage boost scaled by how many query terms appear in function name
        let query_lower = query.text.to_lowercase();
        let name_l = name.to_lowercase();
        let fn_name_tokens = tokenize_name(&name_l);
        let name_query_matches = query_lower.split_whitespace()
            .filter(|w| w.len() >= 3)
            .filter(|w| fn_name_tokens.iter().any(|nt| words_similar(nt, w)))
            .count();
        let query_word_count = query_lower.split_whitespace().filter(|w| w.len() >= 3).count();
        let syn_name_matches = if name_query_matches == 0 {
            let syn_map: &[(&str, &[&str])] = &[
                ("check", &["validate", "verify", "guard", "assert"]),
                ("safety", &["guard", "validate", "restrict", "policy"]),
                ("guard", &["validate", "check", "assert", "restrict", "safety"]),
                ("financial", &["payment", "money", "billing", "cost", "price"]),
                ("protection", &["guard", "validate", "verify", "sanitize", "safety"]),
                ("sensitive", &["secret", "credential", "token", "private", "guard"]),
                ("error", &["except", "raise", "traceback", "exception"]),
                ("approval", &["approve", "confirm", "reject", "accept", "delegation"]),
                ("workflow", &["pipeline", "transition", "delegate", "process", "stage"]),
            ];
            query_lower.split_whitespace()
                .filter(|w| w.len() >= 3)
                .filter(|w| {
                    syn_map.iter().any(|(key, syns)| *key == *w && syns.iter().any(|s| fn_name_tokens.iter().any(|nt| words_similar(nt, s))))
                })
                .count()
        } else { 0 };
        let coverage_boost = if *eff_score >= 0.6 && name_query_matches >= 2 { 1.15 }
            else if *eff_score >= 0.6 && (name_query_matches >= 1 || syn_name_matches >= 2) { 1.08 }
            else if *eff_score >= 0.6 && syn_name_matches >= 1 { 1.05 }
            else if *eff_score >= 0.6 { 1.03 }
            else if syn_name_matches >= 2 { 1.12 }
            else { 1.0 };
        let final_score = (similarity * 0.6 + recency_boost * 0.2 + graph_centrality * 0.2) * test_penalty * coverage_boost + err_density * 0.3;

        let graph_ctx = build_graph_context_for(name, file, &parse_result);
        let recency_label = recency_info.map(|(_, label)| label.clone());
        let snippet = get_snippet(name, file, *line, &parse_result, &repo_path);
        let kind = parse_result.entities.iter()
            .find(|e| e.name == *name && e.file == *file)
            .map(|e| e.kind.clone())
            .unwrap_or_else(|| "function".to_string());

        results.push(FusionResult {
            name: name.clone(),
            file: file.clone(),
            line: *line,
            kind,
            score: final_score,
            snippet,
            graph_context: graph_ctx,
            recency: recency_label,
        });
    }

    // Process semantic hits
    // Build body-overlap data for semantic validation
    let query_words_lower: Vec<String> = query.text.to_lowercase()
        .split_whitespace()
        .filter(|w| w.len() >= 3)
        .map(|s| s.to_string())
        .collect();
    let body_synonyms: std::collections::HashMap<&str, Vec<&str>> = [
        ("error", vec!["except", "raise", "traceback", "exception"]),
        ("crash", vec!["panic", "fatal", "abort", "except", "traceback"]),
        ("exception", vec!["except", "raise", "traceback", "error"]),
        ("handler", vec!["handle", "callback"]),
        ("approval", vec!["approve", "confirm", "reject", "accept", "deny", "delegation", "delegate", "propose"]),
        ("database", vec!["sqlite", "cursor", "connect", "insert", "select"]),
        ("initialization", vec!["init", "setup", "bootstrap"]),
        ("workflow", vec!["pipeline", "transition", "stage", "process", "delegation", "delegate"]),
        ("check", vec!["validate", "verify", "guard", "assert"]),
        ("safety", vec!["guard", "validate", "restrict", "policy"]),
        ("guard", vec!["validate", "check", "assert", "restrict", "safety"]),
        ("financial", vec!["payment", "money", "billing", "cost", "price", "invoice"]),
        ("sensitive", vec!["secret", "credential", "token", "private", "password", "pii", "guard", "sanitize", "restrict"]),
        ("protection", vec!["guard", "validate", "verify", "sanitize", "restrict", "secure", "guardrail", "guardrails", "safety"]),
        ("entry", vec!["main", "startup", "bootstrap", "entrypoint", "start", "init"]),
        ("data", vec!["pii", "payload", "datum", "information", "guard", "delegation"]),
        ("scanning", vec!["scan", "scrape", "crawl", "fetch", "poll"]),
        ("scan", vec!["scan", "scrape", "crawl", "fetch", "poll"]),
    ].into_iter().collect();

    for (idx, sim_score) in &semantic_hits {
        if *sim_score < 0.28 { continue; } // noise floor

        let entry = match store.entries.get(*idx) {
            Some(e) => e,
            None => continue,
        };

        let key = format!("{}:{}", entry.file, entry.name);

        let recency_info = recency_cache.get(entry.file.as_str());
        let recency_boost = recency_info
            .map(|(days, _)| recency_score(*days))
            .unwrap_or(0.6);

        // Apply temporal filter
        if let Some(cutoff) = since_cutoff_days {
            if let Some((days, _)) = recency_info {
                if *days > cutoff { continue; }
            } else {
                continue;
            }
        }

        // Cross-repo validation: skip results whose files don't exist in this repo
        if !file_exists_in_repo(&entry.file, &repo_path) { continue; }

        let graph_centrality = centrality_of(&entry.name, &entry.file);
        let test_penalty = test_file_penalty(&entry.file);

        // Semantic validation: penalize high-embedding results with no query keyword overlap
        let (body_overlap, sem_direct_overlap, sem_overlap_count) = if !query_words_lower.is_empty() {
            let entity_body = parse_result.entities.iter()
                .find(|e| e.name == entry.name && e.file == entry.file)
                .map(|e| e.body.to_lowercase())
                .unwrap_or_default();
            let sem_func_len = parse_result.entities.iter()
                .find(|e| e.name == entry.name && e.file == entry.file)
                .map(|e| e.end_line.saturating_sub(e.line))
                .unwrap_or(0);
            let sem_callees = if sem_func_len > 100 {
                fusion_callee_text.get(&(entry.name.clone(), entry.file.clone()))
                    .map(|s| s.as_str()).unwrap_or("")
            } else { "" };
            let body = format!("{} {}", entity_body, sem_callees);
            let name_l = entry.name.to_lowercase();
            let name_tokens = tokenize_name(&name_l);
            let mut overlap_count = 0_usize;
            let mut direct_overlap = 0_usize;
            let mut sem_claimed: std::collections::HashSet<String> = std::collections::HashSet::new();
            for qw in &query_words_lower {
                if contains_word(&body, qw.as_str()) || name_tokens.iter().any(|nt| words_similar(nt, qw)) {
                    overlap_count += 1;
                    direct_overlap += 1;
                    sem_claimed.insert(qw.clone());
                } else if let Some(syns) = body_synonyms.get(qw.as_str()) {
                    let mut found_unclaimed = false;
                    let mut found_any = false;
                    for s in syns {
                        if contains_word(&body, s) || name_tokens.iter().any(|nt| words_similar(nt, s)) {
                            found_any = true;
                            if !sem_claimed.contains(*s) {
                                sem_claimed.insert(s.to_string());
                                found_unclaimed = true;
                                break;
                            }
                        }
                    }
                    if found_unclaimed {
                        overlap_count += 1;
                    } else if found_any {
                        // Weak match: synonym already claimed by another query word
                    }
                }
            }
            (overlap_count as f32 / query_words_lower.len() as f32, direct_overlap, overlap_count)
        } else { (1.0, 1, 1) };
        let name_l = entry.name.to_lowercase();
        let name_tokens = tokenize_name(&name_l);
        let name_has_query_term = query_words_lower.iter().any(|qw| {
            name_tokens.iter().any(|nt| words_similar(nt, qw)) ||
            body_synonyms.get(qw.as_str()).map_or(false, |syns| syns.iter().any(|s| name_tokens.iter().any(|nt| words_similar(nt, s))))
        });
        let synonym_only_overlap = sem_direct_overlap == 0 && sem_overlap_count > 0;
        let validation_factor = if body_overlap < 0.01 { 0.30 }
            else if body_overlap < 0.34 { 0.65 }
            else if name_has_query_term { 1.0 }
            else if synonym_only_overlap { 0.70 }
            else { 0.85 };

        let final_score = (sim_score * 0.6 + recency_boost * 0.2 + graph_centrality * 0.2) * test_penalty * validation_factor;

        // Allow upgrading score of already-seen results (weak body match shouldn't block better semantic)
        if seen.contains(&key) {
            if let Some(existing) = results.iter_mut().find(|r| r.file == entry.file && r.name == entry.name) {
                if final_score > existing.score {
                    existing.score = final_score;
                }
            }
            continue;
        }
        seen.insert(key);

        let graph_ctx = build_graph_context_for(&entry.name, &entry.file, &parse_result);
        let recency_label = recency_info.map(|(_, label)| label.clone());
        let snippet = get_snippet(&entry.name, &entry.file, entry.line as usize, &parse_result, &repo_path);

        let kind = match entry.kind {
            1 => "class".to_string(),
            2 => "interface".to_string(),
            _ => "function".to_string(),
        };

        results.push(FusionResult {
            name: entry.name.clone(),
            file: entry.file.clone(),
            line: entry.line as usize,
            kind,
            score: final_score,
            snippet,
            graph_context: graph_ctx,
            recency: recency_label,
        });
    }

    // -- Phase 5: Include doc results if requested --
    if query.include_docs {
        let doc_store_name = format!("{}-docs", repo);
        if EmbeddingStore::exists(&doc_store_name) {
            if let Ok(doc_store) = EmbeddingStore::load(&doc_store_name) {
                let doc_hits = doc_store.search(&query_emb, 5);
                for (idx, sim_score) in &doc_hits {
                    if *sim_score < 0.20 { continue; } // Lower threshold for docs (cross-domain embeddings)
                    if let Some(entry) = doc_store.entries.get(*idx) {
                        let key = format!("doc:{}:{}", entry.file, entry.name);
                        if !seen.insert(key) { continue; }

                        let final_score = (sim_score * 0.6 + 0.5 * 0.2) * 0.5; // docs penalized vs code results
                        results.push(FusionResult {
                            name: entry.name.clone(),
                            file: entry.file.clone(),
                            line: entry.line as usize,
                            kind: "doc_section".to_string(),
                            score: final_score,
                            snippet: String::new(),
                            graph_context: String::new(),
                            recency: None,
                        });
                    }
                }
            }
        }
    }

    // Sort by final score descending; break ties by body keyword relevance, then callers
    let caller_counts_for_sort = build_caller_counts(&parse_result);
    // Pre-compute body keyword overlap for tie-breaking
    let body_relevance: HashMap<String, usize> = results.iter().map(|r| {
        let body = parse_result.entities.iter()
            .find(|e| e.name == r.name && e.file == r.file)
            .map(|e| e.body.to_lowercase())
            .unwrap_or_default();
        let name_l = r.name.to_lowercase();
        let nts = tokenize_name(&name_l);
        let mut count = 0_usize;
        for qw in &query_words_lower {
            if contains_word(&body, qw.as_str()) || nts.iter().any(|nt| words_similar(nt, qw)) { count += 2; }
            else if let Some(syns) = body_synonyms.get(qw.as_str()) {
                if syns.iter().any(|s| contains_word(&body, s) || nts.iter().any(|nt| words_similar(nt, s))) { count += 1; }
            }
        }
        (format!("{}:{}", r.file, r.name), count)
    }).collect();
    // Bake tie-breakers into score to ensure total ordering
    for r in results.iter_mut() {
        let body_rel = body_relevance.get(&format!("{}:{}", r.file, r.name)).copied().unwrap_or(0);
        let callers = caller_counts_for_sort.get(r.name.as_str()).copied().unwrap_or(0);
        r.score += (body_rel as f32).min(6.0) * 0.005 + (callers as f32).min(100.0) * 0.000009;
        r.score = r.score.min(1.0);
    }
    results.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    // Remove savants internals and results with very low final scores
    results.retain(|r| r.score >= 0.20 && !crate::code_graph::is_savants_internal_pub(&r.file));

    // Dedup same-named functions across files — keep version from the most important file
    {
        let file_entity_counts: HashMap<&str, usize> = {
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for e in &parse_result.entities {
                *counts.entry(e.file.as_str()).or_insert(0) += 1;
            }
            counts
        };

        let mut best_idx_by_name: HashMap<String, usize> = HashMap::new();
        for (i, r) in results.iter().enumerate() {
            if r.kind == "doc_section" { continue; }
            match best_idx_by_name.get(&r.name) {
                None => { best_idx_by_name.insert(r.name.clone(), i); }
                Some(&prev_i) => {
                    let prev_importance = file_entity_counts.get(results[prev_i].file.as_str()).copied().unwrap_or(0);
                    let this_importance = file_entity_counts.get(r.file.as_str()).copied().unwrap_or(0);
                    if this_importance > prev_importance {
                        best_idx_by_name.insert(r.name.clone(), i);
                    }
                }
            }
        }
        let keep_pairs: HashSet<(String, String)> = best_idx_by_name.values()
            .map(|&i| (results[i].name.clone(), results[i].file.clone()))
            .collect();
        let mut seen_names: HashSet<String> = HashSet::new();
        results.retain(|r| {
            if r.kind == "doc_section" { return true; }
            if seen_names.contains(&r.name) { return false; }
            if keep_pairs.contains(&(r.name.clone(), r.file.clone())) {
                seen_names.insert(r.name.clone());
                return true;
            }
            false
        });
    }

    // Cross-encoder reranking: the heuristic scoring above -- embedding
    // cosine similarity pooled into one query vector, plus name/body
    // matching -- can be fooled by long compound queries where a single
    // generic word dominates the pooled vector (see the name-match
    // rescue-clause fix above this function for a narrower, separate cause
    // of the same symptom). Rerank only the current top candidates --
    // cross-encoder inference is per-(query,candidate)-pair, not amortized
    // the way embedding the query once is -- scoring each pair jointly
    // instead of comparing independent vectors. Only worth the extra model
    // load for genuinely multi-word queries; a 1-2 word query has nothing
    // for a cross-encoder to disambiguate that the heuristics don't already
    // capture.
    const RERANK_TOP_K: usize = 20;
    if results.len() > 1 && query.text.split_whitespace().count() >= 3 {
        let rerank_count = results.len().min(RERANK_TOP_K);
        let documents: Vec<String> = results[..rerank_count].iter()
            .map(|r| format!("{} {} {}", r.name, r.file, r.snippet))
            .collect();
        if let Ok(mut reranker) = crate::reranking::Reranker::new() {
            if let Ok(rerank_results) = reranker.rerank(&query.text, &documents) {
                for (idx, raw_score) in rerank_results {
                    if let Some(r) = results.get_mut(idx) {
                        // Sigmoid-normalize: cross-encoder scores from this
                        // model family are raw logits, not already bounded
                        // to 0..1 like the rest of this function's scores.
                        let normalized = 1.0 / (1.0 + (-raw_score).exp());
                        r.score = r.score * 0.5 + normalized * 0.5;
                    }
                }
                // Re-sort the FULL list, not just the reranked slice -- a
                // reranked candidate can now score below an unreranked one
                // that was originally just outside the top-K.
                results.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
            }
        }
    }

    // Error-query reranking: for error-related queries, rerank by error
    // keyword density to surface dedicated error handlers over incidental try/except
    let error_qw_count = query_words_lower.iter()
        .filter(|w| matches!(w.as_str(), "error" | "crash" | "exception" | "except" | "traceback" | "raise" | "fail"))
        .count();
    if !query_words_lower.is_empty() && error_qw_count >= query_words_lower.len() / 2 + 1 {
        for r in results.iter_mut() {
            if let Some(entity) = parse_result.entities.iter().find(|e| e.name == r.name && e.file == r.file) {
                let body_lower = entity.body.to_lowercase();
                let func_lines = entity.end_line.saturating_sub(entity.line).max(1) as f32;
                let kws = ["except", "raise", "error", "traceback", "fail"];
                let count: usize = kws.iter().map(|k| body_lower.matches(k).count()).sum();
                let density = count as f32 / func_lines;
                let relevance = (count as f32 * density).min(3.0) / 3.0;
                r.score *= 0.65 + relevance * 0.35;
            }
        }
        results.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    }

    results.truncate(query.max_results);

    // Score gap cutoff: suppress low-confidence tail results
    if results.len() >= 3 {
        let top_score = results[0].score;
        results.retain(|r| r.score >= top_score * 0.55);
    }

    Ok(results)
}

/// Format fused results for terminal display.
pub fn format_results(query_text: &str, results: &[FusionResult]) -> String {
    if results.is_empty() {
        return format!("No results for '{}'", query_text);
    }

    let mut lines = vec![format!("=== Results for '{}' ===", query_text)];
    lines.push(String::new());

    for r in results {
        // Score + name + location + kind
        lines.push(format!(
            "  {:.2}  {:<24} {}:{}  {}",
            r.score,
            r.name.cyan().to_string(),
            r.file,
            r.line,
            r.kind.dimmed().to_string(),
        ));

        // Snippet
        if !r.snippet.is_empty() {
            let preview: String = r.snippet.chars().take(80).collect();
            lines.push(format!("        \"{}\"", preview));
        }

        // Graph context
        if !r.graph_context.is_empty() {
            lines.push(format!("        {}", r.graph_context));
        }

        // Recency
        if let Some(ref rec) = r.recency {
            lines.push(format!("        Modified: {}", rec));
        }

        lines.push(String::new());
    }

    lines.join("\n")
}

// ---- Internal helpers ----

/// Load the cached parse result from disk.
fn load_parse_index(repo: &str) -> Result<ParseResult, String> {
    let path = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".savants")
        .join("code-index")
        .join(format!("{}.json", repo));
    let data = std::fs::read_to_string(&path)
        .map_err(|_| format!("No code index for '{}'. Run 'savants up' first.", repo))?;
    serde_json::from_str(&data)
        .map_err(|e| format!("Corrupt index for '{}': {}", repo, e))
}

/// Name-match candidates: tokenize query and match against entity names.
/// Returns (name, file, line, score).
fn name_match_candidates(query: &str, pr: &ParseResult, limit: usize) -> Vec<(String, String, usize, f32)> {
    let query_lower = query.to_lowercase();
    let query_words: Vec<String> = query_lower.split_whitespace()
        .flat_map(|w| {
            let mut v = vec![w.to_string()];
            if let Some(full) = crate::semantic_search::abbreviation_expand(w) {
                v.push(full.to_string());
            }
            v
        })
        .filter(|w| w.len() >= 3)
        .collect();
    if query_words.is_empty() { return vec![]; }

    let mut hits: Vec<(String, String, usize, f32)> = Vec::new();

    for entity in &pr.entities {
        if entity.kind == "import" { continue; }
        if entity.name.len() <= 1 { continue; }

        let name_lower = entity.name.to_lowercase();
        let name_tokens = tokenize_name(&name_lower);
        let expanded_tokens: Vec<String> = name_tokens.iter()
            .flat_map(|t| {
                let mut v = vec![t.clone()];
                if let Some(full) = crate::semantic_search::abbreviation_expand(t) {
                    v.push(full.to_string());
                }
                v
            }).collect();

        let name_synonyms: std::collections::HashMap<&str, Vec<&str>> = [
            ("handler", vec!["handle", "callback"]),
            ("error", vec!["except", "crash", "fail", "panic"]),
            ("crash", vec!["error", "except", "fail", "panic", "fatal"]),
            ("exception", vec!["except", "error", "raise", "fail"]),
            ("database", vec!["db", "sqlite", "sql", "connect"]),
            ("initialization", vec!["init", "setup", "bootstrap"]),
            ("approval", vec!["approve", "accept", "deny", "reject", "delegation", "delegate", "propose"]),
            ("workflow", vec!["pipeline", "transition", "stage", "process", "delegation", "delegate"]),
            ("safety", vec!["guard", "validate", "restrict", "check"]),
            ("guard", vec!["validate", "check", "assert", "restrict"]),
            ("check", vec!["verify", "validate", "guard", "inspect", "audit"]),
            ("financial", vec!["payment", "money", "billing", "cost", "price"]),
            ("sensitive", vec!["secret", "credential", "token", "private", "pii", "guard", "sanitize"]),
            ("protection", vec!["guard", "validate", "verify", "sanitize", "secure", "guardrail", "guardrails", "safety"]),
            ("entry", vec!["main", "startup", "bootstrap", "entrypoint", "start"]),
            ("data", vec!["pii", "payload", "datum", "information", "guard", "delegation"]),
            ("scanning", vec!["scan", "scrape", "crawl", "fetch", "poll"]),
            ("scan", vec!["scan", "scrape", "crawl", "fetch", "poll"]),
        ].into_iter().collect();

        let mut match_count = 0;
        let mut synonym_match_count = 0;
        let mut claimed_tokens: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let mut direct_matched_qwords: std::collections::HashSet<usize> = std::collections::HashSet::new();
        // Pass 1: direct matches get priority on claiming name tokens
        for (qi, qw) in query_words.iter().enumerate() {
            for (ti, nt) in expanded_tokens.iter().enumerate() {
                if !claimed_tokens.contains(&ti) && words_similar(nt, qw) {
                    match_count += 1;
                    claimed_tokens.insert(ti);
                    direct_matched_qwords.insert(qi);
                    break;
                }
            }
        }
        // Pass 2: synonym matches only for unmatched query words, only unclaimed tokens
        for (qi, qw) in query_words.iter().enumerate() {
            if direct_matched_qwords.contains(&qi) { continue; }
            if let Some(syns) = name_synonyms.get(qw.as_str()) {
                for (ti, nt) in expanded_tokens.iter().enumerate() {
                    if !claimed_tokens.contains(&ti) && syns.iter().any(|s| words_similar(nt, s)) {
                        synonym_match_count += 1;
                        claimed_tokens.insert(ti);
                        break;
                    }
                }
            }
        }

        let total_matches = match_count as f32 + synonym_match_count as f32 * 0.6;
        let mut ratio = total_matches / query_words.len() as f32;

        // Boost exact name matches (query word IS the function name)
        if query_words.iter().any(|qw| qw == &name_lower) {
            ratio = ratio.max(0.95);
        }

        // Boost structural entry points when query mentions "entry", "main", "start"
        let is_entry_query = query_words.iter().any(|w| matches!(w.as_str(), "entry" | "main" | "start" | "startup" | "init" | "entrypoint"));
        if is_entry_query && matches!(name_lower.as_str(), "main" | "app" | "run" | "start" | "init" | "setup" | "bootstrap") {
            ratio = ratio.max(0.9);
        }

        let total_match_count = match_count + synonym_match_count;
        // The two short-name "rescue" clauses below exist because `ratio`
        // (matches / query_words.len()) unfairly punishes a perfect match
        // against a short function name once the query has many words --
        // e.g. a query naming 5 distinct symbols can only ever score
        // 1/5=0.2 against a 1-token function name even on an exact match.
        // But that same forgiveness lets a LONG, specific technical query
        // "rescue" a single coincidental word match against some unrelated
        // short-named function (e.g. "draw" matching RenderingServerDefault
        // ::draw inside an 8-word query about a completely different draw
        // call) -- and fused_search then floors any name-hit's similarity
        // to 0.80 regardless of how weak the underlying ratio was, so that
        // coincidence can outrank the actual semantically relevant result.
        // Gate the rescues by query length: a short, precise query naming
        // 1-3 things genuinely benefits from short-name forgiveness; a long
        // compound query naming many things is exactly where a stray shared
        // word is most likely to be coincidence, not intent.
        if total_match_count > 0 && (
            ratio >= 0.34
            || (match_count >= 1 && expanded_tokens.len() <= 2 && query_words.len() <= 3)
            || (total_match_count >= 2 && expanded_tokens.len() <= 4 && query_words.len() <= 6)
        ) {
            hits.push((entity.name.clone(), entity.file.clone(), entity.line, ratio));
        }
    }

    hits.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal)
        .then(a.0.len().cmp(&b.0.len())));
    hits.truncate(limit);
    hits
}

/// Body-content matching: find functions whose body contains query terms.
/// Lower confidence than name matching — used to catch "sqlite" in `sqlite3.connect()`.
fn body_match_candidates(query: &str, pr: &ParseResult, limit: usize, repo: &str) -> Vec<(String, String, usize, f32, f32, f32, bool)> {
    let query_lower = query.to_lowercase();
    let query_words: Vec<&str> = query_lower.split_whitespace()
        .filter(|w| w.len() >= 3)
        .collect();
    if query_words.is_empty() { return vec![]; }

    let synonyms: std::collections::HashMap<&str, Vec<&str>> = [
        ("error", vec!["except", "raise", "traceback", "exception", "error"]),
        ("crash", vec!["panic", "fatal", "abort", "crash", "except"]),
        ("exception", vec!["except", "raise", "traceback", "error", "exception"]),
        ("guard", vec!["guard", "validate", "check", "assert", "restrict"]),
        ("safety", vec!["guard", "validate", "restrict", "policy", "safety"]),
        ("auth", vec!["auth", "login", "token", "credential", "permission"]),
        ("database", vec!["db", "sqlite", "sql", "connect", "cursor"]),
        ("config", vec!["config", "setting", "env", "environ", "option"]),
        ("test", vec!["test", "assert", "expect", "mock", "fixture"]),
        ("send", vec!["send", "post", "emit", "dispatch", "notify"]),
        ("receive", vec!["receive", "recv", "listen", "poll", "fetch"]),
        ("approval", vec!["approve", "approval", "confirm", "reject", "accept", "deny", "delegation", "delegate", "propose"]),
        ("workflow", vec!["workflow", "pipeline", "step", "stage", "transition", "delegation", "delegate"]),
        ("check", vec!["check", "validate", "verify", "guard", "assert"]),
        ("handler", vec!["handle", "callback"]),
        ("initialization", vec!["init", "setup", "bootstrap"]),
        ("financial", vec!["payment", "money", "billing", "cost", "price", "invoice"]),
        ("sensitive", vec!["secret", "credential", "token", "private", "password", "pii", "guard", "sanitize", "restrict"]),
        ("protection", vec!["guard", "validate", "verify", "sanitize", "restrict", "secure", "guardrail", "guardrails", "safety"]),
        ("entry", vec!["main", "startup", "bootstrap", "entrypoint", "start", "init"]),
        ("data", vec!["pii", "payload", "datum", "information", "guard", "delegation"]),
        ("scanning", vec!["scan", "scrape", "crawl", "fetch", "poll"]),
        ("scan", vec!["scan", "scrape", "crawl", "fetch", "poll"]),
    ].into_iter().collect();

    // Query redundancy: detect when multiple query words map to the same synonyms
    let query_redundancy = if query_words.len() >= 2 {
        let mut all_targets: Vec<std::collections::HashSet<&str>> = Vec::new();
        for qw in &query_words {
            let mut targets: std::collections::HashSet<&str> = std::collections::HashSet::new();
            targets.insert(qw);
            if let Some(syns) = synonyms.get(qw) {
                for s in syns { targets.insert(s); }
            }
            all_targets.push(targets);
        }
        let mut overlap_pairs = 0_usize;
        let total_pairs = all_targets.len() * (all_targets.len() - 1) / 2;
        for i in 0..all_targets.len() {
            for j in (i+1)..all_targets.len() {
                let shared = all_targets[i].intersection(&all_targets[j]).count();
                let min_size = all_targets[i].len().min(all_targets[j].len());
                if min_size > 0 && shared * 100 / min_size >= 40 {
                    overlap_pairs += 1;
                }
            }
        }
        if total_pairs > 0 { overlap_pairs as f32 / total_pairs as f32 } else { 0.0 }
    } else { 0.0 };

    let caller_counts = build_caller_counts(pr);
    let max_callers = caller_counts.values().copied().max().unwrap_or(1) as f32;
    let pr_scores = crate::code_graph::CodeGraph::load_pagerank(repo);
    let centrality_of = |name: &str, file: &str| -> f32 {
        let key = format!("{}:{}", file, name);
        pr_scores.get(&key).map(|&pr| pr as f32).unwrap_or_else(|| {
            caller_counts.get(name).map(|&c| c as f32 / max_callers).unwrap_or(0.0)
        })
    };

    // Build callee lookup: (caller_name, caller_file) → [callee_names as space-separated tokens]
    let mut callee_text: std::collections::HashMap<(String, String), String> = std::collections::HashMap::new();
    for cs in &pr.call_sites {
        let key = (cs.caller_name.clone(), cs.caller_file.clone());
        let tokens = tokenize_name(&cs.callee_name.to_lowercase()).join(" ");
        callee_text.entry(key).or_default().push_str(&format!(" {}", tokens));
    }

    let mut hits: Vec<(String, String, usize, f32, f32, f32, bool)> = Vec::new();

    for entity in &pr.entities {
        if entity.kind != "function" || entity.body.is_empty() { continue; }
        let func_len = entity.end_line.saturating_sub(entity.line);
        let callees = if func_len > 100 {
            callee_text.get(&(entity.name.clone(), entity.file.clone()))
                .map(|s| s.as_str()).unwrap_or("")
        } else { "" };
        let body_lower = format!("{} {}", entity.body.to_lowercase(), callees);
        let name_lower = entity.name.to_lowercase();
        let name_tokens: Vec<String> = tokenize_name(&name_lower);
        let mut direct_matches = 0.0_f32;
        let mut direct_match_count = 0_usize;
        let mut exact_body_count = 0_usize;
        let mut synonym_match_count = 0_usize;
        let mut weak_synonym_count = 0_usize;
        let mut claimed_terms: std::collections::HashSet<String> = std::collections::HashSet::new();
        let body_words: Vec<&str> = body_lower.split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|w| w.len() >= 3).collect();
        for qw in &query_words {
            if contains_word(&body_lower, qw) || name_tokens.iter().any(|nt| words_similar(nt, qw)) {
                direct_matches += 1.0;
                direct_match_count += 1;
                exact_body_count += 1;
                claimed_terms.insert(qw.to_string());
            } else if qw.len() >= 4 && body_words.iter().any(|bw| words_similar(bw, qw)) {
                direct_matches += 0.9;
                direct_match_count += 1;
                claimed_terms.insert(qw.to_string());
            } else if let Some(syns) = synonyms.get(qw) {
                let mut found_unclaimed = false;
                let mut found_any = false;
                for s in syns {
                    if contains_word(&body_lower, s) || name_tokens.iter().any(|nt| words_similar(nt, s)) {
                        found_any = true;
                        if !claimed_terms.contains(*s) {
                            synonym_match_count += 1;
                            claimed_terms.insert(s.to_string());
                            found_unclaimed = true;
                            break;
                        }
                    }
                }
                if found_any && !found_unclaimed {
                    weak_synonym_count += 1;
                }
            }
        }
        let synonym_credit = synonym_match_count as f32 * 0.6 + weak_synonym_count as f32 * 0.15;
        let effective_score = (direct_matches + synonym_credit) / query_words.len() as f32;
        let effective_score = if direct_matches < 0.5 && synonym_match_count > 0 {
            effective_score.min(0.55)
        } else { effective_score };
        if effective_score < 0.25 { continue; }

        let name_bonus: f32 = query_words.iter()
            .filter(|qw| name_tokens.iter().any(|nt| words_similar(nt, qw)))
            .count() as f32 * 0.15;

        // Synonym name bonus: query word's synonym appears in function name
        let syn_name_bonus: f32 = query_words.iter()
            .filter(|qw| {
                if name_tokens.iter().any(|nt| words_similar(nt, qw)) { return false; }
                if let Some(syns) = synonyms.get(*qw) {
                    syns.iter().any(|s| name_tokens.iter().any(|nt| words_similar(nt, s)))
                } else { false }
            })
            .count() as f32 * 0.10;

        // Density bonus: count direct query word occurrences in body (word-boundary aware)
        // When function name has no synonym relevance to query, cap synonym density
        // at 1 per query word to avoid inflating density when a function incidentally
        // uses many related terms (e.g. sqlite3, cursor, connect for "database")
        let mut term_count = 0_usize;
        for qw in &query_words {
            term_count += body_lower.matches(qw).count();
            if let Some(syns) = synonyms.get(qw) {
                if syn_name_bonus < 0.01 {
                    if syns.iter().any(|s| contains_word(&body_lower, s)) { term_count += 1; }
                } else {
                    for s in syns {
                        if contains_word(&body_lower, s) { term_count += 1; }
                    }
                }
            }
        }
        let func_lines = entity.end_line.saturating_sub(entity.line).max(1) as f32;
        let raw_density = (term_count as f32 / func_lines * 10.0).min(0.3);
        let density = raw_density * (if query_redundancy > 0.5 { 0.5 } else { 1.0 });

        let centrality = centrality_of(&entity.name, &entity.file);
        // Size penalty only for large functions with weak keyword matches
        let size_factor = if effective_score >= 0.5 { 1.0 }
            else if func_lines > 200.0 { 0.7 } else if func_lines > 100.0 { 0.85 } else { 1.0 };
        // Full coverage bonus: all query words matched — requires at least one direct match
        // Dampened when query words are highly redundant (synonyms of each other)
        let coverage_words = direct_match_count + synonym_match_count;
        let redundancy_dampen = if query_redundancy > 0.5 { 0.3 } else if query_redundancy > 0.3 { 0.6 } else { 1.0 };
        let full_coverage_bonus = if query_words.len() >= 2 && coverage_words >= query_words.len() && (direct_match_count >= 1 || synonym_match_count >= 2) { 0.15 * redundancy_dampen } else { 0.0 };
        // Small-function precision bonus: short functions with high coverage are more likely
        // to be dedicated to the queried concept — dampened by redundancy
        let precision_bonus = if func_lines <= 50.0 && effective_score >= 0.6 { 0.08 * redundancy_dampen } else { 0.0 };
        // Error-handling density: for error-related queries, count error keyword
        // frequency to differentiate dedicated handlers from incidental try/except
        let error_query_words = query_words.iter()
            .filter(|w| matches!(**w, "error" | "crash" | "exception" | "except" | "traceback" | "raise" | "fail"))
            .count();
        let error_density_bonus = if error_query_words >= query_words.len() / 2 + 1 {
            let kws = ["except", "raise", "error", "traceback", "fail", "retry", "retries", "max_retries"];
            let unique_count = kws.iter().filter(|k| body_lower.contains(*k)).count();
            (unique_count as f32 * 0.04).min(0.30)
        } else {
            0.0
        };
        let synonym_only_factor = if direct_matches < 0.5 && synonym_match_count > 0 && name_bonus < 0.01 && syn_name_bonus < 0.01 { 0.70 } else { 1.0 };
        let exact_body_factor = if exact_body_count == 0 && name_bonus < 0.01 && syn_name_bonus < 0.01 { 0.85 } else { 1.0 };
        let score = (effective_score * 0.45 + centrality * 0.1 + name_bonus + syn_name_bonus + density + full_coverage_bonus + precision_bonus) * size_factor * synonym_only_factor * exact_body_factor;
        let has_exact_body = exact_body_count > 0;
        hits.push((entity.name.clone(), entity.file.clone(), entity.line, score, effective_score, error_density_bonus, has_exact_body));
    }

    hits.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
    hits.truncate(limit);
    hits
}

/// Tokenize camelCase/snake_case into words.
fn tokenize_name(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in name.chars() {
        if ch == '_' || ch == '-' {
            if !current.is_empty() {
                tokens.push(current.to_lowercase());
                current.clear();
            }
        } else if ch.is_uppercase() && !current.is_empty() {
            tokens.push(current.to_lowercase());
            current.clear();
            current.push(ch);
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current.to_lowercase());
    }
    tokens
}

/// Check if `text` contains `word` as a standalone word (not as a substring of another word).
/// Word boundaries are non-alphanumeric/underscore characters or start/end of string.
fn contains_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let word_bytes = word.as_bytes();
    let wlen = word_bytes.len();
    if wlen == 0 || wlen > bytes.len() { return false; }
    for i in 0..=(bytes.len() - wlen) {
        if &bytes[i..i + wlen] == word_bytes {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let after_ok = i + wlen == bytes.len() || !bytes[i + wlen].is_ascii_alphanumeric();
            if before_ok && after_ok { return true; }
        }
    }
    false
}

/// Check if two words are similar (exact, substring, stem, or inflection).
fn words_similar(a: &str, b: &str) -> bool {
    if a == b { return true; }
    if !a.is_ascii() || !b.is_ascii() { return false; }
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    // Substring match only if the shorter word is at least 72% the length of the longer
    if shorter.len() * 100 / longer.len().max(1) >= 72 && (a.contains(b) || b.contains(a)) {
        return true;
    }
    // Inflectional match: shorter is prefix of longer, suffix is common inflection
    if shorter.len() >= 3 && longer.starts_with(shorter) {
        let suffix = &longer[shorter.len()..];
        if matches!(suffix, "s" | "ed" | "er" | "ers" | "es" | "ing" | "tion" | "ation" | "ication" | "ment" | "ness" | "able" | "ible" | "ly" | "ful" | "ous" | "ive" | "al") {
            return true;
        }
        // Handle doubled consonant before suffix (scan→scanning, run→running)
        if suffix.len() >= 2 {
            let first = suffix.as_bytes()[0];
            let rest = &suffix[1..];
            if shorter.as_bytes().last() == Some(&first) && matches!(rest, "ing" | "ed" | "er" | "ers" | "able") {
                return true;
            }
        }
    }
    // Handle y→i alternation (verify→verification, classify→classification)
    if shorter.len() >= 4 && shorter.ends_with('y') && longer.starts_with(&shorter[..shorter.len()-1]) {
        let suffix = &longer[shorter.len()-1..];
        if matches!(suffix, "ication" | "ied" | "ies" | "ier" | "iers" | "iness" | "iment" | "ious" | "iance" | "iant") {
            return true;
        }
    }
    if a.len() >= 4 && b.len() >= 4 {
        let prefix_len = std::cmp::min(std::cmp::min(a.len(), b.len()), 5);
        if a[..prefix_len] == b[..prefix_len] && shorter.len() * 100 / longer.len().max(1) >= 65 {
            return true;
        }
    }
    false
}

/// Build a map of function_name -> caller_count from the parse result.
fn build_caller_counts(pr: &ParseResult) -> HashMap<&str, usize> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for cs in &pr.call_sites {
        *counts.entry(cs.callee_name.as_str()).or_insert(0) += 1;
    }
    counts
}

/// Build graph context string for a function: "Called by: X, Y | Calls: A, B"
fn build_graph_context_for(name: &str, file: &str, pr: &ParseResult) -> String {
    let project_fn_names: HashSet<&str> = pr.entities.iter()
        .filter(|e| e.kind == "function")
        .map(|e| e.name.as_str())
        .collect();

    let mut callers: Vec<&str> = Vec::new();
    let mut callees: Vec<&str> = Vec::new();
    let mut seen_callers: HashSet<&str> = HashSet::new();
    let mut seen_callees: HashSet<&str> = HashSet::new();

    // Build set of files that define this function name (for disambiguation)
    let name_files: HashSet<&str> = pr.entities.iter()
        .filter(|e| e.name == name)
        .map(|e| e.file.as_str())
        .collect();
    let ambiguous = name_files.len() > 1 && !file.is_empty();

    for cs in &pr.call_sites {
        if cs.callee_name == name {
            if ambiguous {
                // Resolve which file's version this call targets (same logic as code_graph)
                let caller_has_local = name_files.contains(cs.caller_file.as_str());
                if caller_has_local && cs.caller_file != file {
                    continue;
                }
            }
            if seen_callers.insert(cs.caller_name.as_str()) {
                callers.push(cs.caller_name.as_str());
            }
        }
        if cs.caller_name == name && (cs.caller_file == file || file.is_empty()) {
            if seen_callees.insert(cs.callee_name.as_str()) {
                callees.push(cs.callee_name.as_str());
            }
        }
    }

    callees.retain(|c| !crate::code_graph::is_builtin_name(c) && project_fn_names.contains(c));

    let mut parts = Vec::new();
    if !callers.is_empty() {
        let display: Vec<&str> = callers.iter().take(3).copied().collect();
        let extra = if callers.len() > 3 { format!(", +{}", callers.len() - 3) } else { String::new() };
        parts.push(format!("Called by: {}{}", display.join(", "), extra));
    }
    if !callees.is_empty() {
        let display: Vec<&str> = callees.iter().take(3).copied().collect();
        let extra = if callees.len() > 3 { format!(", +{}", callees.len() - 3) } else { String::new() };
        parts.push(format!("Calls: {}{}", display.join(", "), extra));
    }

    if parts.is_empty() {
        String::new()
    } else {
        parts.join("  |  ")
    }
}

/// Batch git-log recency for a set of files.
/// Returns map of file -> (days_ago, human_label).
/// Uses a single git log call for efficiency.
fn build_recency_cache(
    files: &HashSet<String>,
    repo_path: &std::path::Path,
) -> HashMap<String, (u64, String)> {
    let mut cache: HashMap<String, (u64, String)> = HashMap::new();

    // Batch: get last commit date for all files at once using git log.
    // We run one git log per file but cap at 50 to stay fast.
    let files_vec: Vec<&String> = files.iter().take(50).collect();

    for file in files_vec {
        let output = std::process::Command::new("git")
            .args(["log", "-1", "--format=%ar", "--", file])
            .current_dir(repo_path)
            .output();

        if let Ok(o) = output {
            let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !text.is_empty() {
                let days = parse_relative_to_days(&text);
                cache.insert(file.clone(), (days, text));
            }
        }
    }

    cache
}

/// Parse git's relative date ("2 days ago", "3 weeks ago") into approximate days.
fn parse_relative_to_days(relative: &str) -> u64 {
    let parts: Vec<&str> = relative.split_whitespace().collect();
    if parts.len() < 3 { return 365; } // unknown -> old

    let count: u64 = parts[0].parse().unwrap_or(1);
    let unit = parts[1];

    if unit.starts_with("second") || unit.starts_with("minute") || unit.starts_with("hour") {
        0 // today
    } else if unit.starts_with("day") {
        count
    } else if unit.starts_with("week") {
        count * 7
    } else if unit.starts_with("month") {
        count * 30
    } else if unit.starts_with("year") {
        count * 365
    } else {
        365
    }
}

/// Convert days-ago into a recency score (0.0 - 1.0).
fn recency_score(days: u64) -> f32 {
    if days <= 7 {
        1.0
    } else if days <= 30 {
        0.8
    } else {
        0.6
    }
}

/// Parse a --since flag value like "7d", "2w", "1m" into a cutoff in days.
fn parse_since_to_days(since: &str) -> Option<u64> {
    let s = since.trim();
    if s.is_empty() { return None; }

    let last = s.chars().last()?;
    let num_part = &s[..s.len() - 1];
    let num: u64 = num_part.parse().ok()?;

    match last {
        'd' => Some(num),
        'w' => Some(num * 7),
        'm' => Some(num * 30),
        'y' => Some(num * 365),
        _ => None,
    }
}

/// Get a snippet for a function: first meaningful line of its body.
fn get_snippet(
    name: &str,
    file: &str,
    line: usize,
    pr: &ParseResult,
    repo_path: &std::path::Path,
) -> String {
    // Try to get from parse result body first
    if let Some(entity) = pr.entities.iter().find(|e| e.name == name && e.file == file) {
        if !entity.body.is_empty() {
            // Return a clean one-liner from the body
            let first_line = entity.body.lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            let snippet: String = first_line.chars().take(100).collect();
            if !snippet.is_empty() {
                return snippet;
            }
        }
    }

    // Fall back to reading the source file
    let file_path = repo_path.join(file);
    if let Ok(content) = std::fs::read_to_string(&file_path) {
        if let Some(src_line) = content.lines().nth(line.saturating_sub(1)) {
            let trimmed = src_line.trim();
            return trimmed.chars().take(100).collect();
        }
    }

    String::new()
}
