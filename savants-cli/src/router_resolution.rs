//! Model-to-backend resolution — the compatibility check #51 shipped without.
//!
//! #55's catalog records, per model, which *serving hardware class* can run it
//! (`servable_backends: gpu_node | cpu_granite_rapids | provisioned`). #51's
//! `router.json` records, per backend, *who owns the endpoint*
//! (`savants_cloud | provisioned | passthrough`). Those are two different axes, which
//! is why nothing ever connected them: `router use-model` validates a model's
//! `status` and stops, so today nothing prevents selecting a model the
//! configured backends cannot serve (documented as an open gap in
//! `docs/catalog-integration.md`, "What changed vs. the original sketch" #1).
//!
//! This module is that mapping, kept pure and sync — no I/O, no HTTP — so the
//! CLI (`router use-model`, `router use`) and #46's routing table consume one
//! shared answer instead of each deriving its own. #51 inherited
//! `anthropic_translate` from #42 the same way.
//!
//! ## What the mapping can and cannot know
//!
//! `provisioned` → [`Backend::Provisioned`] is exact. The other two are not:
//!
//! - `savants_cloud` is a Savants-managed endpoint, but `router.json` records
//!   no hardware class for it, so this module cannot tell a GPU node from a
//!   CPU one. It resolves to [`Backend::GpuNode`] only — deliberately *not*
//!   `cpu_granite_rapids`, which the catalog's own header calls a
//!   "plausible CPU-inference candidate," NOT verified, until #56/#57 confirm
//!   the CPU track. `docs/catalog-integration.md` ("Contract #46 should
//!   honor") spells out the same rule for #46: never read a
//!   `cpu_granite_rapids` listing as "a node exists." Honoring it here means a
//!   model listed *only* on that track is reported unservable today, with a
//!   reason that names #56/#57 rather than looking like a mismatch.
//! - `passthrough` restores the original upstream vendor and serves that
//!   vendor's own model ids. No open-weights catalog entry is servable through
//!   it, so it maps to the empty set.
//!
//! Both are recorded as [`UnservableReason`] variants rather than a bare
//! `false`, because "this backend serves no catalog model at all" and "this
//! model needs hardware we haven't confirmed" are different facts for a caller
//! to act on, and a CLI that collapses them produces a misleading error.

use crate::catalog::{Backend, ModelEntry};
use crate::router_config::{BackendEntry, BackendKind, RouterConfig};

/// Serving hardware classes a given router backend can be trusted to run
/// today. See the module docs for why `savants_cloud` excludes
/// `cpu_granite_rapids` and `passthrough` is empty.
pub fn catalog_backends(kind: &BackendKind) -> &'static [Backend] {
    match kind {
        // No hardware class is recorded in router.json, and the CPU track is
        // candidate-only until #56/#57 — so GPU node is the only class a
        // savants_cloud endpoint can be trusted to serve today.
        BackendKind::SavantsCloud { .. } => &[Backend::GpuNode],
        BackendKind::Provisioned { .. } => &[Backend::Provisioned],
        // Serves the upstream vendor's own model ids, never a catalog entry.
        BackendKind::Passthrough { .. } => &[],
    }
}

/// Why a backend cannot serve a model. Separate variants because a caller
/// (and a human reading a CLI error) needs to tell these apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnservableReason {
    /// The backend kind serves the upstream vendor's own models, not catalog
    /// entries (`passthrough`).
    BackendServesNoCatalogModels,
    /// The model's `servable_backends` and the backend's classes don't
    /// overlap at all — a genuine capability mismatch.
    NoSharedBackendClass,
    /// The only overlap is `cpu_granite_rapids`, which is candidate-only
    /// until #56/#57 confirm the CPU track.
    OnlyUnconfirmedCpuTrack,
}

impl std::fmt::Display for UnservableReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnservableReason::BackendServesNoCatalogModels => write!(
                f,
                "it restores the upstream vendor and serves that vendor's own model ids, \
                 not catalog entries"
            ),
            UnservableReason::NoSharedBackendClass => {
                write!(f, "the model does not list a serving backend it provides")
            }
            UnservableReason::OnlyUnconfirmedCpuTrack => write!(
                f,
                "the model is listed only on the cpu_granite_rapids track, which is a \
                 candidate listing and not a confirmed node until #56/#57 land"
            ),
        }
    }
}

/// Whether one backend can serve one model, and why not when it can't.
pub fn compatibility(
    backend: &BackendEntry,
    model: &ModelEntry,
) -> Result<(), UnservableReason> {
    let serves = catalog_backends(&backend.kind);
    if serves.is_empty() {
        return Err(UnservableReason::BackendServesNoCatalogModels);
    }
    if model.servable_backends.iter().any(|b| serves.contains(b)) {
        return Ok(());
    }
    // No overlap. Distinguish "the catalog claims a Savants-side listing we
    // just can't trust yet" from a flat capability mismatch, so the CLI can
    // point at #56/#57 instead of implying the model is simply wrong for
    // this backend.
    let cpu_track_only = model
        .servable_backends
        .iter()
        .all(|b| *b == Backend::CpuGraniteRapids);
    if cpu_track_only && serves.contains(&Backend::GpuNode) {
        return Err(UnservableReason::OnlyUnconfirmedCpuTrack);
    }
    Err(UnservableReason::NoSharedBackendClass)
}

/// Configured backends that can serve `model`, in `failover_order`.
///
/// Backends absent from `failover_order` are excluded: per
/// [`RouterConfig::failover_order`]'s own contract an omitted entry is
/// "configured but never auto-selected," so counting it here would report a
/// model as servable by a backend the router will never reach for.
pub fn backends_serving<'a>(
    config: &'a RouterConfig,
    model: &ModelEntry,
) -> Vec<&'a BackendEntry> {
    config
        .failover_order
        .iter()
        .filter_map(|name| config.get_backend(name))
        .filter(|backend| compatibility(backend, model).is_ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;

    /// One-model catalog fixture whose `servable_backends` the caller picks.
    /// Goes through `Catalog::from_yaml_str` (not a hand-built struct) so the
    /// fixture is held to the same validation the shipped YAML is.
    fn model_servable_on(backends: &str) -> ModelEntry {
        let yaml = format!(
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
    servable_backends: {}
    tier_availability: []
    status: seeded
    eval_run_id: null
    measured:
      perf: null
      eval_scores: null
"#,
            backends
        );
        Catalog::from_yaml_str(&yaml)
            .expect("fixture must parse and validate")
            .models
            .remove(0)
    }

    fn config_from(json: &str) -> RouterConfig {
        RouterConfig::from_json_str(json).expect("fixture config must parse and validate")
    }

    fn provisioned_backend() -> BackendEntry {
        config_from(
            r#"{
                "config_version": 1,
                "backends": [{"name": "mine", "kind": "provisioned", "endpoint": "http://127.0.0.1:9001",
                              "format": "openai", "api_key_ref": "pass:x"}],
                "failover_order": ["mine"]
            }"#,
        )
        .backends
        .remove(0)
    }

    fn savants_cloud_backend() -> BackendEntry {
        config_from(
            r#"{
                "config_version": 1,
                "backends": [{"name": "cloud", "kind": "savants_cloud",
                              "endpoint": "https://api.savants.cloud/api/v1/router", "api_key_ref": "pass:x"}],
                "failover_order": ["cloud"]
            }"#,
        )
        .backends
        .remove(0)
    }

    fn passthrough_backend() -> BackendEntry {
        config_from(
            r#"{
                "config_version": 1,
                "backends": [{"name": "revert", "kind": "passthrough",
                              "provider": "anthropic", "api_key_ref": "pass:x"}],
                "failover_order": ["revert"]
            }"#,
        )
        .backends
        .remove(0)
    }

    // --- catalog_backends: the mapping itself --------------------------------

    #[test]
    fn provisioned_backend_maps_to_its_serving_class() {
        assert_eq!(catalog_backends(&provisioned_backend().kind), &[Backend::Provisioned]);
    }

    #[test]
    fn savants_cloud_maps_to_gpu_node_only_not_the_unconfirmed_cpu_track() {
        // Not [GpuNode, CpuGraniteRapids]: router.json records no hardware
        // class, and cpu_granite_rapids is candidate-only until #56/#57.
        assert_eq!(
            catalog_backends(&savants_cloud_backend().kind),
            &[Backend::GpuNode]
        );
    }

    #[test]
    fn passthrough_maps_to_no_serving_class_at_all() {
        assert!(catalog_backends(&passthrough_backend().kind).is_empty());
    }

    // --- compatibility: one backend vs one model ----------------------------

    #[test]
    fn provisioned_backend_serves_a_model_that_lists_it() {
        let model = model_servable_on("[gpu_node, provisioned]");
        assert_eq!(compatibility(&provisioned_backend(), &model), Ok(()));
    }

    #[test]
    fn provisioned_backend_cannot_serve_a_gpu_only_model() {
        let model = model_servable_on("[gpu_node]");
        assert_eq!(
            compatibility(&provisioned_backend(), &model),
            Err(UnservableReason::NoSharedBackendClass)
        );
    }

    #[test]
    fn savants_cloud_serves_a_gpu_node_model() {
        let model = model_servable_on("[gpu_node, provisioned]");
        assert_eq!(compatibility(&savants_cloud_backend(), &model), Ok(()));
    }

    #[test]
    fn savants_cloud_cannot_serve_a_model_listed_only_on_the_cpu_track() {
        // Distinct from NoSharedBackendClass: the catalog *does* claim a
        // Savants-side listing, it just isn't a confirmed one yet.
        let model = model_servable_on("[cpu_granite_rapids]");
        assert_eq!(
            compatibility(&savants_cloud_backend(), &model),
            Err(UnservableReason::OnlyUnconfirmedCpuTrack)
        );
    }

    #[test]
    fn savants_cloud_serves_a_model_on_both_gpu_and_cpu_tracks() {
        // The unconfirmed CPU listing must not poison an otherwise-fine
        // gpu_node model.
        let model = model_servable_on("[gpu_node, cpu_granite_rapids]");
        assert_eq!(compatibility(&savants_cloud_backend(), &model), Ok(()));
    }

    #[test]
    fn passthrough_serves_no_catalog_model_even_a_byo_one() {
        let model = model_servable_on("[gpu_node, provisioned]");
        assert_eq!(
            compatibility(&passthrough_backend(), &model),
            Err(UnservableReason::BackendServesNoCatalogModels)
        );
    }

    // --- backends_serving: resolution across a whole config -----------------

    #[test]
    fn backends_serving_returns_matching_backends_in_failover_order() {
        let config = config_from(
            r#"{
                "config_version": 1,
                "backends": [
                    {"name": "mine", "kind": "provisioned", "endpoint": "http://127.0.0.1:9001",
                     "format": "openai", "api_key_ref": "pass:x"},
                    {"name": "cloud", "kind": "savants_cloud",
                     "endpoint": "https://api.savants.cloud/api/v1/router", "api_key_ref": "pass:y"}
                ],
                "failover_order": ["cloud", "mine"]
            }"#,
        );
        let model = model_servable_on("[gpu_node, provisioned]");

        let names: Vec<&str> = backends_serving(&config, &model)
            .iter()
            .map(|b| b.name.as_str())
            .collect();
        // failover_order, not declaration order.
        assert_eq!(names, vec!["cloud", "mine"]);
    }

    #[test]
    fn backends_serving_omits_a_backend_that_cannot_serve_the_model() {
        let config = config_from(
            r#"{
                "config_version": 1,
                "backends": [
                    {"name": "mine", "kind": "provisioned", "endpoint": "http://127.0.0.1:9001",
                     "format": "openai", "api_key_ref": "pass:x"},
                    {"name": "cloud", "kind": "savants_cloud",
                     "endpoint": "https://api.savants.cloud/api/v1/router", "api_key_ref": "pass:y"}
                ],
                "failover_order": ["cloud", "mine"]
            }"#,
        );
        let model = model_servable_on("[gpu_node]");

        let names: Vec<&str> = backends_serving(&config, &model)
            .iter()
            .map(|b| b.name.as_str())
            .collect();
        assert_eq!(names, vec!["cloud"]);
    }

    #[test]
    fn backends_serving_skips_a_backend_absent_from_failover_order() {
        // "mine" can serve the model but is never auto-selected, so reporting
        // it as serving would overstate what the router will actually reach.
        let config = config_from(
            r#"{
                "config_version": 1,
                "backends": [
                    {"name": "cloud", "kind": "savants_cloud",
                     "endpoint": "https://api.savants.cloud/api/v1/router", "api_key_ref": "pass:y"},
                    {"name": "mine", "kind": "provisioned", "endpoint": "http://127.0.0.1:9001",
                     "format": "openai", "api_key_ref": "pass:x"}
                ],
                "failover_order": ["cloud"]
            }"#,
        );
        let model = model_servable_on("[byo]");

        assert!(backends_serving(&config, &model).is_empty());
    }

    #[test]
    fn backends_serving_is_empty_when_only_passthrough_is_configured() {
        let config = config_from(
            r#"{
                "config_version": 1,
                "backends": [{"name": "revert", "kind": "passthrough",
                              "provider": "anthropic", "api_key_ref": "pass:x"}],
                "failover_order": ["revert"]
            }"#,
        );
        let model = model_servable_on("[gpu_node, provisioned]");

        assert!(backends_serving(&config, &model).is_empty());
    }

    // --- the real shipped catalog, not just the type -----------------------

    #[test]
    fn every_shipped_catalog_model_is_servable_by_some_backend_kind() {
        // ENGINEERING-STANDARDS.md §5: a schema-conformant *type* is not proof
        // the *data* is conformant. A shipped entry no backend kind can serve
        // is unreachable by construction — worth failing the build over.
        let catalog = Catalog::load_embedded().expect("embedded catalog must load");
        let kinds = [
            savants_cloud_backend(),
            provisioned_backend(),
            passthrough_backend(),
        ];

        for model in &catalog.models {
            let servable = kinds.iter().any(|b| compatibility(b, model).is_ok());
            assert!(
                servable,
                "catalog model '{}' lists servable_backends {:?}, which no router backend \
                 kind can serve — it is unselectable by construction",
                model.id,
                model.servable_backends
            );
        }
    }
}
