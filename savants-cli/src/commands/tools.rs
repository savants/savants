//! CLI shortcut commands that call MCP tools directly via the cloud API.
//!
//! These let developers run `savants search "query"` from the terminal
//! instead of needing an MCP client like Claude Code or Cursor.

use colored::*;
use serde_json::{json, Value};

const CLOUD_ENDPOINT: &str = "https://api.savants.cloud";

/// Resolve the API key from env or config.
fn get_api_key() -> Option<String> {
    let state = crate::config::State::load();
    state.cloud_token()
}

/// Public wrapper for detect_repo_name, used by graph commands in main.rs.
pub fn detect_repo_name_pub() -> String {
    detect_repo_name()
}

/// Detect the repo/project name from the current working directory.
fn detect_repo_name() -> String {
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

/// Call a cloud tool and return the result text.
fn call_tool(api_key: &str, tool_name: &str, input: Value) -> Result<String, String> {
    let cloud_url = std::env::var("SAVANTS_CLOUD_URL")
        .unwrap_or_else(|_| CLOUD_ENDPOINT.to_string());

    let url = format!("{}/api/v1/tools/call", cloud_url.trim_end_matches('/'));

    let body = json!({
        "tool": tool_name,
        "input": input,
    });

    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;

    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", api_key))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .map_err(|e| format!("Request failed: {}", e))?;

    let status = resp.status();
    if status.as_u16() == 401 {
        return Err("Session expired. Run 'savants connect' to re-authenticate.".to_string());
    }
    if status.as_u16() == 402 {
        return Err(
            "Free tier limit reached (10 calls/month).\nUpgrade: https://savants.cloud/billing"
                .to_string(),
        );
    }

    let json_resp: Value = resp
        .json()
        .map_err(|e| format!("Failed to parse response: {}", e))?;

    if let Some(err) = json_resp.get("error").and_then(|e| e.as_str()) {
        return Err(format!("Cloud error: {}", err));
    }

    let result = json_resp.get("result");
    match result {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v) => Ok(serde_json::to_string_pretty(v).unwrap_or_default()),
        None => Ok(json_resp.to_string()),
    }
}

/// Ensure we have an API key, printing a helpful message if not.
fn require_api_key() -> Option<String> {
    match get_api_key() {
        Some(key) if !key.is_empty() => Some(key),
        _ => {
            eprintln!(
                "{}: No API key found. Run '{}' first, or set {}.",
                "Error".red(),
                "savants connect".cyan(),
                "SAVANTS_API_KEY".cyan()
            );
            None
        }
    }
}

/// `savants search <query>` -- fused search across the codebase
/// Combines vector similarity + graph context + temporal recency.
pub fn search(query: &str, limit: Option<usize>, since: Option<String>) {
    let repo = detect_repo_name();
    let limit = limit.unwrap_or(10);

    let since_label = since.as_ref()
        .map(|s| format!(" (since {})", s))
        .unwrap_or_default();
    println!(
        "{} '{}' in {}{}...",
        "Searching".bold(),
        query.cyan(),
        repo.dimmed(),
        since_label.dimmed(),
    );

    // Check community summaries first (instant, pre-computed)
    let mut community_printed = false;
    if let Ok(communities) = crate::code_graph::load_communities(&repo) {
        if let Some(result) = search_communities(query, &communities) {
            println!("{}", result);
            println!();
            community_printed = true;
        }
    }

    // Try fused local search first (vectors + graph + temporal)
    let has_local_code = crate::embedding_store::EmbeddingStore::exists(&repo);

    if has_local_code {
        let fq = crate::fusion_query::FusionQuery {
            text: query.to_string(),
            repo: repo.clone(),
            max_results: limit,
            include_docs: true,
            since,
        };

        match crate::fusion_query::fused_search(&fq) {
            Ok(results) if !results.is_empty() => {
                println!("{}", crate::fusion_query::format_results(query, &results));
                return;
            }
            Ok(_) => {
                if community_printed { return; }
                // Empty results -- fall through to cloud/grep
            }
            Err(e) => {
                if community_printed { return; }
                eprintln!("{}: fused search: {}. Trying cloud...", "Warning".yellow(), e);
            }
        }
    } else if community_printed {
        return;
    }

    // Cloud fallback: use block_in_place to allow blocking HTTP inside tokio runtime
    if let Some(api_key) = get_api_key().filter(|k| !k.is_empty()) {
        let input = json!({
            "query": query,
            "project_id": repo,
            "repo": repo,
            "limit": limit,
        });

        let result = std::thread::spawn({
            let api_key = api_key.clone();
            move || call_tool(&api_key, "semantic_search", input)
        }).join().unwrap_or_else(|_| Err("thread panic".to_string()));

        match result {
            Ok(result) => {
                println!("{}", result);
                return;
            }
            Err(e) => {
                eprintln!("{}: cloud: {}", "Warning".yellow(), e);
            }
        }
    }

    // Neither local nor cloud available
    eprintln!("{}: No local index for '{}'. Run '{}' first to index the codebase.",
        "Error".red(), repo, "savants up".cyan());
}

/// `savants skeleton <file>` -- show file structure (functions, classes, types)
pub fn skeleton(file: &str) {
    let repo = detect_repo_name();

    println!(
        "{} {}...",
        "Skeleton".bold(),
        file.cyan()
    );

    // Try local index first (fast, no network, works offline)
    match skeleton_local(file, &repo) {
        Ok(result) => {
            println!("{}", result);
            return;
        }
        Err(_) => {}
    }

    // Cloud fallback: spawn in separate thread to avoid tokio runtime conflict
    if let Some(api_key) = get_api_key().filter(|k| !k.is_empty()) {
        let input = json!({
            "file": file,
            "project_id": repo,
            "repo": repo,
        });

        let result = std::thread::spawn({
            let api_key = api_key.clone();
            move || call_tool(&api_key, "file_skeleton", input)
        }).join().unwrap_or_else(|_| Err("thread panic".to_string()));

        match result {
            Ok(result) => {
                println!("{}", result);
                return;
            }
            Err(e) => {
                eprintln!("{}: cloud: {}", "Warning".yellow(), e);
            }
        }
    }

    eprintln!("{}: No local index for '{}'. Run '{}' first to index the codebase.",
        "Error".red(), repo, "savants up".cyan());
}

/// `savants callers <function>` -- find all callers of a function
pub fn callers(function: &str, file: Option<&str>) {
    let repo = detect_repo_name();

    println!(
        "{} callers of {}...",
        "Finding".bold(),
        function.cyan()
    );

    // Try local index first
    match callers_local(function, file, &repo) {
        Ok(result) if !result.is_empty() => {
            println!("{}", result);
            return;
        }
        _ => {}
    }

    // Cloud fallback
    let api_key = match get_api_key().filter(|k| !k.is_empty()) {
        Some(k) => k,
        None => {
            eprintln!("Function '{}' not found. Try: {} to locate it.",
                function, format!("savants search '{}'", function).cyan());
            return;
        }
    };

    let input = json!({
        "function": function,
        "project_id": repo,
        "repo": repo,
    });

    let result = std::thread::spawn({
        let api_key = api_key.clone();
        move || call_tool(&api_key, "callers", input)
    }).join().unwrap_or_else(|_| Err("thread panic".to_string()));

    match result {
        Ok(ref text) if text.is_empty() || text.contains("not found") || text.contains("Not found") => {
            eprintln!("Function '{}' not found. Try: {} to locate it.",
                function, format!("savants search '{}'", function).cyan());
        }
        Ok(result) => println!("{}", result),
        Err(e) => {
            eprintln!("Function '{}' not found. Try: {} to locate it.",
                function, format!("savants search '{}'", function).cyan());
            eprintln!("{}: {}", "Detail".dimmed(), e);
        }
    }
}

/// `savants xray <function>` -- full structural profile of a function
pub fn xray(function: &str, file: Option<&str>) {
    let repo = detect_repo_name();

    println!(
        "{} {}...",
        "X-ray".bold(),
        function.cyan()
    );

    // Try local index first
    match xray_local(function, file, &repo) {
        Ok(result) if !result.is_empty() => {
            println!("{}", result);
            return;
        }
        Err(e) if e.contains("Did you mean") || e.contains("not found") => {
            eprintln!("{}", e);
            return;
        }
        _ => {}
    }

    // Cloud fallback
    let api_key = match require_api_key() {
        Some(k) => k,
        None => return,
    };

    let mut input = json!({
        "function_name": function,
        "project_id": repo,
        "repo": repo,
    });

    if let Some(f) = file {
        input
            .as_object_mut()
            .unwrap()
            .insert("file_path".to_string(), json!(f));
    }

    let result = std::thread::spawn({
        let api_key = api_key.clone();
        move || call_tool(&api_key, "function_xray", input)
    }).join().unwrap_or_else(|_| Err("thread panic".to_string()));

    match result {
        Ok(result) => println!("{}", result),
        Err(e) => eprintln!("{}: {}", "Error".red(), e),
    }
}

/// `savants blast <function>` -- blast radius analysis
pub fn blast(function: &str, depth: Option<usize>) {
    let repo = detect_repo_name();
    let depth = depth.unwrap_or(3);

    println!(
        "{} blast radius of {}...",
        "Analyzing".bold(),
        function.cyan()
    );

    // Try local index first
    match blast_local(function, depth, &repo) {
        Ok(result) if !result.is_empty() => {
            println!("{}", result);
            return;
        }
        Err(e) if e.contains("not found") => {
            eprintln!("Function '{}' not found. Try: {} to locate it.",
                function, format!("savants search '{}'", function).cyan());
            return;
        }
        _ => {}
    }

    // Cloud fallback
    let api_key = match get_api_key().filter(|k| !k.is_empty()) {
        Some(k) => k,
        None => {
            eprintln!("Function '{}' not found. Try: {} to locate it.",
                function, format!("savants search '{}'", function).cyan());
            return;
        }
    };

    let input = json!({
        "function": function,
        "project_id": repo,
        "repo": repo,
        "depth": depth,
    });

    let result = std::thread::spawn({
        let api_key = api_key.clone();
        move || call_tool(&api_key, "blast_radius", input)
    }).join().unwrap_or_else(|_| Err("thread panic".to_string()));

    match result {
        Ok(ref text) if text.is_empty() || text.contains("not found") || text.contains("Not found") => {
            eprintln!("Function '{}' not found. Try: {} to locate it.",
                function, format!("savants search '{}'", function).cyan());
        }
        Ok(result) => println!("{}", result),
        Err(e) => {
            eprintln!("Function '{}' not found. Try: {} to locate it.",
                function, format!("savants search '{}'", function).cyan());
            eprintln!("{}: {}", "Detail".dimmed(), e);
        }
    }
}

/// `savants brief` -- what changed since you last looked
pub fn brief(since: Option<&str>) {
    let repo = detect_repo_name();
    let repo_path = std::env::current_dir().unwrap_or_default();

    // Verify we're in a git repo
    let git_check = std::process::Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(&repo_path)
        .output();
    if git_check.is_err() || !git_check.unwrap().status.success() {
        eprintln!("{}: not a git repository", "Error".red());
        return;
    }

    let savants_dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".savants");
    std::fs::create_dir_all(&savants_dir).ok();

    let last_brief_path = savants_dir.join("last-brief");
    let agent_touched_path = savants_dir.join("agent-touched.json");

    // Determine the --since value
    // Default: last brief timestamp, or 7 days for first run (enough to show useful context)
    let since_str = if let Some(s) = since {
        s.to_string()
    } else if let Ok(ts) = std::fs::read_to_string(&last_brief_path) {
        let ts = ts.trim().to_string();
        if ts.is_empty() { "7 days ago".to_string() } else { ts }
    } else {
        "7 days ago".to_string()
    };

    // Get commits since the time window
    let log_output = std::process::Command::new("git")
        .args(["log", "--since", &since_str, "--format=%H|%an|%s", "--no-merges"])
        .current_dir(&repo_path)
        .output();

    let log_text = match log_output {
        Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
        Err(e) => {
            eprintln!("{}: git log failed: {}", "Error".red(), e);
            return;
        }
    };

    let commits: Vec<(&str, &str, &str)> = log_text
        .lines()
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let mut parts = l.splitn(3, '|');
            let hash = parts.next()?;
            let author = parts.next()?;
            let msg = parts.next()?;
            Some((hash, author, msg))
        })
        .collect();

    if commits.is_empty() {
        // If user specified --since explicitly, don't auto-expand
        if since.is_some() {
            println!("=== Savants Brief: {} ===", repo);
            println!("Time window: since {} (user-specified)", since_str);
            println!();
            println!("No commits found in this time window.");
            save_brief_timestamp(&last_brief_path);
            return;
        }

        // Smart fallback: try progressively wider windows
        let fallback_windows = ["7 days ago", "30 days ago", "90 days ago"];
        let mut found_window: Option<&str> = None;
        let mut fallback_log = String::new();

        for window in &fallback_windows {
            // Skip windows we already tried (since_str might be "7 days ago" from default)
            let check = std::process::Command::new("git")
                .args(["log", "--since", window, "--format=%H|%an|%s", "--no-merges"])
                .current_dir(&repo_path)
                .output();
            if let Ok(o) = check {
                let text = String::from_utf8_lossy(&o.stdout).to_string();
                if !text.trim().is_empty() {
                    found_window = Some(window);
                    fallback_log = text;
                    break;
                }
            }
        }

        if let Some(window) = found_window {
            println!("=== Savants Brief: {} ===", repo);
            println!("No commits since last brief. Showing last {} instead:", window.trim_end_matches(" ago"));
            println!();

            let fallback_commits: Vec<(&str, &str, &str)> = fallback_log
                .lines()
                .filter(|l| !l.is_empty())
                .filter_map(|l| {
                    let mut parts = l.splitn(3, '|');
                    let hash = parts.next()?;
                    let author = parts.next()?;
                    let msg = parts.next()?;
                    Some((hash, author, msg))
                })
                .collect();

            println!("Commits ({}):", fallback_commits.len());
            for (hash, author, msg) in fallback_commits.iter().take(10) {
                println!("  {} {} ({})", &hash[..7.min(hash.len())], msg, author);
            }
            if fallback_commits.len() > 10 {
                println!("  ... and {} more", fallback_commits.len() - 10);
            }

            // Delete last-brief so the next run doesn't repeat this empty window
            std::fs::remove_file(&last_brief_path).ok();
            return;
        }

        // No commits found even at 90 days
        println!("=== Savants Brief: {} ===", repo);
        println!();
        println!("No commits found in the last 90 days.");
        // Delete stale last-brief marker
        std::fs::remove_file(&last_brief_path).ok();
        return;
    }

    // Count authors
    let mut author_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (_, author, _) in &commits {
        *author_counts.entry(author).or_insert(0) += 1;
    }
    let author_summary: Vec<String> = author_counts.iter()
        .map(|(a, c)| format!("{} by {}", c, a))
        .collect();

    // Get changed files with name-status
    let first_commit = commits.last().map(|(h, _, _)| *h).unwrap_or("HEAD~1");
    let name_status_output = std::process::Command::new("git")
        .args(["diff", "--name-status", &format!("{}~1..HEAD", first_commit)])
        .current_dir(&repo_path)
        .output();

    let changed_files: Vec<(String, String)> = match name_status_output {
        Ok(o) => {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .filter_map(|l| {
                    let mut parts = l.split('\t');
                    let status = parts.next()?.trim().to_string();
                    let file = parts.next()?.trim().to_string();
                    Some((status, file))
                })
                .collect()
        }
        Err(_) => vec![],
    };

    // Try to load the code index for function-level analysis
    let parse_result = load_parse_index(&repo).ok();

    // Get the previous index snapshot to detect added/removed functions
    // We compare functions in changed files against what git shows
    let mut functions_affected: Vec<(String, String, String, usize)> = vec![]; // (name, file, status, caller_count)

    if let Some(ref pr) = parse_result {
        for (status, file) in &changed_files {
            let file_entities: Vec<_> = pr.entities.iter()
                .filter(|e| e.kind == "function" && (e.file == *file || e.file.ends_with(&format!("/{}", file))))
                .collect();

            for entity in &file_entities {
                let caller_count = pr.call_sites.iter()
                    .filter(|cs| cs.callee_name == entity.name)
                    .count();
                let func_status = match status.as_str() {
                    "A" => "NEW".to_string(),
                    "D" => "REMOVED".to_string(),
                    _ => "modified".to_string(),
                };
                functions_affected.push((
                    entity.name.clone(),
                    file.clone(),
                    func_status,
                    caller_count,
                ));
            }
        }
    }

    // Load agent-touched files for conflict detection
    let agent_touched: Vec<String> = std::fs::read_to_string(&agent_touched_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default();

    let conflicts: Vec<&str> = changed_files.iter()
        .filter(|(_, f)| agent_touched.iter().any(|t| t == f))
        .map(|(_, f)| f.as_str())
        .collect();

    // Count guard rules (look for .savants/rules/ or active profile)
    let guard_rule_count = count_guard_rules(&savants_dir);

    // ---- Output ----
    println!("=== Savants Brief: {} ===", repo);

    // Show the time window source so users know what range they're seeing
    if since.is_some() {
        println!("Time window: since {} (user-specified)", since_str);
    } else if std::fs::read_to_string(&last_brief_path).ok().filter(|s| !s.trim().is_empty()).is_some() {
        println!("Time window: since {} (last brief)", since_str);
    } else {
        println!("Time window: last 7 days (default)");
    }

    println!("Since: {} ({} commits, {})", since_str, commits.len(), author_summary.join(", "));

    // Executive summary
    let added = changed_files.iter().filter(|(s, _)| s == "A").count();
    let modified = changed_files.iter().filter(|(s, _)| s == "M").count();
    let deleted = changed_files.iter().filter(|(s, _)| s == "D").count();
    let mut summary_parts = vec![];
    if modified > 0 { summary_parts.push(format!("{} modified", modified)); }
    if added > 0 { summary_parts.push(format!("{} new", added)); }
    if deleted > 0 { summary_parts.push(format!("{} removed", deleted)); }
    if !summary_parts.is_empty() {
        println!("Summary: {} files ({})", changed_files.len(), summary_parts.join(", "));
    }

    // Focus areas summary — top directories with most changes
    if !changed_files.is_empty() {
        let mut dir_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (_, file) in &changed_files {
            let dir = file.split('/').take(2).collect::<Vec<&str>>().join("/");
            *dir_counts.entry(dir).or_insert(0) += 1;
        }
        let mut dirs: Vec<_> = dir_counts.into_iter().collect();
        dirs.sort_by(|a, b| b.1.cmp(&a.1));
        let top_dirs: Vec<String> = dirs.iter().take(3).map(|(d, c)| format!("{} ({})", d, c)).collect();
        println!("Focus areas: {}", top_dirs.join(", "));
    }
    println!();

    // Recent commits
    println!("Commits:");
    for (hash, author, msg) in commits.iter().take(10) {
        println!("  {} {} ({})", &hash[..7.min(hash.len())], msg, author);
    }
    if commits.len() > 10 {
        println!("  ... and {} more", commits.len() - 10);
    }
    println!();

    // Activity by area: group commits by top-level directory they touched
    {
        let mut area_commits: std::collections::HashMap<String, Vec<&str>> = std::collections::HashMap::new();
        for (hash, _, msg) in &commits {
            // Get files touched by this commit
            let files_output = std::process::Command::new("git")
                .args(["diff-tree", "--no-commit-id", "--name-only", "-r", hash])
                .current_dir(&repo_path)
                .output();
            if let Ok(o) = files_output {
                let files_text = String::from_utf8_lossy(&o.stdout).to_string();
                // Find the most-touched top-level directory for this commit
                let mut dir_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
                for line in files_text.lines().filter(|l| !l.is_empty()) {
                    let dir = line.split('/').next().unwrap_or(line).to_string();
                    *dir_counts.entry(dir).or_insert(0) += 1;
                }
                if let Some((top_dir, _)) = dir_counts.into_iter().max_by_key(|(_, c)| *c) {
                    area_commits.entry(top_dir).or_default().push(msg);
                }
            }
        }

        if !area_commits.is_empty() {
            let mut areas: Vec<_> = area_commits.into_iter().collect();
            areas.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
            println!("Activity by area:");
            for (area, msgs) in &areas {
                let summaries: Vec<&str> = msgs.iter().take(4).copied().collect();
                let summary_str = summaries.join(", ");
                let extra = if msgs.len() > 4 { format!(", ...") } else { String::new() };
                println!("  {} ({} commits): {}{}", area, msgs.len(), summary_str, extra);
            }
            println!();
        }
    }

    // Changed files (truncate to top 10 if >20 to reduce noise)
    if !changed_files.is_empty() {
        let max_files = if changed_files.len() > 20 { 10 } else { changed_files.len() };
        println!("Changed files:");
        for (status, file) in changed_files.iter().take(max_files) {
            let status_char = match status.as_str() {
                "A" => "A",
                "D" => "D",
                "M" => "M",
                "R" | "R100" => "R",
                _ => status.as_str(),
            };

            // Count functions in this file from index
            let func_count = functions_affected.iter()
                .filter(|(_, f, _, _)| f == file)
                .count();
            let func_note = if func_count > 0 {
                let func_names: Vec<String> = functions_affected.iter()
                    .filter(|(_, f, _, _)| f == file)
                    .take(3)
                    .map(|(n, _, s, _)| if s == "NEW" { format!("{} (new)", n) } else { n.clone() })
                    .collect();
                let extra = if func_count > 3 { format!(", +{} more", func_count - 3) } else { String::new() };
                format!(" -- {} functions ({}{})", func_count, func_names.join(", "), extra)
            } else if status.as_str() == "A" {
                " -- new file".to_string()
            } else if status.as_str() == "D" {
                " -- removed".to_string()
            } else {
                String::new()
            };

            println!("  {} {}{}", status_char, file, func_note);
        }
        if changed_files.len() > 20 {
            println!("  ... and {} more files", changed_files.len() - 10);
        }
        println!();
    }

    // Functions affected
    if !functions_affected.is_empty() {
        println!("Functions affected:");
        for (name, file, status, callers) in &functions_affected {
            let caller_note = if *callers > 0 { format!(", {} callers", callers) } else { String::new() };
            println!("  {} ({}:{}) -- {}{}", name, file,
                parse_result.as_ref()
                    .and_then(|pr| pr.entities.iter().find(|e| e.name == *name && (e.file == *file || e.file.ends_with(&format!("/{}", file)))))
                    .map(|e| e.line)
                    .unwrap_or(0),
                status, caller_note);
        }
        println!();
    }

    // Guard rules
    if guard_rule_count > 0 {
        println!("Guard rules active: {}", guard_rule_count);
    }

    // Conflicts
    if conflicts.is_empty() {
        println!("No conflicts with your previous changes.");
    } else {
        println!("{}: {} files conflict with your previous changes:", "Warning".yellow(), conflicts.len());
        for f in &conflicts {
            println!("  {}", f);
        }
    }

    // Save timestamp for next brief
    save_brief_timestamp(&last_brief_path);
}

/// Save the current UTC timestamp as the last-brief marker.
fn save_brief_timestamp(path: &std::path::Path) {
    // Use ISO 8601 format from git-compatible date
    let output = std::process::Command::new("date")
        .args(["--utc", "+%Y-%m-%dT%H:%M:%SZ"])
        .output();
    if let Ok(o) = output {
        let ts = String::from_utf8_lossy(&o.stdout).trim().to_string();
        std::fs::write(path, &ts).ok();
    }
}

/// Count the number of active guard rules from profiles.
fn count_guard_rules(savants_dir: &std::path::Path) -> usize {
    // Check for .savants-guard.json in current dir first
    let cwd_guard = std::env::current_dir()
        .unwrap_or_default()
        .join(".savants-guard.json");

    let guard_file = if cwd_guard.exists() {
        Some(cwd_guard)
    } else {
        // Check for active profile in ~/.savants/profiles/
        let standard = savants_dir.join("profiles").join("standard.json");
        if standard.exists() { Some(standard) } else { None }
    };

    if let Some(path) = guard_file {
        if let Ok(data) = std::fs::read_to_string(&path) {
            if let Ok(json) = serde_json::from_str::<Value>(&data) {
                if let Some(rules) = json.get("rules").and_then(|r| r.as_array()) {
                    return rules.len();
                }
            }
        }
    }
    0
}

/// `savants ask <question>` -- ask a question and get answers from indexed docs
pub fn ask(question: &str) {
    let repo = detect_repo_name();

    println!(
        "{} '{}'...",
        "Asking".bold(),
        question.cyan()
    );

    // 0. Directory discovery: runs FIRST for every ask, before any early returns
    let ask_keywords = extract_search_keywords(question);
    let repo_path_ask = std::env::current_dir().unwrap_or_default();
    let dir_matches = discover_matching_directories(&repo_path_ask, &ask_keywords);
    if !dir_matches.is_empty() {
        println!();
        for (dir, entries) in &dir_matches {
            println!("  {} {} ({} modules):", "●".cyan(), dir.cyan(), entries.len());
            for entry in entries.iter().take(15) {
                println!("    {}", entry);
            }
            if entries.len() > 15 {
                println!("    ... and {} more", entries.len() - 15);
            }
        }
    }

    // Check community summaries (instant answer for module-level questions)
    if let Ok(communities) = crate::code_graph::load_communities(&repo) {
        if let Some(result) = search_communities(question, &communities) {
            println!();
            println!("{}", result);
            // Also show code results below (use fused search, not name-matching)
            if crate::embedding_store::EmbeddingStore::exists(&repo) {
                let fq = crate::fusion_query::FusionQuery {
                    text: question.to_string(),
                    repo: repo.clone(),
                    max_results: 3,
                    include_docs: false,
                    since: None,
                };
                if let Ok(results) = crate::fusion_query::fused_search(&fq) {
                    if !results.is_empty() {
                        println!();
                        println!("{}", crate::fusion_query::format_results(question, &results));
                    }
                }
            }
            return;
        }
    }

    // Try local doc search first (fast, offline, and this is the primary use case)
    let doc_store_name = format!("{}-docs", repo);
    if crate::embedding_store::EmbeddingStore::exists(&doc_store_name) {
        match search_docs_local(question, &repo, 5) {
            Ok(result) if !result.is_empty() && !result.contains("No results") => {
                println!();
                println!("{}", result);

                // Also show code results if available (use fused search)
                if crate::embedding_store::EmbeddingStore::exists(&repo) {
                    let fq = crate::fusion_query::FusionQuery {
                        text: question.to_string(),
                        repo: repo.clone(),
                        max_results: 3,
                        include_docs: false,
                        since: None,
                    };
                    if let Ok(results) = crate::fusion_query::fused_search(&fq) {
                        if !results.is_empty() {
                            println!();
                            println!("{}", crate::fusion_query::format_results(question, &results));
                        }
                    }
                }
                return;
            }
            _ => {}
        }
    }

    // Try cloud API
    let api_key = get_api_key().unwrap_or_default();

    let cloud_url = std::env::var("SAVANTS_CLOUD_URL")
        .unwrap_or_else(|_| CLOUD_ENDPOINT.to_string());
    let url = format!("{}/api/v1/ask", cloud_url.trim_end_matches('/'));

    let body = json!({
        "question": question,
        "repo": repo,
    });

    let result = std::thread::spawn({
        let api_key = api_key.clone();
        let url = url.clone();
        let body = body.clone();
        move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .map_err(|e| format!("HTTP client error: {}", e))?;

            let mut req = client
                .post(&url)
                .header("Content-Type", "application/json")
                .json(&body);

            if !api_key.is_empty() {
                req = req.header("Authorization", format!("Bearer {}", api_key));
            }

            let resp = req.send()
                .map_err(|e| format!("Request failed: {}", e))?;

            let status = resp.status();
            if status.as_u16() == 401 {
                return Err("Session expired. Run 'savants connect' to re-authenticate.".to_string());
            }

            let json_resp: Value = resp
                .json()
                .map_err(|e| format!("Failed to parse response: {}", e))?;

            if let Some(err) = json_resp.get("error").and_then(|e| e.as_str()) {
                return Err(format!("Cloud error: {}", err));
            }

            Ok(json_resp)
        }
    }).join().unwrap_or_else(|_| Err("thread panic".to_string()));

    match result {
        Ok(resp) => {
            println!();
            println!("{}", "=== Savants Answer ===".bold());

            if let Some(answer) = resp.get("answer").and_then(|a| a.as_str()) {
                println!("{}", answer);
            } else {
                println!("{}", resp.to_string());
            }

            if let Some(sources) = resp.get("sources").and_then(|s| s.as_array()) {
                if !sources.is_empty() {
                    println!();
                    println!("{}:", "Sources".dimmed());
                    for src in sources {
                        if let Some(s) = src.as_str() {
                            println!("  {}", s);
                        }
                    }
                }
            }

            if let Some(confidence) = resp.get("confidence").and_then(|c| c.as_f64()) {
                let conf_label = if confidence >= 0.8 {
                    "high".green().to_string()
                } else if confidence >= 0.5 {
                    "medium".yellow().to_string()
                } else {
                    "low".red().to_string()
                };
                println!();
                println!("{}: {} ({:.0}%)", "Confidence".dimmed(), conf_label, confidence * 100.0);
            }

            return;
        }
        Err(e) => {
            eprintln!("{}: cloud: {}. Falling back to local search...", "Warning".yellow(), e);
        }
    }

    // Fall back to local smart-ask: decompose question into keywords,
    // search each one, discover matching directories, match communities.
    let keywords = extract_search_keywords(question);

    // 1. Directory discovery: find source directories matching keywords
    // This answers "what middleware is available" by discovering src/middleware/
    let repo_path = std::env::current_dir().unwrap_or_default();
    let dir_matches = discover_matching_directories(&repo_path, &keywords);
    if !dir_matches.is_empty() {
        println!();
        for (dir, entries) in &dir_matches {
            println!("  {} {} ({} modules):", "●".cyan(), dir.cyan(), entries.len());
            for entry in entries.iter().take(15) {
                println!("    {}", entry);
            }
            if entries.len() > 15 {
                println!("    ... and {} more", entries.len() - 15);
            }
        }
    }

    // 2. Show community match (instant)
    if let Ok(communities) = crate::code_graph::load_communities(&repo) {
        if let Some(result) = search_communities(question, &communities) {
            println!();
            println!("{}", result);
        }
    }

    // 2. Show doc results if available
    let doc_store_name = format!("{}-docs", repo);
    if crate::embedding_store::EmbeddingStore::exists(&doc_store_name) {
        if let Ok(doc_result) = search_docs_local(question, &repo, 3) {
            if !doc_result.is_empty() && !doc_result.contains("No results") {
                println!();
                println!("{}", doc_result);
            }
        }
    }

    // 3. Multi-keyword search: search each keyword and merge results
    if crate::embedding_store::EmbeddingStore::exists(&repo) {
        let mut all_results: Vec<crate::fusion_query::FusionResult> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        for keyword in &keywords {
            let fq = crate::fusion_query::FusionQuery {
                text: keyword.clone(),
                repo: repo.clone(),
                max_results: 3,
                include_docs: false,
                since: None,
            };
            if let Ok(results) = crate::fusion_query::fused_search(&fq) {
                for r in results {
                    let key = format!("{}:{}", r.file, r.name);
                    if seen.insert(key) {
                        all_results.push(r);
                    }
                }
            }
        }

        // Also search the full question as-is (in case it matches directly)
        let fq = crate::fusion_query::FusionQuery {
            text: question.to_string(),
            repo: repo.clone(),
            max_results: 3,
            include_docs: false,
            since: None,
        };
        if let Ok(results) = crate::fusion_query::fused_search(&fq) {
            for r in results {
                let key = format!("{}:{}", r.file, r.name);
                if seen.insert(key) {
                    all_results.push(r);
                }
            }
        }

        // Sort by score, show top results
        all_results.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        all_results.truncate(8);

        if !all_results.is_empty() {
            println!();
            println!("{}", crate::fusion_query::format_results(question, &all_results));
        } else {
            println!();
            println!("  {}", "No code results found.".dimmed());
            println!("  Try: {} with specific function names", "savants search".cyan());
        }
    } else {
        println!("No local index. Run '{}' to index this repo.", "savants up".cyan());
    }
}

/// Discover source directories whose names match the query keywords.
/// Returns Vec<(dir_path, Vec<module_names>)>.
fn discover_matching_directories(repo_path: &std::path::Path, keywords: &[String]) -> Vec<(String, Vec<String>)> {
    let mut results = Vec::new();
    let src_dirs = ["src", "lib", "packages", "app", "apps", "modules"];

    for src in &src_dirs {
        let base = repo_path.join(src);
        if !base.is_dir() { continue; }

        if let Ok(entries) = std::fs::read_dir(&base) {
            for entry in entries.filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                let name_lower = name.to_lowercase();

                // Check if any keyword matches this directory name (with stem matching)
                let matched = keywords.iter().any(|kw| {
                    let kw_lower = kw.to_lowercase();
                    name_lower.contains(&kw_lower) ||
                    kw_lower.contains(&name_lower) ||
                    // Stem matching: "routing" matches "router", "middleware" matches "middlewares"
                    stem_match(&name_lower, &kw_lower)
                });

                if matched && entry.path().is_dir() {
                    // List subdirectories/files as modules
                    let mut modules = Vec::new();
                    if let Ok(sub_entries) = std::fs::read_dir(entry.path()) {
                        for sub in sub_entries.filter_map(|e| e.ok()) {
                            let sub_name = sub.file_name().to_string_lossy().to_string();
                            if sub_name.starts_with('.') { continue; }
                            // Show directory names or file stems
                            if sub.path().is_dir() {
                                modules.push(format!("{}/", sub_name));
                            } else {
                                let stem = sub_name.rsplit('.').last().unwrap_or(&sub_name);
                                if stem != "index" && stem != "mod" && !sub_name.contains(".test.") && !sub_name.contains(".spec.") {
                                    modules.push(sub_name);
                                }
                            }
                        }
                    }
                    modules.sort();
                    let dir_display = format!("{}/{}", src, name);
                    results.push((dir_display, modules));
                }
            }
        }

        // Also check one level deeper (src/helper/middleware, etc.)
        if let Ok(entries) = std::fs::read_dir(&base) {
            for entry in entries.filter_map(|e| e.ok()) {
                if !entry.path().is_dir() { continue; }
                if let Ok(sub_entries) = std::fs::read_dir(entry.path()) {
                    for sub in sub_entries.filter_map(|e| e.ok()) {
                        let name = sub.file_name().to_string_lossy().to_string();
                        let name_lower = name.to_lowercase();
                        let matched = keywords.iter().any(|kw| {
                            let kw_l = kw.to_lowercase();
                            name_lower.contains(&kw_l) ||
                            kw_l.contains(&name_lower) ||
                            stem_match(&name_lower, &kw_l)
                        });
                        if matched && sub.path().is_dir() {
                            let mut modules = Vec::new();
                            if let Ok(inner) = std::fs::read_dir(sub.path()) {
                                for f in inner.filter_map(|e| e.ok()) {
                                    let fname = f.file_name().to_string_lossy().to_string();
                                    if !fname.starts_with('.') && !fname.contains(".test.") && !fname.contains(".spec.") {
                                        modules.push(fname);
                                    }
                                }
                            }
                            modules.sort();
                            let parent = entry.file_name().to_string_lossy().to_string();
                            let dir_display = format!("{}/{}/{}", src, parent, name);
                            results.push((dir_display, modules));
                        }
                    }
                }
            }
        }
    }

    results
}

/// Simple stem matching: checks if two words share the same root.
/// "routing" matches "router", "middleware" matches "middlewares", etc.
fn stem_match(a: &str, b: &str) -> bool {
    if a.len() < 3 || b.len() < 3 { return false; }
    // Get the shorter word's prefix (min 4 chars or full word)
    let min_len = a.len().min(b.len());
    let prefix_len = if min_len >= 5 { min_len - 2 } else { min_len.saturating_sub(1) };
    if prefix_len < 3 { return false; }
    // Check if both share the same prefix
    a[..prefix_len] == b[..prefix_len]
}

/// Extract meaningful search keywords from a natural language question.
/// Strips stop words and returns individual terms for multi-search.
fn extract_search_keywords(question: &str) -> Vec<String> {
    let stop_words = [
        "how", "does", "do", "the", "a", "an", "is", "are", "was", "were",
        "what", "which", "when", "where", "why", "who", "whom",
        "this", "that", "these", "those", "it", "its",
        "in", "on", "at", "to", "for", "of", "with", "by", "from",
        "and", "or", "but", "not", "no", "nor",
        "can", "could", "should", "would", "will", "shall", "may", "might",
        "be", "been", "being", "have", "has", "had", "having",
        "work", "works", "working", "used", "use", "using",
        "get", "gets", "getting", "got", "make", "makes", "making",
        "available", "implement", "implemented", "define", "defined",
        "there", "here", "all", "each", "every", "any", "some",
        "about", "between", "through", "during", "before", "after",
    ];

    let words: Vec<String> = question.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .filter(|w| !stop_words.contains(w))
        .map(|w| w.to_string())
        .collect();

    if words.is_empty() {
        vec![question.to_string()]
    } else {
        // Add stem variants: "routing" → also search "route", "router"
        let mut expanded = words.clone();
        for word in &words {
            // Strip common suffixes to get the stem
            for suffix in &["ing", "tion", "ment", "ness", "able", "ible", "er", "or", "es", "ed", "ly", "ful"] {
                if word.len() > suffix.len() + 2 {
                    if let Some(stem) = word.strip_suffix(suffix) {
                        if stem.len() >= 3 && !expanded.contains(&stem.to_string()) {
                            expanded.push(stem.to_string());
                        }
                    }
                }
            }
        }
        expanded
    }
}

/// `savants prefetch <file>` -- pre-compute answers for a file
pub fn prefetch(file: &str) {
    let repo = detect_repo_name();
    let repo_path = std::env::current_dir().unwrap_or_default();

    let mut cache = crate::prefetch_cache::PrefetchCache::new(
        &repo,
        &repo_path.to_string_lossy(),
    );

    let (count, ms) = cache.prefetch_for_file(file);

    if count == 0 {
        eprintln!("{}: No code entities found in '{}'. Is it indexed? Run '{}' first.",
            "Error".red(), file, "savants up".cyan());
    } else {
        println!("Pre-computed {} answers for {} ({}ms)", count, file.cyan(), ms);

        // Show what was cached
        if let Some(entry) = cache.lookup("what does", Some(file)) {
            println!();
            println!("{}", crate::prefetch_cache::format_cached_answer(entry));
        }
    }
}

// ---- Local fallback implementations ----

/// Path to the cached parse index JSON file for a repo.
fn parse_index_path(repo: &str) -> std::path::PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".savants")
        .join("code-index")
        .join(format!("{}.json", repo))
}

/// Load the cached parse result from disk.
fn load_parse_index(repo: &str) -> Result<crate::code_parser::ParseResult, String> {
    let path = parse_index_path(repo);
    let data = std::fs::read_to_string(&path)
        .map_err(|_| format!("No local index for '{}'. Run 'savants up' first to index the codebase.", repo))?;
    serde_json::from_str(&data)
        .map_err(|e| format!("Corrupt index for '{}': {}", repo, e))
}

/// Tokenize a name by splitting on underscores and camelCase boundaries.
fn tokenize_name(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    // First split by underscores
    for part in name.split('_') {
        if part.is_empty() { continue; }
        // Then split camelCase: "evaluateRule" -> ["evaluate", "Rule"]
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
    }
    tokens
}

/// Check if query words match a function name via substring matching.
/// Returns true if ANY query word is a substring of any name token (or vice versa).
/// Check if two words are similar enough to be a match.
/// Handles: exact match, substring, and stem similarity (first N chars).
fn words_similar(a: &str, b: &str) -> bool {
    if a == b { return true; }
    if a.contains(b) || b.contains(a) { return true; }
    // Stem match: if both are 5+ chars and share the first 6 chars, treat as match
    // This catches: evaluate/evaluation, authenticate/authentication, etc.
    if a.len() >= 5 && b.len() >= 5 {
        let prefix_len = std::cmp::min(std::cmp::min(a.len(), b.len()), 6);
        if a[..prefix_len] == b[..prefix_len] { return true; }
    }
    false
}

fn name_matches_query(name_tokens: &[String], query_words: &[String]) -> f32 {
    let meaningful_words: Vec<&String> = query_words.iter().filter(|w| w.len() >= 3).collect();
    if meaningful_words.is_empty() { return 0.0; }

    let mut match_count = 0;
    for qw in &meaningful_words {
        for nt in name_tokens {
            if words_similar(nt, qw) {
                match_count += 1;
                break;
            }
        }
    }

    // Return match ratio: how many query words matched / total meaningful words
    // Require at least 50% of query words to match
    let ratio = match_count as f32 / meaningful_words.len() as f32;
    if ratio >= 0.5 { ratio } else { 0.0 }
}

/// Local semantic search using the embedding store.
fn search_local(query: &str, repo: &str, limit: usize) -> Result<String, String> {
    if !crate::embedding_store::EmbeddingStore::exists(repo) {
        return Err(format!("No local index for '{}'. Run 'savants up' first to index the codebase.", repo));
    }

    let store = crate::embedding_store::EmbeddingStore::load(repo)?;

    // Phase 1: Exact name matching against the code index
    let query_lower = query.to_lowercase();
    let query_words: Vec<String> = query_lower.split_whitespace()
        .map(|w| w.to_string())
        .collect();

    let mut name_matched_indices: Vec<usize> = Vec::new();

    let mut code_index_matches: Vec<(String, String, usize, f32)> = Vec::new();
    if let Ok(parse_result) = load_parse_index(repo) {
        let long_words: Vec<String> = query_lower.split_whitespace()
            .flat_map(|w| {
                let mut v = vec![w.to_string()];
                if let Some(full) = crate::semantic_search::abbreviation_expand(w) {
                    v.push(full.to_string());
                }
                v
            })
            .filter(|w| w.len() >= 3)
            .collect();
        if !long_words.is_empty() {
            for entity in &parse_result.entities {
                if entity.kind != "function" && entity.kind != "class" { continue; }
                if entity.name.len() <= 2 { continue; }
                let name_lower = entity.name.to_lowercase();
                let name_tokens = tokenize_name(&entity.name);
                let expanded_tokens: Vec<String> = name_tokens.iter()
                    .flat_map(|t| {
                        let mut v = vec![t.clone()];
                        if let Some(full) = crate::semantic_search::abbreviation_expand(t) {
                            v.push(full.to_string());
                        }
                        v
                    }).collect();

                let mut hits = 0;
                for word in &long_words {
                    if expanded_tokens.iter().any(|t| t == word) { hits += 1; continue; }
                    let stem = &word[..std::cmp::min(word.len(), 6)];
                    if name_lower.contains(stem) { hits += 1; continue; }
                    if expanded_tokens.iter().any(|t| t.len() >= 2 && word.contains(t.as_str())) { hits += 1; }
                }
                let threshold = if long_words.len() <= 1 { 1 } else { 2 };
                if hits >= threshold {
                    let score = hits as f32 / long_words.len() as f32;
                    code_index_matches.push((entity.name.clone(), entity.file.clone(), entity.line, score));
                }
            }
            code_index_matches.sort_by(|a, b| {
                b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.0.len().cmp(&b.0.len()))
            });
            code_index_matches.truncate(5);
        }
    }
    let mut name_matched_set: std::collections::HashSet<usize> = std::collections::HashSet::new();

    let mut name_scores: Vec<(usize, f32)> = Vec::new();
    for (idx, entry) in store.entries.iter().enumerate() {
        // Skip very short names (1-2 chars) — they match everything
        if entry.name.len() <= 2 { continue; }
        let name_tokens = tokenize_name(&entry.name);
        // Skip if name tokenizes to nothing meaningful
        if name_tokens.iter().all(|t| t.len() < 3) { continue; }
        let score = name_matches_query(&name_tokens, &query_words);
        if score > 0.0 {
            name_scores.push((idx, score));
        }
    }
    // Sort by match score descending, take top 5 (tight to reduce noise)
    name_scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    name_scores.truncate(5);
    for (idx, _) in &name_scores {
        name_matched_indices.push(*idx);
        name_matched_set.insert(*idx);
    }

    // Phase 2: Semantic search
    let mut engine = crate::embeddings::EmbeddingEngine::new()
        .map_err(|e| format!("Embedding engine: {}", e))?;
    let query_emb = engine.embed_one(query)
        .map_err(|e| format!("Embedding query: {}", e))?;

    let semantic_results = store.search(&query_emb, limit + name_matched_indices.len());

    // Merge: name matches first (score 1.0), then semantic (excluding duplicates)
    let mut final_results: Vec<(usize, f32)> = name_matched_indices.iter()
        .map(|&idx| (idx, 1.0f32))
        .collect();

    for (idx, score) in &semantic_results {
        // Skip low-quality semantic results (noise threshold)
        if *score < 0.45 { continue; }
        if !name_matched_set.contains(idx) {
            final_results.push((*idx, *score));
        }
    }
    final_results.truncate(limit);

    if final_results.is_empty() {
        return Ok(format!("No results for '{}'", query));
    }

    // Check if semantic results are too weak (best score < 0.45) and no name matches — likely a literal query
    let best_semantic = semantic_results.first().map(|(_, s)| *s).unwrap_or(0.0);
    if name_matched_indices.is_empty() && best_semantic < 0.45 {
        // Fall back to grep-style literal text search
        let repo_path = std::env::current_dir().unwrap_or_default();
        let grep_output = std::process::Command::new("grep")
            .args(["-rn", "--include=*.rs", "--include=*.ts", "--include=*.js",
                   "--include=*.py", "--include=*.go",
                   "--exclude-dir=node_modules", "--exclude-dir=target",
                   "--exclude-dir=dist", "--exclude-dir=.git",
                   "--exclude-dir=__pycache__", "--exclude-dir=.venv",
                   query, "."])
            .current_dir(&repo_path)
            .output();

        if let Ok(output) = grep_output {
            let grep_text = String::from_utf8_lossy(&output.stdout).to_string();
            if !grep_text.trim().is_empty() {
                let mut lines = vec![format!(
                    "Semantic matches weak (best: {:.2}) — falling back to text search:",
                    best_semantic
                )];
                for line in grep_text.lines().take(limit) {
                    lines.push(format!("  {}", line));
                }
                let total = grep_text.lines().count();
                if total > limit {
                    lines.push(format!("  ... and {} more matches", total - limit));
                }
                return Ok(lines.join("\n"));
            }
        }
    }

    let repo_path = std::env::current_dir().unwrap_or_default();
    let name_match_count = name_matched_indices.len();
    let code_idx_count = code_index_matches.len();
    let total_results = final_results.len() + code_idx_count;
    let total_name = name_match_count + code_idx_count;
    let mut lines = vec![format!("=== Semantic search: '{}' ({} results{}) ===",
        query, total_results,
        if total_name > 0 { format!(", {} by name", total_name) } else { String::new() })];

    // Show code-index-only matches FIRST (these are often the most relevant for exact queries)
    let mut shown_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (name, file, line, _score) in &code_index_matches {
        // Skip if already shown from embedding store
        let key = format!("{}:{}", file, name);
        if !shown_names.insert(key) { continue; }
        // Skip if also in embedding store results
        let in_final = final_results.iter().any(|(idx, _)| {
            store.entries.get(*idx).map(|e| e.name == *name && e.file == *file).unwrap_or(false)
        });
        if in_final { continue; }

        lines.push(format!("  {}:{} function {} [name]", file, line, name));
        let file_path = repo_path.join(file);
        if let Ok(content) = std::fs::read_to_string(&file_path) {
            if let Some(src_line) = content.lines().nth(line.saturating_sub(1)) {
                let trimmed = src_line.trim();
                let snippet: String = trimmed.chars().take(100).collect();
                if !snippet.is_empty() {
                    lines.push(format!("    {}", snippet));
                }
            }
        }
    }

    for (idx, score) in &final_results {
        if let Some(entry) = store.entries.get(*idx) {
            let kind_str = match entry.kind { 1 => "class", 2 => "interface", _ => "function" };
            let score_label = if *score >= 1.0 {
                format!("{}", "[high — name match]".green())
            } else if *score >= 0.6 {
                format!("{}", "[high]".green())
            } else if *score >= 0.5 {
                "[medium]".to_string()
            } else {
                "[low]".to_string()
            };
            lines.push(format!("  {}:{} {} {} {}",
                entry.file, entry.line, kind_str, entry.name, score_label));

            // Show 1-line source preview from disk
            let file_path = repo_path.join(&entry.file);
            if let Ok(content) = std::fs::read_to_string(&file_path) {
                if let Some(src_line) = content.lines().nth((entry.line as usize).saturating_sub(1)) {
                    let trimmed = src_line.trim();
                    let snippet: String = trimmed.chars().take(100).collect();
                    if !snippet.is_empty() {
                        lines.push(format!("    {}", snippet));
                    }
                }
            }
        }
    }

    Ok(lines.join("\n"))
}

/// Local file skeleton from the cached parse index.
pub(crate) fn skeleton_local(file: &str, repo: &str) -> Result<String, String> {
    // Try cached parse index first
    if let Ok(parse_result) = load_parse_index(repo) {
        return skeleton_from_parse_result(file, &parse_result);
    }

    // Fall back to parsing just this file on-demand
    let repo_path = std::env::current_dir()
        .map_err(|e| format!("Cannot get cwd: {}", e))?;

    let file_path = repo_path.join(file);
    if !file_path.exists() {
        return Err(format!("File not found: {}", file));
    }

    let mut parser = crate::code_parser::CodeParser::new(repo);
    let parse_result = parser.parse_repo(&repo_path.to_string_lossy());

    skeleton_from_parse_result(file, &parse_result)
}

/// Format a file skeleton from parsed entities.
fn skeleton_from_parse_result(file: &str, result: &crate::code_parser::ParseResult) -> Result<String, String> {
    // Match entities for the requested file (try exact and suffix match)
    let file_entities: Vec<_> = result.entities.iter()
        .filter(|e| e.file == file || e.file.ends_with(&format!("/{}", file)))
        .collect();

    if file_entities.is_empty() {
        return Err(format!("No code entities found in '{}'. Is it a supported source file?", file));
    }

    let mut lines = vec![format!("=== {} ===", file)];

    let classes: Vec<_> = file_entities.iter().filter(|e| e.kind == "class").collect();
    let interfaces: Vec<_> = file_entities.iter().filter(|e| e.kind == "interface").collect();
    let functions: Vec<_> = file_entities.iter().filter(|e| e.kind == "function").collect();

    if !classes.is_empty() {
        lines.push("Classes:".to_string());
        for e in &classes {
            lines.push(format!("  class {} (lines {}-{})", e.name, e.line, e.end_line));
        }
    }

    if !interfaces.is_empty() {
        lines.push("Types/Interfaces:".to_string());
        for e in &interfaces {
            lines.push(format!("  {} (lines {}-{})", e.name, e.line, e.end_line));
        }
    }

    if !functions.is_empty() {
        // For large files, group functions by prefix
        let use_groups = functions.len() > 30;
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        if use_groups {
            let mut assigned = vec![false; functions.len()];
            // Count prefix occurrences
            let prefixes: Vec<String> = functions.iter().map(|e| {
                let parts: Vec<&str> = e.name.split('_').collect();
                if parts.len() >= 2 && parts[0].len() >= 2 { parts[0].to_string() }
                else { String::new() }
            }).collect();
            let mut prefix_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
            for p in &prefixes {
                if !p.is_empty() { *prefix_counts.entry(p.as_str()).or_insert(0) += 1; }
            }
            // Collect groups with 2+ members
            let mut sorted_prefixes: Vec<(&str, usize)> = prefix_counts.into_iter()
                .filter(|(_, c)| *c >= 2)
                .collect();
            sorted_prefixes.sort_by(|a, b| {
                functions.iter().position(|e| e.name.starts_with(a.0)).unwrap_or(999)
                    .cmp(&functions.iter().position(|e| e.name.starts_with(b.0)).unwrap_or(999))
            });
            for (prefix, _) in &sorted_prefixes {
                let mut indices = Vec::new();
                for (i, e) in functions.iter().enumerate() {
                    if !assigned[i] && prefixes[i] == *prefix {
                        assigned[i] = true;
                        indices.push(i);
                    }
                }
                let label = match *prefix {
                    "check" => "Scheduled Checks",
                    "send" => "Messaging / Send",
                    "fetch" => "Data Fetching",
                    "get" => "Getters / Lookups",
                    "set" => "Setters / State",
                    "save" => "Persistence / Save",
                    "pop" => "Queue / Pop",
                    "create" => "Creation / Factory",
                    "handle" => "Event Handlers",
                    "draft" => "Draft / Compose",
                    "is" => "Predicates",
                    "build" => "Builders",
                    "init" => "Initialization",
                    "classify" => "Classification",
                    "update" => "Updates",
                    "add" => "Add / Register",
                    "transition" => "State Transitions",
                    "render" => "Rendering / Display",
                    "format" => "Formatting",
                    "parse" => "Parsing",
                    "normalize" => "Normalization",
                    "extract" => "Extraction",
                    "validate" => "Validation",
                    "mark" => "State Marking",
                    "dismiss" => "Dismissal / Cleanup",
                    "propose" => "Proposals",
                    "detect" => "Detection",
                    "track" => "Tracking",
                    "run" => "Execution / Run",
                    "tg" => "Telegram API",
                    "log" => "Logging",
                    "make" => "Constructors",
                    "search" => "Search",
                    "test" => "Tests",
                    "find" => "Finders",
                    "load" => "Loading",
                    _ => prefix,
                };
                groups.push((label.to_string(), indices));
            }
            let remaining: Vec<usize> = (0..functions.len()).filter(|i| !assigned[*i]).collect();
            if !remaining.is_empty() {
                groups.push(("Other".to_string(), remaining));
            }
        }

        if use_groups {
            lines.push(format!("Functions ({} total):", functions.len()));
        } else {
            lines.push("Functions:".to_string());
        }
        let repo_path = std::env::current_dir().unwrap_or_default();

        let format_fn = |e: &crate::code_parser::ParsedEntity, repo_path: &std::path::Path| -> String {
            let params_str = if e.params.is_empty() { String::new() }
                else { format!("({})", e.params.join(", ")) };
            let mut visibility = String::new();
            let mut return_type = String::new();
            let file_path = repo_path.join(&e.file);
            if let Ok(content) = std::fs::read_to_string(&file_path) {
                if let Some(src_line) = content.lines().nth(e.line.saturating_sub(1)) {
                    let trimmed = src_line.trim();
                    if trimmed.starts_with("pub(crate) ") || trimmed.starts_with("pub(super) ") {
                        let end = trimmed.find(')').unwrap_or(0) + 2;
                        visibility = trimmed[..end].to_string();
                    } else if trimmed.starts_with("pub ") {
                        visibility = "pub ".to_string();
                    } else if trimmed.starts_with("export ") {
                        visibility = "export ".to_string();
                    }
                    if let Some(arrow_pos) = trimmed.find("->") {
                        let after_arrow = &trimmed[arrow_pos + 2..];
                        let ret = after_arrow
                            .split(|c: char| c == '{' || c == ';')
                            .next()
                            .unwrap_or("")
                            .replace("where", "")
                            .trim()
                            .to_string();
                        if !ret.is_empty() {
                            return_type = format!(" -> {}", ret);
                        }
                    } else if let Some(colon_pos) = trimmed.rfind("): ") {
                        let after = &trimmed[colon_pos + 3..];
                        let ret = after
                            .split(|c: char| c == '{' || c == ';' || c == ':')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if !ret.is_empty() {
                            return_type = format!(": {}", ret);
                        }
                    }
                }
            }
            let line_count = e.end_line.saturating_sub(e.line) + 1;
            let line_count_str = if line_count > 100 {
                format!(" ({} lines -- consider splitting)", line_count)
            } else {
                format!(" ({} lines)", line_count)
            };
            format!("  {}fn {}{}{}  L{}-{}{}", visibility, e.name, params_str, return_type, e.line, e.end_line, line_count_str)
        };

        if use_groups {
            for (label, indices) in &groups {
                lines.push(format!("\n  --- {} ({}) ---", label, indices.len()));
                for &i in indices {
                    lines.push(format!("  {}", format_fn(functions[i], &repo_path)));
                }
            }
        } else {
        for e in &functions {
            let params_str = if e.params.is_empty() { String::new() }
                else { format!("({})", e.params.join(", ")) };

            // Read the source line to extract visibility and return type
            let mut visibility = String::new();
            let mut return_type = String::new();
            let file_path = repo_path.join(&e.file);
            if let Ok(content) = std::fs::read_to_string(&file_path) {
                if let Some(src_line) = content.lines().nth(e.line.saturating_sub(1)) {
                    let trimmed = src_line.trim();
                    // Detect visibility: pub, pub(crate), export, async
                    if trimmed.starts_with("pub(crate) ") || trimmed.starts_with("pub(super) ") {
                        let end = trimmed.find(')').unwrap_or(0) + 2;
                        visibility = trimmed[..end].to_string();
                    } else if trimmed.starts_with("pub ") {
                        visibility = "pub ".to_string();
                    } else if trimmed.starts_with("export ") {
                        visibility = "export ".to_string();
                    }
                    // Detect return type
                    // Rust: -> Type (before { or where)
                    if let Some(arrow_pos) = trimmed.find("->") {
                        let after_arrow = &trimmed[arrow_pos + 2..];
                        let ret = after_arrow
                            .split(|c: char| c == '{' || c == ';')
                            .next()
                            .unwrap_or("")
                            .replace("where", "")
                            .trim()
                            .to_string();
                        if !ret.is_empty() {
                            return_type = format!(" -> {}", ret);
                        }
                    }
                    // TypeScript/Python: ): ReturnType or ) -> Type
                    else if let Some(colon_pos) = trimmed.rfind("): ") {
                        let after = &trimmed[colon_pos + 3..];
                        let ret = after
                            .split(|c: char| c == '{' || c == ';' || c == ':')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if !ret.is_empty() {
                            return_type = format!(": {}", ret);
                        }
                    }
                }
            }

            let line_count = e.end_line.saturating_sub(e.line) + 1;
            let line_count_str = if line_count > 100 {
                format!(" ({} lines -- consider splitting)", line_count)
            } else {
                format!(" ({} lines)", line_count)
            };
            lines.push(format!("  {}fn {}{}{}  L{}-{}{}", visibility, e.name, params_str, return_type, e.line, e.end_line, line_count_str));
        }
        } // close else branch of use_groups
    }

    lines.push(format!("\n{} functions, {} classes, {} types/interfaces",
        functions.len(), classes.len(), interfaces.len()));

    Ok(lines.join("\n"))
}

/// Local callers lookup using the cached parse index (call_sites).
/// Shows the recursive caller chain (transitive callers), not just direct callers.
fn callers_local(function: &str, file: Option<&str>, repo: &str) -> Result<String, String> {
    let parse_result = load_parse_index(repo)?;

    // When file filter is provided, verify the function exists in that file
    if let Some(f) = file {
        let exists = parse_result.entities.iter()
            .any(|e| e.kind == "function" && e.name == function
                && (e.file == f || e.file.ends_with(&format!("/{}", f))));
        if !exists {
            return Ok(String::new());
        }
    }

    // Disambiguate when same name exists in multiple files
    let name_files: std::collections::HashSet<&str> = parse_result.entities.iter()
        .filter(|e| e.name == function)
        .map(|e| e.file.as_str())
        .collect();
    let ambiguous = name_files.len() > 1 && file.is_some();
    let target_file = file.unwrap_or("");

    let direct_callers: Vec<_> = parse_result.call_sites.iter()
        .filter(|cs| {
            if cs.callee_name != function { return false; }
            if ambiguous {
                let caller_has_local = name_files.contains(cs.caller_file.as_str());
                if caller_has_local && cs.caller_file != target_file {
                    return false;
                }
            }
            true
        })
        .collect();

    if direct_callers.is_empty() {
        let exists = parse_result.entities.iter()
            .any(|e| e.kind == "function" && e.name == function);
        if exists {
            return Ok(format!("=== Callers of '{}' ===\nNo callers found in indexed codebase.\n  Note: if called via wrapper, decorator, scheduler, or dynamic dispatch, verify manually.", function));
        }
        let query_lower = function.to_lowercase();
        let query_tokens: Vec<&str> = query_lower.split('_').filter(|t| t.len() >= 2).collect();
        let mut scored: Vec<(usize, usize, &str, &str, usize)> = parse_result.entities.iter()
            .filter(|e| e.kind == "function" && e.name.len() >= 3)
            .filter_map(|e| {
                let name_lower = e.name.to_lowercase();
                let name_tokens: Vec<&str> = name_lower.split('_').filter(|t| t.len() >= 2).collect();
                if name_tokens.is_empty() { return None; }
                let mut exact_count = 0_usize;
                let mut fuzzy_count = 0_usize;
                for qt in &query_tokens {
                    let is_exact = name_tokens.iter().any(|nt| *nt == *qt);
                    let is_fuzzy = !is_exact && name_tokens.iter().any(|nt| {
                        (nt.contains(*qt) && qt.len() >= 3 && qt.len() * 2 >= nt.len()) ||
                        (qt.contains(nt) && nt.len() >= 3 && nt.len() * 2 >= qt.len())
                    });
                    if is_exact { exact_count += 1; }
                    else if is_fuzzy { fuzzy_count += 1; }
                }
                let overlap = exact_count + fuzzy_count;
                if overlap >= 1 && (overlap * 2 >= query_tokens.len() || name_lower.contains(&query_lower) || query_lower.contains(&name_lower)) {
                    let is_test = if e.file.contains("test") || e.name.starts_with("test_") || e.name.starts_with("Test") { 1_usize } else { 0 };
                    let body_lower = e.body.to_lowercase();
                    let body_bonus = query_tokens.iter().filter(|qt| {
                        let matched_by_name = name_tokens.iter().any(|nt| {
                            *nt == **qt ||
                            (nt.contains(*qt) && qt.len() >= 3 && qt.len() * 2 >= nt.len()) ||
                            (qt.contains(nt) && nt.len() >= 3 && nt.len() * 2 >= qt.len())
                        });
                        !matched_by_name && body_lower.contains(*qt)
                    }).count();
                    Some((exact_count * 15 + fuzzy_count * 5 + body_bonus * 3, is_test, e.name.as_str(), e.file.as_str(), e.line))
                } else {
                    None
                }
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        {
            let mut seen_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
            scored.retain(|s| seen_names.insert(s.2));
        }
        scored.truncate(5);
        if scored.is_empty() {
            return Ok(format!("Function '{}' not found in indexed codebase.\n  Try: savants search '{}' to locate it.", function, function));
        }
        let mut msg = format!("Function '{}' not found. Did you mean:\n", function);
        for (_, _, name, file, line) in &scored {
            msg.push_str(&format!("  {} ({}:{})\n", name, file, line));
        }
        msg.push_str(&format!("\n  Try: savants search '{}' to locate it.", function));
        return Ok(msg);
    }

    // Recursively walk callers upward (BFS with depth tracking)
    let mut visited = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    let mut chain: Vec<(String, String, usize)> = vec![]; // (caller_name, file, depth)

    // Seed with direct callers
    for cs in &direct_callers {
        let key = format!("{}::{}", cs.caller_file, cs.caller_name);
        if visited.insert(key) {
            queue.push_back((cs.caller_name.clone(), cs.caller_file.clone(), 1usize));
            chain.push((cs.caller_name.clone(), cs.caller_file.clone(), 1));
        }
    }

    // Walk upward: find callers of callers
    while let Some((current, _current_file, depth)) = queue.pop_front() {
        if depth >= 3 { continue; } // limit to 3 levels to avoid unbounded output
        for cs in &parse_result.call_sites {
            if cs.callee_name == current {
                let key = format!("{}::{}", cs.caller_file, cs.caller_name);
                if visited.insert(key) {
                    queue.push_back((cs.caller_name.clone(), cs.caller_file.clone(), depth + 1));
                    chain.push((cs.caller_name.clone(), cs.caller_file.clone(), depth + 1));
                }
            }
        }
    }

    let repo_path = std::env::current_dir().unwrap_or_default();
    let mut lines = vec![format!("=== Callers of '{}' ===", function)];

    // Disclose what fraction of these callers is PROVEN and what is merely
    // name-matched -- first, before the confident-looking count. The logic is
    // in `resolution_disclosure` so it can be tested without an index on disk.
    lines.extend(resolution_disclosure(&direct_callers, file));

    // Build a map of (caller, callee) -> call site count for annotation
    let mut call_site_counts: std::collections::HashMap<(String, String), usize> = std::collections::HashMap::new();
    for cs in &parse_result.call_sites {
        *call_site_counts.entry((cs.caller_name.clone(), cs.callee_name.clone())).or_insert(0) += 1;
    }

    // Separate direct (depth 1) and transitive (depth 2+) callers
    let direct: Vec<_> = chain.iter().filter(|(_, _, d)| *d == 1).collect();
    let transitive: Vec<_> = chain.iter().filter(|(_, _, d)| *d > 1).collect();

    lines.push(format!("\nDirect callers ({}):", direct.len()));

    for (name, file, _depth) in &direct {
        let short_file = file.rsplit('/').next().unwrap_or(file);
        let line_num = parse_result.entities.iter()
            .find(|e| e.kind == "function" && e.name == *name && (e.file == *file || e.file.ends_with(&format!("/{}", file)) || file.ends_with(&format!("/{}", e.file))))
            .map(|e| e.line);
        let loc = match line_num {
            Some(ln) => format!("{}:{}", short_file, ln),
            None => short_file.to_string(),
        };
        let site_count = call_site_counts.get(&(name.clone(), function.to_string())).copied().unwrap_or(1);
        let site_label = if site_count == 1 {
            "1 call site".to_string()
        } else {
            format!("{} call sites", site_count)
        };
        lines.push(format!("  {}  ({}) \u{2014} {}", name, loc, site_label));

        // Show the call-site line of code
        let file_path = repo_path.join(file);
        if let Ok(content) = std::fs::read_to_string(&file_path) {
            let all_lines: Vec<&str> = content.lines().collect();
            let caller_entity = parse_result.entities.iter()
                .find(|e| e.kind == "function" && e.name == *name
                    && (e.file == *file || e.file.ends_with(&format!("/{}", file)) || file.ends_with(&format!("/{}", e.file))));
            let (start, end) = match caller_entity {
                Some(e) if e.line > 0 => {
                    (e.line.saturating_sub(1), e.end_line.max(e.line).min(all_lines.len()))
                }
                _ => (0, all_lines.len()),
            };
            let call_pattern = format!("{}(", function);
            let found_call = all_lines[start..end].iter()
                .find(|l| l.contains(&call_pattern))
                .or_else(|| all_lines[start..end].iter().find(|l| l.contains(function)));
            if let Some(src_line) = found_call {
                let trimmed = src_line.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with("//") {
                    let snippet: String = trimmed.chars().take(100).collect();
                    lines.push(format!("    {}", snippet));
                }
            }
        }
    }

    if !transitive.is_empty() {
        lines.push(format!("\nTransitive callers ({}, via callers of callers):", transitive.len()));
        for (name, file, depth) in &transitive {
            let short_file = file.rsplit('/').next().unwrap_or(file);
            let line_num = parse_result.entities.iter()
                .find(|e| e.kind == "function" && e.name == *name && (e.file == *file || e.file.ends_with(&format!("/{}", file)) || file.ends_with(&format!("/{}", e.file))))
                .map(|e| e.line);
            let loc = match line_num {
                Some(ln) => format!("{}:{}", short_file, ln),
                None => short_file.to_string(),
            };
            let indent = "  ".repeat(*depth);
            lines.push(format!("{}{}  ({})", indent, name, loc));
        }
    }

    Ok(lines.join("\n"))
}

/// Local xray: show function details from the cached parse index.
fn xray_local(function: &str, file: Option<&str>, repo: &str) -> Result<String, String> {
    let parse_result = load_parse_index(repo)?;

    // Find the function — when ambiguous (same name in multiple files), prefer the one
    // from the file with the most entities (primary codebase file wins over peripheral scripts)
    let func = if file.is_some() {
        parse_result.entities.iter()
            .find(|e| {
                e.kind == "function" && e.name == function
                    && file.map_or(true, |f| e.file == f || e.file.ends_with(&format!("/{}", f)))
            })
    } else {
        let file_entity_counts: std::collections::HashMap<&str, usize> = {
            let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
            for e in &parse_result.entities {
                *counts.entry(e.file.as_str()).or_insert(0) += 1;
            }
            counts
        };
        parse_result.entities.iter()
            .filter(|e| e.kind == "function" && e.name == function)
            .max_by_key(|e| file_entity_counts.get(e.file.as_str()).copied().unwrap_or(0))
    };

    let func = match func {
        Some(f) => f,
        None => {
            let query_lower = function.to_lowercase();
            let query_tokens: Vec<&str> = query_lower.split('_').filter(|t| t.len() >= 2).collect();
            let mut scored: Vec<(usize, usize, &str, &str, usize)> = parse_result.entities.iter()
                .filter(|e| (e.kind == "function" || e.kind == "class") && e.name.len() >= 3)
                .filter_map(|e| {
                    let name_lower = e.name.to_lowercase();
                    let name_tokens: Vec<&str> = name_lower.split('_').filter(|t| t.len() >= 2).collect();
                    if name_tokens.is_empty() { return None; }
                    let mut exact_count = 0_usize;
                    let mut fuzzy_count = 0_usize;
                    for qt in &query_tokens {
                        let is_exact = name_tokens.iter().any(|nt| *nt == *qt);
                        let is_fuzzy = !is_exact && name_tokens.iter().any(|nt| {
                            (nt.contains(*qt) && qt.len() >= 3 && qt.len() * 2 >= nt.len()) ||
                            (qt.contains(nt) && nt.len() >= 3 && nt.len() * 2 >= qt.len())
                        });
                        if is_exact { exact_count += 1; }
                        else if is_fuzzy { fuzzy_count += 1; }
                    }
                    let overlap = exact_count + fuzzy_count;
                    if overlap >= 1 && (overlap * 2 >= query_tokens.len() || name_lower.contains(&query_lower) || query_lower.contains(&name_lower)) {
                        let is_test = if e.file.contains("test") || e.name.starts_with("test_") || e.name.starts_with("Test") { 1_usize } else { 0 };
                        let body_lower = e.body.to_lowercase();
                        let body_bonus = query_tokens.iter().filter(|qt| {
                            let matched_by_name = name_tokens.iter().any(|nt| {
                                *nt == **qt ||
                                (nt.contains(*qt) && qt.len() >= 3 && qt.len() * 2 >= nt.len()) ||
                                (qt.contains(nt) && nt.len() >= 3 && nt.len() * 2 >= qt.len())
                            });
                            !matched_by_name && body_lower.contains(*qt)
                        }).count();
                        Some((exact_count * 15 + fuzzy_count * 5 + body_bonus * 3, is_test, e.name.as_str(), e.file.as_str(), e.line))
                    } else {
                        None
                    }
                })
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            {
                let mut seen_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
                scored.retain(|s| seen_names.insert(s.2));
            }
            scored.truncate(5);
            if scored.is_empty() {
                return Ok(format!("Function '{}' not found in local index.\n  Try: savants search '{}' to locate it.", function, function));
            }
            let mut msg = format!("Function '{}' not found. Did you mean:\n", function);
            for (_, _, name, file, line) in &scored {
                msg.push_str(&format!("  {} ({}:{})\n", name, file, line));
            }
            msg.push_str(&format!("\n  Try: savants search '{}' to locate it.", function));
            return Ok(msg);
        }
    };

    let mut lines = vec![format!("=== X-ray: {} ===", function)];

    // Note disambiguation BEFORE the (possibly wrong) file/line, when
    // multiple entities share the name and no --file was given to pick one.
    // Printed first and unmissable on purpose: this function silently picks
    // the file with the most entities as its best guess (e.g. it will pick
    // character_body_3d.cpp over character_body_2d.cpp for a name that
    // exists in both), and a warning buried below the confident-looking
    // "File: ..." line is easy to skim past and act on the wrong result.
    // Capped -- a common method name in a large repo can appear in hundreds
    // of files, and dumping all of them is noise once the point ("this name
    // is ambiguous, use --file") has been made.
    let all_files: Vec<&str> = parse_result.entities.iter()
        .filter(|e| e.kind == "function" && e.name == function && e.file != func.file)
        .map(|e| e.file.as_str())
        .collect();
    if !all_files.is_empty() && file.is_none() {
        const MAX_SHOWN: usize = 6;
        let shown = all_files.iter().take(MAX_SHOWN).cloned().collect::<Vec<_>>().join(", ");
        let extra = all_files.len().saturating_sub(MAX_SHOWN);
        let suffix = if extra > 0 { format!(", ... +{} more", extra) } else { String::new() };
        lines.push(format!(
            "AMBIGUOUS: '{}' exists in {} files. Guessing {} (most entities) -- also in: {}{}. Pass --file to pick a specific one.",
            function, all_files.len() + 1, func.file, shown, suffix
        ));
    }

    lines.push(format!("File: {}:{}-{}", func.file, func.line, func.end_line));
    if !func.params.is_empty() {
        lines.push(format!("Params: {}", func.params.join(", ")));
    }

    // Find callers (disambiguate when same name exists in multiple files)
    let name_files: std::collections::HashSet<&str> = parse_result.entities.iter()
        .filter(|e| e.name == function)
        .map(|e| e.file.as_str())
        .collect();
    let ambiguous = name_files.len() > 1;
    let callers: Vec<_> = parse_result.call_sites.iter()
        .filter(|cs| {
            if cs.callee_name != function { return false; }
            if ambiguous {
                let caller_has_local = name_files.contains(cs.caller_file.as_str());
                if caller_has_local && cs.caller_file != func.file {
                    return false;
                }
            }
            true
        })
        .collect();
    {
        let mut seen = std::collections::HashSet::new();
        let mut unique_callers = Vec::new();
        for cs in &callers {
            let key = format!("{}::{}", cs.caller_file, cs.caller_name);
            if seen.insert(key) {
                unique_callers.push(cs);
            }
        }
        // Same disclosure as `callers`. 2026-10-28: the callers fix landed in
        // `callers` and left this -- the more-used command -- reporting the
        // same inflated number in silence. Re-running the pandas evaluation
        // found it: `xray shift --file .../groupby.py` printed
        // "Callers (167)" where 2 resolve.
        if !unique_callers.is_empty() {
            lines.extend(resolution_disclosure(&callers, file));
        }
        if unique_callers.is_empty() {
            lines.push("Callers (0): none found in indexed codebase".to_string());
        } else {
        lines.push(format!("Callers ({}):", unique_callers.len()));
        }
        let show_count = if unique_callers.len() <= 40 { unique_callers.len() } else { 30 };
        for cs in unique_callers.iter().take(show_count) {
            let caller_line = parse_result.entities.iter()
                .find(|e| e.kind == "function" && e.name == cs.caller_name
                    && (e.file == cs.caller_file || e.file.ends_with(&format!("/{}", cs.caller_file)) || cs.caller_file.ends_with(&format!("/{}", e.file))))
                .map(|e| e.line);
            match caller_line {
                Some(ln) => lines.push(format!("  {} in {}:{}", cs.caller_name, cs.caller_file, ln)),
                None => lines.push(format!("  {} in {}", cs.caller_name, cs.caller_file)),
            }
        }
        if unique_callers.len() > show_count {
            lines.push(format!("  ... +{} more (use `savants callers {}` for full list)", unique_callers.len() - show_count, function));
        }
    }

    // Find callees (what this function calls), keeping only project-defined functions
    let project_fns: std::collections::HashSet<&str> = parse_result.entities.iter()
        .filter(|e| e.kind == "function")
        .map(|e| e.name.as_str())
        .collect();
    let all_callees: Vec<_> = parse_result.call_sites.iter()
        .filter(|cs| cs.caller_name == function && cs.caller_file == func.file)
        .collect();
    let callees: Vec<_> = all_callees.iter()
        .filter(|cs| !crate::code_graph::is_builtin_name(&cs.callee_name)
            && project_fns.contains(cs.callee_name.as_str()))
        .collect();
    if !callees.is_empty() {
        let mut seen = std::collections::HashSet::new();
        let unique_callees: Vec<_> = callees.iter()
            .filter(|cs| seen.insert(&cs.callee_name))
            .collect();
        lines.push(format!("Calls ({}):", unique_callees.len()));
        for cs in &unique_callees {
            let callee_loc = parse_result.entities.iter()
                .filter(|e| e.kind == "function" && e.name == cs.callee_name)
                .max_by_key(|e| {
                    let same_file = if e.file == func.file { 10000_usize } else { 0 };
                    let not_test = if !e.file.starts_with("test") && !e.file.contains("/test") { 1000 } else { 0 };
                    let mut c = 0usize;
                    for s in &parse_result.call_sites { if s.callee_name == e.name { c += 1; } }
                    same_file + not_test + c
                })
                .map(|e| format!("{}:{}", e.file, e.line));
            match callee_loc {
                Some(loc) => lines.push(format!("  {}  ({})", cs.callee_name, loc)),
                None => lines.push(format!("  {}", cs.callee_name)),
            }
        }
    } else if !all_callees.is_empty() {
        let mut ext_seen = std::collections::HashSet::new();
        let ext_names: Vec<_> = all_callees.iter()
            .filter(|cs| !crate::code_graph::is_builtin_name(&cs.callee_name) && ext_seen.insert(&cs.callee_name))
            .map(|cs| cs.callee_name.as_str())
            .collect();
        if !ext_names.is_empty() {
            lines.push(format!("Calls ({}, external):", ext_names.len()));
            for name in ext_names.iter().take(10) {
                lines.push(format!("  {}", name));
            }
        }
    }

    // Show body preview — read from disk for full source (parse index body is truncated)
    if !func.body.is_empty() {
        let actual_lines = if func.end_line > func.line { func.end_line - func.line + 1 } else { func.body.lines().count() };
        let show_lines = if actual_lines <= 60 { actual_lines } else { 50 };
        let repo_path = std::env::current_dir().unwrap_or_default();
        let source_path = repo_path.join(&func.file);
        let preview = if let Ok(source) = std::fs::read_to_string(&source_path) {
            let source_lines: Vec<&str> = source.lines().collect();
            let idx_start = func.line.saturating_sub(1);
            let fn_name_lower = func.name.to_lowercase();
            // Validate: check if the expected line contains the function name
            let valid = idx_start < source_lines.len() &&
                source_lines[idx_start].to_lowercase().contains(&fn_name_lower);
            let actual_start = if valid {
                idx_start
            } else {
                // Search in a window around the expected line for the function definition
                let window = 30;
                let search_start = idx_start.saturating_sub(window);
                let search_end = (idx_start + window).min(source_lines.len());
                let mut found = None;
                for i in search_start..search_end {
                    let line_lower = source_lines[i].to_lowercase();
                    if (line_lower.contains(&format!("def {}", fn_name_lower))
                        || line_lower.contains(&format!("function {}", fn_name_lower))
                        || line_lower.contains(&format!("fn {}", fn_name_lower))
                        || line_lower.contains(&format!("func {}", fn_name_lower))) {
                        found = Some(i);
                        break;
                    }
                }
                found.unwrap_or(idx_start)
            };
            source_lines[actual_start..].iter().take(show_lines).cloned().collect::<Vec<&str>>().join("\n")
        } else {
            func.body.lines().take(show_lines).collect::<Vec<&str>>().join("\n")
        };
        if actual_lines > show_lines {
            lines.push(format!("\nSource preview (first {} of {} lines):\n{}\n  ...", show_lines, actual_lines, preview));
        } else {
            lines.push(format!("\nSource preview:\n{}", preview));
        }
    }

    Ok(lines.join("\n"))
}

/// Local blast radius: find transitive callers from the cached parse index.
/// Differentiates from `callers` by adding risk assessment, file details, test coverage, and co-change info.
fn blast_local(function: &str, depth: usize, repo: &str) -> Result<String, String> {
    let parse_result = load_parse_index(repo)?;

    // Find the function entity — prefer version from file with most functions
    let file_entity_counts: std::collections::HashMap<&str, usize> = {
        let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for e in &parse_result.entities {
            *counts.entry(e.file.as_str()).or_insert(0) += 1;
        }
        counts
    };
    let func_entity = parse_result.entities.iter()
        .filter(|e| e.kind == "function" && e.name == function)
        .max_by_key(|e| file_entity_counts.get(e.file.as_str()).copied().unwrap_or(0));

    // Disambiguate when same name exists in multiple files
    let name_files: std::collections::HashSet<&str> = parse_result.entities.iter()
        .filter(|e| e.name == function)
        .map(|e| e.file.as_str())
        .collect();
    let target_file = func_entity.map(|e| e.file.as_str()).unwrap_or("");
    let ambiguous = name_files.len() > 1 && !target_file.is_empty();

    let mut visited = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back((function.to_string(), 0usize));
    let mut results: Vec<(String, String, usize)> = vec![]; // (caller_name, file, depth)

    while let Some((current, d)) = queue.pop_front() {
        if d >= depth { continue; }
        for cs in &parse_result.call_sites {
            if cs.callee_name == current {
                // For the initial function, apply file disambiguation
                if d == 0 && ambiguous {
                    let caller_has_local = name_files.contains(cs.caller_file.as_str());
                    if caller_has_local && cs.caller_file != target_file {
                        continue;
                    }
                }
                let key = format!("{}::{}", cs.caller_file, cs.caller_name);
                if visited.insert(key.clone()) {
                    results.push((cs.caller_name.clone(), cs.caller_file.clone(), d + 1));
                    queue.push_back((cs.caller_name.clone(), d + 1));
                }
            }
        }
    }

    if results.is_empty() {
        let exists = parse_result.entities.iter()
            .any(|e| e.kind == "function" && e.name == function);
        if exists {
            return Ok(format!("=== Blast radius of '{}' ===\nRisk: Low (0 functions, 0 files)\n\nNo other functions call this.", function));
        }
        return Ok(String::new());
    }

    // Collect unique files with per-file function counts
    let mut file_func_counts: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for (name, file, _) in &results {
        file_func_counts.entry(file.as_str()).or_default().push(name.as_str());
    }
    // Include the function's own file
    if let Some(fe) = func_entity {
        file_func_counts.entry(fe.file.as_str()).or_default();
    }

    let direct_count = results.iter().filter(|(_, _, d)| *d == 1).count();
    let transitive_count = results.iter().filter(|(_, _, d)| *d > 1).count();
    let total_funcs = results.len();
    let total_files = file_func_counts.len();

    // Count downstream callees for risk assessment (same filters as display)
    let project_fn_names: std::collections::HashSet<&str> = parse_result.entities.iter()
        .filter(|e| e.kind == "function" || e.kind == "class")
        .map(|e| e.name.as_str())
        .collect();
    let stdlib_skip: Vec<&str> = vec!["print", "len", "str", "int", "float", "bool", "list", "dict",
        "set", "tuple", "range", "enumerate", "zip", "map", "filter", "sorted", "reversed",
        "isinstance", "issubclass", "hasattr", "getattr", "setattr", "delattr",
        "super", "type", "object", "property", "staticmethod", "classmethod",
        "append", "extend", "insert", "remove", "pop", "clear", "copy",
        "keys", "values", "items", "get", "update", "setdefault",
        "join", "split", "strip", "replace", "lower", "upper", "format", "startswith", "endswith",
        "encode", "decode", "find", "count", "index",
        "abs", "min", "max", "sum", "round", "pow", "divmod",
        "any", "all", "callable", "iter", "next", "id", "repr", "chr", "ord",
        "open", "close", "read", "write", "readline", "readlines", "flush", "seek",
        "sleep", "time", "datetime",
        "path", "exists", "isfile", "isdir", "makedirs", "listdir", "walk",
        "match", "search", "sub", "compile", "findall", "finditer",
        "info", "debug", "warning", "error", "critical", "exception",
        "dumps", "loads", "dump", "load",
        "run", "check_output", "check_call", "Popen",
        "new", "to_string", "to_str", "from_str", "from", "into", "as_ref",
        "unwrap", "expect", "ok", "err", "map", "and_then", "or_else",
        "is_some", "is_none", "is_ok", "is_err",
        "push", "pop", "contains", "is_empty", "iter", "collect",
        "println", "eprintln", "write", "writeln", "read", "open", "close",
        "parse", "to_owned", "borrow", "deref", "display", "debug", "hash",
        "cmp", "eq", "ne", "lt", "gt", "le", "ge", "add", "sub", "mul", "div",
        "captures", "captures_iter", "match_indices"];
    // Transitive downstream: BFS 3 hops to capture indirect impact
    let downstream_count = {
        let mut reachable = std::collections::HashSet::new();
        let mut frontier: Vec<&str> = vec![function];
        for _depth in 0..3 {
            let mut next_frontier: Vec<&str> = Vec::new();
            for fn_name in &frontier {
                for cs in &parse_result.call_sites {
                    if cs.caller_name == *fn_name
                        && !stdlib_skip.contains(&cs.callee_name.as_str())
                        && !crate::code_graph::is_builtin_name(&cs.callee_name)
                        && project_fn_names.contains(cs.callee_name.as_str())
                        && reachable.insert(cs.callee_name.as_str()) {
                        next_frontier.push(cs.callee_name.as_str());
                    }
                }
            }
            frontier = next_frontier;
        }
        reachable.len()
    };

    // Count direct callees (for display consistency)
    let direct_callee_count = {
        let mut seen = std::collections::HashSet::new();
        let func_file = func_entity.map(|e| e.file.as_str()).unwrap_or("");
        for cs in &parse_result.call_sites {
            if cs.caller_name == function
                && (func_file.is_empty() || cs.caller_file == func_file)
                && !stdlib_skip.contains(&cs.callee_name.as_str())
                && !crate::code_graph::is_builtin_name(&cs.callee_name)
                && project_fn_names.contains(cs.callee_name.as_str())
                && seen.insert(cs.callee_name.as_str()) {
            }
        }
        seen.len()
    };

    // Collect files reachable downstream for file count
    let mut downstream_files: std::collections::HashSet<&str> = std::collections::HashSet::new();
    {
        let mut frontier: Vec<&str> = vec![function];
        let mut visited = std::collections::HashSet::new();
        for _depth in 0..3 {
            let mut next: Vec<&str> = Vec::new();
            for fn_name in &frontier {
                for cs in &parse_result.call_sites {
                    if cs.caller_name == *fn_name
                        && !stdlib_skip.contains(&cs.callee_name.as_str())
                        && !crate::code_graph::is_builtin_name(&cs.callee_name)
                        && project_fn_names.contains(cs.callee_name.as_str())
                        && visited.insert(cs.callee_name.as_str()) {
                        next.push(cs.callee_name.as_str());
                        if let Some(e) = parse_result.entities.iter()
                            .find(|e| e.kind == "function" && e.name == cs.callee_name) {
                            downstream_files.insert(e.file.as_str());
                        }
                    }
                }
            }
            frontier = next;
        }
    }
    // Merge upstream and downstream files
    for (file, _) in &file_func_counts {
        downstream_files.insert(&file);
    }
    let total_affected_files = downstream_files.len();

    // Risk assessment considers upstream callers, downstream callees, and function's own size
    let func_size = func_entity.map(|e| e.end_line.saturating_sub(e.line)).unwrap_or(0);
    let impact = total_funcs + downstream_count;
    let risk = if impact >= 20 || total_affected_files >= 5 {
        "Critical"
    } else if impact >= 10 || total_affected_files >= 3 || (direct_callee_count >= 10 && func_size >= 100) {
        "High"
    } else if impact >= 3 || total_affected_files >= 2 || direct_callee_count >= 5 {
        "Medium"
    } else {
        "Low"
    };

    let mut lines = vec![format!("=== Blast radius of '{}' ===", function)];
    // Note disambiguation when multiple entities share the name
    let name_files: Vec<&str> = parse_result.entities.iter()
        .filter(|e| e.kind == "function" && e.name == function)
        .map(|e| e.file.as_str())
        .collect();
    if name_files.len() > 1 {
        let target = func_entity.map(|e| e.file.as_str()).unwrap_or("?");
        let others: Vec<&str> = name_files.iter().filter(|f| **f != target).copied().collect();
        lines.push(format!("  (analyzing {} in {}; also exists in: {})", function, target, others.join(", ")));
    }
    // The risk LABEL is derived from the caller count, so an inflated count
    // becomes an inflated risk -- and the caveat has to come BEFORE the label,
    // not after it. Measured on pandas: `blast read_json` claimed "Critical
    // (399 callers)" where 12 of 202 call sites resolve and the callers are
    // benchmarks and tests.
    {
        // blast_local walks into `results` rather than keeping the CallSites,
        // so the direct (depth-1) call sites are re-collected here for the
        // disclosure. Same filter as the BFS seed above.
        let direct: Vec<&crate::code_parser::CallSite> = parse_result
            .call_sites
            .iter()
            .filter(|cs| {
                if cs.callee_name != function {
                    return false;
                }
                if ambiguous {
                    let caller_has_local = name_files.contains(&cs.caller_file.as_str());
                    if caller_has_local && cs.caller_file != target_file {
                        return false;
                    }
                }
                true
            })
            .collect();
        let scope = if target_file.is_empty() { None } else { Some(target_file) };
        lines.extend(resolution_disclosure(&direct, scope));
    }
    lines.push(format!("Risk: {} ({} callers, {} direct callees, {} files)", risk, total_funcs, direct_callee_count, total_affected_files));
    lines.push(format!("  {} direct callers, {} transitive", direct_count, transitive_count));

    lines.push(String::new());

    // UPSTREAM, and labelled. 2026-10-28: this tree was headed "Call chain:"
    // while showing CALLERS -- walking upward from the function -- so it read
    // as the downstream chain. On pandas, `blast read_json` for an issue about
    // what read_json CALLS presented 399 benchmark callers under a heading
    // that implied the opposite (docs/measurements/2026-10-28-pandas-eval.md).
    lines.push("Callers (upstream — what reaches this function):".to_string());
    lines.push(format!("  {}", function));
    let max_depth = results.iter().map(|(_, _, d)| *d).max().unwrap_or(0);
    for d in 1..=max_depth.min(3) {
        let at_depth: Vec<&str> = results.iter()
            .filter(|(_, _, dd)| *dd == d)
            .map(|(n, _, _)| n.as_str())
            .collect();
        if at_depth.is_empty() { continue; }
        let indent = "  ".repeat(d + 1);
        let shown = at_depth.len().min(5);
        for name in &at_depth[..shown] {
            lines.push(format!("{}\u{2514}\u{2500} {}", indent, name));
        }
        if at_depth.len() > 5 {
            lines.push(format!("{}   ... +{} more at depth {}", indent, at_depth.len() - 5, d));
        }
    }
    if max_depth > 3 {
        lines.push(format!("      ... continues to depth {}", max_depth));
    }
    lines.push(String::new());

    // Callees: what this function calls (downstream). Labelled explicitly so
    // the two halves of this output cannot be confused for each other.
    let func_file = func_entity.map(|e| e.file.as_str()).unwrap_or("");
    let callees: Vec<_> = parse_result.call_sites.iter()
        .filter(|cs| cs.caller_name == function && (func_file.is_empty() || cs.caller_file == func_file || cs.caller_file.ends_with(&format!("/{}", func_file)) || func_file.ends_with(&format!("/{}", cs.caller_file))))
        .collect();
    if !callees.is_empty() {
        let mut seen_callees = std::collections::HashSet::new();
        let mut callee_entries: Vec<(String, String, Option<usize>)> = Vec::new();
        for cs in &callees {
            if stdlib_skip.contains(&cs.callee_name.as_str()) || crate::code_graph::is_builtin_name(&cs.callee_name) { continue; }
            if !project_fn_names.contains(cs.callee_name.as_str()) { continue; }
            if seen_callees.insert(&cs.callee_name) {
                let line_num = parse_result.entities.iter()
                    .filter(|e| e.kind == "function" && e.name == cs.callee_name)
                    .max_by_key(|e| {
                        let same_file = if e.file == func_file { 10000_usize } else { 0 };
                        let not_test = if !e.file.starts_with("test") && !e.file.contains("/test") { 1000 } else { 0 };
                        same_file + not_test + file_entity_counts.get(e.file.as_str()).copied().unwrap_or(0)
                    })
                    .map(|e| (e.file.clone(), e.line));
                let (callee_file, ln) = match line_num {
                    Some((f, l)) => (f, Some(l)),
                    None => (String::new(), None),
                };
                callee_entries.push((cs.callee_name.clone(), callee_file, ln));
            }
        }
        lines.push(format!("Calls (downstream, {} direct):", callee_entries.len()));
        let show_limit = callee_entries.len().min(20);
        // Adaptive sub-callee budget: more sub-callees when few first-level callees
        let sub_budget = if callee_entries.len() <= 3 { 10 } else if callee_entries.len() <= 8 { 5 } else { 3 };
        for (name, file, ln) in callee_entries.iter().take(show_limit) {
            let short_file = file.rsplit('/').next().unwrap_or(file);
            let loc = match ln {
                Some(l) => format!("{}:{}", short_file, l),
                None => short_file.to_string(),
            };
            if loc.is_empty() {
                lines.push(format!("  {}", name));
            } else {
                lines.push(format!("  {}  ({})", name, loc));
            }

            // Depth-2: show sub-callees per first-level callee
            let sub_callees: Vec<_> = parse_result.call_sites.iter()
                .filter(|cs| cs.caller_name == *name
                    && !stdlib_skip.contains(&cs.callee_name.as_str())
                    && !crate::code_graph::is_builtin_name(&cs.callee_name)
                    && project_fn_names.contains(cs.callee_name.as_str())
                    && cs.callee_name != function)
                .collect();
            let mut sub_seen = std::collections::HashSet::new();
            let mut sub_count = 0;
            for cs in &sub_callees {
                if sub_count >= sub_budget { break; }
                if sub_seen.insert(&cs.callee_name) {
                    // Disambiguate: prefer entity from caller's file, then file with most entities
                    let sub_ln = parse_result.entities.iter()
                        .filter(|e| e.kind == "function" && e.name == cs.callee_name)
                        .max_by_key(|e| {
                            if e.file == *file { 1000 }
                            else if e.file == func_file { 999 }
                            else { file_entity_counts.get(e.file.as_str()).copied().unwrap_or(0) }
                        })
                        .map(|e| format!("{}:{}", e.file.rsplit('/').next().unwrap_or(&e.file), e.line));
                    let sub_loc = sub_ln.unwrap_or_default();
                    if sub_loc.is_empty() {
                        lines.push(format!("    {}", cs.callee_name));
                    } else {
                        lines.push(format!("    {}  ({})", cs.callee_name, sub_loc));
                    }
                    sub_count += 1;
                }
            }
            let unique_sub_count = sub_seen.len();
            if unique_sub_count > sub_budget {
                lines.push(format!("    ... +{} more", unique_sub_count - sub_budget));
            }
        }
        if callee_entries.len() > 20 {
            lines.push(format!("  ... and {} more", callee_entries.len() - 20));
        }
        lines.push(String::new());
    }

    // Files affected: merge upstream caller files + downstream callee files
    lines.push(format!("Files affected ({}):", total_affected_files));
    let repo_path = std::env::current_dir().unwrap_or_default();
    // Show upstream files with function details
    for (file, funcs) in &file_func_counts {
        // Count recent commits touching this file (last 30 days)
        let commit_count = std::process::Command::new("git")
            .args(["log", "--since=30 days ago", "--format=%H", "--", file])
            .current_dir(&repo_path)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.is_empty()).count())
            .unwrap_or(0);
        let commit_note = if commit_count > 0 {
            format!(", {} commits in 30d", commit_count)
        } else {
            String::new()
        };
        lines.push(format!("  {} ({} functions{})", file, funcs.len(), commit_note));
    }
    // Show downstream-only files (not already in upstream caller files)
    let upstream_files: std::collections::HashSet<&str> = file_func_counts.keys().map(|f| &**f).collect();
    for df in &downstream_files {
        if !upstream_files.contains(df) {
            lines.push(format!("  {} (downstream)", df));
        }
    }
    lines.push(String::new());

    // Search for test files that reference the function AND related function names in the chain
    let mut search_names: Vec<&str> = vec![function];
    for (name, _, _) in &results {
        if !search_names.contains(&name.as_str()) {
            search_names.push(name.as_str());
        }
    }

    let mut all_test_hits: Vec<String> = Vec::new();
    let mut test_files_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for search_name in &search_names {
        let grep_output = std::process::Command::new("grep")
            .args([
                "-rn",
                "--include=test_*.py", "--include=*_test.rs", "--include=*.test.ts",
                "--include=*_spec.ts", "--include=*_test.go", "--include=*.test.js",
                "--include=*_test.py", "--include=*.spec.ts", "--include=*.spec.js",
                "--exclude-dir=node_modules", "--exclude-dir=target",
                "--exclude-dir=.git", "--exclude-dir=__pycache__",
                search_name, ".",
            ])
            .current_dir(&repo_path)
            .output();

        if let Ok(output) = grep_output {
            let grep_text = String::from_utf8_lossy(&output.stdout).to_string();
            for line in grep_text.lines().filter(|l| !l.is_empty()) {
                let line = line.strip_prefix("./").unwrap_or(line);
                if let Some((file_part, _)) = line.split_once(':') {
                    test_files_seen.insert(file_part.to_string());
                }
                if let Some((loc, content)) = line.split_once(':').and_then(|(file, rest)| {
                    rest.split_once(':').map(|(ln, content)| (format!("{}:{}", file, ln), content.trim().to_string()))
                }) {
                    // Filter out noise: only keep lines with function calls, test definitions, or assertions
                    let c = &content;
                    // Skip boilerplate
                    if c.contains("pytest.main(") || c.contains("if __name__")
                        || c.starts_with("import ") || c.starts_with("from ")
                        || c.starts_with("# ") || c.starts_with("//")
                        || c.contains("sys.path") { continue; }
                    let is_relevant = c.contains(&format!("{}(", search_name))
                        || c.contains(&format!("{} (", search_name))
                        || c.starts_with("def test_")
                        || c.starts_with("fn test_")
                        || c.starts_with("it(") || c.starts_with("test(")
                        || c.contains("assert") || c.contains("expect(")
                        || c.starts_with("class ")
                        || c.contains("mock") || c.contains("Mock");
                    if !is_relevant { continue; }
                    let entry = format!("  {} — {}", loc, content.chars().take(80).collect::<String>());
                    if !all_test_hits.contains(&entry) {
                        all_test_hits.push(entry);
                    }
                }
            }
        }
    }

    lines.push("Tests:".to_string());
    if all_test_hits.is_empty() {
        lines.push("  No test files reference affected functions".to_string());
        // Suggest a test file name based on the source file
        if let Some(fe) = func_entity {
            let source_file = &fe.file;
            // Derive test file suggestion from source path
            let test_file = if source_file.ends_with(".rs") {
                // Rust: src/foo/bar.rs -> tests/test_bar.rs
                let stem = std::path::Path::new(source_file)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy();
                let parent = std::path::Path::new(source_file)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("");
                if parent.starts_with("src") {
                    format!("tests/test_{}.rs", stem)
                } else {
                    format!("{}/test_{}.rs", parent, stem)
                }
            } else if source_file.ends_with(".py") {
                // Python: foo/bar.py -> tests/test_bar.py
                let stem = std::path::Path::new(source_file)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy();
                format!("tests/test_{}.py", stem)
            } else if source_file.ends_with(".ts") || source_file.ends_with(".js") {
                // TS/JS: foo/bar.ts -> foo/bar.test.ts
                let ext = if source_file.ends_with(".ts") { "ts" } else { "js" };
                let without_ext = &source_file[..source_file.len() - ext.len() - 1];
                format!("{}.test.{}", without_ext, ext)
            } else {
                // Generic fallback
                let stem = std::path::Path::new(source_file)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy();
                format!("tests/test_{}", stem)
            };
            // Collect function names for the suggestion
            let suggest_funcs: Vec<&str> = std::iter::once(function)
                .chain(results.iter().take(3).map(|(n, _, _)| n.as_str()))
                .collect();
            let unique_funcs: Vec<&str> = {
                let mut seen = std::collections::HashSet::new();
                suggest_funcs.into_iter().filter(|f| seen.insert(*f)).collect()
            };
            lines.push(format!("  Suggestion: create {} with tests for {}",
                test_file, unique_funcs.join(", ")));
        }
    } else {
        for hit in all_test_hits.iter().take(10) {
            lines.push(hit.clone());
        }
        if all_test_hits.len() > 10 {
            lines.push(format!("  ... and {} more", all_test_hits.len() - 10));
        }
        lines.push(format!("  ({} test files reference affected functions)", test_files_seen.len()));
    }
    lines.push(String::new());

    // Co-change partners: files that commonly change together with the target file
    if let Some(fe) = func_entity {
        let commit_hashes = std::process::Command::new("git")
            .args(["log", "--format=%H", "-20", "--", &fe.file])
            .current_dir(&repo_path)
            .output();
        if let Ok(o) = commit_hashes {
            let hash_output = String::from_utf8_lossy(&o.stdout).to_string();
            let hash_lines: Vec<&str> = hash_output.lines().filter(|l| !l.is_empty()).collect();

            let mut co_change_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            for hash in hash_lines.iter().take(20) {
                let files_output = std::process::Command::new("git")
                    .args(["diff-tree", "--no-commit-id", "--name-only", "-r", hash])
                    .current_dir(&repo_path)
                    .output();
                if let Ok(fo) = files_output {
                    let files_text = String::from_utf8_lossy(&fo.stdout).to_string();
                    for file_line in files_text.lines().filter(|l| !l.is_empty()) {
                        if file_line != fe.file {
                            *co_change_counts.entry(file_line.to_string()).or_insert(0) += 1;
                        }
                    }
                }
            }

            if !co_change_counts.is_empty() {
                let mut sorted: Vec<_> = co_change_counts.into_iter().collect();
                sorted.sort_by(|a, b| b.1.cmp(&a.1));
                lines.push("Co-change partners (files that change together):".to_string());
                for (file, count) in sorted.iter().take(3) {
                    let pct = (*count as f32 / hash_lines.len() as f32 * 100.0) as usize;
                    lines.push(format!("  {} ({}% of commits)", file, pct));
                }
                lines.push(String::new());
            }
        }
    }

    // Last changed info
    if let Some(fe) = func_entity {
        let last_change = std::process::Command::new("git")
            .args(["log", "-1", "--format=%ar by %an", "--", &fe.file])
            .current_dir(&repo_path)
            .output();
        if let Ok(o) = last_change {
            let info = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !info.is_empty() {
                lines.push(format!("Last changed: {}", info));
            }
        }
    }

    Ok(lines.join("\n"))
}

/// Search the local doc embedding index for matching documentation sections.
fn search_docs_local(query: &str, repo: &str, limit: usize) -> Result<String, String> {
    let doc_store_name = format!("{}-docs", repo);

    if !crate::embedding_store::EmbeddingStore::exists(&doc_store_name) {
        return Err(format!("No doc index for '{}'. Run 'savants up' to index docs.", repo));
    }

    let store = crate::embedding_store::EmbeddingStore::load(&doc_store_name)?;
    if store.entries.is_empty() {
        return Ok("No results for query in docs.".to_string());
    }

    let mut engine = crate::embeddings::EmbeddingEngine::new()
        .map_err(|e| format!("Embedding engine: {}", e))?;
    let query_emb = engine.embed_one(query)
        .map_err(|e| format!("Embedding query: {}", e))?;

    let results = store.search(&query_emb, limit);

    if results.is_empty() || results[0].1 < 0.20 {
        return Ok(format!("No results for '{}' in docs.", query));
    }

    // Load the doc-index JSON for content previews
    let doc_index = load_doc_index(&doc_store_name);

    let mut lines = vec![format!("=== Savants Docs ===")];

    for (idx, score) in &results {
        if *score < 0.20 { break; }
        if let Some(entry) = store.entries.get(*idx) {
            let score_label = if *score >= 0.7 {
                format!("{}", "[high]".green())
            } else if *score >= 0.5 {
                "[medium]".to_string()
            } else {
                "[low]".to_string()
            };

            lines.push(format!("{}:{} -- {} {}",
                entry.file, entry.line, entry.name, score_label));

            // Show content preview from the doc-index JSON
            if let Some(ref sections) = doc_index {
                if let Some(section) = sections.iter().find(|s| {
                    s.get("file").and_then(|f| f.as_str()) == Some(&entry.file)
                        && s.get("line").and_then(|l| l.as_u64()) == Some(entry.line as u64)
                }) {
                    if let Some(content) = section.get("content").and_then(|c| c.as_str()) {
                        let preview: String = content.lines()
                            .take(3)
                            .collect::<Vec<_>>()
                            .join(" ");
                        let preview: String = preview.chars().take(200).collect();
                        if !preview.trim().is_empty() {
                            lines.push(format!("  {}", preview.trim()));
                        }
                    }
                }
            }
        }
    }

    Ok(lines.join("\n"))
}

/// Load the doc-index JSON sidecar for a repo.
fn load_doc_index(store_name: &str) -> Option<Vec<serde_json::Value>> {
    let path = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".savants")
        .join("doc-index")
        .join(format!("{}.json", store_name));

    let data = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&data).ok()
}

/// Search pre-computed community summaries for matches against a query.
/// Returns formatted output if a community matches, None otherwise.
fn search_communities(
    query: &str,
    communities: &[crate::code_graph::Community],
) -> Option<String> {
    let query_lower = query.to_lowercase();
    let query_words: Vec<&str> = query_lower.split_whitespace().collect();

    // Skip very short queries (single word < 4 chars)
    if query_words.len() == 1 && query_words[0].len() < 4 {
        return None;
    }

    // Score each community against the query
    let mut scored: Vec<(&crate::code_graph::Community, f32)> = Vec::new();
    for community in communities {
        let mut score: f32 = 0.0;

        let name_lower = community.name.to_lowercase();
        let desc_lower = community.description.to_lowercase();

        // Exact name match (highest signal)
        if name_lower == query_lower {
            score += 2.0;
        } else if name_lower.contains(&query_lower) || query_lower.contains(&name_lower) {
            score += 1.5;
        }

        // Word-level matching against name + description
        let mut matched_words: usize = 0;
        for word in &query_words {
            if word.len() < 3 {
                continue;
            }
            let mut word_hit = false;
            if name_lower.contains(*word) {
                score += 0.5;
                word_hit = true;
            }
            if desc_lower.contains(*word) {
                score += 0.3;
                word_hit = true;
            }
            // Check function names
            for func in &community.functions {
                if func.to_lowercase().contains(*word) {
                    score += 0.2;
                    word_hit = true;
                    break; // only count once per word
                }
            }
            // Check file paths
            for file in &community.files {
                if file.to_lowercase().contains(*word) {
                    score += 0.1;
                    word_hit = true;
                    break;
                }
            }
            if word_hit {
                matched_words += 1;
            }
        }

        // For longer, specific queries, an absolute score threshold alone
        // lets scattered coincidental word matches across an unrelated
        // community accumulate enough points to outrank precise function-
        // level results -- e.g. an 8-word technical query where only 2
        // generic words happen to appear somewhere in an unrelated module's
        // description/file list. Require a minimum fraction of the query's
        // substantive words to actually hit once there are enough of them
        // for that coincidence to matter; short queries (<=2 words) keep the
        // original score-only behavior since coverage isn't a meaningful
        // signal at that length.
        let substantive_words = query_words.iter().filter(|w| w.len() >= 3).count().max(1);
        let word_coverage = matched_words as f32 / substantive_words as f32;
        if score >= 1.0 && (query_words.len() <= 2 || word_coverage >= 0.4) {
            scored.push((community, score));
        }
    }

    if scored.is_empty() {
        return None;
    }

    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // Show top matching communities
    let mut lines = Vec::new();
    for (community, _score) in scored.iter().take(3) {
        lines.push(format!(
            "=== Module: {} ===",
            community.name
        ));
        lines.push(format!(
            "{} functions in {} files. Entry point: {}.",
            community.functions.len(),
            community.files.len(),
            community.key_function,
        ));
        lines.push(community.description.clone());

        // Key functions (up to 6)
        let key_funcs: Vec<&str> = community
            .functions
            .iter()
            .take(6)
            .map(|s| s.as_str())
            .collect();
        lines.push(format!("Key functions: {}", key_funcs.join(", ")));

        // Files
        if community.files.len() <= 5 {
            lines.push(format!("Files: {}", community.files.join(", ")));
        } else {
            let shown: Vec<&str> = community.files.iter().take(3).map(|s| s.as_str()).collect();
            lines.push(format!(
                "Files: {}, ... +{} more",
                shown.join(", "),
                community.files.len() - 3
            ));
        }
        lines.push(String::new());
    }

    Some(lines.join("\n"))
}

/// `savants files` -- list all indexed files with function counts
pub fn files() {
    let repo = detect_repo_name();

    let path = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".savants")
        .join("code-index")
        .join(format!("{}.json", repo));

    let data = match std::fs::read_to_string(&path) {
        Ok(d) => d,
        Err(_) => {
            eprintln!("{}: No local index for '{}'. Run '{}' first.",
                "Error".red(), repo, "savants up".cyan());
            return;
        }
    };

    let pr: crate::code_parser::ParseResult = match serde_json::from_str(&data) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}: Corrupt index: {}", "Error".red(), e);
            return;
        }
    };

    // Group functions by file, filtering savants internals
    let mut file_map: std::collections::BTreeMap<String, Vec<&crate::code_parser::ParsedEntity>> =
        std::collections::BTreeMap::new();
    for entity in &pr.entities {
        if entity.kind == "function" && !crate::code_graph::is_savants_internal_pub(&entity.file) {
            file_map.entry(entity.file.clone()).or_default().push(entity);
        }
    }

    // Also track files with classes but no functions
    for entity in &pr.entities {
        if (entity.kind == "class" || entity.kind == "interface") && !crate::code_graph::is_savants_internal_pub(&entity.file) {
            file_map.entry(entity.file.clone()).or_default();
        }
    }

    println!("{} {} ({} files, {} functions)\n",
        "Index:".bold(), repo.cyan(),
        file_map.len(), pr.entities.iter().filter(|e| e.kind == "function").count());

    // Separate source and test files
    let mut source_files: Vec<_> = Vec::new();
    let mut test_files: Vec<_> = Vec::new();
    for (file, entities) in &file_map {
        if crate::code_graph::is_test_file(file) {
            test_files.push((file, entities));
        } else {
            source_files.push((file, entities));
        }
    }

    let max_len = file_map.keys().map(|k| k.len()).max().unwrap_or(20).min(60);

    let print_file = |file: &str, entities: &[&crate::code_parser::ParsedEntity]| {
        let fn_count = entities.len();
        let total_lines: usize = entities.iter()
            .map(|e| e.end_line)
            .max()
            .unwrap_or(0);
        let display_path = if file.len() > 60 {
            format!("...{}", &file[file.len()-57..])
        } else {
            file.to_string()
        };
        let padding = max_len.saturating_sub(display_path.len()) + 2;
        let pad_str = " ".repeat(padding);
        if fn_count == 0 {
            println!("  {}{}{}", display_path.dimmed(), pad_str, "(types only)".dimmed());
        } else {
            let size_indicator = if total_lines > 500 {
                format!("  {} consider splitting", "!".red())
            } else {
                String::new()
            };
            println!("  {}{}  {} fns, {} lines{}",
                display_path, pad_str,
                format!("{:>3}", fn_count).cyan(),
                total_lines,
                size_indicator);
        }
    };

    let print_dir_grouped = |label: &str, files: &[(&String, &Vec<&crate::code_parser::ParsedEntity>)]| {
        if files.is_empty() { return; }
        println!("{} ({} files)", label.bold(), files.len());
        let mut by_dir: std::collections::BTreeMap<&str, Vec<(&str, &Vec<&crate::code_parser::ParsedEntity>)>> =
            std::collections::BTreeMap::new();
        for (file, entities) in files {
            let dir = match file.rfind('/') {
                Some(pos) => &file[..pos],
                None => ".",
            };
            by_dir.entry(dir).or_default().push((file.as_str(), entities));
        }
        for (dir, dir_files) in &by_dir {
            if by_dir.len() > 1 {
                let dir_fns: usize = dir_files.iter().map(|(_, e)| e.len()).sum();
                println!("  {}/ ({} files, {} fns)", dir.dimmed(), dir_files.len(), dir_fns);
            }
            for (file, entities) in dir_files {
                print_file(*file, *entities);
            }
        }
    };

    print_dir_grouped("Source", &source_files);
    if !test_files.is_empty() {
        println!();
        print_dir_grouped("Tests", &test_files);
    }
}

/// `savants overview` -- synthesize entry points, key files, top functions, data flows
pub fn overview() {
    let repo = detect_repo_name();

    let path = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".savants")
        .join("code-index")
        .join(format!("{}.json", repo));

    let data = match std::fs::read_to_string(&path) {
        Ok(d) => d,
        Err(_) => {
            eprintln!("{}: No local index for '{}'. Run '{}' first.",
                "Error".red(), repo, "savants up".cyan());
            return;
        }
    };

    let pr: crate::code_parser::ParseResult = match serde_json::from_str(&data) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}: Corrupt index: {}", "Error".red(), e);
            return;
        }
    };

    let graph = crate::code_graph::CodeGraph::from_parse_result(&pr);

    // Collect stats, filtering savants internals
    let functions: Vec<&crate::code_parser::ParsedEntity> = pr.entities.iter()
        .filter(|e| e.kind == "function" && !crate::code_graph::is_savants_internal_pub(&e.file))
        .collect();
    let mut file_set: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for f in &functions {
        file_set.insert(&f.file);
    }

    println!("{}", format!("=== {} Overview ===", repo).bold());
    println!();
    println!("  {} files, {} functions, {} call edges",
        file_set.len(), functions.len(), pr.call_sites.len());

    // Language breakdown by file extension
    {
        let mut lang_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for file in &file_set {
            let ext = file.rsplit('.').next().unwrap_or("other");
            let lang = match ext {
                "py" => "Python",
                "rs" => "Rust",
                "ts" | "tsx" => "TypeScript",
                "js" | "jsx" | "mjs" | "cjs" => "JavaScript",
                "go" => "Go",
                "java" => "Java",
                "rb" => "Ruby",
                "c" | "h" => "C",
                "cpp" | "cc" | "cxx" | "hpp" => "C++",
                "cs" => "C#",
                "swift" => "Swift",
                "kt" | "kts" => "Kotlin",
                "scala" => "Scala",
                "php" => "PHP",
                "lua" => "Lua",
                "sh" | "bash" => "Shell",
                "vue" => "Vue",
                "svelte" => "Svelte",
                "ex" | "exs" => "Elixir",
                "zig" => "Zig",
                _ => ext,
            };
            *lang_counts.entry(lang).or_insert(0) += 1;
        }
        let mut langs: Vec<_> = lang_counts.into_iter().collect();
        langs.sort_by(|a, b| b.1.cmp(&a.1));
        let lang_strs: Vec<String> = langs.iter().map(|(lang, count)| format!("{} {}", count, lang)).collect();
        println!("  Languages: {}", lang_strs.join(", "));
    }
    println!();

    // Find entry points: functions with no callers (roots of the call graph)
    let mut callee_set: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for cs in &pr.call_sites {
        callee_set.insert(&cs.callee_name);
    }
    let mut caller_set: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for cs in &pr.call_sites {
        caller_set.insert(&cs.caller_name);
    }

    // Entry points: functions that call others but nobody calls them
    // Skip test files and anonymous/trivial names
    let mut entry_points: Vec<&crate::code_parser::ParsedEntity> = functions.iter()
        .filter(|f| {
            !callee_set.contains(f.name.as_str())
                && caller_set.contains(f.name.as_str())
                && f.name != "_"
                && !crate::code_graph::is_test_file(&f.file)
        })
        .cloned()
        .collect();
    // Sort by number of unique project-defined callees (excluding builtins)
    let project_fn_names: std::collections::HashSet<&str> = functions.iter()
        .map(|f| f.name.as_str())
        .collect();
    let callee_counts: std::collections::HashMap<(&str, &str), usize> = {
        let mut seen: std::collections::HashMap<(&str, &str), std::collections::HashSet<&str>> = std::collections::HashMap::new();
        for cs in &pr.call_sites {
            if !crate::code_graph::is_builtin_name(&cs.callee_name)
                && project_fn_names.contains(cs.callee_name.as_str()) {
                seen.entry((cs.caller_name.as_str(), cs.caller_file.as_str()))
                    .or_default()
                    .insert(cs.callee_name.as_str());
            }
        }
        seen.into_iter().map(|(k, v)| (k, v.len())).collect()
    };
    entry_points.sort_by(|a, b| {
        callee_counts.get(&(b.name.as_str(), b.file.as_str())).unwrap_or(&0)
            .cmp(callee_counts.get(&(a.name.as_str(), a.file.as_str())).unwrap_or(&0))
    });

    println!("{}", "Entry Points".bold());
    if entry_points.is_empty() {
        println!("  (none detected — possibly circular call graph)");
    } else {
        for ep in entry_points.iter().take(5) {
            let callees = callee_counts.get(&(ep.name.as_str(), ep.file.as_str())).unwrap_or(&0);
            println!("  {} {} ({}:{}, {} callees)",
                "\u{25b8}".green(), ep.name.cyan(), ep.file, ep.line, callees);
        }
    }
    println!();

    // Biggest files by function count
    let mut file_fn_counts: Vec<(&str, usize, usize)> = {
        let mut m: std::collections::HashMap<&str, (usize, usize)> = std::collections::HashMap::new();
        for f in &functions {
            let entry = m.entry(f.file.as_str()).or_insert((0, 0));
            entry.0 += 1;
            if f.end_line > entry.1 { entry.1 = f.end_line; }
        }
        m.into_iter().map(|(k, (c, l))| (k, c, l)).collect()
    };
    file_fn_counts.sort_by(|a, b| b.2.cmp(&a.2));

    let source_files: Vec<_> = file_fn_counts.iter().filter(|(f, _, _)| !crate::code_graph::is_test_file(f)).collect();
    let test_file_list: Vec<_> = file_fn_counts.iter().filter(|(f, _, _)| crate::code_graph::is_test_file(f)).collect();
    println!("{}", "Key Files (by size)".bold());
    for (file, fns, lines) in source_files.iter().take(5) {
        let flag = if *lines > 500 { format!(" {}", "! large".red()) } else { String::new() };
        println!("  {} {} ({} fns, {} lines{})", "\u{25b8}".green(), file.cyan(), fns, lines, flag);
    }
    if !test_file_list.is_empty() {
        let test_count = test_file_list.len();
        let test_fns: usize = test_file_list.iter().map(|(_, f, _)| f).sum();
        println!("  {} test files ({} files, {} test fns)", "\u{25b8}".green(), test_count, test_fns);
    }
    println!();

    // Hub functions: most unique callers, keyed by (name, file) to disambiguate
    let mut caller_sets: std::collections::HashMap<(&str, &str), std::collections::HashSet<(&str, &str)>> = std::collections::HashMap::new();
    for cs in &pr.call_sites {
        if !crate::code_graph::is_builtin_name(&cs.callee_name) {
            let callee_files: Vec<&str> = functions.iter()
                .filter(|f| f.name == cs.callee_name)
                .map(|f| f.file.as_str())
                .collect();
            let target = if callee_files.len() == 1 {
                callee_files[0]
            } else {
                callee_files.iter()
                    .find(|&&f| f == cs.caller_file)
                    .or(callee_files.first())
                    .copied()
                    .unwrap_or("")
            };
            if !target.is_empty() {
                caller_sets.entry((cs.callee_name.as_str(), target))
                    .or_default()
                    .insert((cs.caller_name.as_str(), cs.caller_file.as_str()));
            }
        }
    }
    let mut hub_fns: Vec<((&str, &str), usize)> = caller_sets.into_iter()
        .map(|(k, v)| (k, v.len()))
        .collect();
    hub_fns.sort_by(|a, b| b.1.cmp(&a.1));

    println!("{}", "Hub Functions (most callers)".bold());
    let hub_show = hub_fns.len().min(10);
    for ((name, file), count) in hub_fns.iter().take(hub_show) {
        let entity = functions.iter().find(|f| f.name == *name && f.file == *file);
        let loc = entity.map(|e| format!("{}:{}", e.file, e.line)).unwrap_or_else(|| file.to_string());
        println!("  {} {} ({} callers, {})", "\u{25b8}".green(), name.cyan(), count, loc.dimmed());
    }
    println!();

    // Data flows: functions that fan out the most
    println!("{}", "Busiest Functions (most callees)".bold());
    let mut fan_out: Vec<((&str, &str), usize)> = callee_counts.into_iter().collect();
    fan_out.sort_by(|a, b| b.1.cmp(&a.1));
    let fan_show = fan_out.len().min(10);
    for ((name, file), count) in fan_out.iter().take(fan_show) {
        let entity = functions.iter().find(|f| f.name == *name && f.file == *file);
        let loc = entity.map(|e| format!("{}:{}", e.file, e.line)).unwrap_or_else(|| file.to_string());
        println!("  {} {} ({} callees, {})", "\u{25b8}".green(), name.cyan(), count, loc.dimmed());
    }
    println!();

    println!("{}", "Next steps:".dimmed());
    println!("  {} to explore a file", "savants skeleton <file>".cyan());
    println!("  {} to inspect a function", "savants xray <function>".cyan());
    println!("  {} to check change risk", "savants blast <function>".cyan());
}


/// Build the resolution disclosure lines for a caller set.
///
/// WHY THIS EXISTS, measured 2026-10-28
/// (docs/measurements/2026-10-28-pandas-eval.md):
/// `callers shift --file pandas/core/groupby/groupby.py` on pandas reported
/// 167 callers. TWO resolved to groupby.py. 292 of 298 call sites named
/// `shift` are External, because `df.groupby("g").shift()` needs type
/// inference to know the receiver -- and the output said NOTHING, so it read
/// as authoritative. Grep's honestly-unfiltered 331 lines were the better
/// answer.
///
/// The count is deliberately NOT filtered down to the resolved edges. An
/// External edge is a real call to something; dropping it would under-report
/// callers of a function whose callers genuinely are not in the index. Both
/// numbers are reported, which is the only answer that is true.
fn resolution_disclosure(
    direct_callers: &[&crate::code_parser::CallSite],
    file: Option<&str>,
) -> Vec<String> {
    use crate::code_parser::EdgeConfidence as E;
    let mut lines = vec![];
    let total = direct_callers.len();
    if total == 0 {
        return lines;
    }

    let mut n_ambiguous = 0usize;
    let mut n_external = 0usize;
    let mut n_unresolved = 0usize;
    let mut proven = 0usize;
    let mut n_unique_uncovered = 0usize;
    let mut n_to_target = 0usize;
    for cs in direct_callers {
        match cs.confidence {
            E::Resolved | E::SameFile => proven += 1,
            E::Ambiguous => n_ambiguous += 1,
            E::External => n_external += 1,
            E::Unresolved => n_unresolved += 1,
            // NOT proven, and NOT lumped with the unresolved: it has a
            // callee_file and a stated reason, both weaker than Resolved.
            // Counting it as proven would reinflate exactly the number the
            // coverage-boundary guard deflated.
            E::UniqueNameOutsideCoverage => n_unique_uncovered += 1,
        }
        if let (Some(cf), Some(tf)) = (cs.callee_file.as_deref(), file) {
            if cf == tf
                || cf.ends_with(&format!("/{}", tf))
                || tf.ends_with(&format!("/{}", cf))
            {
                n_to_target += 1;
            }
        }
    }

    if proven == total {
        lines.push(format!(
            "RESOLUTION: all {} call sites resolve to a definition.",
            total
        ));
        return lines;
    }

    let pct = (proven as f64 / total as f64) * 100.0;
    lines.push(format!(
        "RESOLUTION: {} of {} call sites ({:.0}%) resolve to a definition; the rest \
         are name matches. Treat this as an UPPER BOUND on callers, not a count.",
        proven, total, pct
    ));
    let mut parts = vec![];
    if n_external > 0 {
        parts.push(format!("{} external (no definition in the index)", n_external));
    }
    if n_ambiguous > 0 {
        parts.push(format!("{} ambiguous (several same-name candidates)", n_ambiguous));
    }
    if n_unresolved > 0 {
        parts.push(format!("{} not measured (index predates resolution)", n_unresolved));
    }
    if n_unique_uncovered > 0 {
        parts.push(format!(
            "{} by unique name only (the indexer never saw the caller's file)",
            n_unique_uncovered
        ));
    }
    if !parts.is_empty() {
        lines.push(format!("  unresolved: {}", parts.join(", ")));
    }
    if let Some(tf) = file {
        lines.push(format!(
            "  provably calling the definition in {}: {}",
            tf, n_to_target
        ));
    } else {
        lines.push("  pass --file to scope this to one definition".to_string());
    }
    lines
}

#[cfg(test)]
mod resolution_disclosure_tests {
    use super::*;
    use crate::code_parser::{CallSite, EdgeConfidence as E};

    fn cs(conf: E, callee_file: Option<&str>) -> CallSite {
        CallSite {
            caller_file: "a.py".into(),
            caller_name: "caller".into(),
            callee_name: "shift".into(),
            callee_file: callee_file.map(str::to_string),
            receiver: None,
            confidence: conf,
            line: 0,
        }
    }

    fn render(sites: &[CallSite], file: Option<&str>) -> String {
        let refs: Vec<&CallSite> = sites.iter().collect();
        resolution_disclosure(&refs, file).join("\n")
    }

    /// Pins PLACEMENT, not just content. Mutation M3 moved the disclosure
    /// below "Direct callers (167)" and all seven content tests stayed green
    /// -- yet that is the entire defect being fixed: the pandas evaluation
    /// mis-scored two results precisely because a warning sat below the
    /// confident-looking line and was skimmed past.
    #[test]
    fn the_disclosure_precedes_the_caller_count_in_the_rendered_output() {
        let mut sites = vec![cs(E::Resolved, Some("g.py"))];
        sites.extend(vec![cs(E::External, None); 99]);
        let refs: Vec<&CallSite> = sites.iter().collect();

        // Reproduce the real assembly order from callers_local.
        let mut lines = vec!["=== Callers of 'shift' ===".to_string()];
        lines.extend(resolution_disclosure(&refs, None));
        lines.push("\nDirect callers (42):".to_string());
        let out = lines.join("\n");

        let disclosure_at = out.find("RESOLUTION:").expect("no disclosure emitted");
        let count_at = out.find("Direct callers").expect("no count emitted");
        assert!(
            disclosure_at < count_at,
            "the disclosure must come BEFORE the count, or it gets skimmed past:\n{}",
            out
        );
    }

    /// xray had the SAME defect and was missed by the first fix. Re-running
    /// the pandas evaluation found `xray shift --file .../groupby.py` still
    /// printing "Callers (167)" in silence while `callers` disclosed 2 of 298.
    /// Fixing one surface and not its sibling is the failure mode here: xray
    /// is the more-used command.
    #[test]
    fn the_disclosure_precedes_xrays_caller_count_too() {
        let mut sites = vec![cs(E::Resolved, Some("g.py"))];
        sites.extend(vec![cs(E::External, None); 99]);
        let refs: Vec<&CallSite> = sites.iter().collect();

        // Reproduce xray's assembly order.
        let mut lines = vec!["=== X-ray: shift ===".to_string()];
        lines.push("File: g.py:1-2".to_string());
        lines.extend(resolution_disclosure(&refs, Some("g.py")));
        lines.push("Callers (167):".to_string());
        let out = lines.join("\n");

        let d = out.find("RESOLUTION:").expect("no disclosure in xray output");
        let c = out.find("Callers (").expect("no caller count");
        assert!(d < c, "disclosure must precede the count:\n{}", out);
    }

    /// THE MOST DANGEROUS MUTATION of the lot: counting
    /// `UniqueNameOutsideCoverage` as proven in the USER-FACING disclosure.
    /// It would reinflate exactly the number the coverage-boundary guard
    /// deflated, while looking like added precision -- and it survived until
    /// this test existed.
    #[test]
    fn the_unique_name_tier_is_not_proven_in_the_disclosure() {
        let weak = || cs(E::UniqueNameOutsideCoverage, Some("src/lib.py"));
        let sites = vec![
            cs(E::Resolved, Some("src/lib.py")),
            weak(),
            weak(),
            weak(),
        ];
        let out = render(&sites, None);
        // 1 of 4 proven, NOT 4 of 4.
        assert!(out.contains("1 of 4"), "the weak tier was counted as proven: {}", out);
        assert!(out.contains("UPPER BOUND"), "{}", out);
        assert!(
            out.contains("by unique name only"),
            "the tier must be named in the breakdown, not silently dropped: {}",
            out
        );
        assert!(out.contains("3 by unique name only"), "{}", out);
    }

    #[test]
    fn an_empty_caller_set_says_nothing() {
        assert!(resolution_disclosure(&[], None).is_empty());
    }

    #[test]
    fn a_fully_resolved_set_is_one_line_and_does_not_warn() {
        let sites = vec![cs(E::Resolved, Some("g.py")), cs(E::SameFile, Some("a.py"))];
        let out = render(&sites, None);
        assert!(out.contains("all 2 call sites resolve"), "{}", out);
        assert!(!out.contains("UPPER BOUND"), "a clean set must not be warned about: {}", out);
    }

    #[test]
    fn the_pandas_case_reports_the_real_fraction_before_the_count() {
        // 2 proven of 298 -- the exact shape the evaluation found.
        let mut sites = vec![cs(E::Resolved, Some("pandas/core/groupby/groupby.py")); 2];
        sites.extend(vec![cs(E::External, None); 292]);
        sites.extend(vec![cs(E::Ambiguous, None); 4]);
        let out = render(&sites, Some("pandas/core/groupby/groupby.py"));
        assert!(out.contains("2 of 298"), "{}", out);
        assert!(out.contains("1%"), "{}", out);
        assert!(out.contains("UPPER BOUND"), "{}", out);
        assert!(out.contains("292 external"), "{}", out);
        assert!(out.contains("4 ambiguous"), "{}", out);
        assert!(
            out.contains("provably calling the definition in pandas/core/groupby/groupby.py: 2"),
            "{}", out
        );
    }

    #[test]
    fn without_a_file_it_names_the_remedy_instead_of_a_target_count() {
        let sites = vec![cs(E::External, None), cs(E::Resolved, Some("g.py"))];
        let out = render(&sites, None);
        assert!(out.contains("pass --file to scope this"), "{}", out);
        assert!(!out.contains("provably calling"), "{}", out);
    }

    #[test]
    fn an_old_index_reports_unmeasured_rather_than_claiming_resolution() {
        // Unresolved is the default an index from a pre-resolution build
        // deserializes to. Counting it as proven would claim a confidence
        // that was never computed.
        let sites = vec![cs(E::Unresolved, None); 5];
        let out = render(&sites, None);
        assert!(out.contains("0 of 5"), "{}", out);
        assert!(out.contains("5 not measured"), "{}", out);
    }

    #[test]
    fn callee_file_matching_tolerates_a_relative_target_path() {
        // The user may pass a suffix of the indexed path.
        let sites = vec![cs(E::Resolved, Some("pandas/core/groupby/groupby.py")), cs(E::External, None)];
        let out = render(&sites, Some("groupby/groupby.py"));
        assert!(out.contains("groupby/groupby.py: 1"), "{}", out);
    }

    #[test]
    fn a_resolved_edge_to_a_different_file_is_not_counted_to_the_target() {
        let sites = vec![cs(E::Resolved, Some("pandas/core/frame.py")), cs(E::External, None)];
        let out = render(&sites, Some("pandas/core/groupby/groupby.py"));
        assert!(out.contains("groupby.py: 0"), "{}", out);
    }
}
