//! No-argument `savants`: the whole product's mental map, not a command dump.
//!
//! Capability-shaped help was the reason `savants up` felt like the only way
//! to undo itself: forty flat verbs, and no visible pair of opposites. The
//! map leads with `up`/`down`/`status`/`doctor`; everything else is a named
//! job, and still directly runnable for compatibility.

use colored::*;
use std::path::Path;

fn has_index() -> bool {
    let dir = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("code-index");
    std::fs::read_dir(dir)
        .map(|mut d| d.any(|e| e.ok().map(|e| e.path().extension().is_some()).unwrap_or(false)))
        .unwrap_or(false)
}

fn router_on() -> bool {
    let path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("router-state.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("enabled").and_then(|e| e.as_bool()))
        .unwrap_or(false)
}

fn guard_state() -> &'static str {
    let home = dirs::home_dir().unwrap_or_default();
    let paused = home.join(".savants").join("guard-paused");
    let rules = home.join(".savants").join("guard-rules.json");
    if paused.exists() {
        "paused"
    } else if rules.exists() {
        "active"
    } else {
        "off"
    }
}

fn mcp_configured() -> bool {
    let home = dirs::home_dir().unwrap_or_default();
    [home.join(".claude/settings.json"), Path::new(".mcp.json").to_path_buf()]
        .iter()
        .any(|p| {
            std::fs::read_to_string(p)
                .map(|s| s.contains("savants"))
                .unwrap_or(false)
        })
}

pub fn run() {
    println!("{}", "Savants".bold());
    println!("  Local context, guardrails and routing for AI coding agents.");
    println!();

    let index = if has_index() { "indexed".green() } else { "no index".dimmed() };
    let router = if router_on() { "router on".green() } else { "router off".dimmed() };
    let mcp = if mcp_configured() { "MCP on".green() } else { "MCP off".dimmed() };
    println!(
        "  {} · {} · {} · guard {}",
        index,
        router,
        mcp,
        guard_state()
    );
    println!();

    println!("{}", "Core".bold());
    println!("  {:<38} {}", "savants up".cyan(), "start here: index + hooks + MCP + router");
    println!("  {:<38} {}", "savants down".cyan(), "stop and undo everything up changed");
    println!("  {:<38} {}", "savants status".cyan(), "what is on, what is serving");
    println!("  {:<38} {}", "savants doctor".cyan(), "why something is not working");
    println!();

    println!("{}", "Groups".bold());
    println!("  {:<38} {}", "savants guard <on|off|status>".cyan(), "rules and presets");
    println!("  {:<38} {}", "savants router <enable|disable|status>".cyan(), "local model router");
    println!("  {:<38} {}", "savants models <list|show>".cyan(), "curated model catalog");
    println!("  {:<38} {}", "savants mcp <install|status|uninstall>".cyan(), "assistant integrations");
    println!("  {:<38} {}", "savants connect [cloud]".cyan(), "savants.cloud / Slack / Sentry");
    println!("  {:<38} {}", "savants search <query>".cyan(), "semantic code search");
    println!();

    println!("{}", "More".bold());
    println!("  {:<38} {}", "savants advanced".cyan(), "list every advanced command");
    println!();
    println!(
        "{} {}",
        "Start with".dimmed(),
        "savants up".cyan()
    );
    println!(
        "{} {}",
        "Undo with ".dimmed(),
        "savants down".cyan()
    );
}

/// `savants advanced`: the full set that is deliberately out of the core map.
pub fn advanced() {
    println!("{}", "Advanced commands".bold());
    println!("  Every one is directly runnable; none are required for the up/down story.");
    println!();
    println!("{}", "Graph".bold());
    println!("  search <query>        semantic code search");
    println!("  skeleton <file>      functions/classes without bodies");
    println!("  callers <function>   who calls it");
    println!("  xray <function>      params, callers, callees, source");
    println!("  blast <function>     what breaks if it changes");
    println!("  brief                what changed since last look");
    println!("  ask <question>       answer from indexed docs");
    println!("  overview             entry points, hubs, data flows");
    println!("  files                indexed files and function counts");
    println!("  cycles               circular dependencies");
    println!("  hotspots             most-connected functions");
    println!("  path <from> <to>     shortest call path");
    println!("  bridges              bottleneck functions");
    println!("  communities          tightly-coupled clusters");
    println!("  prefetch <file>      pre-compute answers for a file");
    println!();
    println!("{}", "Repo and ingest".bold());
    println!("  reindex              upload this repo's graph");
    println!("  scip import <file>   resolve call edges from SCIP");
    println!("  docs <...>           external documentation sources");
    println!("  project <...>        projects and data sources");
    println!("  k8s <...>            Kubernetes ingest");
    println!("  host snapshot        local host snapshot");
    println!();
    println!("{}", "Runtime and integrations".bold());
    println!("  daemon <...>         background infrastructure watcher");
    println!("  agent <...>          remote cluster agent");
    println!("  proxy                Anthropic/OpenAI translation proxy");
    println!("  serve                MCP server (used by clients)");
    println!("  hook <...>           Claude Code hook entry points");
    println!("  plan <...>           provisioned inference nodes");
    println!("  config <...>         state and telemetry");
    println!();
    println!("Start with {}; undo with {}.", "savants up".cyan(), "savants down".cyan());
}
