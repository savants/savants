//! `savants models` — inspect the model catalog (#55).
//!
//! Thin CLI presentation layer over `crate::catalog::Catalog`. All schema
//! validation and gating logic lives in `catalog.rs`; this file only formats
//! output. See docs/catalog-integration.md for how #51/#52/#46 are expected
//! to consume `crate::catalog` directly (not through this CLI layer).
//!
//! `export_json` (`savants models list --json`) is the #52 integration
//! point: `workers/api` (Cloudflare Workers, TypeScript) cannot call into
//! this compiled Rust binary at request time, so per
//! docs/catalog-integration.md's "Open question" section (option 1, the
//! recommended one), the control plane consumes a JSON snapshot generated
//! by this command rather than hand-copying `inference/catalog/models.yaml`
//! into a second, driftable TS parser. `workers/api/scripts/sync-catalog.sh`
//! documents regenerating that snapshot from a real build of this binary.

use colored::*;
use crate::catalog::{Catalog, ModelStatus};

/// `savants models list --json` — machine-readable export of the full
/// catalog (#52's control-plane integration point). Returns pretty-printed
/// JSON of the embedded, schema-validated catalog -- the exact same data
/// `savants models list` renders as a table, just structured for a
/// non-Rust consumer to parse.
pub fn export_json() -> Result<String, String> {
    let catalog = Catalog::load_embedded().map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&catalog).map_err(|e| e.to_string())
}

/// `savants models list [--json]` — table (default) or JSON export (#52).
pub fn list(json: bool) {
    if json {
        match export_json() {
            Ok(s) => println!("{}", s),
            Err(e) => {
                eprintln!("{}: {}", "Error".red(), e);
                std::process::exit(1);
            }
        }
        return;
    }

    let catalog = match Catalog::load_embedded() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {}", "Error".red(), e);
            std::process::exit(1);
        }
    };

    println!("{}", "Savants Model Catalog".bold());
    println!();

    if catalog.models.is_empty() {
        println!("  (no models in catalog)");
        return;
    }

    println!(
        "  {:<24} {:<28} {:<10} {:<28} {:<20}",
        "NAME".dimmed(),
        "LICENSE".dimmed(),
        "STATUS".dimmed(),
        "BACKENDS".dimmed(),
        "TIERS".dimmed(),
    );
    println!("  {}", "-".repeat(112).dimmed());

    for m in &catalog.models {
        let status_str = match m.status {
            ModelStatus::Live => m.status.to_string().green().to_string(),
            ModelStatus::Evaluated => m.status.to_string().yellow().to_string(),
            ModelStatus::Seeded => m.status.to_string().dimmed().to_string(),
        };
        let license_str = format!(
            "{} ({})",
            m.license.spdx_or_name,
            m.license.commercial_hosted_resale
        );
        let backends_str = m
            .servable_backends
            .iter()
            .map(|b| b.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let tiers_str = if m.tier_availability.is_empty() {
            "-".dimmed().to_string()
        } else {
            m.tier_availability
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };

        println!(
            "  {:<24} {:<28} {:<10} {:<28} {:<20}",
            m.display_name, license_str, status_str, backends_str, tiers_str,
        );
    }

    println!();
    let not_selectable = catalog
        .models
        .iter()
        .filter(|m| m.status != ModelStatus::Live)
        .count();
    if not_selectable > 0 {
        println!(
            "  {} {} model(s) not yet customer-selectable (pending #57 eval run).",
            "Note:".yellow(),
            not_selectable,
        );
    }

    let tripwired = catalog.tripwire_models();
    if !tripwired.is_empty() {
        println!(
            "  {} {} model(s) carry license tripwires — run {} for details.",
            "Note:".yellow(),
            tripwired.len(),
            "savants models show <id>".cyan(),
        );
    }
}

/// `savants models show <id>` — full detail for one model.
pub fn show(id: &str) {
    let catalog = match Catalog::load_embedded() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {}", "Error".red(), e);
            std::process::exit(1);
        }
    };

    let m = match catalog.get(id) {
        Some(m) => m,
        None => {
            eprintln!("{}: no model with id '{}' in the catalog.", "Error".red(), id);
            eprintln!("  Run {} to see valid ids.", "savants models list".cyan());
            std::process::exit(1);
        }
    };

    println!("{}", m.display_name.bold());
    println!("  id:              {}", m.id);
    println!("  hf_repo:         {}", m.hf_repo.cyan());
    println!("  context_window:  {}", m.context_window);
    println!(
        "  status:          {}",
        match m.status {
            ModelStatus::Live => m.status.to_string().green().to_string(),
            ModelStatus::Evaluated => m.status.to_string().yellow().to_string(),
            ModelStatus::Seeded => m.status.to_string().dimmed().to_string(),
        }
    );
    println!(
        "  eval_run_id:     {}",
        m.eval_run_id.as_deref().unwrap_or("(none — pending #57)")
    );
    println!();

    println!("  {}", "License".bold());
    println!("    spdx_or_name:   {}", m.license.spdx_or_name);
    println!("    verified:       {}", m.license.verified);
    println!("    source_url:     {}", m.license.source_url.dimmed());
    println!(
        "    hosted_resale:  {}",
        match m.license.commercial_hosted_resale {
            crate::catalog::ResaleVerdict::Green => "green".green().to_string(),
            crate::catalog::ResaleVerdict::Yellow => "yellow".yellow().to_string(),
            crate::catalog::ResaleVerdict::Red => "red".red().to_string(),
        }
    );
    if m.license.tripwires.is_empty() {
        println!("    tripwires:      none");
    } else {
        println!("    tripwires:");
        for t in &m.license.tripwires {
            println!("      - {}", t.yellow());
        }
    }
    println!();

    println!("  {}", "Quantizations".bold());
    for q in &m.quantizations {
        let hw = m.min_hardware.get(&q.name);
        let hw_str = match hw {
            Some(h) => {
                let mut parts = vec![];
                if let Some(v) = h.gpu_vram_gb {
                    parts.push(format!("gpu_vram_gb={}", v));
                }
                if let Some(v) = h.cpu_ram_gb {
                    parts.push(format!("cpu_ram_gb={}", v));
                }
                parts.join(", ")
            }
            None => "(no min_hardware entry)".dimmed().to_string(),
        };
        println!("    {:<16} ~{:>7.1} GB   {}", q.name, q.approx_size_gb, hw_str);
    }
    println!();

    println!(
        "  servable_backends: {}",
        m.servable_backends
            .iter()
            .map(|b| b.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "  tier_availability: {}",
        if m.tier_availability.is_empty() {
            "(none)".dimmed().to_string()
        } else {
            m.tier_availability
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    println!();

    println!("  {}", "Measured".bold());
    println!(
        "    perf:         {}",
        m.measured
            .perf
            .as_ref()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null (pending #41)".dimmed().to_string())
    );
    println!(
        "    eval_scores:  {}",
        m.measured
            .eval_scores
            .as_ref()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null (pending #57)".dimmed().to_string())
    );

    if let Some(notes) = &m.notes {
        println!();
        println!("  {}", "Notes".bold());
        println!("    {}", notes.trim().dimmed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_json_returns_valid_json_with_every_catalog_model() {
        let raw = export_json().expect("export_json should succeed against the embedded catalog");
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).expect("export_json output must be valid JSON");

        let catalog = Catalog::load_embedded().unwrap();
        let models = parsed["models"].as_array().expect("models must be an array");
        assert_eq!(
            models.len(),
            catalog.models.len(),
            "JSON export must contain every catalog entry"
        );

        // Spot-check the fields #52's control plane actually needs to
        // validate `savants plan --model <id>` against a tier: id, status,
        // tier_availability, servable_backends.
        let glm = models
            .iter()
            .find(|m| m["id"] == "glm-4.5-air")
            .expect("glm-4.5-air must be present in the export");
        assert_eq!(glm["status"], "seeded");
        assert!(glm["tier_availability"].as_array().unwrap().is_empty());
        assert!(glm["servable_backends"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b == "gpu_node"));
    }

    #[test]
    fn export_json_is_pretty_printed_not_a_single_line() {
        // Not load-bearing behavior, just confirms `--json` output is
        // readable when piped to a file for manual inspection -- a cheap
        // regression guard against someone "optimizing" to a minified
        // one-liner and breaking the documented `sync-catalog.sh` diff
        // review step.
        let raw = export_json().unwrap();
        assert!(raw.contains('\n'));
    }
}
