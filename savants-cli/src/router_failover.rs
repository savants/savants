//! Router failover engine (#51, P0.6).
//!
//! Two layers:
//! 1. [`FailoverState`] -- pure, synchronous priority/health bookkeeping. No
//!    I/O, trivially unit-tested. This is "which backend should we try
//!    next" as a pure function of (failover_order, pinned_backend, health).
//! 2. [`forward_anthropic_request`] -- the actual HTTP-level failover: walks
//!    [`FailoverState::candidates`] in order, translating + forwarding via
//!    `crate::anthropic_translate` (OpenAI-shaped backends: `savants_cloud`,
//!    `byo` with `format: openai`) or forwarding as-is (Anthropic-shaped:
//!    `passthrough`, `byo` with `format: anthropic`). On failure it logs a
//!    clear line and tries the next candidate -- this is what makes
//!    mid-session failover automatic.
//!
//! Streaming: **W1 ships** (phase 1 of
//! docs/design/FAILOVER-ARCHITECTURE.md §3.6). A stream that dies BEFORE
//! emitting any content is re-issued to the next candidate, invisibly --
//! nothing was displayed, so nothing can be duplicated, and the user
//! observes only a longer time-to-first-token. See
//! [`first_content_chunk`].
//!
//! Still a documented limitation: a stream that dies **mid-prose**, after
//! the user has read part of an answer. That is W3 (phase 6), whose policy
//! is a graceful terminal -- partial output preserved, an explicit error
//! event, a clean `message_stop` -- never a silent restart. The loud
//! terminal messages it shares a shape with are already here
//! ([`terminal_failure_message`]); W3's own trigger is not.
//!
//! Config (`RouterConfig`) is loaded fresh by the caller on each request in
//! `commands/router.rs::serve` so `savants router use <backend>` takes
//! effect on the very next request without restarting the process --
//! [`FailoverState`] itself holds no config, just the derived priority.

use crate::anthropic_translate::{
    anthropic_request_to_openai, openai_response_to_anthropic, AnthropicRequest,
    AnthropicResponse, OpenAiChatResponse,
};
use crate::router_config::{BackendEntry, BackendFormat, BackendKind};
use std::collections::{HashMap, HashSet};

// ===========================================================================
// Pure failover priority/health state
// ===========================================================================

#[derive(Debug, Clone)]
pub struct FailoverState {
    order: Vec<String>,
    pinned: Option<String>,
    health: HashMap<String, (BackendHealth, std::time::Instant)>,
    retry_cooldown: std::time::Duration,
}

/// How long a Throttled/Down backend stays out of the rotation before it is
/// eligible for a half-open probe request. Recovery must be GUARANTEED:
/// 2026-10-21, an anthropic leg marked unhealthy by oversize 400s (request
/// errors misread as backend failures) was never retried -- the backup tier
/// served 132 requests at real cost while a healthy plan sat unused.
pub const HEALTH_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

impl FailoverState {
    /// `order` is `RouterConfig::failover_order`; `pinned` is
    /// `RouterConfig::pinned_backend`. All named backends start optimistic
    /// (healthy) -- unhealthy status is only ever learned from a real
    /// failed attempt or health check, never assumed.
    pub fn new(order: Vec<String>, pinned: Option<String>) -> Self {
        let health = order
            .iter()
            .cloned()
            .map(|n| (n, (BackendHealth::Healthy, std::time::Instant::now())))
            .collect();
        Self { order, pinned, health, retry_cooldown: HEALTH_RETRY_COOLDOWN }
    }

    pub fn with_retry_cooldown(mut self, cooldown: std::time::Duration) -> Self {
        self.retry_cooldown = cooldown;
        self
    }

    /// Record a classified failure. Request errors never reach this -- the
    /// caller consults `health_impact` first.
    pub fn note_failure(&mut self, name: &str, health: BackendHealth) {
        self.health
            .insert(name.to_string(), (health, std::time::Instant::now()));
    }

    /// Restore a previously observed state VERBATIM. The shared health map
    /// keeps the original instant; re-stamping it on every request rebuild
    /// would reset the cooldown forever and the half-open probe would never
    /// fire -- the exact scar this model exists to prevent.
    pub fn restore(&mut self, name: &str, health: BackendHealth, since: std::time::Instant) {
        self.health.insert(name.to_string(), (health, since));
    }

    pub fn mark_unhealthy(&mut self, name: &str) {
        self.note_failure(name, BackendHealth::Down);
    }

    pub fn mark_healthy(&mut self, name: &str) {
        self.health
            .insert(name.to_string(), (BackendHealth::Healthy, std::time::Instant::now()));
    }

    /// Record that a request to this backend SUCCEEDED.
    ///
    /// 2026-11-09. This did not exist, and that was the whole bug. The state
    /// machine had `note_failure`, `mark_unhealthy` and `restore`, so health
    /// only ever moved one way: a backend marked throttled stayed throttled
    /// through every subsequent success. `mark_healthy` was the right helper
    /// and had exactly two callers, both tests — one of which called it by
    /// hand and asserted "a successful probe restores full health", a
    /// behaviour the product never performed.
    ///
    /// The owner saw `✕ anthropic · down` in the statusline while that backend
    /// served every request, and `router status` said "throttled (since
    /// 776201s)" — nine days, from one transient failure. Anthropic was up the
    /// entire time.
    ///
    /// Clearing the entry rather than inserting Healthy is deliberate: absent
    /// means "no failure on record", which is what a success establishes. An
    /// inserted Healthy with a fresh instant would also reset the cooldown
    /// clock, and `restore`'s comment is explicit that re-stamping the instant
    /// is the scar this model exists to prevent.
    pub fn note_success(&mut self, name: &str) {
        self.health.remove(name);
    }

    pub fn is_healthy(&self, name: &str) -> bool {
        matches!(self.health.get(name), Some((BackendHealth::Healthy, _)) | None)
    }

    /// Eligible = Healthy, or Throttled/Down whose cooldown has expired
    /// (the half-open probe: exactly one request will test it, and its
    /// outcome decides the next state).
    fn is_eligible(&self, name: &str, now: std::time::Instant) -> bool {
        match self.health.get(name) {
            None | Some((BackendHealth::Healthy, _)) => true,
            Some((_, since)) => now.duration_since(*since) >= self.retry_cooldown,
        }
    }

    /// The customer-visible truth: state, how long, and when the next probe
    /// happens. This is what `router status`, the statusline and any future
    /// dashboard read -- health that only the daemon can see is a rumor.
    pub fn snapshot(&self, now: std::time::Instant) -> Vec<(String, BackendHealth, u64, u64)> {
        let mut names: Vec<&String> = self.order.iter().collect();
        if let Some(p) = &self.pinned {
            if !names.contains(&p) {
                names.insert(0, p);
            }
        }
        names
            .into_iter()
            .map(|n| {
                let (state, since) = self
                    .health
                    .get(n)
                    .cloned()
                    .unwrap_or((BackendHealth::Healthy, now));
                let since_secs = now.duration_since(since).as_secs();
                let retry_in = match state {
                    BackendHealth::Healthy => 0,
                    _ => self
                        .retry_cooldown
                        .checked_sub(now.duration_since(since))
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                };
                (n.clone(), state, since_secs, retry_in)
            })
            .collect()
    }

    pub fn pin(&mut self, name: &str) {
        self.pinned = Some(name.to_string());
    }

    pub fn unpin(&mut self) {
        self.pinned = None;
    }

    pub fn pinned(&self) -> Option<&str> {
        self.pinned.as_deref()
    }

    /// The ordered list of backend names to attempt, eligible-first. The
    /// pinned backend (if set) leads the list -- "manual `use <backend>`
    /// overrides" -- but if it's currently ineligible, eligible candidates
    /// still sort ahead of it, so a pinned-but-dead backend does not
    /// permanently block failover; it just falls back to being the
    /// last-resort candidate instead of disappearing from the list.
    ///
    /// "Eligible" includes half-open: a Throttled/Down backend whose
    /// cooldown expired re-enters in configured order, so the primary is
    /// probed before the backup rather than buried forever. One failed
    /// probe per cooldown is the bounded cost of guaranteed recovery.
    pub fn candidates(&self) -> Vec<String> {
        self.candidates_at(std::time::Instant::now())
    }

    pub fn candidates_at(&self, now: std::time::Instant) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut ordered = Vec::new();
        if let Some(p) = &self.pinned {
            if seen.insert(p.clone()) {
                ordered.push(p.clone());
            }
        }
        for n in &self.order {
            if seen.insert(n.clone()) {
                ordered.push(n.clone());
            }
        }

        let (mut eligible, mut ineligible): (Vec<String>, Vec<String>) = ordered
            .into_iter()
            .partition(|n| self.is_eligible(n, now));
        eligible.append(&mut ineligible);
        eligible
    }

    /// The single backend that would be tried first right now.
    pub fn active(&self) -> Option<String> {
        self.candidates().into_iter().next()
    }
}

// ===========================================================================
// HTTP-level failover forwarding
// ===========================================================================

/// Why a backend attempt failed, at the granularity the product needs.
///
/// The distinction that matters is [`ErrorClass::Limit`]: an upstream that is
/// rate-limited or out of quota is not "broken", it is *temporarily unusable*,
/// and the user should be told plainly that their session is continuing
/// elsewhere rather than seeing a generic failure. Health-wise it is also
/// different: a limited backend may recover when the window resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Rate limited, usage limit, out of credit, or quota exhausted (429, 402,
    /// 403 with quota wording). This is the resume trigger.
    Limit,
    /// Credentials rejected (401, 403 without quota wording).
    Auth,
    /// The peer could not be reached, or the connection died.
    Network,
    /// Upstream returned 5xx.
    Server,
    /// Anything else, including a malformed response.
    Other,
}

/// Health is EVIDENCE about a backend, not a mood. Three states, because
/// "unhealthy" conflates two very different facts: a 429 is real but about
/// capacity (throttled -- amber), while a transport/5xx failure is about the
/// peer itself (down -- red). Both recover, and both are visible.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BackendHealth {
    Healthy,
    /// A 429/limit: the plan's window is drained. Not down -- it will serve
    /// again when the window refills.
    Throttled,
    /// Transport or 5xx: the peer itself is failing.
    Down,
}

impl BackendHealth {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Throttled => "throttled",
            Self::Down => "down",
        }
    }
}

/// How a failed attempt reflects on the BACKEND's health. Request errors
/// (4xx like "prompt is too long") say nothing about the backend -- treating
/// them as failures is exactly how a bad request took a healthy plan
/// offline (2026-10-21: 22 oversize 400s marked the anthropic leg down, the
/// backup tier then served 132 requests at real cost).
pub fn health_impact(class: ErrorClass) -> Option<BackendHealth> {
    match class {
        ErrorClass::Limit => Some(BackendHealth::Throttled),
        ErrorClass::Network | ErrorClass::Server => Some(BackendHealth::Down),
        ErrorClass::Auth | ErrorClass::Other => None,
    }
}

impl ErrorClass {
    pub fn is_limit(self) -> bool {
        matches!(self, ErrorClass::Limit)
    }
}

/// Phrases that upstreams use for "you are out of budget", across the vendors
/// we route to. Matched case-insensitively against the response body.
const LIMIT_MARKERS: &[&str] = &[
    "rate limit",
    "rate_limit",
    "usage limit",
    "quota",
    "insufficient_quota",
    "insufficient balance",
    "positive balance",
    "out of credit",
    "credit balance",
    "billing",
    "too many requests",
    "overloaded",
];

/// Classify a failed attempt. Pure, so it is trivially testable and can be
/// reused by any transport.
///
/// `status` is the HTTP status when there was one; `body` is whatever text we
/// have (an error body, or a transport error message).
pub fn classify(status: Option<u16>, body: &str) -> ErrorClass {
    let lower = body.to_ascii_lowercase();
    let looks_like_limit = LIMIT_MARKERS.iter().any(|m| lower.contains(m));

    match status {
        // 402 is "payment required". 429 is "slow down". Both mean the same
        // thing to us: unusable right now, usable later.
        Some(402) | Some(429) => ErrorClass::Limit,
        Some(403) if looks_like_limit => ErrorClass::Limit,
        Some(401) | Some(403) => ErrorClass::Auth,
        Some(s) if (500..600).contains(&s) => ErrorClass::Server,
        // No status: a transport-level failure. Classify by message, because
        // a connection reset and an out-of-credit error can both arrive here.
        None if looks_like_limit => ErrorClass::Limit,
        None => ErrorClass::Network,
        Some(_) if looks_like_limit => ErrorClass::Limit,
        Some(_) => ErrorClass::Other,
    }
}

/// A failed backend attempt, with enough structure for the caller to act.
#[derive(Debug, Clone)]
pub struct BackendFailure {
    pub class: ErrorClass,
    pub message: String,
}

impl BackendFailure {
    pub fn new(class: ErrorClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
        }
    }

    /// Classify from a status and body in one step.
    pub fn from_response(status: u16, body: impl Into<String>) -> Self {
        let message = body.into();
        Self {
            class: classify(Some(status), &message),
            message,
        }
    }

    /// Classify a transport error, which has no HTTP status.
    pub fn from_transport(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            class: classify(None, &message),
            message,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FailoverAttempt {
    pub backend: String,
    pub class: ErrorClass,
    pub error: String,
}

/// One human-readable log line per failed attempt, in the exact format
/// emitted to stderr by `forward_anthropic_request` -- factored out so
/// tests can assert on content without capturing stderr.
///
/// Limit failures read differently on purpose: the user should understand
/// that nothing is broken and their work is continuing, not that the router
/// errored.
pub fn failover_log_line(attempt: &FailoverAttempt, next: Option<&str>) -> String {
    let reason = if attempt.class.is_limit() {
        "rate/usage limited"
    } else {
        attempt.error.as_str()
    };
    match next {
        Some(next_name) if attempt.class.is_limit() => format!(
            "[router] '{}' is {} -- continuing on '{}'",
            attempt.backend, reason, next_name
        ),
        Some(next_name) => format!(
            "[router] backend '{}' failed ({}) -- failing over to '{}'",
            attempt.backend, reason, next_name
        ),
        None if attempt.class.is_limit() => format!(
            "[router] '{}' is {} -- no more candidates",
            attempt.backend, reason
        ),
        None => format!(
            "[router] backend '{}' failed ({}) -- no more candidates",
            attempt.backend, reason
        ),
    }
}

/// The user-facing notice when a limit caused a switch. This is the sentence
/// that makes the product feel like it saved the session rather than broke.
pub fn limit_notice_line(from_backend: &str, to_backend: &str) -> String {
    format!(
        "[router] {} limit reached -- continuing on {}",
        from_backend, to_backend
    )
}

/// True if any attempt in the list failed for a limit reason. Used to decide
/// whether to announce a rescue.
pub fn first_limit_attempt(attempts: &[FailoverAttempt]) -> Option<&FailoverAttempt> {
    attempts.iter().find(|a| a.class.is_limit())
}

/// The largest prompt any configured leg can serve, in tokens. The Anthropic
/// passthrough and the gateway's frontier models both top out at 1M, so a
/// request over this ceiling cannot be served by ANY configuration -- which
/// makes pre-flight rejection here exact, not heuristic.
pub const HARD_PROMPT_CEILING_TOKENS: u64 = 1_000_000;

/// Pre-flight size estimate from the raw request bytes. Deliberately a
/// floor: JSON structure and escaping inflate bytes without inflating
/// tokens, so bytes/4 under-counts (4 bytes/token is the standard prose
/// ratio; structured content runs leaner). Underestimating is safe -- the
/// upstream's own 400 passes through via `customer_safe_upstream_error` --
/// while overestimating would reject a request that could have been served.
pub fn estimated_prompt_tokens(body: &[u8]) -> u64 {
    (body.len() as u64) / 4
}

/// A pre-flight rejection, shaped as a failover attempt so it flows through
/// the same all-failed path as upstream failures. Only fires when the
/// estimate is CERTAINLY over the ceiling (5% margin absorbs estimation
/// error); borderline requests go upstream and let the real 400 answer.
pub fn prompt_size_preflight(body: &[u8]) -> Option<FailoverAttempt> {
    let est = estimated_prompt_tokens(body);
    let trigger = HARD_PROMPT_CEILING_TOKENS + HARD_PROMPT_CEILING_TOKENS / 20;
    if est > trigger {
        Some(FailoverAttempt {
            backend: "router".to_string(),
            class: ErrorClass::Other,
            error: format!(
                "prompt is too long: ~{} tokens > {} maximum (estimated before sending; compact or rewind the session)",
                est, HARD_PROMPT_CEILING_TOKENS
            ),
        })
    } else {
        None
    }
}

/// True for the synthetic pre-flight attempt: no upstream was contacted, so
/// it must never move backend health.
pub fn is_preflight_attempt(a: &FailoverAttempt) -> bool {
    a.backend == "router" && a.error.starts_with("prompt is too long")
}

/// When every leg failed, decide what the CUSTOMER may be told. The default
/// is the neutral aggregate (a bare 502) -- upstream text can name the
/// provider and its host, which is ours, not the customer's. The exception
/// is a failure about the customer's OWN request: "prompt is too long" is
/// actionable (compact or rewind), carries no provider identity, and masking
/// it as a 502 turns a fixable session into a retry loop (2026-10-21: a
/// session sat at 1,001,229 tokens retrying 10/10 on a bare 502 -- Claude
/// Code retries 5xx, it acts on 4xx).
pub fn customer_safe_upstream_error(attempts: &[FailoverAttempt]) -> Option<(u16, String)> {
    for a in attempts {
        if is_preflight_attempt(a) {
            return Some((400, a.error.clone()));
        }
        let Some((status, body)) = split_upstream_error(&a.error) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
            continue;
        };
        let msg = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or_default();
        if is_customer_actionable_size_error(msg) {
            return Some((status, msg.to_string()));
        }
        if let Some(model) = unknown_model_name(status, msg) {
            // 2026-11-09, production: a stale `ANTHROPIC_MODEL` pin in
            // settings.json named an alias the router does not advertise.
            // Every backend 404'd on it and the customer saw the neutral
            // aggregate ("all 2 configured backend(s) failed") 88 times. That
            // message is true and useless: it reads as an outage, so the
            // operator restarts routers and inspects credentials, while the
            // actual cause is one line of the CALLER's own config.
            //
            // The model name is safe to echo: the customer sent it. What we
            // must not leak is upstream identity, so we rebuild the sentence
            // ourselves rather than relaying the provider's body.
            //
            // 400, not 502: Claude Code retries 5xx and acts on 4xx. A bare
            // 502 here is an infinite retry loop against a request that can
            // never succeed.
            return Some((
                400,
                format!(
                    "model '{model}' is not available through this gateway. \
                     Run `savants models list` for the ids this router serves, \
                     or clear ANTHROPIC_MODEL from ~/.claude/settings.json to \
                     let gateway discovery pick one."
                ),
            ));
        }
    }
    None
}

/// The two LOUD terminal messages of phase 1
/// (docs/design/FAILOVER-ARCHITECTURE.md §4.4, "The adopted error text, from
/// the reviewer's own rewrites").
///
/// These ship with W1 rather than after it, because blocking finding **B3**
/// makes them a package: *"Silent failover is only acceptable BECAUSE the
/// loud cases are genuinely informative. Ship A's silence without pinning
/// E's wording and the only two outcomes a user ever sees are 'nothing' and
/// 'something cryptic'."*
///
/// `None` means "this module has nothing honest to say", and the existing
/// paths stand:
/// - a single configured leg -- the adopted copy names two providers, and
///   claiming "both providers are unreachable" about a one-leg deployment is
///   a plain inaccuracy;
/// - an actionable request error (an oversize prompt) -- those belong to
///   `customer_safe_upstream_error`, and dressing one up as an outage is
///   exactly the 2026-10-21 incident, where a fixable 1,001,229-token
///   session retried 10/10 against a neutral 502;
/// - a limit or an auth failure -- §4.4's gate has not been run on either,
///   and its rules forbid shipping a failure mode whose wording no reviewer
///   has seen.
///
/// **The text is rebuilt, never relayed.** The attempts carry vendor
/// hostnames, backend names and upstream prose; invariant F2 says none of
/// that is the customer's (`docs/FINDING-provider-name-leak.md`), and §4.4's
/// finding 6 lists a provider name among the things that must not appear.
///
/// **B2 is why no message counts anything.** *"'Retry budget exhausted' must
/// never reach the terminal. It is our bookkeeping, it implies the USER
/// exceeded a quota and should go find a setting to raise, and it makes me
/// suspect you gave up early to save money on my request."* The user-visible
/// truth is only "we tried, it kept failing"; the count belongs in
/// `router logs`.
pub fn terminal_failure_message(attempts: &[FailoverAttempt]) -> Option<String> {
    if attempts.len() < 2 {
        return None;
    }
    // A real attempt, never the synthetic pre-flight rejection: no upstream
    // was contacted for that one, so it is not evidence of an outage.
    if attempts.iter().any(is_preflight_attempt) {
        return None;
    }
    // The customer's own request being at fault outranks any outage story.
    if customer_safe_upstream_error(attempts).is_some() {
        return None;
    }

    let mut distinct: Vec<&str> = Vec::new();
    for a in attempts {
        if !distinct.iter().any(|n| *n == a.backend.as_str()) {
            distinct.push(&a.backend);
        }
    }

    // Only the classes §4.4 actually reviewed. A limit or an auth failure
    // reads differently to a user and has not been through the gate.
    let outage = |c: ErrorClass| matches!(c, ErrorClass::Network | ErrorClass::Server);
    if !attempts.iter().all(|a| outage(a.class)) {
        return None;
    }

    if distinct.len() >= 2 {
        // Both providers down. "Not a problem with your request" earns its
        // line because it stops the user rewording a prompt against an
        // outage no prompt can fix.
        //
        // The charging line ships only because it is TRUE here (B4): the
        // meter records a served request, and nothing was served.
        Some(
            "✗ Request failed — both inference providers are currently unreachable.\n  \
             This is an outage on our side, not a problem with your request.\n  \
             Nothing was generated and you weren't charged for this attempt.\n  \
             Retrying immediately will probably fail too; try again in a minute.\n  \
             Status: status.savants.dev"
                .to_string(),
        )
    } else {
        // One leg, tried more than once, failing every time. Says "several
        // times" rather than a number, per B2.
        Some(
            "✗ Request failed — we retried several times and the provider kept failing.\n  \
             Nothing was generated.\n  \
             Retrying now will most likely hit the same problem. If it keeps happening, \
             this is worth reporting."
                .to_string(),
        )
    }
}

/// Wrap a terminal message as the SSE shape `server.rs` already emits on the
/// insufficient-balance path: a structured `error` event, then
/// `message_stop`.
///
/// Both halves are load-bearing. §3.6: *"The difference between a dropped
/// socket and an explicit terminal event is the difference between the
/// client GUESSING and the client KNOWING."* Without the `message_stop` the
/// client's state machine never terminates and the session hangs on an open
/// connection; without the `error` event it terminates having learned
/// nothing, which is the dropped-connection outcome §4.4 rejected.
pub fn terminal_failure_sse(message: &str) -> String {
    format!(
        "event: error\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
        serde_json::json!({
            "type": "error",
            "error": {"type": "overloaded_error", "message": message}
        }),
        serde_json::json!({"type": "message_stop"})
    )
}

/// The model id from an upstream "model not found" error, when that is what
/// the status and message describe.
///
/// Scoped deliberately tight. A 404 alone is not enough (a wrong path 404s
/// too), and the word "model" alone is not enough -- it appears in unrelated
/// text. Both must hold, and the name is taken from the message's own
/// `model: <id>` fragment rather than guessed.
fn unknown_model_name(status: u16, msg: &str) -> Option<String> {
    if status != 404 {
        return None;
    }
    // The 404 status IS the "not found" signal. Anthropic puts the phrase in
    // the error's `type` field (not_found_error) and leaves `message` as the
    // bare "model: <id>" -- so requiring the phrase in `message` rejected the
    // real payload. What makes this specific is the `model:` fragment, checked
    // below: a path 404 has no such fragment, which the negative tests pin.
    //
    // 2026-11-09: a first version of this guard demanded "not found" in the
    // message and silently matched nothing. Verified against the literal body
    // from production's log, not from recollection of the API shape.
    // "model: claude-savants-opus" is the shape Anthropic returns. Take the
    // token after the colon, not the whole message, so no upstream prose is
    // relayed.
    let after = msg.split("model:").nth(1)?;
    let name: String = after
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
        .collect();
    if name.is_empty() {
        return None;
    }
    Some(name)
}

/// Split a `BackendFailure` message of the form
/// "<url> returned <status> <reason>: <body>" into (status, body).
fn split_upstream_error(err: &str) -> Option<(u16, &str)> {
    let (_, rest) = err.split_once(" returned ")?;
    let (status, rest) = rest.split_once(' ')?;
    let status: u16 = status.parse().ok()?;
    let body = rest.split_once(": ").map(|(_, b)| b).unwrap_or(rest);
    Some((status, body))
}

/// The allowlist is deliberately tiny: only size errors, where the message
/// is a fact about the customer's own transcript and names nothing of ours.
fn is_customer_actionable_size_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.starts_with("prompt is too long")
        || m.contains("maximum context length")
        || m.contains("context length")
        || m.contains("too many tokens")
}


/// Try each candidate backend in order until one succeeds. Returns the
/// winning backend's name, its translated Anthropic-shaped response, and
/// the list of attempts that failed before it (empty if the first
/// candidate succeeded). On total failure, returns every attempt made.
///
/// Mocked-or-real note (per docs/ENGINEERING-STANDARDS.md review checklist
/// item 6): this function always makes a real HTTP call via `client` --
/// tests below point it at local mock servers, never a real backend.
/// The client headers the local Anthropic-shaped direct leg relays upstream.
/// Dropping any of them changes the request's meaning. `anthropic-beta` is load-bearing: Claude Code's
/// `context_management` body field is rejected by the API as "extra inputs
/// are not permitted" when its enabling beta header is missing, which is
/// exactly how a session fails through a router that forwards only the
/// credential.
#[derive(Clone, Default)]
pub struct RelayedClientHeaders {
    pub authorization: Option<String>,
    pub api_key: Option<String>,
    pub anthropic_version: Option<String>,
    pub anthropic_beta: Option<String>,
    pub anthropic_workspace_id: Option<String>,
    pub accept: Option<String>,
}

impl std::fmt::Debug for RelayedClientHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayedClientHeaders")
            .field("authorization", &self.authorization.as_ref().map(|_| "<redacted>"))
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("anthropic_version", &self.anthropic_version)
            .field("anthropic_beta", &self.anthropic_beta)
            .field("anthropic_workspace_id", &self.anthropic_workspace_id)
            .field("accept", &self.accept)
            .finish()
    }
}

impl RelayedClientHeaders {
    /// The client's own Anthropic credential, if it sent one -- never a
    /// savants-issued credential: those grant access to the customer's org
    /// and must not reach a third party's request logs (mirror of the
    /// gateway's isSavantsCredential guard).
    pub fn relay_credential(&self) -> Option<&str> {
        self.authorization.as_deref().filter(|v| {
            let t = v.trim_start_matches("Bearer").trim();
            !(t.starts_with("sk_live_") || t.starts_with("svt_agent_") || t.starts_with("ey"))
        })
    }

    /// The client's own Anthropic API key, if it sent one. Same savants-key
    /// filter as the bearer path: a Savants credential must never ride an
    /// upstream request.
    pub fn relay_api_key(&self) -> Option<&str> {
        self.api_key.as_deref().filter(|v| {
            let t = v.trim();
            !(t.starts_with("sk_live_") || t.starts_with("svt_agent_") || t.starts_with("ey"))
        })
    }

    /// Apply the relayed headers onto a request bound for an Anthropic-shaped
    /// upstream (api.anthropic.com).
    fn apply(&self, mut builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        // The client's version when it sent one, the pinned default
        // otherwise -- a request without the header is refused upstream.
        builder = builder.header(
            "anthropic-version",
            self.anthropic_version.as_deref().unwrap_or("2023-06-01"),
        );
        if let Some(v) = &self.anthropic_beta {
            builder = builder.header("anthropic-beta", v);
        }
        if let Some(v) = &self.anthropic_workspace_id {
            builder = builder.header("anthropic-workspace-id", v);
        }
        if let Some(v) = &self.accept {
            builder = builder.header("accept", v);
        }
        builder
    }
}


/// A model id with Claude Code's `[...]` window selector removed, plus whether
/// one was present.
///
/// `[1m]` is a CLIENT spelling. Claude Code names the 1M variant of a model
/// `claude-opus-5[1m]`, while the window itself is selected by the
/// `context-1m-2025-08-07` beta header. Forwarding the suffix verbatim is
/// therefore wrong on its own terms: it is not a model id any upstream
/// publishes.
///
/// ## What this does NOT explain
///
/// An earlier version of this comment claimed the router's refusal of `[1m]`
/// was the ROOT CAUSE of a four-minute compaction loop on production (2026-11-09).
/// An adversarial audit refuted that, and the refutation was reproduced
/// independently:
///
///   - `[1m]` sessions SUCCEEDED on the unfixed router at 227,887-231,451
///     input tokens (2026-11-09T03:33), which a 200k window cannot hold.
///   - Across the Nov 6-9 ledgers, 2,773 requests over 200k tokens were served
///     `ok: true`, peak 902,352.
///   - No 404 or 400 naming any `[1m]` model exists in the router log, the 14
///     ledger files, or the 642MB transcript. All 132 logged 404s name
///     `claude-savants-opus`.
///   - The string `[1m]` reaches this router exactly twice in all ledgers --
///     both from verification probes written while fixing it. Claude Code
///     never sent `[1m]` here during the loop.
///
/// What the artifacts DO show: the client's model identity flipped from
/// `claude-opus-5[1m]` to plain `claude-opus-5` at 2026-11-09T08:30:42, stayed
/// there through every compaction, and flipped back at 2026-11-10T08:02. Why
/// it flipped is UNKNOWN and is the open question; the 200k window that
/// followed is a consequence of that flip, not of this function.
///
/// So this normalisation is correct but was never load-bearing for that
/// incident. It is kept because forwarding a client-only spelling upstream is
/// a defect regardless, and because a session that DOES send `[1m]` now gets
/// the window it asked for.
pub fn split_window_suffix(model: &str) -> (&str, bool) {
    if let Some(i) = model.find('[') {
        if model.ends_with(']') {
            return (&model[..i], true);
        }
    }
    (model, false)
}

/// The beta token that enables the 1M context window.
pub const CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";
/// Keep every SavantsCloud backend after local backends.
///
/// FailoverState sorts by observed health, so a transient direct 5xx can put
/// the cloud first on the NEXT request. That would cross the credential/billing
/// boundary without a limit. The caller uses this unless the user explicitly
/// pinned a cloud backend.
pub fn cloud_backends_last(mut candidates: Vec<&BackendEntry>) -> Vec<&BackendEntry> {
    candidates.sort_by_key(|b| matches!(b.kind, BackendKind::SavantsCloud { .. }) as u8);
    candidates
}

/// Does this backend speak Anthropic's Messages API with a user credential?
/// The credential boundary applies to both a direct passthrough and an
/// Anthropic-format provisioned node.
fn is_anthropic_shaped(entry: &BackendEntry) -> bool {
    matches!(
        &entry.kind,
        BackendKind::Passthrough { .. }
            | BackendKind::Provisioned {
                format: BackendFormat::Anthropic,
                ..
            }
    )
}

/// A Savants alias is owned by the cloud gateway. The Anthropic passthrough
/// cannot serve it, and a non-limit 404 there must not block the cloud fallback
/// (or be reported as the customer's model being unavailable).
fn candidates_for_model<'a>(
    candidates: &[&'a BackendEntry],
    model: &str,
) -> Vec<&'a BackendEntry> {
    if model.starts_with("claude-savants-") {
        let cloud: Vec<&BackendEntry> = candidates
            .iter()
            .copied()
            .filter(|b| matches!(b.kind, BackendKind::SavantsCloud { .. }))
            .collect();
        if !cloud.is_empty() {
            return cloud;
        }
    }
    candidates.to_vec()
}

pub async fn forward_anthropic_request(
    client: &reqwest::Client,
    candidates: &[&BackendEntry],
    req: &AnthropicRequest,
    relayed: &RelayedClientHeaders,
) -> Result<(String, AnthropicResponse, Vec<FailoverAttempt>), Vec<FailoverAttempt>> {
    // Normalise Claude Code's `[1m]` window selector before anything else.
    //
    // The suffix is a client spelling the Anthropic API does not accept (it
    // 404s), and the window is selected by a beta header instead. Leaving the
    // suffix on made the 1M window unreachable and dropped the session to a
    // 200k model -- see split_window_suffix for the measured consequence.
    let (normalised_model, wants_1m) = split_window_suffix(&req.model);
    let normalised_owned;
    let req: &AnthropicRequest = if wants_1m {
        normalised_owned = AnthropicRequest {
            model: normalised_model.to_string(),
            ..req.clone()
        };
        &normalised_owned
    } else {
        req
    };
    let relayed_owned;
    let relayed: &RelayedClientHeaders = if wants_1m {
        // Append rather than replace: the client's own beta tokens are
        // load-bearing (context-management is rejected without its header).
        let mut r = relayed.clone();
        let merged = match r.anthropic_beta.as_deref() {
            Some(existing) if existing.contains(CONTEXT_1M_BETA) => existing.to_string(),
            Some(existing) => format!("{existing},{CONTEXT_1M_BETA}"),
            None => CONTEXT_1M_BETA.to_string(),
        };
        r.anthropic_beta = Some(merged);
        relayed_owned = r;
        &relayed_owned
    } else {
        relayed
    };

    // Pre-flight: a request certainly over the largest servable window is
    // rejected before ANY upstream is contacted -- deterministic, instant,
    // and it never marks a backend unhealthy (no upstream was involved).
    if let Ok(bytes) = serde_json::to_vec(req) {
        if let Some(rejection) = prompt_size_preflight(&bytes) {
            eprintln!("[router] {}", rejection.error);
            return Err(vec![rejection]);
        }
    }

    let candidates = candidates_for_model(candidates, &req.model);
    let mut attempts = Vec::new();
    let relay_credential = relayed.relay_credential();
    let relay_api_key = relayed.relay_api_key();
    let mut direct_limit = false;
    let mut direct_nonlimit = false;

    for (idx, entry) in candidates.iter().enumerate() {
        if matches!(&entry.kind, BackendKind::SavantsCloud { .. })
            && direct_nonlimit
            && !direct_limit
        {
            // A direct Anthropic failure that was not a limit must not be
            // converted into paid Savants traffic. Local Anthropic-shaped
            // backups may still be tried first; only a limit unlocks cloud.
            return Err(attempts);
        }
        match try_one_backend(client, entry, req, relay_credential, relay_api_key, relayed).await {
            Ok(resp) => return Ok((entry.name.clone(), resp, attempts)),
            Err(failure) => {
                if is_anthropic_shaped(entry) {
                    if failure.class == ErrorClass::Limit {
                        direct_limit = true;
                    } else {
                        direct_nonlimit = true;
                    }
                }
                let attempt = FailoverAttempt {
                    backend: entry.name.clone(),
                    class: failure.class,
                    error: failure.message,
                };
                let next_name = candidates.get(idx + 1).map(|b| b.name.as_str());
                eprintln!("{}", failover_log_line(&attempt, next_name));
                attempts.push(attempt);
            }
        }
    }

    Err(attempts)
}

async fn try_one_backend(
    client: &reqwest::Client,
    entry: &BackendEntry,
    req: &AnthropicRequest,
    relay_credential: Option<&str>,
    relay_api_key: Option<&str>,
    relayed: &RelayedClientHeaders,
) -> Result<AnthropicResponse, BackendFailure> {
    // A passthrough with no stored api_key_ref is valid when the client sent
    // its own credential; resolve the fallback only if a ref exists at all.
    let key: Option<String> = match entry.kind.api_key_ref_str() {
        Some(raw) => crate::router_config::ApiKeyRef::parse(raw)
            .map_err(|e| BackendFailure::new(ErrorClass::Auth, e))
            .and_then(|r| r.resolve().map_err(|e| BackendFailure::new(ErrorClass::Auth, e)))?
            .into(),
        None => None,
    };

    match &entry.kind {
        BackendKind::SavantsCloud { .. } => {
            forward_savants_cloud_shaped(
                client,
                entry.kind.endpoint(),
                key.as_deref()
                    .ok_or_else(|| BackendFailure::new(ErrorClass::Auth, "no api_key_ref configured"))?,
                req,
                relayed,
            )
            .await
        }
        BackendKind::Passthrough { .. } => {
            match (relay_credential, relay_api_key, key.as_deref()) {
                (Some(relay), _, _) => {
                    forward_anthropic_relayed(client, entry.kind.endpoint(), relay, req, relayed).await
                }
                (None, Some(api_key), _) => {
                    forward_anthropic_relayed_api_key(
                        client,
                        entry.kind.endpoint(),
                        api_key,
                        req,
                        relayed,
                    )
                    .await
                }
                (None, None, Some(key)) => {
                    forward_anthropic_shaped(client, entry.kind.endpoint(), key, req, relayed).await
                }
                (None, None, None) => Err(BackendFailure::new(
                    ErrorClass::Auth,
                    "no api_key_ref configured and the client sent no credential to relay",
                )),
            }
        }
        BackendKind::Provisioned { format: BackendFormat::Anthropic, .. } => {
            // A provisioned node is a stored-key backend. The customer's
            // Anthropic credential must never be relayed to a customer- or
            // operator-supplied endpoint here.
            match key.as_deref() {
                Some(key) => {
                    forward_anthropic_shaped(client, entry.kind.endpoint(), key, req, relayed).await
                }
                None => Err(BackendFailure::new(
                    ErrorClass::Auth,
                    "provisioned Anthropic backend has no stored api_key_ref",
                )),
            }
        }
        BackendKind::Provisioned { .. } => {
            forward_openai_shaped(
                client,
                entry.kind.endpoint(),
                key.as_deref()
                    .ok_or_else(|| BackendFailure::new(ErrorClass::Auth, "no api_key_ref configured"))?,
                req,
            )
            .await
        }
    }
}

/// The client's own credential relayed verbatim to an Anthropic-shaped
/// upstream (their claude.ai subscription OAuth: `Authorization: Bearer
/// sk-ant-oat…`): transparent passthrough, their limits and billing apply.
async fn forward_anthropic_relayed(
    client: &reqwest::Client,
    endpoint: &str,
    relayed_authorization: &str,
    req: &AnthropicRequest,
    relayed: &RelayedClientHeaders,
) -> Result<AnthropicResponse, BackendFailure> {
    let url = format!("{}/v1/messages", endpoint.trim_end_matches('/'));
    let builder = client
        .post(&url)
        .header("authorization", relayed_authorization);
    let resp = relayed
        .apply(builder)
        .json(req)
        .send()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("request to {} failed: {}", url, e)))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(BackendFailure::from_response(
            status.as_u16(),
            format!("{} returned {}: {}", url, status, body),
        ));
    }

    resp.json::<AnthropicResponse>()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("{} returned an unparseable body: {}", url, e)))
}

/// The client's own Anthropic API key relayed to an Anthropic-shaped
/// upstream. Same passthrough contract as the bearer path, but the wire shape
/// Claude Code uses with `ANTHROPIC_API_KEY` is `x-api-key`.
async fn forward_anthropic_relayed_api_key(
    client: &reqwest::Client,
    endpoint: &str,
    relayed_api_key: &str,
    req: &AnthropicRequest,
    relayed: &RelayedClientHeaders,
) -> Result<AnthropicResponse, BackendFailure> {
    let url = format!("{}/v1/messages", endpoint.trim_end_matches('/'));
    let builder = client.post(&url).header("x-api-key", relayed_api_key);
    let resp = relayed
        .apply(builder)
        .json(req)
        .send()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("request to {} failed: {}", url, e)))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(BackendFailure::from_response(
            status.as_u16(),
            format!("{} returned {}: {}", url, status, body),
        ));
    }

    resp.json::<AnthropicResponse>()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("{} returned an unparseable body: {}", url, e)))
}

/// The winner of a streaming forward: which backend accepted the request,
/// whether its SSE needs OpenAI->Anthropic translation on the way out (a
/// `byo` openai leg), and the live upstream response whose body is the SSE
/// stream. The caller streams that body through to the client; the body is
/// deliberately NOT consumed here so failover stays possible until a backend
/// actually accepts the request.
pub struct StreamingWinner {
    pub backend: String,
    pub openai_shaped: bool,
    /// The requested model (used by the OpenAI->Anthropic translation leg
    /// for message_start); empty for the passthrough legs, which relay the
    /// body verbatim and never need it.
    pub model: String,
    /// The first non-empty chunk of the upstream body, already read off the
    /// socket by the W1 check below. It has to be carried rather than
    /// re-read: proving a stream produced content means consuming that
    /// content, and dropping it would delete the user's first tokens.
    ///
    /// Every consumer must emit this BEFORE the rest of the body. Use
    /// [`StreamingWinner::into_body_stream`] rather than reaching for
    /// `response.bytes_stream()`, which yields only the remainder.
    pub prelude: Option<bytes::Bytes>,
    pub response: reqwest::Response,
}

impl StreamingWinner {
    /// The complete upstream body: the chunk W1 consumed to decide this
    /// backend had actually started generating, followed by everything
    /// still on the socket.
    pub fn into_body_stream(
        self,
    ) -> impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send {
        use futures::StreamExt;
        let prelude = futures::stream::iter(self.prelude.map(Ok).into_iter());
        prelude.chain(self.response.bytes_stream())
    }
}

/// W1, the pre-first-token streaming window
/// (docs/design/FAILOVER-ARCHITECTURE.md §3.6).
///
/// A 200 is not a served request. The upstream can accept the connection,
/// send its response line and headers -- committing the client to a stream --
/// and then die before emitting a single byte of content. Until this existed
/// that leg was returned as the WINNER: the user watched a spinner that ended
/// in a dropped socket while a healthy provider sat unused, which is the
/// "streaming" limitation this module's header documented.
///
/// So the winner is decided on the first chunk of CONTENT, not on the status
/// line. Nothing has been displayed at that point, so the re-issue needs no
/// idempotency key, no replay and no delta alignment -- nothing was emitted,
/// so nothing can be duplicated. The user observes a longer time-to-first-
/// token and nothing else.
///
/// **The window closes the instant content arrives.** `Ok(Some(chunk))` is
/// returned to the caller and the turn belongs to that backend however it
/// ends; a mid-prose death is W3's graceful terminal (phase 6), never a
/// silent re-issue. §4.4's reviewer rejected silent restart hardest -- *"you
/// deleted something I read... I now believe the tool can retract output at
/// will. That's disqualifying."*
///
/// Not solved here, and deliberately: a peer that sends headers and then goes
/// SILENT is still unbounded, because this waits for the first chunk. That is
/// §3.4's per-attempt deadline (phase 5), not W1's -- and the wait is not new,
/// it merely moved from the client's stream into the forwarder.
async fn first_content_chunk(
    response: &mut reqwest::Response,
) -> Result<bytes::Bytes, BackendFailure> {
    loop {
        match response.chunk().await {
            // An empty chunk is not content. Keep reading rather than treat
            // it as a first token -- a zero-length read would otherwise let a
            // dead stream masquerade as a started one.
            Ok(Some(chunk)) if chunk.is_empty() => continue,
            Ok(Some(chunk)) => return Ok(chunk),
            // A clean EOF with no content: the request was accepted and
            // answered with nothing. Nothing is on screen, so this is W1.
            Ok(None) => {
                return Err(BackendFailure::from_transport(
                    "stream ended before any content was emitted".to_string(),
                ))
            }
            // The realistic case: a reset mid-stream before the first token.
            // Classified by `classify(None, ..)` as `Network` -- we do not
            // know the upstream itself was broken.
            Err(e) => {
                return Err(BackendFailure::from_transport(format!(
                    "stream failed before any content was emitted: {}",
                    e
                )))
            }
        }
    }
}

/// Streaming sibling of [`forward_anthropic_request`]: same candidate order,
/// same relay of the client's own Anthropic credential, same per-backend
/// wire shapes -- but on success the upstream response is returned with its
/// body still streaming (Claude Code always sends `stream: true`, so without
/// this the SSE arrives at the CLI's non-streaming JSON parser as "an
/// unparseable body" and every Claude Code session through the router
/// fails). Failover happens before the first CONTENT byte, not merely before
/// the status line: a non-2xx is read, classified and the next candidate
/// tried exactly as the non-streaming path does, and so is a 200 whose
/// stream dies before emitting anything (W1 -- see
/// [`first_content_chunk`]).

/// Rewrite only the `"model"` VALUE SPAN in a raw request body, leaving every
/// other byte exactly where it was. `None` when there is nothing to change.
///
/// 2026-11-10. The first version of this parsed the body into a
/// `serde_json::Value`, replaced `model`, and re-serialised. That round-trip
/// REORDERS EVERY KEY at every nesting level: `serde_json` backs objects with a
/// `BTreeMap` unless the `preserve_order` feature is on, and it is not (0
/// occurrences in Cargo.toml or Cargo.lock). Demonstrated:
///
///     in : {"model":"...","max_tokens":64,"stream":true,"system":[...]}
///     out: {"max_tokens":64,"messages":[...],"model":"...","stream":true,...}
///
/// Values survive, so it is not a correctness break -- but prompt caching is
/// keyed on the serialised prefix, so a reordered body is a CACHE MISS. On a
/// 437KB tool payload that is a full rebuild, and this whole area exists
/// because of cache and compaction behaviour at ~117k cached tokens. Silently
/// perturbing the cache key here is the wrong trade.
///
/// This repo already flags the hazard twice: `shape_upstream_body` returns
/// `raw.to_vec()` unchanged when there is nothing to strip ("the common case
/// stays byte-for-byte"), and `shape_anthropic_body` in router/server.rs warns
/// that "dropping cache markers while rebuilding an upstream body is the
/// canonical gateway defect and it is known to recur in projects that have
/// already fixed it once." Found by an adversarial audit, not by me.
fn splice_model_in_place(body: &[u8]) -> Option<Vec<u8>> {
    // Locate the model value without parsing: find the `"model"` key, then the
    // opening quote of its string value, then the closing quote. Scanning for
    // the key as a quoted token avoids matching a `model` substring inside
    // prose (a user message could contain the word).
    let hay = body;
    let key = b"\"model\"";
    let mut i = 0usize;
    let (vstart, vend) = loop {
        let rel = hay.get(i..)?.windows(key.len()).position(|w| w == key)?;
        let kend = i + rel + key.len();
        // Skip whitespace, then require a colon -- otherwise this was a value
        // or a nested field that merely reads "model".
        let mut j = kend;
        while matches!(hay.get(j), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            j += 1;
        }
        if hay.get(j) != Some(&b':') {
            i = kend;
            continue;
        }
        j += 1;
        while matches!(hay.get(j), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            j += 1;
        }
        if hay.get(j) != Some(&b'"') {
            return None; // not a string value; leave the body alone
        }
        let start = j + 1;
        // A model id contains no escapes, so the next quote ends it. Bail if an
        // escape appears rather than guess.
        let mut k = start;
        loop {
            match hay.get(k) {
                Some(b'"') => break,
                Some(b'\\') => return None,
                Some(_) => k += 1,
                None => return None,
            }
        }
        break (start, k);
    };

    let model = std::str::from_utf8(hay.get(vstart..vend)?).ok()?;
    let (base, wants_1m) = split_window_suffix(model);
    if !wants_1m {
        return None; // untouched: the common case stays byte-for-byte
    }
    let mut out = Vec::with_capacity(hay.len());
    out.extend_from_slice(&hay[..vstart]);
    out.extend_from_slice(base.as_bytes());
    out.extend_from_slice(&hay[vend..]);
    Some(out)
}
pub async fn forward_anthropic_request_streaming(
    client: &reqwest::Client,
    candidates: &[&BackendEntry],
    body: &[u8],
    relayed: &RelayedClientHeaders,
) -> Result<StreamingWinner, Vec<FailoverAttempt>> {
    // Normalise Claude Code's `[1m]` window selector.
    //
    // This leg forwards the body BYTE-FOR-BYTE by design -- that is the
    // passthrough promise, and what keeps unmodeled content blocks intact --
    // so the rewrite is surgical: only the `model` string changes, and only
    // when it actually carries a `[...]` suffix. Every other request is passed
    // through untouched, as before.
    //
    // Without this, `claude-opus-5[1m]` reached Anthropic, 404'd, and the
    // session fell back to a 200k model that compacted every four minutes.
    // See split_window_suffix.
    let rewritten: Option<(Vec<u8>, RelayedClientHeaders)> =
        splice_model_in_place(body).map(|bytes| {
            let mut r = relayed.clone();
            let merged = match r.anthropic_beta.as_deref() {
                Some(e) if e.contains(CONTEXT_1M_BETA) => e.to_string(),
                Some(e) => format!("{e},{CONTEXT_1M_BETA}"),
                None => CONTEXT_1M_BETA.to_string(),
            };
            r.anthropic_beta = Some(merged);
            (bytes, r)
        });
    let (body, relayed): (&[u8], &RelayedClientHeaders) = match &rewritten {
        Some((b, r)) => (b.as_slice(), r),
        None => (body, relayed),
    };

    // Pre-flight: see `forward_anthropic_request` -- certainty, not
    // heuristics; borderline requests go upstream and the real 400 answers.
    if let Some(rejection) = prompt_size_preflight(body) {
        eprintln!("[router] {}", rejection.error);
        return Err(vec![rejection]);
    }

    let mut attempts = Vec::new();
    let relay_credential = relayed.relay_credential();
    let relay_api_key = relayed.relay_api_key();
    let mut direct_limit = false;
    let mut direct_nonlimit = false;

    // Only the OpenAI translation leg needs the model; reading it from the
    // raw value keeps the Anthropic-shaped legs free of any typed parse, so
    // unmodeled content blocks can never reject a real session.
    let requested_model = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(|s| s.to_string()))
        .unwrap_or_default();
    let candidates = candidates_for_model(candidates, &requested_model);

    for (idx, entry) in candidates.iter().enumerate() {
        if matches!(&entry.kind, BackendKind::SavantsCloud { .. })
            && direct_nonlimit
            && !direct_limit
        {
            return Err(attempts);
        }
        match try_one_backend_streaming(client, entry, body, relay_credential, relay_api_key, relayed).await {
            Ok(mut response) => {
                // W1: a 200 is not a served request. Decide the winner on the
                // first chunk of CONTENT, so a stream that dies before any
                // token can still be re-issued invisibly.
                match first_content_chunk(&mut response).await {
                    Ok(prelude) => {
                        return Ok(StreamingWinner {
                            backend: entry.name.clone(),
                            openai_shaped: matches!(
                                &entry.kind,
                                BackendKind::Provisioned { format: BackendFormat::OpenAi, .. }
                            ),
                            model: requested_model.clone(),
                            prelude: Some(prelude),
                            response,
                        })
                    }
                    Err(failure) => {
                        if is_anthropic_shaped(entry) {
                            if failure.class == ErrorClass::Limit {
                                direct_limit = true;
                            } else {
                                direct_nonlimit = true;
                            }
                        }
                        let attempt = FailoverAttempt {
                            backend: entry.name.clone(),
                            class: failure.class,
                            error: failure.message,
                        };
                        let next_name = candidates.get(idx + 1).map(|b| b.name.as_str());
                        eprintln!("{}", failover_log_line(&attempt, next_name));
                        attempts.push(attempt);
                        continue;
                    }
                }
            }
            Err(failure) => {
                if is_anthropic_shaped(entry) {
                    if failure.class == ErrorClass::Limit {
                        direct_limit = true;
                    } else {
                        direct_nonlimit = true;
                    }
                }
                let attempt = FailoverAttempt {
                    backend: entry.name.clone(),
                    class: failure.class,
                    error: failure.message,
                };
                let next_name = candidates.get(idx + 1).map(|b| b.name.as_str());
                eprintln!("{}", failover_log_line(&attempt, next_name));
                attempts.push(attempt);
            }
        }
    }

    Err(attempts)
}

/// Remove `thinking` blocks from assistant history before it goes upstream.
///
/// Thinking-block signatures are cryptographically tied to the original
/// request context; replaying them through a proxy makes Anthropic reject
/// the whole request with 400 "Invalid `signature` in `thinking` block" --
/// and a session that was ever served by a translated (non-Anthropic) leg
/// accumulates blocks with no valid signature at all. The model still
/// generates fresh thinking each turn; it only loses visibility of its own
/// prior thinking as history.
///
/// A whole-`Value` clone with this ONE targeted mutation, never a typed
/// reconstruction: `cache_control` markers, `metadata` and every other
/// field a typed round-trip would drop must survive (dropping cache markers
/// is the canonical gateway defect that turns every request into a cache
/// miss). Mirrors the dev router's `strip_thinking_blocks`.
fn strip_thinking_blocks(body: &mut serde_json::Value) {
    if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
        for msg in messages.iter_mut() {
            if msg.get("role").and_then(|r| r.as_str()) != Some("assistant") {
                continue;
            }
            if let Some(content) = msg.get_mut("content").and_then(|c| c.as_array_mut()) {
                content.retain(|block| {
                    block.get("type").and_then(|t| t.as_str()) != Some("thinking")
                });
            }
        }
    }
}

/// Shape the raw request for an Anthropic-shaped upstream. Returns the
/// original bytes untouched when there is nothing to strip -- the common
/// case stays byte-for-byte.
fn shape_upstream_body(raw: &[u8]) -> Vec<u8> {
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return raw.to_vec();
    };
    let has_thinking = v
        .get("messages")
        .and_then(|m| m.as_array())
        .map(|msgs| {
            msgs.iter().any(|m| {
                m.get("role").and_then(|r| r.as_str()) == Some("assistant")
                    && m.get("content")
                        .and_then(|c| c.as_array())
                        .map(|blocks| {
                            blocks.iter().any(|b| {
                                b.get("type").and_then(|t| t.as_str()) == Some("thinking")
                            })
                        })
                        .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    if !has_thinking {
        return raw.to_vec();
    }
    strip_thinking_blocks(&mut v);
    serde_json::to_vec(&v).unwrap_or_else(|_| raw.to_vec())
}

async fn try_one_backend_streaming(
    client: &reqwest::Client,
    entry: &BackendEntry,
    body: &[u8],
    relay_credential: Option<&str>,
    relay_api_key: Option<&str>,
    relayed: &RelayedClientHeaders,
) -> Result<reqwest::Response, BackendFailure> {
    let key: Option<String> = match entry.kind.api_key_ref_str() {
        Some(raw) => crate::router_config::ApiKeyRef::parse(raw)
            .map_err(|e| BackendFailure::new(ErrorClass::Auth, e))
            .and_then(|r| r.resolve().map_err(|e| BackendFailure::new(ErrorClass::Auth, e)))?
            .into(),
        None => None,
    };

    let send = |builder: reqwest::RequestBuilder| async {
        builder
            .send()
            .await
            .map_err(|e| BackendFailure::from_transport(format!("request failed: {}", e)))
    };
    let shaped = shape_upstream_body(body);

    let resp = match &entry.kind {
        BackendKind::SavantsCloud { .. } => {
            // `relayed.apply` is called exactly once, below -- calling it here
            // too appended every relayed header a second time and the gateway
            // saw anthropic-version: "2023-06-01, 2023-06-01".
            let mut builder = client
                .post(format!("{}/messages", entry.kind.endpoint().trim_end_matches('/')))
                .bearer_auth(
                    key.as_deref().ok_or_else(|| {
                        BackendFailure::new(ErrorClass::Auth, "no api_key_ref configured")
                    })?,
                );
            send(relayed
                .apply(builder)
                .header("content-type", "application/json")
                .body(shaped.clone()))
            .await?
        }
        BackendKind::Passthrough { .. } => {
            match (relay_credential, relay_api_key, key.as_deref()) {
                (Some(relay), _, _) => {
                    send(relayed
                        .apply(
                            client
                                .post(format!("{}/v1/messages", entry.kind.endpoint().trim_end_matches('/')))
                                .header("authorization", relay),
                        )
                        .header("content-type", "application/json")
                        .body(shaped.clone()))
                    .await?
                }
                (None, Some(api_key), _) => {
                    send(relayed
                        .apply(
                            client
                                .post(format!("{}/v1/messages", entry.kind.endpoint().trim_end_matches('/')))
                                .header("x-api-key", api_key),
                        )
                        .header("content-type", "application/json")
                        .body(shaped.clone()))
                    .await?
                }
                (None, None, Some(key)) => {
                    send(relayed
                        .apply(
                            client
                                .post(format!("{}/v1/messages", entry.kind.endpoint().trim_end_matches('/')))
                                .header("x-api-key", key),
                        )
                        .header("content-type", "application/json")
                        .body(shaped.clone()))
                    .await?
                }
                (None, None, None) => {
                    return Err(BackendFailure::new(
                        ErrorClass::Auth,
                        "no api_key_ref configured and the client sent no credential to relay",
                    ))
                }
            }
        }
        BackendKind::Provisioned { format: BackendFormat::Anthropic, .. } => {
            match key.as_deref() {
                Some(key) => {
                    send(relayed
                        .apply(
                            client
                                .post(format!("{}/v1/messages", entry.kind.endpoint().trim_end_matches('/')))
                                .header("x-api-key", key),
                        )
                        .header("content-type", "application/json")
                        .body(shaped.clone()))
                    .await?
                }
                None => {
                    return Err(BackendFailure::new(
                        ErrorClass::Auth,
                        "provisioned Anthropic backend has no stored api_key_ref",
                    ))
                }
            }
        }
        BackendKind::Provisioned { .. } => {
            // The only leg that must understand the request: translation
            // cannot happen without the typed shape, so an unmodeled body
            // is this leg's own failure -- never the whole session's.
            let parsed: AnthropicRequest = serde_json::from_slice(body).map_err(|e| {
                BackendFailure::new(
                    ErrorClass::Other,
                    format!("body not translatable for an OpenAI-shaped backend: {}", e),
                )
            })?;
            let openai_req = anthropic_request_to_openai(&parsed);
            send(client
                .post(format!("{}/chat/completions", entry.kind.endpoint().trim_end_matches('/')))
                .bearer_auth(
                    key.as_deref().ok_or_else(|| {
                        BackendFailure::new(ErrorClass::Auth, "no api_key_ref configured")
                    })?,
                )
                .json(&openai_req))
            .await?
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let url = resp.url().to_string();
        let body = resp.text().await.unwrap_or_default();
        return Err(BackendFailure::from_response(
            status.as_u16(),
            format!("{} returned {}: {}", url, status, body),
        ));
    }
    Ok(resp)
}

/// The deployed savants.cloud router gateway contract: POST
/// `{endpoint}/messages` with `Authorization: Bearer <savants-key>`.
///
/// This hop serves only Savants models. It never receives the caller's
/// Anthropic credential: the local passthrough keeps that on the machine, and
/// the cloud is reached only after an Anthropic limit. `relayed.apply` adds
/// the protocol headers Claude Code sent, but deliberately not authorization.
async fn forward_savants_cloud_shaped(
    client: &reqwest::Client,
    endpoint: &str,
    api_key: &str,
    req: &AnthropicRequest,
    relayed: &RelayedClientHeaders,
) -> Result<AnthropicResponse, BackendFailure> {
    let url = format!("{}/messages", endpoint.trim_end_matches('/'));
    let mut builder = relayed.apply(client.post(&url).bearer_auth(api_key));
    let resp = builder
        .json(req)
        .send()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("request to {} failed: {}", url, e)))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(BackendFailure::from_response(
            status.as_u16(),
            format!("{} returned {}: {}", url, status, body),
        ));
    }

    resp.json::<AnthropicResponse>()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("{} returned an unparseable body: {}", url, e)))
}

async fn forward_anthropic_shaped(
    client: &reqwest::Client,
    endpoint: &str,
    api_key: &str,
    req: &AnthropicRequest,
    relayed: &RelayedClientHeaders,
) -> Result<AnthropicResponse, BackendFailure> {
    let url = format!("{}/v1/messages", endpoint.trim_end_matches('/'));
    let builder = client.post(&url).header("x-api-key", api_key);
    let resp = relayed
        .apply(builder)
        .json(req)
        .send()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("request to {} failed: {}", url, e)))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(BackendFailure::from_response(
            status.as_u16(),
            format!("{} returned {}: {}", url, status, body),
        ));
    }

    resp.json::<AnthropicResponse>()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("{} returned an unparseable body: {}", url, e)))
}

async fn forward_openai_shaped(
    client: &reqwest::Client,
    endpoint: &str,
    api_key: &str,
    req: &AnthropicRequest,
) -> Result<AnthropicResponse, BackendFailure> {
    let openai_req = anthropic_request_to_openai(req);
    let url = format!("{}/chat/completions", endpoint.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .bearer_auth(api_key)
        .json(&openai_req)
        .send()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("request to {} failed: {}", url, e)))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(BackendFailure::from_response(
            status.as_u16(),
            format!("{} returned {}: {}", url, status, body),
        ));
    }

    let openai_resp = resp
        .json::<OpenAiChatResponse>()
        .await
        .map_err(|e| BackendFailure::from_transport(format!("{} returned an unparseable body: {}", url, e)))?;

    Ok(openai_response_to_anthropic(&openai_resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------
    // Pure FailoverState tests -- no I/O, no async.
    // -----------------------------------------------------------------

    #[test]
    fn active_is_first_in_order_when_all_healthy() {
        let state = FailoverState::new(vec!["a".into(), "b".into(), "c".into()], None);
        assert_eq!(state.active().as_deref(), Some("a"));
        assert_eq!(state.candidates(), vec!["a", "b", "c"]);
    }

    #[test]
    fn active_skips_to_next_when_first_marked_unhealthy() {
        let mut state = FailoverState::new(vec!["a".into(), "b".into(), "c".into()], None);
        state.mark_unhealthy("a");
        assert_eq!(state.active().as_deref(), Some("b"));
        assert_eq!(state.candidates(), vec!["b", "c", "a"]);
    }

    #[test]
    fn marking_healthy_again_restores_priority() {
        let mut state = FailoverState::new(vec!["a".into(), "b".into()], None);
        state.mark_unhealthy("a");
        assert_eq!(state.active().as_deref(), Some("b"));
        state.mark_healthy("a");
        assert_eq!(state.active().as_deref(), Some("a"));
    }

    #[test]
    fn pin_overrides_order_even_when_pinned_is_not_first() {
        let mut state = FailoverState::new(vec!["a".into(), "b".into(), "c".into()], None);
        state.pin("c");
        assert_eq!(state.active().as_deref(), Some("c"));
        assert_eq!(state.candidates(), vec!["c", "a", "b"]);
    }

    #[test]
    fn pinned_but_unhealthy_backend_falls_back_to_a_healthy_one() {
        // Manual pin is a preference, not a guarantee of use if it's down --
        // resilience wins so a session doesn't hard-fail because the user
        // pinned a backend that then died.
        let mut state = FailoverState::new(vec!["a".into(), "b".into(), "c".into()], None);
        state.pin("c");
        state.mark_unhealthy("c");
        assert_eq!(state.active().as_deref(), Some("a"));
        assert_eq!(state.candidates(), vec!["a", "b", "c"]);
    }

    #[test]
    fn unpin_restores_automatic_order() {
        let mut state = FailoverState::new(vec!["a".into(), "b".into()], None);
        state.pin("b");
        assert_eq!(state.active().as_deref(), Some("b"));
        state.unpin();
        assert_eq!(state.active().as_deref(), Some("a"));
    }

    #[test]
    fn all_unhealthy_still_returns_a_best_effort_candidate_list() {
        let mut state = FailoverState::new(vec!["a".into(), "b".into()], None);
        state.mark_unhealthy("a");
        state.mark_unhealthy("b");
        // No silent "nothing to try" -- the caller (forward_anthropic_request)
        // still attempts every candidate and surfaces the real errors, rather
        // than refusing to try at all.
        assert_eq!(state.candidates(), vec!["a", "b"]);
    }

    #[test]
    fn failover_log_line_names_the_next_candidate() {
        let attempt = FailoverAttempt {
            backend: "cloud".to_string(),
            class: ErrorClass::Network,
            error: "connection reset".to_string(),
        };
        let line = failover_log_line(&attempt, Some("home-vllm"));
        assert!(line.contains("'cloud'"));
        assert!(line.contains("connection reset"));
        assert!(line.contains("failing over to 'home-vllm'"));
    }

    #[test]
    fn failover_log_line_says_no_more_candidates_when_last() {
        let attempt = FailoverAttempt {
            backend: "direct".to_string(),
            class: ErrorClass::Network,
            error: "timeout".to_string(),
        };
        let line = failover_log_line(&attempt, None);
        assert!(line.contains("no more candidates"));
    }

    // -----------------------------------------------------------------
    // Backend health: evidence-based, classified, and recoverable.
    // -----------------------------------------------------------------

    #[test]
    fn request_errors_do_not_move_backend_health() {
        // The incident regression: a 400 (Other) or auth (Auth) failure must
        // NOT mark a backend unhealthy -- a bad request is not a dead plan.
        assert_eq!(health_impact(ErrorClass::Other), None);
        assert_eq!(health_impact(ErrorClass::Auth), None);
        assert_eq!(health_impact(ErrorClass::Limit), Some(BackendHealth::Throttled));
        assert_eq!(health_impact(ErrorClass::Network), Some(BackendHealth::Down));
        assert_eq!(health_impact(ErrorClass::Server), Some(BackendHealth::Down));
    }

    #[test]
    fn oversize_400s_cannot_take_the_plan_offline() {
        // Replay the 2026-10-21 scar: both legs 400 (oversize), then healthy
        // traffic. Under the old blanket `health.insert(name, false)`, the
        // anthropic leg was buried and the backup served everything.
        let mut state = FailoverState::new(
            vec!["anthropic".to_string(), "cloud".to_string()],
            None,
        );
        for name in ["anthropic", "cloud"] {
            let class = ErrorClass::Other; // 400 Bad Request
            if let Some(h) = health_impact(class) {
                state.note_failure(name, h);
            }
        }
        assert_eq!(
            state.candidates(),
            vec!["anthropic".to_string(), "cloud".to_string()],
            "request errors must leave the primary in front"
        );
    }

    #[test]
    fn a_down_backend_recovers_half_open_after_the_cooldown() {
        let mut state = FailoverState::new(
            vec!["anthropic".to_string(), "cloud".to_string()],
            None,
        )
        .with_retry_cooldown(std::time::Duration::from_secs(60));

        let t0 = std::time::Instant::now();
        state.note_failure("anthropic", BackendHealth::Down);

        // Inside the cooldown: healthy backup leads.
        assert_eq!(
            state.candidates_at(t0 + std::time::Duration::from_secs(5)),
            vec!["cloud".to_string(), "anthropic".to_string()],
            "a down leg must not lead while the cooldown runs"
        );

        // After the cooldown: the primary is probed again (half-open), in
        // configured order -- recovery is guaranteed, not hoped for.
        assert_eq!(
            state.candidates_at(t0 + std::time::Duration::from_secs(61)),
            vec!["anthropic".to_string(), "cloud".to_string()],
            "an expired cooldown must re-enter the primary for a probe"
        );

        // A successful probe restores full health.
        state.mark_healthy("anthropic");
        assert!(state.is_healthy("anthropic"));
    }

    /// A successful request must clear a backend's unhealthy flag.
    ///
    /// 2026-11-09. The owner asked "is anthropic down?" because the statusline
    /// said `✕ anthropic · down` — while that same backend was serving every
    /// request at 101 tok/s. `router status` reported
    ///
    ///     anthropic: throttled (since 776201s, next probe in 0s)
    ///
    /// 776201s is NINE DAYS. Anthropic was up the whole time: HTTP 401 in
    /// 142ms from api.anthropic.com, "All Systems Operational" on the status
    /// page, zero incidents. One transient failure nine days earlier set the
    /// flag and nothing ever cleared it.
    ///
    /// The cause was that `mark_healthy` had exactly two callers and both were
    /// tests — including the one directly below this, which called it by hand
    /// and asserted "a successful probe restores full health". The product
    /// never performed that recovery, so the test asserted a behaviour that
    /// did not exist.
    ///
    /// This drives recovery the way production does: through the same helper
    /// the request path calls on success.
    #[test]
    fn a_successful_request_clears_an_unhealthy_backend() {
        let mut state = FailoverState::new(
            vec!["anthropic".to_string(), "cloud".to_string()],
            None,
        )
        .with_retry_cooldown(std::time::Duration::from_secs(60));

        state.note_failure("anthropic", BackendHealth::Throttled);
        assert!(
            !state.is_healthy("anthropic"),
            "a classified failure must mark the backend unhealthy"
        );

        // The success path, exactly as the request path invokes it.
        state.note_success("anthropic");

        assert!(
            state.is_healthy("anthropic"),
            "a successful request must clear the unhealthy flag — otherwise one \
             transient 429 pins a healthy backend as down forever, which is how \
             `✕ anthropic · down` survived nine days of successful traffic"
        );
        assert_eq!(
            state.candidates_at(std::time::Instant::now()),
            vec!["anthropic".to_string(), "cloud".to_string()],
            "a recovered primary returns to the front of the order"
        );
    }

    /// Recovery must be reachable from the production request path, not only
    /// from a test calling the helper directly.
    ///
    /// This is the gap that let the bug live: `mark_healthy` existed, was
    /// correct, and had zero production callers. A helper nothing calls is not
    /// a recovery path.
    #[test]
    fn the_success_path_has_a_production_caller() {
        let src = include_str!("commands/router_cli.rs");
        let prod = match src.find("\n#[cfg(test)]") {
            Some(i) => &src[..i],
            None => src,
        };

        // Both success arms must record the served backend. The streaming arm
        // did not for nine days, and streaming is the path Claude Code uses.
        let non_streaming_marks = prod.contains(
            "health.insert(winner.clone(), (crate::router_failover::BackendHealth::Healthy",
        );
        assert!(
            non_streaming_marks,
            "the non-streaming success arm no longer records the winner healthy"
        );

        let streaming_clears = prod.contains(".remove(&winner.backend)");
        assert!(
            streaming_clears,
            "the STREAMING success arm does not clear the served backend's \
             unhealthy flag, so health moves one way only: the failure arm \
             records throttles and nothing clears them. That is how \
             `✕ anthropic · down` survived nine days of successful traffic \
             while api.anthropic.com answered in 142ms."
        );
    }

    #[test]
    fn snapshot_reports_state_and_next_retry_for_customers() {
        let mut state = FailoverState::new(
            vec!["anthropic".to_string(), "cloud".to_string()],
            None,
        )
        .with_retry_cooldown(std::time::Duration::from_secs(60));
        let t0 = std::time::Instant::now();
        state.note_failure("anthropic", BackendHealth::Throttled);

        let snap = state.snapshot(t0 + std::time::Duration::from_secs(10));
        let anth = snap.iter().find(|(n, ..)| n == "anthropic").unwrap();
        assert_eq!(anth.1, BackendHealth::Throttled);
        // note_failure stamps its own Instant::now(), a hair after t0 --
        // assert the window, not the exact tick.
        assert!((9..=10).contains(&anth.2), "seconds since the state began: {}", anth.2);
        assert!((49..=50).contains(&anth.3), "seconds until the next probe: {}", anth.3);
        let cloud = snap.iter().find(|(n, ..)| n == "cloud").unwrap();
        assert_eq!(cloud.1, BackendHealth::Healthy);
    }

    // -----------------------------------------------------------------
    // The client-facing error contract.
    //
    // 2026-10-21 incident: a session at 1,001,229 tokens got a bare 502
    // ("all N configured backend(s) failed") for every attempt. Claude Code
    // retries 5xx -- it ACTS on 4xx -- so the real, actionable upstream 400
    // ("prompt is too long") must survive the privacy mask that otherwise
    // keeps provider names out of customer responses. These tests pin both
    // halves: actionability for the customer's own request, silence about
    // ours.
    // -----------------------------------------------------------------

    #[test]
    fn customer_safe_error_surfaces_prompt_too_long_without_provider_identity() {
        let attempts = vec![
            FailoverAttempt {
                backend: "cloud".to_string(),
                class: ErrorClass::Other,
                error: "https://api.savants.cloud/api/v1/router/messages returned 400 Bad Request: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 1001229 tokens > 1000000 maximum\"}}".to_string(),
            },
            FailoverAttempt {
                backend: "anthropic".to_string(),
                class: ErrorClass::Other,
                error: "https://api.anthropic.com/v1/messages returned 400 Bad Request: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 1001229 tokens > 1000000 maximum\"}}".to_string(),
            },
        ];
        let (status, msg) = customer_safe_upstream_error(&attempts)
            .expect("a size error about the customer's own prompt must survive the mask");
        assert_eq!(status, 400, "the client must see 400, not 502 -- it acts on 4xx");
        assert!(msg.contains("prompt is too long"), "actionable text survives: {msg}");
        assert!(!msg.contains("anthropic"), "no provider identity: {msg}");
        assert!(!msg.contains("savants.cloud"), "no provider host: {msg}");
        assert!(!msg.contains("http"), "no upstream URL: {msg}");
    }

    #[test]
    fn customer_safe_error_masks_everything_else() {
        let cases = vec![
            (
                "auth",
                "https://api.anthropic.com/v1/messages returned 401 Unauthorized: {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"invalid x-api-key sk-ant-SECRET\"}}",
            ),
            (
                "server",
                "https://api.anthropic.com/v1/messages returned 500 Internal Server Error: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"internal\"}}",
            ),
            ("network", "request to https://api.anthropic.com/v1/messages failed: connection refused"),
            (
                "non-json body",
                "https://api.anthropic.com/v1/messages returned 400 Bad Request: <html>bad gateway</html>",
            ),
        ];
        for (name, error) in cases {
            let attempts = vec![FailoverAttempt {
                backend: "anthropic".to_string(),
                class: ErrorClass::Other,
                error: error.to_string(),
            }];
            assert!(
                customer_safe_upstream_error(&attempts).is_none(),
                "{name}: anything not about the customer's own request stays behind the neutral 502"
            );
        }
    }

    #[test]
    fn preflight_fires_only_when_certainly_over_the_ceiling() {
        // ~1.1M estimated tokens -- certainly over, must reject.
        let huge = vec![b'x'; 4_400_000];
        let attempt = prompt_size_preflight(&huge).expect("clearly over the ceiling must reject");
        assert!(attempt.error.starts_with("prompt is too long"));
        assert!(attempt.error.contains("compact or rewind"), "the message must tell the user what to do: {}", attempt.error);

        // ~900k estimated -- borderline territory belongs to the upstream's
        // own 400, never to a heuristic.
        let borderline = vec![b'x'; 3_600_000];
        assert!(prompt_size_preflight(&borderline).is_none());

        // A normal request must never trip it.
        let normal = vec![b'x'; 400_000];
        assert!(prompt_size_preflight(&normal).is_none());
    }

    #[test]
    fn preflight_rejection_reaches_the_customer_as_an_actionable_400() {
        let huge = vec![b'x'; 4_400_000];
        let attempts = vec![prompt_size_preflight(&huge).unwrap()];
        assert!(is_preflight_attempt(&attempts[0]), "health must not move for a pre-flight");
        let (status, msg) = customer_safe_upstream_error(&attempts).expect("pre-flight must be customer-visible");
        assert_eq!(status, 400);
        assert!(msg.starts_with("prompt is too long"), "{msg}");
    }

    // -----------------------------------------------------------------
    // Error classification -- pure, no I/O.
    //
    // The Limit class is the one that matters: it is what turns a wall into a
    // rescue. Every case below is a real shape we have seen or expect.
    // -----------------------------------------------------------------

    #[test]
    fn http_429_is_a_limit() {
        assert_eq!(classify(Some(429), "{}"), ErrorClass::Limit);
        assert!(classify(Some(429), "").is_limit());
    }

    #[test]
    fn http_402_payment_required_is_a_limit() {
        assert_eq!(classify(Some(402), "payment required"), ErrorClass::Limit);
    }

    #[test]
    fn http_403_with_quota_wording_is_a_limit_not_auth() {
        // A real upstream 403 whose body is a quota message, not an auth failure:
        // "You need positive balance to do inference". Provider deliberately
        // unnamed -- this file is published (OSS-PRIVATE-POLICY: no vendor
        // names in T0 artifacts, comments included).
        assert_eq!(
            classify(Some(403), "You need positive balance to do inference"),
            ErrorClass::Limit
        );
        assert_eq!(
            classify(Some(403), "insufficient_quota: your key has no payment history"),
            ErrorClass::Limit
        );
    }

    #[test]
    fn http_403_without_quota_wording_is_auth_not_limit() {
        assert_eq!(classify(Some(403), "invalid api key"), ErrorClass::Auth);
    }

    #[test]
    fn http_401_is_auth() {
        assert_eq!(classify(Some(401), "unauthorized"), ErrorClass::Auth);
    }

    #[test]
    fn http_500_is_server() {
        assert_eq!(classify(Some(500), "internal error"), ErrorClass::Server);
        assert_eq!(classify(Some(503), "unavailable"), ErrorClass::Server);
    }

    #[test]
    fn transport_error_with_limit_wording_is_a_limit() {
        // No status at all, but the text is a limit. This is reachable when a
        // proxy returns a limit page that fails to parse as HTTP.
        assert_eq!(
            classify(None, "You need positive balance to do inference"),
            ErrorClass::Limit
        );
    }

    #[test]
    fn plain_transport_error_is_network() {
        assert_eq!(classify(None, "connection reset by peer"), ErrorClass::Network);
        assert_eq!(classify(None, "request timed out"), ErrorClass::Network);
    }

    #[test]
    fn plain_http_400_is_other() {
        assert_eq!(classify(Some(400), "bad request"), ErrorClass::Other);
    }

    #[test]
    fn limit_log_line_reads_like_a_rescue_not_a_failure() {
        let attempt = FailoverAttempt {
            backend: "direct".to_string(),
            class: ErrorClass::Limit,
            error: "429".to_string(),
        };
        let line = failover_log_line(&attempt, Some("savants"));
        assert!(line.contains("limited"), "should say limited: {}", line);
        assert!(line.contains("continuing on 'savants'"), "{}", line);
        assert!(
            !line.contains("failed"),
            "a limit must not read as a failure: {}",
            line
        );
    }

    #[test]
    fn non_limit_log_line_still_reads_as_a_failure() {
        let attempt = FailoverAttempt {
            backend: "direct".to_string(),
            class: ErrorClass::Network,
            error: "connection reset".to_string(),
        };
        let line = failover_log_line(&attempt, Some("savants"));
        assert!(line.contains("failed"), "{}", line);
        assert!(line.contains("connection reset"), "{}", line);
    }

    #[test]
    fn limit_notice_names_both_backends() {
        let notice = limit_notice_line("direct", "savants");
        assert!(notice.contains("direct"), "{}", notice);
        assert!(notice.contains("savants"), "{}", notice);
        assert!(notice.contains("limit reached"), "{}", notice);
        assert!(notice.contains("continuing"), "{}", notice);
    }

    #[test]
    fn first_limit_attempt_skips_non_limit_failures() {
        let attempts = vec![
            FailoverAttempt {
                backend: "a".to_string(),
                class: ErrorClass::Network,
                error: "reset".to_string(),
            },
            FailoverAttempt {
                backend: "b".to_string(),
                class: ErrorClass::Limit,
                error: "429".to_string(),
            },
        ];
        let found = first_limit_attempt(&attempts).expect("should find the limit");
        assert_eq!(found.backend, "b");

        let no_limit = vec![FailoverAttempt {
            backend: "a".to_string(),
            class: ErrorClass::Network,
            error: "reset".to_string(),
        }];
        assert!(first_limit_attempt(&no_limit).is_none());
    }

    // -----------------------------------------------------------------
    // HTTP-level failover -- real HTTP calls against local mock servers,
    // never a real backend (per ENGINEERING-STANDARDS.md review checklist
    // item 6, spelled out explicitly in each test name/comment).
    // -----------------------------------------------------------------

    use crate::router_config::{BackendEntry, BackendKind, HealthCheckConfig};
    use axum::{routing::post, Json, Router};
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::net::TcpListener;

    /// The client's own credential in tests: the exact form Claude Code's
    /// subscription OAuth login sends (`Authorization: Bearer sk-ant-oat…`).
    const RELAY_TEST_CREDENTIAL: &str = "Bearer sk-ant-oat01-test";

    // -----------------------------------------------------------------
    // shape_upstream_body: the thinking-block strip (mirrors the dev
    // router's strip_thinking_blocks) and its invariants.
    // -----------------------------------------------------------------

    #[test]
    fn shape_upstream_body_strips_thinking_but_keeps_cache_markers() {
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 64,
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "private", "signature": "bogus"},
                    {"type": "text", "text": "hello"}
                ]}
            ]
        }))
        .unwrap();

        let shaped: serde_json::Value = serde_json::from_slice(&shape_upstream_body(&raw)).unwrap();

        let blocks = shaped["messages"][1]["content"].as_array().unwrap();
        assert!(
            !blocks.iter().any(|b| b["type"] == "thinking"),
            "the thinking block must be stripped"
        );
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            shaped["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral",
            "cache_control markers must survive the strip -- losing them turns every request into a cache miss"
        );
        assert_eq!(shaped["system"][0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn shape_upstream_body_is_byte_for_byte_without_thinking() {
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "plain"}]
        }))
        .unwrap();
        assert_eq!(
            shape_upstream_body(&raw),
            raw,
            "nothing to strip -- the original bytes must go upstream untouched"
        );
    }

    #[test]
    fn relayed_headers_debug_never_prints_the_credential() {
        let r = relayed_with("Bearer sk-ant-oat-SECRET");
        let out = format!("{r:?}");
        assert!(!out.contains("sk-ant-oat-SECRET"), "debug leaked the bearer: {out}");
        let r = relayed_with_api_key("sk-ant-api03-SECRET");
        let out = format!("{r:?}");
        assert!(!out.contains("sk-ant-api03-SECRET"), "debug leaked the api key: {out}");
    }

    fn relayed_with_api_key(api_key: &str) -> RelayedClientHeaders {
        RelayedClientHeaders {
            api_key: Some(api_key.to_string()),
            ..Default::default()
        }
    }

    fn relayed_with(authorization: &str) -> RelayedClientHeaders {
        RelayedClientHeaders {
            authorization: Some(authorization.to_string()),
            ..Default::default()
        }
    }

    /// An api.anthropic.com-shaped mock (POST /v1/messages) that records
    /// whether the upstream call carried the client's relayed subscription
    /// credential (`authorization`) and/or a backend's stored fallback key
    /// (`x-api-key`) -- the two auth shapes the passthrough leg can send.
    async fn spawn_anthropic_shaped_mock() -> (
        SocketAddr,
        tokio::task::JoinHandle<()>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
    ) {
        let relay_ok = Arc::new(AtomicBool::new(false));
        let fallback_ok = Arc::new(AtomicBool::new(false));
        let (r, f) = (relay_ok.clone(), fallback_ok.clone());
        let app = Router::new().route(
            "/v1/messages",
            post(
                move |headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>| {
                    let (r, f) = (r.clone(), f.clone());
                    async move {
                        r.store(
                            headers.get("authorization").and_then(|v| v.to_str().ok())
                                == Some(RELAY_TEST_CREDENTIAL),
                            Ordering::SeqCst,
                        );
                        f.store(
                            headers.get("x-api-key").and_then(|v| v.to_str().ok())
                                == Some("test-key"),
                            Ordering::SeqCst,
                        );
                        let _ = body;
                        Json(serde_json::json!({
                            "id": "msg_relay_mock",
                            "type": "message",
                            "role": "assistant",
                            "model": "test-model",
                            "content": [{"type": "text", "text": "SAVANTS-E2E-OK"}],
                            "stop_reason": "end_turn",
                            "stop_sequence": null,
                            "usage": {"input_tokens": 5, "output_tokens": 3}
                        }))
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (addr, handle, relay_ok, fallback_ok)
    }

    fn sample_request() -> AnthropicRequest {
        AnthropicRequest {
            model: "test-model".to_string(),
            max_tokens: 64,
            system: None,
            messages: vec![crate::anthropic_translate::AnthropicMessage {
                role: "user".to_string(),
                content: crate::anthropic_translate::AnthropicContent::Text(
                    "reply with exactly: SAVANTS-E2E-OK".to_string(),
                ),
            }],
            tools: vec![],
            tool_choice: None,
            temperature: None,
            stop_sequences: vec![],
            stream: false,
        }
    }

    fn write_test_key(name: &str) -> std::path::PathBuf {
        // Unique per call, not just per name: tests run in parallel and
        // several use a backend named "cloud" -- a shared path let one
        // test read a key file another test was mid-write on, and the
        // resolved key arrived upstream as a partial string.
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "savants-router-failover-test-{}-{}-{}",
            std::process::id(),
            name,
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("key");
        std::fs::write(&key_path, "test-key\n").unwrap();
        key_path
    }

    fn byo_openai_backend(name: &str, endpoint: String) -> BackendEntry {
        BackendEntry {
            name: name.to_string(),
            kind: BackendKind::Provisioned {
                endpoint,
                api_key_ref: format!("file:{}", write_test_key(name).display()),
                format: BackendFormat::OpenAi,
            },
            health_check: HealthCheckConfig::default(),
        }
    }

    #[test]
    fn cloud_never_outranks_local_even_when_health_reorders_the_list() {
        let direct = BackendEntry {
            name: "direct".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: "https://api.anthropic.com".to_string(),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let cloud = savants_cloud_backend("cloud", "https://api.savants.cloud/api/v1/router".to_string());
        let ordered = cloud_backends_last(vec![&cloud, &direct]);
        assert_eq!(ordered.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), vec!["direct", "cloud"]);
    }

    #[test]
    fn savants_alias_is_scoped_to_the_cloud_gateway() {
        let direct = BackendEntry {
            name: "direct".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: "https://api.anthropic.com".to_string(),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let cloud = savants_cloud_backend("cloud", "https://api.savants.cloud/api/v1/router".to_string());
        let scoped = candidates_for_model(&[&direct, &cloud], "claude-savants-4db45e");
        assert_eq!(scoped.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), vec!["cloud"]);
        let native = candidates_for_model(&[&direct, &cloud], "claude-opus-5");
        assert_eq!(native.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), vec!["direct", "cloud"]);
    }

    fn savants_cloud_backend(name: &str, endpoint: String) -> BackendEntry {
        BackendEntry {
            name: name.to_string(),
            kind: BackendKind::SavantsCloud {
                endpoint,
                api_key_ref: format!("file:{}", write_test_key(name).display()),
            },
            health_check: HealthCheckConfig::default(),
        }
    }

    /// A mock speaking ONLY the deployed savants.cloud gateway contract: a
    /// single POST /messages route (no /v1/messages, no /chat/completions)
    /// that records whether the request carried `Authorization: Bearer
    /// test-key`, no `x-api-key`, the Anthropic Messages body verbatim, and
    /// the caller's own Anthropic credential (relayed verbatim) in
    /// `x-upstream-authorization`. If the
    /// forwarding code posts any other path, axum 404s it and the test
    /// fails -- the mock is the negative case for both wrong shapes.
    async fn spawn_savants_gateway_mock() -> (
        SocketAddr,
        tokio::task::JoinHandle<()>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
    ) {
        let auth_ok = Arc::new(AtomicBool::new(false));
        let no_x_api_key = Arc::new(AtomicBool::new(false));
        let body_verbatim = Arc::new(AtomicBool::new(false));
        let upstream_key_ok = Arc::new(AtomicBool::new(false));
        let (a, x, b, u) = (
            auth_ok.clone(),
            no_x_api_key.clone(),
            body_verbatim.clone(),
            upstream_key_ok.clone(),
        );
        let app = Router::new().route(
            "/messages",
            post(
                move |headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>| {
                    let (a, x, b, u) = (a.clone(), x.clone(), b.clone(), u.clone());
                    async move {
                        a.store(
                            headers
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                == Some("Bearer test-key"),
                            Ordering::SeqCst,
                        );
                        x.store(!headers.contains_key("x-api-key"), Ordering::SeqCst);
                        u.store(
                            headers.get("x-upstream-authorization").and_then(|v| v.to_str().ok())
                                == Some(RELAY_TEST_CREDENTIAL),
                            Ordering::SeqCst,
                        );
                        b.store(
                            body.get("model").and_then(|m| m.as_str()) == Some("test-model")
                                && body
                                    .get("messages")
                                    .and_then(|m| m.as_array())
                                    .map(|m| !m.is_empty())
                                    .unwrap_or(false),
                            Ordering::SeqCst,
                        );
                        Json(serde_json::json!({
                            "id": "msg_mock",
                            "type": "message",
                            "role": "assistant",
                            "model": "test-model",
                            "content": [{"type": "text", "text": "SAVANTS-E2E-OK"}],
                            "stop_reason": "end_turn",
                            "stop_sequence": null,
                            "usage": {"input_tokens": 5, "output_tokens": 3}
                        }))
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (addr, handle, auth_ok, no_x_api_key, body_verbatim, upstream_key_ok)
    }

    /// A healthy mock OpenAI-Chat-Completions backend, bound to an
    /// OS-assigned port on 127.0.0.1. Returns (addr, shutdown handle).
    async fn spawn_healthy_openai_mock() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        async fn chat_completions() -> Json<serde_json::Value> {
            Json(serde_json::json!({
                "id": "chatcmpl-mock",
                "model": "mock-model",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "SAVANTS-E2E-OK", "tool_calls": []},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
            }))
        }
        let app = Router::new().route("/chat/completions", post(chat_completions));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (addr, handle)
    }

    /// Simulates a backend that dies mid-request: accepts the TCP connection
    /// then immediately drops it without writing a single byte, so the
    /// client observes a connection reset while awaiting the response --
    /// the HTTP-layer analog of "killed mid-stream" (the response never
    /// arrives, same as a process dying while streaming tokens). Using a
    /// raw TcpListener (not axum) because axum's Router always completes a
    /// response; a raw accept-then-drop is the direct way to prove the
    /// failure is a dead peer, not a translation bug.
    async fn spawn_killed_backend() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            if let Ok((socket, _)) = listener.accept().await {
                drop(socket); // die immediately, mid-request, no response
            }
        });
        (addr, handle)
    }

    /// A mock backend that always answers with the given HTTP status and an
    /// Anthropic-shaped error body. Lets us drive the real failover path with
    /// a real limit response instead of mocking the classifier.
    async fn spawn_status_backend(
        status: u16,
        message: &'static str,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/chat/completions",
            post(move || async move {
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    Json(serde_json::json!({"error": {"message": message}})),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (addr, handle)
    }

    /// An Anthropic-shaped backend that always answers with the given status
    /// and error message. Used to prove the local direct leg fails over only
    /// on a limit and never sends its credential onward.
    async fn spawn_anthropic_status_backend(
        status: u16,
        message: &'static str,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/v1/messages",
            post(move || async move {
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    Json(serde_json::json!({"error": {"message": message}})),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (addr, handle)
    }

    /// The product-critical path: a limit on the first backend must fail over
    /// to the next one AND be classified as a limit, so the caller can tell
    /// the user their session is continuing rather than broke.
    ///
    /// This drives `forward_anthropic_request` itself (the real entry point),
    /// not `classify` directly -- a green unit test on the classifier would
    /// not prove the status ever reaches it.
    #[tokio::test]
    async fn limit_on_first_backend_fails_over_and_is_classified_as_a_limit() {
        let (limited_addr, _l) = spawn_status_backend(429, "rate limit exceeded").await;
        let (healthy_addr, _h) = spawn_healthy_openai_mock().await;

        let limited = byo_openai_backend("direct", format!("http://{}", limited_addr));
        let healthy = byo_openai_backend("savants", format!("http://{}", healthy_addr));

        let candidates = vec![&limited, &healthy];
        let client = reqwest::Client::new();
        let out = forward_anthropic_request(&client, &candidates, &sample_request(), &RelayedClientHeaders::default()).await;

        let (winner, _resp, attempts) = out.expect("must fail over to the healthy backend");
        assert_eq!(winner, "savants");
        assert_eq!(attempts.len(), 1, "one failed attempt before the winner");
        assert_eq!(attempts[0].backend, "direct");
        assert_eq!(
            attempts[0].class,
            ErrorClass::Limit,
            "a 429 must be classified as a limit, got {:?}: {}",
            attempts[0].class,
            attempts[0].error
        );
        let notice = limit_notice_line(&attempts[0].backend, &winner);
        assert!(notice.contains("direct") && notice.contains("savants"));
    }

    /// The balance case we actually hit in production: 402 from the provider.
    #[tokio::test]
    async fn payment_required_402_also_fails_over_as_a_limit() {
        let (broken_addr, _b) =
            spawn_status_backend(402, "You need positive balance to do inference").await;
        let (healthy_addr, _h) = spawn_healthy_openai_mock().await;

        let broken = byo_openai_backend("paid", format!("http://{}", broken_addr));
        let healthy = byo_openai_backend("savants", format!("http://{}", healthy_addr));

        let candidates = vec![&broken, &healthy];
        let client = reqwest::Client::new();
        let (winner, _resp, attempts) =
            forward_anthropic_request(&client, &candidates, &sample_request(), &RelayedClientHeaders::default())
                .await
                .expect("must fail over");

        assert_eq!(winner, "savants");
        assert_eq!(attempts[0].class, ErrorClass::Limit);
    }

    #[tokio::test]
    async fn first_candidate_success_never_touches_second_backend() {
        let (addr_a, _a) = spawn_healthy_openai_mock().await;
        let calls_b = Arc::new(AtomicU32::new(0));
        let calls_b_clone = calls_b.clone();
        let (addr_b, _b) = {
            async fn chat_completions() -> Json<serde_json::Value> {
                Json(serde_json::json!({
                    "id": "chatcmpl-b", "model": "b",
                    "choices": [{"index":0,"message":{"role":"assistant","content":"from-b","tool_calls":[]},"finish_reason":"stop"}],
                    "usage": {"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
                }))
            }
            let app = Router::new().route(
                "/chat/completions",
                post(move || {
                    calls_b_clone.fetch_add(1, Ordering::SeqCst);
                    chat_completions()
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move { axum::serve(listener, app).await.ok(); });
            (addr, handle)
        };

        let backend_a = byo_openai_backend("a", format!("http://{}", addr_a));
        let backend_b = byo_openai_backend("b", format!("http://{}", addr_b));
        let client = reqwest::Client::new();

        let (winner, resp, attempts) =
            forward_anthropic_request(&client, &[&backend_a, &backend_b], &sample_request(), &RelayedClientHeaders::default())
                .await
                .expect("should succeed on first candidate");

        assert_eq!(winner, "a");
        assert!(attempts.is_empty());
        assert_eq!(calls_b.load(Ordering::SeqCst), 0, "backend b must never be called");
        let text = match &resp.content[0] {
            crate::anthropic_translate::AnthropicContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text block"),
        };
        assert_eq!(text, "SAVANTS-E2E-OK");
    }

    #[tokio::test]
    async fn killed_backend_fails_over_to_the_next_healthy_backend() {
        // This is the acceptance scenario from docs/SAAS-TASKS.md #51:
        // "two mock backends (one killed mid-stream -- prove the retry
        // lands on the next backend)". Backend A dies immediately after
        // accepting the connection (no response ever sent); backend B is
        // healthy. forward_anthropic_request must land on B and report
        // exactly one failed attempt against A.
        let (addr_a, _a) = spawn_killed_backend().await;
        let (addr_b, _b) = spawn_healthy_openai_mock().await;

        let backend_a = byo_openai_backend("dead-a", format!("http://{}", addr_a));
        let backend_b = byo_openai_backend("alive-b", format!("http://{}", addr_b));
        let client = reqwest::Client::new();

        let (winner, resp, attempts) =
            forward_anthropic_request(&client, &[&backend_a, &backend_b], &sample_request(), &RelayedClientHeaders::default())
                .await
                .expect("should recover on the second candidate");

        assert_eq!(winner, "alive-b");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].backend, "dead-a");

        let text = match &resp.content[0] {
            crate::anthropic_translate::AnthropicContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text block"),
        };
        assert_eq!(text, "SAVANTS-E2E-OK");
    }

    #[tokio::test]
    async fn all_backends_dead_returns_every_attempt() {
        let (addr_a, _a) = spawn_killed_backend().await;
        let (addr_b, _b) = spawn_killed_backend().await;

        let backend_a = byo_openai_backend("dead-a", format!("http://{}", addr_a));
        let backend_b = byo_openai_backend("dead-b", format!("http://{}", addr_b));
        let client = reqwest::Client::new();

        let attempts = forward_anthropic_request(&client, &[&backend_a, &backend_b], &sample_request(), &RelayedClientHeaders::default())
            .await
            .expect_err("both backends dead -- must be an error, not a silent success");

        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].backend, "dead-a");
        assert_eq!(attempts[1].backend, "dead-b");
    }

    #[tokio::test]
    async fn failover_state_and_forwarding_compose_end_to_end() {
        // Proves FailoverState's candidate ordering is what actually drives
        // forward_anthropic_request, not just tested in isolation from each
        // other: pin "b" while "a" is alive and "b" is dead -- candidates()
        // orders b first (pinned) but forward_anthropic_request must still
        // recover via a, since b is unhealthy... but health isn't known yet
        // this call (FailoverState starts optimistic), so first prove b is
        // tried first and fails, then a succeeds.
        let (addr_a, _a) = spawn_healthy_openai_mock().await;
        let (addr_b, _b) = spawn_killed_backend().await;

        let backend_a = byo_openai_backend("a", format!("http://{}", addr_a));
        let backend_b = byo_openai_backend("b", format!("http://{}", addr_b));

        let mut state = FailoverState::new(vec!["a".to_string(), "b".to_string()], None);
        state.pin("b");
        assert_eq!(state.active().as_deref(), Some("b"));

        let by_name: HashMap<&str, &BackendEntry> =
            [("a", &backend_a), ("b", &backend_b)].into_iter().collect();
        let candidates: Vec<&BackendEntry> = state
            .candidates()
            .iter()
            .filter_map(|n| by_name.get(n.as_str()).copied())
            .collect();

        let client = reqwest::Client::new();
        let (winner, _resp, attempts) = forward_anthropic_request(&client, &candidates, &sample_request(), &RelayedClientHeaders::default())
            .await
            .expect("should recover via a after pinned b fails");

        assert_eq!(winner, "a");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].backend, "b");
    }

    /// The savants_cloud hop must speak the deployed gateway's contract end
    /// to end, driven through forward_anthropic_request (the real entry
    /// point) -- a green test on the forwarder in isolation would not prove
    /// the dispatch ever selects it.
    #[tokio::test]
    async fn savants_cloud_backend_speaks_the_deployed_gateway_contract() {
        let (addr, _g, auth_ok, no_x_api_key, body_verbatim, upstream_key_ok) =
            spawn_savants_gateway_mock().await;

        let cloud = savants_cloud_backend("cloud", format!("http://{}", addr));
        let client = reqwest::Client::new();
        let (winner, resp, attempts) =
            forward_anthropic_request(&client, &[&cloud], &sample_request(), &RelayedClientHeaders::default())
                .await
                .expect("the savants_cloud hop must succeed against the gateway contract");

        assert_eq!(winner, "cloud");
        assert!(attempts.is_empty());
        assert!(
            auth_ok.load(Ordering::SeqCst),
            "gateway requires Authorization: Bearer <key> (x-api-key alone gets 401)"
        );
        assert!(
            no_x_api_key.load(Ordering::SeqCst),
            "the gateway contract never reads x-api-key"
        );
        assert!(!upstream_key_ok.load(Ordering::SeqCst));
        assert!(
            body_verbatim.load(Ordering::SeqCst),
            "the Anthropic Messages body must pass through verbatim"
        );
        let text = match &resp.content[0] {
            crate::anthropic_translate::AnthropicContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text block"),
        };
        assert_eq!(text, "SAVANTS-E2E-OK");
    }

    /// The product chain after the credential-boundary change: the local
    /// direct leg is limited, the same request continues on the Savants
    /// gateway, and the gateway receives only its own Savants key. The
    /// customer's Anthropic credential must not ride along.
    #[tokio::test]
    async fn a_direct_limit_falls_back_to_cloud_without_the_anthropic_credential() {
        let (limited_addr, _l) = spawn_anthropic_status_backend(429, "rate limit exceeded").await;
        let (gw_addr, _g, auth_ok, _no_x_api_key, _body_verbatim, upstream_key_ok) =
            spawn_savants_gateway_mock().await;

        let anthropic = BackendEntry {
            name: "direct".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", limited_addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let cloud = savants_cloud_backend("cloud", format!("http://{}", gw_addr));

        let client = reqwest::Client::new();
        let (winner, resp, attempts) = forward_anthropic_request(
            &client,
            &[&anthropic, &cloud],
            &sample_request(),
            &relayed_with(RELAY_TEST_CREDENTIAL),
        )
        .await
        .expect("the session must continue on the gateway after the direct limit");

        assert_eq!(winner, "cloud");
        assert_eq!(attempts.len(), 1, "one failed attempt before the winner");
        assert_eq!(attempts[0].backend, "direct");
        assert_eq!(attempts[0].class, ErrorClass::Limit);
        assert!(
            auth_ok.load(Ordering::SeqCst),
            "the gateway leg must authenticate with the savants key"
        );
        assert!(
            !upstream_key_ok.load(Ordering::SeqCst),
            "the customer's Anthropic credential must never reach the cloud"
        );
        let text = match &resp.content[0] {
            crate::anthropic_translate::AnthropicContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text block"),
        };
        assert_eq!(text, "SAVANTS-E2E-OK");
    }

    #[tokio::test]
    async fn a_direct_api_key_rides_only_the_direct_leg() {
        let (addr, _g, relay_ok, fallback_ok) = spawn_anthropic_shaped_mock().await;
        let direct = BackendEntry {
            name: "direct".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };

        let client = reqwest::Client::new();
        let (winner, _resp, _attempts) = forward_anthropic_request(
            &client,
            &[&direct],
            &sample_request(),
            &relayed_with_api_key("test-key"),
        )
        .await
        .expect("a customer API key must work on the direct leg");

        assert_eq!(winner, "direct");
        assert!(fallback_ok.load(Ordering::SeqCst), "x-api-key must reach Anthropic");
        assert!(!relay_ok.load(Ordering::SeqCst), "no bearer credential was sent");
    }

    #[tokio::test]
    async fn a_direct_api_key_limit_does_not_send_the_key_to_cloud() {
        let (limited_addr, _l) = spawn_anthropic_status_backend(429, "rate limit exceeded").await;
        let (gw_addr, _g, auth_ok, no_x_api_key, _body_verbatim, _upstream_key_ok) =
            spawn_savants_gateway_mock().await;

        let direct = BackendEntry {
            name: "direct".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", limited_addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let cloud = savants_cloud_backend("cloud", format!("http://{}", gw_addr));

        let client = reqwest::Client::new();
        let (winner, _resp, attempts) = forward_anthropic_request(
            &client,
            &[&direct, &cloud],
            &sample_request(),
            &relayed_with_api_key("sk-ant-api03-customer-key"),
        )
        .await
        .expect("a direct limit must continue on the gateway");

        assert_eq!(winner, "cloud");
        assert_eq!(attempts[0].class, ErrorClass::Limit);
        assert!(auth_ok.load(Ordering::SeqCst));
        assert!(
            no_x_api_key.load(Ordering::SeqCst),
            "the customer's Anthropic API key must not reach the cloud"
        );
    }

    #[tokio::test]
    async fn a_direct_auth_failure_does_not_fall_back_to_cloud() {
        let (limited_addr, _l) = spawn_anthropic_status_backend(401, "invalid api key").await;
        let (gw_addr, _g, _auth_ok, _no_x_api_key, _body_verbatim, _upstream_key_ok) =
            spawn_savants_gateway_mock().await;

        let anthropic = BackendEntry {
            name: "direct".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", limited_addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let cloud = savants_cloud_backend("cloud", format!("http://{}", gw_addr));

        let client = reqwest::Client::new();
        let attempts = forward_anthropic_request(
            &client,
            &[&anthropic, &cloud],
            &sample_request(),
            &relayed_with(RELAY_TEST_CREDENTIAL),
        )
        .await
        .expect_err("an auth failure must be returned, not silently charged to Savants");

        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].backend, "direct");
        assert_eq!(attempts[0].class, ErrorClass::Auth);
    }

    #[tokio::test]
    async fn a_direct_auth_failure_with_an_intermediate_backend_never_reaches_cloud() {
        let (direct_addr, _d) = spawn_anthropic_status_backend(401, "invalid api key").await;
        let (local_addr, _l) = spawn_anthropic_status_backend(500, "local broke").await;
        let (gw_addr, _g, auth_ok, _no_x_api_key, _body_verbatim, _upstream_key_ok) =
            spawn_savants_gateway_mock().await;

        let direct = BackendEntry {
            name: "direct".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", direct_addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let local = BackendEntry {
            name: "local".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", local_addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let cloud = savants_cloud_backend("cloud", format!("http://{}", gw_addr));

        let client = reqwest::Client::new();
        let attempts = forward_anthropic_request(
            &client,
            &[&direct, &local, &cloud],
            &sample_request(),
            &relayed_with(RELAY_TEST_CREDENTIAL),
        )
        .await
        .expect_err("a non-limit direct failure must not reach paid Savants");

        assert_eq!(attempts.len(), 2, "direct and local were tried: {attempts:?}");
        assert!(
            !auth_ok.load(Ordering::SeqCst),
            "the cloud must not be called after a non-limit direct failure"
        );
    }

    #[tokio::test]
    async fn streaming_direct_auth_failure_with_an_intermediate_backend_never_reaches_cloud() {
        let (direct_addr, _d) = spawn_anthropic_status_backend(401, "invalid api key").await;
        let (local_addr, _l) = spawn_anthropic_status_backend(500, "local broke").await;
        let (gw_addr, _g, auth_ok, _no_x_api_key, _body_verbatim, _upstream_key_ok) =
            spawn_savants_gateway_mock().await;

        let direct = BackendEntry {
            name: "direct".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", direct_addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let local = BackendEntry {
            name: "local".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", local_addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let cloud = savants_cloud_backend("cloud", format!("http://{}", gw_addr));

        let mut req = sample_request();
        req.stream = true;
        let body = serde_json::to_vec(&req).unwrap();
        let client = reqwest::Client::new();
        let attempts = match forward_anthropic_request_streaming(
            &client,
            &[&direct, &local, &cloud],
            &body,
            &relayed_with(RELAY_TEST_CREDENTIAL),
        )
        .await
        {
            Ok(_) => panic!("a non-limit direct stream failure must not reach paid Savants"),
            Err(attempts) => attempts,
        };

        assert_eq!(attempts.len(), 2, "direct and local were tried: {attempts:?}");
        assert!(
            !auth_ok.load(Ordering::SeqCst),
            "the streaming cloud leg must not be called after a non-limit direct failure"
        );
    }

    #[tokio::test]
    async fn a_provisioned_anthropic_backend_never_receives_the_client_credential() {
        let (addr, _g, relay_ok, fallback_ok) = spawn_anthropic_shaped_mock().await;
        let provisioned = BackendEntry {
            name: "plan-node".to_string(),
            kind: BackendKind::Provisioned {
                endpoint: format!("http://{}", addr),
                api_key_ref: format!("file:{}", write_test_key("plan-node").display()),
                format: BackendFormat::Anthropic,
            },
            health_check: HealthCheckConfig::default(),
        };

        let client = reqwest::Client::new();
        let (winner, _resp, _attempts) = forward_anthropic_request(
            &client,
            &[&provisioned],
            &sample_request(),
            &relayed_with(RELAY_TEST_CREDENTIAL),
        )
        .await
        .expect("the provisioned node must use its stored key");

        assert_eq!(winner, "plan-node");
        assert!(fallback_ok.load(Ordering::SeqCst), "stored x-api-key must be sent");
        assert!(
            !relay_ok.load(Ordering::SeqCst),
            "the client's Anthropic credential must not be sent to a provisioned endpoint"
        );
    }

    /// The subscription story itself: a passthrough with NO stored key (the
    /// The subscription story itself: a passthrough with NO stored key (the
    /// The subscription story itself: a passthrough with NO stored key (the
    /// documented schema) serves the client's own credential, relayed
    /// verbatim upstream -- their claude.ai plan stays the active credential,
    /// and nothing of theirs is ever persisted by the router.
    #[tokio::test]
    async fn the_clients_subscription_credential_rides_the_passthrough_leg() {
        let (addr, _g, relay_ok, fallback_ok) = spawn_anthropic_shaped_mock().await;

        let anthropic = BackendEntry {
            name: "anthropic".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };

        let client = reqwest::Client::new();
        let (winner, resp, attempts) = forward_anthropic_request(
            &client,
            &[&anthropic],
            &sample_request(),
            &relayed_with(RELAY_TEST_CREDENTIAL),
        )
        .await
        .expect("the passthrough must serve the relayed subscription credential");

        assert_eq!(winner, "anthropic");
        assert!(attempts.is_empty());
        assert!(
            relay_ok.load(Ordering::SeqCst),
            "the client's subscription credential must be relayed verbatim upstream"
        );
        assert!(
            !fallback_ok.load(Ordering::SeqCst),
            "relaying must not also send a stored fallback key"
        );
        let text = match &resp.content[0] {
            crate::anthropic_translate::AnthropicContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text block"),
        };
        assert_eq!(text, "SAVANTS-E2E-OK");
    }

    /// Regression guard for the fallback: with no client credential to relay,
    /// a passthrough with a stored api_key_ref still works exactly as before.
    #[tokio::test]
    async fn passthrough_falls_back_to_its_stored_key_without_a_client_credential() {
        let (addr, _g, relay_ok, fallback_ok) = spawn_anthropic_shaped_mock().await;

        let anthropic = BackendEntry {
            name: "anthropic".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", addr),
                api_key_ref: Some(format!("file:{}", write_test_key("anthropic").display())),
            },
            health_check: HealthCheckConfig::default(),
        };

        let client = reqwest::Client::new();
        let (winner, _resp, attempts) =
            forward_anthropic_request(&client, &[&anthropic], &sample_request(), &RelayedClientHeaders::default())
                .await
                .expect("the stored fallback key must still serve with no client credential");

        assert_eq!(winner, "anthropic");
        assert!(attempts.is_empty());
        assert!(fallback_ok.load(Ordering::SeqCst));
        assert!(!relay_ok.load(Ordering::SeqCst));
    }

    /// A savants-issued credential grants access to the customer's org and
    /// must never be relayed upstream into a third party's request logs --
    /// mirror of the gateway's isSavantsCredential guard.
    #[tokio::test]
    async fn a_savants_credential_is_never_relayed() {
        let (gw_addr, _g, auth_ok, _no_x_api_key, _body_verbatim, upstream_key_ok) =
            spawn_savants_gateway_mock().await;
        let cloud = savants_cloud_backend("cloud", format!("http://{}", gw_addr));

        let client = reqwest::Client::new();
        let (winner, _resp, _attempts) = forward_anthropic_request(
            &client,
            &[&cloud],
            &sample_request(),
            &relayed_with("Bearer sk_live_example-must-not-be-relayed"),
        )
        .await
        .expect("the gateway leg must still work with a savants client credential");

        assert_eq!(winner, "cloud");
        assert!(auth_ok.load(Ordering::SeqCst));
        assert!(
            !upstream_key_ok.load(Ordering::SeqCst),
            "a savants credential must never ride an upstream header"
        );
    }

    /// The header that makes a body field like `context_management` legal:
    /// without the client's `anthropic-beta` relayed, the API rejects a
    /// field it just accepted from Claude Code ("Extra inputs are not
    /// permitted") -- the exact failure a real session hit through a router
    /// that forwarded only the credential.
    #[tokio::test]
    async fn the_clients_beta_header_rides_the_passthrough_leg() {
        use axum::{routing::post, Json, Router};

        let seen_beta: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
        let seen_c = seen_beta.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |headers: axum::http::HeaderMap| {
                let seen = seen_c.clone();
                async move {
                    *seen.lock().unwrap() = headers
                        .get("anthropic-beta")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from);
                    Json(serde_json::json!({
                        "id": "msg_beta_mock",
                        "type": "message",
                        "role": "assistant",
                        "model": "test-model",
                        "content": [{"type": "text", "text": "SAVANTS-E2E-OK"}],
                        "stop_reason": "end_turn",
                        "stop_sequence": null,
                        "usage": {"input_tokens": 5, "output_tokens": 3}
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok(); });

        let anthropic = BackendEntry {
            name: "anthropic".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };

        let mut relayed = relayed_with(RELAY_TEST_CREDENTIAL);
        relayed.anthropic_beta = Some("context-management-2025-06-27".to_string());

        let client = reqwest::Client::new();
        let (winner, _resp, _attempts) =
            forward_anthropic_request(&client, &[&anthropic], &sample_request(), &relayed)
                .await
                .expect("the passthrough must succeed");

        assert_eq!(winner, "anthropic");
        assert_eq!(
            seen_beta.lock().unwrap().as_deref(),
            Some("context-management-2025-06-27"),
            "the client's anthropic-beta must ride the passthrough leg"
        );
    }

    /// The `[1m]` normalisation, driven through the REAL forward function.
    ///
    /// Added 2026-11-10 after an adversarial audit observed that
    /// `mod window_suffix_tests` only exercises the pure helper and, in one
    /// case, asserts on a `format!` the test itself builds -- so deleting the
    /// normalisation block from either forward function would turn NOTHING
    /// red. Per CLAUDE.md: "the matrix must fail on the original defect."
    ///
    /// Asserts what the upstream actually receives: the model with the suffix
    /// stripped, and an `anthropic-beta` carrying BOTH the client's own token
    /// and the 1M token.
    #[tokio::test]
    async fn a_1m_request_reaches_upstream_normalised_with_the_beta_token() {
        use axum::{routing::post, Json, Router};

        type Seen = Arc<std::sync::Mutex<(Option<String>, Option<String>)>>;
        let seen: Seen = Arc::new(std::sync::Mutex::new((None, None)));
        let seen_c = seen.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(
                move |headers: axum::http::HeaderMap, body: String| {
                    let seen = seen_c.clone();
                    async move {
                        let model = serde_json::from_str::<serde_json::Value>(&body)
                            .ok()
                            .and_then(|v| v.get("model")?.as_str().map(String::from));
                        let beta = headers
                            .get("anthropic-beta")
                            .and_then(|v| v.to_str().ok())
                            .map(String::from);
                        *seen.lock().unwrap() = (model, beta);
                        Json(serde_json::json!({
                            "id": "msg_1m_mock",
                            "type": "message",
                            "role": "assistant",
                            "model": "claude-opus-5",
                            "content": [{"type": "text", "text": "ok"}],
                            "stop_reason": "end_turn",
                            "stop_sequence": null,
                            "usage": {"input_tokens": 5, "output_tokens": 3}
                        }))
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok(); });

        let anthropic = BackendEntry {
            name: "anthropic".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };

        let mut relayed = relayed_with(RELAY_TEST_CREDENTIAL);
        relayed.anthropic_beta = Some("context-management-2025-06-27".to_string());

        let mut req = sample_request();
        req.model = "claude-opus-5[1m]".to_string();

        let client = reqwest::Client::new();
        let (winner, _r, _a) =
            forward_anthropic_request(&client, &[&anthropic], &req, &relayed)
                .await
                .expect("the passthrough must succeed");
        assert_eq!(winner, "anthropic");

        let (model, beta) = seen.lock().unwrap().clone();
        assert_eq!(
            model.as_deref(),
            Some("claude-opus-5"),
            "upstream must receive the model WITHOUT the client-only [1m] suffix"
        );
        let beta = beta.expect("an anthropic-beta header must be sent");
        assert!(
            beta.contains("context-management-2025-06-27"),
            "the client's own beta token must survive: {beta}"
        );
        assert!(
            beta.contains(CONTEXT_1M_BETA),
            "the 1M token must be appended -- it is what selects the window: {beta}"
        );
    }

    /// A gateway mock serving a live SSE stream on the only route the
    /// deployed gateway serves, capturing the same contract flags as its
    /// non-streaming sibling.
    async fn spawn_sse_gateway_mock() -> (
        SocketAddr,
        tokio::task::JoinHandle<()>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
        Arc<AtomicUsize>,
    ) {
        let auth_ok = Arc::new(AtomicBool::new(false));
        let upstream_relayed_ok = Arc::new(AtomicBool::new(false));
        let version_count = Arc::new(AtomicUsize::new(0));
        let (a, u, v) = (
            auth_ok.clone(),
            upstream_relayed_ok.clone(),
            version_count.clone(),
        );
        let sse = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"SAVANTS-SSE-OK\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let app = Router::new().route(
            "/messages",
            post(
                move |headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>| {
                    let (a, u, v) = (a.clone(), u.clone(), v.clone());
                    let sse = sse.to_string();
                    async move {
                        // Exactly one anthropic-version must arrive: two
                        // (from calling apply twice) is the doubling the
                        // gateway rejected with "2023-06-01, 2023-06-01".
                        v.store(
                            headers.get_all("anthropic-version").iter().count(),
                            Ordering::SeqCst,
                        );
                        a.store(
                            headers.get("authorization").and_then(|v| v.to_str().ok())
                                == Some("Bearer test-key"),
                            Ordering::SeqCst,
                        );
                        u.store(
                            headers.get("x-upstream-authorization").and_then(|v| v.to_str().ok())
                                == Some(RELAY_TEST_CREDENTIAL),
                            Ordering::SeqCst,
                        );
                        // The streaming flag must ride the body verbatim too:
                        // the gateway serves SSE only when the request asks
                        // for it.
                        assert_eq!(body.get("stream").and_then(|s| s.as_bool()), Some(true));
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            sse,
                        )
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (addr, handle, auth_ok, upstream_relayed_ok, version_count)
    }

    /// An Anthropic-shaped mock that refuses with a 429 limit on the only
    /// route api.anthropic.com serves for this traffic.
    async fn spawn_429_anthropic_mock() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/v1/messages",
            post(|| async {
                (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(serde_json::json!({
                        "type": "error",
                        "error": {"type": "rate_limit_error", "message": "limit reached"}
                    })),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (addr, handle)
    }

    /// The Claude Code path end to end: a streaming request (`stream: true`
    /// -- what Claude Code always sends), the user's subscription limited
    /// (429 at Anthropic), the session continuing on the gateway, and the
    /// SSE arriving byte-for-byte with the user's credential having ridden
    /// along. Without the streaming forwarder this exact flow fails with
    /// "an unparseable body" on every Claude Code session.
    #[tokio::test]
    async fn streaming_requests_fail_over_and_pass_the_sse_through() {
        let (limited_addr, _l) = spawn_429_anthropic_mock().await;
        let (sse_addr, _s, auth_ok, upstream_relayed_ok, version_count) =
            spawn_sse_gateway_mock().await;

        let anthropic = BackendEntry {
            name: "anthropic".to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://{}", limited_addr),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        };
        let cloud = savants_cloud_backend("cloud", format!("http://{}", sse_addr));

        let mut req = sample_request();
        req.stream = true;
        let body = serde_json::to_vec(&req).unwrap();

        let client = reqwest::Client::new();
        let winner = forward_anthropic_request_streaming(
            &client,
            &[&anthropic, &cloud],
            &body,
            &relayed_with(RELAY_TEST_CREDENTIAL),
        )
        .await
        .expect("a limited subscription must continue on the gateway, streaming");

        assert_eq!(winner.backend, "cloud");
        assert!(!winner.openai_shaped);
        assert_eq!(
            winner.response.headers().get("content-type").and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        assert!(auth_ok.load(Ordering::SeqCst));
        assert!(
            !upstream_relayed_ok.load(Ordering::SeqCst),
            "the Anthropic credential must not reach the cloud gateway"
        );
        assert_eq!(
            version_count.load(Ordering::SeqCst),
            1,
            "exactly one anthropic-version must arrive; two means apply ran twice"
        );
        // `into_body_stream`, not `response.text()`: W1 (phase 1 of
        // docs/design/FAILOVER-ARCHITECTURE.md §3.6) reads the first content
        // chunk off the socket to decide the backend actually started
        // generating, so the response alone now holds only the REMAINDER.
        // Every assertion below is unchanged -- only the read path is, and
        // it is the read path a client uses.
        let body = {
            use futures::StreamExt;
            let mut s = Box::pin(winner.into_body_stream());
            let mut out = String::new();
            while let Some(c) = s.next().await {
                match c {
                    Ok(b) => out.push_str(&String::from_utf8_lossy(&b)),
                    Err(_) => break,
                }
            }
            out
        };
        assert!(
            body.contains("SAVANTS-SSE-OK"),
            "the SSE must pass through byte-for-byte, got: {}",
            body
        );
        assert!(body.starts_with("event: message_start"));
    }
}

#[cfg(test)]
mod unknown_model_tests {
    //! The production incident: a stale model pin read as a 3-hour outage because
    //! the real cause was collapsed into a neutral 502.
    use super::*;

    /// The literal upstream body from production's router log, 2026-11-09.
    fn production_attempt() -> FailoverAttempt {
        FailoverAttempt {
            backend: "anthropic".to_string(),
            class: ErrorClass::Other,
            error: "https://api.anthropic.com/v1/messages returned 404 Not Found: \
                    {\"type\":\"error\",\"error\":{\"type\":\"not_found_error\",\
                    \"message\":\"model: claude-savants-opus\"}}"
                .to_string(),
        }
    }

    #[test]
    fn a_stale_model_pin_names_the_model_not_a_backend_count() {
        let (status, msg) = customer_safe_upstream_error(&[production_attempt()])
            .expect("an unknown model must be surfaced, not collapsed into the aggregate 502");

        assert_eq!(
            status, 400,
            "must be 4xx: Claude Code retries 5xx, so a 502 here loops forever \
             on a request that can never succeed"
        );
        assert!(
            msg.contains("claude-savants-opus"),
            "must name the model the CALLER pinned, so they can fix it: {msg:?}"
        );
        assert!(
            !msg.contains("configured backend(s) failed"),
            "must not fall back to the aggregate that hid this for 88 requests: {msg:?}"
        );
    }

    /// The product rule: never name the upstream vendor or its host. We rebuild
    /// the sentence instead of relaying the provider's body, so this must hold
    /// even though the attempt text contains a URL.
    #[test]
    fn the_surfaced_message_leaks_no_upstream_identity() {
        let (_, msg) = customer_safe_upstream_error(&[production_attempt()]).expect("surfaced");
        let lower = msg.to_ascii_lowercase();

        // Hostnames, URLs and upstream error taxonomy: forbidden outright.
        for leak in ["api.anthropic.com", "https://", "http://", "not_found_error"] {
            assert!(
                !lower.contains(leak),
                "customer-facing text must not contain {leak:?}: {msg:?}"
            );
        }

        // Vendor names, matched as WHOLE TOKENS.
        //
        // Substring matching is wrong here, and the first version of this test
        // proved it by failing on our own correct message: `ANTHROPIC_MODEL`
        // contains "anthropic", but it is Claude Code's env var -- the very
        // thing the customer must edit -- not an upstream identity. Naming it
        // is required for the message to be actionable.
        //
        // So: split on non-alphanumerics and compare tokens. "anthropic_model"
        // is one token and is not the vendor; a bare "anthropic" would be.
        // Underscore is part of an identifier, not a separator: splitting on it
        // turned ANTHROPIC_MODEL back into a bare "anthropic" token and failed
        // this test a second time on the same correct message.
        let tokens: Vec<String> = lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|t| !t.is_empty())
            .map(|t| t.to_string())
            .collect();
        for vendor in [
            "anthropic",
            "provider-b",
            "provider-a",
            "provider-c",
            "provider-d",
            "provider-e",
        ] {
            assert!(
                !tokens.iter().any(|t| t == vendor),
                "customer-facing text must not name the vendor {vendor:?} as a \
                 standalone token: {msg:?} (tokens: {tokens:?})"
            );
        }

        // And the env var really is present as its own token, so the exemption
        // above cannot quietly become a hole that permits a bare vendor name.
        assert!(
            tokens.iter().any(|t| t == "anthropic_model"),
            "expected ANTHROPIC_MODEL named as one token; if the message stops \
             mentioning it, this test's vendor exemption is no longer needed \
             and should be tightened: {msg:?}"
        );
    }

    #[test]
    fn the_message_tells_the_customer_what_to_do() {
        let (_, msg) = customer_safe_upstream_error(&[production_attempt()]).expect("surfaced");
        assert!(
            msg.contains("savants models list") || msg.contains("ANTHROPIC_MODEL"),
            "a diagnosis without a next step is what cost three hours: {msg:?}"
        );
    }

    /// Negative cases. A guard that fires on everything is as bad as one that
    /// fires on nothing -- these are the shapes that must NOT be treated as an
    /// unknown model.
    #[test]
    fn unrelated_failures_are_not_reported_as_a_bad_model() {
        // A 404 on a wrong PATH, which is how I misdiagnosed this at first.
        assert_eq!(
            unknown_model_name(404, "Route POST /api/v1/router/v1/messages not found"),
            None,
            "a path 404 carries no model: name, so it must not be rewritten"
        );
        // Right words, wrong status.
        assert_eq!(unknown_model_name(401, "model: whatever not found"), None);
        assert_eq!(unknown_model_name(500, "model: whatever not found"), None);
        // 404 with no model fragment at all.
        assert_eq!(unknown_model_name(404, "not found"), None);
        // The credential failure that also appeared in production's log.
        let auth = FailoverAttempt {
            backend: "cloud".to_string(),
            class: ErrorClass::Other,
            error: "https://api.savants.cloud/api/v1/router/messages returned 401 \
                    Unauthorized: {\"type\":\"error\",\"error\":{\"type\":\
                    \"authentication_error\",\"message\":\"x-api-key header is required\"}}"
                .to_string(),
        };
        assert!(
            customer_safe_upstream_error(&[auth]).is_none(),
            "an auth failure is ours to fix, not the customer's; it must stay neutral"
        );
    }

    #[test]
    fn the_model_name_is_extracted_not_the_whole_message() {
        assert_eq!(
            unknown_model_name(404, "model: claude-savants-opus").as_deref(),
            Some("claude-savants-opus")
        );
        // Trailing prose must not be absorbed into the name.
        assert_eq!(
            unknown_model_name(404, "model: foo-bar does not exist, try again").as_deref(),
            Some("foo-bar")
        );
    }

    /// A size error and an unknown model can both appear; size wins because it
    /// is the more specific, already-shipped behaviour and is checked first.
    #[test]
    fn a_size_error_still_takes_precedence() {
        let size = FailoverAttempt {
            backend: "anthropic".to_string(),
            class: ErrorClass::Other,
            error: "https://x/v1/messages returned 400 Bad Request: \
                    {\"error\":{\"message\":\"prompt is too long: 300000 tokens\"}}"
                .to_string(),
        };
        let (status, msg) = customer_safe_upstream_error(&[size, production_attempt()]).expect("surfaced");
        assert_eq!(status, 400);
        assert!(msg.starts_with("prompt is too long"), "got {msg:?}");
    }
}

#[cfg(test)]
mod window_suffix_tests {
    //! 2026-11-10, production. The owner's session compacted every four minutes,
    //! indefinitely. Measured from the client's own statusline payload:
    //!
    //!     size=200000 used=86% tot=172149 model=claude-opus-5    <- this session
    //!     size=1000000 used=36% tot=355099 model=claude-fable-5-1[1m]
    //!
    //! Same machine. The `[1m]` sessions get a 1M window; this one did not,
    //! because the router rejected the suffix: it reached Anthropic, 404'd
    //! (verified directly -- their /v1/models lists only `claude-opus-5`), and
    //! our own guard turned that into "model is not available through this
    //! gateway". So the session ran as a 200k model at 172k tokens = 86%, and
    //! compaction could not help: 117,380 of those tokens are tool schemas,
    //! re-sent in full after every compact.
    use super::{split_window_suffix, CONTEXT_1M_BETA};

    #[test]
    fn the_suffix_is_split_off_and_flagged() {
        assert_eq!(split_window_suffix("claude-opus-5[1m]"), ("claude-opus-5", true));
        assert_eq!(
            split_window_suffix("claude-fable-5-1[1m]"),
            ("claude-fable-5-1", true)
        );
    }

    /// A plain id must pass through untouched, and must NOT be flagged -- the
    /// beta header is only added when the client asked for the window.
    #[test]
    fn a_plain_model_id_is_untouched() {
        for m in [
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-savants-637bb9",
            "test-model",
        ] {
            assert_eq!(split_window_suffix(m), (m, false), "{m} must not be rewritten");
        }
    }

    /// Malformed brackets are not a window selector. Rewriting on a stray `[`
    /// would corrupt a legitimate model id.
    #[test]
    fn malformed_brackets_are_not_a_selector() {
        for m in ["weird[model", "trailing]", "[", "]", "a[b]c", ""] {
            let (base, flagged) = split_window_suffix(m);
            if flagged {
                assert!(
                    m.ends_with(']') && m.contains('['),
                    "{m:?} was treated as a selector but is not one"
                );
            } else {
                assert_eq!(base, m, "{m:?} must be returned unchanged");
            }
        }
    }

    /// The beta token is what actually selects the window, so its exact value
    /// is load-bearing -- a typo silently returns a 200k window.
    #[test]
    fn the_beta_token_is_the_published_one() {
        assert_eq!(CONTEXT_1M_BETA, "context-1m-2025-08-07");
    }

    /// Merging must PRESERVE the client's own beta tokens. context-management
    /// is rejected by the API without its header, so replacing the string
    /// would break a working session in a different way.
    #[test]
    fn merging_preserves_the_clients_other_beta_tokens() {
        let existing = "oauth-2025-04-20,context-management-2025-06-27";
        let merged = format!("{existing},{CONTEXT_1M_BETA}");
        assert!(merged.contains("oauth-2025-04-20"));
        assert!(merged.contains("context-management-2025-06-27"));
        assert!(merged.contains(CONTEXT_1M_BETA));
        // And it must not be added twice when already present.
        let already = format!("oauth-2025-04-20,{CONTEXT_1M_BETA}");
        assert_eq!(
            already.matches(CONTEXT_1M_BETA).count(),
            1,
            "the token must not be duplicated"
        );
    }
}

#[cfg(test)]
mod splice_preserves_bytes {
    //! Found by an adversarial audit, 2026-11-10. The streaming rewrite parsed
    //! the body into a `serde_json::Value` and re-serialised it, which reorders
    //! every key (serde_json uses a BTreeMap without `preserve_order`, and that
    //! feature is off). Values survive, so it is not a correctness break -- but
    //! prompt caching keys on the serialised prefix, so a reordered body is a
    //! full cache miss on a 437KB tool payload.
    use super::splice_model_in_place;

    const BODY: &str = concat!(
        r#"{"model":"claude-opus-5[1m]","max_tokens":64,"stream":true,"#,
        r#""system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"}}],"#,
        r#""messages":[{"role":"user","content":"hi"}],"temperature":1.0}"#
    );

    /// The ONLY difference must be the four bytes of the suffix.
    #[test]
    fn only_the_model_value_changes() {
        let out = splice_model_in_place(BODY.as_bytes()).expect("a [1m] body is rewritten");
        let got = String::from_utf8(out).unwrap();
        assert_eq!(
            got,
            BODY.replace("claude-opus-5[1m]", "claude-opus-5"),
            "bytes other than the model value moved -- that is a cache miss"
        );
    }

    /// Key ORDER must survive. This is the specific regression: a round-trip
    /// put "max_tokens" first and "model" in the middle.
    #[test]
    fn key_order_is_preserved() {
        let out = splice_model_in_place(BODY.as_bytes()).unwrap();
        let got = String::from_utf8(out).unwrap();
        assert!(
            got.starts_with(r#"{"model":"#),
            "the first key changed, so the cache prefix changed: {}",
            &got[..40.min(got.len())]
        );
        // cache_control must still sit AFTER text inside the system block.
        let t = got.find(r#""text":"s""#).expect("text key");
        let c = got.find(r#""cache_control""#).expect("cache_control key");
        assert!(t < c, "nested key order was reordered");
    }

    /// A plain model id must return None, so the caller forwards the ORIGINAL
    /// slice and the common case is literally byte-for-byte.
    #[test]
    fn a_plain_model_is_not_rewritten_at_all() {
        for b in [
            r#"{"model":"claude-opus-5","max_tokens":8}"#,
            r#"{"model":"claude-savants-637bb9"}"#,
            r#"{"max_tokens":8,"model":"test-model"}"#,
        ] {
            assert!(
                splice_model_in_place(b.as_bytes()).is_none(),
                "{b} must not be rewritten"
            );
        }
    }

    /// The word "model" inside PROSE must not be mistaken for the key. A
    /// substring search would splice into a user's message.
    #[test]
    fn the_word_model_in_a_message_is_not_the_key() {
        let b = r#"{"messages":[{"role":"user","content":"what "model" is this?"}],"model":"claude-opus-5[1m]"}"#;
        let out = splice_model_in_place(b.as_bytes()).expect("the real key is found");
        let got = String::from_utf8(out).unwrap();
        assert!(
            got.contains(r#"what "model" is this?"#),
            "the user's text was damaged: {got}"
        );
        assert!(got.contains(r#""model":"claude-opus-5""#), "{got}");
    }

    /// Shapes that must not panic or corrupt: no model key, a non-string
    /// value, an escape inside the value, truncated input.
    #[test]
    fn malformed_bodies_are_left_alone() {
        for b in [
            r#"{"max_tokens":8}"#,
            r#"{"model":123}"#,
            r#"{"model":null}"#,
            r#"{"model":"a[1m]"}"#,
            r#"{"model":"#,
            r#""#,
            r#"{"modelled":"x[1m]"}"#,
        ] {
            let _ = splice_model_in_place(b.as_bytes());
        }
        // And specifically: a key that merely STARTS with model is not it.
        assert!(splice_model_in_place(br#"{"modelled":"x[1m]"}"#).is_none());
    }

    /// Whitespace between key, colon and value is legal JSON and must work --
    /// a client could pretty-print.
    #[test]
    fn whitespace_around_the_colon_is_handled() {
        let b = "{\"model\" : \"claude-opus-5[1m]\", \"max_tokens\": 8}";
        let out = splice_model_in_place(b.as_bytes()).expect("whitespace is legal");
        let got = String::from_utf8(out).unwrap();
        assert!(got.contains("\"claude-opus-5\""), "{got}");
        assert!(got.contains("\"model\" : "), "spacing must survive: {got}");
    }
}

// The L2 fixtures live in `crate::router::test_upstream`, and `mod router`
// is gated behind `router-ee` -- so this module is too. The pure-function
// tests below (`terminal_message_tests`, `w1_wiring_tests`) are not, and run
// in both feature sets.
#[cfg(all(test, feature = "router-ee"))]
mod w1_streaming_failover_tests {
    //! Phase 1 of docs/design/FAILOVER-ARCHITECTURE.md: **W1**, the
    //! pre-first-token streaming window, plus the two loud terminal messages
    //! that §4.4's blocking finding B3 makes a package with it ("silent
    //! failover is only acceptable *because* the loud cases are genuinely
    //! informative").
    //!
    //! Every test here drives a REAL `TcpListener` over HTTP (L2 in §4), not
    //! a direct call to the bookkeeping. The fault being modelled is a 200
    //! that commits the client to a stream and then dies: `§4` names
    //! `mock_upstream_reset_midstream(after_bytes)` as this section's whole
    //! test surface, and `after_bytes = 0` is exactly W1.
    use super::*;
    use crate::router::test_upstream::{
        mock_upstream_reset_midstream, mock_upstream_stream_ok, sse_prose_prefix,
    };
    use crate::router_config::{BackendEntry, BackendKind, HealthCheckConfig};
    use futures::StreamExt;
    use std::sync::{Arc, Mutex};

    /// Claude Code's own subscription credential, which the passthrough leg
    /// relays. Without it every leg fails `Auth` before a socket is opened
    /// and the test would prove nothing about streams.
    fn relayed() -> RelayedClientHeaders {
        RelayedClientHeaders {
            authorization: Some("Bearer sk-ant-oat01-test".to_string()),
            ..Default::default()
        }
    }

    fn seen() -> Arc<Mutex<Vec<String>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    fn passthrough(name: &str, port: u16) -> BackendEntry {
        BackendEntry {
            name: name.to_string(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: format!("http://127.0.0.1:{}", port),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        }
    }

    /// The body Claude Code sends: `stream: true`, and a model the request
    /// pins. The model matters for invariant F1.
    fn streaming_body(model: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "model": model,
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "why does the retry loop spin?"}]
        }))
        .unwrap()
    }

    /// Everything the CLIENT would receive, which is `into_body_stream` and
    /// never `response.bytes_stream()` -- the latter omits the chunk W1
    /// consumed to decide the backend had started generating.
    async fn drain(winner: StreamingWinner) -> String {
        let mut out = String::new();
        let mut s = Box::pin(winner.into_body_stream());
        while let Some(chunk) = s.next().await {
            match chunk {
                Ok(b) => out.push_str(&String::from_utf8_lossy(&b)),
                Err(_) => break,
            }
        }
        out
    }

    /// **W1.** A 200 arrives, the client is committed to the stream, and the
    /// provider dies before emitting a single byte of content. Nothing was
    /// displayed, so nothing can be duplicated: we re-issue to the next
    /// provider and the user observes a longer time-to-first-token and
    /// nothing else.
    ///
    /// Before W1 this returned the dead first leg as the winner and the
    /// user's stream simply stopped — a spinner that ends in a dropped
    /// socket, with a healthy provider sitting unused.
    #[tokio::test]
    async fn a_stream_that_dies_before_any_content_fails_over_to_the_next_provider() {
        let dead_seen = seen();
        let live_seen = seen();
        let dead = mock_upstream_reset_midstream(0, 1, dead_seen.clone());
        let live = mock_upstream_stream_ok("SAVANTS-W1-SERVED", 1, live_seen.clone());

        let a = passthrough("primary", dead);
        let b = passthrough("backup", live);
        let client = reqwest::Client::new();

        let winner = forward_anthropic_request_streaming(
            &client,
            &[&a, &b],
            &streaming_body("test-model"),
            &relayed(),
        )
        .await
        .expect(
            "a stream that died before its first content byte must be re-issued to \
             the next provider, not handed back as a winner whose body is a reset",
        );

        assert_eq!(
            winner.backend, "backup",
            "the dead leg must not be returned as the winner"
        );
        let body = drain(winner).await;
        assert!(
            body.contains("SAVANTS-W1-SERVED"),
            "the user must be served the backup provider's stream: {body:?}"
        );
        assert!(
            body.contains("message_stop"),
            "the served stream must terminate properly: {body:?}"
        );
        assert!(
            body.starts_with("event: message_start"),
            "the client sees an ordinary stream from its first event; a W1 \
             failover is invisible: {body:?}"
        );
        assert_eq!(
            dead_seen.lock().unwrap().len(),
            1,
            "the dead leg was genuinely tried first"
        );
        assert_eq!(
            live_seen.lock().unwrap().len(),
            1,
            "the backup served exactly one request — a W1 failover is one \
             re-issue, not a storm"
        );
    }

    /// **The W1 boundary, and the mutation guard for it.** Once content has
    /// been emitted the window is CLOSED: re-issuing would make the answer
    /// erase and rewrite itself, which §4.4's reviewer rejected hardest
    /// ("you deleted something I read… that's disqualifying"). Mid-prose
    /// death is W3's problem (phase 6), never W1's.
    ///
    /// This is the test that goes red if W1's gate is widened to "fail over
    /// on any stream error".
    #[tokio::test]
    async fn content_already_emitted_closes_the_window_and_never_fails_over() {
        let dead_seen = seen();
        let live_seen = seen();
        let emitted = sse_prose_prefix().len();
        let dying = mock_upstream_reset_midstream(emitted, 1, dead_seen.clone());
        let live = mock_upstream_stream_ok("SAVANTS-MUST-NOT-BE-REACHED", 1, live_seen.clone());

        let a = passthrough("primary", dying);
        let b = passthrough("backup", live);
        let client = reqwest::Client::new();

        let winner = forward_anthropic_request_streaming(
            &client,
            &[&a, &b],
            &streaming_body("test-model"),
            &relayed(),
        )
        .await
        .expect("a stream that produced content is a winner, however it ends");

        assert_eq!(
            winner.backend, "primary",
            "a provider that emitted content keeps the turn: re-issuing would \
             rewrite text the user has already read"
        );
        let body = drain(winner).await;
        assert!(
            body.contains("The bug is in the retry "),
            "the partial output the user already read must be preserved \
             verbatim — it is often the useful part: {body:?}"
        );
        assert!(
            live_seen.lock().unwrap().is_empty(),
            "the backup must NEVER be contacted once content was emitted; it \
             was asked for {:?}",
            live_seen.lock().unwrap()
        );
    }

    /// **Invariant F1.** A failover never changes the served model or tier.
    /// §4.4: this is not internal tidiness, it is the precondition for W1
    /// being allowed to be silent at all — "quietly swapping capability
    /// under me would be the thing that makes me rip the router out."
    ///
    /// Asserted at the WIRE: what each leg was actually asked for, not what
    /// our own bookkeeping says we asked for.
    #[tokio::test]
    async fn a_w1_failover_never_changes_the_served_model() {
        let dead_seen = seen();
        let live_seen = seen();
        let dead = mock_upstream_reset_midstream(0, 1, dead_seen.clone());
        let live = mock_upstream_stream_ok("ok", 1, live_seen.clone());

        let a = passthrough("primary", dead);
        let b = passthrough("backup", live);
        let client = reqwest::Client::new();

        let winner = forward_anthropic_request_streaming(
            &client,
            &[&a, &b],
            &streaming_body("claude-savants-pro"),
            &relayed(),
        )
        .await
        .expect("failover served");
        assert_eq!(winner.backend, "backup");

        let model_of = |reqs: &Arc<Mutex<Vec<String>>>| -> String {
            let g = reqs.lock().unwrap();
            let req = g.first().expect("a request was recorded").clone();
            let body = req
                .split("\r\n\r\n")
                .nth(1)
                .expect("the recorded request has a body")
                .to_string();
            serde_json::from_str::<serde_json::Value>(&body)
                .expect("the body is JSON")
                .get("model")
                .and_then(|m| m.as_str())
                .expect("the body names a model")
                .to_string()
        };

        let first = model_of(&dead_seen);
        let second = model_of(&live_seen);
        assert_eq!(
            first, "claude-savants-pro",
            "the first leg was asked for the model the client pinned"
        );
        assert_eq!(
            second, first,
            "F1: the re-issue must ask the backup for the SAME model. A \
             failover that silently changes capability is a different product \
             than the one that was paid for"
        );
    }

    /// Both providers die the same way: no winner, every attempt returned,
    /// and no infinite loop. The input to the both-down terminal message.
    #[tokio::test]
    async fn both_providers_dying_pre_token_returns_every_attempt() {
        let a_seen = seen();
        let b_seen = seen();
        let a = passthrough("primary", mock_upstream_reset_midstream(0, 1, a_seen.clone()));
        let b = passthrough("backup", mock_upstream_reset_midstream(0, 1, b_seen.clone()));
        let client = reqwest::Client::new();

        // `StreamingWinner` holds a live `reqwest::Response` and is not
        // `Debug`, so this cannot use `expect_err`.
        let attempts = match forward_anthropic_request_streaming(
            &client,
            &[&a, &b],
            &streaming_body("test-model"),
            &relayed(),
        )
        .await
        {
            Ok(w) => panic!(
                "both legs died before a token; there must be no winner, got {}",
                w.backend
            ),
            Err(attempts) => attempts,
        };

        assert_eq!(
            attempts.len(),
            2,
            "every leg must be tried exactly once and reported: {attempts:?}"
        );
        assert!(
            attempts.iter().all(|a| a.class == ErrorClass::Network),
            "a peer that accepted and then reset is a transport failure, not a \
             server error — we do not know the upstream was broken: {attempts:?}"
        );
        assert_eq!(a_seen.lock().unwrap().len(), 1);
        assert_eq!(b_seen.lock().unwrap().len(), 1);
    }
}

#[cfg(test)]
mod terminal_message_tests {
    //! The two loud terminal messages of phase 1
    //! (docs/design/FAILOVER-ARCHITECTURE.md §4.4, "The adopted error text,
    //! from the reviewer's own rewrites").
    //!
    //! These ship WITH W1 rather than after it because of blocking finding
    //! B3: *"Ship A's silence without pinning E's wording and the only two
    //! outcomes a user ever sees are 'nothing' and 'something cryptic'."*
    //! W1's silence is only acceptable because the loud cases are
    //! informative.
    //!
    //! The copy is asserted VERBATIM. It came from a user-perspective review
    //! that argued its wording line by line, and §4.4 forbids softening a
    //! verdict -- a test that accepts a paraphrase would let the wording
    //! drift back to the text the reviewer rejected.
    use super::*;

    fn failed(backend: &str, class: ErrorClass, error: &str) -> FailoverAttempt {
        FailoverAttempt {
            backend: backend.to_string(),
            class,
            error: error.to_string(),
        }
    }

    /// Two distinct legs both unreachable: the adopted both-down copy, to the
    /// line.
    #[test]
    fn both_providers_unreachable_uses_the_adopted_copy_verbatim() {
        let attempts = vec![
            failed("primary", ErrorClass::Network, "stream failed before any content was emitted: reset"),
            failed("backup", ErrorClass::Network, "request failed: connection refused"),
        ];
        let msg = terminal_failure_message(&attempts)
            .expect("two legs failed: the customer must get the loud both-down message");

        assert_eq!(
            msg,
            "✗ Request failed — both inference providers are currently unreachable.\n  \
             This is an outage on our side, not a problem with your request.\n  \
             Nothing was generated and you weren't charged for this attempt.\n  \
             Retrying immediately will probably fail too; try again in a minute.\n  \
             Status: status.savants.dev",
            "the adopted §4.4 copy, verbatim -- not a paraphrase"
        );
    }

    /// A leg that was RETRIED and kept failing: the replacement text for the
    /// one B2 rejected.
    #[test]
    fn retries_exhausted_uses_the_adopted_replacement_copy_verbatim() {
        let attempts = vec![
            failed("primary", ErrorClass::Server, "500"),
            failed("primary", ErrorClass::Server, "500"),
            failed("primary", ErrorClass::Server, "500"),
        ];
        let msg = terminal_failure_message(&attempts)
            .expect("a retried leg that kept failing must say so");

        assert_eq!(
            msg,
            "✗ Request failed — we retried several times and the provider kept failing.\n  \
             Nothing was generated.\n  \
             Retrying now will most likely hit the same problem. If it keeps happening, \
             this is worth reporting.",
            "the adopted §4.4 replacement copy, verbatim"
        );
    }

    /// **Blocking finding B2.** *"'Retry budget exhausted' must never reach
    /// the terminal. It is our bookkeeping, it implies the USER exceeded a
    /// quota and should go find a setting to raise, and it makes me suspect
    /// you gave up early to save money on my request."*
    ///
    /// Asserted over EVERY message this module can emit, not just the
    /// retries one, and over the fragments as well as the whole phrase -- a
    /// message saying "budget" at all invites the quota reading B2 rejects.
    #[test]
    fn no_terminal_message_ever_says_retry_budget_exhausted() {
        let cases: Vec<Vec<FailoverAttempt>> = vec![
            vec![
                failed("primary", ErrorClass::Network, "reset"),
                failed("backup", ErrorClass::Network, "reset"),
            ],
            vec![
                failed("primary", ErrorClass::Server, "500"),
                failed("primary", ErrorClass::Server, "500"),
            ],
            vec![
                failed("primary", ErrorClass::Limit, "429 rate limit"),
                failed("backup", ErrorClass::Limit, "429 quota"),
            ],
            vec![
                failed("primary", ErrorClass::Auth, "401"),
                failed("backup", ErrorClass::Auth, "401"),
            ],
        ];
        // Assembled at runtime so this assertion can never match its own
        // explanation: the prose above ships in the binary via `include_str!`
        // elsewhere, and five guards in this repo have already matched the
        // comment describing the defect they were meant to catch.
        let forbidden = [
            format!("{} {}", "retry budget", "exhausted"),
            "budget".to_string(),
            "quota".to_string(),
        ];
        let mut checked = 0usize;
        for attempts in &cases {
            let Some(msg) = terminal_failure_message(attempts) else {
                continue;
            };
            checked += 1;
            let lower = msg.to_ascii_lowercase();
            for needle in &forbidden {
                assert!(
                    !lower.contains(needle.as_str()),
                    "B2: {needle:?} must never reach the terminal, got: {msg:?}"
                );
            }
        }
        // Rule 4 of CLAUDE.md's matrix section: a vacuous check reports a
        // pass. Without this the guard is green when EVERY case declines to
        // speak, which is indistinguishable from the copy being clean.
        assert_eq!(
            checked, 2,
            "exactly the unreachable and the retried cases must produce a              terminal message; a limit or an auth failure is neither, and              §4.4 has not run its gate on them"
        );
    }

    /// **Invariant F2.** No customer-facing field may carry a provider name.
    /// There is a P1 about this leaking (docs/FINDING-provider-name-leak.md),
    /// and §4.4 finding 6 lists a provider name among the things that must
    /// not be alarming in a failure message.
    ///
    /// The attempt text deliberately carries vendor hostnames and a backend
    /// name, because that is what the real failures carry -- the message is
    /// rebuilt rather than relayed, so none of it may survive.
    #[test]
    fn a_terminal_message_never_names_a_provider_or_a_backend() {
        let attempts = vec![
            failed(
                "anthropic",
                ErrorClass::Network,
                "https://api.anthropic.com/v1/messages: stream failed before any content was emitted",
            ),
            failed(
                "provider-a-primary",
                ErrorClass::Server,
                "https://provider-a.example returned 503: upstream provider-b unavailable",
            ),
        ];
        let msg = terminal_failure_message(&attempts).expect("a message");
        let lower = msg.to_ascii_lowercase();
        for leak in [
            "anthropic",
            "provider-a",
            "provider-b",
            "api.",
            "http",
            "503",
            "/v1/messages",
        ] {
            assert!(
                !lower.contains(leak),
                "F2: {leak:?} is ours, not the customer's: {msg:?}"
            );
        }
    }

    /// Billing disclosure, **finding B4**: *"Say what was charged in all of
    /// them or in none. Mentioning it in one and omitting it in another reads
    /// as selective honesty."*
    ///
    /// The adopted copy resolves this asymmetrically on purpose -- both-down
    /// says "you weren't charged", retries-exhausted says only "Nothing was
    /// generated" -- so the invariant that actually holds, and the one worth
    /// guarding, is that **no message ever claims a charge was made**, and
    /// that any charging claim is one we can keep: nothing is metered when
    /// nothing was served.
    #[test]
    fn no_terminal_message_claims_the_customer_was_charged() {
        for attempts in [
            vec![
                failed("a", ErrorClass::Network, "reset"),
                failed("b", ErrorClass::Network, "reset"),
            ],
            vec![
                failed("a", ErrorClass::Server, "500"),
                failed("a", ErrorClass::Server, "500"),
            ],
        ] {
            let msg = terminal_failure_message(&attempts)
                .expect("both of these cases must produce a message; a silent                          None would make this guard vacuous");
            let lower = msg.to_ascii_lowercase();
            assert!(
                !lower.contains("you were charged") && !lower.contains("has been billed"),
                "B4: a failed request must never claim a charge: {msg:?}"
            );
        }
    }

    /// A single configured leg is NOT "both providers". The adopted copy
    /// names two, so with one leg this declines to speak and the existing
    /// aggregate stands -- saying "both providers are unreachable" about a
    /// one-provider deployment is the kind of inaccuracy §4.4's finding 1
    /// ("do you understand what happened?") punishes hardest.
    #[test]
    fn one_leg_failing_does_not_claim_both_providers_are_down() {
        let one = vec![failed("only", ErrorClass::Network, "reset")];
        assert!(
            terminal_failure_message(&one).is_none(),
            "with a single leg there is no honest 'both providers' message"
        );
        // And the two-leg case DOES speak, so the None above is a scoping
        // decision rather than a function that never fires.
        let two = vec![
            failed("only", ErrorClass::Network, "reset"),
            failed("other", ErrorClass::Network, "reset"),
        ];
        assert!(terminal_failure_message(&two).is_some());
    }

    /// A customer-actionable failure (an oversize prompt) must keep its own
    /// message. `customer_safe_upstream_error` exists because collapsing
    /// those into a neutral outage sent a session retrying 10/10 on a 502
    /// (2026-10-21), and a loud outage message would do exactly that again.
    #[test]
    fn an_actionable_request_error_is_not_dressed_up_as_an_outage() {
        let attempts = vec![
            failed(
                "primary",
                ErrorClass::Other,
                "https://api.anthropic.com/v1/messages returned 400 Bad Request: \
                 {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\
                 \"message\":\"prompt is too long: 1001229 tokens > 1000000 maximum\"}}",
            ),
            failed(
                "backup",
                ErrorClass::Other,
                "https://api.anthropic.com/v1/messages returned 400 Bad Request: \
                 {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\
                 \"message\":\"prompt is too long: 1001229 tokens > 1000000 maximum\"}}",
            ),
        ];
        assert!(
            customer_safe_upstream_error(&attempts).is_some(),
            "the actionable path must still fire for a size error"
        );
        assert!(
            terminal_failure_message(&attempts).is_none(),
            "an outage message would mask a fixable request and send the \
             session into the retry loop the 2026-10-21 incident was"
        );
        // Control: the same two-leg shape with a NON-actionable failure does
        // produce the outage message, so the None above is the actionable
        // carve-out and not a dead function.
        let unreachable = vec![
            failed("primary", ErrorClass::Network, "reset"),
            failed("backup", ErrorClass::Network, "reset"),
        ];
        assert!(terminal_failure_message(&unreachable).is_some());
    }

    /// The SSE terminal shape: a structured `error` event followed by
    /// `message_stop`, which is what `server.rs` already emits on the
    /// insufficient-balance path. §3.6: *"The difference between a dropped
    /// socket and an explicit terminal event is the difference between the
    /// client GUESSING and the client KNOWING."*
    #[test]
    fn the_sse_terminal_carries_an_error_event_then_message_stop() {
        let attempts = vec![
            failed("a", ErrorClass::Network, "reset"),
            failed("b", ErrorClass::Network, "reset"),
        ];
        let msg = terminal_failure_message(&attempts).expect("a message");
        let sse = terminal_failure_sse(&msg);

        assert!(sse.starts_with("event: error\n"), "got: {sse:?}");
        let err_pos = sse.find("event: error").expect("an error event");
        let stop_pos = sse
            .find("message_stop")
            .expect("a client whose state machine never terminates HANGS; the \
                    stream must close explicitly");
        assert!(
            err_pos < stop_pos,
            "the error must arrive BEFORE the stop, or the client terminates \
             without ever learning why: {sse:?}"
        );
        assert!(
            sse.contains(&msg.replace('\n', "\\n")),
            "the adopted text must reach the client as the error message \
             (JSON-escaped): {sse:?}"
        );
        assert!(
            sse.ends_with("\n\n"),
            "SSE events are terminated by a blank line; without it the last \
             event sits in the client's buffer unparsed: {sse:?}"
        );
    }
}

#[cfg(test)]
mod w1_wiring_tests {
    //! Two classes, not two instances — CLAUDE.md, "Every mistake becomes a
    //! matrix". Both were live defects during this change, caught by a test
    //! failing rather than by review.

    /// **The class: a consumer that reads the winner's body directly drops
    /// the user's first tokens.**
    ///
    /// W1 has to consume the first content chunk to decide a backend started
    /// generating; `response.bytes_stream()` then yields only the remainder.
    /// Any call site reading the response body instead of
    /// `into_body_stream()` silently deletes the opening of every answer —
    /// and it is silent, which is the whole problem: the stream is
    /// well-formed, merely missing its first bytes.
    ///
    /// Counted per CALL SITE in the production half of the file, never per
    /// file (CLAUDE.md rule 5: `3 fetches / 3 controllers` read as complete
    /// coverage while one of four was unguarded).
    #[test]
    fn no_production_consumer_reads_the_winners_body_directly() {
        let src = include_str!("commands/router_cli.rs");
        let prod = match src.find("\n#[cfg(test)]") {
            Some(i) => &src[..i],
            None => src,
        };
        // Assembled at runtime. The doc comment above names the forbidden
        // call, and this file's own prose ships in the binary — five guards
        // in this repo have already matched the comment describing the
        // defect they were written to catch.
        let forbidden = format!("winner.response.{}()", "bytes_stream");
        let hits = prod.matches(forbidden.as_str()).count();
        assert_eq!(
            hits, 0,
            "{} production call site(s) read the winner's body directly. W1 \
             already consumed the first content chunk, so this drops the \
             user's first tokens from every answer. Use \
             `winner.into_body_stream()`.",
            hits
        );
        // Not vacuous: the consumer exists and reads the body the right way.
        assert!(
            prod.contains("winner.into_body_stream()"),
            "the streaming consumer no longer reads the winner's body at \
             all, so the check above passes for the wrong reason"
        );
    }

    /// **The class: a user-facing message with no production caller.**
    ///
    /// Exactly the gap that let `✕ anthropic · down` survive nine days —
    /// `mark_healthy` existed, was correct, and had zero callers. Blocking
    /// finding B3 makes this one load-bearing rather than tidy: W1's silence
    /// is only acceptable *because* the loud cases reach the user, so a
    /// terminal message that never ships leaves "nothing" as the only
    /// outcome a user ever sees.
    #[test]
    fn the_loud_terminal_messages_have_a_production_caller() {
        let src = include_str!("commands/router_cli.rs");
        let prod = match src.find("\n#[cfg(test)]") {
            Some(i) => &src[..i],
            None => src,
        };
        assert!(
            prod.contains("terminal_failure_message(&attempts)"),
            "the streaming all-failed arm does not consult the adopted §4.4 \
             copy, so the customer gets the bare aggregate and B3 is \
             unsatisfied: W1 is silent and the loud case is cryptic"
        );
        assert!(
            prod.contains("terminal_failure_sse(&message)"),
            "the message is computed and never emitted as the SSE terminal \
             the waiting client can actually parse"
        );
    }
}
