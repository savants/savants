//! `savants down` — the inverse of `savants up`.
//!
//! The contract is deliberately stronger than "stop what we remember
//! starting":
//!
//!   * every action is idempotent; down on a clean machine is a success
//!   * only Savants-owned keys are removed from shared config files
//!   * an unverified pid is never signalled
//!   * the local index is kept unless `--purge`, because "turn it off" is not
//!     the same request as "delete my data"
//!
//! The order matters. The router restores Claude settings from its pre-enable
//! backup, and that backup can contain the hooks MCP installed before the
//! router started. Disabling the router first and stripping Savants keys
//! afterwards means the final settings file never points at either one.

use colored::*;
use serde::Serialize;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use super::up_state::UpManifest;

#[derive(Debug, Clone, Copy)]
pub struct DownOptions {
    pub purge: bool,
    pub yes: bool,
    pub json: bool,
}

#[derive(Debug, Default, Serialize)]
struct DownReport {
    ok: bool,
    changed: Vec<String>,
    kept: Vec<String>,
    removed: Vec<String>,
    errors: Vec<String>,
}

fn savants_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
}

fn settings_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".claude")
        .join("settings.json")
}

fn coerce_to_empty_object(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    value.as_object().map(|o| o.is_empty()).unwrap_or(false)
}

fn remove_created_empty_settings(manifest: Option<&UpManifest>, report: &mut DownReport) {
    if let Some(m) = manifest {
        if !m.settings_existed && coerce_to_empty_object(&settings_path()) {
            if std::fs::remove_file(settings_path()).is_ok() {
                report
                    .removed
                    .push(settings_path().display().to_string());
            }
        }
    }
}

fn is_empty_mcp_config(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.is_empty() {
        return true;
    }
    obj.len() == 1
        && obj
            .get("mcpServers")
            .and_then(|s| s.as_object())
            .map(|s| s.is_empty())
            .unwrap_or(false)
}

fn remove_created_empty_mcp(manifest: Option<&UpManifest>, report: &mut DownReport) {
    let Some(m) = manifest else { return };
    for (existed, path) in [
        (m.mcp_json_existed, Path::new(".mcp.json")),
        (m.cursor_mcp_existed, Path::new(".cursor/mcp.json")),
    ] {
        if !existed && is_empty_mcp_config(path) {
            if std::fs::remove_file(path).is_ok() {
                report.removed.push(path.display().to_string());
            }
        }
    }
}

/// Strip Savants hooks and permissions from project-local Claude settings as
/// well as the global file `mcp::uninstall` already handles.
fn strip_project_claude_settings(report: &mut DownReport) {
    for path in [
        Path::new(".claude/settings.json").to_path_buf(),
        Path::new(".claude/settings.local.json").to_path_buf(),
    ] {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            report
                .errors
                .push(format!("{}: not valid JSON; left untouched", path.display()));
            continue;
        };
        if super::mcp::strip_savants_from_settings(&mut value) {
            let out = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into()) + "\n";
            match std::fs::write(&path, out) {
                Ok(_) => report
                    .changed
                    .push(format!("{} (Savants hooks/permissions)", path.display())),
                Err(e) => report
                    .errors
                    .push(format!("{}: {e}", path.display())),
            }
        }
    }
}

fn pause_guard(report: &mut DownReport) {
    // A machine that never had Guard rules should not get a pause marker
    // just because `down` ran. Only disable an actually-installed Guard.
    let rules = savants_dir().join("guard-rules.json");
    let pause = savants_dir().join("guard-paused");
    if rules.exists() && !pause.exists() {
        if let Some(parent) = pause.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(&pause, "") {
            Ok(_) => report.changed.push("Guard paused".to_string()),
            Err(e) => report.errors.push(format!("guard pause: {e}")),
        }
    }
    let routing = savants_dir().join("smart-routing.enabled");
    if routing.exists() {
        if std::fs::remove_file(&routing).is_ok() {
            report.changed.push("Guard smart routing disabled".to_string());
        }
    }
}

fn purge_data(report: &mut DownReport, yes: bool, json: bool) -> bool {
    let dirs = [
        "code-index",
        "embeddings",
        "doc-index",
        "communities",
        "pagerank",
        "doc-cache",
        "data",
    ];
    let targets: Vec<PathBuf> = dirs
        .iter()
        .map(|d| savants_dir().join(d))
        .filter(|p| p.exists())
        .collect();

    if targets.is_empty() {
        report.kept.push("No local index data to purge".to_string());
        return true;
    }

    if !yes {
        if json || !std::io::stdin().is_terminal() {
            report.errors.push(
                "refusing --purge without --yes in a non-interactive or --json run".to_string(),
            );
            return false;
        }
        println!("{}", "This deletes the local Savants index:".yellow());
        for t in &targets {
            println!("  {}", t.display());
        }
        println!();
        println!("Config, guard rules, router config and keys are kept.");
        print!("Type `yes` to continue: ");
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err()
            || answer.trim() != "yes"
        {
            report.errors.push("purge cancelled".to_string());
            return false;
        }
    }

    for target in targets {
        match std::fs::remove_dir_all(&target) {
            Ok(_) => report.removed.push(target.display().to_string()),
            Err(e) => report
                .errors
                .push(format!("{}: {e}", target.display())),
        }
    }
    true
}

pub fn run(opts: DownOptions) {
    let manifest = UpManifest::load();
    let mut report = DownReport::default();

    // 1. Router first: its disable restores the pre-enable settings backup.
    match super::router_cli::disable_for_down() {
        Ok(super::router_cli::DisableOutcome::NotEnabled) => {}
        Ok(super::router_cli::DisableOutcome::Disabled { kill, .. }) => {
            match kill {
                super::router_cli::KillOutcome::Signalled(pid) => report
                    .changed
                    .push(format!("Router stopped (pid {pid})")),
                super::router_cli::KillOutcome::NoPid => {
                    report.changed.push("Router disabled".to_string())
                }
                super::router_cli::KillOutcome::SkippedUnverified(pid) => report.errors.push(
                    format!("router pid {pid} could not be verified; left running"),
                ),
            }
        }
        Err(e) => report.errors.push(format!("router: {e}")),
    }

    // 2. Repair a stale pointer even if router-state says "not enabled".
    match super::router_cli::strip_stale_router_from_settings() {
        Ok(true) => report
            .changed
            .push("Stale router settings removed".to_string()),
        Ok(false) => {}
        Err(e) => report
            .errors
            .push(format!("router settings cleanup: {e}")),
    }

    // 3. MCP registrations, hooks and auto-approvals.
    let removed = super::mcp::uninstall_silent("all");
    if !removed.is_empty() {
        report
            .changed
            .push(format!("MCP/hooks removed: {}", removed.join(", ")));
    }
    strip_project_claude_settings(&mut report);

    // A shared CLAUDE.md is user/team content. Only remove the Savants block
    // when a manifest exists saying `up` ran here and the block was not
    // already present beforehand.
    if let Some(m) = manifest.as_ref() {
        if !m.claude_md_had_block_before && super::mcp::strip_savants_claude_md() {
            report.changed.push("CLAUDE.md Savants block removed".to_string());
        }
    }

    // 4. Background services.
    if let Some(pid) = super::daemon::stop_quiet() {
        report.changed.push(format!("Daemon stopped (pid {pid})"));
    }
    if super::agent::daemon_stop_quiet() {
        report.changed.push("Agent stopped".to_string());
    }

    // 5. The local engine, with identity verification.
    match crate::embedded::EmbeddedEngine::new().stop() {
        Ok(true) => report.changed.push("Context engine stopped".to_string()),
        Ok(false) => {}
        Err(e) => report.errors.push(format!("context engine: {e}")),
    }

    // 6. Guard is paused rather than deleted: rules are user data.
    pause_guard(&mut report);

    // 7. Empty files that only existed because up created them.
    remove_created_empty_settings(manifest.as_ref(), &mut report);
    remove_created_empty_mcp(manifest.as_ref(), &mut report);

    // 8. Explicit data deletion.
    if opts.purge {
        purge_data(&mut report, opts.yes, opts.json);
    } else {
        report
            .kept
            .push("Local index kept (re-run with --purge to delete it)".to_string());
    }

    UpManifest::remove();
    report.ok = report.errors.is_empty();

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        print_report(&report);
    }

    if !report.ok {
        std::process::exit(1);
    }
}

fn print_report(report: &DownReport) {
    if report.changed.is_empty() && report.removed.is_empty() {
        println!("{} Savants is already down.", "●".green());
    } else {
        println!("{} Savants is down.", "●".green());
    }

    for item in &report.changed {
        println!("  {} {}", "✓".green(), item);
    }
    for item in &report.removed {
        println!("  {} Removed {}", "✓".green(), item.dimmed());
    }
    for item in &report.kept {
        println!("  {} {}", "○".dimmed(), item.dimmed());
    }
    for item in &report.errors {
        println!("  {} {}", "!".red(), item.red());
    }

    println!();
    if report.ok {
        println!("Re-enable with: {}", "savants up".cyan());
    } else {
        println!(
            "Some items could not be stopped; see the messages above. \
             Re-run {} after fixing them.",
            "savants down".cyan()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_object(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}").unwrap();
    }

    #[test]
    fn empty_object_detection_rejects_arrays_and_content() {
        let dir = std::env::temp_dir().join(format!(
            "savants-down-test-{}-{}",
            std::process::id(),
            1
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let object = dir.join("object.json");
        empty_object(&object);
        assert!(coerce_to_empty_object(&object));

        let array = dir.join("array.json");
        std::fs::write(&array, "[]").unwrap();
        assert!(!coerce_to_empty_object(&array));

        let content = dir.join("content.json");
        std::fs::write(&content, r#"{"model":"x"}"#).unwrap();
        assert!(!coerce_to_empty_object(&content));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
