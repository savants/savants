//! `savants docs` — manage external documentation sources for the current project.
//!
//! Commands:
//!   savants docs add <name> --path <dir>        Add a local doc source
//!   savants docs add <name> --url <url>         Add a remote doc source
//!   savants docs install <bundle>               Install a doc bundle from the registry
//!   savants docs browse                         Browse available doc bundles
//!   savants docs remove <name>                  Remove a doc source
//!   savants docs list                           List all configured sources
//!   savants docs sync                           Fetch/refresh all URL sources
//!   savants docs status                         Show index status per source

use colored::*;
use crate::doc_sources::{DocsConfig, DocSource, resolve_source};

/// Run the docs subcommand.
pub fn run(args: Vec<String>) {
    if args.is_empty() {
        cmd_list();
        return;
    }

    let subcmd = args[0].as_str();
    let rest = &args[1..];

    match subcmd {
        "add" => cmd_add(rest),
        "install" | "i" => cmd_install(rest),
        "uninstall" => cmd_uninstall(rest),
        "browse" | "search" | "registry" => cmd_browse(rest),
        "remove" | "rm" => cmd_remove(rest),
        "list" | "ls" => cmd_list(),
        "sync" | "refresh" => cmd_sync(),
        "status" => cmd_status(),
        "help" | "--help" | "-h" => cmd_help(),
        _ => {
            eprintln!("{}: unknown docs subcommand '{}'", "Error".red(), subcmd);
            cmd_help();
        }
    }
}

fn repo_dir() -> String {
    std::env::current_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

fn cmd_add(args: &[String]) {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", "savants docs add — register an external doc source".bold());
        println!();
        println!("Usage: savants docs add <name> --path <dir>");
        println!("       savants docs add <name> --url <url>");
        println!();
        println!("Options:");
        println!("  --path, -p <dir>    Local directory containing docs");
        println!("  --url,  -u <url>    Remote URL to fetch docs from");
        println!("  --glob, -g <pat>    File filter (e.g. *.md, *.yaml,*.json)");
        println!();
        println!("Examples:");
        println!("  savants docs add runbooks --path ~/team-docs/runbooks/");
        println!("  savants docs add api-spec --url https://api.example.com/openapi.json");
        println!("  savants docs add configs --path ./config --glob \"*.yaml,*.json\"");
        println!();
        println!("After adding, run {} to fetch and index.", "savants up".cyan());
        return;
    }

    let name = &args[0];

    if name.starts_with("--") || name.starts_with('-') {
        eprintln!("{}: '{}' looks like a flag, not a source name. Usage: savants docs add <name> --path <dir>",
            "Error".red(), name);
        std::process::exit(1);
    }

    let mut path: Option<String> = None;
    let mut url: Option<String> = None;
    let mut glob: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--path" | "-p" => {
                i += 1;
                if i < args.len() { path = Some(args[i].clone()); }
            }
            "--url" | "-u" => {
                i += 1;
                if i < args.len() { url = Some(args[i].clone()); }
            }
            "--glob" | "-g" => {
                i += 1;
                if i < args.len() { glob = Some(args[i].clone()); }
            }
            other => {
                // Positional: if it looks like a URL, treat as url; otherwise path
                if other.starts_with("http://") || other.starts_with("https://") {
                    url = Some(other.to_string());
                } else {
                    path = Some(other.to_string());
                }
            }
        }
        i += 1;
    }

    if path.is_none() && url.is_none() {
        eprintln!("{}: must specify --path <dir> or --url <url>", "Error".red());
        return;
    }

    let dir = repo_dir();
    let mut config = DocsConfig::load_or_default(&dir);

    // Check for duplicate
    if config.sources.iter().any(|s| s.name == *name) {
        eprintln!("{}: source '{}' already exists. Use 'savants docs remove {}' first.", "Error".red(), name, name);
        return;
    }

    let source = DocSource {
        name: name.clone(),
        path,
        url,
        glob,
        depth: None,
    };

    config.sources.push(source.clone());

    match config.save(&dir) {
        Ok(_) => {
            println!("{} Added doc source: {}", "✓".green(), name.cyan());
            if let Some(ref p) = source.path {
                println!("  Path: {}", p);
            }
            if let Some(ref u) = source.url {
                println!("  URL:  {}", u);
            }
            if let Some(ref g) = source.glob {
                println!("  Glob: {}", g);
            }
            println!();
            println!("Run {} to index this source.", "savants up".cyan());
        }
        Err(e) => eprintln!("{}: saving config: {}", "Error".red(), e),
    }
}

fn cmd_remove(args: &[String]) {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", "savants docs remove — remove a doc source".bold());
        println!();
        println!("Usage: savants docs remove <name>");
        println!();
        println!("Removes a named doc source from this project's config and");
        println!("cleans its cached content. The name must match exactly.");
        println!();
        println!("Example:");
        println!("  savants docs remove runbooks");
        println!();
        println!("Run {} to see configured sources.", "savants docs list".cyan());
        return;
    }

    let name = &args[0];
    let dir = repo_dir();
    let mut config = DocsConfig::load_or_default(&dir);

    let before = config.sources.len();
    config.sources.retain(|s| s.name != *name);

    if config.sources.len() == before {
        eprintln!("{}: source '{}' not found", "Error".red(), name);
        std::process::exit(1);
    }

    match config.save(&dir) {
        Ok(_) => {
            println!("{} Removed doc source: {}", "✓".green(), name.cyan());
            // Also clean cache
            let cache_dir = dirs::home_dir()
                .unwrap_or_default()
                .join(".savants")
                .join("doc-cache")
                .join(std::path::Path::new(&dir).file_name().unwrap_or_default())
                .join(name.as_str());
            if cache_dir.exists() {
                std::fs::remove_dir_all(&cache_dir).ok();
                println!("  Cache cleared.");
            }
        }
        Err(e) => eprintln!("{}: saving config: {}", "Error".red(), e),
    }
}

fn cmd_list() {
    let dir = repo_dir();
    let config = DocsConfig::load_or_default(&dir);

    if config.sources.is_empty() {
        println!("{}", "No external doc sources configured.".dimmed());
        println!();
        println!("Add one:");
        println!("  {} {} {} {}", "savants docs add".cyan(), "k8s-docs", "--url", "https://kubernetes.io/docs/concepts/");
        println!("  {} {} {} {}", "savants docs add".cyan(), "runbooks", "--path", "~/team-docs/runbooks/");
        println!();
        println!("Then run {} to index them.", "savants up".cyan());
        return;
    }

    println!("{} external doc source(s):\n", config.sources.len().to_string().bold());

    for (i, source) in config.sources.iter().enumerate() {
        let type_str = if source.url.is_some() { "url" } else { "path" };
        let location = source.url.as_deref()
            .or(source.path.as_deref())
            .unwrap_or("?");

        println!("  {}. {} [{}]", i + 1, source.name.cyan(), type_str.dimmed());
        println!("     {}", location);
        if let Some(ref g) = source.glob {
            println!("     glob: {}", g);
        }

        // Check cache status
        let cache_dir = dirs::home_dir()
            .unwrap_or_default()
            .join(".savants")
            .join("doc-cache")
            .join(std::path::Path::new(&dir).file_name().unwrap_or_default())
            .join(&source.name);
        let meta_file = cache_dir.join("meta.json");
        if meta_file.exists() {
            if let Ok(meta_str) = std::fs::read_to_string(&meta_file) {
                if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta_str) {
                    if let Some(fetched_at) = meta.get("fetched_at").and_then(|v| v.as_str()) {
                        println!("     cached: {}", fetched_at.dimmed());
                    }
                }
            }
        }
        println!();
    }
}

fn cmd_sync() {
    let dir = repo_dir();
    let config = DocsConfig::load_or_default(&dir);

    if config.sources.is_empty() {
        println!("{}", "No doc sources to sync.".dimmed());
        return;
    }

    println!("Syncing {} doc source(s)...\n", config.sources.len());

    let mut total_files = 0;
    for source in &config.sources {
        print!("  {} ", source.name.cyan());
        // Clear cache to force re-fetch
        if source.url.is_some() {
            let cache_dir = dirs::home_dir()
                .unwrap_or_default()
                .join(".savants")
                .join("doc-cache")
                .join(std::path::Path::new(&dir).file_name().unwrap_or_default())
                .join(&source.name);
            std::fs::remove_dir_all(&cache_dir).ok();
        }

        let files = resolve_source(source, &dir);
        total_files += files.len();
        println!("→ {} file(s)", files.len().to_string().green());
    }

    println!("\n{} Synced {} file(s) total. Run {} to re-index.",
        "✓".green(), total_files, "savants up".cyan());
}

fn cmd_status() {
    let dir = repo_dir();
    let config = DocsConfig::load_or_default(&dir);
    let home = dirs::home_dir().unwrap_or_default();
    let savants_dir = home.join(".savants");
    let cache_base = savants_dir.join("doc-cache");
    let repo_name = std::path::Path::new(&dir).file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    println!("{}", "Docs Status".bold());
    println!();
    println!("  Project:    {}", repo_name.cyan());
    println!("  Cache dir:  {}", cache_base.display().to_string().dimmed());

    let total_cache_size: u64 = cache_base.join(&repo_name)
        .read_dir().ok()
        .map(|entries| entries.filter_map(|e| e.ok())
            .filter_map(|e| e.metadata().ok().map(|m| m.len()))
            .sum())
        .unwrap_or(0);
    if total_cache_size > 0 {
        println!("  Cache size: {}KB", total_cache_size / 1024);
    }

    if config.sources.is_empty() {
        println!("  Sources:    {}", config.sources.len());
        println!();
        println!("  {} No doc sources configured.", "●".yellow());
        println!();
        println!("  Get started:");
        println!("    {} {}   Install a bundle", "savants docs install".cyan(), "<bundle>");
        println!("    {} {}          Browse available bundles", "savants docs browse".cyan(), "");
        return;
    }

    println!("  Sources:    {}", config.sources.len());
    println!();

    let mut ready = 0;
    let mut missing = 0;
    let mut unfetched = 0;

    for source in &config.sources {
        let cache_dir = cache_base
            .join(&repo_name)
            .join(&source.name);

        let status = if source.path.is_some() {
            let path = shellexpand::tilde(source.path.as_deref().unwrap_or(""));
            if std::path::Path::new(path.as_ref()).exists() {
                ready += 1;
                "ready".green().to_string()
            } else {
                missing += 1;
                "path not found".red().to_string()
            }
        } else if cache_dir.join("content.md").exists() {
            let meta_file = cache_dir.join("meta.json");
            ready += 1;
            if let Ok(meta_str) = std::fs::read_to_string(&meta_file) {
                if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta_str) {
                    let fetched = meta.get("fetched_at").and_then(|v| v.as_str()).unwrap_or("?");
                    let size = meta.get("size_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                    format!("{} ({}KB, {})", "cached".green(), size / 1024, fetched)
                } else {
                    "cached".green().to_string()
                }
            } else {
                "cached".green().to_string()
            }
        } else {
            unfetched += 1;
            "not fetched".yellow().to_string()
        };

        println!("  {} — {}", source.name.cyan(), status);
    }

    println!();
    if missing > 0 || unfetched > 0 {
        println!("  {} ready, {} missing, {} unfetched", ready, missing, unfetched);
        if unfetched > 0 {
            println!("  Run {} to fetch and index.", "savants up".cyan());
        }
    } else {
        println!("  All {} sources ready.", ready);
    }
}

/// Embedded doc bundle registry
const REGISTRY_JSON: &str = include_str!("../../../packages/doc-bundles/registry.json");

fn cmd_install(args: &[String]) {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!("{}: savants docs install <bundle-name>", "Usage".bold());
        println!();
        println!("Available bundles (run {} to see all):", "savants docs browse".cyan());
        if let Ok(registry) = serde_json::from_str::<serde_json::Value>(REGISTRY_JSON) {
            if let Some(bundles) = registry.get("bundles").and_then(|b| b.as_array()) {
                for bundle in bundles.iter().take(8) {
                    let name = bundle.get("name").and_then(|n| n.as_str()).unwrap_or("?");
                    let desc = bundle.get("description").and_then(|d| d.as_str()).unwrap_or("");
                    let short_desc: String = desc.chars().take(50).collect();
                    println!("  {} — {}", name.cyan(), short_desc.dimmed());
                }
                if bundles.len() > 8 {
                    println!("  ... and {} more", bundles.len() - 8);
                }
            }
        }
        return;
    }

    let bundle_name = &args[0];
    let dir = repo_dir();

    // Parse registry
    let registry: serde_json::Value = match serde_json::from_str(REGISTRY_JSON) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{}: parsing registry: {}", "Error".red(), e);
            return;
        }
    };

    let bundles = match registry.get("bundles").and_then(|b| b.as_array()) {
        Some(b) => b,
        None => {
            eprintln!("{}: registry has no bundles", "Error".red());
            return;
        }
    };

    // Find the bundle
    let bundle = bundles.iter().find(|b| {
        b.get("name").and_then(|n| n.as_str()) == Some(bundle_name.as_str())
    });

    let bundle = match bundle {
        Some(b) => b,
        None => {
            eprintln!("{}: bundle '{}' not found in registry", "Error".red(), bundle_name);
            println!();
            println!("Run {} to see available bundles.", "savants docs browse".cyan());
            if !bundle_name.is_empty() {
                let similar: Vec<&str> = bundles.iter()
                    .filter_map(|b| b.get("name").and_then(|n| n.as_str()))
                    .filter(|n| n.contains(&bundle_name[..std::cmp::min(3, bundle_name.len())]))
                    .collect();
                if !similar.is_empty() {
                    println!("Did you mean: {}?", similar.join(", ").cyan());
                }
            }
            std::process::exit(1);
        }
    };

    let description = bundle.get("description").and_then(|d| d.as_str()).unwrap_or("");
    let sources = match bundle.get("sources").and_then(|s| s.as_array()) {
        Some(s) => s,
        None => {
            eprintln!("{}: bundle '{}' has no sources", "Error".red(), bundle_name);
            return;
        }
    };

    // Load current config and add all sources from the bundle
    let mut config = DocsConfig::load_or_default(&dir);
    let mut added = 0;
    let mut skipped = 0;

    for source_val in sources {
        let name = match source_val.get("name").and_then(|n| n.as_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };

        // Skip if already exists
        if config.sources.iter().any(|s| s.name == name) {
            skipped += 1;
            continue;
        }

        let url = source_val.get("url").and_then(|u| u.as_str()).map(|s| s.to_string());
        let path = source_val.get("path").and_then(|p| p.as_str()).map(|s| s.to_string());

        config.sources.push(DocSource {
            name,
            path,
            url,
            glob: None,
            depth: None,
        });
        added += 1;
    }

    if added == 0 && skipped > 0 {
        println!("{} Bundle '{}' already installed ({} sources)", "●".yellow(), bundle_name.cyan(), skipped);
        return;
    }

    match config.save(&dir) {
        Ok(_) => {
            println!("{} Installed bundle: {} ({} sources)", "✓".green(), bundle_name.cyan(), added);
            println!("  {}", description.dimmed());
            if skipped > 0 {
                println!("  ({} sources already existed, skipped)", skipped);
            }
            println!();
            println!("Run {} to fetch and index the documentation.", "savants up".cyan());
        }
        Err(e) => eprintln!("{}: saving config: {}", "Error".red(), e),
    }
}

fn cmd_uninstall(args: &[String]) {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!("{}: savants docs uninstall <bundle-name>", "Usage".bold());
        println!();
        println!("Removes all doc sources that were added by a bundle.");
        println!("Run {} to see installed bundles.", "savants docs list".cyan());
        return;
    }

    let bundle_name = &args[0];
    let dir = repo_dir();

    let registry: serde_json::Value = match serde_json::from_str(REGISTRY_JSON) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{}: parsing registry: {}", "Error".red(), e);
            return;
        }
    };

    let bundles = match registry.get("bundles").and_then(|b| b.as_array()) {
        Some(b) => b,
        None => {
            eprintln!("{}: registry has no bundles", "Error".red());
            return;
        }
    };

    let bundle = bundles.iter().find(|b| {
        b.get("name").and_then(|n| n.as_str()) == Some(bundle_name.as_str())
    });

    let bundle = match bundle {
        Some(b) => b,
        None => {
            eprintln!("{}: bundle '{}' not found in registry", "Error".red(), bundle_name);
            std::process::exit(1);
        }
    };

    let source_names: Vec<String> = bundle.get("sources")
        .and_then(|s| s.as_array())
        .map(|arr| arr.iter()
            .filter_map(|s| s.get("name").and_then(|n| n.as_str()).map(|n| n.to_string()))
            .collect())
        .unwrap_or_default();

    if source_names.is_empty() {
        eprintln!("{}: bundle '{}' has no sources", "Error".red(), bundle_name);
        return;
    }

    let mut config = DocsConfig::load_or_default(&dir);
    let before = config.sources.len();
    config.sources.retain(|s| !source_names.contains(&s.name));
    let removed = before - config.sources.len();

    if removed == 0 {
        println!("{} Bundle '{}' is not installed (no matching sources found)", "●".yellow(), bundle_name.cyan());
        return;
    }

    match config.save(&dir) {
        Ok(_) => {
            println!("{} Uninstalled bundle: {} ({} sources removed)", "✓".green(), bundle_name.cyan(), removed);
            // Clean caches
            for name in &source_names {
                let cache_dir = dirs::home_dir()
                    .unwrap_or_default()
                    .join(".savants")
                    .join("doc-cache")
                    .join(std::path::Path::new(&dir).file_name().unwrap_or_default())
                    .join(name);
                if cache_dir.exists() {
                    std::fs::remove_dir_all(&cache_dir).ok();
                }
            }
        }
        Err(e) => eprintln!("{}: saving config: {}", "Error".red(), e),
    }
}

fn cmd_browse(args: &[String]) {
    let filter = args.first().map(|s| s.as_str());

    let registry: serde_json::Value = match serde_json::from_str(REGISTRY_JSON) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{}: parsing registry: {}", "Error".red(), e);
            return;
        }
    };

    let bundles = match registry.get("bundles").and_then(|b| b.as_array()) {
        Some(b) => b,
        None => return,
    };

    println!("{}", "Savants Documentation Registry".bold());
    println!("{}", "Install with: savants docs install <name>".dimmed());
    println!();

    // Group by category
    let categories = ["ai", "infrastructure", "backend", "frontend", "database", "payments", "cicd", "language"];
    let category_labels = [
        ("ai", "AI / ML"),
        ("infrastructure", "Infrastructure"),
        ("backend", "Backend"),
        ("frontend", "Frontend"),
        ("database", "Database"),
        ("payments", "Payments"),
        ("cicd", "CI/CD"),
        ("language", "Languages"),
    ];

    for (cat_key, cat_label) in &category_labels {
        let cat_bundles: Vec<&serde_json::Value> = bundles.iter()
            .filter(|b| b.get("category").and_then(|c| c.as_str()) == Some(cat_key))
            .filter(|b| {
                if let Some(f) = filter {
                    let name = b.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    let desc = b.get("description").and_then(|d| d.as_str()).unwrap_or("");
                    name.contains(f) || desc.to_lowercase().contains(&f.to_lowercase())
                } else {
                    true
                }
            })
            .collect();

        if cat_bundles.is_empty() {
            continue;
        }

        println!("  {} {}", "─".repeat(3), cat_label.bold());
        for bundle in &cat_bundles {
            let name = bundle.get("name").and_then(|n| n.as_str()).unwrap_or("?");
            let desc = bundle.get("description").and_then(|d| d.as_str()).unwrap_or("");
            let source_count = bundle.get("sources").and_then(|s| s.as_array()).map(|a| a.len()).unwrap_or(0);
            println!("    {} {} ({})", name.cyan(), desc.dimmed(), format!("{} pages", source_count).dimmed());
        }
        println!();
    }

    // Show bundles without a known category
    let uncategorized: Vec<&serde_json::Value> = bundles.iter()
        .filter(|b| {
            let cat = b.get("category").and_then(|c| c.as_str()).unwrap_or("");
            !categories.contains(&cat)
        })
        .collect();

    if !uncategorized.is_empty() {
        println!("  {} {}", "─".repeat(3), "Other".bold());
        for bundle in &uncategorized {
            let name = bundle.get("name").and_then(|n| n.as_str()).unwrap_or("?");
            let desc = bundle.get("description").and_then(|d| d.as_str()).unwrap_or("");
            println!("    {} {}", name.cyan(), desc.dimmed());
        }
        println!();
    }

    println!("{}", format!("{} bundles available", bundles.len()).dimmed());
}

fn cmd_help() {
    println!("{}", "savants docs — manage external documentation sources".bold());
    println!();
    println!("Commands:");
    println!("  {} {}          Install a pre-built doc bundle", "savants docs install".cyan(), "<bundle>");
    println!("  {} {}        Uninstall a doc bundle", "savants docs uninstall".cyan(), "<bundle>");
    println!("  {} {}                  Browse available bundles", "savants docs browse".cyan(), "[filter]");
    println!("  {} {} {} {}   Add a local directory", "savants docs add".cyan(), "<name>", "--path", "<dir>");
    println!("  {} {} {} {}   Add a remote URL", "savants docs add".cyan(), "<name>", "--url", "<url>");
    println!("  {} {}                Remove a source", "savants docs remove".cyan(), "<name>");
    println!("  {} {}                        List all sources", "savants docs".cyan(), "list");
    println!("  {} {}                        Fetch/refresh URL sources", "savants docs".cyan(), "sync");
    println!("  {} {}                      Show index status", "savants docs".cyan(), "status");
    println!();
    println!("Registry (pre-built bundles):");
    println!("  {} {}       Install Kubernetes docs", "savants docs install".cyan(), "kubernetes");
    println!("  {} {}        Install Anthropic Claude API docs", "savants docs install".cyan(), "anthropic");
    println!("  {} {}           Install Stripe payment docs", "savants docs install".cyan(), "stripe");
    println!("  {} {}           Install React docs", "savants docs install".cyan(), "react");
    println!();
    println!("Custom sources:");
    println!("  {} {} {} {}", "savants docs add".cyan(), "team-runbooks", "--path", "~/company/runbooks");
    println!("  {} {} {} {}", "savants docs add".cyan(), "internal-api", "--url", "https://wiki.internal/api-docs");
    println!("  {} {} {} {} {} {}", "savants docs add".cyan(), "api-specs", "--path", "./specs", "--glob", "*.yaml,*.json");
    println!();
    println!("After installing/adding, run {} to fetch and index.", "savants up".cyan());
    println!("Then {} and {} will search your external docs too.", "savants search".cyan(), "savants ask".cyan());
}
