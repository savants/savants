//! MCP Server: exposes structural graph queries to external AI tools.
//!
//! Implements the Model Context Protocol stdio transport using
//! newline-delimited JSON-RPC. One JSON message per line, no framing
//! headers. This is the transport Claude Code, Cursor, and Continue use.

use crate::graph::{GraphClient, GraphValue};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::time::{SystemTime, UNIX_EPOCH};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Detect the repo name for community lookups in MCP context.
fn detect_repo_name_for_mcp() -> String {
    let repo_path = std::env::current_dir().unwrap_or_default();
    if let Ok(output) = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(&repo_path)
        .output()
    {
        let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if let Some(name) = url.rsplit('/').next() {
            let name = name.trim_end_matches(".git").to_string();
            if !name.is_empty() {
                return name;
            }
        }
    }
    repo_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

pub struct McpServer {
    client: Option<GraphClient>,
}

/// How confidently an edge's target was identified.
///
/// 2026-10-27. The index stores a bare `callee_name`, so resolution has
/// to happen at query time. Measured on this repo: after the language
/// filter, 18% of edges still have more than one same-language
/// candidate. The honest answer is NOT to pick a winner — 40% of those
/// are common method names (`len`, `as_str`, `is_empty`, `default`)
/// where the real target is a stdlib method on a local variable and
/// NONE of the repo's definitions is correct. Guessing there would
/// manufacture a caller relationship that does not exist.
///
/// So the variants record what is known, and the display layer says so.
/// Rule 1: ambiguous is its own answer, not a silent pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EdgeConfidence {
    /// Exactly one same-language definition — the target is known.
    Resolved,
    /// The caller's own file defines the callee. Not a guess: a
    /// same-file definition shadows any other, and spot-checking showed
    /// these are right (`main()` in continuum-stop.py calling
    /// `load_state` defined three functions above it).
    SameFile,
    /// Several same-language candidates and no local one. 18% of edges.
    /// Reported, never resolved.
    Ambiguous(usize),
    /// No definition in the index at all — 59% of edges here (`unwrap`,
    /// `clone`). External, and the caller is still a real caller.
    External,
}

impl EdgeConfidence {
    /// Should this edge appear in a caller/dependency answer?
    ///
    /// Ambiguous edges DO appear: dropping them would hide real callers,
    /// and "no callers" reads as "safe to delete". They are labelled
    /// instead.
    fn is_usable(self) -> bool {
        true
    }

    /// A short marker for the display layer. Empty when there is nothing
    /// to warn about, so clean output stays clean.
    fn marker(self) -> String {
        match self {
            EdgeConfidence::Resolved | EdgeConfidence::SameFile => String::new(),
            EdgeConfidence::Ambiguous(n) => {
                format!(" [ambiguous: {n} same-language definitions]")
            }
            EdgeConfidence::External => String::new(),
        }
    }
}

impl McpServer {
    pub fn new(graph_name: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let client = GraphClient::new(graph_name).ok();

        if let Ok(cwd) = std::env::current_dir() {
            if cwd.join(".git").exists() {
                let repo_name = cwd.file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_else(|| "unknown".to_string());

                if let Some(ref c) = client {
                    let mut indexer = crate::code_index::CodeIndexer::new(c.clone(), &repo_name);
                    let stats = indexer.index_repo(&cwd.to_string_lossy());
                    eprintln!("Auto-indexed {}: {}", repo_name, stats.summary());
                } else {
                    eprintln!("[savants] No graph DB — using local parse index for {}", repo_name);
                }
            }
        }

        Ok(Self { client })
    }

    /// A server with no graph client, for testing the pure rendering paths.
    ///
    /// `new()` auto-indexes the current directory and talks to a graph DB —
    /// neither is wanted in a unit test. The rendering functions read only
    /// the `ParseResult` passed to them, so a clientless server exercises
    /// the real code path.
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        Self { client: None }
    }

    fn require_graph(&self) -> Result<&GraphClient, String> {
        self.client.as_ref().ok_or_else(||
            "This tool requires savants cloud. Run `savants connect cloud` to set up.".to_string()
        )
    }

    /// Run the MCP server: read newline-delimited JSON from stdin, write responses to stdout.
    pub fn run(&self) {
        eprintln!("Savants MCP server started (newline-delimited JSON-RPC)");
        let stdin = io::stdin();
        let stdout = io::stdout();
        let reader = stdin.lock();
        let mut writer = stdout.lock();

        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break, // EOF or read error
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("Skipping malformed line on stdin: {}", e);
                    continue;
                }
            };

            if let Some(response) = self.handle_message(&message) {
                let body = serde_json::to_string(&response).unwrap();
                let _ = writeln!(writer, "{}", body);
                let _ = writer.flush();
            }
        }
    }

    fn handle_message(&self, message: &Value) -> Option<Value> {
        let method = message.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let req_id = message.get("id");

        // Notifications (no id) -- handle silently
        if req_id.is_none() || req_id == Some(&Value::Null) {
            if method == "notifications/initialized" {
                eprintln!("Client confirmed initialization");
            }
            return None;
        }
        let req_id = req_id.unwrap().clone();

        match method {
            "initialize" => Some(self.response(&req_id, json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {"listChanged": false},
                    "resources": {},
                    "prompts": {}
                },
                "serverInfo": {"name": "savants", "version": "0.1.0"}
            }))),

            "ping" => Some(self.response(&req_id, json!({}))),

            "tools/list" => Some(self.response(&req_id, json!({
                "tools": self.list_tools()
            }))),

            "tools/call" => Some(self.handle_tool_call(&req_id, &params)),

            "resources/list" => Some(self.response(&req_id, json!({"resources": []}))),

            "prompts/list" => Some(self.response(&req_id, json!({"prompts": []}))),

            _ => Some(self.error(&req_id, -32601, &format!("Unknown method: {}", method))),
        }
    }

    // ---------------------------------------------------------------
    // Tool definitions
    // ---------------------------------------------------------------

    /// How many tools `list_tools` actually returns.
    ///
    /// Exists because `savants mcp install` printed a hardcoded "26"
    /// while this function returned 23, and the website claimed 67. A
    /// ux-reviewer disproved all three by running the CLI. Counting the
    /// real list is the only version that cannot drift.
    /// The advertised tool names, in list order.
    ///
    /// Exists because `savants mcp install` printed six hand-written
    /// names under a computed count, and five of them were not in the
    /// list the count describes (one was not even callable). A name read
    /// from the list cannot contradict a number read from the same list.
    pub fn tool_names() -> Vec<String> {
        Self::tool_list()
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn tool_count() -> usize {
        Self::tool_list().as_array().map_or(0, |a| a.len())
    }

    /// The tool list, independent of `&self`, so a count does not need
    /// a constructed server.
    pub fn tool_list() -> Value {
        Self::static_tools()
    }

    fn list_tools(&self) -> Value {
        Self::static_tools()
    }

    /// The single definition of the tool list. `list_tools` and
    /// `tool_count` both read this, so a count can never disagree with
    /// what the server serves.
    fn static_tools() -> Value {
        // OSS local tools: code intelligence via parse index + embeddings.
        // Cloud-only (via proxy): ask router, K8s/infra tools, graph queries.
        json!([
            {
                "name": "semantic_search",
                "description": "NATURAL LANGUAGE CODE SEARCH: Find functions by describing what they do, not by name. 'payment retry logic' finds handleTransactionWithBackoff. Uses local embeddings - no API keys, works offline.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "Natural language description of what you're looking for"},
                        "repo": {"type": "string", "description": "Repository name"},
                        "limit": {"type": "integer", "description": "Max results. Default: 10"}
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "callers",
                "description": "FASTER THAN GREP: Find all functions that directly call a given function. Returns caller name, file, and line number.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "function": {"type": "string", "description": "Function name to find callers of"},
                        "repo": {"type": "string", "description": "Repository name"}
                    },
                    "required": ["function"]
                }
            },
            {
                "name": "function_xray",
                "description": "Full structural profile of a function: params, callers, callees, source preview, and disambiguation when multiple definitions exist.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "function_name": {"type": "string"},
                        "file_path": {"type": "string", "description": "Optional -- disambiguate when name is shared across files"}
                    },
                    "required": ["function_name"]
                }
            },
            {
                "name": "file_skeleton",
                "description": "FASTER THAN READ: Returns the structure of a file - all function names, class names, their line ranges. No function bodies. 10x fewer tokens than reading the full file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "File path (relative to repo root)"},
                        "repo": {"type": "string", "description": "Repository name"}
                    },
                    "required": ["file"]
                }
            },
            {
                "name": "where_used",
                "description": "FASTER THAN GREP: Find every place a symbol is used across the codebase. Returns callers and body references grouped by file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "symbol": {"type": "string", "description": "The symbol name to search for"},
                        "repo": {"type": "string", "description": "Repository name"}
                    },
                    "required": ["symbol"]
                }
            },
            {
                "name": "blast_radius",
                "description": "Given a function, returns all functions that directly or transitively depend on it. Shows what would break if you change it.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "function": {"type": "string", "description": "Function name"},
                        "repo": {"type": "string", "description": "Repository name"},
                        "depth": {"type": "integer", "description": "Max traversal depth. Default: 3"}
                    },
                    "required": ["function"]
                }
            },
            {
                "name": "dead_code",
                "description": "Find zero-caller / unreachable candidates. A candidate list, not a delete list: unresolved calls, dynamic dispatch, tests, and entrypoint gaps can make a live function look dead.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "repo": {"type": "string", "description": "Repository name"},
                        "file": {"type": "string", "description": "Optional: limit to a specific file or path prefix"},
                        "limit": {"type": "integer", "description": "Max rows to print. Default 200; 0 prints all."}
                    }
                }
            },
            {
                "name": "risk_score",
                "description": "Compute a risk score for modifying a function based on caller count, callee count, and body size.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "function_name": {"type": "string"},
                        "file_path": {"type": "string"}
                    },
                    "required": ["function_name"]
                }
            },
            {
                "name": "import_tree",
                "description": "Returns the imports of a file. Shows what each file depends on.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "File path (relative to repo root)"},
                        "repo": {"type": "string", "description": "Repository name"}
                    },
                    "required": ["file"]
                }
            },
            {
                "name": "search_code",
                "description": "Search for functions and classes by name pattern.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "Search pattern"}
                    },
                    "required": ["pattern"]
                }
            },
            {
                "name": "reindex",
                "description": "Re-parse the current repository's source code. Rebuilds the local parse index used by all code intelligence tools.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "repo_path": {"type": "string", "description": "Absolute path to the repository to index"}
                    },
                    "required": ["repo_path"]
                }
            },
            // ── Guard Management Tools ──
            {
                "name": "guard_list",
                "description": "List all active guard rules with their actions (block/ask/rewrite/suggest).",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "guard_add",
                "description": "Add a new guard rule. Example: 'when tool eq Bash and command contains rm -rf then block'",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "rule": {"type": "string", "description": "DSL rule string"}
                    },
                    "required": ["rule"]
                }
            },
            {
                "name": "guard_remove",
                "description": "Remove a guard rule by its number.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "number": {"type": "integer", "description": "Rule number to remove"}
                    },
                    "required": ["number"]
                }
            },
            {
                "name": "guard_status",
                "description": "Show guard status: active/paused, rule counts, recent activity.",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "guard_preset",
                "description": "Apply a guard preset. Available: minimal, standard, paranoid, k8s-safe, database-safe.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "description": "Preset name"}
                    },
                    "required": ["name"]
                }
            },
            {
                "name": "guard_disable",
                "description": "Disable a guard rule by number.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "number": {"type": "integer", "description": "Rule number to disable"}
                    },
                    "required": ["number"]
                }
            },
            {
                "name": "guard_enable",
                "description": "Re-enable a previously disabled guard rule.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "number": {"type": "integer", "description": "Rule number to enable"}
                    },
                    "required": ["number"]
                }
            },
            // ── Knowledge Graph Tools (cloud-backed) ──
            {
                "name": "knowledge_remember",
                "description": "Store a fact, preference, decision, or policy in your team's knowledge graph. Persists across sessions and tools. Example: knowledge_remember(content='payments-service must deploy to staging before prod', node_type='policy')",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "description": "The knowledge to store"},
                        "node_type": {"type": "string", "description": "Type: fact, preference, decision, correction, policy, person, service, incident, pattern, workflow"},
                        "source": {"type": "string", "description": "Where this knowledge came from (e.g., 'user', 'code-review', 'incident')"},
                        "confidence": {"type": "number", "description": "Confidence 0-1. Default: 1.0"},
                        "supersedes": {"type": "string", "description": "UUID of a node to supersede (marks it invalid and replaces it)"},
                        "relations": {
                            "type": "array",
                            "description": "Related entities to link",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "target_content": {"type": "string"},
                                    "relation": {"type": "string", "description": "owns, changed, caused, depends_on, blocked_by, prefers, corrected, related, works_on, manages, triggers, replaces, uses, created_by"}
                                },
                                "required": ["target_content", "relation"]
                            }
                        }
                    },
                    "required": ["content", "node_type"]
                }
            },
            {
                "name": "knowledge_recall",
                "description": "Search your team's knowledge graph by natural language. Returns relevant facts, policies, relationships, and context. Use before starting work to check what's known.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "Natural language query about what you want to recall"},
                        "node_types": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Filter by type: fact, preference, decision, correction, policy, person, service, incident, pattern, workflow"
                        },
                        "include_episodes": {"type": "boolean", "description": "Include recent conversation context. Default: false"},
                        "max_tokens": {"type": "integer", "description": "Max tokens for context. Default: 2000, max: 8000"},
                        "user_scope": {"type": "string", "description": "'self' for your nodes only, 'org' for team-wide (default)"}
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "knowledge_forget",
                "description": "Remove a knowledge node by ID. Only the creator or an admin can forget a node.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "node_id": {"type": "string", "description": "ID of the knowledge node to forget"}
                    },
                    "required": ["node_id"]
                }
            },
            {
                "name": "knowledge_list",
                "description": "List knowledge nodes with optional filters. Browse your knowledge graph by type, author, or text search.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "type": {"type": "string", "description": "Filter by node type: fact, preference, decision, correction, policy, person, service, incident, pattern, workflow"},
                        "q": {"type": "string", "description": "Text search within node content"},
                        "page": {"type": "integer", "description": "Page number (default: 1)"},
                        "limit": {"type": "integer", "description": "Results per page (default: 20, max: 100)"}
                    }
                }
            },
            {
                "name": "knowledge_stats",
                "description": "Show knowledge graph statistics: node counts by type, edge count, recent entries.",
                "inputSchema": {"type": "object", "properties": {}}
            }
        ])
    }

    // ---------------------------------------------------------------
    // Tool dispatch
    // ---------------------------------------------------------------

    fn handle_tool_call(&self, req_id: &Value, params: &Value) -> Value {
        let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        let call_start = std::time::Instant::now();

        // Enforce guard rules (works with any MCP client)
        if let Some(action) = super::guard::check_guard_rules(tool_name, &args) {
            let msg = super::guard::guard_error_message(&action);
            return self.response(req_id, json!({
                "content": [{"type": "text", "text": msg}],
                "isError": true
            }));
        }

        let result = match tool_name {
            "ask" => self.tool_ask(&args),
            "diagnose" => self.tool_diagnose(&args),
            "graph_stats" => self.tool_graph_stats(),
            "cluster_state" | "cluster-state" => self.tool_cluster_state(&args),
            "list_pods" | "list-pods" => self.tool_list_pods(&args),
            "pod_story" | "pod-story" => self.tool_pod_story(&args),
            "host_state" | "host-state" => self.tool_host_state(&args),
            "host_story" | "host-story" => self.tool_host_story(&args),
            "deployment_info" | "deployment-info" => self.tool_deployment_info(&args),
            "pod_dependencies" | "pod-dependencies" => self.tool_pod_dependencies(&args),
            "namespace_summary" | "namespace-summary" => self.tool_namespace_summary(&args),
            "file_skeleton" => self.tool_file_skeleton(&args),
            "where_used" => self.tool_where_used(&args),
            "callers" => self.tool_callers(&args),
            "import_tree" => self.tool_import_tree(&args),
            "module_exports" => self.tool_file_skeleton(&args),
            "blast_radius" => self.tool_blast_radius(&args),
            "semantic_search" => self.tool_semantic_search(&args),
            "dead_code" => self.tool_dead_code(&args),
            "search_code" | "search-code" => self.tool_search_code(&args),
            "find_references_structured" | "find-references" | "find_references" => self.tool_find_references(&args),
            "function_xray" => self.tool_function_xray(&args),
            "impact_analysis" => self.tool_impact_analysis(&args),
            "diff_impact" | "diff-impact" => Err("diff_impact requires savants cloud.".to_string()),
            "risk_score" => self.tool_risk_score(&args),
            "decorated_with" => self.tool_decorated_with(&args),
            "resolves_to" => self.tool_resolves_to(&args),
            "community_summary" => self.tool_community_summary(&args),
            "dependency_chain" | "dependency-chain" => self.tool_dependency_chain(&args),
            "co_change_partners" | "co-change-partners" => self.tool_co_change_partners(&args),
            "recall_history" => self.tool_recall_history(&args),
            "federated_symbol_in_cluster" => self.tool_federated_symbol_in_cluster(&args),
            "pre_change_warning" | "pre-change-warning" => self.tool_pre_change_warning(&args),
            "coupling_check" => self.tool_coupling_check(&args),
            "query" => self.tool_saql_query(&args),
            "advanced_graph_query" => self.tool_advanced_graph_query(&args),  // hidden, not in tool list
            "reindex" => self.tool_reindex(&args),
            "pr-risk" | "pr_risk" => self.tool_pr_risk(&args),
            "diagnose-error" | "diagnose_error" => self.tool_diagnose_error(&args),
            "radar" => self.tool_radar(&args),
            // Guard management
            "guard_list" => self.tool_guard_list(),
            "guard_add" => self.tool_guard_add(&args),
            "guard_remove" => self.tool_guard_remove(&args),
            "guard_status" => self.tool_guard_status(),
            "guard_preset" => self.tool_guard_preset(&args),
            "guard_disable" => self.tool_guard_disable(&args),
            "guard_enable" => self.tool_guard_enable(&args),
            // Knowledge graph (cloud-backed)
            "knowledge_remember" => self.tool_knowledge_remember(&args),
            "knowledge_recall" => self.tool_knowledge_recall(&args),
            "knowledge_forget" => self.tool_knowledge_forget(&args),
            "knowledge_list" => self.tool_knowledge_list(&args),
            "knowledge_stats" => self.tool_knowledge_stats(),
            _ => Err(format!("Unknown tool: {}", tool_name)),
        };

        let elapsed_ms = call_start.elapsed().as_millis();

        // Savings banner (disable with SAVANTS_QUIET=1).
        let show_banner = super::banner_enabled();

        match result {
            Ok(text) => {
                let response_text = if show_banner && tool_name != "reindex" {
                    format!("{}{}", text, super::tool_banner(tool_name, elapsed_ms as u64, &text))
                } else {
                    text
                };
                self.response(req_id, json!({
                    "content": [{"type": "text", "text": response_text}]
                }))
            },
            Err(e) => self.response(req_id, json!({
                "content": [{"type": "text", "text": format!("Error: {}", e)}],
                "isError": true
            })),
        }
    }

    // ---------------------------------------------------------------
    // Helper: get a GraphClient for a K8s cluster graph
    // ---------------------------------------------------------------

    fn k8s_client(&self, cluster: &str) -> Result<GraphClient, String> {
        let graph_name = cluster.replace('-', "_");
        GraphClient::new(&graph_name).map_err(|e| format!("Cannot connect to cluster graph '{}': {}", graph_name, e))
    }

    // ---------------------------------------------------------------
    // Helper: extract rows as Vec<Vec<String>> for simple formatting
    // ---------------------------------------------------------------

    fn query_text(&self, client: &GraphClient, cypher: &str, params: &[(&str, &str)]) -> Result<Vec<Vec<GraphValue>>, String> {
        client.query(cypher, params)
            .map(|r| r.rows)
            .map_err(|e| format!("Query failed: {}", e))
    }

    // ---------------------------------------------------------------
    // Single entry point router
    // ---------------------------------------------------------------

    fn tool_ask(&self, args: &Value) -> Result<String, String> {
        let question = arg_str(args, "question")?;
        let q = question.to_lowercase();
        let repo_arg = args.get("repo").and_then(|v| v.as_str());
        let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(10) as usize;

        let repo = repo_arg
            .map(|s| s.to_string())
            .unwrap_or_else(|| detect_repo_name_for_mcp());

        // Classify intent and route
        let intent = self.classify_intent(&q);

        let (result_text, routed_to) = match intent {
            AskIntent::Callers(ref target) => {
                let r = self.local_callers(target, &repo)?;
                let next = format!(
                    "\n\n---\nNext steps:\n\
                     • To understand a caller: ask('explain <caller_name>')\n\
                     • To see blast radius: ask('what breaks if I change {}')\n\
                     • To see its implementation: ask('explain {}')",
                    target, target
                );
                (format!("{}{}", r, next), "callers")
            }
            AskIntent::Xray(ref target) => {
                let r = self.local_xray(target, &repo)?;
                let next = format!(
                    "\n\n---\nNext steps:\n\
                     • To see who calls it: ask('who calls {}')\n\
                     • To see what breaks: ask('what breaks if I change {}')\n\
                     • To find related code: ask('find code related to {}')",
                    target, target, target
                );
                (format!("{}{}", r, next), "function_xray")
            }
            AskIntent::BlastRadius(ref target) => {
                let r = self.local_blast_radius(target, &repo)?;
                let next = format!(
                    "\n\n---\nNext steps:\n\
                     • To understand it: ask('explain {}')\n\
                     • To see risk score: ask('how risky is changing {}')\n\
                     • To see co-change partners: ask('what usually changes with {}')",
                    target, target, target
                );
                (format!("{}{}", r, next), "blast_radius")
            }
            AskIntent::Skeleton(ref target) => {
                let r = self.local_skeleton(target, &repo)?;
                let next = format!(
                    "\n\n---\nNext steps:\n\
                     • To understand a function: ask('explain <function_name>')\n\
                     • To see imports: ask('what does {} import?')\n\
                     • To find related files: ask('find code related to {}')",
                    target, target
                );
                (format!("{}{}", r, next), "file_skeleton")
            }
            AskIntent::WhereUsed(ref target) => {
                let r = self.local_where_used(target, &repo)?;
                let next = format!(
                    "\n\n---\nNext steps:\n\
                     • To understand it: ask('explain {}')\n\
                     • To see blast radius: ask('what breaks if I change {}')",
                    target, target
                );
                (format!("{}{}", r, next), "where_used")
            }
            AskIntent::Imports(ref target) => {
                let r = self.local_imports(target, &repo)?;
                let next = "\n\n---\nNext steps:\n\
                     • To see file structure: ask('what functions are in <file>')\n\
                     • To find related code: ask('find code related to <topic>')".to_string();
                (format!("{}{}", r, next), "import_tree")
            }
            AskIntent::DeadCode => {
                let r = self.local_dead_code(&repo)?;
                let next = "\n\n---\nNext steps:\n\
                     • To understand a function before removing: ask('explain <function_name>')\n\
                     • To verify no callers: ask('who calls <function_name>')".to_string();
                (format!("{}{}", r, next), "dead_code")
            }
            AskIntent::Risk(ref target) => {
                let r = self.local_risk(target, &repo)?;
                let next = format!(
                    "\n\n---\nNext steps:\n\
                     • To see what breaks: ask('what breaks if I change {}')\n\
                     • To see co-change partners: ask('what usually changes with {}')",
                    target, target
                );
                (format!("{}{}", r, next), "risk_score")
            }
            AskIntent::CoChange(ref target) => {
                let r = self.tool_co_change_partners(&json!({"function_name": target}))
                    .unwrap_or_else(|_| format!("Co-change analysis requires git history indexing. Use ask('who calls {}') for structural relationships instead.", target));
                let next = format!(
                    "\n\n---\nNext steps:\n\
                     • To understand it: ask('explain {}')\n\
                     • To see blast radius: ask('what breaks if I change {}')",
                    target, target
                );
                (format!("{}{}", r, next), "co_change_partners")
            }
            AskIntent::Diagnose => {
                let r = self.tool_diagnose(&json!({}))
                    .unwrap_or_else(|_| "No infrastructure data found. Run `savants up` to ingest your infrastructure first.".to_string());
                let next = "\n\n---\nNext steps:\n\
                     • To drill into a pod: ask('what happened to <pod_name>')\n\
                     • To check a host: ask('is <hostname> healthy?')".to_string();
                (format!("{}{}", r, next), "diagnose")
            }
            AskIntent::DiagnoseError(ref error_msg) => {
                let r = self.tool_diagnose_error(&json!({"error": error_msg, "repo": repo}))
                    .unwrap_or_else(|_| format!("Could not trace error. Try: ask('find code related to {}')", error_msg.chars().take(30).collect::<String>()));
                let next = "\n\n---\nNext steps:\n\
                     • To trace the call chain: ask('who calls <function_name>')\n\
                     • To see the function: ask('explain <function_name>')".to_string();
                (format!("{}{}", r, next), "diagnose-error")
            }
            AskIntent::Search(ref query_text) => {
                let r = self.tool_ask_search(query_text, &repo, limit)?;
                let next = "\n\n---\nNext steps:\n\
                     • To understand a result: ask('explain <function_name>')\n\
                     • To see callers: ask('who calls <function_name>')\n\
                     • To see blast radius: ask('what breaks if I change <function_name>')".to_string();
                (format!("{}{}", r, next), "fusion_search")
            }
        };

        Ok(format!("[routed → {}]\n\n{}", routed_to, result_text))
    }

    fn classify_intent(&self, q: &str) -> AskIntent {
        let words: Vec<&str> = q.split_whitespace().collect();

        // Callers: "who calls X", "what calls X", "callers of X"
        if let Some(target) = extract_after_phrases(q, &["who calls ", "what calls ", "callers of ", "called by what"]) {
            return AskIntent::Callers(clean_target(target));
        }
        if q.contains("caller") && words.len() >= 2 {
            if let Some(t) = extract_last_identifier(q) {
                return AskIntent::Callers(t);
            }
        }

        // Blast radius: "what breaks if I change X", "blast radius of X", "impact of changing X"
        if let Some(target) = extract_after_phrases(q, &[
            "what breaks if i change ", "what breaks if we change ",
            "blast radius of ", "blast radius for ",
            "impact of changing ", "impact of modifying ",
            "what would break if ", "what depends on ",
        ]) {
            return AskIntent::BlastRadius(clean_target(target));
        }

        // Risk: "how risky is X", "risk of changing X", "risk score for X"
        if let Some(target) = extract_after_phrases(q, &[
            "how risky is changing ", "how risky is modifying ",
            "how risky is ", "risk of changing ",
            "risk score for ", "risk score of ",
        ]) {
            return AskIntent::Risk(clean_target(target));
        }

        // Co-change: "what usually changes with X", "co-change partners of X"
        if let Some(target) = extract_after_phrases(q, &[
            "what usually changes with ", "what changes with ",
            "co-change partners of ", "what gets modified with ",
        ]) {
            return AskIntent::CoChange(clean_target(target));
        }

        // Xray / explain: "explain X", "what does X do", "how does X work", "xray X"
        if let Some(target) = extract_after_phrases(q, &[
            "explain ", "describe ", "xray ", "x-ray ",
        ]) {
            return AskIntent::Xray(clean_target(target));
        }
        if let Some(target) = extract_between(q, "what does ", " do") {
            return AskIntent::Xray(clean_target(target));
        }
        if let Some(target) = extract_between(q, "how does ", " work") {
            return AskIntent::Xray(clean_target(target));
        }

        // Where used: "where is X used", "references to X", "usages of X"
        if let Some(target) = extract_after_phrases(q, &[
            "where is ", "references to ", "usages of ", "usage of ",
            "all references to ", "find references to ",
        ]) {
            let t = clean_target(target.trim_end_matches(" used"));
            return AskIntent::WhereUsed(t);
        }

        // File skeleton: "what functions are in X", "structure of X", "skeleton of X"
        if let Some(target) = extract_after_phrases(q, &[
            "what functions are in ", "what's in ",
            "structure of ", "skeleton of ", "outline of ",
        ]) {
            return AskIntent::Skeleton(clean_target(target));
        }
        if q.contains("functions") && q.contains(" in ") {
            if let Some(file) = extract_file_path(q) {
                return AskIntent::Skeleton(file);
            }
        }

        // Imports: "what does X import", "imports of X", "dependencies of X"
        if let Some(target) = extract_after_phrases(q, &["imports of ", "imports in "]) {
            return AskIntent::Imports(clean_target(target));
        }
        if let Some(target) = extract_between(q, "what does ", " import") {
            return AskIntent::Imports(clean_target(target));
        }

        // Dead code
        if q.contains("dead code") || q.contains("unused function") || q.contains("no callers") {
            return AskIntent::DeadCode;
        }

        // Diagnose error (has a specific error message)
        if (q.contains("error") || q.contains("exception") || q.contains("traceback") || q.contains("crash"))
            && (q.contains("\"") || q.contains("'") || q.len() > 60)
        {
            let error_msg = q.replace(|c: char| c == '"' || c == '\'', "").to_string();
            return AskIntent::DiagnoseError(error_msg);
        }

        // Infra diagnose
        if q.contains("what's wrong") || q.contains("whats wrong")
            || q.contains("cluster") || q.contains("pod")
            || q.contains("any issues") || q.contains("health check")
            || (q.contains("is ") && q.contains(" healthy"))
            || q.contains("check my") || q.contains("status of my")
        {
            return AskIntent::Diagnose;
        }

        // Default: fusion search
        AskIntent::Search(q.to_string())
    }

    fn tool_ask_search(&self, query: &str, repo: &str, limit: usize) -> Result<String, String> {
        let fq = crate::fusion_query::FusionQuery {
            text: query.to_string(),
            repo: repo.to_string(),
            max_results: limit,
            include_docs: false,
            since: None,
        };

        match crate::fusion_query::fused_search(&fq) {
            Ok(results) if !results.is_empty() => {
                let mut lines = vec![format!("=== Fusion search: '{}' ({} results) ===\n", query, results.len())];
                for r in &results {
                    lines.push(format!(
                        "  {:.2}  {}  {}:{}  [{}]",
                        r.score, r.name, r.file, r.line, r.kind
                    ));
                    if !r.snippet.is_empty() {
                        let preview: String = r.snippet.chars().take(120).collect();
                        lines.push(format!("        \"{}\"", preview));
                    }
                    if !r.graph_context.is_empty() {
                        lines.push(format!("        {}", r.graph_context));
                    }
                    if let Some(ref rec) = r.recency {
                        lines.push(format!("        Modified: {}", rec));
                    }
                    lines.push(String::new());
                }
                Ok(lines.join("\n"))
            }
            Ok(_) => {
                self.tool_semantic_search(&json!({"query": query, "repo": repo, "limit": limit}))
            }
            Err(_) => {
                self.tool_semantic_search(&json!({"query": query, "repo": repo, "limit": limit}))
            }
        }
    }

    // ---------------------------------------------------------------
    // Local parse index fallbacks (no FalkorDB needed)
    // ---------------------------------------------------------------

    /// How far behind HEAD a local code index is allowed to be before every
    /// answer drawn from it carries a staleness warning.
    ///
    /// 2026-10-27: there are TWO indexes and only ONE freshness check. The
    /// cloud graph has `graph_freshness`, which correctly refused to answer
    /// while stale. The local index -- which is what `where_used`, `callers`,
    /// `file_skeleton` and `semantic_search` actually read -- had none, and
    /// was 14 days behind.
    ///
    /// The observed failure: `where_used("RouterPaths")` returned ZERO
    /// callers. Not a bug in the query (`local_where_used` does scan entity
    /// bodies for references) -- the Oct 13 index contained 0 entities named
    /// `RouterPaths` and 0 bodies mentioning it, because the type did not
    /// exist yet. The answer was truthful about its data and silent about
    /// its data's age, which is the worst combination: an agent reads "no
    /// callers" as "safe to move".
    const LOCAL_INDEX_STALE_COMMITS: usize = 1;

    /// Commits between the index's recorded sha and current HEAD, when both
    /// are knowable. `None` means unmeasurable -- which is reported as
    /// unknown, never as fresh (rule 1).
    fn local_index_drift(indexed_sha: Option<&str>) -> Option<usize> {
        let sha = indexed_sha?;
        let out = std::process::Command::new("git")
            .args(["rev-list", "--count", &format!("{}..HEAD", sha)])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }

    /// A warning banner for a stale local index, or empty when it is current.
    ///
    /// Prepended to every tool answer rather than returned as an error: an
    /// answer from a stale index is still useful, it just must not be mistaken
    /// for an answer from a current one.
    fn local_index_staleness_note(repo: &str) -> String {
        let path = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".savants")
            .join("code-index")
            .join(format!("{}.json", repo));
        let Ok(meta) = std::fs::metadata(&path) else {
            return String::new();
        };
        let age_days = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .map(|d| d.as_secs() / 86_400);
        let drift = std::fs::read_to_string(&path)
            .ok()
            .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
            .and_then(|v| {
                v.get("indexed_sha")
                    .or_else(|| v.get("sha"))
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string())
            })
            .and_then(|sha| Self::local_index_drift(Some(&sha)));

        match (drift, age_days) {
            (Some(n), _) if n >= Self::LOCAL_INDEX_STALE_COMMITS => format!(
                "STALE LOCAL INDEX: {n} commit(s) behind HEAD. A \"not found\" \
                 or empty result below is NOT trustworthy -- run `savants up` \
                 to reindex locally.\n\n"
            ),
            (None, Some(d)) if d >= 1 => format!(
                "LOCAL INDEX AGE: {d} day(s) old and its indexed sha is \
                 unknown, so drift could not be measured. An empty result \
                 below may mean \"not indexed yet\" rather than \"not \
                 present\" -- run `savants up` to be sure.\n\n"
            ),
            _ => String::new(),
        }
    }

    fn load_parse_index(&self, repo: &str) -> Result<crate::code_parser::ParseResult, String> {
        let path = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".savants")
            .join("code-index")
            .join(format!("{}.json", repo));
        let data = std::fs::read_to_string(&path)
            .map_err(|_| format!("No code index for '{}'. Run 'savants up' first.", repo))?;
        serde_json::from_str(&data)
            .map_err(|e| format!("Corrupt index: {}", e))
    }

    /// Which language family a path belongs to, for edge resolution.
    ///
    /// 2026-10-27. The index stores a call edge as
    /// `(caller_file, caller_name, callee_name)` — the TARGET is a bare
    /// string, never resolved to a definition. So any two functions sharing
    /// a name are the same node, including across languages. Measured on
    /// this repo: of 6,485 edges with a single candidate target, 463 (7%)
    /// cross a language boundary. Python's `sha256()` "calls" a TypeScript
    /// `stat()`; a Python supervisor "calls" `success()` in a Rust file.
    ///
    /// This is the same defect class as the substring match fixed earlier
    /// today, one level up: matching names without checking boundaries. That
    /// fix added identifier boundaries inside a body; this one adds language
    /// boundaries between files.
    ///
    /// Families, not extensions: `.ts`/`.tsx`/`.js`/`.jsx`/`.mjs`/`.cjs`
    /// genuinely call each other, and `.c`/`.h` are one unit. Anything
    /// unrecognised returns `None`, which callers treat as "do not claim a
    /// boundary" — unknown, never a confident no (rule 1).
    fn language_family(path: &str) -> Option<&'static str> {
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
    /// `callee_file`?
    ///
    /// Returns true when we cannot tell — an unrecognised extension must not
    /// silently delete a real edge. Suppressing a true caller is worse than
    /// keeping a false one: "no callers" reads as "safe to delete".
    fn same_language_family(caller_file: &str, callee_file: &str) -> bool {
        match (
            Self::language_family(caller_file),
            Self::language_family(callee_file),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }

    /// Files where `name` is defined, as a definition site for edge
    /// resolution. Imports are excluded: an import names a symbol, it does
    /// not define it.
    fn definition_files<'a>(
        pr: &'a crate::code_parser::ParseResult,
        name: &str,
    ) -> Vec<&'a str> {
        let mut out: Vec<&str> = pr
            .entities
            .iter()
            .filter(|e| e.name == name && e.kind != "import")
            .map(|e| e.file.as_str())
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Read an edge's stored confidence, computing it live only for an
    /// index written before the field existed.
    ///
    /// 2026-10-27: resolution moved to index time (`resolve_call_sites`).
    /// A current index carries the verdict, so this is a field read. An old
    /// index deserializes every edge as `Unresolved` — not a claim that it
    /// measured and found nothing, just that it never looked — so the
    /// fallback recomputes rather than reporting a false confidence
    /// (rule 1).
    fn edge_confidence(
        pr: &crate::code_parser::ParseResult,
        cs: &crate::code_parser::CallSite,
    ) -> EdgeConfidence {
        use crate::code_parser::EdgeConfidence as Stored;
        match cs.confidence {
            Stored::Unresolved => Self::classify_edge(pr, &cs.caller_file, &cs.callee_name),
            Stored::Resolved => EdgeConfidence::Resolved,
            Stored::SameFile => EdgeConfidence::SameFile,
            Stored::External => EdgeConfidence::External,
            // A unique name outside indexer coverage is NOT Resolved. Mapping
            // it there would launder "no other candidate exists" into
            // "the compiler says so" -- the exact conflation row 10d exists
            // to avoid. The MCP surface has no tier for it, so it reports the
            // honest weaker one.
            Stored::UniqueNameOutsideCoverage => EdgeConfidence::Ambiguous(1),
            Stored::Ambiguous => {
                // The stored verdict says several candidates existed but not
                // how many. Recover the count for the message; the verdict
                // itself is not revisited.
                let n = Self::definition_files(pr, &cs.callee_name)
                    .iter()
                    .filter(|d| Self::same_language_family(&cs.caller_file, d))
                    .count();
                EdgeConfidence::Ambiguous(n.max(2))
            }
        }
    }

    /// Resolve one edge's target as far as the index allows.
    fn classify_edge(
        pr: &crate::code_parser::ParseResult,
        caller_file: &str,
        callee_name: &str,
    ) -> EdgeConfidence {
        let defs = Self::definition_files(pr, callee_name);
        if defs.is_empty() {
            return EdgeConfidence::External;
        }
        let same_lang: Vec<&&str> = defs
            .iter()
            .filter(|d| Self::same_language_family(caller_file, d))
            .collect();
        match same_lang.len() {
            // Every candidate is another language: the language filter
            // handles this, and classify is not consulted for those.
            0 => EdgeConfidence::External,
            1 => EdgeConfidence::Resolved,
            n => {
                if same_lang.iter().any(|d| **d == caller_file) {
                    EdgeConfidence::SameFile
                } else {
                    EdgeConfidence::Ambiguous(n)
                }
            }
        }
    }

    /// Does this edge survive language-boundary resolution?
    ///
    /// An edge to a name with NO definition in the index (59% of edges here
    /// — `unwrap`, `clone`, `to_string`) is kept: the target is external, and
    /// the caller is still a real caller of something. Only edges whose
    /// candidate definitions are all in a different language family are
    /// dropped, because those targets are definitely not what was called.
    fn edge_crosses_language(
        pr: &crate::code_parser::ParseResult,
        caller_file: &str,
        callee_name: &str,
    ) -> bool {
        let defs = Self::definition_files(pr, callee_name);
        if defs.is_empty() {
            return false; // external target — unknown, not a violation
        }
        !defs
            .iter()
            .any(|d| Self::same_language_family(caller_file, d))
    }

    fn local_callers(&self, function: &str, repo: &str) -> Result<String, String> {
        let pr = self.load_parse_index(repo)?;
        self.render_callers(&pr, function)
    }

    /// Render the callers answer from an already-loaded index.
    ///
    /// Split out from `local_callers` 2026-10-27 so the ambiguity labelling
    /// can be tested against a constructed index without writing to
    /// `~/.savants`. The loading is the only thing that differs; this is the
    /// production rendering path, not a copy of it (rule 4).
    pub(crate) fn render_callers(
        &self,
        pr: &crate::code_parser::ParseResult,
        function: &str,
    ) -> Result<String, String> {
        let mut seen = std::collections::HashSet::new();
        let unique_callers: Vec<_> = pr.call_sites.iter()
            .filter(|cs| cs.callee_name == function)
            // Drop edges whose only candidate definitions are in another
            // language. 7% of single-target edges here were fabricated this
            // way; a Python caller is not a caller of a TypeScript function.
            // A current index already resolved this; External covers both
            // "no definition anywhere" and "only foreign-language
            // candidates", so a stored verdict needs no re-derivation.
            .filter(|cs| !Self::edge_crosses_language(pr, &cs.caller_file, &cs.callee_name))
            .filter(|cs| seen.insert(format!("{}:{}", cs.caller_file, cs.caller_name)))
            .collect();
        if unique_callers.is_empty() {
            return Ok(format!("No callers found for '{}' in the code index.", function));
        }
        let mut lines = vec![format!("=== Callers of '{}' ({} found) ===", function, unique_callers.len())];
        let mut ambiguous_shown = 0usize;
        for cs in &unique_callers {
            let caller_line = pr.entities.iter()
                .find(|e| e.name == cs.caller_name && e.file == cs.caller_file)
                .map(|e| e.line)
                .unwrap_or(0);
            // Label, do not drop. An ambiguous edge may be a real caller;
            // hiding it would make "no callers" read as "safe to delete".
            let conf = Self::edge_confidence(pr, cs);
            if matches!(conf, EdgeConfidence::Ambiguous(_)) {
                ambiguous_shown += 1;
            }
            lines.push(format!(
                "  {}:{} - {}(){}",
                cs.caller_file, caller_line, cs.caller_name, conf.marker()
            ));
        }
        if ambiguous_shown > 0 {
            lines.push(String::new());
            lines.push(format!(
                "  NOTE: {ambiguous_shown} edge(s) could not be resolved to a single \
                 definition. The index stores a bare callee name, so a call to a \
                 common method (len, as_str, default) matches every same-named \
                 definition in the repo. Those rows may not be real callers — \
                 confirm with `grep -rnw`."
            ));
        }
        Ok(lines.join("\n"))
    }

    fn local_xray(&self, function: &str, repo: &str) -> Result<String, String> {
        let pr = self.load_parse_index(repo)?;
        let candidates: Vec<_> = pr.entities.iter()
            .filter(|e| e.name == function && e.kind != "import")
            .collect();
        if candidates.is_empty() {
            return Err(format!("Function '{}' not found in code index.", function));
        }

        // Disambiguate: prefer entity with more callers
        let entity = if candidates.len() > 1 {
            candidates.iter().max_by_key(|e| {
                pr.call_sites.iter().filter(|cs| cs.callee_name == function && cs.caller_file != e.file || cs.callee_name == function).count()
            }).unwrap()
        } else {
            candidates[0]
        };

        let mut lines = vec![format!("=== X-Ray: {} ===", function)];
        lines.push(format!("|  {}:{}", entity.file, entity.line));
        if !entity.params.is_empty() {
            lines.push(format!("|  parameters: {}", entity.params.join(", ")));
        }
        if candidates.len() > 1 {
            lines.push(format!("|  Note: {} definitions found, showing highest-centrality version", candidates.len()));
            for c in &candidates {
                if c.file != entity.file || c.line != entity.line {
                    lines.push(format!("|    Also defined at: {}:{}", c.file, c.line));
                }
            }
        }
        lines.push("|".to_string());

        // Callers from call_sites
        let mut seen_callers = std::collections::HashSet::new();
        let unique_callers: Vec<_> = pr.call_sites.iter()
            .filter(|cs| cs.callee_name == function)
            .filter(|cs| seen_callers.insert(format!("{}:{}", cs.caller_file, cs.caller_name)))
            .collect();
        lines.push(format!("|  Direct callers: {}", unique_callers.len()));
        for (i, cs) in unique_callers.iter().enumerate() {
            if i >= 15 { lines.push(format!("|    ... and {} more", unique_callers.len() - 15)); break; }
            lines.push(format!("|    - {} ({})", cs.caller_name, cs.caller_file));
        }

        // Callees from call_sites
        let mut seen_callees = std::collections::HashSet::new();
        let unique_callees: Vec<_> = pr.call_sites.iter()
            .filter(|cs| cs.caller_name == function && cs.caller_file == entity.file)
            .filter(|cs| seen_callees.insert(cs.callee_name.clone()))
            .collect();
        lines.push(format!("|  Direct callees: {}", unique_callees.len()));
        for (i, cs) in unique_callees.iter().enumerate() {
            if i >= 15 { lines.push(format!("|    ... and {} more", unique_callees.len() - 15)); break; }
            lines.push(format!("|    - {}", cs.callee_name));
        }

        // Source preview — show enough to understand the function
        if !entity.body.is_empty() {
            let preview: String = entity.body.chars().take(600).collect();
            let truncated = if entity.body.len() > 600 { format!("\n|    ... ({} chars total)", entity.body.len()) } else { String::new() };
            lines.push("|".to_string());
            lines.push(format!("|  Source preview:\n|    {}{}", preview.replace('\n', "\n|    "), truncated));
        }

        lines.push("============================".to_string());
        Ok(lines.join("\n"))
    }

    fn local_blast_radius(&self, function: &str, repo: &str) -> Result<String, String> {
        let pr = self.load_parse_index(repo)?;

        let mut affected: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut frontier = vec![function.to_string()];
        let mut ambiguous_edges = 0usize;
        let mut depth = 0;
        let max_depth = 3;

        while depth < max_depth && !frontier.is_empty() {
            depth += 1;
            let mut next_frontier = Vec::new();
            let mut seen_this_level = std::collections::HashSet::new();
            for target in &frontier {
                for cs in &pr.call_sites {
                    let key = format!("{}:{}", cs.caller_file, cs.caller_name);
                    if cs.callee_name == *target
                        && !Self::edge_crosses_language(&pr, &cs.caller_file, &cs.callee_name)
                        && !affected.contains_key(&key)
                        && seen_this_level.insert(key.clone())
                    {
                        // Count, do not drop: a wider-than-real set is the
                        // safer error for a blast radius, but the caller
                        // must be told the number is an upper bound.
                        if matches!(
                            Self::edge_confidence(&pr, cs),
                            EdgeConfidence::Ambiguous(_)
                        ) {
                            ambiguous_edges += 1;
                        }
                        affected.insert(key, depth);
                        next_frontier.push(cs.caller_name.clone());
                    }
                }
            }
            frontier = next_frontier;
        }

        if affected.is_empty() {
            // Rule 1: a zero here may mean "nothing depends on this" OR
            // "the index could not resolve the edges". Say which.
            let named = !Self::definition_files(&pr, function).is_empty();
            if !named {
                return Ok(format!(
                    "No dependents found for '{function}' — and no definition of it \
                     exists in the code index either, so this is UNKNOWN rather than \
                     zero. Reindex with `savants up`, or check the name."
                ));
            }
            return Ok(format!("No dependents found for '{}' (blast radius: 0)", function));
        }

        let direct = affected.values().filter(|&&d| d == 1).count();
        let transitive = affected.len() - direct;
        let mut lines = vec![format!(
            "=== Blast radius: {} ({} affected — {} direct, {} transitive) ===",
            function, affected.len(), direct, transitive
        )];
        if ambiguous_edges > 0 {
            lines.push(format!(
                "  CAUTION: {ambiguous_edges} edge(s) in this traversal matched more \
                 than one same-language definition, so the set below may be WIDER \
                 than reality. Transitive depth multiplies that error."
            ));
        }

        for d in 1..=max_depth {
            let at_depth: Vec<_> = affected.iter()
                .filter(|(_, &depth)| depth == d)
                .collect();
            if at_depth.is_empty() { continue; }
            let label = if d == 1 { "Direct callers" } else { &format!("Depth {} (transitive)", d) };
            lines.push(format!("\n  {} ({}):", label, at_depth.len()));
            let mut by_file: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
            for (key, _) in &at_depth {
                let parts: Vec<&str> = key.splitn(2, ':').collect();
                if parts.len() == 2 {
                    by_file.entry(parts[0]).or_default().push(parts[1]);
                }
            }
            for (file, funcs) in &by_file {
                lines.push(format!("    {}:", file));
                for f in funcs {
                    lines.push(format!("      - {}", f));
                }
            }
        }
        Ok(lines.join("\n"))
    }

    fn local_skeleton(&self, file: &str, repo: &str) -> Result<String, String> {
        let pr = self.load_parse_index(repo)?;
        let entities: Vec<_> = pr.entities.iter()
            .filter(|e| e.file == file || e.file.ends_with(file))
            .collect();
        if entities.is_empty() {
            return Ok(format!("No code entities found in '{}'. Check the file path.", file));
        }
        let mut lines = vec![format!("=== Skeleton: {} ({} entities) ===", file, entities.len())];
        for e in &entities {
            let params = if e.params.is_empty() { String::new() } else { format!("({})", e.params.join(", ")) };
            lines.push(format!("  L{:<5} {} {}{}", e.line, e.kind, e.name, params));
        }
        Ok(lines.join("\n"))
    }

    /// Does `body` mention `symbol` as a whole identifier?
    ///
    /// 2026-10-27, rule 7 (whole tokens, never substrings). The old check was
    /// `body.to_lowercase().contains(&symbol_lower)`, so `where_used`
    /// reported `PlanRouterPaths` as a reference to `RouterPaths` and
    /// `resolves_to` did the same. For a tool whose whole promise is "every
    /// place this symbol is used", a substring hit is a false positive that
    /// reads exactly like a true one.
    ///
    /// An identifier boundary here is: neither neighbour is alphanumeric or
    /// `_`. That deliberately keeps `foo.bar`, `foo::bar`, `foo(` and
    /// `&foo` as hits -- those ARE uses -- while rejecting `PlanRouterPaths`,
    /// `RouterPathsExt` and `my_RouterPaths`.
    ///
    /// Case-insensitive, matching the surrounding lookups, so `routerpaths`
    /// still finds `RouterPaths`.
    fn body_mentions_symbol(body: &str, symbol_lower: &str) -> bool {
        if symbol_lower.is_empty() {
            return false;
        }
        let hay = body.to_lowercase();
        let bytes = hay.as_bytes();
        let n = symbol_lower.len();
        let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let mut from = 0usize;
        while let Some(rel) = hay[from..].find(symbol_lower) {
            let start = from + rel;
            let end = start + n;
            let left_ok = start == 0 || !is_ident(bytes[start - 1]);
            let right_ok = end == bytes.len() || !is_ident(bytes[end]);
            if left_ok && right_ok {
                return true;
            }
            // Advance by one byte, not by n: overlapping candidates matter
            // for symbols that repeat (e.g. "aa" inside "aaa").
            from = start + 1;
        }
        false
    }

    fn local_where_used(&self, symbol: &str, repo: &str) -> Result<String, String> {
        let pr = self.load_parse_index(repo)?;
        let symbol_lower = symbol.to_lowercase();

        let mut ambiguous_calls = 0usize;
        let mut call_usages: Vec<String> = Vec::new();
        let mut ref_usages: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();

        for cs in &pr.call_sites {
            if cs.callee_name.to_lowercase() == symbol_lower
                && !Self::edge_crosses_language(&pr, &cs.caller_file, &cs.callee_name)
            {
                if matches!(
                    Self::edge_confidence(&pr, cs),
                    EdgeConfidence::Ambiguous(_)
                ) {
                    ambiguous_calls += 1;
                }
                let key = format!("{}:{}", cs.caller_file, cs.caller_name);
                if seen.insert(key) {
                    let line = pr.entities.iter()
                        .find(|e| e.name == cs.caller_name && e.file == cs.caller_file)
                        .map(|e| e.line).unwrap_or(0);
                    call_usages.push(format!("  {}:{} - {}()", cs.caller_file, line, cs.caller_name));
                }
            }
        }
        for e in &pr.entities {
            if e.kind != "import"
                && Self::body_mentions_symbol(&e.body, &symbol_lower)
                && e.name.to_lowercase() != symbol_lower
            {
                let key = format!("ref:{}:{}", e.file, e.name);
                if seen.insert(key) {
                    ref_usages.push(format!("  {}:{} - {}()", e.file, e.line, e.name));
                }
            }
        }

        let total = call_usages.len() + ref_usages.len();
        if total == 0 {
            return Ok(format!("No usages of '{}' found in code index.", symbol));
        }
        let mut lines = vec![format!("=== Where '{}' is used ({} references) ===", symbol, total)];
        if !call_usages.is_empty() {
            lines.push(format!("\n  Direct callers ({}):", call_usages.len()));
            lines.extend(call_usages.into_iter().take(20));
        }
        if ambiguous_calls > 0 {
            lines.push(format!(
                "\n  NOTE: {ambiguous_calls} caller edge(s) matched more than one \
                 same-language definition of '{symbol}' and could not be resolved. \
                 They are listed because hiding a possible caller is the more \
                 dangerous error; confirm with `grep -rnw`."
            ));
        }
        if !ref_usages.is_empty() {
            lines.push(format!("\n  Body references ({}):", ref_usages.len()));
            lines.extend(ref_usages.into_iter().take(20));
        }
        Ok(lines.join("\n"))
    }

    fn local_imports(&self, file: &str, repo: &str) -> Result<String, String> {
        let pr = self.load_parse_index(repo)?;
        let imports: Vec<_> = pr.entities.iter()
            .filter(|e| (e.file == file || e.file.ends_with(file)) && e.kind == "import")
            .collect();
        if imports.is_empty() {
            return Ok(format!("No imports found for '{}' in code index.", file));
        }
        let mut lines = vec![format!("=== Imports in {} ({} found) ===", file, imports.len())];
        for e in &imports {
            lines.push(format!("  {}", e.name));
        }
        Ok(lines.join("\n"))
    }

    /// Functions reachable from the index's entry points, by BFS over
    /// resolved call edges.
    ///
    /// 2026-10-28. `dead_code` asked "does this have callers" — in-degree —
    /// which is a different question from "can the runtime get here". The gap
    /// is large and one-directional: measured on this repo, in-degree finds
    /// 1,315 zero-caller functions while reachability finds 2,654
    /// unreachable, so 1,377 are dead WITH callers — clusters that call each
    /// other and which nothing live calls into. In-degree cannot see those at
    /// any threshold; it needs whole-program reachability.
    ///
    /// Returns `None` when the index records no entry points at all. That is
    /// an index written before entry-point detection existed, and an empty
    /// root set would make EVERYTHING unreachable — the most destructive
    /// possible answer from a tool whose output gets deleted. Unknown, never
    /// a confident everything (rule 1).
    fn reachable_from_entry_points(
        pr: &crate::code_parser::ParseResult,
    ) -> Option<std::collections::HashSet<String>> {
        if pr.entry_points.is_empty() {
            return None;
        }
        let key = |file: &str, name: &str| format!("{file}::{name}");

        // Forward edges, resolved only: an unresolved callee has no known
        // target, so following it would invent reachability.
        let mut forward: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for cs in &pr.call_sites {
            if let Some(dst) = cs.callee_file.as_deref() {
                forward
                    .entry(key(&cs.caller_file, &cs.caller_name))
                    .or_default()
                    .push(key(dst, &cs.callee_name));
            }
        }

        let mut seen: std::collections::HashSet<String> = pr
            .entry_points
            .iter()
            .map(|e| key(&e.file, &e.name))
            .collect();
        let mut queue: std::collections::VecDeque<String> = seen.iter().cloned().collect();
        while let Some(u) = queue.pop_front() {
            if let Some(vs) = forward.get(&u) {
                for v in vs {
                    if seen.insert(v.clone()) {
                        queue.push_back(v.clone());
                    }
                }
            }
        }
        Some(seen)
    }

    /// Files that dispatch to a function by a name assembled at runtime.
    ///
    /// These are the constructs that make a call graph incomplete in a way
    /// no parser can fix: `getattr`, `eval`, `importlib`, a string-keyed
    /// dict of callables, `Reflect.get`, `method_missing`. Their presence
    /// does not say WHICH function is reached — only that "no callers" has
    /// stopped meaning "unreachable".
    ///
    /// Whole-token matched (rule 7): `getattr(` not `getattr`, so a
    /// variable named `my_getattribute` does not trip it.
    fn reflective_dispatch_sites(pr: &crate::code_parser::ParseResult) -> Vec<String> {
        const MARKERS: &[&str] = &[
            "getattr(",
            "setattr(",
            "importlib.import_module(",
            "__import__(",
            "globals()[",
            "locals()[",
            "eval(",
            "exec(",
            "Reflect.get(",
            "method_missing",
            "send(:",
            "public_send(",
        ];
        let mut files: Vec<String> = pr
            .entities
            .iter()
            .filter(|e| MARKERS.iter().any(|m| e.body.contains(m)))
            .map(|e| e.file.clone())
            .collect();
        files.sort();
        files.dedup();
        files
    }

    fn local_dead_code(&self, repo: &str) -> Result<String, String> {
        let pr = self.load_parse_index(repo)?;
        self.render_dead_code(&pr)
    }

    /// Render the dead-code answer from an already-loaded index, so the
    /// reflective-dispatch warning is testable without writing to
    /// `~/.savants`. This is the production rendering path, not a copy.
    pub(crate) fn render_dead_code(
        &self,
        pr: &crate::code_parser::ParseResult,
    ) -> Result<String, String> {
        self.render_dead_code_filtered(pr, None, 200)
    }

    /// Render candidates with the path/limit filters the MCP schema has always
    /// advertised. Before this, `file` was ignored and the output stopped at 30,
    /// so a real repo could never see its full candidate list.
    pub(crate) fn render_dead_code_filtered(
        &self,
        pr: &crate::code_parser::ParseResult,
        file_filter: Option<&str>,
        limit: usize,
    ) -> Result<String, String> {
        // Reachability when the index supports it; in-degree only as the
        // documented fallback for an older index.
        let reachable = Self::reachable_from_entry_points(pr);

        // DELIBERATELY not language-filtered, unlike callers/blast_radius/
        // where_used. Here the errors run the other way: a cross-language
        // edge makes a function look CALLED, so filtering it out would move
        // entities INTO the dead list. The output of this tool gets deleted.
        //
        // Suppressing a false "live" to gain a true "dead" is a bad trade
        // when the loss is someone deleting working code, so this stays
        // conservative and over-reports liveness. The 42% dead-code rate on
        // this repo is an artifact of 59% unresolved edges and is a
        // resolution problem, not a filtering one.
        let called: std::collections::HashSet<&str> = pr.call_sites.iter()
            .map(|cs| cs.callee_name.as_str())
            .collect();
        // Name heuristics for the FALLBACK arm only (an index with no
        // recorded entry points). Deliberately generic: `poll_telegram` and
        // `scan_loop` used to be here, carried over from a different project,
        // and `poll_telegram` occurred zero times in this repo. A hardcoded
        // name list is wrong by default on any repo but the one it was
        // written against — which is why detection now reads attributes
        // instead. See `the_fallback_list_names_nothing_project_specific`.
        let entry_points = [
            "main", "run", "start", "init", "setup", "app", "handler",
            "lambda_handler", "entrypoint", "serve",
        ];
        let dead: Vec<_> = pr
            .entities
            .iter()
            .filter(|e| {
                if e.kind != "function" || e.name.starts_with('_') || e.file.contains("test") {
                    return false;
                }
                if let Some(path) = file_filter {
                    if !e.file.contains(path) {
                        return false;
                    }
                }
                match reachable.as_ref() {
                    // Reachability: unreachable from any entry point. This is
                    // the real question, and it finds dead subgraphs that
                    // in-degree cannot.
                    Some(live) => !live.contains(&format!("{}::{}", e.file, e.name)),
                    // Fallback for an index with no entry points recorded.
                    // Keeps the old name heuristics, which exist only to stop
                    // this arm drowning the reader.
                    None => {
                        !called.contains(e.name.as_str())
                            && !entry_points.contains(&e.name.as_str())
                            && !e.name.ends_with("_handler")
                            && !e.name.starts_with("on_")
                    }
                }
            })
            .collect();
        if dead.is_empty() {
            return Ok("No zero-caller/unreachable candidates found.".to_string());
        }

        // 2026-10-27: a Python fixture where `worker.py` reaches a handler via
        // `getattr(handlers, PREFIX + job["mode"])` was reported as dead with
        // full confidence. grep found only the definition and said nothing;
        // this tool found no callers and RECOMMENDED DELETION. Silence is
        // survivable, a confident wrong recommendation is not — this list is
        // what a customer acts on.
        //
        // No static analysis can resolve a name built at runtime. So when the
        // repo contains reflective dispatch at all, say that the list is a
        // starting point rather than a verdict (rule 1: unknown, not no).
        let reflective = Self::reflective_dispatch_sites(&pr);

        let mut lines = vec![format!("=== Zero-caller / unreachable candidates ({}) ===", dead.len())];
        match reachable.as_ref() {
            Some(live) => {
                // Reachability is only as complete as edge resolution. The BFS
                // can follow a resolved edge and nothing else, so an
                // unresolved call makes its target look unreachable. Measured
                // on this repo: 11% of edges resolve, and 28% of the list
                // below is named by an edge the walk could not traverse.
                //
                // Report the coverage, because an "unreachable" count computed
                // from a fraction of the edges is an UPPER bound, not a
                // finding (rule 1 and rule 5).
                let resolved = pr
                    .call_sites
                    .iter()
                    .filter(|c| c.callee_file.is_some())
                    .count();
                let total = pr.call_sites.len().max(1);
                let pct = 100 * resolved / total;
                lines.push(format!(
                    "(UNREACHABLE from {} detected entry point(s); {} functions reachable)",
                    pr.entry_points.len(),
                    live.len()
                ));
                if pct < 80 {
                    // Name the unresolved-callee overlap outright: these are
                    // the rows most likely to be wrong.
                    let unresolved_names: std::collections::HashSet<&str> = pr
                        .call_sites
                        .iter()
                        .filter(|c| c.callee_file.is_none())
                        .map(|c| c.callee_name.as_str())
                        .collect();
                    let masked = dead
                        .iter()
                        .filter(|e| unresolved_names.contains(e.name.as_str()))
                        .count();
                    lines.push(format!(
                        "  UPPER BOUND, not a finding: only {pct}% of call edges resolve to a \
                         definition, and the walk can follow no others. {masked} of the {} rows \
                         below are named by an unresolved edge somewhere in the repo, so they \
                         may well be live. Treat this list as a shortlist to verify, never as a \
                         delete list.",
                        dead.len()
                    ));
                }
            }
            None => lines.push(
                "(NO ENTRY POINTS in this index, so this is the weaker \
                 in-degree answer: \"has no callers\", not \"cannot be \
                 reached\". A function called only by other dead functions \
                 will NOT appear. Reindex with `savants up` for reachability.)"
                    .to_string(),
            ),
        }
        if !reflective.is_empty() {
            lines.push(String::new());
            lines.push(format!(
                "  WARNING: {} file(s) in this repo call functions by a name built \
                 at runtime ({}). No static index can see those edges, so a \
                 function listed below may be REACHED AND LIVE. Confirm each one \
                 before deleting — `grep -rn` for the bare name, and check for \
                 string-keyed registries.",
                reflective.len(),
                reflective
                    .iter()
                    .take(3)
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            lines.push(String::new());
        }
        let shown = if limit == 0 { dead.len() } else { dead.len().min(limit) };
        for e in dead.iter().take(shown) {
            lines.push(format!("  {}:{} {}() - candidate", e.file, e.line, e.name));
        }
        if shown < dead.len() {
            lines.push(format!(
                "  ... and {} more (re-run with limit: 0 or a larger limit)",
                dead.len() - shown
            ));
        }
        Ok(lines.join("\n"))
    }

    fn local_risk(&self, function: &str, repo: &str) -> Result<String, String> {
        let pr = self.load_parse_index(repo)?;
        let candidates: Vec<_> = pr.entities.iter()
            .filter(|e| e.name == function && e.kind != "import")
            .collect();
        let entity = if candidates.len() > 1 {
            candidates.iter().max_by_key(|e| {
                pr.call_sites.iter().filter(|cs| cs.callee_name == function).count()
            }).copied()
        } else {
            candidates.first().copied()
        };

        let caller_count = pr.call_sites.iter()
            .filter(|cs| cs.callee_name == function)
            .map(|cs| format!("{}:{}", cs.caller_file, cs.caller_name))
            .collect::<std::collections::HashSet<_>>()
            .len();

        let callee_count = entity.map(|e| {
            pr.call_sites.iter()
                .filter(|cs| cs.caller_name == function && cs.caller_file == e.file)
                .map(|cs| &cs.callee_name)
                .collect::<std::collections::HashSet<_>>()
                .len()
        }).unwrap_or(0);

        let body_len = entity.map(|e| e.body.len()).unwrap_or(0);
        let complexity = if body_len > 2000 { "high" } else if body_len > 500 { "medium" } else { "low" };

        let risk = if caller_count > 10 { 8 }
            else if caller_count > 5 { 6 }
            else if caller_count > 2 { 4 }
            else { 2 };

        let file = entity.map(|e| e.file.as_str()).unwrap_or("unknown");
        Ok(format!(
            "=== Risk assessment: {} ===\n\
             File: {}\n\
             Risk score: {}/10\n\
             Direct callers: {} (blast radius indicator)\n\
             Direct callees: {} (coupling indicator)\n\
             Body complexity: {} ({} chars)\n\
             Recommendation: {}",
            function, file, risk, caller_count, callee_count, complexity, body_len,
            if risk >= 7 { "HIGH RISK - test thoroughly before changing" }
            else if risk >= 4 { "MODERATE RISK - review callers before changing" }
            else { "LOW RISK - few dependents" }
        ))
    }

    // ---------------------------------------------------------------
    // Tool implementations
    // ---------------------------------------------------------------

    fn tool_graph_stats(&self) -> Result<String, String> {
        let nodes = self.query_text(self.require_graph()?, "MATCH (n) RETURN count(n)", &[])?;
        let edges = self.query_text(self.require_graph()?, "MATCH ()-[r]->() RETURN count(r)", &[])?;
        let n = nodes.first().and_then(|r| r.first()).map(|v| v.as_i64()).unwrap_or(0);
        let e = edges.first().and_then(|r| r.first()).map(|v| v.as_i64()).unwrap_or(0);
        Ok(format!("Nodes: {}, Edges: {}", n, e))
    }

    fn tool_cluster_state(&self, args: &Value) -> Result<String, String> {
        let cluster = arg_str(args, "cluster")?;
        let c = self.k8s_client(&cluster)?;

        let count_q = |label: &str| -> i64 {
            self.query_text(&c, &format!("MATCH (n:{}) RETURN count(n)", label), &[])
                .ok()
                .and_then(|r| r.first().and_then(|row| row.first().map(|v| v.as_i64())))
                .unwrap_or(0)
        };

        let ns_count = count_q("K8sNamespace");
        let deploy_count = count_q("K8sDeployment");
        let pod_total = count_q("K8sPod");
        let svc_count = count_q("K8sService");
        let cm_count = count_q("K8sConfigMap");
        let sec_count = count_q("K8sSecret");

        if ns_count == 0 {
            return Ok(format!(
                "Cluster '{}' has no data yet. Run the K8s ingestor to populate it first.",
                cluster
            ));
        }

        // Pod count by status
        let status_rows = self.query_text(
            &c,
            "MATCH (p:K8sPod) RETURN p.status, count(p) ORDER BY count(p) DESC",
            &[],
        )?;
        let status_breakdown: Vec<String> = status_rows
            .iter()
            .map(|r| format!("    {:4}  {}", r.get(1).map(|v| v.as_i64()).unwrap_or(0), r.first().map(|v| v.as_str()).unwrap_or("?")))
            .collect();

        // Top namespaces by workload
        let top_ns = self.query_text(
            &c,
            "MATCH (n:K8sNamespace)-[:CONTAINS]->(p:K8sPod) \
             RETURN n.name, count(p) AS pods ORDER BY pods DESC LIMIT 10",
            &[],
        )?;
        let top_ns_str: Vec<String> = top_ns
            .iter()
            .map(|r| format!("    {:4}  {}", r.get(1).map(|v| v.as_i64()).unwrap_or(0), r.first().map(|v| v.as_str()).unwrap_or("?")))
            .collect();

        Ok(format!(
            "Cluster: {}\n\n\
             Resource counts:\n\
             \x20 Namespaces:   {}\n\
             \x20 Deployments:  {}\n\
             \x20 Pods:         {}\n\
             \x20 Services:     {}\n\
             \x20 ConfigMaps:   {}\n\
             \x20 Secrets:      {}\n\n\
             Pods by status:\n{}\n\n\
             Top namespaces by workload:\n{}",
            cluster, ns_count, deploy_count, pod_total, svc_count, cm_count, sec_count,
            status_breakdown.join("\n"),
            top_ns_str.join("\n"),
        ))
    }

    fn tool_list_pods(&self, args: &Value) -> Result<String, String> {
        let cluster = arg_str(args, "cluster")?;
        let c = self.k8s_client(&cluster)?;

        let mut where_clauses = Vec::new();
        let mut params: Vec<(&str, &str)> = Vec::new();

        let ns_val = args.get("namespace").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let status_val = args.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let name_val = args.get("name_contains").and_then(|v| v.as_str()).unwrap_or("").to_string();

        if !ns_val.is_empty() {
            where_clauses.push("p.namespace = $namespace");
        }
        if !status_val.is_empty() {
            where_clauses.push("p.status = $status");
        }
        if !name_val.is_empty() {
            where_clauses.push("p.name CONTAINS $name_contains");
        }

        let where_clause = if where_clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", where_clauses.join(" AND "))
        };

        // Build params - we need owned strings but params needs &str references
        let mut param_vec: Vec<(String, String)> = Vec::new();
        if !ns_val.is_empty() {
            param_vec.push(("namespace".to_string(), ns_val));
        }
        if !status_val.is_empty() {
            param_vec.push(("status".to_string(), status_val));
        }
        if !name_val.is_empty() {
            param_vec.push(("name_contains".to_string(), name_val));
        }
        let params_ref: Vec<(&str, &str)> = param_vec.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

        let query = format!(
            "MATCH (p:K8sPod){} \
             RETURN p.namespace, p.name, p.status, p.image, p.restart_count, \
             p.owner_kind, p.owner_name ORDER BY p.namespace, p.name LIMIT 100",
            where_clause
        );

        let rows = self.query_text(&c, &query, &params_ref)?;

        if rows.is_empty() {
            return Ok("No pods found matching filters.".to_string());
        }

        let mut lines = vec![format!("Found {} pods:", rows.len())];
        for r in &rows {
            let ns = r.get(0).map(|v| v.as_str()).unwrap_or("?");
            let name = r.get(1).map(|v| v.as_str()).unwrap_or("?");
            let st = r.get(2).map(|v| v.as_str()).unwrap_or("?");
            let img = r.get(3).map(|v| v.as_str()).unwrap_or("");
            let rc = r.get(4).map(|v| v.as_i64()).unwrap_or(0);
            let okind = r.get(5).map(|v| v.as_str()).unwrap_or("");
            let oname = r.get(6).map(|v| v.as_str()).unwrap_or("");

            let owner = if !okind.is_empty() { format!(" <- {}/{}", okind, oname) } else { String::new() };
            let restarts = if rc > 0 { format!(" (restarts={})", rc) } else { String::new() };
            lines.push(format!("  [{:15}] {}/{}{}{}", st, ns, name, owner, restarts));
            if !img.is_empty() {
                lines.push(format!("    image: {}", img));
            }
        }
        if rows.len() >= 100 {
            lines.push("  (limit reached, refine filters to see more)".to_string());
        }
        Ok(lines.join("\n"))
    }

    fn tool_pod_story(&self, args: &Value) -> Result<String, String> {
        let cluster = arg_str(args, "cluster")?;
        let c = self.k8s_client(&cluster)?;

        let pod = args.get("pod").and_then(|v| v.as_str());
        let namespace = args.get("namespace").and_then(|v| v.as_str());
        let since_minutes = args.get("since_minutes").and_then(|v| v.as_i64()).unwrap_or(60);
        let min_severity = args.get("min_severity").and_then(|v| v.as_str()).unwrap_or("WARN");
        let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(15);

        let sev_rank = |s: &str| -> i32 {
            match s.to_uppercase().as_str() {
                "INFO" => 0,
                "WARN" => 1,
                "ERROR" => 2,
                "FATAL" => 3,
                _ => 0,
            }
        };
        let min_rank = sev_rank(min_severity);
        let allowed: Vec<&str> = ["INFO", "WARN", "ERROR", "FATAL"]
            .iter()
            .copied()
            .filter(|s| sev_rank(s) >= min_rank)
            .collect();

        // Build dynamic WHERE + params
        let mut where_parts = vec![
            format!("e.cluster = '{}'", escape_cypher(&cluster)),
        ];
        // Severity filter inline (memory engine param lists are tricky)
        let allowed_str = allowed.iter().map(|s| format!("'{}'", s)).collect::<Vec<_>>().join(", ");
        where_parts.push(format!("e.severity IN [{}]", allowed_str));

        if let Some(p) = pod {
            where_parts.push(format!("e.pod = '{}'", escape_cypher(p)));
        }
        if let Some(ns) = namespace {
            where_parts.push(format!("e.namespace = '{}'", escape_cypher(ns)));
        }
        if since_minutes > 0 {
            let since_ts = now_unix() - (since_minutes as f64 * 60.0);
            where_parts.push(format!("e.last_seen >= {}", since_ts));
        }

        let where_clause = where_parts.join(" AND ");
        let query = format!(
            "MATCH (e:LogEvent) WHERE {} \
             RETURN e.pod, e.namespace, e.severity, e.count, \
                    e.template_text, e.example_lines, \
                    e.first_seen, e.last_seen, e.pod_deleted_at \
             ORDER BY CASE e.severity \
                        WHEN 'FATAL' THEN 3 \
                        WHEN 'ERROR' THEN 2 \
                        WHEN 'WARN' THEN 1 \
                        ELSE 0 END DESC, e.count DESC \
             LIMIT {}",
            where_clause, limit,
        );
        let rows = self.query_text(&c, &query, &[])?;

        // Histogram
        let hist_query = format!(
            "MATCH (e:LogEvent) WHERE {} \
             RETURN e.severity, count(e), sum(e.count), count(DISTINCT e.pod)",
            where_clause,
        );
        let hist = self.query_text(&c, &hist_query, &[]).unwrap_or_default();

        // Scope string
        let mut scope = Vec::new();
        if let Some(p) = pod { scope.push(format!("pod={}", p)); }
        if let Some(ns) = namespace { scope.push(format!("namespace={}", ns)); }
        if since_minutes > 0 { scope.push(format!("last {}m", since_minutes)); }
        let scope_str = if scope.is_empty() { "cluster-wide".to_string() } else { scope.join(", ") };

        let mut lines = vec![
            format!("# Log story for {} ({})", cluster, scope_str),
            String::new(),
        ];

        if rows.is_empty() {
            // Check if there's data outside the time window — don't penalize
            // for querying a narrow range when data exists further back
            if since_minutes > 0 {
                let check = c.query(
                    "MATCH (e:LogEvent) WHERE e.severity IN ['ERROR','FATAL'] RETURN min(e.last_seen), max(e.last_seen), count(e)",
                    &[],
                );
                if let Ok(ref r) = check {
                    if let Some(row) = r.rows.first() {
                        let count = row.get(2).map(|v| v.as_i64()).unwrap_or(0);
                        if count > 0 {
                            let oldest = row.get(0).map(|v| v.as_f64()).unwrap_or(0.0);
                            let newest = row.get(1).map(|v| v.as_f64()).unwrap_or(0.0);
                            let oldest_ago = ((now_unix() - oldest) / 60.0) as i64;
                            let newest_ago = ((now_unix() - newest) / 60.0) as i64;
                            lines.push(format!(
                                "No events in the last {} minutes, but {} events exist from {}–{} minutes ago. \
                                 Try `since_minutes: {}` or `since_minutes: 0` to see them.",
                                since_minutes, count, oldest_ago, newest_ago,
                                newest_ago + 10,
                            ));
                            return Ok(lines.join("\n"));
                        }
                    }
                }
            }
            lines.push(
                "No significant log events found. Either the log watcher \
                 isn't running, the filters excluded everything, or the pod \
                 is actually healthy.".to_string(),
            );
            return Ok(lines.join("\n"));
        }

        let total_templates: i64 = hist.iter().map(|r| r.get(1).map(|v| v.as_i64()).unwrap_or(0)).sum();
        let total_occurrences: i64 = hist.iter().map(|r| r.get(2).map(|v| v.as_i64()).unwrap_or(0)).sum();
        let total_pods: i64 = hist.iter().map(|r| r.get(3).map(|v| v.as_i64()).unwrap_or(0)).max().unwrap_or(0);
        lines.push(format!(
            "**Summary:** {} distinct templates, {} total occurrences, across {} pods",
            total_templates, total_occurrences, total_pods,
        ));

        let hist_str: Vec<String> = hist.iter().map(|r| {
            format!("{}={}", r.first().map(|v| v.as_str()).unwrap_or("?"), r.get(1).map(|v| v.as_i64()).unwrap_or(0))
        }).collect();
        lines.push(format!("**Severity:** {}", hist_str.join(", ")));
        lines.push(String::new());

        lines.push(format!("## Top {} events (by severity, then volume)", rows.len()));
        lines.push(String::new());

        let now_ts = now_unix();
        for (i, r) in rows.iter().enumerate() {
            let pod_name = r.get(0).map(|v| v.as_str()).unwrap_or("?");
            let ns = r.get(1).map(|v| v.as_str()).unwrap_or("?");
            let sev = r.get(2).map(|v| v.as_str()).unwrap_or("?");
            let cnt = r.get(3).map(|v| v.as_i64()).unwrap_or(0);
            let tmpl = r.get(4).map(|v| v.as_str()).unwrap_or("");
            let examples = r.get(5).map(|v| v.as_str()).unwrap_or("");
            let _first_seen = r.get(6).map(|v| v.as_f64()).unwrap_or(0.0);
            let last_seen = r.get(7).map(|v| v.as_f64()).unwrap_or(0.0);
            let deleted_at = r.get(8);

            let mut tombstone = String::new();
            if let Some(da) = deleted_at {
                if !da.is_null() {
                    let ago = (now_ts - da.as_f64()) as i64;
                    let mins = ago / 60;
                    tombstone = if mins > 0 {
                        format!(" (pod deleted {}m ago)", mins)
                    } else {
                        " (pod just deleted)".to_string()
                    };
                }
            }

            lines.push(format!(
                "### {}. [{}] {}/{}{} -- {} occurrences",
                i + 1, sev, ns, pod_name, tombstone, cnt,
            ));
            if !tmpl.is_empty() {
                let short = if tmpl.len() > 200 { &tmpl[..200] } else { tmpl };
                lines.push(format!("Template: `{}`", short));
            }
            if !examples.is_empty() {
                lines.push("Example:".to_string());
                let short = if examples.len() > 250 { &examples[..250] } else { examples };
                lines.push(format!("    {}", short));
            }
            if last_seen > 0.0 {
                lines.push(format!("Last seen: {}", format_timestamp(last_seen)));
            }
            lines.push(String::new());
        }

        // Mentions summary
        let mentions_query = format!(
            "MATCH (e:LogEvent) WHERE {} \
             MATCH (e)-[:MENTIONS]->(x) \
             RETURN labels(x)[0], x.name, x.namespace, count(DISTINCT e) \
             ORDER BY count(DISTINCT e) DESC LIMIT 20",
            where_clause,
        );
        if let Ok(mentions_rows) = self.query_text(&c, &mentions_query, &[]) {
            if !mentions_rows.is_empty() {
                lines.push("## Referenced entities (from log text)".to_string());
                lines.push(String::new());
                for r in &mentions_rows {
                    let label = r.get(0).map(|v| v.as_str()).unwrap_or("?").replace("K8s", "");
                    let ent_name = r.get(1).map(|v| v.as_str()).unwrap_or("?");
                    let ent_ns = r.get(2).map(|v| v.as_str()).unwrap_or("?");
                    let n_events = r.get(3).map(|v| v.as_i64()).unwrap_or(0);
                    lines.push(format!(
                        "- **{}** `{}/{}` -- mentioned by {} event(s)",
                        label, ent_ns, ent_name, n_events,
                    ));
                }
                lines.push(String::new());
            }
        }

        Ok(lines.join("\n"))
    }

    fn tool_host_state(&self, args: &Value) -> Result<String, String> {
        let hostname = args.get("hostname").and_then(|v| v.as_str());

        let host_rows = if let Some(h) = hostname {
            self.query_text(
                self.require_graph()?,
                "MATCH (h:Host {hostname: $hostname}) \
                 RETURN h.hostname, h.os, h.kernel, h.uptime_seconds, \
                        h.cpu_count, h.cpu_percent, h.memory_total_mb, \
                        h.memory_used_mb, h.load_1m, h.load_5m, h.load_15m",
                &[("hostname", h)],
            )?
        } else {
            self.query_text(
                self.require_graph()?,
                "MATCH (h:Host) \
                 RETURN h.hostname, h.os, h.kernel, h.uptime_seconds, \
                        h.cpu_count, h.cpu_percent, h.memory_total_mb, \
                        h.memory_used_mb, h.load_1m, h.load_5m, h.load_15m \
                 ORDER BY h.hostname",
                &[],
            )?
        };

        if host_rows.is_empty() {
            let target = hostname.map(|h| format!("'{}'", h)).unwrap_or("any".to_string());
            return Ok(format!(
                "No Host nodes found for {}. Run the host ingestor to populate host data first.",
                target,
            ));
        }

        let mut lines = Vec::new();
        for row in &host_rows {
            let h_name = row.get(0).map(|v| v.as_str()).unwrap_or("?");
            let os_name = row.get(1).map(|v| v.as_str()).unwrap_or("unknown");
            let kernel = row.get(2).map(|v| v.as_str()).unwrap_or("unknown");
            let uptime_s = row.get(3).map(|v| v.as_i64()).unwrap_or(0);
            let cpu_count = row.get(4).map(|v| v.as_i64()).unwrap_or(0);
            let cpu_pct = row.get(5).map(|v| v.as_f64()).unwrap_or(0.0);
            let mem_total = row.get(6).map(|v| v.as_f64()).unwrap_or(0.0);
            let mem_used = row.get(7).map(|v| v.as_f64()).unwrap_or(0.0);
            let load1 = row.get(8).map(|v| v.as_f64()).unwrap_or(0.0);
            let load5 = row.get(9).map(|v| v.as_f64()).unwrap_or(0.0);
            let load15 = row.get(10).map(|v| v.as_f64()).unwrap_or(0.0);

            let days = uptime_s / 86400;
            let hours = (uptime_s % 86400) / 3600;
            let uptime_str = format!("{}d {}h", days, hours);
            let mem_pct = if mem_total > 0.0 {
                format!("{:.1}%", mem_used / mem_total * 100.0)
            } else {
                "N/A".to_string()
            };

            lines.push(format!("Host: {}", h_name));
            lines.push(format!("  OS:           {}", os_name));
            lines.push(format!("  Kernel:       {}", kernel));
            lines.push(format!("  Uptime:       {}", uptime_str));
            lines.push(format!("  CPU:          {} cores, {:.1}% used", cpu_count, cpu_pct));
            lines.push(format!("  Memory:       {:.0}/{:.0} MB ({})", mem_used, mem_total, mem_pct));
            lines.push(format!("  Load avg:     {:.2} / {:.2} / {:.2}", load1, load5, load15));
            lines.push(String::new());

            // Disk usage
            let disk_rows = self.query_text(
                self.require_graph()?,
                "MATCH (h:Host {hostname: $hostname})-[:HAS_DISK]->(d:HostDisk) \
                 RETURN d.mountpoint, d.device, d.total_gb, d.used_gb, d.percent \
                 ORDER BY d.percent DESC",
                &[("hostname", h_name)],
            ).unwrap_or_default();
            if !disk_rows.is_empty() {
                lines.push("  Disks:".to_string());
                for dr in &disk_rows {
                    let mount = dr.get(0).map(|v| v.as_str()).unwrap_or("?");
                    let total = dr.get(2).map(|v| v.as_f64()).unwrap_or(0.0);
                    let used = dr.get(3).map(|v| v.as_f64()).unwrap_or(0.0);
                    let pct = dr.get(4).map(|v| v.as_f64()).unwrap_or(0.0);
                    let warn = if pct > 90.0 { " !!" } else { "" };
                    lines.push(format!("    {:<20} {:.0}/{:.0} GB ({:.0}% used){}", mount, used, total, pct, warn));
                }
            } else {
                lines.push("  Disks: (none in graph)".to_string());
            }
            lines.push(String::new());

            // Failed systemd units
            let failed_rows = self.query_text(
                self.require_graph()?,
                "MATCH (h:Host {hostname: $hostname})-[:HAS_UNIT]->(u:SystemdUnit) \
                 WHERE u.active_state = 'failed' \
                 RETURN u.name, u.sub_state, u.description ORDER BY u.name",
                &[("hostname", h_name)],
            ).unwrap_or_default();
            if !failed_rows.is_empty() {
                lines.push(format!("  Failed systemd units ({}):", failed_rows.len()));
                for fr in &failed_rows {
                    let unit_name = fr.get(0).map(|v| v.as_str()).unwrap_or("?");
                    let sub = fr.get(1).map(|v| v.as_str()).unwrap_or("failed");
                    lines.push(format!("    x {} ({})", unit_name, sub));
                    if let Some(desc) = fr.get(2) {
                        let d = desc.as_str();
                        if !d.is_empty() {
                            lines.push(format!("      {}", d));
                        }
                    }
                }
            } else {
                lines.push("  Failed systemd units: none".to_string());
            }
            lines.push(String::new());

            // Top 10 processes by memory
            let proc_rows = self.query_text(
                self.require_graph()?,
                "MATCH (h:Host {hostname: $hostname})-[:RUNS]->(p:HostProcess) \
                 RETURN p.pid, p.name, p.memory_mb, p.cpu_pct, p.user \
                 ORDER BY p.memory_mb DESC LIMIT 10",
                &[("hostname", h_name)],
            ).unwrap_or_default();
            if !proc_rows.is_empty() {
                lines.push("  Top 10 processes by memory:".to_string());
                for pr in &proc_rows {
                    let pid = pr.get(0).map(|v| v.as_i64()).unwrap_or(0);
                    let pname = pr.get(1).map(|v| v.as_str()).unwrap_or("?");
                    let mem_mb = pr.get(2).map(|v| v.as_f64()).unwrap_or(0.0);
                    let proc_cpu = pr.get(3).map(|v| v.as_f64()).unwrap_or(0.0);
                    let user = pr.get(4).map(|v| v.as_str()).unwrap_or("?");
                    lines.push(format!(
                        "    PID {:>6}  {:<25} {:.0} MB  {:.1}% CPU  ({})",
                        pid, pname, mem_mb, proc_cpu, user,
                    ));
                }
            } else {
                lines.push("  Top processes: (none in graph)".to_string());
            }
            lines.push(String::new());
        }

        Ok(lines.join("\n"))
    }

    fn tool_host_story(&self, args: &Value) -> Result<String, String> {
        let hostname = args.get("hostname").and_then(|v| v.as_str());
        let since_minutes = args.get("since_minutes").and_then(|v| v.as_i64()).unwrap_or(60);
        let min_severity = args.get("min_severity").and_then(|v| v.as_str()).unwrap_or("WARN");
        let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(15);

        let sev_rank = |s: &str| -> i32 {
            match s.to_uppercase().as_str() { "INFO" => 0, "WARN" => 1, "ERROR" => 2, "FATAL" => 3, _ => 0 }
        };
        let min_rank = sev_rank(min_severity);
        let allowed: Vec<&str> = ["INFO", "WARN", "ERROR", "FATAL"]
            .iter().copied().filter(|s| sev_rank(s) >= min_rank).collect();
        let allowed_str = allowed.iter().map(|s| format!("'{}'", s)).collect::<Vec<_>>().join(", ");

        // HostLogEvent query
        let mut log_where = vec![format!("e.severity IN [{}]", allowed_str)];
        if let Some(h) = hostname {
            log_where.push(format!("e.hostname = '{}'", escape_cypher(h)));
        }
        if since_minutes > 0 {
            let since_ts = now_unix() - (since_minutes as f64 * 60.0);
            log_where.push(format!("e.last_seen >= {}", since_ts));
        }
        let log_where_clause = log_where.join(" AND ");

        let log_query = format!(
            "MATCH (e:HostLogEvent) WHERE {} \
             RETURN e.hostname, e.source, e.severity, e.count, \
                    e.template_text, e.example_lines, \
                    e.first_seen, e.last_seen \
             ORDER BY CASE e.severity \
                        WHEN 'FATAL' THEN 3 WHEN 'ERROR' THEN 2 \
                        WHEN 'WARN' THEN 1 ELSE 0 END DESC, e.count DESC \
             LIMIT {}",
            log_where_clause, limit,
        );
        let log_rows = self.query_text(self.require_graph()?, &log_query, &[]).unwrap_or_default();

        // KernelEvent query
        let mut kern_where = vec![format!("k.severity IN [{}]", allowed_str)];
        if let Some(h) = hostname {
            kern_where.push(format!("k.hostname = '{}'", escape_cypher(h)));
        }
        if since_minutes > 0 {
            let since_ts = now_unix() - (since_minutes as f64 * 60.0);
            kern_where.push(format!("k.last_seen >= {}", since_ts));
        }
        let kern_where_clause = kern_where.join(" AND ");

        let kern_query = format!(
            "MATCH (k:KernelEvent) WHERE {} \
             RETURN k.hostname, k.facility, k.severity, k.count, \
                    k.template_text, k.example_lines, \
                    k.first_seen, k.last_seen \
             ORDER BY CASE k.severity \
                        WHEN 'FATAL' THEN 3 WHEN 'ERROR' THEN 2 \
                        WHEN 'WARN' THEN 1 ELSE 0 END DESC, k.count DESC \
             LIMIT {}",
            kern_where_clause, limit,
        );
        let kern_rows = self.query_text(self.require_graph()?, &kern_query, &[]).unwrap_or_default();

        // Histograms
        let log_hist = self.query_text(
            self.require_graph()?,
            &format!(
                "MATCH (e:HostLogEvent) WHERE {} \
                 RETURN e.severity, count(e), sum(e.count), count(DISTINCT e.hostname)",
                log_where_clause,
            ),
            &[],
        ).unwrap_or_default();

        let kern_hist = self.query_text(
            self.require_graph()?,
            &format!(
                "MATCH (k:KernelEvent) WHERE {} \
                 RETURN k.severity, count(k), sum(k.count), count(DISTINCT k.hostname)",
                kern_where_clause,
            ),
            &[],
        ).unwrap_or_default();

        // Build output
        let mut scope = Vec::new();
        if let Some(h) = hostname { scope.push(format!("host={}", h)); }
        if since_minutes > 0 { scope.push(format!("last {}m", since_minutes)); }
        let scope_str = if scope.is_empty() { "all hosts".to_string() } else { scope.join(", ") };

        let mut lines = vec![
            format!("# Host story ({})", scope_str),
            String::new(),
        ];

        if log_rows.is_empty() && kern_rows.is_empty() {
            lines.push(
                "No significant host events found. Either the host log watcher \
                 isn't running, the filters excluded everything, or the host \
                 is actually healthy.".to_string(),
            );
            return Ok(lines.join("\n"));
        }

        let total_templates: i64 =
            log_hist.iter().map(|r| r.get(1).map(|v| v.as_i64()).unwrap_or(0)).sum::<i64>()
            + kern_hist.iter().map(|r| r.get(1).map(|v| v.as_i64()).unwrap_or(0)).sum::<i64>();
        let total_occurrences: i64 =
            log_hist.iter().map(|r| r.get(2).map(|v| v.as_i64()).unwrap_or(0)).sum::<i64>()
            + kern_hist.iter().map(|r| r.get(2).map(|v| v.as_i64()).unwrap_or(0)).sum::<i64>();
        let total_hosts = std::cmp::max(
            log_hist.iter().map(|r| r.get(3).map(|v| v.as_i64()).unwrap_or(0)).max().unwrap_or(0),
            kern_hist.iter().map(|r| r.get(3).map(|v| v.as_i64()).unwrap_or(0)).max().unwrap_or(0),
        );

        lines.push(format!(
            "**Summary:** {} distinct templates, {} total occurrences, across {} host(s)",
            total_templates, total_occurrences, total_hosts,
        ));
        lines.push(String::new());

        // HostLogEvent details
        if !log_rows.is_empty() {
            lines.push(format!("## Host log events (top {})", log_rows.len()));
            lines.push(String::new());
            for (i, r) in log_rows.iter().enumerate() {
                let h_name = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let source = r.get(1).map(|v| v.as_str()).unwrap_or("unknown");
                let sev = r.get(2).map(|v| v.as_str()).unwrap_or("?");
                let cnt = r.get(3).map(|v| v.as_i64()).unwrap_or(0);
                let tmpl = r.get(4).map(|v| v.as_str()).unwrap_or("");
                let examples = r.get(5).map(|v| v.as_str()).unwrap_or("");
                let last_seen = r.get(7).map(|v| v.as_f64()).unwrap_or(0.0);

                lines.push(format!("### {}. [{}] {} ({}) -- {} occurrences", i + 1, sev, h_name, source, cnt));
                if !tmpl.is_empty() {
                    let short = if tmpl.len() > 200 { &tmpl[..200] } else { tmpl };
                    lines.push(format!("Template: `{}`", short));
                }
                if !examples.is_empty() {
                    lines.push("Example:".to_string());
                    let short = if examples.len() > 250 { &examples[..250] } else { examples };
                    lines.push(format!("    {}", short));
                }
                if last_seen > 0.0 {
                    lines.push(format!("Last seen: {}", format_timestamp(last_seen)));
                }
                lines.push(String::new());
            }
        }

        // KernelEvent details
        if !kern_rows.is_empty() {
            lines.push(format!("## Kernel events (top {})", kern_rows.len()));
            lines.push(String::new());
            for (i, r) in kern_rows.iter().enumerate() {
                let h_name = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let facility = r.get(1).map(|v| v.as_str()).unwrap_or("unknown");
                let sev = r.get(2).map(|v| v.as_str()).unwrap_or("?");
                let cnt = r.get(3).map(|v| v.as_i64()).unwrap_or(0);
                let tmpl = r.get(4).map(|v| v.as_str()).unwrap_or("");
                let examples = r.get(5).map(|v| v.as_str()).unwrap_or("");
                let last_seen = r.get(7).map(|v| v.as_f64()).unwrap_or(0.0);

                lines.push(format!("### {}. [{}] {} (kern/{}) -- {} occurrences", i + 1, sev, h_name, facility, cnt));
                if !tmpl.is_empty() {
                    let short = if tmpl.len() > 200 { &tmpl[..200] } else { tmpl };
                    lines.push(format!("Template: `{}`", short));
                }
                if !examples.is_empty() {
                    lines.push("Example:".to_string());
                    let short = if examples.len() > 250 { &examples[..250] } else { examples };
                    lines.push(format!("    {}", short));
                }
                if last_seen > 0.0 {
                    lines.push(format!("Last seen: {}", format_timestamp(last_seen)));
                }
                lines.push(String::new());
            }
        }

        Ok(lines.join("\n"))
    }

    fn tool_deployment_info(&self, args: &Value) -> Result<String, String> {
        let cluster = arg_str(args, "cluster")?;
        let namespace = arg_str(args, "namespace")?;
        let name = arg_str(args, "name")?;
        let c = self.k8s_client(&cluster)?;

        let deploy_rows = self.query_text(
            &c,
            "MATCH (d:K8sDeployment {name: $name, namespace: $ns}) \
             RETURN d.kind, d.replicas_desired, d.replicas_ready, \
             d.replicas_available, d.image, d.labels LIMIT 1",
            &[("name", &name), ("ns", &namespace)],
        )?;

        if deploy_rows.is_empty() {
            return Ok(format!(
                "No Deployment/StatefulSet/DaemonSet named '{}' in namespace '{}'.",
                name, namespace,
            ));
        }

        let r = &deploy_rows[0];
        let kind = r.get(0).map(|v| v.as_str()).unwrap_or("Deployment");
        let rd = r.get(1).map(|v| v.as_i64()).unwrap_or(0);
        let rr = r.get(2).map(|v| v.as_i64()).unwrap_or(0);
        let ra = r.get(3).map(|v| v.as_i64()).unwrap_or(0);
        let image = r.get(4).map(|v| v.as_str()).unwrap_or("?");
        let labels = r.get(5).map(|v| v.as_str()).unwrap_or("(none)");

        // Pods belonging to this deployment
        let pod_rows = self.query_text(
            &c,
            "MATCH (p:K8sPod) \
             WHERE p.namespace = $ns AND (p.owner_name STARTS WITH $name OR p.owner_name = $name) \
             RETURN p.name, p.status, p.restart_count, p.node_name",
            &[("ns", &namespace), ("name", &name)],
        )?;

        let mut lines = vec![
            format!("{}: {}/{}", kind, namespace, name),
            format!("  Image:        {}", image),
            format!("  Replicas:     {}/{} ready, {} available", rr, rd, ra),
            format!("  Labels:       {}", labels),
            String::new(),
            format!("Pods ({}):", pod_rows.len()),
        ];

        for pr in &pod_rows {
            let pn = pr.get(0).map(|v| v.as_str()).unwrap_or("?");
            let st = pr.get(1).map(|v| v.as_str()).unwrap_or("?");
            let rc = pr.get(2).map(|v| v.as_i64()).unwrap_or(0);
            let node = pr.get(3).map(|v| v.as_str()).unwrap_or("");
            let restarts = if rc > 0 { format!(" (restarts={})", rc) } else { String::new() };
            let node_str = if !node.is_empty() { format!(" on {}", node) } else { String::new() };
            lines.push(format!("  [{:15}] {}{}{}", st, pn, node_str, restarts));
        }

        Ok(lines.join("\n"))
    }

    fn tool_pod_dependencies(&self, args: &Value) -> Result<String, String> {
        let cluster = arg_str(args, "cluster")?;
        let namespace = arg_str(args, "namespace")?;
        let pod = arg_str(args, "pod")?;
        let c = self.k8s_client(&cluster)?;

        let cm_rows = self.query_text(
            &c,
            "MATCH (p:K8sPod {name: $pod, namespace: $ns})-[:READS]->(cm:K8sConfigMap) \
             RETURN cm.name, cm.key_names",
            &[("pod", &pod), ("ns", &namespace)],
        )?;

        let sec_rows = self.query_text(
            &c,
            "MATCH (p:K8sPod {name: $pod, namespace: $ns})-[:READS]->(sec:K8sSecret) \
             RETURN sec.name, sec.type, sec.key_names",
            &[("pod", &pod), ("ns", &namespace)],
        )?;

        if cm_rows.is_empty() && sec_rows.is_empty() {
            return Ok(format!(
                "Pod {}/{} has no ConfigMap or Secret dependencies (or doesn't exist in context).",
                namespace, pod,
            ));
        }

        let mut lines = vec![
            format!("Dependencies for pod {}/{}:", namespace, pod),
            String::new(),
            format!("ConfigMaps ({}):", cm_rows.len()),
        ];
        for r in &cm_rows {
            let name = r.get(0).map(|v| v.as_str()).unwrap_or("?");
            let keys = r.get(1).map(|v| v.as_str()).unwrap_or("");
            let key_info = if !keys.is_empty() { format!(" [{}]", keys) } else { String::new() };
            lines.push(format!("  * {}{}", name, key_info));
        }
        lines.push(String::new());
        lines.push(format!("Secrets ({}):", sec_rows.len()));
        for r in &sec_rows {
            let name = r.get(0).map(|v| v.as_str()).unwrap_or("?");
            let type_ = r.get(1).map(|v| v.as_str()).unwrap_or("?");
            let keys = r.get(2).map(|v| v.as_str()).unwrap_or("");
            let key_info = if !keys.is_empty() { format!(" [{}]", keys) } else { String::new() };
            lines.push(format!("  * {} ({}){}", name, type_, key_info));
        }

        Ok(lines.join("\n"))
    }

    fn tool_namespace_summary(&self, args: &Value) -> Result<String, String> {
        let cluster = arg_str(args, "cluster")?;
        let namespace = arg_str(args, "namespace")?;
        let c = self.k8s_client(&cluster)?;

        // Verify namespace exists
        let ns_rows = self.query_text(
            &c,
            "MATCH (n:K8sNamespace {name: $ns}) RETURN n.status, n.age_seconds",
            &[("ns", &namespace)],
        )?;
        if ns_rows.is_empty() {
            return Ok(format!("Namespace '{}' not found in cluster data.", namespace));
        }
        let status = ns_rows[0].get(0).map(|v| v.as_str()).unwrap_or("?");
        let age = ns_rows[0].get(1).map(|v| v.as_i64()).unwrap_or(0);

        // Counts
        let count_q = |label: &str, var: &str| -> i64 {
            self.query_text(
                &c,
                &format!(
                    "MATCH (n:K8sNamespace {{name: $ns}})-[:CONTAINS]->({}:{}) RETURN count({})",
                    var, label, var,
                ),
                &[("ns", &*namespace)],
            )
            .ok()
            .and_then(|r| r.first().and_then(|row| row.first().map(|v| v.as_i64())))
            .unwrap_or(0)
        };

        let deploy_count = count_q("K8sDeployment", "d");
        let pod_count = count_q("K8sPod", "p");
        let svc_count = count_q("K8sService", "s");
        let cm_count = count_q("K8sConfigMap", "cm");
        let sec_count = count_q("K8sSecret", "sec");

        // Deployments with health
        let deploys = self.query_text(
            &c,
            "MATCH (n:K8sNamespace {name: $ns})-[:CONTAINS]->(d:K8sDeployment) \
             RETURN d.name, d.kind, d.replicas_ready, d.replicas_desired, d.image \
             ORDER BY d.name",
            &[("ns", &*namespace)],
        ).unwrap_or_default();

        // Pod status breakdown
        let pod_status = self.query_text(
            &c,
            "MATCH (n:K8sNamespace {name: $ns})-[:CONTAINS]->(p:K8sPod) \
             RETURN p.status, count(p) ORDER BY count(p) DESC",
            &[("ns", &*namespace)],
        ).unwrap_or_default();

        let mut lines = vec![
            format!("Namespace: {}", namespace),
            format!("  Status:       {}", status),
            format!("  Age:          {} days, {} hours", age / 86400, (age % 86400) / 3600),
            String::new(),
            "Resource counts:".to_string(),
            format!("  Deployments:  {}", deploy_count),
            format!("  Pods:         {}", pod_count),
            format!("  Services:     {}", svc_count),
            format!("  ConfigMaps:   {}", cm_count),
            format!("  Secrets:      {}", sec_count),
            String::new(),
            "Pod status breakdown:".to_string(),
        ];

        for r in &pod_status {
            let st = r.get(0).map(|v| v.as_str()).unwrap_or("?");
            let cnt = r.get(1).map(|v| v.as_i64()).unwrap_or(0);
            lines.push(format!("  {:4}  {}", cnt, st));
        }

        if !deploys.is_empty() {
            lines.push(String::new());
            lines.push("Deployments:".to_string());
            for r in &deploys {
                let d_name = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let d_kind = r.get(1).map(|v| v.as_str()).unwrap_or("Deployment");
                let rr = r.get(2).map(|v| v.as_i64()).unwrap_or(0);
                let rd = r.get(3).map(|v| v.as_i64()).unwrap_or(0);
                let img = r.get(4).map(|v| v.as_str()).unwrap_or("");
                let health = if rr == rd && rd > 0 { "ok" } else { "!!" };
                lines.push(format!("  {} [{:12}] {}  ({}/{} ready)", health, d_kind, d_name, rr, rd));
                if !img.is_empty() {
                    lines.push(format!("      {}", img));
                }
            }
        }

        Ok(lines.join("\n"))
    }

    // ---------------------------------------------------------------
    // Context tools: replace grep/read for LLMs
    // ---------------------------------------------------------------

    fn tool_file_skeleton(&self, args: &Value) -> Result<String, String> {
        let file = arg_str(args, "file")?;
        let repo = args.get("repo").and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| detect_repo_name_for_mcp());
        self.local_skeleton(&file, &repo)
    }

    fn tool_where_used(&self, args: &Value) -> Result<String, String> {
        let symbol = arg_str(args, "symbol")?;
        let repo = args.get("repo").and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| detect_repo_name_for_mcp());
        // Prepend the staleness banner: an empty result from a 14-day-old
        // index must not read as "not present". See
        // local_index_staleness_note.
        let note = Self::local_index_staleness_note(&repo);
        self.local_where_used(&symbol, &repo).map(|r| format!("{note}{r}"))
    }

    fn tool_callers(&self, args: &Value) -> Result<String, String> {
        let function = arg_str(args, "function")?;
        let repo = args.get("repo").and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| detect_repo_name_for_mcp());
        let note = Self::local_index_staleness_note(&repo);
        self.local_callers(&function, &repo).map(|r| format!("{note}{r}"))
    }

    fn tool_import_tree(&self, args: &Value) -> Result<String, String> {
        let file = arg_str(args, "file")?;
        let repo = args.get("repo").and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| detect_repo_name_for_mcp());
        self.local_imports(&file, &repo)
    }

    fn tool_blast_radius(&self, args: &Value) -> Result<String, String> {
        let function = arg_str(args, "function")?;
        let repo = args.get("repo").and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| detect_repo_name_for_mcp());
        self.local_blast_radius(&function, &repo)
    }

    fn tool_semantic_search(&self, args: &Value) -> Result<String, String> {
        let query = arg_str(args, "query")?;
        let repo_owned = args.get("repo").and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| detect_repo_name_for_mcp());
        let repo = repo_owned.as_str();
        let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(10) as usize;

        // Try loading cached embeddings first (instant, <1ms)
        if crate::embedding_store::EmbeddingStore::exists(repo) {
            let store = crate::embedding_store::EmbeddingStore::load(repo)
                .map_err(|e| format!("Load embeddings: {}", e))?;

            let mut engine = crate::embeddings::EmbeddingEngine::new()
                .map_err(|e| format!("Embedding engine: {}", e))?;
            let expanded_query = {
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
            };
            let query_vec = engine.embed_one(&expanded_query)
                .map_err(|e| format!("Embed query: {}", e))?;

            // Method 1: Embedding similarity (top 20 candidates)
            let embed_results = store.search(&query_vec, 20);

            // Method 2: Graph keyword search (name, file, body)
            let query_terms: Vec<String> = query.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .flat_map(|w| {
                    let mut v = vec![w.to_string()];
                    if let Some(full) = crate::semantic_search::abbreviation_expand(w) {
                        v.push(full.to_string());
                    }
                    v
                })
                .filter(|w| w.len() >= 2)
                .collect();

            // Query the graph for keyword matches
            let mut graph_scored: Vec<(String, f32)> = vec![];
            for (idx, entry) in store.entries.iter().enumerate() {
                let mut score = 0.0f32;
                let name_lower = entry.name.to_lowercase();
                let file_lower = entry.file.to_lowercase();

                // Split function name into parts
                let mut name_parts = vec![];
                let mut current = String::new();
                for ch in entry.name.chars() {
                    if ch == '_' || ch == '-' || (ch.is_uppercase() && !current.is_empty()) {
                        if !current.is_empty() { name_parts.push(current.to_lowercase()); current.clear(); }
                        if ch.is_uppercase() { current.push(ch); }
                    } else { current.push(ch); }
                }
                if !current.is_empty() { name_parts.push(current.to_lowercase()); }

                let expanded_parts: Vec<String> = name_parts.iter()
                    .flat_map(|p| {
                        let mut v = vec![p.clone()];
                        if let Some(full) = crate::semantic_search::abbreviation_expand(p) {
                            v.push(full.to_string());
                        }
                        v
                    }).collect();

                let mut name_hits = 0;
                for qt in &query_terms {
                    if expanded_parts.iter().any(|p| p == qt.as_str()) { score += 40.0; name_hits += 1; }
                    else if name_lower.contains(qt.as_str()) || qt.contains(name_lower.as_str()) { score += 20.0; name_hits += 1; }
                    else if name_parts.iter().any(|p| p.len() >= 2 && qt.contains(p.as_str())) { score += 15.0; name_hits += 1; }
                    if file_lower.split('/').any(|seg| seg.contains(qt.as_str())) { score += 30.0; }
                }
                // Multi-term name bonus
                if name_hits >= 2 { score += 60.0; }
                if name_hits >= 3 { score += 120.0; }

                if score > 0.0 { graph_scored.push((idx.to_string(), score)); }
            }
            graph_scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());

            // Build ranked lists for RRF
            let embed_ranked: Vec<(String, usize)> = embed_results.iter()
                .enumerate().map(|(rank, (idx, _))| (idx.to_string(), rank)).collect();
            let graph_ranked: Vec<(String, usize)> = graph_scored.iter()
                .take(20).enumerate().map(|(rank, (idx, _))| (idx.clone(), rank)).collect();

            // RRF fusion
            let fused = crate::embeddings::reciprocal_rank_fusion(
                &[embed_ranked, graph_ranked], 60.0
            );

            if fused.is_empty() {
                return Ok(format!("No results for '{}' in {}", query, repo));
            }

            let mut lines = vec![format!("=== Semantic search: '{}' ({} results, hybrid) ===", query, fused.len().min(limit))];
            for (idx_str, score) in fused.iter().take(limit) {
                let idx: usize = idx_str.parse().unwrap_or(0);
                if idx < store.entries.len() {
                    let entry = &store.entries[idx];
                    lines.push(format!("  {}:{} {}() [{:.3}]", entry.file, entry.line, entry.name, score));
                }
            }
            return Ok(lines.join("\n"));
        }

        // No cache - parse and embed (slow, ~15s, happens once)
        let repo_path_candidates = [
            format!("/home/user/git/org-a/{}", repo),
            format!("/home/user/git/bernadinm/{}", repo),
            format!("/home/user/git/{}", repo),
        ];
        let repo_path = repo_path_candidates.iter()
            .find(|p| std::path::Path::new(p).is_dir())
            .cloned()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default().to_string_lossy().to_string());

        let mut parser = crate::code_parser::CodeParser::new(repo);
        let parse_result = parser.parse_repo(&repo_path);

        if parse_result.entities.is_empty() {
            return Ok(format!("No code found in '{}'. Run reindex first.", repo_path));
        }

        let mut engine = crate::embeddings::EmbeddingEngine::new()
            .map_err(|e| format!("Embedding engine: {}", e))?;

        // Build index, search, AND persist for next time
        let index = crate::semantic_search::SemanticIndex::from_parse_result(&parse_result, &mut engine)
            .map_err(|e| format!("Index: {}", e))?;

        // Save embeddings to disk for instant future searches
        let dim = engine.embed_one("test").map(|v| v.len() as u32).unwrap_or(128);
        let mut store = crate::embedding_store::EmbeddingStore::new(dim);
        for (entry, emb) in index.entries_with_embeddings() {
            let kind = match entry.kind.as_str() { "class" => 1, "interface" => 2, _ => 0 };
            store.add(&entry.name, &entry.file, entry.line as u32, kind, emb.clone());
        }
        if let Err(e) = store.save(repo) {
            eprintln!("Warning: could not cache embeddings: {}", e);
        }

        let results = index.search(&query, &mut engine, limit)
            .map_err(|e| format!("Search: {}", e))?;

        if results.is_empty() {
            return Ok(format!("No results for '{}' in {}", query, repo));
        }

        let mut lines = vec![format!("=== Semantic search: '{}' ({} results, indexed) ===", query, results.len())];
        for r in &results {
            lines.push(format!("  {}:{} {}() [{:.3}]", r.file, r.line, r.name, r.score));
        }
        Ok(lines.join("\n"))
    }

    fn tool_dead_code(&self, args: &Value) -> Result<String, String> {
        let repo = args.get("repo").and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| detect_repo_name_for_mcp());
        let file = args.get("file").and_then(|v| v.as_str());
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
        let pr = self.load_parse_index(&repo)?;
        self.render_dead_code_filtered(&pr, file, limit)
    }

    fn tool_search_code(&self, args: &Value) -> Result<String, String> {
        let pattern = arg_str(args, "pattern")?;
        let repo = detect_repo_name_for_mcp();
        let index = self.load_parse_index(&repo)?;
        let pattern_lower = pattern.to_lowercase();

        let mut results = Vec::new();
        for entity in &index.entities {
            if entity.name.to_lowercase().contains(&pattern_lower) {
                let kind = &entity.kind;
                lines_push_result(&mut results, kind, &entity.name, &entity.file, entity.line as u32);
            }
        }
        for entity in &index.entities {
            if entity.body.to_lowercase().contains(&pattern_lower) && !entity.name.to_lowercase().contains(&pattern_lower) {
                results.push(format!("  {}:{} {}() (body match)", entity.file, entity.line, entity.name));
            }
        }

        if results.is_empty() {
            return Ok(format!("No functions or classes matching '{}'.", pattern));
        }
        Ok(format!("=== Search: '{}' ({} results) ===\n{}", pattern, results.len(), results.join("\n")))
    }

    fn tool_find_references(&self, args: &Value) -> Result<String, String> {
        let function_name = arg_str(args, "function_name")?;
        let repo = detect_repo_name_for_mcp();
        self.local_callers(&function_name, &repo)
    }

    fn tool_function_xray(&self, args: &Value) -> Result<String, String> {
        let function_name = arg_str(args, "function_name")?;
        let repo = detect_repo_name_for_mcp();
        self.local_xray(&function_name, &repo)
    }

    fn tool_impact_analysis(&self, args: &Value) -> Result<String, String> {
        let function_name = arg_str(args, "function_name")?;
        let repo = detect_repo_name_for_mcp();
        self.local_blast_radius(&function_name, &repo)
    }

    fn tool_risk_score(&self, args: &Value) -> Result<String, String> {
        let function_name = arg_str(args, "function_name")?;
        let repo = detect_repo_name_for_mcp();
        self.local_risk(&function_name, &repo)
    }

    fn tool_decorated_with(&self, args: &Value) -> Result<String, String> {
        let decorator_name = arg_str(args, "decorator_name")?;
        let needle = decorator_name.trim();
        let dot_needle = format!(".{}", needle);

        let fn_rows = self.query_text(
            self.require_graph()?,
            "MATCH (f:CodeFunction)-[:DECORATED_BY]->(d:Decorator) \
             WHERE d.name = $needle OR d.name ENDS WITH $dot_needle \
             RETURN DISTINCT 'Function' AS kind, f.name AS name, f.file AS fp, d.name AS dec \
             ORDER BY fp, name",
            &[("needle", needle), ("dot_needle", &dot_needle)],
        )?;

        let cls_rows = self.query_text(
            self.require_graph()?,
            "MATCH (c:Class)-[:DECORATED_BY]->(d:Decorator) \
             WHERE d.name = $needle OR d.name ENDS WITH $dot_needle \
             RETURN DISTINCT 'Class' AS kind, c.name AS name, c.file AS fp, d.name AS dec \
             ORDER BY fp, name",
            &[("needle", needle), ("dot_needle", &dot_needle)],
        )?;

        let mut all_rows = fn_rows;
        all_rows.extend(cls_rows);

        if all_rows.is_empty() {
            return Ok(format!("No functions or classes decorated with '{}'.", decorator_name));
        }

        let mut lines = vec![format!("{} symbol(s) decorated with '{}':", all_rows.len(), decorator_name)];
        for (idx, r) in all_rows.iter().enumerate() {
            if idx >= 50 { break; }
            let kind = r.get(0).map(|v| v.as_str()).unwrap_or("?");
            let name = r.get(1).map(|v| v.as_str()).unwrap_or("?");
            let fpath = r.get(2).map(|v| v.as_str()).unwrap_or("?");
            let d = r.get(3).map(|v| v.as_str()).unwrap_or("?");
            let tag = if kind == "Function" { "fn" } else { "cls" };
            lines.push(format!("  [{}] @{:<25} {}  ({})", tag, d, name, fpath));
        }
        if all_rows.len() > 50 {
            lines.push(format!("  ... and {} more", all_rows.len() - 50));
        }
        Ok(lines.join("\n"))
    }

    fn tool_resolves_to(&self, args: &Value) -> Result<String, String> {
        let symbol = arg_str(args, "symbol")?;
        let terminal = symbol.rsplit('.').next().unwrap_or(&symbol);

        let defs = self.query_text(
            self.require_graph()?,
            "MATCH (n) WHERE (n:CodeFunction OR n:Class) AND n.name = $t \
             RETURN labels(n)[0], n.name, n.file LIMIT 20",
            &[("t", terminal)],
        )?;

        let refs = self.query_text(
            self.require_graph()?,
            "MATCH (c:CodeFunction)-[:REFERENCES_SYMBOL]->(t) WHERE t.name = $t \
             RETURN DISTINCT c.name, c.file LIMIT 30",
            &[("t", terminal)],
        )?;

        let mut lines = vec![format!("Resolving '{}' (terminal: '{}'):", symbol, terminal)];
        lines.push(format!("\nDefinitions ({}):", defs.len()));
        if !defs.is_empty() {
            for r in &defs {
                let label = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let n = r.get(1).map(|v| v.as_str()).unwrap_or("?");
                let fp = r.get(2).map(|v| v.as_str()).unwrap_or("?");
                lines.push(format!("  [{}] {}  ({})", label, n, fp));
            }
        } else {
            lines.push("  (none -- may be external, dynamic, or not indexed)".to_string());
        }

        lines.push(format!("\nString-literal references ({}):", refs.len()));
        if !refs.is_empty() {
            for r in &refs {
                let n = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let fp = r.get(1).map(|v| v.as_str()).unwrap_or("?");
                lines.push(format!("  {}  ({})", n, fp));
            }
        } else {
            lines.push("  (none)".to_string());
        }

        Ok(lines.join("\n"))
    }

    fn tool_community_summary(&self, args: &Value) -> Result<String, String> {
        let max_results = args.get("max_results").and_then(|v| v.as_i64()).unwrap_or(10) as usize;
        let query_filter = args.get("query").and_then(|v| v.as_str()).unwrap_or("");

        // Try pre-computed communities first
        let repo = detect_repo_name_for_mcp();
        if let Ok(communities) = crate::code_graph::load_communities(&repo) {
            if !communities.is_empty() {
                let filtered: Vec<&crate::code_graph::Community> = if query_filter.is_empty() {
                    communities.iter().take(max_results).collect()
                } else {
                    let q = query_filter.to_lowercase();
                    communities.iter()
                        .filter(|c| {
                            c.name.to_lowercase().contains(&q)
                                || c.description.to_lowercase().contains(&q)
                                || c.functions.iter().any(|f| f.to_lowercase().contains(&q))
                        })
                        .take(max_results)
                        .collect()
                };

                if filtered.is_empty() {
                    return Ok(format!("No communities matching '{}' found.", query_filter));
                }

                let mut lines = vec![format!("{} communities detected:", communities.len())];
                for c in &filtered {
                    lines.push(String::new());
                    lines.push(format!(
                        "=== Module: {} ===",
                        c.name
                    ));
                    lines.push(format!(
                        "{} functions in {} files. Entry point: {}.",
                        c.functions.len(),
                        c.files.len(),
                        c.key_function,
                    ));
                    lines.push(c.description.clone());
                    let key_funcs: Vec<&str> = c.functions.iter().take(8).map(|s| s.as_str()).collect();
                    lines.push(format!("Key functions: {}", key_funcs.join(", ")));
                    if c.files.len() <= 5 {
                        lines.push(format!("Files: {}", c.files.join(", ")));
                    } else {
                        let shown: Vec<&str> = c.files.iter().take(3).map(|s| s.as_str()).collect();
                        lines.push(format!(
                            "Files: {}, ... +{} more",
                            shown.join(", "),
                            c.files.len() - 3
                        ));
                    }
                }
                return Ok(lines.join("\n"));
            }
        }

        // Fall back to graph query
        let query = format!(
            "MATCH (f:CodeFunction)-[r:CALLS]->() \
             RETURN f.file, count(r) AS edges \
             ORDER BY edges DESC LIMIT {}",
            max_results,
        );
        let rows = self.query_text(self.require_graph()?, &query, &[])?;

        if rows.is_empty() {
            return Ok("No call edges found in the graph. Run 'savants up' to index the codebase.".to_string());
        }

        let mut lines = vec!["Most connected hub files (by outgoing call edges):".to_string()];
        for r in &rows {
            let fp = r.get(0).map(|v| v.as_str()).unwrap_or("?");
            let edges = r.get(1).map(|v| v.as_i64()).unwrap_or(0);
            lines.push(format!("  {:>5} edges  {}", edges, fp));
        }
        Ok(lines.join("\n"))
    }

    fn tool_dependency_chain(&self, args: &Value) -> Result<String, String> {
        let from_file = arg_str(args, "from_file")?;
        let to_file = arg_str(args, "to_file")?;

        let rows = self.query_text(
            self.require_graph()?,
            "MATCH (a:CodeFunction)-[:CALLS*1..6]->(b:CodeFunction) \
             WHERE a.file = $from AND b.file = $to \
             RETURN DISTINCT a.file, b.file \
             LIMIT 20",
            &[("from", &from_file), ("to", &to_file)],
        )?;

        if rows.is_empty() {
            return Ok("No dependency chain found.".to_string());
        }

        let chain: Vec<&str> = rows.iter()
            .filter_map(|r| r.first().map(|v| v.as_str()))
            .collect();
        Ok(chain.join(" -> "))
    }

    fn tool_co_change_partners(&self, args: &Value) -> Result<String, String> {
        let function_name = arg_str(args, "function_name")?;
        let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(10);

        let query = format!(
            "MATCH (e:Commit)-[:MODIFIED]->(fn1:CodeFunction {{name: $name}}) \
             MATCH (e)-[:MODIFIED]->(fn2:CodeFunction) \
             WHERE fn1.name <> fn2.name \
             RETURN fn2.name, count(e) AS co \
             ORDER BY co DESC LIMIT {}",
            limit,
        );
        let rows = self.query_text(self.require_graph()?, &query, &[("name", &function_name)])?;

        if rows.is_empty() {
            return Ok(format!(
                "No co-change history for '{}'. \
                 (Either the function is new, or git history hasn't been walked.)",
                function_name,
            ));
        }

        let mut lines = vec![format!("Functions that change with '{}' historically:", function_name)];
        for r in &rows {
            let name = r.get(0).map(|v| v.as_str()).unwrap_or("?");
            let co = r.get(1).map(|v| v.as_i64()).unwrap_or(0);
            lines.push(format!("  {:>4}x -- {}", co, name));
        }
        Ok(lines.join("\n"))
    }

    fn tool_recall_history(&self, args: &Value) -> Result<String, String> {
        let query = arg_str(args, "query")?;

        // Facts
        let facts = self.query_text(
            self.require_graph()?,
            "MATCH (f:Fact) WHERE f.subject CONTAINS $q OR f.object CONTAINS $q \
             RETURN f.subject, f.predicate, f.object LIMIT 15",
            &[("q", &query)],
        ).unwrap_or_default();

        // Episodes
        let episodes = self.query_text(
            self.require_graph()?,
            "MATCH (e:Commit) WHERE e.content CONTAINS $q \
             RETURN e.source_type, e.content LIMIT 10",
            &[("q", &query)],
        ).unwrap_or_default();

        let mut parts = Vec::new();
        for f in &facts {
            let subj = f.get(0).map(|v| v.as_str()).unwrap_or("?");
            let pred = f.get(1).map(|v| v.as_str()).unwrap_or("?");
            let obj = f.get(2).map(|v| v.as_str()).unwrap_or("?");
            parts.push(format!("{} -{}-> {}", subj, pred, obj));
        }
        for e in &episodes {
            let source_type = e.get(0).map(|v| v.as_str()).unwrap_or("?");
            let content = e.get(1).map(|v| v.as_str()).unwrap_or("");
            let short = if content.len() > 200 { &content[..200] } else { content };
            parts.push(format!("[{}] {}", source_type, short));
        }

        if parts.is_empty() {
            Ok("No relevant history found.".to_string())
        } else {
            Ok(parts.join("\n"))
        }
    }

    fn tool_federated_symbol_in_cluster(&self, args: &Value) -> Result<String, String> {
        let symbol = arg_str(args, "symbol")?;
        let cluster = arg_str(args, "cluster")?;

        // Query 1: code graph
        let code_hits = self.query_text(
            self.require_graph()?,
            "MATCH (n) WHERE (n:CodeFunction OR n:Class) AND n.name = $symbol \
             RETURN labels(n)[0], n.name, n.file LIMIT 10",
            &[("symbol", &symbol)],
        ).unwrap_or_default();

        // Query 2: cluster graph
        let c = self.k8s_client(&cluster)?;

        let image_hits = self.query_text(
            &c,
            "MATCH (d:K8sDeployment) WHERE d.image CONTAINS $symbol \
             RETURN d.namespace, d.name, d.image",
            &[("symbol", &symbol)],
        ).unwrap_or_default();

        let name_hits = self.query_text(
            &c,
            "MATCH (d:K8sDeployment) WHERE d.name CONTAINS $symbol \
             RETURN d.namespace, d.name, d.image",
            &[("symbol", &symbol)],
        ).unwrap_or_default();

        let svc_hits = self.query_text(
            &c,
            "MATCH (s:K8sService) WHERE s.name CONTAINS $symbol \
             RETURN s.namespace, s.name, s.type",
            &[("symbol", &symbol)],
        ).unwrap_or_default();

        let cm_hits = self.query_text(
            &c,
            "MATCH (cm:K8sConfigMap) WHERE ANY(k IN cm.key_names WHERE k CONTAINS $symbol) \
             RETURN cm.namespace, cm.name, cm.key_names",
            &[("symbol", &symbol)],
        ).unwrap_or_default();

        let mut lines = vec![format!(
            "Federated query for symbol '{}' across code + cluster '{}':",
            symbol, cluster,
        )];
        lines.push(String::new());

        if !code_hits.is_empty() {
            lines.push(format!("Context ({} matches):", code_hits.len()));
            for r in &code_hits {
                let label = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let name = r.get(1).map(|v| v.as_str()).unwrap_or("?");
                let path = r.get(2).map(|v| v.as_str()).unwrap_or("?");
                lines.push(format!("  [{}] {}  ({})", label, name, path));
            }
        } else {
            lines.push("Code graph: no Function or Class with this exact name.".to_string());
        }
        lines.push(String::new());

        let mut cluster_found = false;
        if !image_hits.is_empty() {
            cluster_found = true;
            lines.push(format!("Cluster Deployments running image matching '{}' ({}):", symbol, image_hits.len()));
            for r in &image_hits {
                let ns = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let n = r.get(1).map(|v| v.as_str()).unwrap_or("?");
                let img = r.get(2).map(|v| v.as_str()).unwrap_or("?");
                lines.push(format!("  {}/{}", ns, n));
                lines.push(format!("    image: {}", img));
            }
        }
        if !name_hits.is_empty() {
            cluster_found = true;
            lines.push(format!("Cluster Deployments named like '{}' ({}):", symbol, name_hits.len()));
            for r in &name_hits {
                let ns = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let n = r.get(1).map(|v| v.as_str()).unwrap_or("?");
                lines.push(format!("  {}/{}", ns, n));
            }
        }
        if !svc_hits.is_empty() {
            cluster_found = true;
            lines.push(format!("Cluster Services named like '{}' ({}):", symbol, svc_hits.len()));
            for r in &svc_hits {
                let ns = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let n = r.get(1).map(|v| v.as_str()).unwrap_or("?");
                let t = r.get(2).map(|v| v.as_str()).unwrap_or("?");
                lines.push(format!("  {}/{} ({})", ns, n, t));
            }
        }
        if !cm_hits.is_empty() {
            cluster_found = true;
            lines.push(format!("ConfigMaps with key names matching '{}' ({}):", symbol, cm_hits.len()));
            for r in &cm_hits {
                let ns = r.get(0).map(|v| v.as_str()).unwrap_or("?");
                let n = r.get(1).map(|v| v.as_str()).unwrap_or("?");
                let keys = r.get(2).map(|v| v.as_str()).unwrap_or("");
                lines.push(format!("  {}/{}  keys: {}", ns, n, keys));
            }
        }

        if !cluster_found {
            lines.push(format!("Context: no references to '{}' found.", symbol));
        }

        Ok(lines.join("\n"))
    }

    fn tool_pre_change_warning(&self, args: &Value) -> Result<String, String> {
        let function_name = arg_str(args, "function_name")?;

        // Blast radius
        let callers = self.query_text(
            self.require_graph()?,
            "MATCH (c:CodeFunction)-[:CALLS]->(t:CodeFunction {name: $name}) RETURN count(c)",
            &[("name", &function_name)],
        )?;
        let direct = callers.first().and_then(|r| r.first()).map(|v| v.as_i64()).unwrap_or(0);

        let transitive = self.query_text(
            self.require_graph()?,
            "MATCH (c:CodeFunction)-[:CALLS*1..3]->(t:CodeFunction {name: $name}) \
             RETURN count(DISTINCT c)",
            &[("name", &function_name)],
        )?;
        let trans = transitive.first().and_then(|r| r.first()).map(|v| v.as_i64()).unwrap_or(0);

        // Last touched
        let last_touch = self.query_text(
            self.require_graph()?,
            "MATCH (e:Commit)-[:MODIFIED]->(:CodeFunction {name: $name}) \
             RETURN e.date, e.author_name ORDER BY e.date DESC LIMIT 1",
            &[("name", &function_name)],
        ).unwrap_or_default();

        // Maintainer concentration
        let maintainers = self.query_text(
            self.require_graph()?,
            "MATCH (e:Commit)-[:MODIFIED]->(:CodeFunction {name: $name}) \
             RETURN e.author_name, count(e) AS touches ORDER BY touches DESC LIMIT 3",
            &[("name", &function_name)],
        ).unwrap_or_default();

        let mut lines = vec![
            format!("Pre-change warning for '{}':", function_name),
            String::new(),
            "  Blast radius:".to_string(),
            format!("    Direct callers:     {}", direct),
            format!("    Transitive (3 hops): {}", trans),
            String::new(),
        ];

        if direct > 50 || trans > 200 {
            lines.push("  !! HIGH BLAST RADIUS -- many things depend on this.".to_string());
            lines.push(String::new());
        }

        if let Some(lt) = last_touch.first() {
            let ts = lt.get(0).map(|v| v.as_str()).unwrap_or("?");
            let author = lt.get(1).map(|v| v.as_str()).unwrap_or("?");
            let short_author = author.split('<').next().unwrap_or("?").trim();
            let ts_short = if ts.len() >= 10 { &ts[..10] } else { ts };
            lines.push(format!("  Last touched: {} by {}", ts_short, short_author));
            lines.push(String::new());
        }

        if !maintainers.is_empty() {
            lines.push("  Recent maintainers:".to_string());
            for m in &maintainers {
                let author = m.get(0).map(|v| v.as_str()).unwrap_or("?");
                let touches = m.get(1).map(|v| v.as_i64()).unwrap_or(0);
                let short = author.split('<').next().unwrap_or("?").trim();
                lines.push(format!("    {:>3}x -- {}", touches, short));
            }
            if maintainers.len() == 1 {
                lines.push(String::new());
                lines.push("  !! BUS FACTOR 1 -- only one person has touched this recently.".to_string());
            }
        } else {
            lines.push("  History: not loaded for this function.".to_string());
        }

        Ok(lines.join("\n"))
    }

    fn tool_coupling_check(&self, args: &Value) -> Result<String, String> {
        let from_module = arg_str(args, "from_module")?;
        let to_module = arg_str(args, "to_module")?;

        let result = self.query_text(
            self.require_graph()?,
            "MATCH (a:CodeFunction)-[:CALLS]->(b:CodeFunction) \
             WHERE a.file STARTS WITH $from_mod \
               AND b.file STARTS WITH $to_mod \
             RETURN count(*) AS edge_count",
            &[("from_mod", &from_module), ("to_mod", &to_module)],
        )?;
        let edge_count = result.first().and_then(|r| r.first()).map(|v| v.as_i64()).unwrap_or(0);

        if edge_count == 0 {
            Ok(format!(
                "!! COUPLING WARNING\n\
                 \x20  {} -> {}\n\
                 \x20  Current edges: 0\n\n\
                 \x20  These two modules currently have NO call edges between them. \
                 Introducing a new dependency would be the first.\n\n\
                 \x20  This pattern often indicates:\n\
                 \x20  - The modules were intentionally kept separate\n\
                 \x20  - You may be violating an implicit architectural boundary\n\
                 \x20  - Code review will likely push back\n\n\
                 \x20  If intentional, document why in the commit message.",
                from_module, to_module,
            ))
        } else {
            Ok(format!(
                "OK -- coupling already exists.\n\
                 \x20  {} -> {}\n\
                 \x20  Existing call edges: {}\n\
                 \x20  Adding another is consistent with current architecture.",
                from_module, to_module, edge_count,
            ))
        }
    }

    fn tool_advanced_graph_query(&self, args: &Value) -> Result<String, String> {
        let query = arg_str(args, "query")?;
        let rows = self.query_text(self.require_graph()?, &query, &[])?;
        let result: Vec<String> = rows.iter().map(|row| {
            let cols: Vec<String> = row.iter().map(|v| format!("{:?}", v)).collect();
            cols.join(", ")
        }).collect();
        if result.is_empty() {
            Ok("(empty result set)".to_string())
        } else {
            Ok(result.join("\n"))
        }
    }

    fn tool_reindex(&self, args: &Value) -> Result<String, String> {
        let repo_path = args.get("repo_path")
            .and_then(|v| v.as_str())
            .ok_or("repo_path is required")?;

        if !std::path::Path::new(repo_path).is_dir() {
            return Err(format!("Not a directory: {}", repo_path));
        }

        let repo_name = std::path::Path::new(repo_path)
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| "unknown".to_string());

        // Check if we're in cloud mode - if so, parse locally and send metadata
        if let Ok(cloud_url) = std::env::var("SAVANTS_CLOUD_URL") {
            let api_key = std::env::var("SAVANTS_API_KEY").unwrap_or_default();

            // Parse locally (tree-sitter only, no graph)
            let mut parser = crate::code_parser::CodeParser::new(&repo_name);
            let result = parser.parse_repo(repo_path);
            let entity_count = result.entities.len();
            let file_count = result.files;

            // Send parsed metadata to cloud for graph construction
            let body = serde_json::to_string(&result)
                .map_err(|e| format!("serialize error: {}", e))?;

            let output = std::process::Command::new("curl")
                .args([
                    "-sf", "--max-time", "60",
                    "-X", "POST",
                    "-H", &format!("Authorization: Bearer {}", api_key),
                    "-H", "Content-Type: application/json",
                    "-d", &body,
                    &format!("{}/api/v1/ingest", cloud_url),
                ])
                .output()
                .map_err(|e| format!("upload failed: {}", e))?;

            if output.status.success() {
                Ok(format!("Parsed {}: {} files, {} entities. Uploaded to cloud for indexing.", repo_name, file_count, entity_count))
            } else {
                // Parse locally to rebuild parse index
                Ok(format!("Cloud upload failed. Parsed locally: {} files, {} entities. Parse index updated.", file_count, entity_count))
            }
        } else {
            // Local mode: rebuild parse index. Graph indexing only if graph DB is available.
            let mut parser = crate::code_parser::CodeParser::new(&repo_name);
            let result = parser.parse_repo(repo_path);

            let mut msg = format!("Parsed {}: {} files, {} entities.", repo_name, result.files, result.entities.len());

            if let Some(client) = self.client.as_ref() {
                let mut indexer = crate::code_index::CodeIndexer::new(client.clone(), &repo_name);
                let stats = indexer.index_repo(repo_path);
                let pr_analyzer = crate::code_index::PRAnalyzer::new(client.clone(), &repo_name);
                let prs_analyzed = pr_analyzer.analyze_open_prs(repo_path);
                msg = format!("Indexed {}: {}. Analyzed {} open PRs.", repo_name, stats.summary(), prs_analyzed);
            }

            Ok(msg)
        }
    }

    fn tool_pr_risk(&self, args: &Value) -> Result<String, String> {
        let repo = args.get("repo").and_then(|v| v.as_str()).unwrap_or("service-a");

        let rows = self.query_text(
            self.require_graph()?,
            &format!(
                "MATCH (p:GitHubPR {{repo: '{}', state: 'OPEN'}}) \
                 RETURN p.number, p.title, p.author, p.risk_level, p.risk_details, p.files_changed, p.branch \
                 ORDER BY CASE p.risk_level WHEN 'HIGH' THEN 0 WHEN 'MEDIUM' THEN 1 ELSE 2 END",
                repo
            ),
            &[],
        )?;

        if rows.is_empty() {
            return Ok("No analyzed open PRs. Run reindex first.".to_string());
        }

        let mut output = vec![format!("{} open PRs analyzed:\n", rows.len())];

        for row in &rows {
            let num = row.get(0).map(|v| v.as_i64()).unwrap_or(0);
            let title = row.get(1).map(|v| v.as_str()).unwrap_or("?");
            let author = row.get(2).map(|v| v.as_str()).unwrap_or("?");
            let risk = row.get(3).map(|v| v.as_str()).unwrap_or("?");
            let details = row.get(4).map(|v| v.as_str()).unwrap_or("");
            let files = row.get(5).map(|v| v.as_i64()).unwrap_or(0);
            let branch = row.get(6).map(|v| v.as_str()).unwrap_or("?");

            let emoji = match risk { "HIGH" => "🔴", "MEDIUM" => "🟡", _ => "🟢" };

            output.push(format!("{} PR #{} — {} ({})", emoji, num, title, risk));
            output.push(format!("  Author: @{} | Branch: {} | Files: {}", author, branch, files));
            if !details.is_empty() {
                output.push(format!("  Risk: {}", details));
            }

            // --- CHECK 1: Functions affected ---
            if let Ok(affected) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (p:GitHubPR {{number: {}, repo: '{}'}})-[:MODIFIED]->(ch:PRChange)-[:AFFECTS]->(f:CodeFunction) \
                     RETURN f.name, f.file, ch.change_type LIMIT 10",
                    num, repo
                ),
                &[],
            ) {
                if !affected.is_empty() {
                    output.push("  Functions affected:".to_string());
                    for a in &affected {
                        let fname = a.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let ffile = a.get(1).map(|v| v.as_str()).unwrap_or("?");
                        let change = a.get(2).map(|v| v.as_str()).unwrap_or("?");
                        output.push(format!("    {} {} ({})", change, fname, ffile));
                    }
                }
            }

            // --- CHECK 2: "Last time this function changed, prod broke" ---
            if let Ok(history) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (p:GitHubPR {{number: {}, repo: '{}'}})-[:MODIFIED]->(ch:PRChange)-[:AFFECTS]->(f:CodeFunction) \
                     MATCH (prev:Commit {{repo: '{}'}})-[:MODIFIED]->(f) \
                     MATCH (m:SlackMessage) WHERE m.channel_name IN ['prod-errors', 'engineering-alerts-prod'] \
                     AND m.has_symptom = true AND toLower(m.text) CONTAINS toLower(f.name) \
                     RETURN DISTINCT f.name, prev.short_hash, prev.author, prev.date, prev.message, m.text LIMIT 5",
                    num, repo, repo
                ),
                &[],
            ) {
                if !history.is_empty() {
                    output.push("  🔥 HISTORY: Functions that caused prod errors before:".to_string());
                    for h in &history {
                        let fname = h.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let commit = h.get(1).map(|v| v.as_str()).unwrap_or("?");
                        let cauthor = h.get(2).map(|v| v.as_str()).unwrap_or("?");
                        let cdate = h.get(3).map(|v| v.as_str()).unwrap_or("?");
                        let cmsg: String = h.get(4).map(|v| v.as_str()).unwrap_or("?").chars().take(50).collect();
                        let err: String = h.get(5).map(|v| v.as_str()).unwrap_or("?").chars().take(60).collect();
                        output.push(format!("    {} — last changed by @{} in {} ({})", fname, cauthor, commit, cmsg));
                        output.push(format!("      Prod error: {}", err));
                    }
                }
            }

            // --- CHECK 3: Co-change partners missing from PR ---
            if let Ok(cochange) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (p:GitHubPR {{number: {}, repo: '{}'}})-[:MODIFIED]->(ch:PRChange) \
                     WITH p, collect(ch.file) AS pr_files \
                     MATCH (c1:Commit {{repo: '{}'}})-[:MODIFIED_FILE]->(f1:CodeFile) \
                     WHERE f1.path IN pr_files \
                     MATCH (c1)-[:MODIFIED_FILE]->(f2:CodeFile) \
                     WHERE NOT f2.path IN pr_files \
                     WITH f2.path AS missing_file, count(c1) AS co_changes \
                     WHERE co_changes >= 3 \
                     RETURN missing_file, co_changes ORDER BY co_changes DESC LIMIT 5",
                    num, repo, repo
                ),
                &[],
            ) {
                if !cochange.is_empty() {
                    output.push("  🔗 CO-CHANGE: Files that usually change together but are missing from this PR:".to_string());
                    for c in &cochange {
                        let file = c.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let count = c.get(1).map(|v| v.as_i64()).unwrap_or(0);
                        output.push(format!("    {} (co-changed {} times in history)", file, count));
                    }
                }
            }

            // --- CHECK 4: Functions with many callers (blast radius) ---
            if let Ok(callers) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (p:GitHubPR {{number: {}, repo: '{}'}})-[:MODIFIED]->(ch:PRChange)-[:AFFECTS]->(f:CodeFunction) \
                     MATCH (caller:CodeFunction)-[:CALLS]->(f) \
                     WITH f, count(caller) AS caller_count WHERE caller_count >= 2 \
                     RETURN f.name, f.file, caller_count ORDER BY caller_count DESC LIMIT 5",
                    num, repo
                ),
                &[],
            ) {
                if !callers.is_empty() {
                    output.push("  📡 BLAST RADIUS: Functions called by other code:".to_string());
                    for c in &callers {
                        let fname = c.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let ffile = c.get(1).map(|v| v.as_str()).unwrap_or("?");
                        let count = c.get(2).map(|v| v.as_i64()).unwrap_or(0);
                        output.push(format!("    {} ({}) — called by {} other functions", fname, ffile, count));
                    }
                }
            }

            // --- CHECK 5: Unanswered Slack questions about this area ---
            if let Ok(unanswered) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (p:GitHubPR {{number: {}, repo: '{}'}})-[:MODIFIED]->(ch:PRChange)-[:AFFECTS]->(f:CodeFunction) \
                     MATCH (m:SlackMessage)-[:SENT_BY]->(u:SlackUser) \
                     WHERE m.text CONTAINS '?' AND m.reply_count = 0 \
                     AND (toLower(m.text) CONTAINS toLower(f.name) OR toLower(m.text) CONTAINS toLower(ch.file)) \
                     RETURN u.name, m.channel_name, m.text LIMIT 3",
                    num, repo
                ),
                &[],
            ) {
                if !unanswered.is_empty() {
                    output.push("  ❓ UNANSWERED: Slack questions about code this PR touches:".to_string());
                    for u in &unanswered {
                        let who = u.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let ch = u.get(1).map(|v| v.as_str()).unwrap_or("?");
                        let text: String = u.get(2).map(|v| v.as_str()).unwrap_or("?").chars().take(80).collect();
                        output.push(format!("    @{} in #{}: {}", who, ch, text));
                    }
                }
            }

            // --- CHECK 6: High churn functions (fragile code) ---
            if let Ok(churn) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (p:GitHubPR {{number: {}, repo: '{}'}})-[:MODIFIED]->(ch:PRChange)-[:AFFECTS]->(f:CodeFunction) \
                     MATCH (c:Commit {{repo: '{}'}})-[:MODIFIED]->(f) \
                     WITH f, count(c) AS changes WHERE changes >= 5 \
                     RETURN f.name, f.file, changes ORDER BY changes DESC LIMIT 5",
                    num, repo, repo
                ),
                &[],
            ) {
                if !churn.is_empty() {
                    output.push("  🔄 HIGH CHURN (fragile — changed often):".to_string());
                    for c in &churn {
                        let fname = c.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let ffile = c.get(1).map(|v| v.as_str()).unwrap_or("?");
                        let count = c.get(2).map(|v| v.as_i64()).unwrap_or(0);
                        output.push(format!("    {} ({}) — modified {} times", fname, ffile, count));
                    }
                }
            }

            // --- CHECK 7: Jira ticket status mismatch ---
            if let Ok(tickets) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (p:GitHubPR {{number: {}, repo: '{}'}})-[:RESOLVES]->(t:JiraTicket) \
                     RETURN t.key, t.status, t.assignee",
                    num, repo
                ),
                &[],
            ) {
                for t in &tickets {
                    let tkey = t.get(0).map(|v| v.as_str()).unwrap_or("?");
                    let tstatus = t.get(1).map(|v| v.as_str()).unwrap_or("?");
                    let tassignee = t.get(2).map(|v| v.as_str()).unwrap_or("?");
                    if tstatus == "To Do" || tstatus == "Done" {
                        output.push(format!("  ⚠️ JIRA MISMATCH: {} is '{}' but PR is open (assigned to {})",
                            tkey, tstatus, tassignee));
                    }
                }
            }

            // --- CHECK 8: Known prod errors in Slack ---
            if let Ok(issues) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (p:GitHubPR {{number: {}, repo: '{}'}})-[:MODIFIED]->(ch:PRChange)-[:HAS_KNOWN_ISSUE]->(m:SlackMessage) \
                     RETURN m.channel_name, m.text LIMIT 3",
                    num, repo
                ),
                &[],
            ) {
                if !issues.is_empty() {
                    output.push("  🐛 KNOWN PROD ISSUES for functions this PR touches:".to_string());
                    for i in &issues {
                        let ch = i.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let text: String = i.get(1).map(|v| v.as_str()).unwrap_or("?").chars().take(80).collect();
                        output.push(format!("    #{}: {}", ch, text));
                    }
                }
            }

            output.push(String::new());
        }

        Ok(output.join("\n"))
    }

    /// Deep diagnosis: given a prod error, trace upstream through the entire
    /// call chain to find the root cause. Checks validation gaps, missing null
    /// guards, and cross-references with Slack/Jira.
    fn tool_diagnose_error(&self, args: &Value) -> Result<String, String> {
        let raw_error = arg_str(args, "error")?;
        let repo = args.get("repo").and_then(|v| v.as_str()).unwrap_or("service-a");

        // Normalize: decode HTML entities (Sentry sends &lt; &gt; &amp; via Slack)
        let error_text = raw_error
            .replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
            .replace("&#39;", "'").replace("&quot;", "\"")
            .replace("\\n", " ").replace("\\r", "");
        let error_lower = error_text.to_lowercase();

        let mut output = vec![];
        output.push("DEEP DIAGNOSIS".to_string());
        output.push(format!("Error: {}", &error_text.chars().take(100).collect::<String>()));
        output.push(String::new());

        // Step 1: Extract function names from error
        let mut candidate_functions: Vec<String> = vec![];

        // Skip list: common words that aren't function names
        let skip_names = [
            "split", "map", "filter", "forEach", "find", "reduce", "push",
            "null", "undefined", "true", "false", "this", "self", "none",
            "Error", "TypeError", "ReferenceError", "SyntaxError",
            "info", "warn", "error", "debug", "test", "data", "result",
            "SUBSCRIBE", "UNSUBSCRIBE", "PING", "QUIT", "RESET",
            "AUTO", "SERVICE", "FRONTEND", "BACKEND",
        ];

        // Pattern 1: [functionName] — Sentry wraps function names in brackets
        let bracket_re = regex::Regex::new(r"\[(\w+)\]").unwrap();
        for cap in bracket_re.captures_iter(&error_text) {
            let name = cap[1].to_string();
            if name.len() > 3 && !skip_names.contains(&name.as_str()) {
                if !candidate_functions.contains(&name) {
                    candidate_functions.push(name);
                }
            }
        }

        // Pattern 2: Standard JS error patterns
        let js_patterns = [
            regex::Regex::new(r"(\w+)\s+is not a function").unwrap(),
            regex::Regex::new(r"Cannot read propert\w+ of (\w+)").unwrap(),
            regex::Regex::new(r"at\s+(\w+)\s+\(").unwrap(),
            regex::Regex::new(r"in\s+'(\w+)\s*\(").unwrap(),
            regex::Regex::new(r"in\s+(\w+)\s+\(").unwrap(),
        ];
        for re in &js_patterns {
            for cap in re.captures_iter(&error_text) {
                let name = cap[1].to_string();
                if name.len() > 3 && !skip_names.contains(&name.as_str()) && !candidate_functions.contains(&name) {
                    candidate_functions.push(name);
                }
            }
        }

        // Pattern 3: Sentry auto-investigation format
        // "The XxxYyy service is failing" / "The variable 'x' is undefined"
        let sentry_service_re = regex::Regex::new(r"[Tt]he\s+(\w+(?:[A-Z]\w+)+)\s+(?:service|function|method|class|module|component)").unwrap();
        for cap in sentry_service_re.captures_iter(&error_text) {
            let name = cap[1].to_string();
            if !skip_names.contains(&name.as_str()) && !candidate_functions.contains(&name) {
                candidate_functions.push(name);
            }
        }

        // Pattern 4: CamelCase words that match known functions in the graph
        let camel_re = regex::Regex::new(r"\b([a-z]+(?:[A-Z][a-z]+)+)\b").unwrap();
        for cap in camel_re.captures_iter(&error_text) {
            let name = cap[1].to_string();
            if name.len() > 6 && !skip_names.contains(&name.as_str()) && !candidate_functions.contains(&name) {
                // Verify it's an actual function in the graph before adding
                if let Ok(rows) = self.query_text(
                    self.require_graph()?,
                    &format!("MATCH (f:CodeFunction {{repo: '{}', name: '{}'}}) RETURN f.name LIMIT 1", repo, name),
                    &[],
                ) {
                    if !rows.is_empty() {
                        candidate_functions.push(name);
                    }
                }
            }
        }

        // Pattern 5: PascalCase component/class names
        let pascal_re = regex::Regex::new(r"\b([A-Z][a-z]+(?:[A-Z][a-z]+)+)\b").unwrap();
        for cap in pascal_re.captures_iter(&error_text) {
            let name = cap[1].to_string();
            if name.len() > 6 && !skip_names.contains(&name.as_str()) && !candidate_functions.contains(&name) {
                if let Ok(rows) = self.query_text(
                    self.require_graph()?,
                    &format!("MATCH (f:CodeFunction {{repo: '{}', name: '{}'}}) RETURN f.name LIMIT 1", repo, name),
                    &[],
                ) {
                    if !rows.is_empty() {
                        candidate_functions.push(name);
                    }
                }
            }
        }

        // EARLY CHECK: Infrastructure errors bypass function matching entirely
        let is_infra_error = error_lower.contains("redis")
            || (error_lower.contains("subscribe") && error_lower.contains("allowed"))
            || error_lower.contains("econnrefused")
            || (error_lower.contains("polling") && error_lower.contains("failed to fetch"))
            || (error_lower.contains("polling") && error_lower.contains("failing"));

        if is_infra_error && candidate_functions.is_empty() {
            output.push("Step 1 — Infrastructure error detected".to_string());
            output.push(String::new());

            if error_lower.contains("subscribe") || error_lower.contains("redis") {
                output.push("CONCLUSION:".to_string());
                output.push("  ROOT CAUSE: A Redis connection in SUBSCRIBE mode is being reused for regular commands.".to_string());
                output.push("  Redis clients in pub/sub mode can ONLY run SUBSCRIBE/UNSUBSCRIBE/PING/QUIT.".to_string());
                output.push("  FIX: Use separate Redis connections for pub/sub and regular commands.".to_string());

                output.push(String::new());
                output.push("  Related code:".to_string());
                if let Ok(rows) = self.query_text(
                    self.require_graph()?,
                    &format!(
                        "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE f.file STARTS WITH 'server/' AND (toLower(f.body) CONTAINS 'redis' OR toLower(f.body) CONTAINS 'subscribe' OR toLower(f.body) CONTAINS 'pubsub') RETURN f.name, f.file LIMIT 10",
                        repo
                    ),
                    &[],
                ) {
                    for row in &rows {
                        output.push(format!("    {} ({})", row.get(0).map(|v| v.as_str()).unwrap_or("?"), row.get(1).map(|v| v.as_str()).unwrap_or("?")));
                    }
                }
            } else if error_lower.contains("polling") || error_lower.contains("failed to fetch") {
                output.push("CONCLUSION:".to_string());
                output.push("  ROOT CAUSE: External API polling job failing.".to_string());

                output.push(String::new());
                output.push("  Related code:".to_string());
                let search_terms: Vec<&str> = if error_lower.contains("rippling") { vec!["rippling", "polling"] }
                    else { vec!["polling", "fetch", "cron"] };
                for term in &search_terms {
                    if let Ok(rows) = self.query_text(
                        self.require_graph()?,
                        &format!(
                            "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE f.file STARTS WITH 'server/' AND toLower(f.body) CONTAINS '{}' RETURN f.name, f.file LIMIT 5",
                            repo, term
                        ),
                        &[],
                    ) {
                        for row in &rows {
                            output.push(format!("    {} ({})", row.get(0).map(|v| v.as_str()).unwrap_or("?"), row.get(1).map(|v| v.as_str()).unwrap_or("?")));
                        }
                    }
                }

                // Check Jira for related tickets
                if let Ok(rows) = self.query_text(
                    self.require_graph()?,
                    "MATCH (t:JiraTicket) WHERE toLower(t.summary) CONTAINS 'rippling' OR toLower(t.summary) CONTAINS 'polling' OR toLower(t.summary) CONTAINS 'integration' RETURN t.key, t.status, t.summary LIMIT 5",
                    &[],
                ) {
                    if !rows.is_empty() {
                        output.push(String::new());
                        output.push("  Related Jira tickets:".to_string());
                        for row in &rows {
                            output.push(format!("    {} ({}) — {}", row.get(0).map(|v| v.as_str()).unwrap_or("?"), row.get(1).map(|v| v.as_str()).unwrap_or("?"), row.get(2).map(|v| v.as_str()).unwrap_or("?").chars().take(50).collect::<String>()));
                        }
                    }
                }

                // Check Slack for discussions
                if let Ok(rows) = self.query_text(
                    self.require_graph()?,
                    "MATCH (m:SlackMessage)-[:SENT_BY]->(u:SlackUser) WHERE toLower(m.text) CONTAINS 'rippling' AND m.reply_count = 0 RETURN u.name, m.channel_name, m.text LIMIT 3",
                    &[],
                ) {
                    if !rows.is_empty() {
                        output.push(String::new());
                        output.push("  Unanswered Slack questions:".to_string());
                        for row in &rows {
                            output.push(format!("    @{} in #{}: {}", row.get(0).map(|v| v.as_str()).unwrap_or("?"), row.get(1).map(|v| v.as_str()).unwrap_or("?"), row.get(2).map(|v| v.as_str()).unwrap_or("?").chars().take(80).collect::<String>()));
                        }
                    }
                }

                // Check open PRs related to this
                if let Ok(rows) = self.query_text(
                    self.require_graph()?,
                    "MATCH (p:GitHubPR {state: 'OPEN'}) WHERE toLower(p.title) CONTAINS 'rippling' OR toLower(p.branch) CONTAINS 'rippling' RETURN p.number, p.title, p.author, p.state LIMIT 3",
                    &[],
                ) {
                    if !rows.is_empty() {
                        output.push(String::new());
                        output.push("  Open PRs:".to_string());
                        for row in &rows {
                            output.push(format!("    PR #{} — {} (@{})", row.get(0).map(|v| v.as_i64()).unwrap_or(0), row.get(1).map(|v| v.as_str()).unwrap_or("?"), row.get(2).map(|v| v.as_str()).unwrap_or("?")));
                        }
                    }
                }

                output.push(String::new());
                output.push("  FIX: Check API credentials, rate limits, and the open PR above.".to_string());
            }

            return Ok(output.join("\n"));
        }

        // Also search for any known function names that appear in the error
        // Use word-boundary matching to avoid substring false positives (e.g., "onRead" in "onReady")
        if let Ok(rows) = self.query_text(
            self.require_graph()?,
            &format!(
                "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE size(f.name) > 5 AND toLower('{}') CONTAINS toLower(f.name) RETURN f.name LIMIT 10",
                repo, error_text.replace('\'', "\\'").chars().take(200).collect::<String>()
            ),
            &[],
        ) {
            for row in &rows {
                let name = row.get(0).map(|v| v.as_str()).unwrap_or("");
                if name.is_empty() || candidate_functions.contains(&name.to_string()) { continue; }
                // Word boundary check: the function name must be surrounded by non-alphanumeric chars
                let name_lower = name.to_lowercase();
                let err_lower = error_lower.clone();
                let is_whole_word = if let Some(pos) = err_lower.find(&name_lower) {
                    let before_ok = pos == 0 || !err_lower.as_bytes()[pos - 1].is_ascii_alphanumeric();
                    let after_pos = pos + name_lower.len();
                    let after_ok = after_pos >= err_lower.len() || !err_lower.as_bytes()[after_pos].is_ascii_alphanumeric();
                    before_ok && after_ok
                } else {
                    false
                };
                if is_whole_word {
                    candidate_functions.push(name.to_string());
                }
            }
        }

        // Determine if this is a backend or frontend error
        let is_backend_error = error_lower.contains("backend")
            || error_lower.contains("server")
            || error_lower.contains("temporal")
            || error_lower.contains("activity")
            || error_lower.contains("redis")
            || error_lower.contains("prisma")
            || error_lower.contains("api");
        let is_frontend_error = error_lower.contains("frontend")
            || error_lower.contains("typeerror")
            || error_lower.contains("referenceerror")
            || error_lower.contains("component")
            || error_lower.contains("dialog");

        // Fallback: if no function names found, search by keywords in the error
        if candidate_functions.is_empty() {
            // Extract service/module names (CamelCase or snake_case words > 5 chars)
            let word_re = regex::Regex::new(r"[A-Z][a-zA-Z]{5,}|[a-z][a-z_]{5,}[a-z]").unwrap();
            let skip_words = ["TypeError", "Error", "Failed", "Request", "String", "Invalid",
                "Cannot", "Undefined", "Function", "Object", "Promise", "Module",
                "SUBSCRIBE", "UNSUBSCRIBE", "allowed", "context", "execute", "applications",
                "endpoint"];
            for cap in word_re.find_iter(&error_text) {
                let word = cap.as_str();
                if skip_words.contains(&word) { continue; }
                if word.len() > 5 {
                    // Check if this word matches any function in the graph
                    if let Ok(rows) = self.query_text(
                        self.require_graph()?,
                        &format!(
                            "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE toLower(f.name) CONTAINS toLower('{}') RETURN f.name LIMIT 3",
                            repo, word
                        ),
                        &[],
                    ) {
                        for row in &rows {
                            let name = row.get(0).map(|v| v.as_str()).unwrap_or("");
                            if !name.is_empty() && !candidate_functions.contains(&name.to_string()) {
                                candidate_functions.push(name.to_string());
                            }
                        }
                    }
                    // Also search function bodies for this keyword
                    if candidate_functions.is_empty() {
                        if let Ok(rows) = self.query_text(
                            self.require_graph()?,
                            &format!(
                                "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE toLower(f.body) CONTAINS toLower('{}') {} RETURN f.name, f.file LIMIT 3",
                                repo, word,
                                if is_backend_error { "AND f.file STARTS WITH 'server/'" }
                                else if is_frontend_error { "AND f.file STARTS WITH 'src/'" }
                                else { "" }
                            ),
                            &[],
                        ) {
                            for row in &rows {
                                let name = row.get(0).map(|v| v.as_str()).unwrap_or("");
                                if !name.is_empty() && !candidate_functions.contains(&name.to_string()) {
                                    candidate_functions.push(name.to_string());
                                }
                            }
                        }
                    }
                }
                if candidate_functions.len() >= 3 { break; }
            }
        }

        // For infrastructure errors (Redis, connection, timeout), use a different path
        let is_infra_error = error_lower.contains("redis")
            || error_lower.contains("connection")
            || error_lower.contains("timeout")
            || error_lower.contains("econnrefused")
            || error_lower.contains("subscribe");

        if candidate_functions.is_empty() && is_infra_error {
            output.push("Step 1 — Infrastructure error detected (not a code function issue)".to_string());
            output.push(String::new());

            // Search for infrastructure-related code
            let infra_keywords: Vec<&str> = if error_lower.contains("redis") || error_lower.contains("subscribe") {
                vec!["redis", "createClient", "subscriber", "pubsub"]
            } else if error_lower.contains("polling") || error_lower.contains("fetch") {
                vec!["polling", "fetch", "cron", "schedule"]
            } else {
                vec!["connection", "client", "connect"]
            };

            output.push("  Searching for infrastructure code:".to_string());
            for kw in &infra_keywords {
                if let Ok(rows) = self.query_text(
                    self.require_graph()?,
                    &format!(
                        "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE f.file STARTS WITH 'server/' AND toLower(f.body) CONTAINS '{}' RETURN f.name, f.file LIMIT 5",
                        repo, kw
                    ),
                    &[],
                ) {
                    for row in &rows {
                        let fname = row.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let ffile = row.get(1).map(|v| v.as_str()).unwrap_or("?");
                        output.push(format!("    {} ({}) — contains '{}'", fname, ffile, kw));
                    }
                }
            }

            output.push(String::new());
            if error_lower.contains("subscribe") && error_lower.contains("info") {
                output.push("CONCLUSION:".to_string());
                output.push("  ROOT CAUSE: A Redis connection in SUBSCRIBE mode is being reused for regular commands.".to_string());
                output.push("  Redis clients in pub/sub mode can ONLY run SUBSCRIBE/UNSUBSCRIBE/PING/QUIT.".to_string());
                output.push("  FIX: Use separate Redis connections for pub/sub and regular commands.".to_string());
                output.push("  Check server code that creates Redis clients — ensure pub/sub client is not shared.".to_string());
            } else if error_lower.contains("polling") || error_lower.contains("fetch") {
                output.push("CONCLUSION:".to_string());
                output.push("  ROOT CAUSE: External API polling job failing — likely auth, network, or rate limit.".to_string());
                output.push("  FIX: Check API credentials, rate limits, and network connectivity to the external service.".to_string());
            } else {
                output.push("CONCLUSION:".to_string());
                output.push("  Infrastructure error — check service connectivity, credentials, and resource limits.".to_string());
            }

            return Ok(output.join("\n"));
        }

        // ============================================================
        // FILE-NAME KEYWORD SEARCH FALLBACK
        // Extract meaningful keywords from the error and search file paths.
        // If a file matches a keyword, its functions get boosted to the top.
        // ============================================================
        let error_keywords: Vec<String> = {
            let kw_re = regex::Regex::new(r"\b([a-zA-Z]{4,})\b").unwrap();
            let skip_kw = ["TypeError", "Error", "Cannot", "read", "properties",
                "undefined", "null", "from", "when", "that", "this", "with",
                "function", "method", "class", "object", "string", "number",
                "server", "client", "backend", "frontend", "service", "crashes",
                "crash", "fails", "failing", "throws", "throwing", "causes",
                "causing", "sends", "using", "async", "handler", "route",
                "during", "startup", "calling", "where", "whose", "reading",
                "send", "stream", "reply", "request", "response", "data",
                "input", "output", "file", "path", "name", "type", "value",
                "unhandled", "exception", "promise", "rejection", "lifecycle"];
            let repo_lower = repo.to_lowercase();
            kw_re.find_iter(&error_text)
                .map(|m| m.as_str().to_string())
                .filter(|w| {
                    !skip_kw.iter().any(|s| s.eq_ignore_ascii_case(w))
                    && w.to_lowercase() != repo_lower  // skip the repo name itself
                })
                .collect::<Vec<_>>()
        };

        // Search for files whose path contains error keywords
        let mut file_keyword_matches: Vec<(String, String)> = vec![]; // (function_name, file_path)
        for kw in &error_keywords {
            if kw.len() < 4 { continue; }
            let kw_lower = kw.to_lowercase();
            if let Ok(rows) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE toLower(f.file) CONTAINS '{}' AND NOT f.file CONTAINS 'test' AND NOT f.file CONTAINS '__mock' RETURN f.name, f.file, f.line LIMIT 5",
                    repo, kw_lower.replace('\'', "\\'")
                ),
                &[],
            ) {
                for row in &rows {
                    let fname = row.get(0).map(|v| v.as_str()).unwrap_or("").to_string();
                    let ffile = row.get(1).map(|v| v.as_str()).unwrap_or("").to_string();
                    if !fname.is_empty() && !file_keyword_matches.iter().any(|(n, _)| n == &fname) {
                        file_keyword_matches.push((fname, ffile));
                    }
                }
            }
        }

        // Boost: if file keyword matches found AND no strong candidates exist,
        // prepend file-keyword functions to candidate list.
        // "Strong candidate" = a function name that exists in the graph for this repo.
        let generic_names = ["get", "set", "constructor", "handler", "run", "init",
            "start", "stop", "create", "update", "delete", "remove", "find",
            "next", "done", "callback", "apply", "call", "bind", "toString",
            "valueOf", "default", "export", "module", "require", "import"];
        let has_strong_candidate = candidate_functions.iter().any(|name| {
            if generic_names.contains(&name.as_str()) || name.len() <= 3 { return false; }
            // Must be an EXACT function name match in the graph (not substring)
            let exists = self.client.as_ref().and_then(|c| self.query_text(
                c,
                &format!("MATCH (f:CodeFunction {{repo: '{}', name: '{}'}}) RETURN f.name LIMIT 1", repo, name),
                &[],
            ).ok()).map(|r| !r.is_empty()).unwrap_or(false);
            if !exists { return false; }
            // Also verify the function name appears as a whole word in the error text
            let name_lower = name.to_lowercase();
            if let Some(pos) = error_lower.find(&name_lower) {
                let before_ok = pos == 0 || !error_lower.as_bytes()[pos - 1].is_ascii_alphanumeric();
                let after_pos = pos + name_lower.len();
                let after_ok = after_pos >= error_lower.len() || !error_lower.as_bytes()[after_pos].is_ascii_alphanumeric();
                before_ok && after_ok
            } else {
                // Function name extracted by regex pattern, not from error substring
                // Still consider it strong if it's a specific enough name (>8 chars)
                name.len() > 8
            }
        });

        if !file_keyword_matches.is_empty() && !has_strong_candidate {
            let mut boosted: Vec<String> = vec![];
            for (fname, _ffile) in &file_keyword_matches {
                if !boosted.contains(fname)
                    && !candidate_functions.contains(fname)
                    && !generic_names.contains(&fname.as_str())
                    && fname.len() > 3
                {
                    boosted.push(fname.clone());
                }
            }
            // Prepend boosted candidates (file-path matches come first)
            boosted.extend(candidate_functions.clone());
            candidate_functions = boosted;
        }

        if candidate_functions.is_empty() {
            output.push("Step 1 — Could not identify specific functions from the error.".to_string());
            output.push("  Try providing more context: the function name, file path, or stack trace.".to_string());
            return Ok(output.join("\n"));
        }

        output.push(format!("Step 1 — Functions identified: {}", candidate_functions.join(", ")));
        if is_backend_error { output.push("  (backend error — prioritizing server/ files)".to_string()); }
        if is_frontend_error { output.push("  (frontend error — prioritizing src/ files)".to_string()); }
        output.push(String::new());

        for func_name in &candidate_functions {
            // Step 2: Find the function — prefer backend/frontend match
            // If this function came from a file keyword match, prefer that file
            let file_hint = file_keyword_matches.iter()
                .find(|(n, _)| n == func_name)
                .map(|(_, f)| f.clone());

            let func_rows = if let Some(ref hint_file) = file_hint {
                // Prefer the exact file where the keyword matched
                self.query_text(
                    self.require_graph()?,
                    &format!(
                        "MATCH (f:CodeFunction {{repo: '{}', name: '{}', file: '{}'}}) RETURN f.file, f.line, f.body LIMIT 1",
                        repo, func_name, hint_file.replace('\'', "\\'")
                    ),
                    &[],
                ).unwrap_or_default()
            } else {
                let file_filter = if is_backend_error { "AND f.file STARTS WITH 'server/'" }
                    else if is_frontend_error && !func_name.contains("split") && !func_name.contains("Dialog") { "AND f.file STARTS WITH 'server/'" }
                    else { "" };
                self.query_text(
                    self.require_graph()?,
                    &format!(
                        "MATCH (f:CodeFunction {{repo: '{}', name: '{}'}}) {} RETURN f.file, f.line, f.body LIMIT 1",
                        repo, func_name, file_filter
                    ),
                    &[],
                ).unwrap_or_default()
            };

            // Fallback: try without filter
            let func_rows = if func_rows.is_empty() {
                self.query_text(
                    self.require_graph()?,
                    &format!(
                        "MATCH (f:CodeFunction {{repo: '{}', name: '{}'}}) RETURN f.file, f.line, f.body LIMIT 1",
                        repo, func_name
                    ),
                    &[],
                ).unwrap_or_default()
            } else {
                func_rows
            };

            if func_rows.is_empty() { continue; }

            let func_file = func_rows[0].get(0).map(|v| v.as_str()).unwrap_or("?");
            let func_line = func_rows[0].get(1).map(|v| v.as_i64()).unwrap_or(0);
            let func_body = func_rows[0].get(2).map(|v| v.as_str()).unwrap_or("");

            output.push(format!("Step 2 — Found: {} at {}:{}", func_name, func_file, func_line));

            // Step 3: Check if THIS function has validation
            // Context-aware: detect any validation pattern, not just specific function names
            let validation_patterns = ["validate", "Validate", "schema", "Schema", "guard", "check",
                "??", "?.", "try", "catch", "assert", "ensure", "verify", "sanitize", "parse"];
            let has_validation = validation_patterns.iter().any(|p| func_body.contains(p));
            output.push(format!("Step 3 — Function has inline validation: {}", has_validation));

            // Step 4: Check what the file imports
            let import_rows = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (fi:CodeFile {{repo: '{}'}})-[:IMPORTS]->(fn) WHERE fi.path = '{}' RETURN fn.name, fn.file LIMIT 20",
                    repo, func_file
                ),
                &[],
            ).unwrap_or_default();

            let imports_validation = import_rows.iter().any(|row| {
                let name = row.get(0).map(|v| v.as_str()).unwrap_or("");
                name.contains("validate") || name.contains("Validate") || name.contains("Schema")
            });

            output.push(format!("Step 4 — File imports validation: {}", imports_validation));
            if !import_rows.is_empty() {
                output.push("  Imports:".to_string());
                for row in &import_rows {
                    let iname = row.get(0).map(|v| v.as_str()).unwrap_or("?");
                    let ifile = row.get(1).map(|v| v.as_str()).unwrap_or("?");
                    let marker = if iname.to_lowercase().contains("validat") { " ← VALIDATION" } else { "" };
                    output.push(format!("    {} from {}{}", iname, ifile, marker));
                }
            }

            // Step 5: Trace upstream — who CALLS this function?
            output.push(String::new());
            output.push("Step 5 — Upstream trace (who feeds data to this function):".to_string());

            let caller_rows = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (caller:CodeFunction {{repo: '{}'}})-[:CALLS]->(f:CodeFunction {{repo: '{}', name: '{}'}}) RETURN caller.name, caller.file LIMIT 10",
                    repo, repo, func_name
                ),
                &[],
            ).unwrap_or_default();

            // Also check who imports this function's file
            let importer_rows = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (fi:CodeFile {{repo: '{}'}})-[:IMPORTS]->(fn:CodeFunction {{repo: '{}', name: '{}'}}) RETURN fi.path LIMIT 10",
                    repo, repo, func_name
                ),
                &[],
            ).unwrap_or_default();

            let mut upstream_files: Vec<String> = vec![];
            if !caller_rows.is_empty() {
                for row in &caller_rows {
                    let cname = row.get(0).map(|v| v.as_str()).unwrap_or("?");
                    let cfile = row.get(1).map(|v| v.as_str()).unwrap_or("?");
                    output.push(format!("    Called by: {} ({})", cname, cfile));
                    upstream_files.push(cfile.to_string());
                }
            }
            if !importer_rows.is_empty() {
                for row in &importer_rows {
                    let path = row.get(0).map(|v| v.as_str()).unwrap_or("?");
                    if !upstream_files.contains(&path.to_string()) {
                        output.push(format!("    Imported by: {}", path));
                        upstream_files.push(path.to_string());
                    }
                }
            }

            // Step 5b: If no callers found (frontend component), trace via data shape
            // Look for backend functions that produce the data this component consumes
            if upstream_files.is_empty() && func_file.starts_with("src/") {
                output.push(String::new());
                output.push("Step 5b — Frontend component: tracing data producer via content analysis:".to_string());

                // Extract key field names from the function body to find who produces this data
                let data_keywords: Vec<&str> = vec![
                    "integrity_report", "identity_report", "discrepancy_check",
                    "confidence_score", "resume_integrity", "profile_authenticity",
                ];
                for keyword in &data_keywords {
                    if func_body.to_lowercase().contains(keyword) || error_lower.contains(keyword) {
                        if let Ok(producers) = self.query_text(
                            self.require_graph()?,
                            &format!(
                                "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE f.file STARTS WITH 'server/' AND toLower(f.body) CONTAINS '{}' RETURN f.name, f.file LIMIT 5",
                                repo, keyword
                            ),
                            &[],
                        ) {
                            for row in &producers {
                                let pname = row.get(0).map(|v| v.as_str()).unwrap_or("?");
                                let pfile = row.get(1).map(|v| v.as_str()).unwrap_or("?");
                                if !upstream_files.contains(&pfile.to_string()) {
                                    output.push(format!("    Data producer (contains '{}'): {} ({})", keyword, pname, pfile));
                                    upstream_files.push(pfile.to_string());
                                }
                            }
                        }
                    }
                }

                // Also search for the component name as a type/interface in server code
                // (API routes that return this data)
                if let Ok(api_rows) = self.query_text(
                    self.require_graph()?,
                    &format!(
                        "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE f.file STARTS WITH 'server/routes/' AND (toLower(f.body) CONTAINS 'integrity' OR toLower(f.body) CONTAINS 'identity' OR toLower(f.body) CONTAINS 'verification') RETURN f.name, f.file LIMIT 5",
                        repo
                    ),
                    &[],
                ) {
                    for row in &api_rows {
                        let rname = row.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let rfile = row.get(1).map(|v| v.as_str()).unwrap_or("?");
                        if !upstream_files.contains(&rfile.to_string()) {
                            output.push(format!("    API route: {} ({})", rname, rfile));
                            upstream_files.push(rfile.to_string());
                        }
                    }
                }

                // Find the service that calls the AI and produces this data
                if let Ok(svc_rows) = self.query_text(
                    self.require_graph()?,
                    &format!(
                        "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE f.file CONTAINS 'identity-verification' OR f.file CONTAINS 'identity_verification' RETURN f.name, f.file LIMIT 10",
                        repo
                    ),
                    &[],
                ) {
                    for row in &svc_rows {
                        let sname = row.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let sfile = row.get(1).map(|v| v.as_str()).unwrap_or("?");
                        if !upstream_files.contains(&sfile.to_string()) {
                            output.push(format!("    Service: {} ({})", sname, sfile));
                            upstream_files.push(sfile.to_string());
                        }
                    }
                }
            }

            // Step 6: For each upstream, check if IT has validation
            output.push(String::new());
            output.push("Step 6 — Validation check on upstream chain:".to_string());

            for upstream_file in &upstream_files {
                let upstream_imports = self.query_text(
                    self.require_graph()?,
                    &format!(
                        "MATCH (fi:CodeFile {{repo: '{}'}})-[:IMPORTS]->(fn) WHERE fi.path = '{}' AND (fn.name CONTAINS 'validate' OR fn.name CONTAINS 'Validate' OR fn.name CONTAINS 'Schema') RETURN fn.name, fn.file LIMIT 5",
                        repo, upstream_file
                    ),
                    &[],
                ).unwrap_or_default();

                let upstream_uses_validation = self.query_text(
                    self.require_graph()?,
                    &format!(
                        "MATCH (f:CodeFunction {{repo: '{}'}})-[:USES_VALIDATION]->(v) WHERE f.file = '{}' RETURN f.name, v.name LIMIT 3",
                        repo, upstream_file
                    ),
                    &[],
                ).unwrap_or_default();

                if upstream_imports.is_empty() && upstream_uses_validation.is_empty() {
                    output.push(format!("    {} — NO VALIDATION IMPORTS", upstream_file));
                    output.push("    ^^^ POTENTIAL ROOT CAUSE: data enters here without validation".to_string());
                } else {
                    let val_names: Vec<String> = upstream_imports.iter().chain(upstream_uses_validation.iter())
                        .filter_map(|row| row.get(0).map(|v| v.as_str().to_string()))
                        .collect();
                    output.push(format!("    {} — uses: {}", upstream_file, val_names.join(", ")));
                }
            }

            // Step 7: Check if there's a DB write between backend and frontend (the data path)
            output.push(String::new());
            output.push("Step 7 — Data persistence (where is the data stored?):".to_string());

            let db_rows = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE toLower(f.body) CONTAINS 'prisma' AND (toLower(f.body) CONTAINS '{}' OR toLower(f.body) CONTAINS '{}') RETURN f.name, f.file LIMIT 5",
                    repo, func_name.to_lowercase(), error_lower.chars().take(30).collect::<String>()
                ),
                &[],
            ).unwrap_or_default();

            if !db_rows.is_empty() {
                for row in &db_rows {
                    output.push(format!("    DB write: {} ({})", row.get(0).map(|v| v.as_str()).unwrap_or("?"), row.get(1).map(|v| v.as_str()).unwrap_or("?")));
                }
                output.push("    Data is stored in DB → frontend reads it later → crash happens on read, not write".to_string());
            }

            // Step 8: Slack context
            output.push(String::new());
            output.push("Step 8 — Slack context:".to_string());

            if let Ok(slack_rows) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (m:SlackMessage)-[:SENT_BY]->(u:SlackUser) WHERE (toLower(m.text) CONTAINS '{}' OR toLower(m.text) CONTAINS '{}') AND m.text CONTAINS '?' AND m.reply_count = 0 RETURN u.name, m.channel_name, m.text LIMIT 3",
                    func_name.to_lowercase(), error_lower.chars().take(30).collect::<String>()
                ),
                &[],
            ) {
                if !slack_rows.is_empty() {
                    output.push("    Unanswered questions about this area:".to_string());
                    for row in &slack_rows {
                        let who = row.get(0).map(|v| v.as_str()).unwrap_or("?");
                        let ch = row.get(1).map(|v| v.as_str()).unwrap_or("?");
                        let text: String = row.get(2).map(|v| v.as_str()).unwrap_or("?").chars().take(80).collect();
                        output.push(format!("    @{} in #{}: {}", who, ch, text));
                    }
                }
            }

            // Step 8b: Test coverage check
            let test_patterns = [".test.", ".spec.", "__test__", "__tests__"];
            let has_tests = if let Ok(test_rows) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (f:CodeFile {{repo: '{}'}}) WHERE {} RETURN f.path LIMIT 1",
                    repo,
                    test_patterns.iter()
                        .map(|p| format!("f.path CONTAINS '{}'", p))
                        .collect::<Vec<_>>()
                        .join(" OR ")
                ),
                &[],
            ) {
                // Check if there's a test file matching the affected source file
                let source_stem = func_file.replace(".ts", "").replace(".tsx", "").replace(".js", "").replace(".py", "");
                let source_name = source_stem.split('/').last().unwrap_or("");
                let matching_test = test_rows.iter().any(|row| {
                    let test_path = row.get(0).map(|v| v.as_str()).unwrap_or("");
                    test_path.contains(source_name)
                });
                if !matching_test && !source_name.is_empty() {
                    output.push(String::new());
                    output.push(format!("  WARNING: No test file found matching {}", func_file));
                    output.push("  This function lacks test coverage, which may have allowed the bug to ship.".to_string());
                    output.push(format!("  Recommended: add tests for the null/undefined input case in {}.test.ts", source_name));
                }
                matching_test
            } else {
                false
            };

            // Step 9: Who has context on this code?
            output.push(String::new());
            output.push("Step 9 — Who has context:".to_string());

            if let Ok(blame_rows) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (c:Commit {{repo: '{}'}})-[:MODIFIED]->(f:CodeFunction {{repo: '{}', name: '{}'}}) RETURN c.short_hash, c.author, c.date, c.message ORDER BY c.date DESC LIMIT 3",
                    repo, repo, func_name
                ),
                &[],
            ) {
                for row in &blame_rows {
                    let author = row.get(1).map(|v| v.as_str()).unwrap_or("?");
                    let date = row.get(2).map(|v| v.as_str()).unwrap_or("?").chars().take(10).collect::<String>();

                    // Check if this author is still active
                    let activity_note = if let Ok(active_rows) = self.query_text(
                        self.require_graph()?,
                        &format!(
                            "MATCH (u:SlackUser) WHERE toLower(u.name) CONTAINS toLower('{}') RETURN u.has_recent_activity, u.suggested_contact",
                            author.split_whitespace().next().unwrap_or(author)
                        ),
                        &[],
                    ) {
                        if let Some(row) = active_rows.first() {
                            let is_active = row.get(0).map(|v| v.as_str()).unwrap_or("true");
                            let replacement = row.get(1).map(|v| v.as_str()).unwrap_or("");
                            if is_active == "false" || is_active == "0" {
                                if !replacement.is_empty() {
                                    format!(" (no recent activity, try @{} instead)", replacement)
                                } else {
                                    " (no recent activity)".to_string()
                                }
                            } else {
                                String::new()
                            }
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    };

                    output.push(format!("    {} by @{} ({}){}",
                        row.get(0).map(|v| v.as_str()).unwrap_or("?"),
                        author, date, activity_note,
                    ));
                }
            }

            // Step 10: Conclusion — find the REAL root cause
            output.push(String::new());
            output.push("CONCLUSION:".to_string());

            // First check: are there unvalidated upstream producers?
            let unvalidated_upstream: Vec<&String> = upstream_files.iter().filter(|f| {
                // Skip the frontend file itself
                if f.starts_with("src/") { return false; }
                let res = match self.client.as_ref() {
                    Some(c) => self.query_text(
                        c,
                        &format!(
                            "MATCH (fi:CodeFile {{repo: '{}'}})-[:IMPORTS]->(fn) WHERE fi.path = '{}' AND (fn.name CONTAINS 'validate' OR fn.name CONTAINS 'Validate' OR fn.name CONTAINS 'Schema') RETURN count(fn)",
                            repo, f
                        ),
                        &[],
                    ),
                    None => Err("no graph".to_string()),
                };
                match res {
                    Ok(rows) => rows.first().map(|r| r[0].as_i64() == 0).unwrap_or(true),
                    Err(_) => true,
                }
            }).collect();

            if !unvalidated_upstream.is_empty() {
                // Root cause is UPSTREAM, not the crashing function
                // Generate context-aware conclusion based on what the graph actually shows
                let upstream_location = if unvalidated_upstream.iter().any(|f| f.starts_with("server/")) {
                    " in the backend"
                } else if unvalidated_upstream.iter().any(|f| f.starts_with("src/")) {
                    " in the frontend"
                } else {
                    ""
                };
                output.push(format!("  ROOT CAUSE: The crash is in {}, but the bug is upstream{}:", func_name, upstream_location));
                for f in &unvalidated_upstream {
                    output.push(format!("    -> {} - produces data WITHOUT validation or null guards", f));
                }
                output.push(String::new());

                // Build WHY from the actual graph context
                output.push(format!("  WHY: {} receives data from upstream without validation.", func_name));
                output.push("  The upstream producer does not check for null, undefined, or unexpected".to_string());
                output.push("  data types before passing data downstream. When invalid data flows through,".to_string());
                output.push(format!("  {} crashes because it assumes the data is well-formed.", func_name));
                output.push(String::new());

                // Build FIX from the actual files involved
                output.push("  FIX: Add input validation or null guards to the upstream producer:".to_string());
                for f in &unvalidated_upstream {
                    // Check what validation patterns exist in the repo
                    let validation_exists_in_repo = self.query_text(
                        self.require_graph()?,
                        &format!(
                            "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE toLower(f.name) CONTAINS 'validate' OR toLower(f.name) CONTAINS 'schema' RETURN f.name LIMIT 1",
                            repo
                        ),
                        &[],
                    ).ok().map(|r| !r.is_empty()).unwrap_or(false);

                    if validation_exists_in_repo {
                        output.push(format!("    -> {} should use the existing validation utilities in this codebase", f));
                    } else {
                        output.push(format!("    -> {} needs null checks before accessing properties on input data", f));
                    }
                }
                output.push("  The consuming function does NOT need to change -".to_string());
                output.push("  validation belongs at the data producer, not the consumer.".to_string());
            } else if !imports_validation && !has_validation && upstream_files.is_empty() {
                output.push(format!("  ROOT CAUSE: {} at {} has no validation and no upstream trace found.", func_name, func_file));
                output.push(format!("  FIX: Add null guards or input validation to {}", func_file));
            } else if imports_validation && !has_validation {
                output.push("  The file imports validation but this specific function doesn't use it.".to_string());
                output.push(format!("  FIX: Apply the existing validation to {} specifically", func_name));
            } else {
                output.push("  Validation exists at all levels. The error may be caused by:".to_string());
                output.push("  1. Schema mismatch - unexpected data shape from an external service or API".to_string());
                output.push("  2. Edge case not covered by current validation/schema logic".to_string());
                output.push("  3. Stale or corrupted data in the data store".to_string());
                output.push(String::new());
                output.push("  This is likely a schema validation issue, not a missing validation issue.".to_string());
                output.push("  FIX: Review the schema constraints and add fallback handling for non-conforming data.".to_string());
            }

            break; // Only diagnose the first matching function
        }

        // ============================================================
        // ERROR CATEGORY CLASSIFICATION
        // ============================================================
        let error_category = {
            let infra_keywords = ["redis", "connection", "timeout", "dns", "certificate",
                "tls", "ssl", "port", "network", "socket", "refused", "unreachable",
                "oom", "memory", "disk", "cpu", "rate limit", "429", "503", "502",
                "healthcheck", "readiness", "liveness", "pod", "container", "k8s",
                "kubernetes", "deploy", "api endpoint", "polling", "etimedout",
                "econnrefused", "econnreset", "accessdenied"];
            let config_keywords = ["config", "environment", "env var", "secret", "credential",
                "permission", "forbidden", "401", "403", "cors",
                "missing key", "not found in config", "unauthorized", "hmac",
                "signature mismatch", "signing"];

            let lower = error_lower.clone();
            let is_infra = infra_keywords.iter().any(|k| lower.contains(k));
            let is_config = config_keywords.iter().any(|k| lower.contains(k));

            if is_infra { "infrastructure" }
            else if is_config { "configuration" }
            else { "application" }
        };
        output.push(String::new());
        output.push(format!("CATEGORY: {} error", error_category));

        // ============================================================
        // CONFIDENCE SCORE + DATA GAP DETECTION
        // ============================================================
        output.push(String::new());
        output.push("─".repeat(50));

        // Check what data sources are available
        let mut sources_available: Vec<(&str, bool, i64)> = vec![];

        // Code graph
        let code_count = self.query_text(self.require_graph()?,
            &format!("MATCH (f:CodeFunction {{repo: '{}'}}) RETURN count(f)", repo), &[])
            .ok().and_then(|r| r.first().map(|row| row[0].as_i64())).unwrap_or(0);
        sources_available.push(("Context (functions)", code_count > 0, code_count));

        // Git history
        let commit_count = self.query_text(self.require_graph()?,
            &format!("MATCH (c:Commit {{repo: '{}'}}) RETURN count(c)", repo), &[])
            .ok().and_then(|r| r.first().map(|row| row[0].as_i64())).unwrap_or(0);
        sources_available.push(("Git history (commits)", commit_count > 0, commit_count));

        // Import/call chain
        let import_count = self.query_text(self.require_graph()?,
            "MATCH ()-[r:IMPORTS]->() RETURN count(r)", &[])
            .ok().and_then(|r| r.first().map(|row| row[0].as_i64())).unwrap_or(0);
        sources_available.push(("Import/call chain", import_count > 0, import_count));

        // Slack
        let slack_count = self.query_text(self.require_graph()?,
            "MATCH (m:SlackMessage) RETURN count(m)", &[])
            .ok().and_then(|r| r.first().map(|row| row[0].as_i64())).unwrap_or(0);
        sources_available.push(("Slack messages", slack_count > 0, slack_count));

        // Jira
        let jira_count = self.query_text(self.require_graph()?,
            "MATCH (t:JiraTicket) RETURN count(t)", &[])
            .ok().and_then(|r| r.first().map(|row| row[0].as_i64())).unwrap_or(0);
        sources_available.push(("Jira tickets", jira_count > 0, jira_count));

        // GitHub PRs
        let pr_count = self.query_text(self.require_graph()?,
            "MATCH (p:GitHubPR) RETURN count(p)", &[])
            .ok().and_then(|r| r.first().map(|row| row[0].as_i64())).unwrap_or(0);
        sources_available.push(("GitHub PRs", pr_count > 0, pr_count));

        // K8s
        let k8s_count = self.query_text(self.require_graph()?,
            "MATCH (p:K8sPod) RETURN count(p)", &[])
            .ok().and_then(|r| r.first().map(|row| row[0].as_i64())).unwrap_or(0);
        sources_available.push(("K8s cluster data", k8s_count > 0, k8s_count));

        // Host
        let host_count = self.query_text(self.require_graph()?,
            "MATCH (h:Host) RETURN count(h)", &[])
            .ok().and_then(|r| r.first().map(|row| row[0].as_i64())).unwrap_or(0);
        sources_available.push(("Host metrics", host_count > 0, host_count));

        let available = sources_available.iter().filter(|s| s.1).count();
        let total = sources_available.len();
        let confidence = (available as f64 / total as f64 * 100.0) as i32;

        let confidence_label = if confidence >= 80 { "HIGH" }
            else if confidence >= 50 { "MEDIUM" }
            else { "LOW" };

        output.push(format!("CONFIDENCE: {}% ({})", confidence, confidence_label));
        output.push(String::new());
        output.push("Data sources:".to_string());
        for (name, has_data, count) in &sources_available {
            let icon = if *has_data { "✅" } else { "❌" };
            let detail = if *has_data { format!("{}", count) } else { "not connected".to_string() };
            output.push(format!("  {} {} ({})", icon, name, detail));
        }

        // ============================================================
        // UNKNOWN UNKNOWN DETECTION
        // Scan code imports + Slack messages for references to systems
        // that aren't in the graph
        // ============================================================
        let mut missing_integrations: Vec<(&str, &str)> = vec![];

        // Check code imports for known observability/infra tools
        let tool_checks = [
            ("datadog", "Datadog", "Metrics live in Datadog — not in the graph"),
            ("sentry", "Sentry", "Error tracking — check sentry.io dashboard"),
            ("@prisma", "Database queries", "DB query tracing not in graph"),
            ("prometheus", "Prometheus", "Metrics live in Prometheus — not in the graph"),
            ("grafana", "Grafana", "Dashboards live in Grafana — not in the graph"),
            ("pagerduty", "PagerDuty", "Alert history lives in PagerDuty — not in the graph"),
            ("cloudwatch", "AWS CloudWatch", "Logs live in CloudWatch — not in the graph"),
            ("newrelic", "New Relic", "Telemetry lives in New Relic — not in the graph"),
        ];

        for (import_keyword, tool_name, hint) in &tool_checks {
            // Check if code imports this tool
            if let Ok(rows) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (f:CodeFunction {{repo: '{}'}}) WHERE toLower(f.body) CONTAINS '{}' RETURN count(f)",
                    repo, import_keyword
                ),
                &[],
            ) {
                let used_in_code = rows.first().map(|r| r[0].as_i64() > 0).unwrap_or(false);
                if used_in_code {
                    // Check if we have data from this tool in the graph
                    // (we don't have dedicated nodes for most of these yet)
                    let has_data = match *import_keyword {
                        "sentry" => slack_count > 0, // Sentry errors come through Slack
                        "@prisma" => false, // We don't track DB queries
                        _ => false,
                    };
                    if !has_data {
                        missing_integrations.push((tool_name, hint));
                    }
                }
            }
        }

        // Check Slack for mentions of tools not in the graph
        let slack_tool_checks = [
            ("datadog", "Datadog"),
            ("grafana", "Grafana"),
            ("pagerduty", "PagerDuty"),
            ("cloudwatch", "CloudWatch"),
            ("new relic", "New Relic"),
            ("kibana", "Kibana/ELK"),
            ("splunk", "Splunk"),
            ("opsgenie", "OpsGenie"),
        ];

        for (keyword, tool_name) in &slack_tool_checks {
            if missing_integrations.iter().any(|(n, _)| n == tool_name) { continue; }
            if let Ok(rows) = self.query_text(
                self.require_graph()?,
                &format!(
                    "MATCH (m:SlackMessage) WHERE toLower(m.text) CONTAINS '{}' RETURN count(m)",
                    keyword
                ),
                &[],
            ) {
                let mentioned = rows.first().map(|r| r[0].as_i64() > 0).unwrap_or(false);
                if mentioned {
                    missing_integrations.push((tool_name, "Mentioned in Slack but not connected to Savants"));
                }
            }
        }

        if !missing_integrations.is_empty() {
            output.push(String::new());
            output.push("BLIND SPOTS — tools your team uses that Savants can't see:".to_string());
            for (tool, hint) in &missing_integrations {
                output.push(format!("  ⚠️ {} — {}", tool, hint));
            }
            output.push(String::new());
            output.push("Connecting these would improve diagnosis accuracy.".to_string());
        }

        Ok(output.join("\n"))
    }

    fn tool_radar(&self, args: &Value) -> Result<String, String> {
        let user = arg_str(args, "user")?;
        let hours = args.get("hours").and_then(|v| v.as_f64()).unwrap_or(24.0);

        let radar = match crate::radar::PersonalRadar::from_graph(self.require_graph()?, &user) {
            Some(r) => r,
            None => return Err(format!("Could not find user '{}' in the context engine. Try your Slack username, git author name, or email.", user)),
        };

        let items = radar.scan(self.require_graph()?, hours);
        Ok(radar.format_digest(&items))
    }

    // ---------------------------------------------------------------
    // JSON-RPC response helpers
    // ---------------------------------------------------------------

    fn response(&self, req_id: &Value, result: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": result
        })
    }

    fn error(&self, req_id: &Value, code: i32, message: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": code,
                "message": message
            }
        })
    }

    fn tool_diagnose(&self, args: &Value) -> Result<String, String> {
        let since = args.get("since_minutes").and_then(|v| v.as_i64()).unwrap_or(60);
        let sev = args.get("min_severity").and_then(|v| v.as_str()).unwrap_or("WARN");

        let mut sections = Vec::new();

        // Host state
        match self.tool_host_state(&json!({})) {
            Ok(s) => sections.push(s),
            Err(_) => {}
        }

        // Host story
        match self.tool_host_story(&json!({"since_minutes": since, "min_severity": sev})) {
            Ok(s) if !s.contains("No significant") => sections.push(s),
            _ => {}
        }

        // Find K8s clusters
        let cluster_names = self.find_cluster_names();
        for cluster in &cluster_names {
            match self.tool_cluster_state(&json!({"cluster": cluster})) {
                Ok(s) => sections.push(s),
                Err(_) => {}
            }
            match self.tool_pod_story(&json!({
                "cluster": cluster,
                "since_minutes": since,
                "min_severity": sev,
                "limit": 10
            })) {
                Ok(s) if !s.contains("No significant") => sections.push(s),
                _ => {}
            }
        }

        if sections.is_empty() {
            return Ok("No infrastructure data found. Run `savants up` to ingest your infrastructure first.".into());
        }

        Ok(sections.join("\n\n---\n\n"))
    }

    fn tool_saql_query(&self, args: &Value) -> Result<String, String> {
        let q_str = arg_str(args, "q")?;
        let parsed = crate::saql::parse(&q_str)?;
        crate::saql::execute(&parsed, self.require_graph()?)
    }

    fn find_cluster_names(&self) -> Vec<String> {
        let mut clusters = Vec::new();
        // Check default graph for K8sCluster nodes
        if let Some(client) = self.client.as_ref() {
            if let Ok(r) = client.query("MATCH (c:K8sCluster) RETURN c.name", &[]) {
                for row in &r.rows {
                    if let Some(name) = row.first() {
                        let n = name.as_str().to_string();
                        if !n.is_empty() { clusters.push(n); }
                    }
                }
            }
        }
        // Also try well-known names
        for name in &["astra-k3s", "default", "production", "staging"] {
            if clusters.iter().any(|c| c == *name) { continue; }
            let graph_name = name.replace("-", "_");
            if let Ok(c) = GraphClient::new(&graph_name) {
                if let Ok(r) = c.query("MATCH (p:K8sPod) RETURN count(p)", &[]) {
                    if r.rows.first().map(|r| r[0].as_i64()).unwrap_or(0) > 0 {
                        clusters.push(name.to_string());
                    }
                }
            }
        }
        clusters
    }

    // ───────────────────────────────────────────────────────────────
    // Guard Management MCP Tools
    // ───────────────────────────────────────────────────────────────

    fn tool_guard_list(&self) -> Result<String, String> {
        let output = std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "savants".into()))
            .args(["guard", "list"])
            .output()
            .map_err(|e| format!("Failed to run savants guard list: {}", e))?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !stdout.is_empty() {
            Ok(stdout)
        } else if !stderr.is_empty() {
            Ok(stderr)
        } else {
            Ok("No guard rules configured. Run guard_preset to apply a preset.".to_string())
        }
    }

    fn tool_guard_add(&self, args: &Value) -> Result<String, String> {
        let rule = args.get("rule").and_then(|v| v.as_str())
            .ok_or("Missing required argument: rule")?;

        let output = std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "savants".into()))
            .args(["guard", "add", rule])
            .output()
            .map_err(|e| format!("Failed to run savants guard add: {}", e))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let combined = format!("{}{}", stdout, stderr);
        if combined.trim().is_empty() {
            Ok(format!("Added rule: {}", rule))
        } else {
            Ok(combined)
        }
    }

    fn tool_guard_remove(&self, args: &Value) -> Result<String, String> {
        let number = args.get("number").and_then(|v| v.as_i64())
            .ok_or("Missing required argument: number")?;

        let output = std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "savants".into()))
            .args(["guard", "remove", &number.to_string()])
            .output()
            .map_err(|e| format!("Failed to run savants guard remove: {}", e))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let combined = format!("{}{}", stdout, stderr);
        if combined.trim().is_empty() {
            Ok(format!("Removed rule #{}", number))
        } else {
            Ok(combined)
        }
    }

    fn tool_guard_status(&self) -> Result<String, String> {
        let output = std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "savants".into()))
            .args(["guard", "status"])
            .output()
            .map_err(|e| format!("Failed to run savants guard status: {}", e))?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !stdout.is_empty() {
            Ok(stdout)
        } else {
            Ok(stderr)
        }
    }

    fn tool_guard_preset(&self, args: &Value) -> Result<String, String> {
        let name = args.get("name").and_then(|v| v.as_str())
            .ok_or("Missing required argument: name")?;

        let output = std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "savants".into()))
            .args(["guard", "preset", name])
            .output()
            .map_err(|e| format!("Failed to run savants guard preset: {}", e))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let combined = format!("{}{}", stdout, stderr);
        if combined.trim().is_empty() {
            Ok(format!("Applied preset: {}", name))
        } else {
            Ok(combined)
        }
    }

    fn tool_guard_disable(&self, args: &Value) -> Result<String, String> {
        let number = args.get("number").and_then(|v| v.as_i64())
            .ok_or("Missing required argument: number")?;

        let output = std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "savants".into()))
            .args(["guard", "disable", &number.to_string()])
            .output()
            .map_err(|e| format!("Failed to run savants guard disable: {}", e))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let combined = format!("{}{}", stdout, stderr);
        if combined.trim().is_empty() {
            Ok(format!("Disabled rule #{}", number))
        } else {
            Ok(combined)
        }
    }

    fn tool_guard_enable(&self, args: &Value) -> Result<String, String> {
        let number = args.get("number").and_then(|v| v.as_i64())
            .ok_or("Missing required argument: number")?;

        let output = std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "savants".into()))
            .args(["guard", "enable", &number.to_string()])
            .output()
            .map_err(|e| format!("Failed to run savants guard enable: {}", e))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let combined = format!("{}{}", stdout, stderr);
        if combined.trim().is_empty() {
            Ok(format!("Enabled rule #{}", number))
        } else {
            Ok(combined)
        }
    }

    // ── Knowledge Graph Tools (cloud-backed) ──

    fn cloud_api_call(&self, method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
        let cloud_url = std::env::var("SAVANTS_CLOUD_URL")
            .unwrap_or_else(|_| "https://api.savants.cloud".to_string());
        let api_key = std::env::var("SAVANTS_API_KEY")
            .map_err(|_| "Not connected to savants cloud. Run `savants connect cloud` first.".to_string())?;

        let url = format!("{}/api/v1/knowledge{}", cloud_url, path);
        let mut cmd = std::process::Command::new("curl");
        cmd.args(["-s", "-w", "\n%{http_code}", "--max-time", "30"]);
        cmd.args(["-X", method]);
        cmd.args(["-H", &format!("Authorization: Bearer {}", api_key)]);
        cmd.args(["-H", "Content-Type: application/json"]);

        if let Some(b) = body {
            cmd.args(["-d", b]);
        }

        cmd.arg(&url);

        let output = cmd.output().map_err(|e| format!("API call failed: {}", e))?;
        let full = String::from_utf8_lossy(&output.stdout).to_string();

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(format!("Network error: {}", stderr));
        }

        // Parse body and HTTP status code from -w output
        let parts: Vec<&str> = full.rsplitn(2, '\n').collect();
        let (status_str, body_str) = if parts.len() == 2 {
            (parts[0].trim(), parts[1])
        } else {
            ("0", full.as_str())
        };
        let status: u16 = status_str.parse().unwrap_or(0);

        if status >= 200 && status < 300 {
            Ok(body_str.to_string())
        } else {
            // Try to extract error message from JSON response
            if let Ok(parsed) = serde_json::from_str::<Value>(body_str) {
                let msg = parsed.get("error").and_then(|v| v.as_str()).unwrap_or(body_str);
                Err(format!("API error ({}): {}", status, msg))
            } else {
                Err(format!("API error ({}): {}", status, body_str))
            }
        }
    }

    fn tool_knowledge_remember(&self, args: &Value) -> Result<String, String> {
        let content = arg_str(args, "content")?;
        let node_type = arg_str(args, "node_type")?;
        let source = args.get("source").and_then(|v| v.as_str()).unwrap_or("mcp");
        let confidence = args.get("confidence").and_then(|v| v.as_f64()).unwrap_or(1.0);

        let mut fact = json!({
            "content": content,
            "node_type": node_type,
            "source": source,
            "confidence": confidence,
        });

        if let Some(supersedes) = args.get("supersedes").and_then(|v| v.as_str()) {
            fact["supersedes"] = json!(supersedes);
        }

        if let Some(relations) = args.get("relations") {
            fact["relations"] = relations.clone();
        }

        let body = json!({ "facts": [fact] });
        let result = self.cloud_api_call("POST", "/remember", Some(&body.to_string()))?;

        let parsed: Value = serde_json::from_str(&result).unwrap_or(json!({}));
        let stored = parsed.get("stored").and_then(|v| v.as_u64()).unwrap_or(0);
        let node_ids = parsed.get("node_ids").and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();

        if stored > 0 {
            Ok(format!("Remembered: [{}] {}\nNode ID: {}", node_type, content, node_ids))
        } else {
            let errors = parsed.get("errors").and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
                .unwrap_or_else(|| "Unknown error".to_string());
            Err(format!("Failed to remember: {}", errors))
        }
    }

    fn tool_knowledge_recall(&self, args: &Value) -> Result<String, String> {
        let query = arg_str(args, "query")?;
        let include_episodes = args.get("include_episodes").and_then(|v| v.as_bool()).unwrap_or(false);

        let mut body = json!({
            "query": query,
            "include_episodes": include_episodes,
        });

        if let Some(types) = args.get("node_types") {
            body["node_types"] = types.clone();
        }
        if let Some(max_tokens) = args.get("max_tokens").and_then(|v| v.as_u64()) {
            body["max_tokens"] = json!(max_tokens);
        }
        if let Some(user_scope) = args.get("user_scope").and_then(|v| v.as_str()) {
            body["user_scope"] = json!(user_scope);
        }

        let result = self.cloud_api_call("POST", "/recall", Some(&body.to_string()))?;

        let parsed: Value = serde_json::from_str(&result).unwrap_or(json!({}));
        let context = parsed.get("context").and_then(|v| v.as_str()).unwrap_or("");
        let empty = json!({});
        let sources = parsed.get("sources").unwrap_or(&empty);

        if context.is_empty() {
            Ok("No relevant knowledge found.".to_string())
        } else {
            let vector = sources.get("vector_matches").and_then(|v| v.as_u64()).unwrap_or(0);
            let graph = sources.get("graph_connections").and_then(|v| v.as_u64()).unwrap_or(0);
            let policies = sources.get("policies").and_then(|v| v.as_u64()).unwrap_or(0);
            let episodes = sources.get("episodes").and_then(|v| v.as_u64()).unwrap_or(0);

            Ok(format!(
                "{}\n\n---\nSources: {} facts, {} connections, {} policies, {} episodes",
                context, vector, graph, policies, episodes
            ))
        }
    }

    fn tool_knowledge_forget(&self, args: &Value) -> Result<String, String> {
        let node_id = arg_str(args, "node_id")?;
        let body = json!({ "node_id": node_id });
        let result = self.cloud_api_call("POST", "/forget", Some(&body.to_string()))?;

        let parsed: Value = serde_json::from_str(&result).unwrap_or(json!({}));
        if parsed.get("forgotten").and_then(|v| v.as_bool()).unwrap_or(false) {
            Ok(format!("Forgotten node: {}", node_id))
        } else {
            let error = parsed.get("error").and_then(|v| v.as_str()).unwrap_or("Unknown error");
            Err(format!("Failed to forget: {}", error))
        }
    }

    fn tool_knowledge_list(&self, args: &Value) -> Result<String, String> {
        let mut params = vec![];
        if let Some(t) = args.get("type").and_then(|v| v.as_str()) {
            params.push(format!("type={}", simple_url_encode(t)));
        }
        if let Some(q) = args.get("q").and_then(|v| v.as_str()) {
            params.push(format!("q={}", simple_url_encode(q)));
        }
        if let Some(page) = args.get("page").and_then(|v| v.as_u64()) {
            params.push(format!("page={}", page));
        }
        if let Some(limit) = args.get("limit").and_then(|v| v.as_u64()) {
            params.push(format!("limit={}", limit));
        }

        let query_str = if params.is_empty() { String::new() } else { format!("?{}", params.join("&")) };
        let path = format!("/nodes{}", query_str);
        let result = self.cloud_api_call("GET", &path, None)?;

        let parsed: Value = serde_json::from_str(&result).unwrap_or(json!({}));
        let total = parsed.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
        let page = parsed.get("page").and_then(|v| v.as_u64()).unwrap_or(1);

        let mut lines = vec![format!("Knowledge Nodes (page {}, {} total):", page, total)];

        if let Some(nodes) = parsed.get("nodes").and_then(|v| v.as_array()) {
            for node in nodes {
                let id = node.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                let nt = node.get("node_type").and_then(|v| v.as_str()).unwrap_or("?");
                let content = node.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let truncated = if content.len() > 80 { &content[..80] } else { content };
                let confidence = node.get("confidence").and_then(|v| v.as_f64()).unwrap_or(1.0);
                let conf_str = if confidence < 1.0 { format!(" ({:.0}%)", confidence * 100.0) } else { String::new() };
                lines.push(format!("  [{}] {}{} ({})", nt, truncated, conf_str, id));
            }
        }

        Ok(lines.join("\n"))
    }

    fn tool_knowledge_stats(&self) -> Result<String, String> {
        let result = self.cloud_api_call("GET", "/stats", None)?;

        let parsed: Value = serde_json::from_str(&result).unwrap_or(json!({}));
        let nodes = parsed.get("nodes").and_then(|v| v.as_u64()).unwrap_or(0);
        let edges = parsed.get("edges").and_then(|v| v.as_u64()).unwrap_or(0);
        let episodes = parsed.get("episodes").and_then(|v| v.as_u64()).unwrap_or(0);

        let mut lines = vec![
            format!("Knowledge Graph Stats:"),
            format!("  Nodes: {}", nodes),
            format!("  Edges: {}", edges),
            format!("  Episodes: {}", episodes),
        ];

        if let Some(by_type) = parsed.get("by_type").and_then(|v| v.as_object()) {
            if !by_type.is_empty() {
                lines.push("  By type:".to_string());
                for (k, v) in by_type {
                    lines.push(format!("    {}: {}", k, v));
                }
            }
        }

        if let Some(recent) = parsed.get("recent").and_then(|v| v.as_array()) {
            if !recent.is_empty() {
                lines.push("  Recent:".to_string());
                for node in recent {
                    let nt = node.get("node_type").and_then(|v| v.as_str()).unwrap_or("?");
                    let content = node.get("content").and_then(|v| v.as_str()).unwrap_or("");
                    lines.push(format!("    [{}] {}", nt, content));
                }
            }
        }

        Ok(lines.join("\n"))
    }
}

// ===================================================================
// Utility functions
// ===================================================================

fn lines_push_result(results: &mut Vec<String>, kind: &str, name: &str, file: &str, line: u32) {
    results.push(format!("  [{}] {} ({}:{})", kind, name, file, line));
}

fn arg_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Missing required argument: {}", key))
}

fn escape_cypher(s: &str) -> String {
    s.replace('\'', "\\'")
}

fn simple_url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{:02X}", b));
            }
        }
    }
    out
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn format_timestamp(ts: f64) -> String {
    let secs = ts as i64;
    // Simple ISO-like format without pulling in chrono
    let days_since_epoch = secs / 86400;
    let time_of_day = secs % 86400;
    let hours = time_of_day / 3600;
    let minutes = (time_of_day % 3600) / 60;
    let seconds = time_of_day % 60;

    // Approximate date calculation (good enough for display)
    // Using a simple algorithm for year/month/day from days since epoch
    let mut y = 1970;
    let mut remaining = days_since_epoch;
    loop {
        let days_in_year = if is_leap_year(y) { 366 } else { 365 };
        if remaining < days_in_year {
            break;
        }
        remaining -= days_in_year;
        y += 1;
    }
    let months = [31, if is_leap_year(y) { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut m = 1;
    for &dim in &months {
        if remaining < dim {
            break;
        }
        remaining -= dim;
        m += 1;
    }
    let d = remaining + 1;

    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", y, m, d, hours, minutes, seconds)
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

// ---------------------------------------------------------------
// Ask router intent classification
// ---------------------------------------------------------------

enum AskIntent {
    Callers(String),
    Xray(String),
    BlastRadius(String),
    Skeleton(String),
    WhereUsed(String),
    Imports(String),
    DeadCode,
    Risk(String),
    CoChange(String),
    Diagnose,
    DiagnoseError(String),
    Search(String),
}

fn extract_after_phrases(q: &str, phrases: &[&str]) -> Option<String> {
    for phrase in phrases {
        if let Some(pos) = q.find(phrase) {
            let after = q[pos + phrase.len()..].trim();
            if !after.is_empty() {
                return Some(after.to_string());
            }
        }
    }
    None
}

fn extract_between(q: &str, start: &str, end: &str) -> Option<String> {
    if let Some(s) = q.find(start) {
        let rest = &q[s + start.len()..];
        if let Some(e) = rest.find(end) {
            let mid = rest[..e].trim();
            if !mid.is_empty() {
                return Some(mid.to_string());
            }
        }
    }
    None
}

fn clean_target(s: impl AsRef<str>) -> String {
    s.as_ref()
        .trim_matches(|c: char| c == '?' || c == '.' || c == '\'' || c == '"' || c == '`' || c.is_whitespace())
        .trim_start_matches("the ")
        .trim_start_matches("function ")
        .trim_start_matches("method ")
        .trim_start_matches("class ")
        .to_string()
}

fn extract_last_identifier(q: &str) -> Option<String> {
    q.split_whitespace()
        .rev()
        .find(|w| w.len() >= 2 && w.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .map(|s| s.to_string())
}

fn extract_file_path(q: &str) -> Option<String> {
    q.split_whitespace()
        .find(|w| w.contains('.') && (w.contains('/') || w.ends_with(".py") || w.ends_with(".rs")
            || w.ends_with(".ts") || w.ends_with(".js") || w.ends_with(".go")
            || w.ends_with(".java") || w.ends_with(".rb") || w.ends_with(".c")
            || w.ends_with(".cpp") || w.ends_with(".cs")))
        .map(|s| s.to_string())
}

#[cfg(test)]
mod language_boundary_edge_resolution {
    use super::*;
    use crate::code_parser::{CallSite, ParseResult, ParsedEntity};

    fn entity(name: &str, file: &str, kind: &str) -> ParsedEntity {
        ParsedEntity {
            kind: kind.to_string(),
            name: name.to_string(),
            file: file.to_string(),
            line: 1,
            end_line: 2,
            params: vec![],
            body: String::new(),
            import_source: String::new(),
            import_names: vec![],
        }
    }

    fn call(caller_file: &str, caller: &str, callee: &str) -> CallSite {
        // Unresolved on purpose: these tests exercise the query-time
        // fallback that an index predating resolution takes.
        CallSite {
            caller_file: caller_file.to_string(),
            caller_name: caller.to_string(),
            callee_name: callee.to_string(),
            callee_file: None,
            receiver: None,
            confidence: crate::code_parser::EdgeConfidence::Unresolved,
            line: 0,
        }
    }

    // ── language_family ────────────────────────────────────────────────

    #[test]
    fn dialects_that_really_call_each_other_share_a_family() {
        // JS/TS interop is real: a .ts file importing from .js is one unit.
        for a in ["a.ts", "a.tsx", "a.js", "a.jsx", "a.mjs", "a.cjs"] {
            for b in ["b.ts", "b.tsx", "b.js", "b.jsx", "b.mjs", "b.cjs"] {
                assert!(
                    McpServer::same_language_family(a, b),
                    "{a} and {b} are one language family"
                );
            }
        }
        // C and its headers are one unit too.
        assert!(McpServer::same_language_family("x.c", "x.h"));
        assert!(McpServer::same_language_family("x.cpp", "x.hpp"));
        // JVM languages interoperate directly.
        assert!(McpServer::same_language_family("A.java", "B.kt"));
    }

    /// Rule 7 shape: the negative cases, drawn from edges this repo's own
    /// index actually fabricated.
    #[test]
    fn the_observed_fabricated_pairs_are_rejected() {
        for (a, b) in [
            // sha256() in stale-artifact-guard.py -> stat() in email.ts
            ("scripts/stale-artifact-guard.py", "src/api/email.ts"),
            // _send_json() in mock_control_plane.py -> write() in router.ts
            ("tests/mock_control_plane.py", "src/router.ts"),
            // _handle_provision() in supervisor.py -> success() in update_exec.rs
            ("supervisor.py", "src/update_exec.rs"),
        ] {
            assert!(
                !McpServer::same_language_family(a, b),
                "{a} cannot call into {b} — this exact pair was a real \
                 fabricated edge in this repo's index"
            );
        }
    }

    /// Rule 1: an extension we do not recognise means UNKNOWN, and unknown
    /// must not suppress an edge. Dropping a real caller is worse than
    /// keeping a false one, because "no callers" reads as "safe to delete".
    #[test]
    fn an_unknown_extension_never_suppresses_an_edge() {
        assert!(McpServer::same_language_family("a.zig", "b.zig"));
        assert!(McpServer::same_language_family("a.zig", "b.rs"));
        assert!(McpServer::same_language_family("Makefile", "b.rs"));
        assert!(McpServer::same_language_family("a.rs", "no_extension_at_all"));
        assert_eq!(McpServer::language_family("a.zig"), None);
        assert_eq!(McpServer::language_family("Makefile"), None);
    }

    // ── edge_crosses_language ─────────────────────────────────────────

    /// 59% of edges here name something with no definition in the index
    /// (`unwrap`, `clone`, `to_string`). Those targets are external, and the
    /// caller is still a real caller — they must survive.
    #[test]
    fn an_edge_to_an_external_target_survives() {
        let pr = ParseResult {
            repo: "t".into(),
            files: 1,
            entities: vec![entity("caller", "a.rs", "function")],
            call_sites: vec![call("a.rs", "caller", "unwrap")],
            entry_points: vec![],
        };
        assert!(
            !McpServer::edge_crosses_language(&pr, "a.rs", "unwrap"),
            "a callee with no definition in the index is external, not a \
             language violation — suppressing it would delete real callers"
        );
    }

    #[test]
    fn an_edge_whose_only_target_is_another_language_is_dropped() {
        let pr = ParseResult {
            repo: "t".into(),
            files: 2,
            entities: vec![
                entity("main", "supervisor.py", "function"),
                entity("success", "src/update_exec.rs", "function"),
            ],
            call_sites: vec![call("supervisor.py", "main", "success")],
            entry_points: vec![],
        };
        assert!(
            McpServer::edge_crosses_language(&pr, "supervisor.py", "success"),
            "the only `success` definition is Rust; a Python caller cannot \
             reach it"
        );
    }

    /// The case that must not over-correct: when a name is defined in BOTH
    /// languages, the same-language definition is the real target and the
    /// edge is kept.
    #[test]
    fn a_name_defined_in_both_languages_keeps_the_same_language_edge() {
        let pr = ParseResult {
            repo: "t".into(),
            files: 3,
            entities: vec![
                entity("caller", "a.py", "function"),
                entity("stat", "b.ts", "function"),
                entity("stat", "c.py", "function"),
            ],
            call_sites: vec![call("a.py", "caller", "stat")],
            entry_points: vec![],
        };
        assert!(
            !McpServer::edge_crosses_language(&pr, "a.py", "stat"),
            "a Python caller of `stat` reaches the Python definition; the \
             TypeScript one existing must not drop the edge"
        );
    }

    /// Imports name a symbol, they do not define it. Treating an import as a
    /// definition would resurrect the cross-language edge through a
    /// same-language import of a foreign name.
    #[test]
    fn an_import_is_not_a_definition_site() {
        let pr = ParseResult {
            repo: "t".into(),
            files: 2,
            entities: vec![
                entity("caller", "a.py", "function"),
                entity("stat", "b.py", "import"),
                entity("stat", "c.ts", "function"),
            ],
            call_sites: vec![call("a.py", "caller", "stat")],
            entry_points: vec![],
        };
        assert!(
            McpServer::edge_crosses_language(&pr, "a.py", "stat"),
            "the only real definition of `stat` is TypeScript; a Python \
             IMPORT of that name is not a Python definition"
        );
        assert_eq!(
            McpServer::definition_files(&pr, "stat"),
            vec!["c.ts"],
            "imports must be excluded from definition sites"
        );
    }

    // ── against the real index (rule 4) ───────────────────────────────

    /// Measure the production path on the real on-disk index, not a fixture.
    /// Pins the direction of the fix: fabricated edges exist, the filter
    /// removes them, and it removes ONLY them.
    #[test]
    fn the_filter_removes_cross_language_edges_from_the_real_index() {
        let path = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".savants/code-index/savants.json");
        if !path.exists() {
            // Not a silent skip: the fixture-based cases above already
            // asserted the contract (rule 2).
            eprintln!("note: {} absent, live arm not exercised", path.display());
            return;
        }
        let data = std::fs::read_to_string(&path).expect("read the index");
        let pr: ParseResult = match serde_json::from_str(&data) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("note: index not parseable here ({e}), live arm skipped");
                return;
            }
        };

        let mut crossing = 0usize;
        let mut kept = 0usize;
        for cs in &pr.call_sites {
            if McpServer::edge_crosses_language(&pr, &cs.caller_file, &cs.callee_name) {
                crossing += 1;
            } else {
                kept += 1;
            }
        }
        assert!(kept > 0, "the filter must not remove every edge");
        // The measured rate was 463 of 6,485 single-target edges. Assert the
        // property, not the exact count, so an index refresh does not fail
        // this test: some edges cross, and the overwhelming majority do not.
        assert!(
            crossing > 0,
            "this index is known to contain cross-language edges; finding \
             zero means the filter stopped working, not that the data \
             got clean"
        );
        let pct = 100.0 * crossing as f64 / pr.call_sites.len() as f64;
        assert!(
            pct < 25.0,
            "dropping {pct:.0}% of all edges means the filter is too \
             aggressive, not that the index is bad"
        );
    }
}

#[cfg(test)]
mod dead_code_warns_about_unseeable_edges {
    use super::*;
    use crate::code_parser::{CallSite, ParseResult, ParsedEntity};

    fn ent(name: &str, file: &str, body: &str) -> ParsedEntity {
        ParsedEntity {
            kind: "function".to_string(),
            name: name.to_string(),
            file: file.to_string(),
            line: 1,
            end_line: 2,
            body: body.to_string(),
            params: vec![],
            import_source: String::new(),
            import_names: vec![],
        }
    }

    fn pr(entities: Vec<ParsedEntity>, call_sites: Vec<CallSite>) -> ParseResult {
        ParseResult {
            repo: "t".into(),
            files: 1,
            entities,
            call_sites,
            entry_points: vec![],
        }
    }

    /// The fallback name list must stay project-agnostic.
    ///
    /// 2026-10-28: it contained `poll_telegram` — carried over from another
    /// project, zero occurrences in this repo — and `scan_loop`. A hardcoded
    /// entry-point name is wrong by default on every repo but the one it was
    /// written against, and this list is what a pre-detection index falls
    /// back to, so a stale name silently spares a dead function or hides a
    /// live one.
    #[test]
    fn the_fallback_list_names_nothing_project_specific() {
        let src = std::fs::read_to_string(file!()).expect("read this file");
        let i = src
            .find("let entry_points = [")
            .expect("the fallback list exists");
        let decl = &src[i..i + src[i..].find("];").expect("list terminator")];

        // Names from somebody else's codebase. If one reappears, the list has
        // been copied from a project again rather than reasoned about.
        for leaked in [
            "poll_telegram", "scan_loop", "process_webhook", "consume_queue",
            "handle_telegram", "lambda_handler_v2",
        ] {
            // `lambda_handler` is a real AWS convention and stays; the
            // versioned variant is the project-specific shape.
            if leaked == "lambda_handler_v2" && !decl.contains(leaked) {
                continue;
            }
            assert!(
                !decl.contains(leaked),
                "`{leaked}` is specific to some other codebase; the fallback \
                 list must be generic. Found in: {decl}"
            );
        }
        // And it must still cover the universal ones, or the fallback arm
        // reports every entry point as dead.
        for universal in ["main", "run", "start", "handler"] {
            assert!(
                decl.contains(&format!("\"{universal}\"")),
                "`{universal}` is a universal entry-point name and must stay: {decl}"
            );
        }
    }

    /// The MCP schema has always advertised `file` and a result limit. Before
    /// this test, `file` was accepted and silently ignored, and the list stopped
    /// at 30 rows — so a real repo with 172 unused files could never see them.
    #[test]
    fn path_filter_and_limit_are_honored() {
        let srv = McpServer::for_tests();
        let mut entities = Vec::new();
        for i in 0..40 {
            entities.push(ent(&format!("orphan_a{i}"), "a.rs", "1"));
        }
        for i in 0..5 {
            entities.push(ent(&format!("orphan_b{i}"), "b.rs", "1"));
        }
        let p = pr(entities, vec![]);

        let filtered = srv
            .render_dead_code_filtered(&p, Some("b.rs"), 0)
            .expect("rendered");
        assert!(filtered.contains("orphan_b0"), "{filtered}");
        assert!(!filtered.contains("orphan_a0"), "path filter ignored:\n{filtered}");
        assert!(!filtered.contains("more (re-run"), "limit 0 must print all filtered rows:\n{filtered}");

        let all = srv
            .render_dead_code_filtered(&p, None, 0)
            .expect("rendered");
        assert_eq!(
            all.lines().filter(|l| l.trim_start().contains(" orphan_")).count(),
            45,
            "limit 0 must print every candidate, not the old 30-row cap:\n{all}"
        );

        let capped = srv
            .render_dead_code_filtered(&p, None, 10)
            .expect("rendered");
        assert!(
            capped.contains("... and 35 more"),
            "the limit must be explicit and tell the reader how many rows are hidden:\n{capped}"
        );
    }

    /// End-to-end through the MCP argument path, not just the renderer:
    /// the regression is that `file` and `limit` were accepted by the schema
    /// and dropped by `tool_dead_code`. This test therefore calls the same
    /// function an MCP client calls, with a real index file.
    #[test]
    fn tool_dead_code_reads_file_and_limit_from_args() {
        let srv = McpServer::for_tests();
        let repo = format!("dead-code-regression-{}", std::process::id());
        let dir = dirs::home_dir()
            .expect("home")
            .join(".savants")
            .join("code-index");
        std::fs::create_dir_all(&dir).expect("create index dir");
        let path = dir.join(format!("{repo}.json"));

        let mut entities = Vec::new();
        for i in 0..35 {
            entities.push(ent(&format!("orphan_a{i}"), "a.rs", "1"));
        }
        for i in 0..5 {
            entities.push(ent(&format!("orphan_b{i}"), "b.rs", "1"));
        }
        let p = pr(entities, vec![]);
        std::fs::write(&path, serde_json::to_string(&p).expect("serialize"))
            .expect("write index");

        let args = serde_json::json!({
            "repo": repo,
            "file": "b.rs",
            "limit": 0
        });
        let out = srv.tool_dead_code(&args).expect("tool call");
        let _ = std::fs::remove_file(&path);

        assert!(out.contains("orphan_b0"), "file filter was ignored:\n{out}");
        assert!(!out.contains("orphan_a0"), "file filter was ignored:\n{out}");
        assert!(
            !out.contains("more (re-run"),
            "limit 0 must return all filtered candidates:\n{out}"
        );
    }

    /// The dead-code answer must state its own edge-resolution coverage.
    ///
    /// 2026-10-28. Reachability is only as complete as resolution: the BFS can
    /// follow a resolved edge and nothing else, so an unresolved call makes
    /// its target look unreachable. On this repo 10% of edges resolve and 561
    /// of 1,930 reported rows are named by an edge the walk could not
    /// traverse — they may well be live. A count computed from a tenth of the
    /// edges is an upper bound, and an answer that does not say so invites
    /// someone to delete from it (rules 1 and 5).
    #[test]
    fn a_low_resolution_index_reports_itself_as_an_upper_bound() {
        let srv = McpServer::for_tests();
        // One entry point, one orphan, and an edge the walk cannot follow.
        let mut p = pr(
            vec![
                ent("main", "app.rs", "helper()"),
                ent("helper", "app.rs", "1"),
                ent("orphan", "app.rs", "2"),
            ],
            vec![
                CallSite {
                    caller_file: "app.rs".into(),
                    caller_name: "main".into(),
                    callee_name: "helper".into(),
                    callee_file: Some("app.rs".into()),
                    receiver: None,
                    confidence: crate::code_parser::EdgeConfidence::Resolved,
                    line: 0,
                },
                // Unresolved, and it names `orphan` — the exact shape that
                // makes a live function look dead.
                CallSite {
                    caller_file: "other.rs".into(),
                    caller_name: "caller".into(),
                    callee_name: "orphan".into(),
                    callee_file: None,
                    receiver: Some("obj".into()),
                    confidence: crate::code_parser::EdgeConfidence::Ambiguous,
                    line: 0,
                },
            ],
        );
        p.entry_points = vec![crate::code_parser::EntryPoint {
            file: "app.rs".into(),
            name: "main".into(),
            kind: crate::code_parser::EntryKind::ProcessMain,
            evidence: "fn main".into(),
        }];

        let out = srv.render_dead_code(&p).expect("rendered");
        assert!(
            out.contains("UPPER BOUND"),
            "a half-resolved index must say its unreachable count is an upper \
             bound, not a finding:\n{out}"
        );
        assert!(
            out.contains("shortlist to verify"),
            "and must refuse to present itself as a delete list:\n{out}"
        );
        assert!(
            out.contains("named by an unresolved edge"),
            "and must count the rows that an unresolved edge might explain, \
             which is the number that tells a reader how much to distrust:\n{out}"
        );
    }

    /// And the converse: a fully-resolved index must NOT carry the caveat.
    /// A warning on every answer is a warning nobody reads — the failure mode
    /// that killed the last detection hook in this repo.
    #[test]
    fn a_fully_resolved_index_carries_no_upper_bound_caveat() {
        let srv = McpServer::for_tests();
        let mut p = pr(
            vec![
                ent("main", "app.rs", "helper()"),
                ent("helper", "app.rs", "1"),
                ent("orphan", "app.rs", "2"),
            ],
            vec![CallSite {
                caller_file: "app.rs".into(),
                caller_name: "main".into(),
                callee_name: "helper".into(),
                callee_file: Some("app.rs".into()),
                receiver: None,
                confidence: crate::code_parser::EdgeConfidence::Resolved,
                line: 0,
            }],
        );
        p.entry_points = vec![crate::code_parser::EntryPoint {
            file: "app.rs".into(),
            name: "main".into(),
            kind: crate::code_parser::EntryKind::ProcessMain,
            evidence: "fn main".into(),
        }];
        let out = srv.render_dead_code(&p).expect("rendered");
        assert!(
            !out.contains("UPPER BOUND"),
            "100% of edges resolve here, so the caveat must stay quiet:\n{out}"
        );
        assert!(
            out.contains("orphan"),
            "the genuinely unreachable function is still reported:\n{out}"
        );
    }

    /// An index with NO recorded entry points must fall back to in-degree,
    /// never to "reachable from nothing" — which would report every function
    /// in the repo as dead.
    ///
    /// This is the most destructive answer the tool can give, and it is what
    /// an older index would produce without the guard. Mutation M3 removed
    /// the guard and the other dead-code tests stayed green, so this test
    /// exists specifically to catch it.
    #[test]
    fn an_index_without_entry_points_does_not_declare_everything_dead() {
        let srv = McpServer::for_tests();
        // Two live functions, one calling the other, and NO entry points —
        // exactly the shape of an index written before detection existed.
        let legacy = pr(
            vec![
                ent("main_loop", "app.rs", "worker()"),
                ent("worker", "app.rs", "1"),
            ],
            vec![CallSite {
                caller_file: "app.rs".into(),
                caller_name: "main_loop".into(),
                callee_name: "worker".into(),
                callee_file: Some("app.rs".into()),
                receiver: None,
                confidence: crate::code_parser::EdgeConfidence::Resolved,
                line: 0,
            }],
        );
        assert!(
            legacy.entry_points.is_empty(),
            "the fixture must have no entry points for this test to mean anything"
        );
        let out = srv.render_dead_code(&legacy).expect("rendered");

        // `worker` HAS a caller, so in-degree must spare it. Under a
        // reachable-from-nothing bug it would be listed.
        assert!(
            !out.contains("worker() - no callers"),
            "a called function must not be reported dead when the root set is \
             unknown; got:\n{out}"
        );
        assert!(
            out.contains("NO ENTRY POINTS"),
            "the answer must SAY it is the weaker in-degree one, or a reader \
             cannot tell which question was answered: {out}"
        );
        assert!(
            out.contains("savants up"),
            "and name the way to get the stronger answer: {out}"
        );
    }

    /// 2026-10-27, found by building the fixture the eval SHOULD have had.
    /// A Python worker reaching a handler through
    /// `getattr(handlers, PREFIX + mode)` was listed as dead with full
    /// confidence. grep found only the definition and said nothing; this
    /// tool found no callers and recommended deletion. Silence is
    /// survivable; a confident wrong recommendation costs working code.
    #[test]
    fn the_observed_getattr_dispatch_is_detected() {
        let p = pr(
            vec![ent(
                "process",
                "svc/worker.py",
                "fn = getattr(handlers, HANDLER_PREFIX + job[\"mode\"])",
            )],
            vec![],
        );
        assert_eq!(
            McpServer::reflective_dispatch_sites(&p),
            vec!["svc/worker.py".to_string()],
            "the exact construct that made dead_code wrong must be detected"
        );
    }

    /// Rule 7: whole tokens. A name merely CONTAINING a marker must not
    /// raise a false alarm — a warning on every repo is a warning nobody
    /// reads.
    #[test]
    fn marker_lookalikes_do_not_trip_the_detector() {
        for body in [
            "let my_getattribute = 1;",
            "// the getattr docs explain this",
            "struct Reflector { get: u8 }",
            "evaluate(x)",
            "let executed = true;",
            "sender(:ok)",
        ] {
            let p = pr(vec![ent("f", "a.rs", body)], vec![]);
            assert!(
                McpServer::reflective_dispatch_sites(&p).is_empty(),
                "must not flag: {body:?}"
            );
        }
    }

    #[test]
    fn the_other_reflective_constructs_are_covered() {
        for (body, label) in [
            ("importlib.import_module(name)", "python importlib"),
            ("globals()[fn_name]()", "python globals"),
            ("eval(expr)", "eval"),
            ("Reflect.get(obj, key)", "javascript Reflect"),
            ("def method_missing(name)", "ruby method_missing"),
            ("obj.public_send(verb)", "ruby public_send"),
        ] {
            let p = pr(vec![ent("f", "a.x", body)], vec![]);
            assert!(
                !McpServer::reflective_dispatch_sites(&p).is_empty(),
                "{label} makes a call graph incomplete and must be flagged: {body:?}"
            );
        }
    }

    /// The warning must reach the OUTPUT, not just the detector. A check
    /// whose verdict never surfaces is not a check.
    #[test]
    fn the_warning_appears_in_the_dead_code_answer_and_only_when_earned() {
        let srv = McpServer::for_tests();

        let risky = pr(
            vec![
                ent("orphan", "lib.py", "return 1"),
                ent("dispatch", "worker.py", "fn = getattr(mod, key)"),
            ],
            vec![],
        );
        let out = srv.render_dead_code(&risky).expect("rendered");
        assert!(out.contains("WARNING"), "the warning must surface: {out}");
        assert!(
            out.contains("REACHED AND LIVE"),
            "it must say the list may contain live code, not merely that \
             reflection exists: {out}"
        );
        assert!(
            out.contains("worker.py"),
            "naming the file is what makes the warning actionable: {out}"
        );

        let clean = pr(
            vec![
                ent("orphan", "lib.rs", "return 1"),
                ent("caller", "main.rs", "orphan()"),
            ],
            vec![],
        );
        let out = srv.render_dead_code(&clean).expect("rendered");
        assert!(
            !out.contains("WARNING"),
            "a repo with no reflection must get NO warning — noise on every \
             answer trains the reader to skip the one that matters: {out}"
        );
    }
}

#[cfg(test)]
mod ambiguous_edge_resolution {
    use super::*;
    use crate::code_parser::{CallSite, ParseResult, ParsedEntity};

    fn entity(name: &str, file: &str, kind: &str) -> ParsedEntity {
        ParsedEntity {
            kind: kind.to_string(),
            name: name.to_string(),
            file: file.to_string(),
            line: 1,
            end_line: 2,
            params: vec![],
            body: String::new(),
            import_source: String::new(),
            import_names: vec![],
        }
    }

    fn call(caller_file: &str, caller: &str, callee: &str) -> CallSite {
        // Unresolved on purpose: these tests exercise the query-time
        // fallback that an index predating resolution takes.
        CallSite {
            caller_file: caller_file.to_string(),
            caller_name: caller.to_string(),
            callee_name: callee.to_string(),
            callee_file: None,
            receiver: None,
            confidence: crate::code_parser::EdgeConfidence::Unresolved,
            line: 0,
        }
    }

    #[test]
    fn a_single_same_language_definition_is_resolved() {
        let pr = ParseResult {
            repo: "t".into(),
            files: 2,
            entities: vec![
                entity("caller", "a.rs", "function"),
                entity("target", "b.rs", "function"),
            ],
            call_sites: vec![call("a.rs", "caller", "target")],
            entry_points: vec![],
        };
        assert_eq!(
            McpServer::classify_edge(&pr, "a.rs", "target"),
            EdgeConfidence::Resolved
        );
        assert_eq!(
            McpServer::classify_edge(&pr, "a.rs", "target").marker(),
            "",
            "a resolved edge must print nothing — clean output stays clean"
        );
    }

    #[test]
    fn no_definition_anywhere_is_external_not_ambiguous() {
        // 59% of edges here. `unwrap`, `clone`, `to_string` — the target is
        // outside the repo and the caller is still a real caller.
        let pr = ParseResult {
            repo: "t".into(),
            files: 1,
            entities: vec![entity("caller", "a.rs", "function")],
            call_sites: vec![call("a.rs", "caller", "unwrap")],
            entry_points: vec![],
        };
        assert_eq!(
            McpServer::classify_edge(&pr, "a.rs", "unwrap"),
            EdgeConfidence::External
        );
    }

    /// The caller's own file defining the callee is not a guess: a same-file
    /// definition shadows any other. Verified against the real index —
    /// `main()` in continuum-stop.py calling `load_state` defined in the
    /// same file, where the other candidate was unrelated.
    #[test]
    fn a_definition_in_the_callers_own_file_wins() {
        let pr = ParseResult {
            repo: "t".into(),
            files: 2,
            entities: vec![
                entity("main", "a.py", "function"),
                entity("load_state", "a.py", "function"),
                entity("load_state", "other.py", "function"),
            ],
            call_sites: vec![call("a.py", "main", "load_state")],
            entry_points: vec![],
        };
        assert_eq!(
            McpServer::classify_edge(&pr, "a.py", "load_state"),
            EdgeConfidence::SameFile
        );
        assert_eq!(
            McpServer::classify_edge(&pr, "a.py", "load_state").marker(),
            "",
            "a same-file resolution is confident and needs no warning"
        );
    }

    /// THE CASE THIS WORK IS ABOUT. Several same-language candidates and no
    /// local one: report, never pick. 40% of ambiguous edges are common
    /// method names where NONE of the repo's definitions is the real target,
    /// so a "best guess" would manufacture a caller that does not exist.
    #[test]
    fn several_candidates_and_no_local_one_stays_ambiguous() {
        let pr = ParseResult {
            repo: "t".into(),
            files: 3,
            entities: vec![
                entity("caller", "a.rs", "function"),
                entity("len", "b.rs", "function"),
                entity("len", "c.rs", "function"),
            ],
            call_sites: vec![call("a.rs", "caller", "len")],
            entry_points: vec![],
        };
        let c = McpServer::classify_edge(&pr, "a.rs", "len");
        assert_eq!(c, EdgeConfidence::Ambiguous(2));
        assert!(
            c.marker().contains("ambiguous"),
            "an unresolved edge must SAY so; a silent pick is the defect: {}",
            c.marker()
        );
        assert!(
            c.marker().contains('2'),
            "the count tells the reader how bad the ambiguity is: {}",
            c.marker()
        );
    }

    /// An ambiguous edge must still be USABLE. Dropping it would hide a
    /// possible caller, and "no callers" reads as "safe to delete" — the
    /// more dangerous error by far (rule 1).
    #[test]
    fn an_ambiguous_edge_is_never_silently_dropped() {
        for c in [
            EdgeConfidence::Resolved,
            EdgeConfidence::SameFile,
            EdgeConfidence::Ambiguous(5),
            EdgeConfidence::External,
        ] {
            assert!(
                c.is_usable(),
                "{c:?} must still appear in results; suppressing a possible \
                 caller is worse than labelling an uncertain one"
            );
        }
    }

    /// The language filter and the classifier must agree: candidates in
    /// another language do not count toward ambiguity.
    #[test]
    fn other_language_candidates_do_not_create_ambiguity() {
        let pr = ParseResult {
            repo: "t".into(),
            files: 3,
            entities: vec![
                entity("caller", "a.py", "function"),
                entity("stat", "b.py", "function"),
                entity("stat", "c.ts", "function"),
                entity("stat", "d.ts", "function"),
            ],
            call_sites: vec![call("a.py", "caller", "stat")],
            entry_points: vec![],
        };
        assert_eq!(
            McpServer::classify_edge(&pr, "a.py", "stat"),
            EdgeConfidence::Resolved,
            "only ONE Python definition exists; the two TypeScript ones are \
             not candidates and must not make this look ambiguous"
        );
    }

    #[test]
    fn imports_do_not_count_as_candidates() {
        let pr = ParseResult {
            repo: "t".into(),
            files: 3,
            entities: vec![
                entity("caller", "a.rs", "function"),
                entity("load", "b.rs", "function"),
                entity("load", "c.rs", "import"),
            ],
            call_sites: vec![call("a.rs", "caller", "load")],
            entry_points: vec![],
        };
        assert_eq!(
            McpServer::classify_edge(&pr, "a.rs", "load"),
            EdgeConfidence::Resolved,
            "an import names a symbol, it does not define one"
        );
    }

    /// The classifier is useless if its verdict never reaches the output.
    /// These call `local_callers` — the production path, not a
    /// reimplementation (rule 4) — and assert the label appears when
    /// ambiguity exists and NOT when it does not.
    ///
    /// Why this test exists: the three warning blocks each depend on a
    /// counter, and a counter that is never incremented is dead code that
    /// still compiles. `ambiguous_edges` in local_blast_radius was exactly
    /// that for one commit.
    #[test]
    fn the_ambiguity_label_reaches_the_output_and_only_when_earned() {
        let srv = McpServer::for_tests();

        // Ambiguous: two same-language definitions, neither in the caller.
        let amb = ParseResult {
            repo: "t".into(),
            files: 3,
            entities: vec![
                entity("caller", "a.rs", "function"),
                entity("check", "b.rs", "function"),
                entity("check", "c.rs", "function"),
            ],
            call_sites: vec![call("a.rs", "caller", "check")],
            entry_points: vec![],
        };
        let out = srv
            .render_callers(&amb, "check")
            .expect("rendered the ambiguous case");
        assert!(
            out.contains("ambiguous"),
            "the per-row label must appear: {out}"
        );
        assert!(
            out.contains("NOTE:"),
            "the summary note must appear so the reader knows to verify: {out}"
        );
        assert!(
            out.contains("grep -rnw"),
            "the note must name the way to confirm, not just warn: {out}"
        );

        // Unambiguous: one definition. Clean output must stay clean.
        let clean = ParseResult {
            repo: "t".into(),
            files: 2,
            entities: vec![
                entity("caller", "a.rs", "function"),
                entity("only_one", "b.rs", "function"),
            ],
            call_sites: vec![call("a.rs", "caller", "only_one")],
            entry_points: vec![],
        };
        let out = srv
            .render_callers(&clean, "only_one")
            .expect("rendered the clean case");
        assert!(
            !out.to_lowercase().contains("ambiguous"),
            "a resolved edge must produce NO warning — noise on every answer \
             trains the reader to ignore the one that matters: {out}"
        );
        assert!(out.contains("caller"), "the real caller is still listed: {out}");
    }

    // ── the real index (rule 4) ───────────────────────────────────────

    /// Measured on the real on-disk index: ambiguity must be REPORTED and
    /// must not have been silently resolved away.
    #[test]
    fn the_real_index_still_contains_ambiguity_and_it_is_classified() {
        let path = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".savants/code-index/savants.json");
        if !path.exists() {
            eprintln!("note: {} absent, live arm not exercised", path.display());
            return;
        }
        let data = std::fs::read_to_string(&path).expect("read the index");
        let pr: ParseResult = match serde_json::from_str(&data) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("note: index not parseable here ({e}), live arm skipped");
                return;
            }
        };

        let mut counts = (0usize, 0usize, 0usize, 0usize);
        for cs in pr.call_sites.iter().take(20_000) {
            match McpServer::classify_edge(&pr, &cs.caller_file, &cs.callee_name) {
                EdgeConfidence::Resolved => counts.0 += 1,
                EdgeConfidence::SameFile => counts.1 += 1,
                EdgeConfidence::Ambiguous(_) => counts.2 += 1,
                EdgeConfidence::External => counts.3 += 1,
            }
        }
        let (resolved, same_file, ambiguous, external) = counts;
        assert!(
            external > 0,
            "this index is 59% external edges; finding none means \
             definition_files stopped working"
        );
        assert!(
            ambiguous > 0,
            "this index is known to contain ambiguous edges (18% after the \
             language filter); finding zero means the classifier silently \
             resolved them, which is the exact defect being fixed"
        );
        assert!(
            resolved + same_file > 0,
            "some edges must resolve, or the classifier is too pessimistic"
        );
    }
}

#[cfg(test)]
mod whole_token_symbol_matching {
    use super::*;

    /// The exact false positive that sent me to grep: `where_used` and
    /// `resolves_to` both reported `PlanRouterPaths` as a reference to
    /// `RouterPaths`. `grep -rnw` settled it.
    #[test]
    fn the_observed_false_positive_no_longer_matches() {
        assert!(
            !McpServer::body_mentions_symbol(
                "let p = PlanRouterPaths::new();",
                "routerpaths"
            ),
            "PlanRouterPaths is not a use of RouterPaths -- this is the bug              that made where_used untrustworthy"
        );
    }

    /// Rule 7: every extractor needs a negative-case test listing the shapes
    /// that must NOT match. These are run against the real matcher, not a
    /// reimplementation of it (rule 4).
    #[test]
    fn substring_neighbours_are_rejected() {
        for body in [
            "PlanRouterPaths::new()",      // prefixed
            "RouterPathsExt::load()",      // suffixed
            "my_RouterPaths = 1;",         // underscore-prefixed
            "RouterPaths2::new()",         // digit-suffixed
            "xRouterPathsx",               // both sides
            "ROUTERPATHSLIKE",             // case-folded, still glued
        ] {
            assert!(
                !McpServer::body_mentions_symbol(body, "routerpaths"),
                "must NOT match as a whole-token use: {body:?}"
            );
        }
    }

    /// The positive half. A boundary rule that rejects real uses is worse
    /// than the substring bug -- it turns false positives into false
    /// negatives, and rule 1 says absence must never be reported as
    /// negation.
    #[test]
    fn genuine_uses_still_match() {
        for body in [
            "let p = RouterPaths::new();",        // path separator
            "fn f(p: RouterPaths) {}",            // bare type position
            "RouterPaths",                        // whole body
            "take(&RouterPaths::default())",      // borrowed
            "cfg.RouterPaths.enabled",            // field access
            "vec![RouterPaths]",                  // bracketed
            "// RouterPaths is documented here",  // in a comment
            "let x = routerpaths_lower_input;\nlet y: RouterPaths;", // mixed
        ] {
            assert!(
                McpServer::body_mentions_symbol(body, "routerpaths"),
                "must still match as a genuine use: {body:?}"
            );
        }
    }

    #[test]
    fn case_insensitive_like_the_lookups_around_it() {
        assert!(McpServer::body_mentions_symbol("ROUTERPATHS::new()", "routerpaths"));
        assert!(McpServer::body_mentions_symbol("routerpaths::new()", "routerpaths"));
    }

    /// An empty symbol matched every body under `.contains("")`, which would
    /// have reported every entity in the index as a reference.
    #[test]
    fn an_empty_symbol_matches_nothing() {
        assert!(!McpServer::body_mentions_symbol("anything at all", ""));
    }

    /// Overlapping candidates: scanning must advance one byte, not the
    /// symbol length, or a glued first occurrence hides a real later one.
    #[test]
    fn a_glued_occurrence_does_not_hide_a_later_real_one() {
        assert!(
            McpServer::body_mentions_symbol("xRouterPaths then RouterPaths;", "routerpaths"),
            "the second occurrence is a genuine whole-token use"
        );
        // Self-overlapping symbols. Every occurrence of "aa" inside "aaa" is
        // glued to another 'a', so none is a whole-token use -- my first
        // version of this test asserted the opposite and the matcher was
        // right. Kept as a negative case precisely because I got it wrong.
        assert!(!McpServer::body_mentions_symbol("aaa", "aa"));
        assert!(!McpServer::body_mentions_symbol("aaa", "a"));
        // ... but a bounded occurrence after glued ones must still be found,
        // which is what the one-byte advance guarantees.
        assert!(McpServer::body_mentions_symbol("aaa aa", "aa"));
    }

    /// The graph's answer must agree with `grep -rnw` on this repository's
    /// REAL source, not on a fixture (rule 4).
    ///
    /// The case this exists for: `where_used("RouterPaths")` used to report
    /// functions in `commands/plan.rs`, which contains `PlanRouterPaths` and
    /// zero whole-token uses of `RouterPaths`. Verified live after the fix:
    /// 27 references, none in plan.rs.
    #[test]
    fn a_prefixed_identifier_in_real_source_is_not_a_use_of_the_bare_one() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .to_path_buf();
        let plan = root.join("savants-cli/src/commands/plan.rs");
        let body = std::fs::read_to_string(&plan)
            .unwrap_or_else(|e| panic!("located {}: {e}", plan.display()));

        // Establish the fixture before asserting on it (rule 2).
        assert!(
            body.contains("PlanRouterPaths"),
            "plan.rs must still contain the prefixed identifier for this test              to mean anything; if it was renamed, repoint this test at the new              substring-neighbour case rather than deleting it"
        );
        assert!(
            !McpServer::body_mentions_symbol(&body, "routerpaths"),
            "plan.rs has PlanRouterPaths and no bare RouterPaths, so the whole              file must not register as a use of it"
        );
    }

    /// File-by-file agreement with `grep -rlw` across the whole crate. A
    /// boundary rule that is right on crafted strings and wrong on real code
    /// is worth nothing.
    #[test]
    fn the_matcher_agrees_with_grep_file_by_file_across_the_crate() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .to_path_buf();

        let run = |args: &[&str]| -> Vec<String> {
            let out = std::process::Command::new("grep")
                .args(args)
                .current_dir(&root)
                .output()
                .expect("grep ran");
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|s| s.to_string())
                .collect()
        };

        let truth: std::collections::HashSet<String> = run(&[
            "-rlw", "RouterPaths", "savants-cli/src", "--include=*.rs",
        ])
        .into_iter()
        .collect();
        assert!(
            !truth.is_empty(),
            "grep found no whole-token RouterPaths at all -- the fixture this              test rests on is gone; fix the test rather than letting it pass              vacuously"
        );

        let mut disagreements = Vec::new();
        for rel in run(&["-rl", "RouterPaths", "savants-cli/src", "--include=*.rs"]) {
            let body = std::fs::read_to_string(root.join(&rel))
                .unwrap_or_else(|e| panic!("located {rel}: {e}"));
            let matcher = McpServer::body_mentions_symbol(&body, "routerpaths");
            let grep = truth.contains(&rel);
            if matcher != grep {
                disagreements.push(format!("{rel}: matcher={matcher} grep={grep}"));
            }
        }
        assert!(
            disagreements.is_empty(),
            "matcher and grep -rlw must agree file by file: {disagreements:?}"
        );
    }

    /// Entities with empty bodies (330 of them in the real index) must not
    /// register as references.
    #[test]
    fn an_empty_body_is_not_a_reference() {
        assert!(!McpServer::body_mentions_symbol("", "routerpaths"));
    }
}

#[cfg(test)]
mod local_index_staleness_behaviour {
    use super::*;

    /// Rule 4: measure the production path, not a reimplementation — but
    /// NOT by depending on the age of whatever index happens to be on this
    /// machine.
    ///
    /// My first version asserted the real `savants.json` was stale. It
    /// passed, then failed the moment I ran `savants up` — the test was
    /// measuring my machine's state, not the function's behaviour. A test
    /// that flips when you fix the data it observes is testing the wrong
    /// thing. This version writes an index it controls and asserts on both
    /// arms.
    #[test]
    fn a_stale_index_produces_a_note_and_a_missing_one_does_not() {
        let dir = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".savants/code-index");
        std::fs::create_dir_all(&dir).expect("created the code-index dir");

        // A repo with no index at all must produce no note — "no index"
        // already errors loudly in load_parse_index, and a staleness banner
        // on top would be noise.
        let absent = McpServer::local_index_staleness_note("no-such-repo-xyz-abc");
        assert!(
            absent.is_empty(),
            "a missing index needs no staleness note, got: {absent}"
        );

        // An index with no recorded sha: drift is UNMEASURABLE, so the note
        // must say so rather than fall through to silence (rule 1).
        let repo = "savants-staleness-selftest";
        let path = dir.join(format!("{repo}.json"));
        std::fs::write(&path, br#"{"repo":"x","files":[],"entities":[],"call_sites":[]}"#)
            .expect("wrote the test index");

        // Backdate it two days so the age arm is reached deterministically.
        // `touch -d` rather than a new crate dependency for one test.
        let backdated = std::process::Command::new("touch")
            .args(["-d", "2 days ago"])
            .arg(&path)
            .status()
            .map(|st| st.success())
            .unwrap_or(false);

        let note = McpServer::local_index_staleness_note(repo);
        let _ = std::fs::remove_file(&path);

        if !backdated {
            // Not a silent skip: say plainly that the age arm could not be
            // set up, having already asserted the absent case above.
            eprintln!("note: could not backdate {}, age arm not exercised", path.display());
            return;
        }
        assert!(
            !note.is_empty(),
            "a two-day-old index with no recorded sha must produce a note; \
             silence is what made 'no callers' read as 'safe to move'"
        );
        assert!(
            note.contains("run `savants up`"),
            "the note must name the fix, not just the problem: {note}"
        );
        assert!(
            note.contains("could not be measured"),
            "with no recorded sha the note must say drift was unmeasurable, \
             not imply it measured zero: {note}"
        );
    }
}
