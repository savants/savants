//! Cloud proxy MCP server: forwards all tool calls to api.savants.cloud
//! instead of querying a local FalkorDB instance.
//!
//! When SAVANTS_CLOUD_URL is set, `savants serve` uses this instead of
//! the local McpServer. The developer doesn't need FalkorDB installed.

use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

// ===========================================================================
// Graceful cloud-error classification (ENGINEERING-STANDARDS.md §8 / #60)
// ===========================================================================
//
// Every call site that talks to api.savants.cloud with the durable key
// (`cloud_get`/`cloud_post`, used by `tools/list`, `tools/call`, and the
// index-check inside `tools/call`) must turn a 401/invalid-credential into
// the SAME actionable "re-authenticate" message instead of a bare error that
// dead-ends the calling agent's task. Before this, `tools/call` already
// handled its own 401 case inline in two places but `tools/list` did not --
// a 401 while just listing tools surfaced as a raw "Cloud error: HTTP 401
// ..." with no recovery guidance, exactly the banned "detect-and-die" shape.
// Centralizing the classification here is what makes all call sites
// consistent and individually testable without a network call.

/// What a cloud API error (as returned by `cloud_get`/`cloud_post`, which
/// encode the HTTP status into the error string) means for the calling flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudCallOutcome {
    /// Credential rejected (401/403) -- durable key expired/revoked/invalid.
    NeedsReauth,
    /// Free-tier quota exhausted (402).
    PaymentRequired,
    /// Anything else -- pass the raw message through.
    Other(String),
}

pub const REAUTH_MESSAGE: &str =
    "Savants cloud session expired.\n\nRun `savants connect cloud` in a terminal to re-authenticate, then retry this call.";
pub const PAYMENT_MESSAGE: &str =
    "Free tier limit reached (10 calls/month).\n\nUpgrade to pay-as-you-go: https://savants.cloud/billing\nOr run: savants usage";

/// Classify a `cloud_get`/`cloud_post` error string. These functions encode
/// the HTTP status into the message (e.g. `"HTTP 401 from ...: ..."`), so
/// substring matching on the status code / reason phrase is the check --
/// mirrors the pattern the original inline `tools/call` match arms used.
pub fn classify_cloud_error(e: &str) -> CloudCallOutcome {
    if e.contains("402") || e.contains("Payment") {
        CloudCallOutcome::PaymentRequired
    } else if e.contains("401") || e.contains("Unauthorized") {
        CloudCallOutcome::NeedsReauth
    } else {
        CloudCallOutcome::Other(e.to_string())
    }
}

impl CloudCallOutcome {
    /// The user-facing message for this outcome -- always actionable, never
    /// a bare passthrough for the two auth/billing cases.
    pub fn user_message(&self) -> String {
        match self {
            CloudCallOutcome::NeedsReauth => REAUTH_MESSAGE.to_string(),
            CloudCallOutcome::PaymentRequired => PAYMENT_MESSAGE.to_string(),
            CloudCallOutcome::Other(msg) => format!("Cloud error: {}", msg),
        }
    }
}

/// Build the `tools/call` result content for a cloud error -- a tool-result
/// shaped JSON value (`content` + `isError: true`) that the MCP client
/// renders as the tool's output, so the recovery instructions actually reach
/// the agent/user driving the call instead of only a JSON-RPC protocol error
/// the client might not surface as readably.
pub fn graceful_tool_error(e: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": classify_cloud_error(e).user_message()}],
        "isError": true
    })
}

// ===========================================================================
// Cloud graph freshness (ENGINEERING-STANDARDS.md TDD / task #62)
// ===========================================================================
//
// A "not found" from the cloud graph is only trustworthy if the caller can
// tell "confirmed absent on a fresh graph" apart from "the index is stale".
// `graph_freshness` (a cloud-side D1-backed tool, workers/api) answers that,
// but it needs the caller's *local* repo HEAD SHA to compare against the
// SHA the cloud last indexed -- the cloud worker has no way to reach the
// developer's on-disk git repo itself. `augment_freshness_input` is the
// local-side half: before a `graph_freshness` tools/call reaches the cloud,
// fill in `current_sha` from `git rev-parse HEAD` in the repo the MCP
// client is running against, unless the caller already supplied one
// explicitly (never override an explicit value).

/// Current HEAD SHA of the git repo at `repo_path`, or `None` if `repo_path`
/// isn't inside a git repo (or `git` isn't on PATH, or any other failure --
/// all treated the same: "couldn't determine it locally").
pub fn git_head_sha(repo_path: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_path)
        .output()
        .ok()?;
    if output.status.success() {
        let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if sha.is_empty() { None } else { Some(sha) }
    } else {
        None
    }
}

/// If `tool_name` is `graph_freshness` and its `input` doesn't already carry
/// `current_sha`, fill it in from `head_sha` (the caller resolves this via
/// `git_head_sha` -- kept as a plain `Option<&str>` parameter here, not a
/// git call, so this decision logic is unit-testable without a real repo).
/// No-op for any other tool, and never overwrites an explicit `current_sha`
/// the caller already set.
pub fn augment_freshness_input(tool_name: &str, input: &mut Value, head_sha: Option<&str>) {
    if tool_name != "graph_freshness" {
        return;
    }
    if input.get("current_sha").and_then(|v| v.as_str()).is_some() {
        return;
    }
    if let Some(sha) = head_sha {
        if let Some(obj) = input.as_object_mut() {
            obj.insert("current_sha".to_string(), json!(sha));
        }
    }
}

/// Outcome of `parse_and_upload_repo_to_cloud` -- summary counts for logging,
/// not used for correctness (correctness lives server-side once uploaded).
pub struct CloudUploadStats {
    pub files: usize,
    pub entities: usize,
    pub batches: usize,
}

/// Parse `repo_path` and upload it to the cloud graph via
/// `/api/v1/projects` (ensure-exists) + batched `/api/v1/graph/parse-result`
/// calls -- the same path `auto_index_and_retry` uses for a repo's
/// first-ever cloud index. Extracted as a free function (task #62) so the
/// daemon's push-triggered reindex (`cloud_freshness::HttpCloudReindexer`)
/// reuses this exact upload path instead of a second, divergent one.
///
/// When `sha` is `Some`, it's attached to ONLY the final batch's
/// `parse-result` payload -- the server (workers/api `graph.ts`) stamps
/// `indexed_sha`/`indexed_at` on the project when a batch carries `sha`.
/// Attaching it to the last batch (not every batch, not the first) means a
/// partial upload that fails partway through never gets marked fresh: the
/// stamp only lands once every batch has actually succeeded.
pub fn parse_and_upload_repo_to_cloud(
    cloud_url: &str,
    api_key: &str,
    repo_path: &str,
    repo_name: &str,
    sha: Option<&str>,
) -> Result<CloudUploadStats, String> {
    let mut parser = crate::code_parser::CodeParser::new(repo_name);
    let result = parser.parse_repo(repo_path);

    if result.entities.is_empty() {
        return Err(format!("no code entities found under {}", repo_path));
    }

    // Ensure the cloud project exists (idempotent -- parse-result itself
    // resolves by slug/name and 404s if truly missing).
    let project_body = json!({ "name": repo_name, "slug": repo_name });
    let _ = cloud_post_at(cloud_url, api_key, "/api/v1/projects", &project_body);

    // Batch by file, same shape/limits as the original inline version in
    // `auto_index_and_retry`: D1 falls back from a scoped per-file delete
    // to a full-project wipe once a batch touches >90 files, which would
    // erase rows earlier batches in this same upload already inserted.
    const MAX_FILES_PER_BATCH: usize = 85;
    const MAX_ENTITIES_PER_BATCH: usize = 1500;

    let mut file_order: Vec<&str> = vec![];
    let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, e) in result.entities.iter().enumerate() {
        by_file.entry(e.file.as_str())
            .or_insert_with(|| { file_order.push(e.file.as_str()); vec![] })
            .push(idx);
    }

    let mut batches: Vec<Vec<usize>> = vec![];
    let mut current: Vec<usize> = vec![];
    let mut current_files = 0usize;
    for file in &file_order {
        let idxs = &by_file[file];
        if current_files > 0
            && (current_files + 1 > MAX_FILES_PER_BATCH || current.len() + idxs.len() > MAX_ENTITIES_PER_BATCH)
        {
            batches.push(std::mem::take(&mut current));
            current_files = 0;
        }
        current.extend_from_slice(idxs);
        current_files += 1;
    }
    if !current.is_empty() {
        batches.push(current);
    }

    let total_batches = batches.len();
    let mut total_entities = 0usize;
    let mut total_files: HashSet<&str> = HashSet::new();

    for (i, idxs) in batches.iter().enumerate() {
        let chunk_files: HashSet<&str> = idxs.iter().map(|&idx| result.entities[idx].file.as_str()).collect();
        let chunk_call_sites: Vec<_> = result.call_sites.iter()
            .filter(|cs| chunk_files.contains(cs.caller_file.as_str()))
            .collect();

        let mut parse_result_body = json!({
            "repo": repo_name,
            "files": chunk_files.len(),
            "full_reindex": i == 0,
            "entities": idxs.iter().map(|&idx| {
                let e = &result.entities[idx];
                json!({
                    "kind": e.kind,
                    "name": e.name,
                    "file": e.file,
                    "line": e.line,
                    "end_line": e.end_line,
                    "body": e.body,
                    "params": e.params,
                    "import_source": e.import_source,
                    "import_names": e.import_names,
                })
            }).collect::<Vec<_>>(),
            "call_sites": chunk_call_sites.iter().map(|cs| json!({
                "caller_file": cs.caller_file,
                "caller_name": cs.caller_name,
                "callee_name": cs.callee_name,
            })).collect::<Vec<_>>(),
        });

        // Only the LAST batch carries `sha` -- see doc-comment above for why.
        if i == total_batches - 1 {
            if let Some(s) = sha {
                parse_result_body["sha"] = json!(s);
            }
        }

        match cloud_post_at(cloud_url, api_key, "/api/v1/graph/parse-result", &parse_result_body) {
            Ok(_) => {
                total_entities += idxs.len();
                total_files.extend(chunk_files.iter().copied());
            }
            Err(e) => return Err(format!("upload batch {}/{} failed: {}", i + 1, total_batches, e)),
        }
    }

    Ok(CloudUploadStats {
        files: total_files.len(),
        entities: total_entities,
        batches: total_batches,
    })
}

/// Free-function form of the cloud GET, so callers outside `CloudProxyServer`
/// (e.g. `parse_and_upload_repo_to_cloud`, the daemon's push-triggered
/// reindex) can talk to the cloud without needing a `CloudProxyServer`
/// instance. `CloudProxyServer::cloud_get` delegates to this.
fn cloud_get_at(cloud_url: &str, api_key: &str, path: &str) -> Result<Value, String> {
    let url = format!("{}{}", cloud_url.trim_end_matches('/'), path);
    let output = std::process::Command::new("curl")
        .args(["-s", "--max-time", "60", "-w", "\n%{http_code}", "-H", &format!("Authorization: Bearer {}", api_key), &url])
        .output()
        .map_err(|e| format!("curl failed: {}", e))?;
    let raw = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<&str> = raw.rsplitn(2, '\n').collect();
    let status_code = parts.first().unwrap_or(&"0").trim();
    let body_text = if parts.len() > 1 { parts[1] } else { &raw };
    if !output.status.success() || status_code.starts_with('4') || status_code.starts_with('5') {
        let preview = if body_text.len() > 200 { &body_text[..200] } else { body_text };
        return Err(format!("HTTP {} from {}: {}", status_code, url, preview));
    }
    serde_json::from_str(body_text)
        .map_err(|e| format!("parse failed: {}", e))
}

/// Free-function form of the cloud POST -- see `cloud_get_at`.
fn cloud_post_at(cloud_url: &str, api_key: &str, path: &str, body: &Value) -> Result<Value, String> {
    let url = format!("{}{}", cloud_url.trim_end_matches('/'), path);
    let body_str = serde_json::to_string(body).unwrap();

    let mut child = std::process::Command::new("curl")
        .args([
            "-s", "--max-time", "60",
            "-w", "\n%{http_code}",
            "-X", "POST",
            "-H", &format!("Authorization: Bearer {}", api_key),
            "-H", "Content-Type: application/json",
            "--data-binary", "@-",
            &url,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("curl spawn failed: {}", e))?;

    child.stdin.take()
        .ok_or_else(|| "curl stdin unavailable".to_string())?
        .write_all(body_str.as_bytes())
        .map_err(|e| format!("curl stdin write failed: {}", e))?;

    let output = child.wait_with_output().map_err(|e| format!("curl failed: {}", e))?;
    let raw = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<&str> = raw.rsplitn(2, '\n').collect();
    let status_code = parts.first().unwrap_or(&"0").trim();
    let body_text = if parts.len() > 1 { parts[1] } else { &raw };
    if !output.status.success() || status_code.starts_with('4') || status_code.starts_with('5') {
        let preview = if body_text.len() > 200 { &body_text[..200] } else { body_text };
        return Err(format!("HTTP {} from {}: {}", status_code, url, preview));
    }
    serde_json::from_str(body_text)
        .map_err(|e| format!("parse failed: {}", e))
}

pub struct CloudProxyServer {
    cloud_url: String,
    api_key: RefCell<String>,
    /// Repos we've confirmed are indexed (avoids re-checking every call)
    indexed_repos: RefCell<HashSet<String>>,
    /// repo_name -> cloud project UUID. Queries and ingest must agree on
    /// this id: rows are stored under the project's real UUID (resolved
    /// server-side by slug), but a query tool call is only auto-resolved
    /// from slug to UUID when its project_id is absent -- and this proxy
    /// always fills project_id in before that fallback runs. Sending the
    /// raw repo name through unresolved means every query silently misses
    /// every row that was ever ingested.
    project_ids: RefCell<HashMap<String, String>>,
}

impl CloudProxyServer {
    pub fn new(cloud_url: &str, api_key: &str) -> Self {
        Self {
            cloud_url: cloud_url.trim_end_matches('/').to_string(),
            api_key: RefCell::new(api_key.to_string()),
            indexed_repos: RefCell::new(HashSet::new()),
            project_ids: RefCell::new(HashMap::new()),
        }
    }

    /// Resolve a repo name to its cloud project UUID, so query tool calls
    /// hit the same project_id that ingest actually stored rows under.
    /// Falls back to the raw repo_name (best-effort) if no matching cloud
    /// project exists yet -- that's expected on a repo's very first call,
    /// before auto_index_and_retry has created the project.
    fn resolve_project_id(&self, repo_name: &str) -> String {
        if let Some(id) = self.project_ids.borrow().get(repo_name) {
            return id.clone();
        }
        let resolved = self.cloud_get("/api/v1/projects")
            .ok()
            .and_then(|resp| {
                resp.get("projects")
                    .and_then(|p| p.as_array())
                    .and_then(|arr| arr.iter().find(|p|
                        p.get("slug").and_then(|s| s.as_str()) == Some(repo_name) ||
                        p.get("name").and_then(|s| s.as_str()) == Some(repo_name)
                    ))
                    .and_then(|p| p.get("id"))
                    .and_then(|id| id.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| repo_name.to_string());
        self.project_ids.borrow_mut().insert(repo_name.to_string(), resolved.clone());
        resolved
    }

    /// Re-read the API key from state.json if it has changed.
    /// This ensures token refreshes are picked up without restarting.
    fn current_api_key(&self) -> String {
        let state = crate::config::State::load();
        if let Some(fresh_token) = state.cloud_token() {
            let current = self.api_key.borrow().clone();
            if fresh_token != current {
                eprintln!("[savants] Token refreshed from state.json");
                *self.api_key.borrow_mut() = fresh_token.clone();
            }
            fresh_token
        } else {
            self.api_key.borrow().clone()
        }
    }

    pub fn run(&self) {
        eprintln!("Savants MCP server started (cloud proxy -> {})", self.cloud_url);
        let stdin = io::stdin();
        let stdout = io::stdout();
        let reader = stdin.lock();
        let mut writer = stdout.lock();

        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() { continue; }

            let message: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(_) => continue,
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

        if req_id.is_none() || req_id == Some(&Value::Null) {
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
                "serverInfo": {"name": "savants", "version": "0.1.0-cloud"}
            }))),

            "ping" => Some(self.response(&req_id, json!({}))),

            "tools/list" => {
                // Fetch tool list from cloud API
                match self.cloud_get("/api/v1/tools") {
                    Ok(tools_response) => {
                        let tools = tools_response.get("tools").cloned().unwrap_or(json!([]));
                        // Convert cloud format to MCP format
                        let mcp_tools: Vec<Value> = tools.as_array()
                            .unwrap_or(&vec![])
                            .iter()
                            .map(|t| {
                                let schema = t.get("input_schema")
                                    .or_else(|| t.get("inputSchema"))
                                    .cloned()
                                    .unwrap_or(json!({"type": "object", "properties": {}}));
                                json!({
                                    "name": t.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                                    "description": t.get("description").and_then(|v| v.as_str()).unwrap_or(""),
                                    "inputSchema": schema
                                })
                            })
                            .collect();
                        Some(self.response(&req_id, json!({"tools": mcp_tools})))
                    }
                    // Was `format!("Cloud error: {}", e)` unconditionally -- a 401 here
                    // used to surface as a bare, non-actionable protocol error with no
                    // recovery guidance (the gap this task closes; `tools/call` below
                    // already had its own inline 401 handling).
                    Err(e) => Some(self.error(&req_id, -32000, &classify_cloud_error(&e).user_message())),
                }
            }

            "tools/call" => {
                let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let arguments = params.get("arguments").cloned().unwrap_or(json!({}));

                // Enforce guard rules (works with any MCP client)
                if let Some(action) = super::guard::check_guard_rules(tool_name, &arguments) {
                    let msg = super::guard::guard_error_message(&action);
                    return Some(self.response(&req_id, json!({
                        "content": [{"type": "text", "text": msg}],
                        "isError": true
                    })));
                }

                // Only git tools run locally (they need the actual repo on disk)
                let local_only_tools = ["git_blame", "git_log"];
                if local_only_tools.contains(&tool_name) {
                    let result = self.run_local_tool(tool_name, &arguments);
                    return Some(self.response(&req_id, json!({
                        "content": [{"type": "text", "text": result}]
                    })));
                }

                // Everything else goes through the cloud (D1 + Vectorize)
                // MCP uses hyphens (pr-risk), cloud API uses underscores (pr_risk)
                let cloud_tool_name = tool_name.replace('-', "_");

                // Auto-detect project from current working directory. Resolve to the
                // cloud project's real UUID (not the raw repo name) -- rows are stored
                // under that UUID, and the query dispatcher only does its own slug
                // lookup when project_id is absent from the request.
                let mut input = arguments.clone();
                if input.get("project_id").is_none() && input.get("repo").is_none() {
                    let repo_name = Self::detect_repo_name();
                    if !repo_name.is_empty() {
                        let resolved_id = self.resolve_project_id(&repo_name);
                        input.as_object_mut().map(|m| m.insert("project_id".to_string(), json!(resolved_id)));
                    }
                }

                // Task #62: `graph_freshness` needs the LOCAL repo's current
                // HEAD SHA to compare against what the cloud last indexed --
                // the cloud worker has no way to reach the developer's
                // on-disk git repo, so this proxy fills it in (unless the
                // caller already supplied one explicitly).
                let cwd = std::env::current_dir().unwrap_or_default();
                let head_sha = git_head_sha(&cwd.to_string_lossy());
                augment_freshness_input(tool_name, &mut input, head_sha.as_deref());

                let body = json!({
                    "tool": cloud_tool_name,
                    "input": input,
                });

                // Check if this project has been indexed (cache per session)
                let repo_name = Self::detect_repo_name();
                if !repo_name.is_empty() {
                    match self.is_indexed(&repo_name) {
                        Ok(false) => {
                            eprintln!("[savants] Repo '{}' not indexed. Auto-indexing...", repo_name);
                            if let Some(result) = self.auto_index_and_retry(&repo_name, &body) {
                                return Some(self.response(&req_id, json!({
                                    "content": [{"type": "text", "text": result}]
                                })));
                            }
                        }
                        Ok(true) => {}
                        Err(e) if e.contains("401") || e.contains("Unauthorized") => {
                            // Fail fast on an expired/invalid token instead of masking
                            // it as "not indexed" and burning minutes on a full reindex
                            // attempt that will also fail auth.
                            return Some(self.response(&req_id, graceful_tool_error(&e)));
                        }
                        Err(_) => {
                            // Some other network/server hiccup while checking index
                            // status — fall through and let the real tool call (and
                            // its own error handling below) surface the actual problem.
                        }
                    }
                }

                let call_start = std::time::Instant::now();
                match self.cloud_post("/api/v1/tools/call", &body) {
                    Ok(cloud_response) => {
                        // Check if the cloud returned an indexing-related error in the response body
                        let is_index_error = cloud_response.get("error")
                            .and_then(|e| e.as_str())
                            .map(|e| e == "not_available" || e == "no_project" || e == "needs_graph")
                            .unwrap_or(false);

                        if is_index_error {
                            eprintln!("[savants] Cloud reports repo not indexed. Auto-indexing '{}'...", repo_name);
                            if let Some(result) = self.auto_index_and_retry(&repo_name, &body) {
                                return Some(self.response(&req_id, json!({
                                    "content": [{"type": "text", "text": format!(
                                        "[savants] Auto-indexed '{}' before running {}.\n\n{}",
                                        repo_name, tool_name, result
                                    )}]
                                })));
                            }
                            return Some(self.response(&req_id, json!({
                                "content": [{"type": "text", "text": format!(
                                    "[savants] Could not auto-index '{}'. Please run `savants reindex` in your repo, then retry.",
                                    repo_name
                                )}],
                                "isError": true
                            })));
                        }

                        let result_text = cloud_response.get("result")
                            .and_then(|v| v.as_str())
                            .unwrap_or_else(|| {
                                cloud_response.get("result")
                                    .map(|v| v.to_string())
                                    .unwrap_or_default()
                                    .leak()
                            });

                        let elapsed_ms = call_start.elapsed().as_millis() as u64;
                        let tokens_approx = result_text.len() / 4;
                        Self::log_tool_call(tool_name, elapsed_ms, tokens_approx, true);

                        // The savings banner, same convention as the local MCP
                        // server (`mcp/server.rs`): a one-line footer on every
                        // successful tool response, disabled with SAVANTS_QUIET=1.
                        // It went missing when `serve` defaulted to cloud mode --
                        // only the local server had it.
                        let show_banner = super::banner_enabled();
                        let display_text = if show_banner && tool_name != "reindex" {
                            format!("{}{}", result_text, super::tool_banner(tool_name, elapsed_ms, result_text))
                        } else {
                            result_text.to_string()
                        };

                        Some(self.response(&req_id, json!({
                            "content": [{
                                "type": "text",
                                "text": display_text
                            }]
                        })))
                    }
                    Err(e) if e.contains("402") || e.contains("Payment") => {
                        Some(self.response(&req_id, graceful_tool_error(&e)))
                    }
                    Err(e) if e.contains("401") || e.contains("Unauthorized") => {
                        Some(self.response(&req_id, graceful_tool_error(&e)))
                    }
                    // Catch indexing-related HTTP errors (503 not_available, 404 no_project)
                    Err(e) if e.contains("not_available") || e.contains("not available") ||
                             e.contains("no_project") || e.contains("reindex") => {
                        eprintln!("[savants] Cloud returned indexing error. Auto-indexing '{}'...", repo_name);
                        if let Some(result) = self.auto_index_and_retry(&repo_name, &body) {
                            Some(self.response(&req_id, json!({
                                "content": [{"type": "text", "text": format!(
                                    "[savants] Auto-indexed '{}' before running {}.\n\n{}",
                                    repo_name, tool_name, result
                                )}]
                            })))
                        } else {
                            Some(self.response(&req_id, json!({
                                "content": [{"type": "text", "text": format!(
                                    "[savants] Could not auto-index '{}'. Please run `savants reindex` in your repo, then retry.",
                                    repo_name
                                )}],
                                "isError": true
                            })))
                        }
                    }
                    Err(e) => Some(self.response(&req_id, graceful_tool_error(&e))),
                }
            }

            "resources/list" => Some(self.response(&req_id, json!({"resources": []}))),
            "prompts/list" => Some(self.response(&req_id, json!({"prompts": []}))),
            _ => Some(self.error(&req_id, -32601, &format!("Unknown method: {}", method))),
        }
    }

    // Delegate to the free-function forms (task #62 extraction) so
    // `parse_and_upload_repo_to_cloud` and the daemon's push-triggered
    // reindex can share the exact same HTTP plumbing without needing a
    // `CloudProxyServer` instance. Behavior is unchanged -- same curl args,
    // same status/body parsing -- just relocated so it's callable from
    // outside this struct.
    fn cloud_get(&self, path: &str) -> Result<Value, String> {
        cloud_get_at(&self.cloud_url, &self.current_api_key(), path)
    }

    fn cloud_post(&self, path: &str, body: &Value) -> Result<Value, String> {
        cloud_post_at(&self.cloud_url, &self.current_api_key(), path, body)
    }

    /// Check if a repo has been indexed (has nodes in the cloud graph).
    /// Caches result per session so we only check once per repo.
    /// Returns Err for request failures (auth, network, 5xx) so callers can
    /// tell "confirmed empty index" apart from "couldn't even ask" — treating
    /// an expired token as "not indexed" sends every call down the expensive
    /// auto-index path instead of failing fast.
    fn is_indexed(&self, repo_name: &str) -> Result<bool, String> {
        // Check session cache first
        if self.indexed_repos.borrow().contains(repo_name) {
            return Ok(true);
        }

        // Check cloud for existing nodes, keyed by the resolved project UUID
        // (same id ingest writes under) rather than the raw repo name.
        let body = json!({
            "tool": "graph_stats",
            "input": {"project_id": self.resolve_project_id(repo_name)},
        });
        match self.cloud_post("/api/v1/tools/call", &body) {
            Ok(resp) => {
                let total = resp.get("result")
                    .and_then(|r| r.get("total_nodes"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0);
                if total > 0 {
                    eprintln!("[savants] '{}' has {} nodes in cloud graph", repo_name, total);
                    self.indexed_repos.borrow_mut().insert(repo_name.to_string());
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Auto-index the current repo and retry the tool call.
    fn auto_index_and_retry(&self, repo_name: &str, original_body: &Value) -> Option<String> {
        let repo_path = std::env::current_dir().ok()?;
        let repo_path_str = repo_path.to_str()?;

        // Task #62: stamp the freshness the cloud graph is being uploaded
        // at, so `graph_freshness` has a real `indexed_sha` from the very
        // first index, not just from later daemon-triggered reindexes.
        let sha = git_head_sha(repo_path_str);

        eprintln!("[savants] Parsing {}...", repo_path.display());
        match parse_and_upload_repo_to_cloud(&self.cloud_url, &self.current_api_key(), repo_path_str, repo_name, sha.as_deref()) {
            Ok(stats) => {
                eprintln!("[savants] Uploaded {} files, {} entities across {} batch(es)",
                    stats.files, stats.entities, stats.batches);
            }
            Err(e) => {
                eprintln!("[savants] Upload failed: {}", e);
                return None;
            }
        }

        // The project may not have existed yet the first time this call's
        // project_id got resolved (cached as a not-found fallback to the raw
        // repo name) -- it's guaranteed to exist now, so force a fresh
        // resolve and patch the retry body before reusing it.
        self.project_ids.borrow_mut().remove(repo_name);
        let resolved_id = self.resolve_project_id(repo_name);
        let mut retry_body = original_body.clone();
        if let Some(input) = retry_body.get_mut("input").and_then(|v| v.as_object_mut()) {
            input.insert("project_id".to_string(), json!(resolved_id));
        }

        eprintln!("[savants] Index complete. Retrying tool call...");
        self.indexed_repos.borrow_mut().insert(repo_name.to_string());

        // Retry the original tool call
        match self.cloud_post("/api/v1/tools/call", &retry_body) {
            Ok(retry_response) => {
                let text = retry_response.get("result")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| {
                        retry_response.get("result")
                            .map(|v| v.to_string())
                            .unwrap_or_default()
                            .leak()
                    });
                Some(text.to_string())
            }
            Err(e) => {
                eprintln!("[savants] Retry failed: {}", e);
                None
            }
        }
    }

    /// Detect the repo/project name from the current working directory.
    fn detect_repo_name() -> String {
        let repo_path = std::env::current_dir().unwrap_or_default();
        // Try git remote first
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
        // Fall back to directory name
        repo_path.file_name().unwrap_or_default().to_string_lossy().to_string()
    }

    /// Run a code tool locally using the cached index.
    fn run_local_tool(&self, tool_name: &str, args: &Value) -> String {
        let repo_path = std::env::current_dir().unwrap_or_default().to_string_lossy().to_string();

        // Detect repo name from git remote or directory name
        let repo_name = args.get("repo")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                if let Ok(output) = std::process::Command::new("git")
                    .args(["remote", "get-url", "origin"])
                    .current_dir(&repo_path)
                    .output()
                {
                    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if let Some(name) = url.rsplit('/').next() {
                        return name.trim_end_matches(".git").to_string();
                    }
                }
                std::path::Path::new(&repo_path)
                    .file_name().unwrap_or_default()
                    .to_string_lossy().to_string()
            });

        match tool_name {
            "semantic_search" => {
                let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;

                if !crate::embedding_store::EmbeddingStore::exists(&repo_name) {
                    return format!("No index for '{}'. Run: savants up --repo .", repo_name);
                }

                let store = match crate::embedding_store::EmbeddingStore::load(&repo_name) {
                    Ok(s) => s,
                    Err(e) => return format!("Failed to load index: {}", e),
                };

                // Generate query embedding
                let query_emb = match crate::embeddings::EmbeddingEngine::new() {
                    Ok(mut engine) => match engine.embed(&[query.to_string()]) {
                        Ok(embs) if !embs.is_empty() => embs[0].clone(),
                        Ok(_) => return format!("Embedding returned empty for '{}'", query),
                        Err(e) => return format!("Embedding failed: {}", e),
                    },
                    Err(e) => return format!("Embedding engine failed: {}", e),
                };

                let results = store.search(&query_emb, limit);
                if results.is_empty() {
                    return format!("No results for '{}'", query);
                }
                let mut lines = vec![format!("=== Semantic search: '{}' ({} results) ===", query, results.len())];
                for (idx, score) in &results {
                    if let Some(entry) = store.entries.get(*idx) {
                        lines.push(format!("  {}:{} {}() [{:.3}]", entry.file, entry.line, entry.name, score));
                    }
                }
                lines.join("\n")
            }
            "git_blame" => {
                let file = args.get("file").and_then(|v| v.as_str()).unwrap_or("");
                let start = args.get("line_start").and_then(|v| v.as_u64()).unwrap_or(1);
                let end = args.get("line_end").and_then(|v| v.as_u64()).unwrap_or(start + 20);
                let output = std::process::Command::new("git")
                    .args(["blame", "-L", &format!("{},{}", start, end), "--porcelain", file])
                    .current_dir(&repo_path)
                    .output();
                match output {
                    Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
                    Err(e) => format!("git blame failed: {}", e),
                }
            }
            "git_log" => {
                let file = args.get("file").and_then(|v| v.as_str());
                let n = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10);
                let mut cmd_args = vec!["log", "--oneline", "-n"];
                let n_str = n.to_string();
                cmd_args.push(&n_str);
                if let Some(f) = file {
                    cmd_args.push("--");
                    cmd_args.push(f);
                }
                let output = std::process::Command::new("git")
                    .args(&cmd_args)
                    .current_dir(&repo_path)
                    .output();
                match output {
                    Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
                    Err(e) => format!("git log failed: {}", e),
                }
            }
            "session_stats" => {
                format!("Repo: {}\nPath: {}\nIndex: {}", repo_name, repo_path,
                    if crate::embedding_store::EmbeddingStore::exists(&repo_name) { "cached" } else { "not indexed" })
            }
            _ => format!("Tool '{}' not available locally", tool_name),
        }
    }

    /// Log tool call metrics to ~/.savants/tool-stats.jsonl
    fn log_tool_call(tool: &str, duration_ms: u64, tokens: usize, success: bool) {
        let _ = (|| -> Result<(), Box<dyn std::error::Error>> {
            let log_path = dirs::home_dir()
                .unwrap_or_default()
                .join(".savants")
                .join("tool-stats.jsonl");
            let entry = json!({
                "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "tool": tool,
                "duration_ms": duration_ms,
                "tokens": tokens,
                "ok": success,
            });
            let mut file = std::fs::OpenOptions::new()
                .create(true).append(true).open(&log_path)?;
            use std::io::Write;
            writeln!(file, "{}", serde_json::to_string(&entry)?)?;
            Ok(())
        })();
    }

    fn response(&self, id: &Value, result: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    }

    fn error(&self, id: &Value, code: i32, message: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
    }
}

#[cfg(test)]
mod graceful_error_tests {
    //! ENGINEERING-STANDARDS.md §8 / task #60 (session/auth resilience).
    //!
    //! Motivating incident (2026-09-05): a cloud call 401'd and the calling
    //! task hard-stalled with no recovery path other than a hand-run
    //! `savants connect cloud`. `tools/call` already special-cased 401
    //! inline in two places by the time this task started; `tools/list` did
    //! not -- a 401 while just listing tools fell through to a bare
    //! "Cloud error: HTTP 401 ..." with zero recovery guidance. These tests
    //! lock down a single classification + message-building path used by
    //! every call site, so a 401 anywhere always produces the SAME
    //! actionable "re-authenticate" text, and nothing regresses back to a
    //! bare error.
    use super::*;

    #[test]
    fn classifies_401_and_unauthorized_as_needs_reauth() {
        assert_eq!(
            classify_cloud_error("HTTP 401 from https://api.savants.cloud/api/v1/tools: {\"error\":\"invalid token\"}"),
            CloudCallOutcome::NeedsReauth
        );
        assert_eq!(classify_cloud_error("API error 401 Unauthorized"), CloudCallOutcome::NeedsReauth);
    }

    #[test]
    fn classifies_402_as_payment_required() {
        assert_eq!(
            classify_cloud_error("HTTP 402 from https://api.savants.cloud/api/v1/tools/call: Payment Required"),
            CloudCallOutcome::PaymentRequired
        );
    }

    #[test]
    fn classifies_other_errors_as_other_with_message_preserved() {
        let outcome = classify_cloud_error("curl failed: Could not resolve host");
        assert_eq!(outcome, CloudCallOutcome::Other("curl failed: Could not resolve host".to_string()));
    }

    #[test]
    fn needs_reauth_produces_the_actionable_reauth_message_not_a_bare_error() {
        // This is the RECOVERED-outcome assertion §8 requires: not just
        // "a 401 was detected" but that the resulting text is the specific,
        // actionable re-auth instruction -- never the raw upstream string.
        let outcome = classify_cloud_error("HTTP 401 from https://api.savants.cloud/api/v1/tools: unauthorized");
        let msg = outcome.user_message();
        assert!(msg.contains("savants connect cloud"), "message must tell the user how to recover: {msg}");
        assert!(!msg.contains("HTTP 401"), "must not leak the raw upstream error text: {msg}");
    }

    #[test]
    fn payment_required_message_points_to_billing_and_usage() {
        let msg = CloudCallOutcome::PaymentRequired.user_message();
        assert!(msg.contains("savants.cloud/billing"));
        assert!(msg.contains("savants usage"));
    }

    #[test]
    fn other_errors_pass_the_raw_message_through_with_a_cloud_error_prefix() {
        let msg = CloudCallOutcome::Other("curl failed: timeout".to_string()).user_message();
        assert_eq!(msg, "Cloud error: curl failed: timeout");
    }

    #[test]
    fn graceful_tool_error_is_a_recoverable_tool_result_not_a_bare_error() {
        // The banned shape is a 401 propagating as an unhandled/bare error
        // that stalls the calling task. Assert the tool-result JSON is
        // shaped so an MCP client renders it as actionable tool output
        // (content + isError), carrying the recovery instructions --
        // never an empty or missing message.
        let resp = graceful_tool_error("HTTP 401 from https://api.savants.cloud/api/v1/tools/call: unauthorized");
        assert_eq!(resp["isError"], true);
        let text = resp["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("savants connect cloud"));
    }

    #[test]
    fn graceful_tool_error_for_network_failure_still_returns_a_message_not_a_panic() {
        let resp = graceful_tool_error("curl failed: Connection refused");
        assert_eq!(resp["isError"], true);
        assert!(resp["content"][0]["text"].as_str().unwrap().contains("Connection refused"));
    }
}

#[cfg(test)]
mod freshness_tests {
    //! Task #62 (trustworthy cloud-graph freshness), P0-b's local half:
    //! before a `graph_freshness` call reaches the cloud, the caller's repo
    //! HEAD SHA must be attached so the cloud can compare it against
    //! `indexed_sha`. These tests were written and run RED against a
    //! no-op `augment_freshness_input` stub (returned `input` untouched for
    //! every tool, every time) before the real implementation above was
    //! written -- see the task's final report for the red-run transcript.
    use super::*;

    #[test]
    fn fills_current_sha_for_graph_freshness_when_absent() {
        let mut input = json!({"repo": "repo-a"});
        augment_freshness_input("graph_freshness", &mut input, Some("abc123"));
        assert_eq!(input["current_sha"], "abc123");
    }

    #[test]
    fn never_overrides_an_explicit_current_sha_the_caller_already_set() {
        let mut input = json!({"repo": "repo-a", "current_sha": "caller-supplied-sha"});
        augment_freshness_input("graph_freshness", &mut input, Some("abc123"));
        assert_eq!(input["current_sha"], "caller-supplied-sha");
    }

    #[test]
    fn is_a_noop_for_any_tool_other_than_graph_freshness() {
        let mut input = json!({"function_name": "foo"});
        augment_freshness_input("function_xray", &mut input, Some("abc123"));
        assert!(input.get("current_sha").is_none());
    }

    #[test]
    fn leaves_current_sha_absent_when_local_head_sha_is_unavailable() {
        // e.g. the MCP client isn't running inside a git repo -- must not
        // insert a bogus/null current_sha, just leave it unset so the cloud
        // tool can report "unknown" honestly rather than a false "fresh".
        let mut input = json!({"repo": "repo-a"});
        augment_freshness_input("graph_freshness", &mut input, None);
        assert!(input.get("current_sha").is_none());
    }

    #[test]
    fn git_head_sha_returns_none_for_a_path_with_no_such_directory() {
        // Deterministic negative case that doesn't depend on the sandbox's
        // filesystem layout: a directory that cannot exist, so `git`'s
        // `current_dir` spawn itself fails.
        assert_eq!(git_head_sha("/nonexistent-path-for-savants-tests-xyz123"), None);
    }

    #[test]
    fn git_head_sha_returns_a_40_char_hex_sha_for_this_very_repo() {
        // savants-cli always runs inside a git checkout (this repo) during
        // `cargo test` -- a real, local, no-network check that the happy
        // path returns a well-formed SHA, not a smoke test against a repo
        // the CLI doesn't control.
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let sha = git_head_sha(manifest_dir).expect("this checkout must be inside a git repo");
        assert_eq!(sha.len(), 40, "expected a full 40-char SHA, got: {sha}");
        assert!(sha.chars().all(|c| c.is_ascii_hexdigit()), "not hex: {sha}");
    }
}
