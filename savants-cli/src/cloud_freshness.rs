//! Cloud graph freshness — task #62.
//!
//! Ground truth this closes: the daemon's `RepoWatcher::poll()` already
//! detects new commits on watched repos (`watch_repo.rs`), but the daemon
//! only re-indexes the LOCAL FalkorDB graph — it never pushes to the cloud
//! graph that the workspace (and any other agent using `savants serve` cloud-proxy
//! mode) actually queries. `cloud_proxy.rs`'s `auto_index_and_retry()` only
//! fires once, on a repo's first-ever cloud call (zero cloud nodes) — it
//! does not refresh a stale-but-present index. That gap means a "not found"
//! from the cloud graph is ambiguous: absent, or just 28 days behind HEAD.
//!
//! This module is the decision layer that closes it: given a repo that just
//! got new commits, decide whether it's configured for automatic cloud
//! reindex-on-push, and if so, drive the reindex through an injected
//! `CloudReindexer` — so the trigger logic itself is fully unit-testable
//! with a mock, never touching curl/network or a real repo parse. The real
//! HTTP-backed implementation (`HttpCloudReindexer`) reuses
//! `mcp::cloud_proxy::parse_and_upload_repo_to_cloud`, the same
//! parse-repo + `/api/v1/graph/parse-result` path `auto_index_and_retry`
//! already uses for first-time indexing — this is deliberately the SAME
//! upload path, not a second one, so freshness stamping (task #62 P0-b)
//! is applied uniformly regardless of which trigger caused the upload.
//!
//! Alternatives considered (and why the daemon-driven approach won over
//! them for a first cut):
//!   - **Gitea push webhook -> Worker that enqueues a reindex.** Lower
//!     latency (event-driven, not poll-driven) and no long-lived process
//!     needed, but it requires a new public Worker route, webhook secret
//!     management, and Gitea-side webhook configuration per repo -- real
//!     infra to stand up and secure. Revisit once the daemon-driven version
//!     is proven; it's the natural next step if 60s poll latency turns out
//!     to matter.
//!   - **CI-triggered index (a Gitea Actions step on push to main).** Ties
//!     freshness to CI running, which doesn't happen for repos without a
//!     CI workflow (or when CI is red for unrelated reasons -- reindexing
//!     code content shouldn't depend on lint/test outcomes), and needs the
//!     cloud API key exposed to Action runners as a secret.
//!   - **Daemon-driven (chosen).** The daemon already polls every watched
//!     repo every 60s and already detects the new-commit transition
//!     (`RepoWatcher::poll()`); it already holds (or can load) the durable
//!     cloud API key via `config::State`. Zero new infrastructure -- it's a
//!     few dozen lines wired into an existing loop. Latency is bounded by
//!     the existing 60s poll interval, which is an acceptable tradeoff
//!     against "zero infra" for a first cut; the webhook path is the
//!     documented upgrade if that latency ever matters.

use std::collections::HashSet;

/// Repos configured for automatic cloud reindex-on-push, expressed as their
/// cloud project slug/name (matches what `parse-result` resolves `repo`
/// against). Read from `SAVANTS_CLOUD_REINDEX_REPOS` (comma-separated).
///
/// The default cloud reindex set covers the public repo only; operators can
/// the defaults used when the env var is completely unset, so the feature
/// works out of the box for the repos that motivated it. An explicitly
/// empty value (`SAVANTS_CLOUD_REINDEX_REPOS=""`) disables automatic cloud
/// reindexing entirely, distinct from "unset".
/// Repos whose new commits trigger an automatic cloud reindex.
///
/// 2026-10-27: `savants` was added after the graph went 58 commits stale on
/// its OWN repository and the first useful thing it did was tell me not to
/// trust it. The decision layer below was correct and well tested -- it was
/// never asked about this repo, because this repo was not on the list. A
/// mechanism that works perfectly on repos nobody is editing is not a
/// mechanism.
pub const DEFAULT_CLOUD_REINDEX_REPOS: &[&str] = &["savants"];

/// Parse the `SAVANTS_CLOUD_REINDEX_REPOS` env var value into the set of
/// repo names that should get an automatic cloud reindex when the daemon
/// detects new commits on them. `None` (env var unset) yields the defaults;
/// `Some("")` (env var set but empty) yields an empty set (fully disabled);
/// otherwise splits on commas, trims whitespace, and drops empty entries.
pub fn parse_cloud_reindex_repos(env_value: Option<&str>) -> HashSet<String> {
    match env_value {
        None => DEFAULT_CLOUD_REINDEX_REPOS.iter().map(|s| s.to_string()).collect(),
        Some(v) => v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
    }
}

/// What happened when the daemon offered a repo's new commits to the cloud
/// freshness trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReindexTrigger {
    /// This repo isn't in the configured set -- no cloud call was made.
    NotConfigured,
    /// The cloud reindex ran and the cloud's `indexed_sha` now reflects
    /// this SHA (assuming `parse-result` recorded it -- see P0-b).
    Succeeded { sha: String },
    /// The cloud reindex was attempted (this repo IS configured) but
    /// failed -- surfaced, never swallowed.
    Failed { error: String },
}

/// Abstraction over "actually push this repo's current state to the cloud
/// graph", so `on_new_commits` (the decision logic below) can be tested
/// with a mock that never touches curl, a real repo parse, or the network.
/// `HttpCloudReindexer` (below) is the production implementation.
pub trait CloudReindexer {
    fn reindex(&self, repo_path: &str, repo_name: &str, sha: &str) -> Result<(), String>;
}

/// Called by the daemon's repo-watch loop after `RepoWatcher::poll()`
/// reports new commits landed (repo pulled to `new_sha`). Only acts on
/// repos present in `configured_repos` -- everything else is a deliberate
/// no-op (this function must never surprise-reindex a repo nobody opted
/// in for cloud sync).
pub fn on_new_commits(
    reindexer: &dyn CloudReindexer,
    configured_repos: &HashSet<String>,
    repo_path: &str,
    repo_name: &str,
    new_sha: &str,
) -> ReindexTrigger {
    if !configured_repos.contains(repo_name) {
        return ReindexTrigger::NotConfigured;
    }
    match reindexer.reindex(repo_path, repo_name, new_sha) {
        Ok(()) => ReindexTrigger::Succeeded { sha: new_sha.to_string() },
        Err(e) => ReindexTrigger::Failed { error: e },
    }
}

/// Production `CloudReindexer`: reuses the exact same parse + upload path
/// `auto_index_and_retry` uses for first-time indexing
/// (`parse_and_upload_repo_to_cloud`), so a daemon-triggered reindex and an
/// MCP-triggered first-index are indistinguishable to the cloud API and
/// both stamp `indexed_sha`/`indexed_at` (P0-b) uniformly.
///
/// Deliberately NOT exercised by unit tests -- it does a real repo parse
/// and a real HTTP call, which is exactly what ENGINEERING-STANDARDS.md §1
/// bans from a mocked test ("NO test may hit api.savants.cloud for real").
/// `on_new_commits` above is the tested decision layer; this is the
/// production glue behind the `CloudReindexer` trait it depends on.
pub struct HttpCloudReindexer<'a> {
    pub cloud_url: &'a str,
    pub api_key: &'a str,
}

impl<'a> CloudReindexer for HttpCloudReindexer<'a> {
    fn reindex(&self, repo_path: &str, repo_name: &str, sha: &str) -> Result<(), String> {
        crate::mcp::cloud_proxy::parse_and_upload_repo_to_cloud(
            self.cloud_url,
            self.api_key,
            repo_path,
            repo_name,
            Some(sha),
        )
        .map(|_stats| ())
    }
}

#[cfg(test)]
mod tests {
    //! Task #62 P0-a (cloud auto-reindex-on-push). TDD: these tests were
    //! written and run RED against a stub `parse_cloud_reindex_repos` (that
    //! ignored its argument and always returned an empty set) and a stub
    //! `on_new_commits` (that always returned `NotConfigured`) before the
    //! real logic above was written -- see the task's final report for the
    //! literal red-run transcript.
    use super::*;
    use std::cell::RefCell;

    // ── parse_cloud_reindex_repos ──────────────────────────────────────

    #[test]
    fn unset_env_defaults_cover_savants() {
        let repos = parse_cloud_reindex_repos(None);
        // `savants` joined the defaults on 2026-10-27: this logic was fully
        // correct and fully untested ON THE REPO WE EDIT, which let the cloud
        // graph fall 58 commits behind while every test here passed.
        assert!(
            repos.contains("savants"),
            "our own repo must be covered by default: {:?}",
            repos
        );
        assert_eq!(
            repos,
            ["savants".to_string()].into_iter().collect(),
            "the public default must not name private sibling repos"
        );
    }

    #[test]
    fn explicit_env_value_overrides_the_defaults() {
        let repos = parse_cloud_reindex_repos(Some("savants,axeon-agent"));
        assert_eq!(repos.len(), 2);
        assert!(repos.contains("savants"));
        assert!(repos.contains("axeon-agent"));
        assert!(!repos.contains("repo-a"), "explicit config replaces defaults, doesn't add to them");
    }

    #[test]
    fn explicit_env_value_trims_whitespace_and_drops_empty_entries() {
        let repos = parse_cloud_reindex_repos(Some(" repo-a , , repo-b ,"));
        assert_eq!(repos.len(), 2, "got: {:?}", repos);
        assert!(repos.contains("repo-a"));
        assert!(repos.contains("repo-b"));
    }

    #[test]
    fn explicitly_empty_env_value_disables_all_repos() {
        let repos = parse_cloud_reindex_repos(Some(""));
        assert!(repos.is_empty(), "an explicit empty value must opt out entirely, got: {:?}", repos);
    }

    // ── on_new_commits ──────────────────────────────────────────────────

    /// Records every call it receives and returns a configured result,
    /// so tests can assert both the returned `ReindexTrigger` AND that the
    /// reindexer was (or wasn't) actually invoked -- "the cloud reindex is
    /// triggered" is a claim about a call happening, not just a return
    /// value, so both must be checked.
    struct MockReindexer {
        result: Result<(), String>,
        calls: RefCell<Vec<(String, String, String)>>,
    }

    impl MockReindexer {
        fn new(result: Result<(), String>) -> Self {
            Self { result, calls: RefCell::new(vec![]) }
        }
    }

    impl CloudReindexer for MockReindexer {
        fn reindex(&self, repo_path: &str, repo_name: &str, sha: &str) -> Result<(), String> {
            self.calls.borrow_mut().push((repo_path.to_string(), repo_name.to_string(), sha.to_string()));
            self.result.clone()
        }
    }

    #[test]
    fn unconfigured_repo_is_a_pure_noop_the_reindexer_is_never_called() {
        let mock = MockReindexer::new(Ok(()));
        let configured: HashSet<String> = ["repo-a".to_string()].into_iter().collect();

        let outcome = on_new_commits(&mock, &configured, "/home/user/git/other/some-repo", "some-repo", "deadbeef");

        assert_eq!(outcome, ReindexTrigger::NotConfigured);
        assert_eq!(mock.calls.borrow().len(), 0, "must not call the reindexer for a repo nobody opted in");
    }

    #[test]
    fn configured_repo_with_new_commits_triggers_a_reindex_and_records_the_new_sha() {
        let mock = MockReindexer::new(Ok(()));
        let configured: HashSet<String> = ["repo-a".to_string(), "repo-b".to_string()].into_iter().collect();

        let outcome = on_new_commits(&mock, &configured, "/home/user/src/repo-a", "repo-a", "cafef00d");

        // This is the "after a simulated new-commit, the cloud reindex is
        // triggered and indexed_sha updates" assertion the task calls for:
        // the recovered outcome carries the new SHA forward, not just a
        // bool that "something happened".
        assert_eq!(outcome, ReindexTrigger::Succeeded { sha: "cafef00d".to_string() });

        let calls = mock.calls.borrow();
        assert_eq!(calls.len(), 1, "exactly one reindex call for one new-commit event");
        assert_eq!(calls[0], (
            "/home/user/src/repo-a".to_string(),
            "repo-a".to_string(),
            "cafef00d".to_string(),
        ));
    }

    #[test]
    fn reindex_failure_is_surfaced_not_swallowed() {
        let mock = MockReindexer::new(Err("HTTP 500 from https://api.savants.cloud/api/v1/graph/parse-result".to_string()));
        let configured: HashSet<String> = ["repo-a".to_string()].into_iter().collect();

        let outcome = on_new_commits(&mock, &configured, "/repo/repo-a", "repo-a", "beefcafe");

        match outcome {
            ReindexTrigger::Failed { error } => {
                assert!(error.contains("500"), "failure detail must survive, not get squashed: {error}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn different_repos_are_independently_configured() {
        let mock_a = MockReindexer::new(Ok(()));
        let mock_b = MockReindexer::new(Ok(()));
        let configured: HashSet<String> = ["repo-a".to_string()].into_iter().collect();

        let outcome_a = on_new_commits(&mock_a, &configured, "/repo/repo-a", "repo-a", "sha1");
        let outcome_b = on_new_commits(&mock_b, &configured, "/repo/repo-b", "repo-b", "sha2");

        assert!(matches!(outcome_a, ReindexTrigger::Succeeded { .. }));
        assert_eq!(outcome_b, ReindexTrigger::NotConfigured);
    }
}
