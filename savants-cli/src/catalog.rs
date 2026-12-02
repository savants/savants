//! Model catalog (#55, P0.9) — versioned data file loader, schema validation,
//! tier-gating, tripwire surfacing, and status-gating.
//!
//! The catalog data lives at `inference/catalog/models.yaml` (repo root) and is
//! embedded into the binary at compile time via `include_str!` so `savants models`
//! works regardless of the current working directory. Tests load ad-hoc YAML
//! strings via `Catalog::from_yaml_str` to exercise validation without touching
//! the real file; one integration test (`real_catalog_file_loads_and_validates`)
//! loads the actual embedded file to make sure the shipped data itself is valid —
//! per docs/ENGINEERING-STANDARDS.md §5, a schema-conformant *type* is not proof
//! the *data* is conformant.
//!
//! ## Integration points (stubs only — see docs/catalog-integration.md)
//!
//! - #51 (Router `use-model`): calls `Catalog::load_embedded()?.get(id)` to resolve
//!   a model id to its `servable_backends` before switching the router's backend
//!   config. See `Catalog::get`.
//! - #52 (`savants plan --model`): calls `Catalog::load_embedded()?.selectable_for_tier(tier)`
//!   to validate the requested `--model` is actually assignable to the caller's
//!   plan tier before dispatching a SkyPilot provisioning job. See
//!   `Catalog::selectable_for_tier`.
//! - #46 (edge routing dimension): reads `ModelEntry.id` + `.servable_backends` to
//!   populate the KV routing table's model dimension. See `ModelEntry`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

/// The real catalog file, embedded at compile time.
const EMBEDDED_CATALOG_YAML: &str =
    include_str!("../../inference/catalog/models.yaml");

// ---------------------------------------------------------------------------
// Schema types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResaleVerdict {
    Green,
    Yellow,
    Red,
}

impl fmt::Display for ResaleVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResaleVerdict::Green => write!(f, "green"),
            ResaleVerdict::Yellow => write!(f, "yellow"),
            ResaleVerdict::Red => write!(f, "red"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    GpuNode,
    CpuGraniteRapids,
    /// A Savants-provisioned inference node.
    ///
    /// 2026-10-23: the router's CONFIG tag `byo` was removed (it let a
    /// hand-edited router.json point our router at any third-party
    /// endpoint). This is a different axis: a catalog serving-class label in
    /// `inference/catalog/models.yaml`, where `byo` appears 8 times across
    /// live entries. Renaming the data value would break every existing
    /// catalog for no security gain, so the alias keeps old data readable
    /// while new data is written as `provisioned`.
    #[serde(alias = "byo")]
    Provisioned,
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Backend::GpuNode => write!(f, "gpu_node"),
            Backend::CpuGraniteRapids => write!(f, "cpu_granite_rapids"),
            Backend::Provisioned => write!(f, "provisioned"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Base,
    Power,
    Team,
    Sovereign,
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tier::Base => write!(f, "base"),
            Tier::Power => write!(f, "power"),
            Tier::Team => write!(f, "team"),
            Tier::Sovereign => write!(f, "sovereign"),
        }
    }
}

/// Parses the CLI-facing tier string (`savants plan <tier>` — #52). Case
/// insensitive, mirrors `Display` exactly. Note: `docs/SAAS-TASKS.md`'s #52
/// example (`savants plan founder`) uses an older informal tier name that
/// predates this enum -- there is no "founder" variant here. `catalog.rs`'s
/// `Tier` (base/power/team/sovereign) is the one real, tested definition in
/// code (#55), so `savants plan` parses against these four, not "founder".
/// Flagged in docs/plan-flow.md for whoever reconciles the naming.
impl std::str::FromStr for Tier {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "base" => Ok(Tier::Base),
            "power" => Ok(Tier::Power),
            "team" => Ok(Tier::Team),
            "sovereign" => Ok(Tier::Sovereign),
            other => Err(format!(
                "unknown tier '{}' -- valid tiers: base, power, team, sovereign",
                other
            )),
        }
    }
}

/// Status lifecycle enforced by `Catalog::validate`. See module docs and
/// the STATUS LIFECYCLE comment at the top of `inference/catalog/models.yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelStatus {
    Seeded,
    Evaluated,
    Live,
}

impl fmt::Display for ModelStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModelStatus::Seeded => write!(f, "seeded"),
            ModelStatus::Evaluated => write!(f, "evaluated"),
            ModelStatus::Live => write!(f, "live"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct License {
    pub spdx_or_name: String,
    pub verified: bool,
    pub source_url: String,
    pub commercial_hosted_resale: ResaleVerdict,
    #[serde(default)]
    pub tripwires: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quantization {
    pub name: String,
    pub approx_size_gb: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HardwareReq {
    #[serde(default)]
    pub gpu_vram_gb: Option<f64>,
    #[serde(default)]
    pub cpu_ram_gb: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Measured {
    #[serde(default)]
    pub perf: Option<serde_json::Value>,
    #[serde(default)]
    pub eval_scores: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub display_name: String,
    pub hf_repo: String,
    pub license: License,
    pub quantizations: Vec<Quantization>,
    #[serde(default)]
    pub min_hardware: HashMap<String, HardwareReq>,
    pub context_window: u64,
    pub servable_backends: Vec<Backend>,
    #[serde(default)]
    pub tier_availability: Vec<Tier>,
    pub status: ModelStatus,
    #[serde(default)]
    pub eval_run_id: Option<String>,
    #[serde(default)]
    pub measured: Measured,
    #[serde(default)]
    pub notes: Option<String>,
}

impl ModelEntry {
    /// A model has an unmet license condition if its resale verdict isn't
    /// green, or it carries any tripwire text — either means a human needs
    /// to keep watching a threshold (revenue, MAU, per-SKU re-verification).
    pub fn has_unmet_license_condition(&self) -> bool {
        self.license.commercial_hosted_resale != ResaleVerdict::Green
            || !self.license.tripwires.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub catalog_version: u32,
    pub last_updated: String,
    pub models: Vec<ModelEntry>,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum CatalogError {
    Parse(String),
    Validation(Vec<String>),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CatalogError::Parse(e) => write!(f, "catalog YAML parse error: {}", e),
            CatalogError::Validation(errs) => {
                writeln!(f, "catalog schema validation failed ({} error(s)):", errs.len())?;
                for e in errs {
                    writeln!(f, "  - {}", e)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for CatalogError {}

// ---------------------------------------------------------------------------
// Loading + validation
// ---------------------------------------------------------------------------

impl Catalog {
    /// Load and validate the catalog embedded into the binary at compile time
    /// (`inference/catalog/models.yaml`). This is the path #51/#52/#46 use.
    pub fn load_embedded() -> Result<Catalog, CatalogError> {
        Self::from_yaml_str(EMBEDDED_CATALOG_YAML)
    }

    /// Parse + validate a catalog from an arbitrary YAML string. Used directly
    /// by tests; `load_embedded` is a thin wrapper around this for the real file.
    pub fn from_yaml_str(yaml: &str) -> Result<Catalog, CatalogError> {
        let catalog: Catalog =
            serde_yaml::from_str(yaml).map_err(|e| CatalogError::Parse(e.to_string()))?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// Schema validation beyond what serde's type system already enforces.
    /// Returns every violation found (not just the first) so a bad catalog
    /// file gives one useful error report instead of a fix-one-rerun loop.
    fn validate(&self) -> Result<(), CatalogError> {
        let mut errors = Vec::new();
        let mut seen_ids: HashMap<&str, usize> = HashMap::new();

        for (idx, m) in self.models.iter().enumerate() {
            if let Some(prev) = seen_ids.insert(m.id.as_str(), idx) {
                errors.push(format!(
                    "duplicate model id '{}' (entries {} and {})",
                    m.id, prev, idx
                ));
            }

            match m.status {
                ModelStatus::Seeded => {
                    if m.eval_run_id.is_some() {
                        errors.push(format!(
                            "model '{}': status is 'seeded' but eval_run_id is set ({:?}) — \
                             a seeded model must not claim a #57 eval run",
                            m.id, m.eval_run_id
                        ));
                    }
                    if !m.tier_availability.is_empty() {
                        errors.push(format!(
                            "model '{}': status is 'seeded' but tier_availability is non-empty \
                             ({:?}) — a seeded model can never be assigned to a customer tier",
                            m.id, m.tier_availability
                        ));
                    }
                }
                ModelStatus::Evaluated => {
                    if m.eval_run_id.as_deref().unwrap_or("").is_empty() {
                        errors.push(format!(
                            "model '{}': status is 'evaluated' but eval_run_id is missing/empty — \
                             evaluated status requires a passing #57 run id",
                            m.id
                        ));
                    }
                }
                ModelStatus::Live => {
                    if m.eval_run_id.as_deref().unwrap_or("").is_empty() {
                        errors.push(format!(
                            "model '{}': status is 'live' but eval_run_id is missing/empty — \
                             a model cannot go live without a passing #57 eval run",
                            m.id
                        ));
                    }
                    if m.tier_availability.is_empty() {
                        errors.push(format!(
                            "model '{}': status is 'live' but tier_availability is empty — \
                             a live model must be assigned to at least one customer tier",
                            m.id
                        ));
                    }
                }
            }

            if m.quantizations.is_empty() {
                errors.push(format!(
                    "model '{}': quantizations list is empty — at least one quant variant is required",
                    m.id
                ));
            }
            for q in &m.quantizations {
                if q.approx_size_gb <= 0.0 {
                    errors.push(format!(
                        "model '{}': quantization '{}' has non-positive approx_size_gb ({})",
                        m.id, q.name, q.approx_size_gb
                    ));
                }
            }

            if m.servable_backends.is_empty() {
                errors.push(format!(
                    "model '{}': servable_backends is empty — a model must be servable somewhere",
                    m.id
                ));
            }

            if m.context_window == 0 {
                errors.push(format!("model '{}': context_window must be > 0", m.id));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(CatalogError::Validation(errors))
        }
    }

    /// Look up a single model by id. Used by #51's `use-model` to resolve
    /// servable_backends before switching the router's active backend.
    pub fn get(&self, id: &str) -> Option<&ModelEntry> {
        self.models.iter().find(|m| m.id == id)
    }

    /// Models a given tier may select. Status-gated: only `status: live`
    /// entries are ever returned, regardless of what `tier_availability`
    /// claims for a seeded/evaluated entry (validation already forces
    /// seeded entries to have empty tier_availability, but this is the
    /// second, defense-in-depth gate `#52`'s `plan --model` relies on).
    pub fn selectable_for_tier(&self, tier: Tier) -> Vec<&ModelEntry> {
        self.models
            .iter()
            .filter(|m| m.status == ModelStatus::Live)
            .filter(|m| m.tier_availability.contains(&tier))
            .collect()
    }

    /// All models with an unmet license condition (non-green resale verdict
    /// or any tripwire text) — surfaced for a human to keep monitoring
    /// (revenue caps, per-SKU re-verification, branding requirements).
    pub fn tripwire_models(&self) -> Vec<&ModelEntry> {
        self.models
            .iter()
            .filter(|m| m.has_unmet_license_condition())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal-but-complete valid catalog fixture, one model, all required
    /// fields present, status seeded (the only status that doesn't need an
    /// eval_run_id / tier_availability).
    fn valid_seeded_yaml() -> String {
        r#"
catalog_version: 1
last_updated: "2026-08-13"
models:
  - id: test-model
    display_name: "Test Model"
    hf_repo: "org/test-model"
    license:
      spdx_or_name: "MIT"
      verified: true
      source_url: "https://huggingface.co/org/test-model"
      commercial_hosted_resale: green
      tripwires: []
    quantizations:
      - name: "fp8"
        approx_size_gb: 10.0
    min_hardware:
      fp8:
        gpu_vram_gb: 12.0
    context_window: 128000
    servable_backends: [gpu_node, byo]
    tier_availability: []
    status: seeded
    eval_run_id: null
    measured:
      perf: null
      eval_scores: null
"#
        .to_string()
    }

    #[test]
    fn valid_seeded_catalog_parses_all_fields() {
        let catalog = Catalog::from_yaml_str(&valid_seeded_yaml())
            .expect("valid fixture should parse and validate");
        assert_eq!(catalog.catalog_version, 1);
        assert_eq!(catalog.models.len(), 1);
        let m = &catalog.models[0];
        assert_eq!(m.id, "test-model");
        assert_eq!(m.display_name, "Test Model");
        assert_eq!(m.hf_repo, "org/test-model");
        assert_eq!(m.license.spdx_or_name, "MIT");
        assert!(m.license.verified);
        assert_eq!(m.license.commercial_hosted_resale, ResaleVerdict::Green);
        assert_eq!(m.quantizations.len(), 1);
        assert_eq!(m.quantizations[0].approx_size_gb, 10.0);
        assert_eq!(m.context_window, 128000);
        assert_eq!(m.servable_backends, vec![Backend::GpuNode, Backend::Provisioned]);
        assert_eq!(m.status, ModelStatus::Seeded);
        assert_eq!(m.eval_run_id, None);
    }

    #[test]
    fn seeded_model_with_nonempty_tier_availability_is_rejected() {
        let mut yaml = valid_seeded_yaml();
        yaml = yaml.replace("tier_availability: []", "tier_availability: [base]");
        let err = Catalog::from_yaml_str(&yaml).expect_err("should reject seeded+tier_availability");
        match err {
            CatalogError::Validation(errs) => {
                assert!(
                    errs.iter().any(|e| e.contains("test-model") && e.contains("tier_availability")),
                    "expected a validation error mentioning the model id and tier_availability, got: {:?}",
                    errs
                );
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn seeded_model_with_eval_run_id_is_rejected() {
        let mut yaml = valid_seeded_yaml();
        yaml = yaml.replace("eval_run_id: null", "eval_run_id: \"eval-run-123\"");
        let err = Catalog::from_yaml_str(&yaml).expect_err("should reject seeded+eval_run_id");
        match err {
            CatalogError::Validation(errs) => {
                assert!(
                    errs.iter().any(|e| e.contains("test-model") && e.contains("eval_run_id")),
                    "expected a validation error mentioning the model id and eval_run_id, got: {:?}",
                    errs
                );
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn live_model_without_eval_run_id_is_rejected() {
        let mut yaml = valid_seeded_yaml();
        yaml = yaml.replace("status: seeded", "status: live");
        yaml = yaml.replace("tier_availability: []", "tier_availability: [base]");
        let err = Catalog::from_yaml_str(&yaml).expect_err("should reject live without eval_run_id");
        match err {
            CatalogError::Validation(errs) => {
                assert!(
                    errs.iter().any(|e| e.contains("test-model") && e.contains("eval_run_id")),
                    "expected a validation error about missing eval_run_id for live status, got: {:?}",
                    errs
                );
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn live_model_without_tier_availability_is_rejected() {
        let mut yaml = valid_seeded_yaml();
        yaml = yaml.replace("status: seeded", "status: live");
        yaml = yaml.replace("eval_run_id: null", "eval_run_id: \"eval-run-123\"");
        let err = Catalog::from_yaml_str(&yaml).expect_err("should reject live without tier_availability");
        match err {
            CatalogError::Validation(errs) => {
                assert!(
                    errs.iter().any(|e| e.contains("test-model") && e.contains("tier_availability")),
                    "expected a validation error about missing tier_availability for live status, got: {:?}",
                    errs
                );
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn evaluated_model_without_eval_run_id_is_rejected() {
        let mut yaml = valid_seeded_yaml();
        yaml = yaml.replace("status: seeded", "status: evaluated");
        let err = Catalog::from_yaml_str(&yaml).expect_err("should reject evaluated without eval_run_id");
        match err {
            CatalogError::Validation(errs) => {
                assert!(errs.iter().any(|e| e.contains("evaluated")));
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn fully_valid_live_model_passes_validation() {
        let mut yaml = valid_seeded_yaml();
        yaml = yaml.replace("status: seeded", "status: live");
        yaml = yaml.replace("eval_run_id: null", "eval_run_id: \"eval-run-123\"");
        yaml = yaml.replace("tier_availability: []", "tier_availability: [base, power]");
        let catalog = Catalog::from_yaml_str(&yaml).expect("fully valid live model should pass");
        assert_eq!(catalog.models[0].status, ModelStatus::Live);
    }

    #[test]
    fn duplicate_model_ids_are_rejected() {
        let one = valid_seeded_yaml();
        let single_entry = one
            .lines()
            .skip_while(|l| !l.trim_start().starts_with("- id:"))
            .collect::<Vec<_>>()
            .join("\n");
        let yaml = format!(
            "catalog_version: 1\nlast_updated: \"2026-08-13\"\nmodels:\n  {}\n  {}\n",
            single_entry.trim(),
            single_entry.trim(),
        );
        let err = Catalog::from_yaml_str(&yaml).expect_err("duplicate ids should be rejected");
        match err {
            CatalogError::Validation(errs) => {
                assert!(errs.iter().any(|e| e.contains("duplicate model id")));
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn empty_quantizations_list_is_rejected() {
        let yaml = valid_seeded_yaml().replace(
            "quantizations:\n      - name: \"fp8\"\n        approx_size_gb: 10.0\n",
            "quantizations: []\n",
        );
        let err = Catalog::from_yaml_str(&yaml).expect_err("empty quantizations should be rejected");
        match err {
            CatalogError::Validation(errs) => {
                assert!(errs.iter().any(|e| e.contains("quantizations")));
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn malformed_yaml_returns_parse_error_not_panic() {
        let err = Catalog::from_yaml_str("not: [valid, yaml: structure").unwrap_err();
        match err {
            CatalogError::Parse(_) => {}
            other => panic!("expected Parse error, got {:?}", other),
        }
    }

    #[test]
    fn unknown_status_value_is_rejected_with_precise_error() {
        let yaml = valid_seeded_yaml().replace("status: seeded", "status: retired");
        let err = Catalog::from_yaml_str(&yaml).unwrap_err();
        match err {
            CatalogError::Parse(msg) => {
                assert!(
                    msg.to_lowercase().contains("retired") || msg.to_lowercase().contains("status"),
                    "expected a precise error naming the bad value or field, got: {}",
                    msg
                );
            }
            other => panic!("expected Parse error for unknown enum value, got {:?}", other),
        }
    }

    #[test]
    fn missing_required_field_is_rejected_with_precise_error() {
        // drop hf_repo entirely
        let yaml = valid_seeded_yaml()
            .lines()
            .filter(|l| !l.contains("hf_repo"))
            .collect::<Vec<_>>()
            .join("\n");
        let err = Catalog::from_yaml_str(&yaml).unwrap_err();
        match err {
            CatalogError::Parse(msg) => {
                assert!(
                    msg.to_lowercase().contains("hf_repo") || msg.to_lowercase().contains("missing field"),
                    "expected a precise error naming the missing field, got: {}",
                    msg
                );
            }
            other => panic!("expected Parse error for missing field, got {:?}", other),
        }
    }

    // ---- tier-gating ----

    fn two_model_yaml() -> String {
        r#"
catalog_version: 1
last_updated: "2026-08-13"
models:
  - id: seeded-model
    display_name: "Seeded Model"
    hf_repo: "org/seeded-model"
    license:
      spdx_or_name: "MIT"
      verified: true
      source_url: "https://huggingface.co/org/seeded-model"
      commercial_hosted_resale: green
      tripwires: []
    quantizations:
      - name: "fp8"
        approx_size_gb: 10.0
    min_hardware: {}
    context_window: 128000
    servable_backends: [gpu_node]
    tier_availability: []
    status: seeded
    eval_run_id: null
    measured:
      perf: null
      eval_scores: null
  - id: live-model
    display_name: "Live Model"
    hf_repo: "org/live-model"
    license:
      spdx_or_name: "Apache-2.0"
      verified: true
      source_url: "https://huggingface.co/org/live-model"
      commercial_hosted_resale: green
      tripwires: []
    quantizations:
      - name: "fp8"
        approx_size_gb: 20.0
    min_hardware: {}
    context_window: 128000
    servable_backends: [gpu_node, byo]
    tier_availability: [base, power]
    status: live
    eval_run_id: "eval-run-42"
    measured:
      perf: null
      eval_scores: null
"#
        .to_string()
    }

    #[test]
    fn seeded_model_is_never_selectable_for_any_tier() {
        let catalog = Catalog::from_yaml_str(&two_model_yaml()).unwrap();
        for tier in [Tier::Base, Tier::Power, Tier::Team, Tier::Sovereign] {
            let ids: Vec<&str> = catalog
                .selectable_for_tier(tier)
                .iter()
                .map(|m| m.id.as_str())
                .collect();
            assert!(
                !ids.contains(&"seeded-model"),
                "seeded-model must never be selectable (tier={:?}), got {:?}",
                tier,
                ids
            );
        }
    }

    #[test]
    fn live_model_selectable_only_for_its_assigned_tiers() {
        let catalog = Catalog::from_yaml_str(&two_model_yaml()).unwrap();
        let base_ids: Vec<&str> = catalog
            .selectable_for_tier(Tier::Base)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(base_ids, vec!["live-model"]);

        let sovereign_ids: Vec<&str> = catalog
            .selectable_for_tier(Tier::Sovereign)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert!(sovereign_ids.is_empty(), "live-model isn't assigned to sovereign tier");
    }

    #[test]
    fn catalog_get_resolves_by_id() {
        let catalog = Catalog::from_yaml_str(&two_model_yaml()).unwrap();
        assert!(catalog.get("live-model").is_some());
        assert!(catalog.get("does-not-exist").is_none());
    }

    // ---- tripwire surfacing ----

    #[test]
    fn tripwire_models_surfaces_yellow_and_tripwire_entries() {
        let yaml = two_model_yaml().replace(
            "commercial_hosted_resale: green\n      tripwires: []\n    quantizations:\n      - name: \"fp8\"\n        approx_size_gb: 20.0",
            "commercial_hosted_resale: yellow\n      tripwires: [\"revenue cap example\"]\n    quantizations:\n      - name: \"fp8\"\n        approx_size_gb: 20.0",
        );
        let catalog = Catalog::from_yaml_str(&yaml).unwrap();
        let flagged: Vec<&str> = catalog.tripwire_models().iter().map(|m| m.id.as_str()).collect();
        assert_eq!(flagged, vec!["live-model"]);
    }

    #[test]
    fn tripwire_models_empty_when_all_green_and_no_tripwires() {
        let catalog = Catalog::from_yaml_str(&two_model_yaml()).unwrap();
        assert!(catalog.tripwire_models().is_empty());
    }

    // ---- the real, shipped catalog file ----

    #[test]
    fn real_catalog_file_loads_and_validates() {
        let catalog = Catalog::load_embedded()
            .expect("the real inference/catalog/models.yaml must parse and validate cleanly");
        assert!(!catalog.models.is_empty());
    }

    #[test]
    fn real_catalog_honors_the_status_lifecycle() {
        // #57 has run for the first entries: a seeded entry has no eval and is
        // never selectable; a live entry has an eval id and a non-empty tier
        // list; only live entries can be selected, and only for a listed tier.
        let catalog = Catalog::load_embedded().unwrap();
        for m in &catalog.models {
            match m.status {
                ModelStatus::Seeded => {
                    assert!(
                        m.eval_run_id.is_none(),
                        "seeded model '{}' must not carry an eval run id",
                        m.id
                    );
                    assert!(
                        m.tier_availability.is_empty(),
                        "seeded model '{}' must not claim a customer tier",
                        m.id
                    );
                }
                ModelStatus::Evaluated => {
                    assert!(
                        m.eval_run_id.as_deref().map(|s| !s.is_empty()).unwrap_or(false),
                        "evaluated model '{}' must carry an eval run id",
                        m.id
                    );
                }
                ModelStatus::Live => {
                    assert!(
                        m.eval_run_id.as_deref().map(|s| !s.is_empty()).unwrap_or(false),
                        "live model '{}' must carry an eval run id",
                        m.id
                    );
                    assert!(
                        !m.tier_availability.is_empty(),
                        "live model '{}' must be available on at least one tier",
                        m.id
                    );
                }
            }
        }
        for tier in [Tier::Base, Tier::Power, Tier::Team, Tier::Sovereign] {
            let selectable = catalog.selectable_for_tier(tier);
            for m in &selectable {
                assert_eq!(m.status, ModelStatus::Live, "only live models are selectable");
                assert!(
                    m.tier_availability.contains(&tier),
                    "model '{}' selected for {:?} but not listed for it",
                    m.id,
                    tier
                );
            }
            for m in &catalog.models {
                if m.status != ModelStatus::Live || !m.tier_availability.contains(&tier) {
                    assert!(
                        !selectable.iter().any(|s| s.id == m.id),
                        "non-eligible model '{}' appeared for {:?}",
                        m.id,
                        tier
                    );
                }
            }
        }
        // The shipped catalog's current live base set. If a promotion changes
        // this, update the data and this assertion together.
        let base: Vec<&str> = catalog
            .selectable_for_tier(Tier::Base)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        for expected in ["glm-5.2", "deepseek-v4-flash", "kimi-k3"] {
            assert!(
                base.contains(&expected),
                "expected '{}' to be live on base: {:?}",
                expected,
                base
            );
        }
    }

    #[test]
    fn real_catalog_kimi_k3_and_qwen_carry_expected_tripwires() {
        let catalog = Catalog::load_embedded().unwrap();
        let flagged: Vec<&str> = catalog.tripwire_models().iter().map(|m| m.id.as_str()).collect();
        assert!(flagged.contains(&"kimi-k3"), "Kimi K3 must be tripwire-flagged: {:?}", flagged);
        assert!(
            flagged.contains(&"qwen3-coder-480b"),
            "Qwen3-Coder must be tripwire-flagged (verify-per-SKU): {:?}",
            flagged
        );
        let kimi = catalog.get("kimi-k3").unwrap();
        assert_eq!(kimi.license.commercial_hosted_resale, ResaleVerdict::Yellow);
        assert!(kimi.license.tripwires.iter().any(|t| t.contains("20,000,000") || t.contains("20000000")));
    }

    #[test]
    fn real_catalog_green_models_have_no_tripwires() {
        let catalog = Catalog::load_embedded().unwrap();
        for id in ["glm-5.2", "deepseek-v4-flash", "gpt-oss-120b", "gpt-oss-20b"] {
            let m = catalog.get(id).unwrap_or_else(|| panic!("expected seed entry '{}'", id));
            assert_eq!(m.license.commercial_hosted_resale, ResaleVerdict::Green, "{} should be green", id);
            assert!(m.license.tripwires.is_empty(), "{} should have no tripwires", id);
        }
    }

    // -----------------------------------------------------------------
    // Tier::from_str (#52 -- `savants plan <tier>` parsing)
    // -----------------------------------------------------------------

    #[test]
    fn tier_from_str_parses_all_four_case_insensitively() {
        use std::str::FromStr;
        assert_eq!(Tier::from_str("base").unwrap(), Tier::Base);
        assert_eq!(Tier::from_str("Power").unwrap(), Tier::Power);
        assert_eq!(Tier::from_str("TEAM").unwrap(), Tier::Team);
        assert_eq!(Tier::from_str("Sovereign").unwrap(), Tier::Sovereign);
    }

    #[test]
    fn tier_from_str_rejects_unknown_tier_with_valid_list() {
        use std::str::FromStr;
        let err = Tier::from_str("founder").unwrap_err();
        assert!(err.contains("unknown tier 'founder'"));
        assert!(err.contains("base, power, team, sovereign"));
    }

    #[test]
    fn tier_from_str_round_trips_with_display() {
        use std::str::FromStr;
        for t in [Tier::Base, Tier::Power, Tier::Team, Tier::Sovereign] {
            assert_eq!(Tier::from_str(&t.to_string()).unwrap(), t);
        }
    }
}
