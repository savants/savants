use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::PathBuf;

/// Internal state — not a user-facing config file.
///
/// Like gcloud, all configuration happens via commands:
///   savants connect      → authenticates to savants.cloud
///   savants mcp install  → configures MCP for AI tools
///   savants up            → auto-detects everything
///
/// Users never edit this file. It's stored at ~/.savants/state.json
/// and managed entirely by the CLI. Env vars override for CI/automation.
pub const CLOUD_ENDPOINT: &str = "https://api.savants.cloud";

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct State {
    /// Graph connection (auto-detected or set via env vars)
    #[serde(default)]
    pub graph_host: String,
    #[serde(default)]
    pub graph_port: u16,
    #[serde(default)]
    pub graph_name: String,

    /// Cloud authentication (set by `savants connect`)
    pub cloud_device_token: Option<String>,
    pub cloud_device_id: Option<String>,
    pub cloud_org: Option<String>,
    /// Cloud token (alternate key used by some flows)
    #[serde(default)]
    pub cloud_token: Option<String>,
    /// LLM router API keys (provider name -> key). Grafted from the EE
    /// lineage 2026-10-17; the router reads vendor keys through this.
    #[serde(default)]
    pub router_keys: std::collections::HashMap<String, String>,
}

impl State {
    fn state_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".savants")
            .join("state.json")
    }

    pub fn load() -> Self {
        let path = Self::state_path();
        if path.exists() {
            fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        } else {
            Self::default()
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::state_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(self)?;
        fs::write(&path, content)
    }

    /// Graph host — env var overrides stored state.
    pub fn graph_host(&self) -> String {
        env::var("SAVANTS_HOST").unwrap_or_else(|_| {
            if self.graph_host.is_empty() {
                "localhost".to_string()
            } else {
                self.graph_host.clone()
            }
        })
    }

    /// Graph port — env var overrides stored state.
    pub fn graph_port(&self) -> u16 {
        env::var("SAVANTS_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| {
                if self.graph_port == 0 { 6379 } else { self.graph_port }
            })
    }

    /// Graph name — env var overrides stored state.
    pub fn graph_name(&self) -> String {
        env::var("SAVANTS_MEMORY").unwrap_or_else(|_| {
            if self.graph_name.is_empty() {
                "savants".to_string()
            } else {
                self.graph_name.clone()
            }
        })
    }

    /// Cloud token — env var overrides stored state.
    pub fn cloud_token(&self) -> Option<String> {
        env::var("SAVANTS_TOKEN").ok()
            .or_else(|| env::var("SAVANTS_API_KEY").ok())
            .or_else(|| self.cloud_token.clone())
            .or_else(|| self.cloud_device_token.clone())
    }

    pub fn is_cloud_authenticated(&self) -> bool {
        self.cloud_token().is_some()
    }

    /// Graph name for a cluster (convention: hyphens → underscores).
    pub fn cluster_graph_name(cluster: &str) -> String {
        cluster.replace('-', "_")
    }

    pub fn router_key(&self, name: &str) -> Option<String> {
        self.router_keys.get(name)
            .cloned()
            .filter(|k| !k.is_empty())
    }

    pub fn set_router_key(&mut self, name: &str, key: Option<&str>) -> std::io::Result<()> {
        match key {
            Some(k) if !k.is_empty() => {
                self.router_keys.insert(name.to_string(), k.to_string());
            }
            _ => {
                self.router_keys.remove(name);
            }
        }
        self.save()
    }
}

// ===========================================================================
// Cloud connectivity judgment (ENGINEERING-STANDARDS.md §8 / task #60)
// ===========================================================================
//
// `cloud_device_token` is a short-lived OAuth device-flow JWT with no
// refresh flow (see `commands/connect.rs`'s comment on why the durable org
// API key is saved alongside it). `cloud_token` is that durable API key --
// the credential every real cloud call actually authenticates with
// (`mcp/cloud_proxy.rs`). Any code that decides "is the user connected to
// savants.cloud" MUST judge that off `cloud_token` alone, via an
// authenticated probe -- never off `cloud_device_token`, and never off mere
// presence of a field. This is what actually broke on 2026-09-05: a routine
// device-token expiry made a connectivity check report "not connected" while
// the durable key still worked.

/// Outcome of checking whether the durable cloud API key still works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudStatus {
    /// No durable API key stored at all -- genuinely never connected.
    NotConnected,
    /// Durable key present and an authenticated probe accepted it.
    Connected { org: Option<String> },
    /// Durable key present but the cloud rejected it (401/403) -- the
    /// credential itself is invalid/revoked, not just unproven. This is the
    /// one case that needs an actionable re-auth prompt.
    NeedsReauth,
}

/// Result of a single authenticated probe call against the durable key.
/// `Unknown` covers anything that isn't a clear auth rejection (network
/// error, timeout, 5xx) -- these fail OPEN (treated as still-connected)
/// rather than flipping the UI to "not connected" over a transient blip.
/// Session/auth resilience means never dropping a session on a false
/// negative; a real credential rejection (`Unauthorized`) is the only thing
/// that should trigger a re-auth prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Ok,
    Unauthorized,
    Unknown,
}

/// Something that can check whether a durable API key still works.
/// Production wiring uses [`HttpCloudProbe`] (a real HTTPS call); tests
/// inject a canned outcome so no test ever hits api.savants.cloud for real.
pub trait CloudProbe {
    fn check(&self, token: &str) -> ProbeOutcome;
}

/// Classify cloud connectivity from stored state + a probe, using ONLY the
/// durable `cloud_token` field -- deliberately bypasses
/// `State::cloud_token()`'s device-token fallback, which exists for making
/// best-effort calls, not for connectivity judgments.
pub fn classify_cloud_status(state: &State, probe: &dyn CloudProbe) -> CloudStatus {
    let token = match state.cloud_token.as_deref().filter(|t| !t.is_empty()) {
        Some(t) => t,
        None => return CloudStatus::NotConnected,
    };
    match probe.check(token) {
        ProbeOutcome::Ok | ProbeOutcome::Unknown => {
            CloudStatus::Connected { org: state.cloud_org.clone() }
        }
        ProbeOutcome::Unauthorized => CloudStatus::NeedsReauth,
    }
}

/// Real probe: a cheap authenticated GET against the durable key.
/// `/api/v1/org` is a lightweight, already-authenticated endpoint -- any
/// endpoint that requires auth and does negligible work on the server would
/// do. A short timeout keeps `savants status` responsive; a timeout or
/// network error classifies as [`ProbeOutcome::Unknown`], not
/// [`ProbeOutcome::Unauthorized`] -- offline is not the same as revoked.
pub struct HttpCloudProbe;

impl CloudProbe for HttpCloudProbe {
    fn check(&self, token: &str) -> ProbeOutcome {
        let url = format!("{}/api/v1/org", CLOUD_ENDPOINT);
        let client = match reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
        {
            Ok(c) => c,
            Err(_) => return ProbeOutcome::Unknown,
        };
        match client.get(&url).bearer_auth(token).send() {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if status == 401 || status == 403 {
                    ProbeOutcome::Unauthorized
                } else if resp.status().is_success() {
                    ProbeOutcome::Ok
                } else {
                    ProbeOutcome::Unknown
                }
            }
            Err(_) => ProbeOutcome::Unknown,
        }
    }
}

// --- grafted from the EE lineage, 2026-10-17 ---------------------
// The router writes vendor keys through this. Also a security fix:
// creates at 0600 rather than write-then-chmod, closing a TOCTOU window
// on the file holding every vendor key.
pub fn write_private(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    // 2026-10-03 security review: create AT 0600, not write-then-chmod.
    // The old pattern had a TOCTOU window where state.json (all vendor
    // keys) was briefly world-readable on first creation.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(content.as_bytes())?;
        return Ok(());
    }
    #[cfg(not(unix))]
    {
        fs::write(path, content)?;
        Ok(())
    }
}

#[cfg(test)]
mod cloud_status_tests {
    //! ENGINEERING-STANDARDS.md §8 / task #60 (session/auth resilience).
    //!
    //! Motivating incident (2026-09-05): `cloud_device_token` (a short-lived
    //! OAuth device JWT with no refresh flow) expired. `savants status`
    //! judged cloud connectivity off presence of a token field that could be
    //! satisfied by the device token, so an expired device session could
    //! read as "not connected" even though `cloud_token` (the durable org
    //! API key -- the credential every real cloud call actually uses, see
    //! `cloud_proxy.rs`) still worked fine. These tests lock down that
    //! `classify_cloud_status` judges connectivity from `cloud_token` ONLY,
    //! via an authenticated probe -- never from `cloud_device_token`, and
    //! never from presence alone.
    use super::*;

    struct MockProbe(ProbeOutcome);
    impl CloudProbe for MockProbe {
        fn check(&self, _token: &str) -> ProbeOutcome {
            self.0.clone()
        }
    }

    fn state_with(cloud_token: Option<&str>, cloud_device_token: Option<&str>) -> State {
        State {
            cloud_token: cloud_token.map(|s| s.to_string()),
            cloud_device_token: cloud_device_token.map(|s| s.to_string()),
            cloud_org: Some("acme".to_string()),
            ..State::default()
        }
    }

    #[test]
    fn no_durable_key_is_not_connected_even_with_a_live_device_token() {
        // A valid, unexpired device token must NOT count -- only the durable
        // key is the credential of record for connectivity judgments.
        let state = state_with(None, Some("device-jwt-still-valid"));
        let probe = MockProbe(ProbeOutcome::Ok);
        assert_eq!(classify_cloud_status(&state, &probe), CloudStatus::NotConnected);
    }

    #[test]
    fn durable_key_present_and_probe_succeeds_is_connected() {
        let state = state_with(Some("sk_live_abc123"), None);
        let probe = MockProbe(ProbeOutcome::Ok);
        assert_eq!(
            classify_cloud_status(&state, &probe),
            CloudStatus::Connected { org: Some("acme".to_string()) }
        );
    }

    #[test]
    fn durable_key_present_but_expired_device_token_does_not_matter() {
        // The exact incident shape: durable key good, device token garbage/expired.
        let state = state_with(Some("sk_live_abc123"), Some("expired-device-jwt"));
        let probe = MockProbe(ProbeOutcome::Ok);
        assert_eq!(
            classify_cloud_status(&state, &probe),
            CloudStatus::Connected { org: Some("acme".to_string()) }
        );
    }

    #[test]
    fn durable_key_rejected_by_cloud_needs_reauth() {
        // The durable key ITSELF is invalid/revoked (real 401) -- this is the
        // one case that must produce an actionable re-auth outcome, not a
        // bare "not connected".
        let state = state_with(Some("sk_live_revoked"), None);
        let probe = MockProbe(ProbeOutcome::Unauthorized);
        assert_eq!(classify_cloud_status(&state, &probe), CloudStatus::NeedsReauth);
    }

    #[test]
    fn network_hiccup_fails_open_instead_of_flipping_to_not_connected() {
        // A transient network/5xx error while probing must not report the
        // scarier "not connected" -- §8 bans a false negative dropping the
        // session over something that isn't actually an auth rejection.
        let state = state_with(Some("sk_live_abc123"), None);
        let probe = MockProbe(ProbeOutcome::Unknown);
        assert_eq!(
            classify_cloud_status(&state, &probe),
            CloudStatus::Connected { org: Some("acme".to_string()) }
        );
    }

    #[test]
    fn empty_string_durable_key_counts_as_not_connected() {
        let state = state_with(Some(""), None);
        let probe = MockProbe(ProbeOutcome::Ok);
        assert_eq!(classify_cloud_status(&state, &probe), CloudStatus::NotConnected);
    }
}
