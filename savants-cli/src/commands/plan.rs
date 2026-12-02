//! `savants plan` (#52, P0.7) — self-serve provisioning CLI surface:
//! `savants plan <tier> [--model <id>] [--backend k8s|gpu] [--dev-override]`,
//! `savants plan status`, `savants plan stop`.
//!
//! Talks HTTP to the existing `workers/api` control plane (`POST
//! /api/v1/plan`, `GET /api/v1/plan/status`, `POST /api/v1/plan/stop`) --
//! this module owns the client + the "write the result into the router"
//! integration, not the provisioning itself (that's the containerized
//! runner under `runner/`, which polls the same control plane's
//! `/api/v1/runner/jobs` endpoints, a separate auth surface this CLI never
//! touches).
//!
//! **Model/tier validation is server-side** (the control plane owns the
//! catalog-as-JSON snapshot per docs/catalog-integration.md) -- this client
//! sends the request and surfaces whatever the server says. It does not
//! re-implement `Catalog::selectable_for_tier` locally, to avoid exactly
//! the "two schemas claiming the same thing" drift risk
//! docs/ENGINEERING-STANDARDS.md warns about.
//!
//! On a `ready` status, [`apply_ready_backend`] writes/updates a `byo`
//! backend entry in `~/.savants/router.json` (via `router_config`) named
//! `"savants-plan"`, pins the router to it, and writes the endpoint's API
//! key to `~/.savants/keys/plan-<job_id>.key` (never inline in
//! `router.json` -- same `file:`/`pass:`-only convention #51 enforces).
//! This is what makes "the next prompt just works" true: `savants router
//! enable --yes` (or an already-enabled router, which re-reads config live)
//! picks the new backend up immediately.

use crate::router_config::{ApiKeyRef, BackendEntry, BackendFormat, BackendKind, RouterConfig};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The production control plane. This is the default on purpose: a shipped CLI
/// must not send production users to staging. Staging is opt-in via
/// `--control-plane-url` or `SAVANTS_PLAN_URL`.
pub const DEFAULT_CONTROL_PLANE_URL: &str = "https://api.savants.cloud";

/// Staging control plane, for internal testing only. Never the default.
pub const STAGING_CONTROL_PLANE_URL: &str = "https://staging.savants.cloud";
pub const PLAN_BACKEND_NAME: &str = "savants-plan";

// ===========================================================================
// Control-plane HTTP client
// ===========================================================================

#[derive(Debug, Clone)]
pub struct PlanClient {
    pub base_url: String,
    pub token: Option<String>,
    pub http: reqwest::Client,
}

impl PlanClient {
    /// `base_url` defaults to the production control plane
    /// ([`DEFAULT_CONTROL_PLANE_URL`]); override via `--control-plane-url`
    /// or the `SAVANTS_PLAN_URL` env var (CLI wrapper resolves that, this
    /// constructor just takes the final value so it's testable without env
    /// mutation).
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Self {
        Self { base_url: base_url.into(), token, http: reqwest::Client::new() }
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }
}

#[derive(Debug, Serialize)]
struct StartPlanRequest<'a> {
    tier: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    backend: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dev_override: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PlanStartResponse {
    pub job_id: String,
    pub status: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PlanStatusResponse {
    pub job_id: String,
    pub status: String,
    pub tier: String,
    pub model: Option<String>,
    pub backend: String,
    #[serde(default)]
    pub endpoint_host: Option<String>,
    #[serde(default)]
    pub endpoint_port: Option<u16>,
    #[serde(default)]
    pub endpoint_api_key: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    error: Option<String>,
    message: Option<String>,
}

async fn read_error(resp: reqwest::Response) -> String {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if let Ok(e) = serde_json::from_str::<ErrorBody>(&body) {
        format!(
            "{} ({})",
            e.message.or(e.error).unwrap_or_else(|| "request failed".to_string()),
            status
        )
    } else if body.is_empty() {
        format!("request failed ({})", status)
    } else {
        format!("{} ({})", body, status)
    }
}

/// `POST /api/v1/plan` -- create (or idempotently return) a provisioning job.
pub async fn start_plan(
    client: &PlanClient,
    tier: &str,
    model: Option<&str>,
    backend: &str,
    dev_override: bool,
) -> Result<PlanStartResponse, String> {
    let url = format!("{}/api/v1/plan", client.base_url.trim_end_matches('/'));
    let body = StartPlanRequest { tier, model, backend, dev_override };
    let resp = client
        .auth(client.http.post(&url).json(&body))
        .send()
        .await
        .map_err(|e| format!("POST {}: {}", url, e))?;

    if !resp.status().is_success() {
        return Err(read_error(resp).await);
    }
    resp.json::<PlanStartResponse>()
        .await
        .map_err(|e| format!("parsing plan response: {}", e))
}

/// `GET /api/v1/plan/status?job_id=...`
pub async fn poll_status(client: &PlanClient, job_id: &str) -> Result<PlanStatusResponse, String> {
    let url = format!(
        "{}/api/v1/plan/status?job_id={}",
        client.base_url.trim_end_matches('/'),
        job_id
    );
    let resp = client
        .auth(client.http.get(&url))
        .send()
        .await
        .map_err(|e| format!("GET {}: {}", url, e))?;

    if !resp.status().is_success() {
        return Err(read_error(resp).await);
    }
    resp.json::<PlanStatusResponse>()
        .await
        .map_err(|e| format!("parsing plan status response: {}", e))
}

/// `POST /api/v1/plan/stop`
pub async fn stop_plan(client: &PlanClient, job_id: &str) -> Result<(), String> {
    let url = format!("{}/api/v1/plan/stop", client.base_url.trim_end_matches('/'));
    let resp = client
        .auth(client.http.post(&url).json(&serde_json::json!({ "job_id": job_id })))
        .send()
        .await
        .map_err(|e| format!("POST {}: {}", url, e))?;

    if !resp.status().is_success() {
        return Err(read_error(resp).await);
    }
    Ok(())
}

// ===========================================================================
// Router integration: on `ready`, write the endpoint into router.json
// ===========================================================================

#[derive(Debug, Clone)]
pub struct PlanRouterPaths {
    pub router_config_path: PathBuf,
    pub keys_dir: PathBuf,
}

impl PlanRouterPaths {
    pub fn default_paths() -> Self {
        let home = dirs::home_dir().unwrap_or_default();
        Self {
            router_config_path: home.join(".savants").join("router.json"),
            keys_dir: home.join(".savants").join("keys"),
        }
    }
}

/// Writes the endpoint API key to `<keys_dir>/plan-<job_id>.key` and
/// upserts a `byo`/openai backend entry named [`PLAN_BACKEND_NAME`] into
/// `router.json`, pinning the router to it. Creates a fresh, empty
/// `router.json` if none exists yet (a brand-new `savants plan` user has
/// nothing to load). Returns a human-readable summary line for the CLI to
/// print.
pub fn apply_ready_backend(paths: &PlanRouterPaths, status: &PlanStatusResponse) -> Result<String, String> {
    let host = status
        .endpoint_host
        .as_deref()
        .ok_or_else(|| "status is 'ready' but endpoint_host is missing".to_string())?;
    let port = status
        .endpoint_port
        .ok_or_else(|| "status is 'ready' but endpoint_port is missing".to_string())?;
    let api_key = status
        .endpoint_api_key
        .as_deref()
        .ok_or_else(|| "status is 'ready' but endpoint_api_key is missing".to_string())?;

    std::fs::create_dir_all(&paths.keys_dir).map_err(|e| e.to_string())?;
    let key_path = paths.keys_dir.join(format!("plan-{}.key", status.job_id));
    std::fs::write(&key_path, api_key).map_err(|e| e.to_string())?;

    let mut config = match RouterConfig::load(&paths.router_config_path) {
        Ok(c) => c,
        Err(_) => RouterConfig {
            config_version: crate::router_config::ROUTER_CONFIG_VERSION,
            backends: Vec::new(),
            failover_order: Vec::new(),
            pinned_backend: None,
            selected_model: None,
        },
    };

    let endpoint = format!("http://{}:{}/v1", host, port);
    let entry = BackendEntry {
        name: PLAN_BACKEND_NAME.to_string(),
        kind: BackendKind::Provisioned {
            endpoint,
            api_key_ref: format!("file:{}", key_path.display()),
            format: BackendFormat::OpenAi,
        },
        health_check: Default::default(),
    };

    match config.backends.iter_mut().find(|b| b.name == PLAN_BACKEND_NAME) {
        Some(existing) => *existing = entry,
        None => config.backends.push(entry),
    }
    if !config.failover_order.iter().any(|n| n == PLAN_BACKEND_NAME) {
        config.failover_order.insert(0, PLAN_BACKEND_NAME.to_string());
    }
    config.pinned_backend = Some(PLAN_BACKEND_NAME.to_string());

    config.save(&paths.router_config_path).map_err(|e| e.to_string())?;

    Ok(format!(
        "wrote backend '{}' ({}) into {} and pinned the router to it",
        PLAN_BACKEND_NAME,
        format!("http://{}:{}/v1", host, port),
        paths.router_config_path.display()
    ))
}

// ===========================================================================
// Live CLI wrappers
// ===========================================================================

fn resolve_control_plane_url(override_url: Option<String>) -> String {
    override_url
        .or_else(|| std::env::var("SAVANTS_PLAN_URL").ok())
        .unwrap_or_else(|| DEFAULT_CONTROL_PLANE_URL.to_string())
}

fn resolve_token() -> Option<String> {
    std::env::var("SAVANTS_PLAN_TOKEN").ok()
}

/// Last-started job id, remembered locally so `savants plan status` /
/// `savants plan stop` don't require repeating it on every call.
fn last_job_state_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("last-plan-job.txt")
}

pub async fn run_start(tier: &str, model: Option<String>, backend: &str, dev_override: bool, control_plane_url: Option<String>) {
    use std::str::FromStr;
    if let Err(e) = crate::catalog::Tier::from_str(tier) {
        eprintln!("{}: {}", "Error".to_string(), e);
        std::process::exit(1);
    }

    let client = PlanClient::new(resolve_control_plane_url(control_plane_url), resolve_token());
    match start_plan(&client, tier, model.as_deref(), backend, dev_override).await {
        Ok(resp) => {
            println!("Plan job created: {} (status: {})", resp.job_id, resp.status);
            println!("  Track with: savants plan status");
            if let Some(parent) = last_job_state_path().parent() {
                std::fs::create_dir_all(parent).ok();
            }
            std::fs::write(last_job_state_path(), &resp.job_id).ok();
        }
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
}

pub async fn run_status(job_id: Option<String>, control_plane_url: Option<String>) {
    let job_id = match job_id.or_else(|| std::fs::read_to_string(last_job_state_path()).ok()) {
        Some(id) => id.trim().to_string(),
        None => {
            eprintln!("Error: no job id given and no prior `savants plan` run found. Pass --job-id.");
            std::process::exit(1);
        }
    };

    let client = PlanClient::new(resolve_control_plane_url(control_plane_url), resolve_token());
    match poll_status(&client, &job_id).await {
        Ok(status) => {
            println!("Job {}: {}", status.job_id, status.status);
            println!("  tier: {}  backend: {}  model: {}", status.tier, status.backend, status.model.as_deref().unwrap_or("(default)"));
            if let Some(err) = &status.error_message {
                println!("  error: {}", err);
            }
            if status.status == "ready" {
                let paths = PlanRouterPaths::default_paths();
                match apply_ready_backend(&paths, &status) {
                    Ok(msg) => println!("  {}", msg),
                    Err(e) => eprintln!("  Warning: could not update router config: {}", e),
                }
            }
        }
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
}

pub async fn run_stop(job_id: Option<String>, control_plane_url: Option<String>) {
    let job_id = match job_id.or_else(|| std::fs::read_to_string(last_job_state_path()).ok()) {
        Some(id) => id.trim().to_string(),
        None => {
            eprintln!("Error: no job id given and no prior `savants plan` run found. Pass --job-id.");
            std::process::exit(1);
        }
    };

    let client = PlanClient::new(resolve_control_plane_url(control_plane_url), resolve_token());
    match stop_plan(&client, &job_id).await {
        Ok(()) => println!("Stop requested for job {}. Teardown happens asynchronously -- check `savants plan status`.", job_id),
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::{get, post}, Json, Router};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    async fn mock_control_plane() -> (String, Arc<Mutex<Vec<String>>>) {
        let requests_seen = Arc::new(Mutex::new(Vec::new()));
        let seen = requests_seen.clone();

        let app = Router::new()
            .route(
                "/api/v1/plan",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(format!("POST /api/v1/plan {}", body));
                        Json(serde_json::json!({ "job_id": "job-123", "status": "pending" }))
                    }
                }),
            )
            .route(
                "/api/v1/plan/status",
                get(|| async {
                    Json(serde_json::json!({
                        "job_id": "job-123",
                        "status": "ready",
                        "tier": "power",
                        "model": "glm-4.5-air",
                        "backend": "k8s",
                        "endpoint_host": "10.0.0.5",
                        "endpoint_port": 8000,
                        "endpoint_api_key": "vllm-secret-key",
                        "error_message": null
                    }))
                }),
            )
            .route(
                "/api/v1/plan/stop",
                post(|| async { Json(serde_json::json!({ "ok": true })) }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok(); });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        (format!("http://{}", addr), requests_seen)
    }

    #[tokio::test]
    async fn start_plan_posts_tier_model_backend_and_returns_job_id() {
        let (base_url, seen) = mock_control_plane().await;
        let client = PlanClient::new(base_url, Some("test-token".to_string()));

        let resp = start_plan(&client, "power", Some("glm-4.5-air"), "k8s", true).await.unwrap();
        assert_eq!(resp.job_id, "job-123");
        assert_eq!(resp.status, "pending");

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("\"tier\":\"power\""));
        assert!(requests[0].contains("\"model\":\"glm-4.5-air\""));
        assert!(requests[0].contains("\"backend\":\"k8s\""));
        assert!(requests[0].contains("\"dev_override\":true"));
    }

    #[tokio::test]
    async fn poll_status_parses_ready_response_with_endpoint() {
        let (base_url, _seen) = mock_control_plane().await;
        let client = PlanClient::new(base_url, None);

        let status = poll_status(&client, "job-123").await.unwrap();
        assert_eq!(status.status, "ready");
        assert_eq!(status.endpoint_host.as_deref(), Some("10.0.0.5"));
        assert_eq!(status.endpoint_port, Some(8000));
        assert_eq!(status.endpoint_api_key.as_deref(), Some("vllm-secret-key"));
    }

    #[tokio::test]
    async fn stop_plan_succeeds_against_the_stop_endpoint() {
        let (base_url, _seen) = mock_control_plane().await;
        let client = PlanClient::new(base_url, None);
        stop_plan(&client, "job-123").await.expect("stop should succeed");
    }

    #[tokio::test]
    async fn start_plan_surfaces_a_clear_error_on_non_success_status() {
        let app = Router::new().route(
            "/api/v1/plan",
            post(|| async {
                (
                    axum::http::StatusCode::FORBIDDEN,
                    Json(serde_json::json!({"error": "model_not_available", "message": "model 'glm-5.2' is not available on the power tier"})),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok(); });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        let client = PlanClient::new(format!("http://{}", addr), None);
        let err = start_plan(&client, "power", Some("glm-5.2"), "k8s", false).await.unwrap_err();
        assert!(err.contains("not available on the power tier"), "got: {}", err);
    }

    // -----------------------------------------------------------------
    // apply_ready_backend (router.json integration)
    // -----------------------------------------------------------------

    fn temp_plan_paths(tag: &str) -> PlanRouterPaths {
        let dir = std::env::temp_dir().join(format!("savants-plan-test-{}-{}", std::process::id(), tag));
        std::fs::create_dir_all(&dir).unwrap();
        PlanRouterPaths {
            router_config_path: dir.join("router.json"),
            keys_dir: dir.join("keys"),
        }
    }

    fn ready_status() -> PlanStatusResponse {
        PlanStatusResponse {
            job_id: "job-123".to_string(),
            status: "ready".to_string(),
            tier: "power".to_string(),
            model: Some("glm-4.5-air".to_string()),
            backend: "k8s".to_string(),
            endpoint_host: Some("10.0.0.5".to_string()),
            endpoint_port: Some(8000),
            endpoint_api_key: Some("vllm-secret-key".to_string()),
            error_message: None,
        }
    }

    #[test]
    fn default_control_plane_is_production_not_staging() {
        // Guard for a shipped-CLI bug: the default used to be staging, which
        // would send real users to the staging control plane.
        assert!(
            !DEFAULT_CONTROL_PLANE_URL.contains("staging"),
            "the default control plane must never be staging: {}",
            DEFAULT_CONTROL_PLANE_URL
        );
        assert_eq!(DEFAULT_CONTROL_PLANE_URL, "https://api.savants.cloud");
        assert_ne!(DEFAULT_CONTROL_PLANE_URL, STAGING_CONTROL_PLANE_URL);
    }

    #[test]
    fn staging_control_plane_is_still_reachable_on_purpose() {
        let resolved = resolve_control_plane_url(Some(STAGING_CONTROL_PLANE_URL.to_string()));
        assert_eq!(resolved, STAGING_CONTROL_PLANE_URL);
    }

    #[test]
    fn resolve_control_plane_url_defaults_to_production() {
        if std::env::var("SAVANTS_PLAN_URL").is_ok() {
            return; // environment-dependent; covered by the tests above
        }
        assert_eq!(resolve_control_plane_url(None), DEFAULT_CONTROL_PLANE_URL);
    }

    #[test]
    fn apply_ready_backend_creates_router_json_from_scratch_when_missing() {
        let paths = temp_plan_paths("fresh");
        assert!(!paths.router_config_path.exists());

        let msg = apply_ready_backend(&paths, &ready_status()).unwrap();
        assert!(msg.contains(PLAN_BACKEND_NAME));

        let config = RouterConfig::load(&paths.router_config_path).unwrap();
        assert_eq!(config.backends.len(), 1);
        assert_eq!(config.pinned_backend.as_deref(), Some(PLAN_BACKEND_NAME));
        match &config.get_backend(PLAN_BACKEND_NAME).unwrap().kind {
            BackendKind::Provisioned { endpoint, format, .. } => {
                assert_eq!(endpoint, "http://10.0.0.5:8000/v1");
                assert_eq!(*format, BackendFormat::OpenAi);
            }
            other => panic!("expected Provisioned backend, got {:?}", other),
        }
    }

    #[test]
    fn apply_ready_backend_writes_the_api_key_to_a_file_never_inline() {
        let paths = temp_plan_paths("keyfile");
        apply_ready_backend(&paths, &ready_status()).unwrap();

        let key_path = paths.keys_dir.join("plan-job-123.key");
        assert!(key_path.exists());
        assert_eq!(std::fs::read_to_string(&key_path).unwrap(), "vllm-secret-key");

        let config = RouterConfig::load(&paths.router_config_path).unwrap();
        match &config.get_backend(PLAN_BACKEND_NAME).unwrap().kind {
            BackendKind::Provisioned { api_key_ref, .. } => {
                assert!(api_key_ref.starts_with("file:"));
                assert!(api_key_ref.contains("plan-job-123.key"));
            }
            other => panic!("expected Provisioned backend, got {:?}", other),
        }
    }

    #[test]
    fn apply_ready_backend_upserts_existing_entry_without_duplicating() {
        let paths = temp_plan_paths("upsert");
        apply_ready_backend(&paths, &ready_status()).unwrap();

        let mut second = ready_status();
        second.endpoint_host = Some("10.0.0.99".to_string());
        apply_ready_backend(&paths, &second).unwrap();

        let config = RouterConfig::load(&paths.router_config_path).unwrap();
        assert_eq!(config.backends.len(), 1, "must update in place, not duplicate");
        assert_eq!(
            config.failover_order.iter().filter(|n| *n == PLAN_BACKEND_NAME).count(),
            1,
            "must not duplicate the failover_order entry either"
        );
        match &config.get_backend(PLAN_BACKEND_NAME).unwrap().kind {
            BackendKind::Provisioned { endpoint, .. } => assert_eq!(endpoint, "http://10.0.0.99:8000/v1"),
            other => panic!("expected Provisioned backend, got {:?}", other),
        }
    }

    #[test]
    fn apply_ready_backend_errors_clearly_when_endpoint_fields_are_missing() {
        let paths = temp_plan_paths("missing-endpoint");
        let mut status = ready_status();
        status.endpoint_host = None;
        let err = apply_ready_backend(&paths, &status).unwrap_err();
        assert!(err.contains("endpoint_host"));
    }

    #[test]
    fn apply_ready_backend_preserves_other_existing_backends() {
        let paths = temp_plan_paths("preserve");
        let existing = RouterConfig {
            config_version: crate::router_config::ROUTER_CONFIG_VERSION,
            backends: vec![BackendEntry {
                name: "direct-anthropic".to_string(),
                kind: BackendKind::Passthrough {
                    provider: "anthropic".to_string(),
                    endpoint: "https://api.anthropic.com".to_string(),
                    api_key_ref: Some("pass:anthropic.com/api-key".to_string()),
                },
                health_check: Default::default(),
            }],
            failover_order: vec!["direct-anthropic".to_string()],
            pinned_backend: None,
            selected_model: None,
        };
        existing.save(&paths.router_config_path).unwrap();

        apply_ready_backend(&paths, &ready_status()).unwrap();

        let config = RouterConfig::load(&paths.router_config_path).unwrap();
        assert_eq!(config.backends.len(), 2);
        assert!(config.get_backend("direct-anthropic").is_some(), "must not clobber pre-existing backends");
        assert_eq!(config.failover_order, vec![PLAN_BACKEND_NAME.to_string(), "direct-anthropic".to_string()]);
    }
}
