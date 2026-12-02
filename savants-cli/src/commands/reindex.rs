//! `savants reindex` — parse a repo and upload its code graph to the cloud.
//!
//! This is the command the product's own error messages already told users
//! to run (the tools API's `no_project` hint and the cloud proxy's
//! auto-index fallback both name `savants reindex`) but which never
//! existed. It is also the missing half of remote-MCP onboarding: the
//! worker can answer graph questions but cannot parse a repo, so the first
//! index has to come from the machine that has the files.
//!
//! It reuses the exact parse + upload path the local MCP server's
//! auto-index uses (`parse_and_upload_repo_to_cloud`), so a
//! `savants reindex` and a first tool call that auto-indexes are
//! indistinguishable to the cloud -- same rows, same `indexed_sha` stamp.

use colored::*;
use crate::config::{State, CLOUD_ENDPOINT};

/// Resolve the repo name the cloud stores rows under: git remote first,
/// then the directory name. Mirrors `cloud_proxy::detect_repo_name` so both
/// entry points agree on the name (a mismatch would index a repo twice
/// under two names and break every graph lookup).
pub fn detect_repo_name(repo_path: &std::path::Path) -> String {
    if let Ok(output) = std::process::Command::new("git")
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
    repo_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

pub async fn run(repo: Option<String>) {
    let repo_path = match repo {
        Some(p) => std::path::PathBuf::from(p),
        None => std::env::current_dir().unwrap_or_default(),
    };
    if !repo_path.is_dir() {
        eprintln!("{}: {} is not a directory", "Error".red(), repo_path.display());
        std::process::exit(1);
    }
    let repo_path_str = repo_path.to_string_lossy().to_string();
    let repo_name = detect_repo_name(&repo_path);
    let sha = crate::mcp::cloud_proxy::git_head_sha(&repo_path_str);

    let state = State::load();
    let api_key = match state.cloud_token() {
        Some(k) => k,
        None => {
            eprintln!("{}: not connected to savants.cloud", "Error".red());
            eprintln!("  Run {} first, or create a key at https://savants.cloud/dashboard/keys", "savants connect".cyan());
            std::process::exit(1);
        }
    };

    println!("{}", "Reindexing for the cloud graph".bold());
    println!("  repo: {} ({})", repo_name.cyan(), repo_path.display());
    if let Some(s) = &sha {
        println!("  sha:  {}", &s[..7.min(s.len())]);
    }
    println!("  Parsing and uploading...");

    match crate::mcp::cloud_proxy::parse_and_upload_repo_to_cloud(
        CLOUD_ENDPOINT,
        &api_key,
        &repo_path_str,
        &repo_name,
        sha.as_deref(),
    ) {
        Ok(stats) => {
            println!(
                "  {} uploaded {} files, {} entities across {} batch(es)",
                "✓".green(),
                stats.files,
                stats.entities,
                stats.batches
            );
            println!(
                "  The cloud graph for '{}' is now at HEAD -- graph tools answer against it.",
                repo_name
            );
        }
        Err(e) => {
            eprintln!("{}: upload failed: {}", "Error".red(), e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_name_falls_back_to_directory_name_without_a_remote() {
        // A directory with no .git and no remote resolves to its own name --
        // the same fallback the MCP proxy uses, which is what keeps the two
        // entry points writing rows under one name.
        let dir = std::env::temp_dir().join(format!("savants-reindex-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = detect_repo_name(&dir);
        assert_eq!(name, dir.file_name().unwrap().to_string_lossy());
    }
}
