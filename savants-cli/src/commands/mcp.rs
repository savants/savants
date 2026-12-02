use colored::*;
use serde_json::json;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use crate::find_in_path;

fn find_savants_binary() -> String {
    // Check if we're the binary itself
    if let Ok(exe) = env::current_exe() {
        return exe.to_string_lossy().to_string();
    }
    find_in_path("savants")
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "savants".to_string())
}

fn savants_port() -> String {
    // 2026-10-20: this defaulted to "16379", a port NOTHING in the codebase
    // binds — the only other occurrence was this line. Every other path
    // resolves 6379: embedded.rs's DEFAULT_PORT, graph.rs's fallback, and
    // ~/.savants/savants.port, which the embedded manager writes.
    //
    // Writing it as an explicit env var in .mcp.json made it WIN over the
    // port file, so the generated config named a dead port for every user.
    // In cloud-proxy mode (`savants serve` is 0.1.0-cloud) the value is
    // unused, which is why it never surfaced as a visible failure — but a
    // config that names a port nothing listens on is a wrong answer waiting
    // to be trusted the moment local mode matters again.
    env::var("SAVANTS_PORT").unwrap_or_else(|_| "6379".to_string())
}

fn savants_memory() -> String {
    env::var("SAVANTS_MEMORY").unwrap_or_else(|_| "savants".to_string())
}

fn mcp_config_json() -> serde_json::Value {
    let bin = find_savants_binary();
    json!({
        "command": bin,
        "args": ["serve"],
        "env": {
            "SAVANTS_HOST": "localhost",
            "SAVANTS_PORT": savants_port(),
            "SAVANTS_MEMORY": savants_memory()
        }
    })
}

pub fn install(scope: &str, tool: &str) {
    let has_claude = find_in_path("claude").is_some();
    let has_cursor = dirs::home_dir()
        .map(|h| h.join(".cursor").exists())
        .unwrap_or(false);
    let has_windsurf = dirs::home_dir()
        .map(|h| h.join(".codeium").exists() || h.join(".windsurf").exists())
        .unwrap_or(false);
    let has_continue = dirs::home_dir()
        .map(|h| h.join(".continue").exists())
        .unwrap_or(false);
    let has_zed = dirs::config_dir()
        .map(|h| h.join("zed").exists())
        .unwrap_or(false);
    let has_opencode = dirs::config_dir()
        .map(|h| h.join("opencode").exists())
        .unwrap_or(false)
        || find_in_path("opencode").is_some();

    let target = match tool {
        "claude" => "claude",
        "cursor" => "cursor",
        "windsurf" => "windsurf",
        "vscode" => "vscode",
        "continue" => "continue",
        "zed" => "zed",
        "opencode" => "opencode",
        _ => {
            // Auto-detect: install to all found editors
            if has_claude { "claude" }
            else if has_cursor { "cursor" }
            else if has_windsurf { "windsurf" }
            else if has_opencode { "opencode" }
            else if has_continue { "continue" }
            else if has_zed { "zed" }
            else { "claude" }
        }
    };

    let config = mcp_config_json();

    // Global install via claude mcp add-json
    if target == "claude" && has_claude && scope == "user" {
        let json_str = serde_json::to_string(&config).unwrap();
        println!("Registering with Claude Code...");
        let result = Command::new("claude")
            .args(["mcp", "add-json", "--scope", "user", "savants", &json_str])
            .output();

        match result {
            Ok(out) if out.status.success() => {
                add_to_claude_allowlist();
                register_hooks();
                ensure_claude_md();
                println!();
                println!("{}", "Savants MCP server registered globally with Claude Code.".green());
                println!("All savants tools auto-approved (read-only).");
                println!("Restart Claude Code to activate. Then try:");
                println!("  {}", "\"What's wrong with my cluster?\"".cyan());
                println!();
                println!("Verify with: {}", "savants mcp test".cyan());
                return;
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                eprintln!("claude mcp add-json failed: {}", stderr.trim());
                eprintln!("Falling back to .mcp.json...");
            }
            Err(e) => {
                eprintln!("Failed to run claude: {}", e);
                eprintln!("Falling back to .mcp.json...");
            }
        }
    }

    // Editor-specific config paths
    match target {
        "cursor" => {
            let config_path = PathBuf::from(".cursor/mcp.json");
            write_mcp_json(&config_path, &config);
        }
        "windsurf" => {
            // Windsurf uses ~/.codeium/windsurf/mcp_config.json (global)
            // or .windsurf/mcp.json (project)
            let home = dirs::home_dir().unwrap_or_default();
            let global_path = home.join(".codeium").join("windsurf").join("mcp_config.json");
            let project_path = PathBuf::from(".windsurf/mcp.json");

            if scope == "user" && global_path.parent().map(|p| p.exists()).unwrap_or(false) {
                write_mcp_json(&global_path, &config);
            } else {
                write_mcp_json(&project_path, &config);
            }
        }
        "vscode" => {
            // VS Code uses .vscode/mcp.json
            let config_path = PathBuf::from(".vscode/mcp.json");
            write_mcp_json(&config_path, &config);
        }
        "continue" => {
            // Continue uses ~/.continue/config.json with mcpServers
            let home = dirs::home_dir().unwrap_or_default();
            let config_path = home.join(".continue").join("config.json");
            write_continue_config(&config_path, &config);
        }
        "zed" => {
            // Zed uses ~/.config/zed/settings.json with context_servers
            let config_dir = dirs::config_dir().unwrap_or_default();
            let settings_path = config_dir.join("zed").join("settings.json");
            write_zed_config(&settings_path, &config);
        }
        "opencode" => {
            // OpenCode uses ~/.config/opencode/opencode.jsonc
            let config_dir = dirs::config_dir().unwrap_or_default();
            let opencode_dir = config_dir.join("opencode");
            let config_path = opencode_dir.join("opencode.jsonc");
            write_opencode_config(&config_path, &config);
        }
        _ => {
            // Default: .mcp.json in project root (works for most MCP clients)
            let config_path = PathBuf::from(".mcp.json");
            write_mcp_json(&config_path, &config);
        }
    }

    // Claude-specific extras (hooks, allowlist, CLAUDE.md)
    if target == "claude" || has_claude {
        add_to_claude_allowlist();
        register_hooks();
    }
    ensure_claude_md();

    println!();
    println!("Verify with: {}", "savants mcp test".cyan());
}

/// Register PreToolUse hooks with Claude Code settings.
/// These intercept Grep/Read and suggest savants tools when the graph can answer.
fn register_hooks() {
    let settings_path = dirs::home_dir()
        .map(|h| h.join(".claude").join("settings.json"))
        .unwrap_or_default();

    let mut settings: serde_json::Value = if settings_path.exists() {
        fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };

    let bin = find_savants_binary();

    // Build the complete hooks config (replace all savants hooks)
    let hook_entry = |matcher: &str, cmd: &str| -> serde_json::Value {
        json!({"matcher": matcher, "hooks": [{"type": "command", "command": cmd}]})
    };

    let intercept_cmd = format!("{} hook intercept", bin);
    let post_cmd = format!("{} hook post-tool", bin);

    // Remove only Savants entries from existing groups; a group can contain
    // both user and Savants hooks, and dropping it by its first entry either
    // deletes a user hook or leaves a Savants hook behind.
    strip_savants_hooks(&mut settings);

    let hooks_obj = settings
        .as_object_mut().unwrap()
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut().unwrap();

    // PreToolUse
    let pre = hooks_obj.entry("PreToolUse").or_insert_with(|| json!([]));
    pre.as_array_mut().unwrap().push(hook_entry("Grep", &intercept_cmd));
    pre.as_array_mut().unwrap().push(hook_entry("Bash", &intercept_cmd));
    pre.as_array_mut().unwrap().push(hook_entry("Read", &intercept_cmd));
    // The standard guard preset contains Write/Edit .env rules. Registering
    // only the graph lenses silently strips those matchers on every
    // `savants up` / `savants mcp install`; the rule exists but never fires.
    pre.as_array_mut().unwrap().push(hook_entry("Write", &intercept_cmd));
    pre.as_array_mut().unwrap().push(hook_entry("Edit", &intercept_cmd));

    // PostToolUse
    let post = hooks_obj.entry("PostToolUse").or_insert_with(|| json!([]));
    post.as_array_mut().unwrap().push(hook_entry("Edit", &post_cmd));
    post.as_array_mut().unwrap().push(hook_entry("Bash", &post_cmd));

    if let Some(parent) = settings_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let content = serde_json::to_string_pretty(&settings).unwrap() + "\n";
    if let Err(e) = fs::write(&settings_path, &content) {
        eprintln!("Warning: could not register hooks: {}", e);
    }
}

/// Add all savants MCP tools to Claude Code's allowlist.
/// These are read-only tools - safe to auto-approve.
fn add_to_claude_allowlist() {
    let settings_path = dirs::home_dir()
        .map(|h| h.join(".claude").join("settings.json"))
        .unwrap_or_default();

    let mut settings: serde_json::Value = if settings_path.exists() {
        fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };

    let permissions = settings
        .as_object_mut()
        .unwrap()
        .entry("permissions")
        .or_insert_with(|| json!({}));
    let allow = permissions
        .as_object_mut()
        .unwrap()
        .entry("allow")
        .or_insert_with(|| json!([]));

    let allow_arr = allow.as_array_mut().unwrap();

    // Add the wildcard pattern for all savants MCP tools
    let pattern = json!("mcp__savants__*");
    if !allow_arr.contains(&pattern) {
        allow_arr.push(pattern);
    }

    if let Some(parent) = settings_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let content = serde_json::to_string_pretty(&settings).unwrap() + "\n";
    if let Err(e) = fs::write(&settings_path, &content) {
        eprintln!("Warning: could not update Claude settings: {}", e);
    }
}

pub const SAVANTS_CLAUDE_BLOCK: &str = r#"# Savants - Graph-First Code Intelligence
When savants MCP tools are available, ALWAYS use them BEFORE grep/read:
- "What caused X?" -> `diagnose` (error_message, traces full call chain with source code)
- "Who calls X?" -> `callers` (function, recursive chain)
- "Where is X used?" -> `where_used` (symbol, all references)
- "Find code that does X" -> `semantic_search` (query, finds by meaning not text)
- "What's in this file?" -> `file_skeleton` (file, function list without reading bodies)
- "What's this function?" -> `function_xray` (function_name, full profile)
- "Is infra healthy?" -> `network_report` or `host_health`

Only fall back to Grep for exact regex patterns. Only Read files when savants returns "not found".
"#;

/// Write a project CLAUDE.md with savants instructions if none exists.
/// This tells Claude to use the graph first, not grep.
fn ensure_claude_md() {
    let claude_md = PathBuf::from("CLAUDE.md");
    let savants_block = SAVANTS_CLAUDE_BLOCK;

    if claude_md.exists() {
        // Append if not already present
        if let Ok(content) = fs::read_to_string(&claude_md) {
            if !content.contains("Savants - Graph-First") {
                let updated = format!("{}\n{}", content.trim(), savants_block);
                let _ = fs::write(&claude_md, updated);
            }
        }
    } else {
        let _ = fs::write(&claude_md, savants_block);
    }
}

/// Write Continue config (~/.continue/config.json)
fn write_continue_config(path: &Path, server_config: &serde_json::Value) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let mut existing: serde_json::Value = if path.exists() {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };

    let mcp_servers = existing
        .as_object_mut().unwrap()
        .entry("experimental")
        .or_insert_with(|| json!({}))
        .as_object_mut().unwrap()
        .entry("modelContextProtocolServers")
        .or_insert_with(|| json!([]));

    // Remove existing savants entry
    if let Some(arr) = mcp_servers.as_array_mut() {
        arr.retain(|s| s.get("name").and_then(|n| n.as_str()) != Some("savants"));
        arr.push(json!({
            "name": "savants",
            "transport": {
                "type": "stdio",
                "command": server_config["command"],
                "args": server_config["args"],
            }
        }));
    }

    let content = serde_json::to_string_pretty(&existing).unwrap() + "\n";
    fs::write(path, &content).expect("Failed to write Continue config");
    println!("Wrote {}", path.display().to_string().cyan());
    println!("{}", "Continue MCP server configured.".green());
}

/// Write Zed config (~/.config/zed/settings.json)
fn write_zed_config(path: &Path, server_config: &serde_json::Value) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let mut existing: serde_json::Value = if path.exists() {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };

    let context_servers = existing
        .as_object_mut().unwrap()
        .entry("context_servers")
        .or_insert_with(|| json!({}))
        .as_object_mut().unwrap();

    context_servers.insert("savants".to_string(), json!({
        "command": {
            "path": server_config["command"],
            "args": server_config["args"],
            "env": server_config.get("env").cloned().unwrap_or(json!({})),
        },
        "settings": {}
    }));

    let content = serde_json::to_string_pretty(&existing).unwrap() + "\n";
    fs::write(path, &content).expect("Failed to write Zed config");
    println!("Wrote {}", path.display().to_string().cyan());
    println!("{}", "Zed context server configured.".green());
}

fn write_opencode_config(path: &Path, server_config: &serde_json::Value) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let mut existing: serde_json::Value = if path.exists() {
        let content = fs::read_to_string(path).unwrap_or_default();
        // Strip JSONC comments before parsing
        let stripped: String = content.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        serde_json::from_str(&stripped).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };

    let bin = server_config.get("command").and_then(|v| v.as_str()).unwrap_or("savants");
    let args = server_config.get("args").cloned().unwrap_or(json!(["serve"]));
    let env = server_config.get("env").cloned().unwrap_or(json!({}));

    // Build command array: ["binary", "arg1", "arg2"]
    let mut cmd_array = vec![json!(bin)];
    if let Some(arr) = args.as_array() {
        cmd_array.extend(arr.iter().cloned());
    }

    let mcp_entry = json!({
        "type": "local",
        "command": cmd_array,
        "enabled": true,
        "environment": env
    });

    existing
        .as_object_mut()
        .unwrap()
        .entry("mcp")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .unwrap()
        .insert("savants".to_string(), mcp_entry);

    let content = serde_json::to_string_pretty(&existing).unwrap() + "\n";
    fs::write(path, &content).expect("Failed to write OpenCode config");

    println!("Wrote {}", path.display().to_string().cyan());
    println!("{}", "OpenCode MCP server configured.".green());
    println!("Guards are enforced at the MCP protocol level — no hooks needed.");
}

fn write_mcp_json(path: &Path, server_config: &serde_json::Value) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let mut existing: serde_json::Value = if path.exists() {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };

    existing
        .as_object_mut()
        .unwrap()
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .unwrap()
        .insert("savants".to_string(), server_config.clone());

    let content = serde_json::to_string_pretty(&existing).unwrap() + "\n";
    fs::write(path, &content).expect("Failed to write MCP config");

    println!("Wrote {}", path.display().to_string().cyan());
    println!();
    println!("{}", "Savants MCP server configured.".green());
    println!("Restart your AI tool to activate.");
    println!();
    // COUNTED, not hardcoded. This printed the literal string "26"
    // while `list_tools()` returns 23 and the website claimed 67 --
    // three numbers for one capability, and a customer disproves it by
    // running this command. A count that cannot track its own source is
    // the same defect as the hardcoded `232 rules` in guard.rs.
    let tool_count = crate::mcp::server::McpServer::tool_count();
    println!("Available tools ({}):", tool_count.to_string().bold());
    // THE NAMES AND THE REMAINDER, BOTH COMPUTED. An adversarial audit
    // caught this: I fixed the COUNT above and left the six names under
    // it wrong. Verified against static_tools():
    //
    //   pod_story      advertised=false  callable=true
    //   host_state     advertised=false  callable=true
    //   host_story     advertised=false  callable=true
    //   cluster_state  advertised=false  callable=true
    //   diff_impact    advertised=false  callable=FALSE
    //   function_xray  advertised=true
    //
    // So five of six were not in the list the number describes, and one
    // is not reachable at all. "... and 20 more" was a SECOND hardcoded
    // count asserting 26 in the same block I had just corrected to 23 --
    // the exact defect I fixed on the website, still live in the CLI,
    // three lines under my own comment claiming it was fixed.
    //
    // Reading the names from the list means they cannot disagree with
    // the count, and the remainder is arithmetic rather than a guess.
    let names = crate::mcp::server::McpServer::tool_names();
    let shown = names.len().min(6);
    for n in names.iter().take(shown) {
        println!("  {}", n.cyan());
    }
    if names.len() > shown {
        println!("  ... and {} more", names.len() - shown);
    }
    println!();
    println!("Try asking your AI: {}", "\"What's wrong with my cluster?\"".cyan());
}

pub fn status() {
    let home = dirs::home_dir().unwrap_or_default();
    let mut found = false;

    let check = |label: &str, path: &Path| -> bool {
        if let Ok(content) = fs::read_to_string(path) {
            if content.contains("savants") {
                println!("  {} {}: {}", "●".green(), label, "configured".green());
                return true;
            }
        }
        false
    };

    // Project configs
    found |= check("Project (.mcp.json)", Path::new(".mcp.json"));
    found |= check("Cursor", Path::new(".cursor/mcp.json"));
    found |= check("Windsurf (project)", Path::new(".windsurf/mcp.json"));
    found |= check("VS Code", Path::new(".vscode/mcp.json"));

    // Global configs
    found |= check("Windsurf (global)", &home.join(".codeium/windsurf/mcp_config.json"));
    found |= check("Continue", &home.join(".continue/config.json"));
    if let Some(config_dir) = dirs::config_dir() {
        found |= check("Zed", &config_dir.join("zed/settings.json"));
        found |= check("OpenCode", &config_dir.join("opencode/opencode.jsonc"));
    }

    // Claude global (via CLI)
    if find_in_path("claude").is_some() {
        if let Ok(out) = Command::new("claude").args(["mcp", "list"]).output() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if stdout.contains("savants") {
                println!("  {} Claude Code (global): {}", "●".green(), "configured".green());
                found = true;
            }
        }
    }

    // Hooks status
    let settings_path = home.join(".claude/settings.json");
    if let Ok(content) = fs::read_to_string(&settings_path) {
        if content.contains("savants") && content.contains("PreToolUse") {
            println!("  {} Hooks (grep/read/bash intercept): {}", "●".green(), "active".green());
        }
    }

    if !found {
        println!("  {} Savants MCP is {}", "●".red(), "not configured".red());
        println!("  Run: {}", "savants mcp install".cyan());
    }
}

/// Verify savants MCP is working end-to-end.
pub fn test() {
    use std::io::Write;

    println!();
    println!("{}", "  Savants MCP Integration Test".bold());
    println!("  {}", "─".repeat(50));
    println!();

    let mut pass = 0u32;
    let mut fail = 0u32;

    let check = |name: &str, ok: bool, detail: &str, pass: &mut u32, fail: &mut u32| {
        if ok {
            *pass += 1;
            println!("  {} {}", "PASS".green(), name);
        } else {
            *fail += 1;
            println!("  {} {} — {}", "FAIL".red(), name, detail);
        }
    };

    // 1. Binary exists
    let bin = find_savants_binary();
    let bin_exists = Path::new(&bin).exists();
    check("Binary exists", bin_exists, &format!("not found at {}", bin), &mut pass, &mut fail);

    // 2. Cloud token configured
    let state = crate::config::State::load();
    let has_token = state.is_cloud_authenticated();
    check("Cloud authenticated", has_token,
        "run 'savants connect cloud'", &mut pass, &mut fail);

    // 3. MCP config exists (any editor)
    let has_config = Path::new(".mcp.json").exists()
        || Path::new(".cursor/mcp.json").exists()
        || Path::new(".windsurf/mcp.json").exists()
        || Path::new(".vscode/mcp.json").exists();
    let home = dirs::home_dir().unwrap_or_default();
    let has_global = home.join(".codeium/windsurf/mcp_config.json").exists()
        || home.join(".continue/config.json").exists();
    let has_claude_global = if find_in_path("claude").is_some() {
        Command::new("claude").args(["mcp", "list"]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("savants"))
            .unwrap_or(false)
    } else { false };

    check("MCP config found", has_config || has_global || has_claude_global,
        "run 'savants mcp install'", &mut pass, &mut fail);

    // 4. Server starts and responds
    println!();
    println!("  {}", "Spawning MCP server...".dimmed());
    let server_ok = test_mcp_server(&bin);
    check("MCP server responds to initialize", server_ok,
        "server failed to start or respond", &mut pass, &mut fail);

    // 5. Tool call works
    if has_token {
        println!("  {}", "Testing cloud API...".dimmed());
        let api_ok = test_cloud_api(&state);
        check("Cloud API tool call (graph_stats)", api_ok,
            "cloud API returned error", &mut pass, &mut fail);
    }

    // 6. Hook intercept works
    println!("  {}", "Testing hooks...".dimmed());
    let hook_blocks = test_hook_blocks(&bin);
    check("Hook blocks code grep", hook_blocks,
        "hook did not block code search", &mut pass, &mut fail);

    let hook_allows = test_hook_allows(&bin);
    check("Hook allows non-code grep", hook_allows,
        "hook blocked non-code search", &mut pass, &mut fail);

    // 7. Embedding index exists
    let emb_dir = home.join(".savants/embeddings");
    let has_index = emb_dir.exists() && fs::read_dir(&emb_dir)
        .map(|d| d.count() > 0).unwrap_or(false);
    check("Embedding index exists", has_index,
        "run 'savants reindex' to index your codebase", &mut pass, &mut fail);

    // Summary
    let total = pass + fail;
    println!();
    println!("  {}", "─".repeat(50));
    println!("  {} {} {}", format!("{}/{}", pass, total).bold(),
        "passed".green(),
        if fail == 0 { "— savants is fully operational".green() }
        else { format!("— {} issues to fix", fail).red() });
    println!();

    if fail > 0 {
        std::process::exit(1);
    }
}

fn test_mcp_server(bin: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};

    // Load API key so the server can start in cloud mode
    let state = crate::config::State::load();
    let api_key = state.cloud_token().unwrap_or_default();

    let mut child = match Command::new(bin)
        .arg("serve")
        .env("SAVANTS_API_KEY", &api_key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };

    let stdin = child.stdin.as_mut().unwrap();
    let init_msg = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"savants-test","version":"1.0"}}}"#;
    let _ = writeln!(stdin, "{}", init_msg);
    let _ = stdin.flush();

    // Give it 5s to respond
    std::thread::sleep(std::time::Duration::from_secs(2));
    let _ = child.kill();
    let output = child.wait_with_output().unwrap_or_else(|_| std::process::Output {
        status: std::process::ExitStatus::default(),
        stdout: vec![],
        stderr: vec![],
    });

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.contains("protocolVersion") || stdout.contains("serverInfo")
}

fn test_cloud_api(state: &crate::config::State) -> bool {
    let token = state.cloud_token().unwrap_or_default();
    if token.is_empty() { return false; }

    let output = Command::new("curl")
        .args(["-s", "--max-time", "10", "-X", "POST",
            "-H", &format!("Authorization: Bearer {}", token),
            "-H", "Content-Type: application/json",
            "-d", r#"{"tool":"graph_stats","input":{"repo":"savants"}}"#,
            "https://api.savants.cloud/api/v1/tools/call"])
        .output();

    match output {
        Ok(o) => {
            let body = String::from_utf8_lossy(&o.stdout);
            body.contains("result") && !body.contains("error")
        }
        Err(_) => false,
    }
}

fn test_hook_blocks(bin: &str) -> bool {
    let output = Command::new(bin)
        .args(["hook", "intercept"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            if let Some(ref mut stdin) = child.stdin {
                let _ = write!(stdin, r#"{{"tool_name":"Grep","tool_input":{{"pattern":"handleAuth"}}}}"#);
            }
            child.wait_with_output()
        });

    match output {
        Ok(o) => !o.stdout.is_empty(), // blocked = prints message
        Err(_) => false,
    }
}

fn test_hook_allows(bin: &str) -> bool {
    let output = Command::new(bin)
        .args(["hook", "intercept"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            if let Some(ref mut stdin) = child.stdin {
                let _ = write!(stdin, r#"{{"tool_name":"Grep","tool_input":{{"pattern":"TODO"}}}}"#);
            }
            child.wait_with_output()
        });

    match output {
        Ok(o) => o.stdout.is_empty(), // allowed = no output
        Err(_) => false,
    }
}

/// Audit all configured MCP servers for security risks.
/// Scans ~/.claude/.mcp.json, .mcp.json, .cursor/mcp.json and flags:
///   - Servers with credential env vars (API keys, tokens, passwords)
///   - Servers with broad file system access
///   - Servers with network access capabilities
pub fn audit() {
    println!();
    println!("{}", "  MCP Security Audit".bold());
    println!("  {}", "─".repeat(55));
    println!("  Ref: DOD/NSA MCP Security Guidance (June 2, 2026)");
    println!("  MCP aggregates credentials — each server is a lateral");
    println!("  movement vector if compromised.");
    println!();

    let home = dirs::home_dir().unwrap_or_default();

    // Collect all MCP config paths to scan
    let config_paths: Vec<(String, PathBuf)> = vec![
        ("Claude (global)".into(), home.join(".claude").join(".mcp.json")),
        ("Claude (project)".into(), home.join(".claude").join("mcp.json")),
        ("Project (.mcp.json)".into(), PathBuf::from(".mcp.json")),
        ("Cursor".into(), PathBuf::from(".cursor/mcp.json")),
        ("Windsurf (project)".into(), PathBuf::from(".windsurf/mcp.json")),
        ("Windsurf (global)".into(), home.join(".codeium").join("windsurf").join("mcp_config.json")),
        ("VS Code".into(), PathBuf::from(".vscode/mcp.json")),
    ];

    let mut total_servers = 0u32;
    let mut credential_servers = 0u32;
    let mut filesystem_servers = 0u32;
    let mut network_servers = 0u32;
    let mut findings: Vec<String> = Vec::new();

    for (label, path) in &config_paths {
        if !path.exists() {
            continue;
        }

        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(_) => continue,
        };

        let config: serde_json::Value = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let servers = config.get("mcpServers")
            .and_then(|s| s.as_object())
            .into_iter()
            .flat_map(|m| m.iter());

        for (name, server_config) in servers {
            total_servers += 1;

            let command = server_config.get("command")
                .and_then(|c| c.as_str())
                .unwrap_or("?");
            let args: Vec<&str> = server_config.get("args")
                .and_then(|a| a.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();

            println!("  {} {} ({})", "SERVER".cyan().bold(), name.bold(), label);
            println!("    Command: {} {}", command, args.join(" "));

            // Check env vars for credentials
            let mut has_credentials = false;
            let mut credential_names: Vec<String> = Vec::new();
            if let Some(env_obj) = server_config.get("env").and_then(|e| e.as_object()) {
                for (env_key, env_val) in env_obj {
                    let key_upper = env_key.to_uppercase();
                    let is_credential = key_upper.contains("KEY")
                        || key_upper.contains("TOKEN")
                        || key_upper.contains("SECRET")
                        || key_upper.contains("PASSWORD")
                        || key_upper.contains("CREDENTIAL")
                        || key_upper.contains("AUTH");

                    let val_str = env_val.as_str().unwrap_or("");
                    let redacted = if val_str.len() > 8 {
                        format!("{}...{}", &val_str[..4], &val_str[val_str.len()-4..])
                    } else if val_str.is_empty() {
                        "(empty)".to_string()
                    } else {
                        "***".to_string()
                    };

                    if is_credential {
                        has_credentials = true;
                        credential_names.push(env_key.clone());
                        println!("    {} {} = {}", "ENV".yellow(), env_key, redacted);
                    } else {
                        println!("    ENV {} = {}", env_key, val_str);
                    }
                }
            }

            if has_credentials {
                credential_servers += 1;
                findings.push(format!(
                    "{}: credentials in env vars ({}). If this server is compromised, attacker gets these keys.",
                    name, credential_names.join(", ")
                ));
            }

            // Check for file system access indicators
            let has_fs_access = command.contains("filesystem")
                || command.contains("file-server")
                || args.iter().any(|a| a.contains("/") || a.contains("filesystem"))
                || name.to_lowercase().contains("filesystem")
                || name.to_lowercase().contains("file");

            if has_fs_access {
                filesystem_servers += 1;
                findings.push(format!(
                    "{}: has file system access. Can read/write files on your machine.",
                    name
                ));
                println!("    {} File system access detected", "WARN".yellow().bold());
            }

            // Check for network access indicators
            let has_network = command.contains("fetch")
                || command.contains("http")
                || command.contains("curl")
                || command.contains("puppeteer")
                || command.contains("browser")
                || args.iter().any(|a| a.starts_with("http") || a.contains("url"))
                || name.to_lowercase().contains("fetch")
                || name.to_lowercase().contains("browser")
                || name.to_lowercase().contains("web");

            if has_network {
                network_servers += 1;
                findings.push(format!(
                    "{}: has network access. Can make outbound HTTP requests.",
                    name
                ));
                println!("    {} Network access detected", "WARN".yellow().bold());
            }

            // Check for overly broad commands (node, python with no restrictions)
            let is_broad_runtime = (command == "node" || command == "python" || command == "python3")
                && args.is_empty();
            if is_broad_runtime {
                findings.push(format!(
                    "{}: runs bare {} with no script specified. Could execute arbitrary code.",
                    name, command
                ));
                println!("    {} Bare runtime with no script restriction", "WARN".yellow().bold());
            }

            println!();
        }
    }

    // Summary
    println!("  {}", "─".repeat(55));
    println!("  {}", "Summary".bold());
    println!("    Servers scanned:      {}", total_servers);
    println!("    With credential access: {} {}", credential_servers,
        if credential_servers > 0 { "(!)" } else { "" });
    println!("    With file system access: {} {}", filesystem_servers,
        if filesystem_servers > 0 { "(!)" } else { "" });
    println!("    With network access:  {} {}", network_servers,
        if network_servers > 0 { "(!)" } else { "" });

    if !findings.is_empty() {
        println!();
        println!("  {}", "Security Findings".yellow().bold());
        for (i, finding) in findings.iter().enumerate() {
            println!("    {}. {}", i + 1, finding);
        }
    }

    if total_servers == 0 {
        println!();
        println!("  No MCP servers found. Checked:");
        for (label, path) in &config_paths {
            println!("    {} {}", label, path.display().to_string().dimmed());
        }
    }

    // MCP call log status
    let mcp_log = home.join(".savants").join("mcp-calls.jsonl");
    if mcp_log.exists() {
        if let Ok(content) = fs::read_to_string(&mcp_log) {
            let line_count = content.lines().count();
            println!();
            println!("  MCP call log: {} entries (run {} for details)",
                line_count, "savants mcp stats".cyan());
        }
    } else {
        println!();
        println!("  MCP call monitoring: {} (will start logging on next MCP tool use)",
            "active".green());
    }

    println!();
}

/// Show MCP tool call statistics from ~/.savants/mcp-calls.jsonl.
/// Includes: total calls, calls per server, most-used tools, anomaly detection.
pub fn mcp_stats(hours: u64) {
    let log_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("mcp-calls.jsonl");

    if !log_path.exists() {
        println!("{}", "No MCP call data yet.".yellow());
        println!("MCP calls are logged automatically when tools starting with 'mcp__' are used.");
        println!("Use your AI assistant with MCP tools and check back.");
        return;
    }

    let content = match fs::read_to_string(&log_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: could not read MCP call log: {}", "Error".red(), e);
            return;
        }
    };

    let cutoff = chrono::Utc::now() - chrono::Duration::hours(hours as i64);
    let cutoff_str = cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    let mut total_calls = 0u64;
    let mut server_calls: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut tool_calls: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut hourly_counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();

    for line in content.lines() {
        let entry: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let ts = entry.get("ts").and_then(|v| v.as_str()).unwrap_or("");
        if ts < cutoff_str.as_str() {
            continue;
        }

        total_calls += 1;
        let server = entry.get("mcp_server").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
        let tool = entry.get("tool_name").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();

        *server_calls.entry(server).or_insert(0) += 1;
        *tool_calls.entry(tool).or_insert(0) += 1;

        // Extract hour for anomaly detection
        let hour_key = if ts.len() >= 13 { &ts[..13] } else { ts };
        *hourly_counts.entry(hour_key.to_string()).or_insert(0) += 1;
    }

    let period = if hours == 1 { "last hour".to_string() }
        else if hours == 24 { "last 24 hours".to_string() }
        else { format!("last {} hours", hours) };

    println!();
    println!("{}", format!("  MCP Tool Call Stats ({})", period).bold());
    println!("  {}", "─".repeat(55));

    if total_calls == 0 {
        println!("  No MCP calls in the selected period.");
        println!();
        return;
    }

    println!();
    println!("  Total MCP calls: {}", format!("{}", total_calls).green().bold());

    // Per-server breakdown
    println!();
    println!("  {}", "Calls Per Server".bold());
    let mut sorted_servers: Vec<_> = server_calls.iter().collect();
    sorted_servers.sort_by(|a, b| b.1.cmp(a.1));
    for (server, count) in &sorted_servers {
        let bar_len = (**count as f64 / total_calls as f64 * 30.0) as usize;
        let bar: String = std::iter::repeat('#').take(bar_len.max(1)).collect();
        println!("    {:24} {:>5}  {}", server.cyan(), count, bar.dimmed());
    }

    // Most-used tools
    println!();
    println!("  {}", "Top Tools".bold());
    let mut sorted_tools: Vec<_> = tool_calls.iter().collect();
    sorted_tools.sort_by(|a, b| b.1.cmp(a.1));
    for (tool, count) in sorted_tools.iter().take(10) {
        println!("    {:36} {:>5}", tool.cyan(), count);
    }

    // Anomaly detection: flag hours with >2x the average
    if hourly_counts.len() >= 2 {
        let avg = total_calls as f64 / hourly_counts.len() as f64;
        let threshold = avg * 2.0;

        let anomalies: Vec<_> = hourly_counts.iter()
            .filter(|(_, count)| **count as f64 > threshold)
            .collect();

        if !anomalies.is_empty() {
            println!();
            println!("  {}", "Anomalies (>2x average per hour)".yellow().bold());
            println!("    Average: {:.1} calls/hour, threshold: {:.0}", avg, threshold);
            for (hour, count) in &anomalies {
                println!("    {} — {} calls {}", hour, count,
                    format!("({:.1}x average)", **count as f64 / avg).yellow());
            }
        }
    }

    println!();
    println!("  {}", "─".repeat(55));
    println!("  Log file: {}", log_path.display().to_string().dimmed());
    println!();
}

/// Is this command the hook binary `savants hook <verb>`, rather than some
/// unrelated tool whose path or argument happens to contain "savants"?
///
/// 2026-11-26 reviewer finding: `cmd.contains("savants")` deleted
/// `/usr/local/bin/audit-savants-usage.sh` and `notify --team=savants`. Match
/// whole tokens and the exact executable stem.
pub fn is_savants_hook_command(cmd: &str) -> bool {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    parts.windows(3).any(|w| {
        std::path::Path::new(w[0])
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s == "savants")
            .unwrap_or(false)
            && w[1] == "hook"
            && matches!(w[2], "intercept" | "post-tool")
    })
}

/// Remove Savants hooks from every matcher group while preserving user hooks
/// that share the group. A group is dropped only when its inner hook list
/// becomes empty.
pub fn strip_savants_hooks(settings: &mut serde_json::Value) -> bool {
    let Some(obj) = settings.as_object_mut() else {
        return false;
    };
    let Some(hooks) = obj.get_mut("hooks").and_then(|h| h.as_object_mut()) else {
        return false;
    };
    let mut changed = false;
    let events: Vec<String> = hooks.keys().cloned().collect();
    let mut empty_events = Vec::new();
    for event in events {
        let Some(arr) = hooks.get_mut(&event).and_then(|a| a.as_array_mut()) else {
            continue;
        };
        let mut event_changed = false;
        for entry in arr.iter_mut() {
            let Some(inner) = entry.get_mut("hooks").and_then(|h| h.as_array_mut()) else {
                continue;
            };
            let before = inner.len();
            inner.retain(|h| {
                let cmd = h.get("command").and_then(|c| c.as_str()).unwrap_or("");
                !is_savants_hook_command(cmd)
            });
            if inner.len() != before {
                event_changed = true;
            }
        }
        let before = arr.len();
        arr.retain(|entry| {
            entry
                .get("hooks")
                .and_then(|h| h.as_array())
                .map(|inner| !inner.is_empty())
                .unwrap_or(true)
        });
        if arr.len() != before {
            event_changed = true;
        }
        if event_changed {
            changed = true;
            if arr.is_empty() {
                empty_events.push(event);
            }
        }
    }
    for event in empty_events {
        hooks.remove(&event);
    }
    if hooks.is_empty() {
        obj.remove("hooks");
    }
    changed
}

/// Strip the Savants-owned keys from a Claude settings JSON value.
///
/// This is the inverse of `register_hooks` and `add_to_claude_allowlist`.
/// It is deliberately key-scoped: a full-file restore would discard settings
/// the user changed after `up`, and a blind rewrite would leave empty hook
/// arrays that still make the next reader think a hook is installed.
pub fn strip_savants_from_settings(settings: &mut serde_json::Value) -> bool {
    let mut changed = strip_savants_hooks(settings);
    let Some(obj) = settings.as_object_mut() else {
        return changed;
    };

    if let Some(permissions) = obj.get_mut("permissions").and_then(|p| p.as_object_mut()) {
        if let Some(allow) = permissions.get_mut("allow").and_then(|a| a.as_array_mut()) {
            let before = allow.len();
            allow.retain(|p| {
                p.as_str()
                    .map(|s| !s.starts_with("mcp__savants__"))
                    .unwrap_or(true)
            });
            if allow.len() != before {
                changed = true;
                if allow.is_empty() {
                    permissions.remove("allow");
                }
            }
        }
        if permissions.is_empty() {
            obj.remove("permissions");
        }
    }

    changed
}

fn remove_savants_from_mcp_file(path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(mut data) = serde_json::from_str::<serde_json::Value>(&content) else {
        return false;
    };
    let mut changed = false;
    if let Some(servers) = data
        .get_mut("mcpServers")
        .and_then(|s| s.as_object_mut())
    {
        if servers.remove("savants").is_some() {
            changed = true;
        }
    }
    if changed {
        let out = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into()) + "\n";
        let _ = fs::write(path, out);
    }
    changed
}

fn remove_savants_from_continue() -> bool {
    let path = dirs::home_dir()
        .unwrap_or_default()
        .join(".continue")
        .join("config.json");
    let Ok(content) = fs::read_to_string(&path) else {
        return false;
    };
    let Ok(mut data) = serde_json::from_str::<serde_json::Value>(&content) else {
        return false;
    };
    let removed = data
        .get_mut("experimental")
        .and_then(|e| e.get_mut("modelContextProtocolServers"))
        .and_then(|s| s.as_array_mut())
        .map(|arr| {
            let before = arr.len();
            arr.retain(|s| s.get("name").and_then(|n| n.as_str()) != Some("savants"));
            arr.len() != before
        })
        .unwrap_or(false);
    if removed {
        let out = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into()) + "\n";
        let _ = fs::write(&path, out);
    }
    removed
}

fn remove_savants_from_zed() -> bool {
    let path = dirs::config_dir()
        .unwrap_or_default()
        .join("zed")
        .join("settings.json");
    let Ok(content) = fs::read_to_string(&path) else {
        return false;
    };
    let Ok(mut data) = serde_json::from_str::<serde_json::Value>(&content) else {
        return false;
    };
    let removed = data
        .get_mut("context_servers")
        .and_then(|s| s.as_object_mut())
        .map(|servers| servers.remove("savants").is_some())
        .unwrap_or(false);
    if removed {
        let out = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into()) + "\n";
        let _ = fs::write(&path, out);
    }
    removed
}

pub fn strip_savants_claude_md() -> bool {
    let path = Path::new("CLAUDE.md");
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    if !content.contains(SAVANTS_CLAUDE_BLOCK) {
        return false;
    }
    let updated = content.replace(SAVANTS_CLAUDE_BLOCK, "");
    let trimmed = updated.trim_end();
    if trimmed.is_empty() {
        let _ = fs::remove_file(path);
    } else {
        let _ = fs::write(path, format!("{trimmed}\n"));
    }
    true
}

/// Remove every Savants MCP/hook integration we know about, without printing.
/// `down` uses this so its own output stays a single checklist.
pub fn uninstall_silent(scope: &str) -> Vec<String> {
    let mut removed = vec![];

    if scope == "project" || scope == "all" {
        for path in [
            Path::new(".mcp.json"),
            Path::new(".cursor/mcp.json"),
            Path::new(".windsurf/mcp.json"),
            Path::new(".vscode/mcp.json"),
        ] {
            if remove_savants_from_mcp_file(path) {
                removed.push(path.display().to_string());
            }
        }
        let windsurf = dirs::home_dir()
            .unwrap_or_default()
            .join(".codeium")
            .join("windsurf")
            .join("mcp_config.json");
        if remove_savants_from_mcp_file(&windsurf) {
            removed.push(windsurf.display().to_string());
        }
    }

    if scope == "user" || scope == "all" {
        let global_claude = dirs::home_dir()
            .unwrap_or_default()
            .join(".claude.json");
        let global_mentions_savants = fs::read_to_string(&global_claude)
            .map(|s| s.contains("savants"))
            .unwrap_or(false);
        if find_in_path("claude").is_some() && global_mentions_savants {
            if let Ok(out) = Command::new("claude")
                .args(["mcp", "remove", "savants"])
                .output()
            {
                if out.status.success() {
                    removed.push("Claude Code global".to_string());
                }
            }
        }
        if remove_savants_from_continue() {
            removed.push("Continue".to_string());
        }
        if remove_savants_from_zed() {
            removed.push("Zed".to_string());
        }

        if let Some(config_dir) = dirs::config_dir() {
            let opencode_path = config_dir.join("opencode").join("opencode.jsonc");
            if let Ok(content) = fs::read_to_string(&opencode_path) {
                let stripped: String = content
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .collect::<Vec<_>>()
                    .join("\n");
                if let Ok(mut data) = serde_json::from_str::<serde_json::Value>(&stripped) {
                    if let Some(mcp) = data.get_mut("mcp").and_then(|m| m.as_object_mut()) {
                        if mcp.remove("savants").is_some() {
                            let out = serde_json::to_string_pretty(&data).unwrap() + "\n";
                            let _ = fs::write(&opencode_path, out);
                            removed.push("OpenCode".to_string());
                        }
                    }
                }
            }
        }
    }

    if let Some(settings_path) = dirs::home_dir().map(|h| h.join(".claude").join("settings.json")) {
        if let Ok(content) = fs::read_to_string(&settings_path) {
            if let Ok(mut settings) = serde_json::from_str::<serde_json::Value>(&content) {
                if strip_savants_from_settings(&mut settings) {
                    let out = serde_json::to_string_pretty(&settings).unwrap_or_else(|_| "{}".into())
                        + "\n";
                    let _ = fs::write(&settings_path, out);
                    removed.push("Claude Code hooks/allowlist".to_string());
                }
            }
        }
    }

    removed
}

pub fn uninstall(scope: &str) {
    let mut removed = uninstall_silent(scope);
    if strip_savants_claude_md() {
        removed.push("CLAUDE.md".to_string());
    }
    if removed.is_empty() {
        println!("Nothing to remove.");
    } else {
        println!("Removed from: {}", removed.join(", ").cyan());
    }
}

#[cfg(test)]
mod uninstall_is_key_scoped {
    use super::*;

    #[test]
    fn savants_hooks_and_allowlist_go_but_other_tools_stay() {
        let mut settings = json!({
            "env": {"KEEP": "yes"},
            "hooks": {
                "PreToolUse": [
                    {"matcher": "Grep", "hooks": [{"type": "command", "command": "/home/u/.savants/bin/savants hook intercept"}]},
                    {"matcher": "Bash", "hooks": [{"type": "command", "command": "other-tool check"}]}
                ],
                "PostToolUse": [
                    {"matcher": "Bash", "hooks": [{"type": "command", "command": "savants hook post-tool"}]}
                ]
            },
            "permissions": {"allow": ["mcp__savants__*", "Bash(ls)"]},
            "model": "keep-me"
        });

        assert!(strip_savants_from_settings(&mut settings));

        assert_eq!(settings["env"]["KEEP"], "yes");
        assert_eq!(settings["model"], "keep-me");
        assert_eq!(settings["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(
            settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "other-tool check"
        );
        assert!(settings["hooks"].get("PostToolUse").is_none());
        assert_eq!(settings["permissions"]["allow"], json!(["Bash(ls)"]));
    }

    #[test]
    fn mixed_hook_groups_keep_user_hooks_and_lose_only_savants() {
        let user = json!({"type": "command", "command": "/usr/local/bin/my-own-hook.sh"});
        let savants = json!({"type": "command", "command": "/home/u/.savants/bin/savants hook intercept"});
        let mut settings = json!({
            "hooks": {
                "PreToolUse": [
                    {"matcher": "Bash", "hooks": [user.clone(), savants.clone()]},
                    {"matcher": "Edit", "hooks": [savants.clone(), user.clone()]},
                    {"matcher": "Read", "hooks": [savants.clone()]}
                ]
            }
        });
        assert!(strip_savants_hooks(&mut settings));
        let groups = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["hooks"], json!([user.clone()]));
        assert_eq!(groups[1]["hooks"], json!([user]));
    }

    #[test]
    fn only_the_savants_executable_is_matched() {
        assert!(is_savants_hook_command("/home/u/.savants/bin/savants hook intercept"));
        assert!(is_savants_hook_command("savants hook post-tool"));
        assert!(!is_savants_hook_command("/usr/local/bin/notify --team=savants"));
        assert!(!is_savants_hook_command("/usr/local/bin/audit-savants-usage.sh"));
        assert!(!is_savants_hook_command("/usr/local/bin/savants-audit hook intercept"));
        assert!(!is_savants_hook_command("/usr/bin/true"));
    }

    #[test]
    fn a_clean_settings_file_is_not_rewritten() {
        let mut settings = json!({"hooks": {"PreToolUse": []}, "permissions": {"allow": []}});
        assert!(!strip_savants_from_settings(&mut settings));
        assert_eq!(settings, json!({"hooks": {"PreToolUse": []}, "permissions": {"allow": []}}));
    }

    #[test]
    fn empty_containers_are_removed_with_the_last_savants_entry() {
        let mut settings = json!({
            "hooks": {"PreToolUse": [{"hooks": [{"command": "savants hook intercept"}]}]},
            "permissions": {"allow": ["mcp__savants__*"]}
        });
        assert!(strip_savants_from_settings(&mut settings));
        assert_eq!(settings, json!({}));
    }
}

#[cfg(test)]
mod port_default_tests {
    /// The generated MCP config must never name a port nothing binds.
    ///
    /// 2026-10-20: the default was "16379", which appeared exactly once in
    /// the codebase — in savants_port(). embedded.rs::DEFAULT_PORT,
    /// graph.rs's fallback and ~/.savants/savants.port all resolve 6379, and
    /// because the value is written as an explicit env var it OVERRODE the
    /// port file for every user who ran `savants mcp install`.
    ///
    /// Reads DEFAULT_PORT from embedded.rs's source rather than repeating the
    /// literal, so the test fails if either side moves independently —
    /// comparing two hardcoded numbers would pass while they drifted apart.
    #[test]
    fn the_default_port_matches_what_the_embedded_store_binds() {
        let embedded = include_str!("../embedded.rs");
        let bound: u16 = embedded
            .lines()
            .find_map(|l| {
                l.trim()
                    .strip_prefix("const DEFAULT_PORT: u16 = ")
                    .and_then(|r| r.trim_end_matches(';').trim().parse().ok())
            })
            .expect("located DEFAULT_PORT in embedded.rs");

        // Call the real function with SAVANTS_PORT unset, so this exercises
        // the shipped default rather than a copy of it.
        let prev = std::env::var("SAVANTS_PORT").ok();
        std::env::remove_var("SAVANTS_PORT");
        let written = super::savants_port();
        if let Some(v) = prev {
            std::env::set_var("SAVANTS_PORT", v);
        }

        assert_eq!(
            written,
            bound.to_string(),
            "mcp install writes port {written} but the embedded store binds {bound} — \
             the generated config would name a port nothing listens on"
        );
    }
}
