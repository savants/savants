//! Router config (#51, P0.6) — `~/.savants/router.json` schema, validation,
//! and API-key-reference resolution.
//!
//! This module owns the *data model* only: parsing, schema validation, and
//! turning an `api_key_ref` into a real secret at the moment it's needed.
//! It does no networking and starts no server — see `router_failover.rs`
//! for the failover engine that consumes this config, and
//! `commands/router.rs` for the CLI surface and file I/O side effects
//! (writing `~/.savants/router.json`, rewriting Claude's settings file).
//!
//! Inherits `crate::anthropic_translate` (per docs/proxy-evaluation.md) for
//! the actual request/response translation and `crate::catalog` (#55) for
//! model validation -- this file's job is backend selection/failover
//! config, not re-deriving either of those.
//!
//! ## Schema shape
//! ```json
//! {
//!   "config_version": 1,
//!   "backends": [
//!     {"name": "cloud", "kind": "savants_cloud", "endpoint": "https://api.savants.cloud/api/v1/router",
//!      "api_key_ref": "pass:savants.dev/cloud-api-key",
//!      "health_check": {"path": "/health", "interval_secs": 30, "timeout_secs": 5}},
//!     {"name": "home-vllm", "kind": "provisioned", "endpoint": "http://192.168.1.50:8000/v1",
//!      "api_key_ref": "file:/home/user/.savants/keys/home-vllm.key", "format": "openai"},
//!     {"name": "direct-anthropic", "kind": "passthrough", "provider": "anthropic",
//!      "endpoint": "https://api.anthropic.com"}
//!   ],
//!   "failover_order": ["cloud", "home-vllm", "direct-anthropic"],
//!   "pinned_backend": null,
//!   "selected_model": {"id": "glm-4.5-air", "dev_override": true}
//! }
//! ```
//!
//! The passthrough carries no `api_key_ref`: its primary credential is the
//! CLIENT's own Anthropic credential (Claude Code's subscription OAuth login),
//! relayed per-request and never persisted -- so the user's plan stays the
//! active credential. A stored `api_key_ref` on a passthrough is a fallback,
//! used only when a client sends no credential of its own.
//!
//! **API keys are never stored inline.** The schema has no `api_key` field at
//! all -- only `api_key_ref`, a `"file:<path>"` or `"pass:<pass-entry>"`
//! string resolved at request time via [`ApiKeyRef`]. [`validate_no_inline_secrets`]
//! is a defense-in-depth check against raw JSON text (someone hand-editing
//! the file and adding a literal `"api_key": "sk-..."` field) since serde
//! would otherwise silently ignore an unknown field rather than catching it.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const ROUTER_CONFIG_VERSION: u32 = 1;

// ===========================================================================
// Schema
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendFormat {
    OpenAi,
    Anthropic,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendKind {
    /// Savants-managed cloud endpoint: the deployed savants.cloud router
    /// gateway (staging: `https://staging.savants.cloud/api/v1/router`).
    /// Anthropic Messages-shaped, authenticated with `Authorization: Bearer
    /// <org key>` -- NOT `x-api-key` and NOT `/v1/messages` (both verified
    /// live 2026-10-14: x-api-key gets 401, `/v1/messages` gets 404).
    /// This hop serves Savants models only. It never receives the client's
    /// Anthropic credential; the local passthrough talks to Anthropic
    /// directly and reaches this backend only after a limit.
    SavantsCloud { endpoint: String, api_key_ref: String },
    /// A Savants-provisioned inference node: the vLLM endpoint that
    /// `savants plan start` brings up on our control plane, addressed by the
    /// host/port that provisioning returned.
    ///
    /// 2026-10-23: this was `Byo` ("bring your own"), documented as "any
    /// OpenAI/Anthropic-compatible endpoint, their keys", and `kind: "byo"`
    /// deserialized straight out of ~/.savants/router.json. That made the
    /// shipped router a general-purpose front end for anyone else's
    /// upstreams -- hand-edit one config file and our failover, health
    /// checking, translation and statusline work drives a competitor's
    /// providers. Nothing in the CLI ever offered it: the ONLY constructor is
    /// provisioning in commands/plan.rs. It was a config-surface artifact,
    /// not a feature anyone asked for.
    ///
    /// Renamed to say what it is, and the serde tag is now `provisioned`, so
    /// a config naming `byo` is rejected rather than silently honoured. If
    /// BYO is ever wanted it comes back deliberately, with its own tier and
    /// licence terms -- not as an unguarded default.
    Provisioned {
        endpoint: String,
        api_key_ref: String,
        format: BackendFormat,
    },
    /// Restores the original upstream provider (instant revert). The
    /// stored `api_key_ref` is an OPTIONAL fallback: the primary path
    /// relays the client's own Anthropic credential per-request (Claude
    /// Code's subscription OAuth login, `Authorization: Bearer sk-ant-oat…`),
    /// so their plan stays the active credential -- never a stored key, and
    /// never the operator's real OAuth token written down anywhere (hard rule,
    /// CLAUDE.md + docs/SAAS-TASKS.md #51: nothing is persisted).
    Passthrough {
        provider: String,
        #[serde(default = "default_anthropic_endpoint")]
        endpoint: String,
        #[serde(default)]
        api_key_ref: Option<String>,
    },
}

fn default_anthropic_endpoint() -> String {
    "https://api.anthropic.com".to_string()
}

fn default_health_path() -> String {
    "/health".to_string()
}
fn default_interval_secs() -> u64 {
    30
}
fn default_timeout_secs() -> u64 {
    5
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthCheckConfig {
    #[serde(default = "default_health_path")]
    pub path: String,
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for HealthCheckConfig {
    fn default() -> Self {
        Self {
            path: default_health_path(),
            interval_secs: default_interval_secs(),
            timeout_secs: default_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackendEntry {
    pub name: String,
    #[serde(flatten)]
    pub kind: BackendKind,
    #[serde(default)]
    pub health_check: HealthCheckConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelectedModel {
    pub id: String,
    /// While every #55 catalog entry is `status: seeded` (pre-#57-eval),
    /// this is the only way to point the router at a model at all. Every
    /// code path that honors this flag MUST log clearly that validation
    /// was bypassed -- see `commands/router.rs::use_model`.
    #[serde(default)]
    pub dev_override: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouterConfig {
    pub config_version: u32,
    pub backends: Vec<BackendEntry>,
    /// Ordered failover priority. Every name must reference a `backends`
    /// entry; not every backend needs to appear (an entry omitted from
    /// this list is configured but never auto-selected).
    pub failover_order: Vec<String>,
    /// Set by `savants router use <backend>` -- manual override. `None`
    /// means fully automatic (first healthy entry in `failover_order`).
    #[serde(default)]
    pub pinned_backend: Option<String>,
    #[serde(default)]
    pub selected_model: Option<SelectedModel>,
}

// ===========================================================================
// Errors
// ===========================================================================

#[derive(Debug, PartialEq, Eq)]
pub enum RouterConfigError {
    Parse(String),
    Validation(Vec<String>),
    InlineSecret(String),
    Io(String),
}

impl std::fmt::Display for RouterConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RouterConfigError::Parse(e) => write!(f, "router.json parse error: {}", e),
            RouterConfigError::Validation(errs) => {
                writeln!(f, "router.json schema validation failed ({} error(s)):", errs.len())?;
                for e in errs {
                    writeln!(f, "  - {}", e)?;
                }
                Ok(())
            }
            RouterConfigError::InlineSecret(e) => write!(
                f,
                "router.json contains an inline secret, which is never allowed: {}",
                e
            ),
            RouterConfigError::Io(e) => write!(f, "router.json I/O error: {}", e),
        }
    }
}

impl std::error::Error for RouterConfigError {}

// ===========================================================================
// Inline-secret guard (raw-text check, independent of the typed schema)
// ===========================================================================

/// Keys that must never appear anywhere in `router.json`, however deeply
/// nested -- these would mean a literal secret got typed into the config
/// instead of an `api_key_ref`. Checked against the *raw parsed JSON tree*
/// so it catches the field regardless of which object it landed on (e.g. a
/// hand-edit that added `"api_key": "sk-..."` inside a backend object that
/// serde would otherwise just silently ignore as an unknown field).
const FORBIDDEN_INLINE_KEYS: &[&str] = &["api_key", "apikey", "secret", "password", "token"];

pub fn validate_no_inline_secrets(raw_json: &str) -> Result<(), RouterConfigError> {
    let value: serde_json::Value = serde_json::from_str(raw_json)
        .map_err(|e| RouterConfigError::Parse(e.to_string()))?;
    let mut hits = Vec::new();
    walk_for_forbidden_keys(&value, "$", &mut hits);
    if hits.is_empty() {
        Ok(())
    } else {
        Err(RouterConfigError::InlineSecret(hits.join(", ")))
    }
}

fn walk_for_forbidden_keys(value: &serde_json::Value, path: &str, hits: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let lower = k.to_lowercase();
                // "api_key_ref" is fine -- it's a reference, not a secret. Only
                // bare forbidden keys (no "_ref" suffix) are a problem.
                let is_ref_field = lower.ends_with("_ref");
                if !is_ref_field && FORBIDDEN_INLINE_KEYS.iter().any(|f| lower == *f) {
                    hits.push(format!("{}.{}", path, k));
                }
                walk_for_forbidden_keys(v, &format!("{}.{}", path, k), hits);
            }
        }
        serde_json::Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                walk_for_forbidden_keys(v, &format!("{}[{}]", path, i), hits);
            }
        }
        _ => {}
    }
}

// ===========================================================================
// API key reference resolution
// ===========================================================================

#[derive(Debug, Clone, PartialEq)]
pub enum ApiKeyRef {
    File(PathBuf),
    Pass(String),
}

impl ApiKeyRef {
    pub fn parse(raw: &str) -> Result<Self, String> {
        if let Some(p) = raw.strip_prefix("file:") {
            if p.is_empty() {
                return Err("api_key_ref 'file:' has an empty path".to_string());
            }
            Ok(ApiKeyRef::File(PathBuf::from(p)))
        } else if let Some(p) = raw.strip_prefix("pass:") {
            if p.is_empty() {
                return Err("api_key_ref 'pass:' has an empty entry name".to_string());
            }
            Ok(ApiKeyRef::Pass(p.to_string()))
        } else {
            Err(format!(
                "api_key_ref '{}' must start with 'file:' or 'pass:' -- inline keys are never allowed",
                raw
            ))
        }
    }

    /// Resolve to the actual secret value. Reads a file or shells out to
    /// `pass show <entry>`. Never logs the resolved value.
    pub fn resolve(&self) -> Result<String, String> {
        match self {
            ApiKeyRef::File(path) => std::fs::read_to_string(path)
                .map(|s| s.trim().to_string())
                .map_err(|e| format!("reading key file {}: {}", path.display(), e)),
            ApiKeyRef::Pass(entry) => {
                let out = std::process::Command::new("pass")
                    .arg("show")
                    .arg(entry)
                    .output()
                    .map_err(|e| format!("running `pass show {}`: {}", entry, e))?;
                if !out.status.success() {
                    return Err(format!(
                        "`pass show {}` exited with {}",
                        entry, out.status
                    ));
                }
                Ok(String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string())
            }
        }
    }
}

/// Whether a passthrough endpoint is Anthropic's real API or loopback for
/// tests. This is the credential boundary in config form: the client's own
/// Anthropic credential may only be sent where it belongs.
fn endpoint_is_anthropic_host(endpoint: &str) -> bool {
    let (https, rest) = match endpoint.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => (true, rest),
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => (false, rest),
        None => (false, endpoint),
        Some(_) => return false,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = hostport
        .rsplit_once(':')
        .map_or(hostport, |(h, p)| {
            if p.chars().all(|c| c.is_ascii_digit()) { h } else { hostport }
        })
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host == "api.anthropic.com" {
        return https;
    }
    host == "localhost" || host == "127.0.0.1" || host == "[::1]" || host == "::1"
}

/// Whether an endpoint addresses a Savants-operated host.
///
/// Host-based, not substring-based: `https://evil.com/?x=savants.cloud` and
/// `https://savants.cloud.attacker.net/` both contain the string and must
/// both be rejected (rule 7 -- whole tokens, never substrings). Parsed by
/// isolating the authority component rather than by matching anywhere in the
/// URL.
///
/// localhost is permitted so our own integration tests and a local gateway
/// replica keep working; it cannot be used to reach a third-party service.
fn endpoint_is_savants_host(endpoint: &str) -> bool {
    let rest = match endpoint.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http") => rest,
        // No scheme: treat the whole string as an authority.
        None => endpoint,
        Some(_) => return false,
    };
    // Authority ends at the first '/', '?' or '#'.
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    // Strip userinfo (anything before '@') -- "savants.cloud@evil.com" is evil.com.
    let hostport = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    // Strip the port.
    let host = hostport.rsplit_once(':').map_or(hostport, |(h, p)| {
        if p.chars().all(|c| c.is_ascii_digit()) { h } else { hostport }
    });
    let host = host.trim_end_matches('.').to_ascii_lowercase();

    // Both registrable domains we operate. savants.dev is included because
    // the gateway has been addressed there historically; restricting to one
    // TLD would reject a host we legitimately run.
    const SAVANTS_DOMAINS: [&str; 2] = ["savants.cloud", "savants.dev"];
    let is_ours = SAVANTS_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")));

    // Loopback is for our own integration tests and a local gateway replica.
    // It cannot be used to reach a third-party service.
    let is_loopback = host == "localhost" || host == "127.0.0.1" || host == "[::1]";

    is_ours || is_loopback
}

impl BackendKind {
    pub fn api_key_ref_str(&self) -> Option<&str> {
        match self {
            BackendKind::SavantsCloud { api_key_ref, .. } => Some(api_key_ref),
            BackendKind::Provisioned { api_key_ref, .. } => Some(api_key_ref),
            BackendKind::Passthrough { api_key_ref, .. } => api_key_ref.as_deref(),
        }
    }

    pub fn endpoint(&self) -> &str {
        match self {
            BackendKind::SavantsCloud { endpoint, .. } => endpoint,
            BackendKind::Provisioned { endpoint, .. } => endpoint,
            BackendKind::Passthrough { endpoint, .. } => endpoint,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            BackendKind::SavantsCloud { .. } => "savants_cloud",
            BackendKind::Provisioned { .. } => "provisioned",
            BackendKind::Passthrough { .. } => "passthrough",
        }
    }
}

// ===========================================================================
// Loading + validation
// ===========================================================================

impl RouterConfig {
    pub fn default_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_default()
            .join(".savants")
            .join("router.json")
    }

    pub fn load(path: &std::path::Path) -> Result<RouterConfig, RouterConfigError> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| RouterConfigError::Io(format!("{}: {}", path.display(), e)))?;
        Self::from_json_str(&raw)
    }

    pub fn from_json_str(raw: &str) -> Result<RouterConfig, RouterConfigError> {
        validate_no_inline_secrets(raw)?;
        let config: RouterConfig =
            serde_json::from_str(raw).map_err(|e| RouterConfigError::Parse(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn save(&self, path: &std::path::Path) -> Result<(), RouterConfigError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| RouterConfigError::Io(format!("{}: {}", parent.display(), e)))?;
        }
        let raw = serde_json::to_string_pretty(self)
            .map_err(|e| RouterConfigError::Io(e.to_string()))?;
        std::fs::write(path, raw)
            .map_err(|e| RouterConfigError::Io(format!("{}: {}", path.display(), e)))
    }

    pub fn get_backend(&self, name: &str) -> Option<&BackendEntry> {
        self.backends.iter().find(|b| b.name == name)
    }

    /// Schema validation beyond what serde's type system enforces. Returns
    /// every violation found, not just the first.
    fn validate(&self) -> Result<(), RouterConfigError> {
        let mut errors = Vec::new();

        if self.config_version != ROUTER_CONFIG_VERSION {
            errors.push(format!(
                "unsupported config_version {} (this build supports {})",
                self.config_version, ROUTER_CONFIG_VERSION
            ));
        }

        if self.backends.is_empty() {
            errors.push("backends is empty -- at least one backend is required".to_string());
        }

        let mut seen_names = std::collections::HashSet::new();
        for b in &self.backends {
            if b.name.trim().is_empty() {
                errors.push("a backend entry has an empty name".to_string());
                continue;
            }
            if !seen_names.insert(b.name.clone()) {
                errors.push(format!("duplicate backend name '{}'", b.name));
            }

            if b.kind.endpoint().trim().is_empty() {
                errors.push(format!("backend '{}': endpoint is empty", b.name));
            }

            // 2026-10-23: `savants_cloud` took a free-form endpoint, so the
            // kind that MEANS "our managed gateway" could be pointed at
            // anyone's. With BYO gone that was the last config path by which
            // the shipped router could be made to serve a third party's
            // upstreams -- the same hole in a different field name.
            //
            // A savants_cloud backend must address a Savants host. A user's
            // own inference node is `provisioned`; their Anthropic subscription
            // is `passthrough` and is pinned to Anthropic/loopback so the
            // credential cannot be redirected to an arbitrary third party.
            if let BackendKind::SavantsCloud { endpoint, .. } = &b.kind {
                if !endpoint_is_savants_host(endpoint) {
                    errors.push(format!(
                        "backend '{}': a 'savants_cloud' backend must point at a \
                         savants.cloud host, got '{}'. Use kind 'provisioned' for \
                         your own inference node or 'passthrough' for your own \
                         Anthropic subscription.",
                        b.name, endpoint
                    ));
                }
            }

            // A passthrough carries the client's own Anthropic subscription
            // credential. It must not be configurable to send that credential
            // to an arbitrary third party. Own inference nodes belong in
            // `provisioned`; they use their own stored key, not this one.
            if let BackendKind::Passthrough { provider, endpoint, .. } = &b.kind {
                if provider != "anthropic" {
                    errors.push(format!(
                        "backend '{}': passthrough provider must be 'anthropic', got '{}'",
                        b.name, provider
                    ));
                }
                if !endpoint_is_anthropic_host(endpoint) {
                    errors.push(format!(
                        "backend '{}': a passthrough backend must point at \
                         api.anthropic.com or loopback, got '{}'",
                        b.name, endpoint
                    ));
                }
            }

            // A passthrough with no stored api_key_ref is valid: the primary
            // credential is the client's own, relayed per-request (the stored
            // ref is only a fallback). Every other kind needs a stored ref.
            match b.kind.api_key_ref_str() {
                Some(raw) => {
                    if let Err(e) = ApiKeyRef::parse(raw) {
                        errors.push(format!("backend '{}': {}", b.name, e));
                    }
                }
                None if !matches!(b.kind, BackendKind::Passthrough { .. }) => {
                    errors.push(format!("backend '{}': missing api_key_ref", b.name));
                }
                None => {}
            }

            if let BackendKind::Passthrough { provider, .. } = &b.kind {
                if provider.trim().is_empty() {
                    errors.push(format!("backend '{}': passthrough provider is empty", b.name));
                }
            }
        }

        if self.failover_order.is_empty() {
            errors.push("failover_order is empty -- at least one backend must be ordered".to_string());
        }
        let mut seen_order = std::collections::HashSet::new();
        for name in &self.failover_order {
            if !seen_names.contains(name) {
                errors.push(format!(
                    "failover_order references unknown backend '{}'",
                    name
                ));
            }
            if !seen_order.insert(name.clone()) {
                errors.push(format!("failover_order lists '{}' more than once", name));
            }
        }

        if let Some(pinned) = &self.pinned_backend {
            if !seen_names.contains(pinned) {
                errors.push(format!(
                    "pinned_backend references unknown backend '{}'",
                    pinned
                ));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(RouterConfigError::Validation(errors))
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn savants_cloud_cannot_be_repointed_at_a_third_party() {
        // 2026-10-23: with BYO removed, this was the LAST config path by
        // which the shipped router could be made to serve someone else's
        // upstreams -- the kind that means "our managed gateway" accepted a
        // free-form endpoint.
        for bad in [
            "https://api.competitor.com/v1/router",
            // Substring traps: all contain "savants.cloud" and must still
            // fail (rule 7 -- whole tokens, never substrings).
            "https://savants.cloud.attacker.net/v1",
            "https://evil.com/?upstream=savants.cloud",
            "https://savants.cloud@evil.com/v1",
            "https://evil.com/savants.cloud/v1",
            // Not http(s) at all.
            "file:///etc/passwd",
        ] {
            let raw = format!(
                r#"{{"config_version": 1,
                     "backends": [{{"name": "cloud", "kind": "savants_cloud",
                       "endpoint": "{bad}", "api_key_ref": "file:/tmp/k"}}],
                     "failover_order": ["cloud"]}}"#
            );
            let cfg: RouterConfig =
                serde_json::from_str(&raw).expect("shape is valid; the HOST is what must fail");
            let err = cfg
                .validate()
                .expect_err(&format!("{bad} must be rejected as a savants_cloud endpoint"));
            let msg = format!("{err}");
            assert!(
                msg.contains("savants.cloud host"),
                "the error must say why, got: {msg}"
            );
        }
    }

    #[test]
    fn a_real_savants_cloud_endpoint_still_validates() {
        // The constraint must not break the shipped default or staging.
        for ok in [
            "https://api.savants.cloud/api/v1/router",
            "https://staging.savants.cloud/api/v1/router",
            "https://savants.cloud/api/v1/router",
            "http://localhost:8787/api/v1/router",
            "http://127.0.0.1:4100/api/v1/router",
        ] {
            let raw = format!(
                r#"{{"config_version": 1,
                     "backends": [{{"name": "cloud", "kind": "savants_cloud",
                       "endpoint": "{ok}", "api_key_ref": "file:/tmp/k"}}],
                     "failover_order": ["cloud"]}}"#
            );
            let cfg: RouterConfig = serde_json::from_str(&raw).expect("parses");
            cfg.validate()
                .unwrap_or_else(|e| panic!("{ok} must validate, got: {e}"));
        }
    }

    #[test]
    fn plaintext_anthropic_passthrough_is_rejected() {
        let raw = r#"{"config_version": 1,
            "backends": [
                {"name": "direct", "kind": "passthrough", "provider": "anthropic",
                 "endpoint": "http://api.anthropic.com"}
            ],
            "failover_order": ["direct"]}"#;
        let cfg: RouterConfig = serde_json::from_str(raw).expect("shape is valid");
        let err = cfg.validate().expect_err("HTTP must not be allowed for Anthropic");
        assert!(format!("{err}").contains("api.anthropic.com"));
    }

    #[test]
    fn a_users_own_node_is_unrestricted_but_the_subscription_is_pinned() {
        // The point of the constraint is to stop OUR gateway kind and the
        // customer's Anthropic credential being repointed. A user's own node
        // may still use any host; the subscription passthrough may not.
        let raw = r#"{"config_version": 1,
            "backends": [
                {"name": "mine", "kind": "provisioned", "endpoint": "http://10.9.9.9:8000/v1",
                 "format": "openai", "api_key_ref": "file:/tmp/k"},
                {"name": "direct", "kind": "passthrough", "provider": "anthropic"}
            ],
            "failover_order": ["mine", "direct"]}"#;
        let cfg: RouterConfig = serde_json::from_str(raw).expect("parses");
        cfg.validate().expect("a user's own node stays unrestricted; direct uses Anthropic");

        let bad = r#"{"config_version": 1,
            "backends": [
                {"name": "direct", "kind": "passthrough", "provider": "anthropic",
                 "endpoint": "https://evil.example/v1"}
            ],
            "failover_order": ["direct"]}"#;
        let cfg: RouterConfig = serde_json::from_str(bad).expect("shape is valid");
        let err = cfg.validate().expect_err("a passthrough must not target a third party");
        assert!(format!("{err}").contains("api.anthropic.com"));
    }


    #[test]
    fn a_byo_backend_is_rejected_not_silently_dropped() {
        // 2026-10-23: `kind: "byo"` used to deserialize into a backend that
        // pointed the router at ANY OpenAI/Anthropic-compatible endpoint with
        // the user's own keys. Nothing in the CLI offered it -- the only
        // constructor was Savants provisioning -- so it was a config-surface
        // artifact that turned our failover, health checking, translation and
        // statusline work into a general-purpose front end for someone else's
        // upstreams.
        //
        // The tag is gone. A config naming it must FAIL, loudly: a silent
        // drop would leave a user with a failover_order referencing a backend
        // that no longer exists, which is worse than a parse error.
        let raw = r#"{
            "config_version": 1,
            "backends": [
                {"name": "theirs", "kind": "byo", "endpoint": "https://api.someone-else.com/v1",
                 "format": "openai", "api_key_ref": "env:THEIR_KEY"}
            ],
            "failover_order": ["theirs"]
        }"#;
        let err = serde_json::from_str::<RouterConfig>(raw)
            .expect_err("a `byo` backend must be refused, not accepted");
        let msg = err.to_string();
        assert!(
            msg.contains("byo") || msg.contains("unknown variant") || msg.contains("kind"),
            "the error must name the offending tag so the user can fix it, got: {msg}"
        );
    }

    #[test]
    fn a_provisioned_backend_still_loads() {
        // The rename must not break `savants plan start`, which is the only
        // legitimate producer of this backend kind.
        let raw = r#"{
            "config_version": 1,
            "backends": [
                {"name": "plan-node", "kind": "provisioned", "endpoint": "http://10.0.0.5:8000/v1",
                 "format": "openai", "api_key_ref": "file:/tmp/k.key"}
            ],
            "failover_order": ["plan-node"]
        }"#;
        let cfg: RouterConfig =
            serde_json::from_str(raw).expect("a provisioned backend must still load");
        assert_eq!(cfg.backends.len(), 1);
        match &cfg.backends[0].kind {
            BackendKind::Provisioned { endpoint, .. } => {
                assert_eq!(endpoint, "http://10.0.0.5:8000/v1")
            }
            other => panic!("expected Provisioned, got {other:?}"),
        }
    }

    use super::*;

    fn valid_config_json() -> &'static str {
        r#"{
            "config_version": 1,
            "backends": [
                {"name": "cloud", "kind": "savants_cloud", "endpoint": "https://cloud.savants.dev/v1",
                 "api_key_ref": "pass:savants.dev/cloud-api-key"},
                {"name": "home-vllm", "kind": "provisioned", "endpoint": "http://192.168.1.50:8000/v1",
                 "api_key_ref": "file:/tmp/home-vllm.key", "format": "openai"},
                {"name": "direct", "kind": "passthrough", "provider": "anthropic",
                 "endpoint": "https://api.anthropic.com", "api_key_ref": "pass:anthropic.com/api-key"}
            ],
            "failover_order": ["cloud", "home-vllm", "direct"],
            "pinned_backend": null,
            "selected_model": {"id": "glm-4.5-air", "dev_override": true}
        }"#
    }

    #[test]
    fn parses_a_valid_config_with_all_three_backend_kinds() {
        let cfg = RouterConfig::from_json_str(valid_config_json()).expect("should parse");
        assert_eq!(cfg.config_version, 1);
        assert_eq!(cfg.backends.len(), 3);
        assert_eq!(cfg.failover_order, vec!["cloud", "home-vllm", "direct"]);
        assert!(cfg.pinned_backend.is_none());
        assert_eq!(cfg.selected_model.as_ref().unwrap().id, "glm-4.5-air");
        assert!(cfg.selected_model.as_ref().unwrap().dev_override);

        match &cfg.get_backend("home-vllm").unwrap().kind {
            BackendKind::Provisioned { format, .. } => assert_eq!(*format, BackendFormat::OpenAi),
            other => panic!("expected Provisioned, got {:?}", other),
        }
    }

    #[test]
    fn health_check_defaults_apply_when_omitted() {
        let cfg = RouterConfig::from_json_str(valid_config_json()).unwrap();
        let hc = &cfg.get_backend("cloud").unwrap().health_check;
        assert_eq!(hc.path, "/health");
        assert_eq!(hc.interval_secs, 30);
        assert_eq!(hc.timeout_secs, 5);
    }

    #[test]
    fn rejects_unsupported_config_version() {
        let json = valid_config_json().replace("\"config_version\": 1", "\"config_version\": 99");
        let err = RouterConfig::from_json_str(&json).unwrap_err();
        match err {
            RouterConfigError::Validation(errs) => {
                assert!(errs.iter().any(|e| e.contains("unsupported config_version")));
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn rejects_empty_backends() {
        let json = r#"{"config_version": 1, "backends": [], "failover_order": []}"#;
        let err = RouterConfig::from_json_str(json).unwrap_err();
        match err {
            RouterConfigError::Validation(errs) => {
                assert!(errs.iter().any(|e| e.contains("backends is empty")));
                assert!(errs.iter().any(|e| e.contains("failover_order is empty")));
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn rejects_duplicate_backend_names() {
        let json = r#"{
            "config_version": 1,
            "backends": [
                {"name": "a", "kind": "passthrough", "provider": "anthropic", "api_key_ref": "pass:x"},
                {"name": "a", "kind": "passthrough", "provider": "anthropic", "api_key_ref": "pass:y"}
            ],
            "failover_order": ["a"]
        }"#;
        let err = RouterConfig::from_json_str(json).unwrap_err();
        match err {
            RouterConfigError::Validation(errs) => {
                assert!(errs.iter().any(|e| e.contains("duplicate backend name 'a'")));
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn rejects_failover_order_referencing_unknown_backend() {
        let json = r#"{
            "config_version": 1,
            "backends": [
                {"name": "a", "kind": "passthrough", "provider": "anthropic", "api_key_ref": "pass:x"}
            ],
            "failover_order": ["a", "ghost"]
        }"#;
        let err = RouterConfig::from_json_str(json).unwrap_err();
        match err {
            RouterConfigError::Validation(errs) => {
                assert!(errs
                    .iter()
                    .any(|e| e.contains("failover_order references unknown backend 'ghost'")));
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn rejects_pinned_backend_referencing_unknown_backend() {
        let json = r#"{
            "config_version": 1,
            "backends": [
                {"name": "a", "kind": "passthrough", "provider": "anthropic", "api_key_ref": "pass:x"}
            ],
            "failover_order": ["a"],
            "pinned_backend": "ghost"
        }"#;
        let err = RouterConfig::from_json_str(json).unwrap_err();
        match err {
            RouterConfigError::Validation(errs) => {
                assert!(errs
                    .iter()
                    .any(|e| e.contains("pinned_backend references unknown backend 'ghost'")));
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn rejects_inline_api_key_field_anywhere_in_the_document() {
        // Someone hand-edited the file and typed a literal secret instead of
        // a reference -- serde would otherwise silently ignore this as an
        // unknown field. The raw-text guard must catch it before that.
        let json = r#"{
            "config_version": 1,
            "backends": [
                {"name": "a", "kind": "provisioned", "endpoint": "http://x", "format": "openai",
                 "api_key_ref": "file:/tmp/x", "api_key": "sk-example-inline-is-refused"}
            ],
            "failover_order": ["a"]
        }"#;
        let err = RouterConfig::from_json_str(json).unwrap_err();
        match err {
            RouterConfigError::InlineSecret(msg) => {
                assert!(msg.contains("api_key"), "message was: {}", msg);
            }
            other => panic!("expected InlineSecret error, got {:?}", other),
        }
    }

    #[test]
    fn api_key_ref_field_itself_is_not_flagged_as_inline_secret() {
        // Sanity check the "_ref" exemption doesn't make the whole check a
        // no-op: "api_key_ref" must be allowed (it's a reference), plain
        // "api_key" must not.
        validate_no_inline_secrets(valid_config_json()).expect("api_key_ref alone must pass");
    }

    #[test]
    fn rejects_api_key_ref_without_file_or_pass_prefix() {
        let json = r#"{
            "config_version": 1,
            "backends": [
                {"name": "a", "kind": "provisioned", "endpoint": "http://x", "format": "openai",
                 "api_key_ref": "just-a-bare-string"}
            ],
            "failover_order": ["a"]
        }"#;
        let err = RouterConfig::from_json_str(json).unwrap_err();
        match err {
            RouterConfigError::Validation(errs) => {
                assert!(errs.iter().any(|e| e.contains("must start with 'file:' or 'pass:'")));
            }
            other => panic!("expected Validation error, got {:?}", other),
        }
    }

    #[test]
    fn api_key_ref_parses_file_and_pass_forms() {
        let f = ApiKeyRef::parse("file:/home/user/.savants/keys/x.key").unwrap();
        assert_eq!(f, ApiKeyRef::File(PathBuf::from("/home/user/.savants/keys/x.key")));

        let p = ApiKeyRef::parse("pass:anthropic.com/api-key").unwrap();
        assert_eq!(p, ApiKeyRef::Pass("anthropic.com/api-key".to_string()));

        assert!(ApiKeyRef::parse("sk-inline-literal").is_err());
    }

    #[test]
    fn api_key_ref_file_resolves_from_disk() {
        let dir = std::env::temp_dir().join(format!("savants-router-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("test.key");
        std::fs::write(&key_path, "sk-test-value-123\n").unwrap();

        let key_ref = ApiKeyRef::File(key_path.clone());
        assert_eq!(key_ref.resolve().unwrap(), "sk-test-value-123");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn api_key_ref_file_resolve_errors_clearly_when_missing() {
        let key_ref = ApiKeyRef::File(PathBuf::from("/nonexistent/path/that/does/not/exist.key"));
        let err = key_ref.resolve().unwrap_err();
        assert!(err.contains("nonexistent"));
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = std::env::temp_dir().join(format!("savants-router-test-rt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("router.json");

        let cfg = RouterConfig::from_json_str(valid_config_json()).unwrap();
        cfg.save(&path).unwrap();
        let loaded = RouterConfig::load(&path).unwrap();
        assert_eq!(cfg, loaded);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_missing_file_is_a_clear_io_error() {
        let err = RouterConfig::load(std::path::Path::new("/nonexistent/router.json")).unwrap_err();
        match err {
            RouterConfigError::Io(_) => {}
            other => panic!("expected Io error, got {:?}", other),
        }
    }
}
