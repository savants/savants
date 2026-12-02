//! Savants daemon — single process that watches all infrastructure.
//!
//! Like dockerd or tailscaled: one daemon, manages everything.
//!
//!   savants daemon start     # start in background
//!   savants daemon status    # show what's being watched
//!   savants daemon stop      # graceful shutdown
//!   savants daemon logs      # tail the daemon log

use colored::*;
use std::time::{SystemTime, UNIX_EPOCH};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn daemon_pid_file() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join(".savants").join("daemon.pid")
}

fn daemon_log_file() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join(".savants").join("daemon.log")
}

#[cfg(unix)]
fn is_process_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{}", pid)).exists()
}

#[cfg(not(unix))]
fn is_process_alive(pid: u32) -> bool {
    // On Windows, use tasklist to check if the process exists
    Command::new("tasklist")
        .args(["/FI", &format!("PID eq {}", pid), "/NH"])
        .output()
        .map(|o| {
            let out = String::from_utf8_lossy(&o.stdout);
            out.contains(&pid.to_string())
        })
        .unwrap_or(false)
}

fn is_daemon_running() -> Option<u32> {
    let pid_file = daemon_pid_file();
    if !pid_file.exists() { return None; }
    let pid: u32 = fs::read_to_string(&pid_file).ok()?.trim().parse().ok()?;
    // Check if process is alive
    if is_process_alive(pid) {
        Some(pid)
    } else {
        let _ = fs::remove_file(&pid_file);
        None
    }
}

pub fn start() {
    if let Some(pid) = is_daemon_running() {
        println!("Savants daemon already running (pid {})", pid);
        return;
    }

    println!("{}", "Starting Savants daemon...".bold());

    // Ensure the graph engine is running first
    let embedded = crate::embedded::EmbeddedEngine::new();
    match embedded.ensure_running() {
        Ok(true) => println!("  {} Memory engine: started", "●".green()),
        Ok(false) => println!("  {} Memory engine: already running", "●".green()),
        Err(e) => {
            eprintln!("  {} Memory engine: {}", "●".red(), e);
            return;
        }
    }

    let log_file = daemon_log_file();
    let savants_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("savants"));

    // The daemon is just `savants daemon run` in the background
    // Forward ALL current env vars so Gotify/webhook config is preserved
    let log = fs::File::create(&log_file).expect("Cannot create daemon log");
    let mut cmd = Command::new(&savants_bin);
    cmd.args(["daemon", "run"])
        .env("SAVANTS_PORT", embedded.port.to_string())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .stdin(Stdio::null());

    // Forward alert config env vars
    for key in &["SAVANTS_GOTIFY_URL", "SAVANTS_GOTIFY_TOKEN", "SAVANTS_WEBHOOK_URL",
                 "SAVANTS_SLACK_WEBHOOK_URL", "SAVANTS_SLACK_BOT_TOKEN",
                 "SAVANTS_SLACK_USER_TOKEN", "SAVANTS_SLACK_COOKIE", "SAVANTS_SLACK_CHANNEL",
                 "SAVANTS_SENTRY_TOKEN", "SAVANTS_SENTRY_ORG",
                 "SAVANTS_JIRA_URL", "SAVANTS_JIRA_USER", "SAVANTS_JIRA_TOKEN", "SAVANTS_JIRA_PROJECT",
                 "SAVANTS_GITHUB_REPO", "GITHUB_TOKEN", "GH_TOKEN",
                 "KUBECONFIG", "HOME", "PATH", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY",
                 "AWS_DEFAULT_REGION", "GOOGLE_APPLICATION_CREDENTIALS"] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }

    // Outlive the shell that started us: see crate::daemonize.
    #[cfg(unix)]
    crate::daemonize::detach_into_new_session(&mut cmd);

    let child = cmd.spawn().expect("Failed to start daemon");

    let pid = child.id();
    fs::write(daemon_pid_file(), pid.to_string()).expect("Cannot write pid file");

    println!("  {} Daemon started (pid {})", "●".green(), pid);
    println!("  Log: {}", log_file.display());
    println!();
    println!("The daemon will automatically discover and watch:");
    println!("  - All K8s clusters in your kubeconfig");
    println!("  - Host metrics (every 30s)");
    println!("  - eBPF security probes (if running as root)");
    println!();
    println!("Check status: {}", "savants daemon status".cyan());
    println!("View logs:    {}", "savants daemon logs".cyan());
    println!("Stop:         {}", "savants daemon stop".cyan());
}

pub fn stop() {
    match stop_quiet() {
        Some(pid) => println!("Savants daemon stopped (pid {})", pid),
        None => println!("Savants daemon is not running."),
    }
}

/// The teardown without the prose, for `savants down` and JSON output.
pub fn stop_quiet() -> Option<u32> {
    let pid = is_daemon_running()?;
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as i32, libc::SIGTERM); }
    }
    #[cfg(not(unix))]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .output();
    }
    let _ = fs::remove_file(daemon_pid_file());
    Some(pid)
}

pub fn status() {
    match is_daemon_running() {
        Some(pid) => {
            println!("{} Savants daemon: {} (pid {})", "●".green(), "running".green(), pid);
            println!();

            // Show what's being watched by querying the graph
            let state = crate::config::State::load();
            if let Ok(client) = crate::graph::GraphClient::new(&state.graph_name()) {
                // Hosts
                if let Ok(r) = client.query("MATCH (h:Host) RETURN h.hostname, h.cpu_percent, h.memory_percent", &[]) {
                    println!("{}:", "Hosts".bold());
                    for row in &r.rows {
                        println!("  {} — CPU {:.0}%, Memory {:.0}%",
                            row[0].as_str(), row[1].as_f64(), row[2].as_f64());
                    }
                }

                // Clusters (dynamically discovered from graph)
                println!();
                println!("{}:", "Clusters".bold());
                for graph_name in &client.discover_cluster_graphs() {
                    let cluster = graph_name.replace("_", "-");
                    if let Ok(cc) = crate::graph::GraphClient::new(graph_name) {
                        if let Ok(r) = cc.query("MATCH (p:K8sPod) RETURN p.status, count(p) ORDER BY count(p) DESC", &[]) {
                            if !r.rows.is_empty() {
                                let status_str: String = r.rows.iter()
                                    .map(|r| format!("{} {}", r[1].as_i64(), r[0].as_str()))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                println!("  {} — {}", cluster.cyan(), status_str);
                            }
                        }
                    }
                }

                // eBPF
                println!();
                if let Ok(r) = client.query("MATCH (e:KernelSecurityEvent) RETURN count(e)", &[]) {
                    let count = r.rows.first().map(|r| r[0].as_i64()).unwrap_or(0);
                    if count > 0 {
                        println!("{}: {} events captured", "eBPF".bold(), count);
                    } else {
                        println!("{}: no events (not running or no activity)", "eBPF".bold());
                    }
                }
            }
        }
        None => {
            println!("{} Savants daemon: {}", "●".red(), "not running".red());
            println!("Start with: {}", "savants daemon start".cyan());
        }
    }
}

pub fn logs() {
    let log_file = daemon_log_file();
    if !log_file.exists() {
        println!("No daemon log found. Start the daemon first.");
        return;
    }
    // Tail the log
    let _ = Command::new("tail")
        .args(["-f", "-n", "50"])
        .arg(&log_file)
        .status();
}

/// The actual daemon loop — called by `savants daemon run`.
/// Discovers clusters, starts watchers, monitors host, runs forever.
pub async fn run() {
    println!("Savants daemon starting...");

    let state = crate::config::State::load();
    let port = state.graph_port();
    std::env::set_var("SAVANTS_PORT", port.to_string());

    // Discover K8s clusters from kubeconfig
    let clusters = discover_kubeconfig_clusters();
    println!("Found {} K8s clusters: {:?}", clusters.len(), clusters);

    // Start host monitoring loop in a dedicated thread (GraphClient isn't Send)
    std::thread::spawn(|| {
        loop {
            let state = crate::config::State::load();
            if let Ok(client) = crate::graph::GraphClient::new(&state.graph_name()) {
                let ingestor = crate::host::HostIngestor::new(client, None, 20);
                let stats = ingestor.snapshot();
                println!("[host] {}", stats.summary().lines().next().unwrap_or(""));
            }
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
    });

    // Start K8s snapshot loops in dedicated threads
    // (GraphClient isn't Send, so we use OS threads + per-thread tokio runtimes)
    for cluster in &clusters {
        let cluster = cluster.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                loop {
                    println!("[k8s] Snapshot for {}...", cluster);
                    match crate::k8s::K8sIngestor::kube_client_from_kubeconfig(Some(&cluster)).await {
                        Ok(kube_client) => {
                            let graph_name = crate::config::State::cluster_graph_name(&cluster);
                            match crate::graph::GraphClient::new(&graph_name) {
                                Ok(graph) => {
                                    let ingestor = crate::k8s::K8sIngestor::new(
                                        graph, cluster.clone(), kube_client
                                    );
                                    let stats = ingestor.snapshot().await;
                                    println!("[k8s] {} — {}", cluster,
                                        stats.summary().lines().next().unwrap_or(""));
                                }
                                Err(e) => println!("[k8s] {} context engine error: {}", cluster, e),
                            }
                        }
                        Err(e) => println!("[k8s] {} connect error: {}", cluster, e),
                    }
                    // Re-snapshot every 60s
                    tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
                }
            });
        });
    }

    // Start alert + repo + AWS monitoring thread
    let alert_clusters = clusters.clone();
    std::thread::spawn(move || {
        let alert_config = crate::alerts::AlertConfig::from_env();
        if alert_config.is_configured() {
            println!("[alerts] Gotify/webhook alerting enabled");
        }

        // Discover git repos to watch
        let repo_paths = discover_git_repos();
        let mut repo_watchers: Vec<super::watch_repo::RepoWatcher> = repo_paths
            .iter()
            .map(|(path, branch)| {
                println!("[repo] Watching {} (branch: {})", path, branch);
                super::watch_repo::RepoWatcher::new(path, branch)
            })
            .collect();

        loop {
            // 1. Check alerts (graph-based: CrashLoop, disk, security, WiFi)
            //
            // Alerts MUST run against every graph the daemon writes, not
            // just the default one. The k8s thread writes pods to
            // cluster_graph_name(&cluster); alerts.rs matches (p:K8sPod)
            // and -[:CAUSED_BY]->. Querying only state.graph_name() meant
            // those matched nothing in daemon-only mode and silence read
            // as health.
            let state = crate::config::State::load();
            let mut alert_graphs = vec![state.graph_name()];
            for c in &alert_clusters {
                let g = crate::config::State::cluster_graph_name(c);
                if !alert_graphs.contains(&g) { alert_graphs.push(g); }
            }
            for gname in &alert_graphs {
                if let Ok(client) = crate::graph::GraphClient::new(gname) {
                    crate::alerts::check_and_alert(&client, &alert_config);
                }
            }

            // 2. Poll repos for new commits
            for watcher in &mut repo_watchers {
                if watcher.poll() {
                    let repo_name = detect_repo_name_for_watch(&watcher.repo_path);

                    // New commits detected — notify
                    if alert_config.is_configured() {
                        let title = format!("New commits in {}", watcher.repo_path.rsplit('/').next().unwrap_or("repo"));
                        let msg = format!("Code changes detected. Re-indexing recommended.");
                        fire_gotify(&alert_config, &title, &msg, 3);
                    }

                    // Task #62: keep the CLOUD graph fresh at HEAD, not just
                    // the local one. the workspace (and any agent using `savants
                    // serve` cloud-proxy mode) queries api.savants.cloud,
                    // not this host's local FalkorDB — without this, the
                    // cloud graph only ever got indexed once (on a repo's
                    // first-ever tool call) and drifted further from HEAD
                    // every day after. Only fires for repos explicitly
                    // configured via SAVANTS_CLOUD_REINDEX_REPOS (defaults
                    // to the default repos — see cloud_freshness.rs), and only
                    // when a durable cloud API key is available; otherwise
                    // this is a silent no-op (never blocks the local path).
                    if let Some(new_sha) = watcher.head_sha() {
                        maybe_reindex_cloud_graph(&alert_config, &watcher.repo_path, &repo_name, &new_sha);
                    }
                }
            }

            // 3. Check AWS health (lightweight — just API status calls)
            check_aws_health(&alert_config);

            std::thread::sleep(std::time::Duration::from_secs(60)); // check every minute
        }
    });

    // Start Slack ingestion thread (observe mode — read only, never posts)
    if let Some(slack) = crate::slack::SlackIngestor::from_env() {
        let graph_name_slack = crate::config::State::load().graph_name();
        std::thread::spawn(move || {
            println!("[slack] Slack integration active (observe mode)");

            // First run: backfill last 7 days (or full history if no prior data)
            let state = crate::config::State::load();
            let savants_home = dirs::home_dir().unwrap_or_default().join(".savants");
            let slack_cursor_file = savants_home.join("slack-cursor.txt");

            let since_ts = if slack_cursor_file.exists() {
                std::fs::read_to_string(&slack_cursor_file)
                    .ok()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .unwrap_or(0.0)
            } else {
                // First run: backfill last 7 days
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
                now - (7.0 * 86400.0)
            };

            if let Ok(graph) = crate::graph::GraphClient::new(&graph_name_slack) {
                let stats = slack.ingest(&graph, since_ts);
                println!("[slack] Initial ingest: {}", stats.summary());

                // Resolve user names and detect activity staleness
                slack.resolve_users(&graph);
                crate::slack::SlackIngestor::update_activity_status(&graph);
            }

            // Save cursor
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
            let _ = std::fs::write(&slack_cursor_file, format!("{}", now));

            // Then poll for new messages every 5 minutes
            loop {
                std::thread::sleep(std::time::Duration::from_secs(300));

                let since = std::fs::read_to_string(&slack_cursor_file)
                    .ok()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .unwrap_or(0.0);

                if let Ok(graph) = crate::graph::GraphClient::new(&graph_name_slack) {
                    let stats = slack.ingest(&graph, since);
                    if stats.messages > 0 {
                        println!("[slack] Poll: {}", stats.summary());
                        slack.resolve_users(&graph);
                    }
                }

                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
                let _ = std::fs::write(&slack_cursor_file, format!("{}", now));
            }
        });
    } else {
        println!("[slack] Not configured (set SAVANTS_SLACK_USER_TOKEN to enable)");
    }

    // Start Sentry ingestion thread (every 10 minutes)
    if let Some(sentry) = crate::sentry::SentryIngestor::from_env() {
        let graph_name_sentry = crate::config::State::load().graph_name();
        let repo_name = std::env::var("SAVANTS_GITHUB_REPO")
            .map(|r| r.split('/').last().unwrap_or("unknown").to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        std::thread::spawn(move || {
            println!("[sentry] Sentry integration active");
            loop {
                if let Ok(graph) = crate::graph::GraphClient::new(&graph_name_sentry) {
                    let stats = sentry.ingest(&graph, &repo_name);
                    if stats.issues > 0 {
                        println!("[sentry] {}", stats.summary());
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(600)); // 10 min
            }
        });
    } else {
        println!("[sentry] Not configured (set SAVANTS_SENTRY_TOKEN + SAVANTS_SENTRY_ORG)");
    }

    // Start Jira ingestion thread (every 15 minutes)
    if let Some(jira) = crate::jira::JiraIngestor::from_env() {
        let graph_name_jira = crate::config::State::load().graph_name();
        std::thread::spawn(move || {
            println!("[jira] Jira integration active");
            loop {
                if let Ok(graph) = crate::graph::GraphClient::new(&graph_name_jira) {
                    let stats = jira.ingest(&graph);
                    if stats.tickets > 0 {
                        println!("[jira] {}", stats.summary());
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(900)); // 15 min
            }
        });
    } else {
        println!("[jira] Not configured (set SAVANTS_JIRA_URL + SAVANTS_JIRA_USER + SAVANTS_JIRA_TOKEN)");
    }

    // Start GitHub PR ingestion thread (every 10 minutes)
    if let Some(gh) = crate::github::GitHubIngestor::from_env() {
        let graph_name_gh = crate::config::State::load().graph_name();
        std::thread::spawn(move || {
            println!("[github] GitHub PR integration active");
            loop {
                if let Ok(graph) = crate::graph::GraphClient::new(&graph_name_gh) {
                    let stats = gh.ingest(&graph);
                    if stats.prs > 0 {
                        println!("[github] {}", stats.summary());
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(600)); // 10 min
            }
        });
    } else {
        println!("[github] Not configured (set SAVANTS_GITHUB_REPO)");
    }

    // Start cloud cost ingestion thread (every 6 hours)
    std::thread::spawn(|| {
        // Run immediately on startup, then every 6 hours
        loop {
            let state = crate::config::State::load();
            if let Ok(client) = crate::graph::GraphClient::new(&state.graph_name()) {
                // GCP: auto-discover projects and billing exports
                let gcp_configs = crate::cloud_cost::discover_gcp_billing();
                for (project, dataset, table) in &gcp_configs {
                    match crate::cloud_cost::ingest_gcp_costs(&client, project, dataset, table) {
                        Ok(n) => println!("[cost] GCP {}: {} services ingested", project, n),
                        Err(e) => println!("[cost] GCP {} error: {}", project, e),
                    }
                }
                if gcp_configs.is_empty() {
                    // No BigQuery export — fall back to API-based estimation
                    let projects_output = Command::new("gcloud")
                        .args(["projects", "list", "--format=value(projectId)"])
                        .output();
                    if let Ok(o) = projects_output {
                        if o.status.success() {
                            for project in String::from_utf8_lossy(&o.stdout).lines() {
                                let project = project.trim();
                                if project.is_empty() { continue; }
                                let _ = crate::cloud_cost::setup_billing_export(project);
                                match crate::cloud_cost::ingest_gcp_costs_api(&client, project) {
                                    Ok(n) => println!("[cost] GCP {} (estimated): {} resources", project, n),
                                    Err(e) => println!("[cost] GCP {} skip: {}", project, e),
                                }
                            }
                        }
                    }
                }

                // AWS: auto-discovers from configured profile
                match crate::cloud_cost::ingest_aws_costs(&client) {
                    Ok(n) => println!("[cost] AWS: {} services ingested", n),
                    Err(e) => println!("[cost] AWS: {}", e),
                }

                // Check for cost anomalies
                let anomalies = crate::cloud_cost::check_cost_anomalies(&client);
                for (_service, _cost, msg) in &anomalies {
                    println!("[cost] ⚠️ {}", msg);
                }
            }

            std::thread::sleep(std::time::Duration::from_secs(6 * 3600));
        }
    });

    // Wait forever (or until Ctrl-C)
    println!("Daemon running. Ctrl-C to stop.");
    tokio::signal::ctrl_c().await.ok();
    println!("Daemon shutting down...");
}

fn discover_git_repos() -> Vec<(String, String)> {
    // Discover repos from SAVANTS_WATCH_REPOS env var (comma-separated path:branch pairs)
    // or by scanning common directories for .git folders.
    if let Ok(repos_env) = std::env::var("SAVANTS_WATCH_REPOS") {
        return repos_env.split(',')
            .filter_map(|entry| {
                let parts: Vec<&str> = entry.trim().splitn(2, ':').collect();
                if parts.is_empty() { return None; }
                let path = parts[0].trim();
                let branch = parts.get(1).map(|s| s.trim()).unwrap_or("main");
                if Path::new(path).join(".git").exists() {
                    Some((path.to_string(), branch.to_string()))
                } else {
                    None
                }
            })
            .collect();
    }

    // Auto-discover: scan ~/git for repos (1-2 levels deep)
    let mut repos = vec![];
    let home = dirs::home_dir().unwrap_or_default();
    let git_dir = home.join("git");
    if git_dir.is_dir() {
        for org_entry in std::fs::read_dir(&git_dir).into_iter().flatten().flatten() {
            let org_path = org_entry.path();
            if org_path.join(".git").exists() {
                repos.push((org_path.to_string_lossy().to_string(), detect_default_branch(&org_path)));
            } else if org_path.is_dir() {
                for repo_entry in std::fs::read_dir(&org_path).into_iter().flatten().flatten() {
                    let repo_path = repo_entry.path();
                    if repo_path.join(".git").exists() {
                        repos.push((repo_path.to_string_lossy().to_string(), detect_default_branch(&repo_path)));
                    }
                }
            }
        }
    }
    repos
}

#[cfg(test)]
mod watch_discovery_covers_the_repo_we_edit {
    use super::*;

    /// The cloud-reindex allowlist is only half the chain. It is consulted
    /// by `maybe_reindex_cloud_graph`, which only runs for repos the daemon
    /// is WATCHING -- so adding `savants` to the allowlist does nothing
    /// unless discovery also finds this repo.
    ///
    /// 2026-10-27: discovery does find it (auto-scan of ~/git, two levels),
    /// and the branch comes from `.git/HEAD` rather than a hardcoded "main"
    /// -- which matters here, because this work happens on
    /// `integrate/unified-main`. A watcher pinned to "main" would poll a
    /// branch that never moves and report no new commits forever, which is
    /// rule 1 again: silence read as "nothing changed".
    #[test]
    fn the_watched_branch_comes_from_git_head_not_a_hardcoded_main() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .to_path_buf();
        assert!(
            root.join(".git").exists(),
            "located {} as a git repo",
            root.display()
        );

        let detected = detect_default_branch(&root);
        let actual = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&root)
            .output()
            .expect("git rev-parse ran");
        let actual = String::from_utf8_lossy(&actual.stdout).trim().to_string();

        assert!(!actual.is_empty(), "git reported a branch name");
        // A release/tag checkout is detached, so git reports "HEAD" and
        // there is no branch for the daemon to watch. The main fallback is
        // the only sensible default there; the branch assertion is only
        // meaningful in a real working checkout.
        if actual == "HEAD" {
            return;
        }
        assert_eq!(
            detected, actual,
            "the daemon must watch the branch we are actually on, not \"main\""
        );
    }

    /// Discovery must find this repo by auto-scan, with no env var set.
    /// Guarded on the conventional layout rather than skipped silently
    /// (rule 2): if the layout does not match, the assertion above still
    /// carried the branch contract.
    #[test]
    fn auto_discovery_finds_this_repo_without_any_env_configuration() {
        if std::env::var("SAVANTS_WATCH_REPOS").is_ok() {
            // An explicit list overrides auto-scan by design; this test is
            // about the default path, so assert the override is honoured
            // instead of asserting nothing.
            let found = discover_git_repos();
            assert!(
                found.iter().all(|(p, _)| std::path::Path::new(p).join(".git").exists()),
                "every explicitly listed repo must be a real git repo"
            );
            return;
        }

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .canonicalize()
            .expect("canonical workspace root");
        let home = dirs::home_dir().unwrap_or_default();
        if !root.starts_with(home.join("git")) {
            eprintln!(
                "note: {} is outside ~/git, auto-scan arm not exercised",
                root.display()
            );
            return;
        }

        let found = discover_git_repos();
        assert!(
            found.iter().any(|(p, _)| {
                std::path::Path::new(p)
                    .canonicalize()
                    .map(|c| c == root)
                    .unwrap_or(false)
            }),
            "auto-discovery must find {} -- the cloud-reindex allowlist is \
             inert for a repo the daemon never polls. Found: {:?}",
            root.display(),
            found.iter().map(|(p, _)| p).collect::<Vec<_>>()
        );
    }
}

fn detect_default_branch(repo_path: &Path) -> String {
    // Read .git/HEAD for a normal checkout.
    let head = repo_path.join(".git/HEAD");
    if let Ok(content) = std::fs::read_to_string(&head) {
        if let Some(branch) = content.trim().strip_prefix("ref: refs/heads/") {
            return branch.to_string();
        }
    }
    // In a linked worktree `.git` is a file, not a directory. Asking git is
    // the portable answer; falling back to "main" made `savants daemon`
    // watch a branch that never moves and made the worktree test red.
    if let Ok(output) = Command::new("git")
        .args(["symbolic-ref", "--short", "HEAD"])
        .current_dir(repo_path)
        .output()
    {
        if output.status.success() {
            let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !branch.is_empty() {
                return branch;
            }
        }
    }
    "main".to_string()
}

/// Repo name from the git remote origin basename, falling back to the dir
/// name. Mirrors `mcp::cloud_proxy::CloudProxyServer::detect_repo_name` so
/// the daemon's push-triggered cloud reindex agrees with what an MCP call
/// from this same repo would resolve to (both must land on the SAME cloud
/// project slug/name, or the daemon would stamp `indexed_sha` on a project
/// no agent is actually querying).
fn detect_repo_name_for_watch(repo_path: &str) -> String {
    if let Ok(output) = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(repo_path)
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
    std::fs::canonicalize(repo_path)
        .unwrap_or_else(|_| PathBuf::from(repo_path))
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

/// Task #62 (P0-a): if `repo_name` is configured for automatic cloud
/// reindex (`SAVANTS_CLOUD_REINDEX_REPOS`, defaults to the default repos) and
/// a durable cloud API key is available, push `repo_path`'s current state
/// to the cloud graph and record `new_sha` as `indexed_sha`. A no-op
/// (silent, by design) when the repo isn't configured or no cloud
/// credentials are available — this must never block or fail the local
/// watch loop, which has already done its job by this point.
fn maybe_reindex_cloud_graph(alert_config: &crate::alerts::AlertConfig, repo_path: &str, repo_name: &str, new_sha: &str) {
    let cloud_repos = crate::cloud_freshness::parse_cloud_reindex_repos(
        std::env::var("SAVANTS_CLOUD_REINDEX_REPOS").ok().as_deref(),
    );
    if !cloud_repos.contains(repo_name) {
        return;
    }

    let cloud_url = std::env::var("SAVANTS_CLOUD_URL")
        .unwrap_or_else(|_| "https://api.savants.cloud".to_string());
    let api_key = match crate::config::State::load().cloud_token() {
        Some(k) if !k.is_empty() => k,
        _ => {
            eprintln!("[repo] {} is configured for cloud reindex but no cloud API key is available \
                (run `savants connect cloud`) — skipping this cycle.", repo_name);
            return;
        }
    };

    let reindexer = crate::cloud_freshness::HttpCloudReindexer { cloud_url: &cloud_url, api_key: &api_key };
    match crate::cloud_freshness::on_new_commits(&reindexer, &cloud_repos, repo_path, repo_name, new_sha) {
        crate::cloud_freshness::ReindexTrigger::Succeeded { sha } => {
            let short = &sha[..sha.len().min(8)];
            println!("[repo] Cloud graph for {} reindexed to {}", repo_name, short);
            if alert_config.is_configured() {
                fire_gotify(alert_config, &format!("Cloud graph refreshed: {}", repo_name),
                    &format!("indexed_sha now {}", short), 3);
            }
        }
        crate::cloud_freshness::ReindexTrigger::Failed { error } => {
            eprintln!("[repo] Cloud reindex FAILED for {}: {}", repo_name, error);
            if alert_config.is_configured() {
                fire_gotify(alert_config, &format!("Cloud reindex FAILED: {}", repo_name), &error, 6);
            }
        }
        crate::cloud_freshness::ReindexTrigger::NotConfigured => {
            // Shouldn't happen (we just checked contains()), but never treat
            // it as an error if it does.
        }
    }
}

fn fire_gotify(config: &crate::alerts::AlertConfig, title: &str, message: &str, priority: u8) {
    if let (Some(url), Some(token)) = (&config.gotify_url, &config.gotify_token) {
        let url = format!("{}/message?token={}", url, token);
        let body = serde_json::json!({
            "title": format!("Savants: {}", title),
            "message": message,
            "priority": priority,
        });
        let _ = std::thread::spawn(move || {
            let client = reqwest::blocking::Client::new();
            let _ = client.post(&url)
                .json(&body)
                .timeout(std::time::Duration::from_secs(5))
                .send();
        });
    }
}

fn check_aws_health(config: &crate::alerts::AlertConfig) {
    // Discover EKS clusters dynamically via AWS CLI
    let cluster_output = Command::new("aws")
        .args(["eks", "list-clusters", "--query", "clusters[]", "--output", "text"])
        .output();
    let clusters: Vec<String> = match cluster_output {
        Ok(o) => String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(_) => vec![],
    };

    for cluster in &clusters {
        let output = Command::new("aws")
            .args(["eks", "describe-cluster", "--name", cluster,
                   "--query", "cluster.status", "--output", "text"])
            .output();
        if let Ok(o) = output {
            let status = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !status.is_empty() && status != "ACTIVE" {
                fire_gotify(config, &format!("EKS {} unhealthy", cluster), &format!("Status: {}", status), 8);
            }
        }
    }

    // Check RDS health
    let output = Command::new("aws")
        .args(["rds", "describe-db-instances",
               "--query", "DBInstances[?DBInstanceStatus!=`available`].{Name:DBInstanceIdentifier,Status:DBInstanceStatus}",
               "--output", "text"])
        .output();
    if let Ok(o) = output {
        let unhealthy = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !unhealthy.is_empty() {
            fire_gotify(config, "RDS unhealthy", &unhealthy, 8);
        }
    }

    // Check CloudWatch alarms in ALARM state
    let output = Command::new("aws")
        .args(["cloudwatch", "describe-alarms", "--state-value", "ALARM",
               "--query", "MetricAlarms[].AlarmName", "--output", "text"])
        .output();
    if let Ok(o) = output {
        let alarms = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !alarms.is_empty() {
            fire_gotify(config, "CloudWatch ALARM", &alarms, 8);
        }
    }
}

fn discover_kubeconfig_clusters() -> Vec<String> {
    let kube_config = dirs::home_dir()
        .map(|h| h.join(".kube/config"))
        .filter(|p| p.exists());

    let Some(config_path) = kube_config else { return vec![]; };
    let content = fs::read_to_string(&config_path).unwrap_or_default();

    let mut contexts = vec![];
    let mut in_contexts = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "contexts:" {
            in_contexts = true;
            continue;
        }
        if in_contexts && trimmed.starts_with("- name:") {
            let name = trimmed.trim_start_matches("- name:").trim().trim_matches('"');
            // Skip known-dead clusters
            if name.contains("do-sfo3") { continue; }
            contexts.push(name.to_string());
        }
        if in_contexts && !trimmed.is_empty() && !trimmed.starts_with('-')
            && !trimmed.starts_with("name:") && !trimmed.starts_with("context:")
            && !trimmed.starts_with("cluster:") && !trimmed.starts_with("user:")
            && !trimmed.starts_with("namespace:") && !trimmed.starts_with('#')
            && !trimmed.starts_with("- ")
        {
            in_contexts = false;
        }
    }
    contexts
}
