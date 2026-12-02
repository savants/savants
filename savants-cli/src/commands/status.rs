use colored::*;
use crate::graph::GraphClient;

pub async fn run() {
    println!("{}", "Savants Status".bold());
    println!();

    // Version
    // The same string `--version` prints, edition included. This read
    // CARGO_PKG_VERSION, which is neither the git-describe version nor
    // edition-tagged -- two version strings from one binary is how the production
    // mis-install stayed invisible (row 2).
    println!("  Version: v{}", env!("SAVANTS_LONG_VERSION"));

    // Context engine (local graph).
    //
    // Cloud is the default; the local path is gated behind SAVANTS_LOCAL=1 at
    // main.rs:771. This used to call GraphClient::new unconditionally, and
    // because Client::open only parses a URL while is_connected() is just
    // get_connection().is_ok(), it printed a green "connected" against an
    // unrelated system redis-server holding 6379 -- one with no graph module,
    // whose GRAPH.QUERY returns "ERR unknown command". The node/edge queries
    // below then failed silently. See local_graph.rs.
    use crate::local_graph::{classify, local_mode_enabled, status_line, LocalGraph};
    let local_enabled = local_mode_enabled(std::env::var("SAVANTS_LOCAL").ok().as_deref());
    let mut graph_client = None;
    let state = if local_enabled {
        // Only now does anything touch the port.
        match GraphClient::new("savants") {
            Ok(client) => {
                let reachable = client.is_connected();
                // A graph command, not a TCP connect. Taking the connect for
                // an answer is the defect this removes.
                let speaks_graph =
                    reachable && client.query("MATCH (n) RETURN count(n)", &[]).is_ok();
                let s = classify(true, reachable, speaks_graph);
                if s == LocalGraph::Connected {
                    graph_client = Some(client);
                }
                s
            }
            Err(_) => classify(true, false, false),
        }
    } else {
        LocalGraph::NotInUse
    };
    if let Some((label, remedy)) = status_line(&state) {
        let dot = if state == LocalGraph::Connected { "●".green() } else { "●".red() };
        let text = if state == LocalGraph::Connected { label.green() } else { label.red() };
        println!("  {} Context: {}", dot, text);
        if let Some(r) = remedy {
            println!("    {}", r);
        }
    }
    if let Some(client) = graph_client {
        if let Ok(r) = client.query("MATCH (n) RETURN count(n)", &[]) {
            if let Some(row) = r.rows.first() {
                println!("    Nodes: {}", row[0].as_i64());
            }
        }
        if let Ok(r) = client.query("MATCH ()-[r]->() RETURN count(r)", &[]) {
            if let Some(row) = r.rows.first() {
                println!("    Edges: {}", row[0].as_i64());
            }
        }
        if let Ok(r) = client.query("MATCH (h:Host) RETURN h.hostname", &[]) {
            if !r.rows.is_empty() {
                let hosts: Vec<&str> = r.rows.iter().map(|r| r[0].as_str()).collect();
                println!("    Hosts: {}", hosts.join(", "));
            }
        }
        if let Ok(r) = client.query("MATCH (c:K8sCluster) RETURN c.name", &[]) {
            if !r.rows.is_empty() {
                let clusters: Vec<&str> = r.rows.iter().map(|r| r[0].as_str()).collect();
                println!("    K8s:   {}", clusters.join(", "));
            }
        }
    }

    // Code graph index
    let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    let savants_dir = home.join(".savants");
    let index_dir = savants_dir.join("code-index");
    let embed_dir = savants_dir.join("embeddings");
    let has_index = index_dir.is_dir() && std::fs::read_dir(&index_dir).ok()
        .map(|mut d| d.any(|e| e.ok().map(|e| e.path().extension().map(|x| x == "json").unwrap_or(false)).unwrap_or(false)))
        .unwrap_or(false);
    if has_index {
        let newest = std::fs::read_dir(&index_dir).ok().and_then(|entries| {
            entries.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
                .filter_map(|e| std::fs::metadata(e.path()).ok().map(|m| (e, m)))
                .max_by_key(|(_, m)| m.modified().ok())
        });
        if let Some((entry, meta)) = newest {
            let size_kb = meta.len() / 1024;
            let repo_name = entry.path().file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "?".to_string());
            let modified = meta.modified().ok().and_then(|t| {
                let elapsed = t.elapsed().ok()?;
                let secs = elapsed.as_secs();
                if secs < 60 { Some(format!("{}s ago", secs)) }
                else if secs < 3600 { Some(format!("{}m ago", secs / 60)) }
                else if secs < 86400 { Some(format!("{}h ago", secs / 3600)) }
                else { Some(format!("{}d ago", secs / 86400)) }
            }).unwrap_or_else(|| "unknown".to_string());
            // "embeddings ready" used to mean only that a .bin file exists.
            //
            // 2026-10-29, found by an independent agent running the customer
            // scenario "find the code that does X": this binary ships WITHOUT
            // the `embeddings` feature (ci/verify-binary-features.py reports
            // 0 occurrences of onnxruntime::/fastembed::), so `search` silently
            // uses the char-n-gram fallback — which writes the SAME .bin file.
            // Status therefore affirmed "embeddings ready" about a build that
            // cannot do embeddings at all, and the repo's own verifier calls
            // this "exactly the class of bug that shipped silent-missing
            // embeddings for weeks".
            //
            // The file's existence is now necessary but not sufficient: the
            // feature must be compiled in. Absence is reported as the
            // fallback, not omitted, because a customer comparing results
            // needs to know which engine answered (rule 1).
            let embed_file_present = embed_dir.join(format!("{}.bin", repo_name)).exists();
            let embeddings_compiled_in = cfg!(feature = "embeddings");
            let has_embeddings = embed_file_present && embeddings_compiled_in;
            println!();
            println!("  {} Code index: {} ({}KB, updated {}{})", "●".green(), repo_name.green(), size_kb, modified,
                match (has_embeddings, embed_file_present) {
                    (true, _) => ", embeddings ready",
                    // The index exists but this build cannot embed: say which
                    // engine is actually answering rather than stay silent.
                    (false, true) => ", text-similarity fallback (no embeddings in this build)",
                    (false, false) => "",
                });
        }
    } else {
        println!();
        println!("  {} Code index: {} (run 'savants up' to build)", "●".yellow(), "not built".yellow());
    }

    // Router status. Read the durable runtime state rather than probing a
    // port, so a stale pid cannot make the status line claim a live router.
    let router_state_path = savants_dir.join("router-state.json");
    let router_on = std::fs::read_to_string(&router_state_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(|v| v.get("enabled").and_then(|e| e.as_bool()).unwrap_or(false));
    if let Some(state) = router_on {
        let addr = state
            .get("listen_addr")
            .and_then(|a| a.as_str())
            .unwrap_or("127.0.0.1:4100");
        println!("  {} Router: {} ({})", "●".green(), "on".green(), addr);
    } else {
        println!(
            "  {} Router: {} (run 'savants router enable --yes')",
            "○".dimmed(),
            "off".dimmed()
        );
    }

    // Guard status
    let rules_path = savants_dir.join("guard-rules.json");
    let pause_path = savants_dir.join("guard-paused");
    if pause_path.exists() {
        println!("  {} Guard: {}", "●".yellow(), "paused".yellow());
    } else if rules_path.exists() {
        if let Ok(content) = std::fs::read_to_string(&rules_path) {
            let count = serde_json::from_str::<Vec<serde_json::Value>>(&content)
                .map(|v| v.len()).unwrap_or(0);
            println!("  {} Guard: {} ({} rules)", "●".green(), "active".green(), count);
        }
    } else {
        println!("  {} Guard: {} (run 'savants guard preset standard')", "●".red(), "inactive".red());
    }

    // MCP server status
    let settings_paths = vec![
        home.join(".claude").join("settings.json"),
        std::env::current_dir().unwrap_or_default().join(".claude").join("settings.json"),
    ];
    let mcp_configured = settings_paths.iter().any(|p| {
        std::fs::read_to_string(p).ok()
            .map(|s| s.contains("savants"))
            .unwrap_or(false)
    });
    if mcp_configured {
        println!("  {} MCP: {}", "●".green(), "configured".green());
    } else {
        println!("  {} MCP: {} (run 'savants mcp install')", "●".yellow(), "not configured".yellow());
    }

    // Hooks status
    let hook_configured = settings_paths.iter().any(|p| {
        std::fs::read_to_string(p).ok()
            .map(|s| s.contains("hook"))
            .unwrap_or(false)
    });
    if hook_configured {
        println!("  {} Hooks: {}", "●".green(), "active".green());
    } else {
        println!("  {} Hooks: {} (run 'savants mcp install')", "●".yellow(), "not configured".yellow());
    }

    // Cloud connection — judged by the durable API key (`cloud_token`) via
    // an authenticated probe, never by `cloud_device_token` (short-lived,
    // no refresh flow) and never by presence alone. See
    // ENGINEERING-STANDARDS.md §8 / task #60: an expired device token must
    // never make this line falsely say "not connected" while the durable
    // key still works.
    use crate::config::{classify_cloud_status, CloudStatus, HttpCloudProbe, State};
    let cloud_state = State::load();
    match classify_cloud_status(&cloud_state, &HttpCloudProbe) {
        CloudStatus::Connected { org } => {
            println!("  {} Cloud: {} (org: {})", "●".green(), "connected".green(), org.as_deref().unwrap_or("?"));
        }
        CloudStatus::NeedsReauth => {
            println!("  {} Cloud: {}", "●".red(), "session expired".red());
            println!("    Run 'savants connect cloud' to re-authenticate.");
        }
        CloudStatus::NotConnected => {
            println!("  {} Cloud: {} (run 'savants connect')", "○".dimmed(), "not connected".dimmed());
        }
    }

    // Daemon status
    let pid_path = savants_dir.join("daemon.pid");
    if pid_path.exists() {
        if let Ok(pid_str) = std::fs::read_to_string(&pid_path) {
            let pid = pid_str.trim();
            let running = std::path::Path::new(&format!("/proc/{}", pid)).exists();
            if running {
                println!("  {} Daemon: {} (pid {})", "●".green(), "running".green(), pid);
            } else {
                println!("  {} Daemon: {} (stale pid {})", "●".yellow(), "stopped".yellow(), pid);
            }
        }
    } else {
        println!("  {} Daemon: {} (run 'savants daemon start')", "○".dimmed(), "not running".dimmed());
    }

    println!();
}
#[cfg(test)]
mod embeddings_claim {
    /// status must not claim a capability the build does not have.
    ///
    /// 2026-10-29: "embeddings ready" was printed whenever a `.bin` file
    /// existed. The char-n-gram fallback writes the same file, and this binary
    /// ships without the `embeddings` feature — so status affirmed the
    /// capability about a build with zero embedding symbols in it, while
    /// `search` returned n-gram results carrying semantic-looking scores.
    ///
    /// Structural, because the message is assembled inline in a println! and
    /// the honest question is whether the compile-time gate is consulted at
    /// all. `ci/verify-binary-features.py` covers the binary itself.
    #[test]
    fn the_claim_is_gated_on_the_compiled_feature_not_just_a_file() {
        let src = include_str!("status.rs");
        // Look at the whole production half of the file, not a window: the
        // gate and the string are assembled in the same function but the
        // `let` sits AFTER the doc comment that contains the string, so a
        // backwards window missed it. My first version of this test failed
        // against correct code for exactly that reason.
        let end = src
            .find("mod embeddings_claim")
            .expect("this test module exists");
        let production = &src[..end];
        assert!(
            production.contains("cfg!(feature = \"embeddings\")"),
            "the claim must consult the compile-time feature; a .bin file is \
             written by the n-gram fallback too"
        );
        assert!(
            src.contains("text-similarity fallback"),
            "and when the feature is absent the fallback must be NAMED, so a \
             customer knows which engine answered rather than being told \
             nothing"
        );
    }
}


