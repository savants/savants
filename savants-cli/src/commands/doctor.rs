//! `savants doctor` — check the things that break silently.
//!
//! Row 1 of docs/measurements/GOAL-operability.md. Every failure it checks
//! happened on production on 2026-10-28, and each was individually detectable
//! before it broke a session. I found all four by hand, in sequence, after
//! the fact:
//!
//! | What the operator saw | The actual cause |
//! |---|---|
//! | "Connection refused — a firewall or proxy may be blocking it" | `.mcp.json` pointed the MCP server at a graph port with nothing listening |
//! | `unrecognized subcommand 'statusline'` | `settings.json` named a command the installed build does not have |
//! | `Context: not connected` | a pidfile naming a long-dead process |
//! | `router.json parse error` | config written by an older schema |
//!
//! The first error names the network; the cause was a config file. That gap
//! is the reason this exists: **a tool that cannot diagnose itself makes its
//! operator the diagnostic.**
//!
//! Every check names its own remedy, because a diagnosis the reader cannot
//! act on is just a different error message.

use std::path::{Path, PathBuf};

/// One finding. `remedy` is mandatory: a check that cannot say what to do
/// about its own failure is not finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub check: String,
    pub ok: bool,
    pub detail: String,
    pub remedy: String,
}

impl Finding {
    fn pass(check: &str, detail: impl Into<String>) -> Self {
        Self { check: check.into(), ok: true, detail: detail.into(), remedy: String::new() }
    }
    fn fail(check: &str, detail: impl Into<String>, remedy: impl Into<String>) -> Self {
        Self { check: check.into(), ok: false, detail: detail.into(), remedy: remedy.into() }
    }
}


/// What the newest session looks like, for the compaction-risk check.
#[derive(Debug, Clone)]
pub struct SessionShape {
    /// Transcript path, for the message.
    pub path: PathBuf,
    /// `modelId` from the newest model-identity attachment.
    pub model: Option<String>,
    /// `context_window.context_window_size` the CLIENT reported, if seen.
    pub window: Option<u64>,
    /// Tool-schema bytes from the newest `prompt_snapshot`, if seen.
    pub tool_bytes: Option<u64>,
}
/// What the host looks like, so every check below is a pure function of it.
///
/// Injected rather than read inside each check: the 2026-10-28 replay harness
/// ran against this repo's own dirty tree and its predicate was true by
/// construction for all 4,954 turns, which measured the harness instead of
/// the hook. A checker that reads global state cannot be tested without
/// becoming that.
pub struct HostFacts {
    /// `.mcp.json` contents, by path.
    pub mcp_files: Vec<(PathBuf, String)>,
    /// Claude Code settings files that exist, by path.
    pub settings_files: Vec<(PathBuf, String)>,
    /// `~/.savants/savants.pid` contents, if present.
    pub pidfile: Option<(PathBuf, String)>,
    /// `~/.savants/router.json` contents, if present.
    pub router_json: Option<(PathBuf, String)>,
    /// Is this TCP port accepting connections on localhost?
    pub port_open: fn(u16) -> bool,
    /// Is this pid alive?
    pub pid_alive: fn(u32) -> bool,
    /// Does this argv resolve as a runnable subcommand of the installed binary?
    pub command_resolves: fn(&str) -> bool,
    /// The edition THIS process was compiled as: "ee" or "oss".
    pub running_edition: &'static str,
    /// Every *other* savants binary this host will actually run, as
    /// (path, its `--version` line).
    ///
    /// Candidates come from the commands `settings.json` and the hooks name,
    /// plus PATH -- not PATH alone. The first version of this probed only
    /// PATH, and on this machine `savants` is not on PATH at all, so it found
    /// nothing while `settings.json` was pointing at
    /// `~/.savants/bin/savants` reporting a DIFFERENT edition. It missed a
    /// real finding of exactly the production shape. The binary worth checking is
    /// the one a config will invoke.
    ///
    /// The current exe is excluded: one build is not a mismatch.
    pub other_binaries: Vec<(PathBuf, String)>,
    /// `~/.claude.json` contents, if present.
    ///
    /// A SECOND model-selection store, separate from settings.json. The first
    /// fix for the 2026-11-09 incident cleared `env.ANTHROPIC_MODEL` and the
    /// picker still showed `claude-savants-opus` selected, because the
    /// per-workspace selection lives at `clientDataCacheSlots.<slot>.model`
    /// here. Clearing one store and declaring the pin gone is the same
    /// one-of-N error that produced the incident.
    pub claude_json: Option<(PathBuf, String)>,
    /// The newest session's (model id, declared context window, tool-payload
    /// tokens), read from its transcript. `None` when no transcript is found
    /// or it carries none of these -- UNKNOWN, never a zero.
    ///
    /// 2026-11-09, production: a 102-day session compacted every four minutes for
    /// hours. The mechanism, established from the client's OWN payload after
    /// an adversarial audit refuted two earlier theories of mine:
    ///
    ///   - `auto_mode` engaged at 08:30:42 and re-selected plain
    ///     `claude-opus-5` (23 model flips in two months; this was the ONLY
    ///     one with auto_mode in the same second).
    ///   - Claude Code treats that id as a 200k window
    ///     (`context_window_size: 200000`, from its statusline stdin).
    ///   - 117,380 of the 172,149 input tokens were TOOL SCHEMAS, re-sent in
    ///     full on every request and immune to compaction.
    ///
    /// So compaction could not win: it sheds conversation, and the floor came
    /// straight back. The pairing -- a small window against a large
    /// irreducible floor -- is what is detectable, and it is what this fact
    /// exists to expose.
    pub active_sessions: Vec<SessionShape>,
    /// Model ids the running router advertises on `/v1/models`.
    ///
    /// `None` means the router did not answer, which is UNKNOWN, not empty:
    /// treating a silent router as "serves nothing" would turn every pinned
    /// model into a false failure. Injected rather than fetched inside the
    /// check so `diagnose` stays a pure function of these facts.
    pub advertised_models: Option<Vec<String>>,
}

/// CHECK 6: a pinned `ANTHROPIC_MODEL` must be a model this router serves.
///
/// The production outage, 2026-11-09. `settings.json` pinned
/// `ANTHROPIC_MODEL=claude-savants-opus`, an id the router never advertises:
/// `/v1/models` serves `alias_for()` (an opaque hex id), while
/// `claude-savants-opus` comes from `tier_label()`, which `meter.rs` documents
/// as display-only. With no `providers[]` in router.json the defaults apply,
/// none of whose model ids contain "opus", so `matches_model()` could never
/// resolve it. 88 consecutive requests 404'd upstream and the customer saw
/// "all 2 configured backend(s) failed" -- which reads as an outage, so the
/// operator restarts routers and checks credentials while the cause is one
/// line of their own config.
///
/// Checks the pin against the router's OWN advertised ids rather than a
/// hardcoded list, so it stays correct as the catalog changes. When the router
/// is not running there is nothing to compare against: that is reported as
/// unknown, not as a pass -- absence is not negation.
pub fn check_pinned_model(f: &HostFacts, advertised: Option<&[String]>) -> Vec<Finding> {
    let mut out = Vec::new();
    for (path, body) in &f.settings_files {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
            continue; // malformed settings is check_settings_commands' business
        };
        // THREE stores can pin a model, and this check knew only one for a
        // day. 2026-11-09, in order of discovery:
        //   1. settings.json  env.ANTHROPIC_MODEL
        //   2. ~/.claude.json clientDataCacheSlots.<slot>.model
        //   3. settings.json  top-level "model"        <- re-pinned itself
        //      after 1 and 2 were cleared, and the session broke again.
        // Checking a subset and declaring the pin gone is the one-of-N error
        // that produced the incident in the first place.
        let Some(pin) = v
            .get("env")
            .and_then(|e| e.get("ANTHROPIC_MODEL"))
            .and_then(|m| m.as_str())
            .or_else(|| v.get("model").and_then(|m| m.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue; // no pin is the healthy default: discovery picks
        };
        // Only savants-branded ids are ours to judge. A real Claude id
        // ("opus[1m]", "claude-sonnet-5") is resolved by Anthropic, not by
        // this router, and flagging one would cry wolf on every machine that
        // simply sets a default model. Same rule the slot check uses.
        // Case-insensitive: the id is compared case-insensitively below, so
        // the prefix gate must be too, or an uppercase pin skips the check.
        if !pin.to_ascii_lowercase().starts_with("claude-savants-") {
            continue;
        }

        let where_ = path.display();
        match advertised {
            None => out.push(Finding::fail(
                "pinned-model-unverified",
                format!(
                    "{where_} pins ANTHROPIC_MODEL={pin}, but the router is not \
                     answering so the pin could not be checked"
                ),
                "Start the router (`savants router enable --yes`) and re-run \
                 `savants doctor` to verify the pin resolves."
                    .to_string(),
            )),
            Some(ids) if ids.iter().any(|i| i.eq_ignore_ascii_case(pin)) => {
                out.push(Finding::pass(
                    "pinned-model-resolves",
                    format!("{pin} is served by this router"),
                ));
            }
            Some(ids) => out.push(Finding::fail(
                "pinned-model-resolves",
                format!(
                    "{where_} pins ANTHROPIC_MODEL={pin}, which this router does \
                     not serve. Every request will fail. Served: [{}]",
                    if ids.is_empty() {
                        "none".to_string()
                    } else {
                        ids.join(", ")
                    }
                ),
                format!(
                    "Remove ANTHROPIC_MODEL from {where_} to let gateway \
                     discovery pick, or set it to one of the ids above \
                     (`savants models list`)."
                ),
            )),
        }
    }
    out.extend(check_workspace_model_slots(f, advertised));
    out
}

/// CHECK 1: every port an `.mcp.json` points at is listening.
///
/// The production failure. `SAVANTS_PORT=16379` with nothing bound produced
/// "Connection refused — a firewall or proxy may be blocking it" on every
/// API call, which names the network and not the config.
pub fn check_mcp_ports(f: &HostFacts) -> Vec<Finding> {
    let mut out = vec![];
    for (path, text) in &f.mcp_files {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
            out.push(Finding::fail(
                "mcp-config-parses",
                format!("{}: not valid JSON", path.display()),
                "fix the JSON; Claude Code ignores the whole file otherwise",
            ));
            continue;
        };
        let Some(servers) = v.get("mcpServers").and_then(|s| s.as_object()) else {
            continue;
        };
        for (name, cfg) in servers {
            let Some(env) = cfg.get("env").and_then(|e| e.as_object()) else { continue };
            // This check probes 127.0.0.1, so it is only meaningful for a
            // server that is OURS and LOCAL. 2026-10-29, found by adversarial
            // review: it fired on any `*_PORT` in any MCP server, so a
            // `my-smtp-tool` with `SMTP_HOST=smtp.example.com, SMTP_PORT=587`
            // produced a FAIL telling the user to remove SMTP_PORT "if it
            // runs in cloud mode" — a savants remedy for someone else's
            // server, on a host we never contacted.
            //
            // This module's own comment says "a checker whose false positive
            // suggests the wrong remedy is worse than no checker". That was
            // exactly what it did.
            //
            // Two conditions now: the env key must be one WE define, and the
            // server must not name a remote host — a `*_HOST` pointing
            // anywhere but loopback means the port was never ours to probe.
            let names_remote_host = env.iter().any(|(k, v)| {
                k.ends_with("_HOST")
                    && v.as_str().is_some_and(|h| {
                        let h = h.trim();
                        !h.is_empty()
                            && h != "localhost"
                            && h != "127.0.0.1"
                            && h != "::1"
                            && h != "0.0.0.0"
                    })
            });
            if names_remote_host {
                continue;
            }
            for (key, val) in env {
                // Keys savants itself sets. A bare `*_PORT` suffix matched
                // every tool's unrelated config.
                const OURS: &[&str] = &[
                    "SAVANTS_PORT", "SAVANTS_GRAPH_PORT", "SAVANTS_REDIS_PORT",
                    "FALKORDB_PORT",
                ];
                if !OURS.contains(&key.as_str()) {
                    continue;
                }
                let Some(port) = val.as_str().and_then(|s| s.parse::<u16>().ok()) else {
                    continue;
                };
                if (f.port_open)(port) {
                    out.push(Finding::pass(
                        "mcp-port-listening",
                        format!("{} {}={} is listening", name, key, port),
                    ));
                } else {
                    out.push(Finding::fail(
                        "mcp-port-listening",
                        format!(
                            "{}: server {:?} sets {}={} and nothing is listening there",
                            path.display(), name, key, port
                        ),
                        format!(
                            "remove {} from that server's env if it runs in cloud mode \
                             (the default), or start the service it expects. A dead port \
                             here surfaces as \"Connection refused\" and reads as a \
                             network fault.",
                            key
                        ),
                    ));
                }
            }
        }
    }
    out
}

/// CHECK 2: every command named in settings resolves on THIS build.
///
/// `settings.json` called `savants router statusline`, which the OSS build
/// does not have — `statusline` is behind `--features router-ee`. The version
/// string is identical either way, so `--version` proved nothing.
pub fn check_settings_commands(f: &HostFacts) -> Vec<Finding> {
    let mut out = vec![];
    for (path, text) in &f.settings_files {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
            out.push(Finding::fail(
                "settings-parses",
                format!("{}: not valid JSON", path.display()),
                "fix the JSON; Claude Code falls back to defaults otherwise",
            ));
            continue;
        };
        let mut cmds: Vec<String> = vec![];
        if let Some(c) = v.pointer("/statusLine/command").and_then(|c| c.as_str()) {
            cmds.push(c.to_string());
        }
        for (_, entries) in v.get("hooks").and_then(|h| h.as_object()).into_iter().flatten() {
            for e in entries.as_array().into_iter().flatten() {
                for h in e.get("hooks").and_then(|h| h.as_array()).into_iter().flatten() {
                    let cmd = h.get("command").and_then(|c| c.as_str()).unwrap_or("");
                    let args: Vec<&str> = h
                        .get("args")
                        .and_then(|a| a.as_array())
                        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                        .unwrap_or_default();
                    if !cmd.is_empty() {
                        cmds.push(format!("{} {}", cmd, args.join(" ")).trim().to_string());
                    }
                }
            }
        }
        for cmd in cmds {
            // Only OUR OWN BINARY is checkable. A python3 hook or a shell
            // script is someone else's contract, and guessing at it produces
            // false alarms.
            //
            // The first version matched `cmd.contains("savants")`, which hit
            // any path containing the repo name -- it flagged
            // `"$CLAUDE_PROJECT_DIR"/.claude/hooks/detect-missed-savants.sh`
            // as a missing subcommand and offered to rebuild with
            // --features router-ee. A checker whose false positive suggests
            // the wrong remedy is worse than no checker.
            //
            // The test is on the EXECUTABLE's filename, and on there being a
            // subcommand after it to resolve.
            let parts: Vec<&str> = cmd.split_whitespace().collect();
            let is_ours = parts
                .first()
                .map(|p| {
                    let base = p.trim_matches('"').rsplit('/').next().unwrap_or(p);
                    base == "savants" || base == "savants.exe"
                })
                .unwrap_or(false);
            if !is_ours || parts.len() < 2 {
                continue;
            }
            if (f.command_resolves)(&cmd) {
                out.push(Finding::pass("settings-command-resolves", cmd));
            } else {
                out.push(Finding::fail(
                    "settings-command-resolves",
                    format!("{}: {:?} does not resolve on this build", path.display(), cmd),
                    "the installed binary lacks that subcommand. If it is an EE \
                     command (statusline), rebuild with `cargo build --release \
                     --features router-ee` — the version string is identical \
                     either way, so `--version` cannot tell you.",
                ));
            }
        }
    }
    out
}

/// CHECK 3: no pidfile names a dead process.
///
/// A pidfile pointing at a dead pid made `savants status` report
/// "Context: not connected" on a working machine, which sent me looking for
/// a graph server that was never meant to be running.
pub fn check_pidfile(f: &HostFacts) -> Vec<Finding> {
    let Some((path, text)) = &f.pidfile else {
        return vec![Finding::pass("pidfile-live", "no pidfile (nothing claimed)")];
    };
    let Ok(pid) = text.trim().parse::<u32>() else {
        return vec![Finding::fail(
            "pidfile-live",
            format!("{}: {:?} is not a pid", path.display(), text.trim()),
            "remove the file; a malformed pidfile is indistinguishable from a \
             stale one to every reader",
        )];
    };
    if (f.pid_alive)(pid) {
        vec![Finding::pass("pidfile-live", format!("pid {} is alive", pid))]
    } else {
        vec![Finding::fail(
            "pidfile-live",
            format!("{} names pid {}, which is not running", path.display(), pid),
            format!("mv {} {}.stale — a stale pidfile makes status report \
                     'not connected' on a healthy host", path.display(), path.display()),
        )]
    }
}

/// CHECK 4: `router.json` parses against THIS binary's schema.
///
/// production's was the pre-2.23 `providers`/`routing_modes` shape; the current
/// parser wants `backends`/`config_version`. The error named a missing field
/// and nothing else — no mention that the schema had changed, or that 18 of
/// its 20 providers have no representation in the new one.
pub fn check_router_config(f: &HostFacts) -> Vec<Finding> {
    let Some((path, text)) = &f.router_json else {
        return vec![Finding::pass("router-config-parses", "no router.json (router unused)")];
    };
    match serde_json::from_str::<serde_json::Value>(text) {
        Err(e) => vec![Finding::fail(
            "router-config-parses",
            format!("{}: not valid JSON: {}", path.display(), e),
            "fix the JSON or move the file aside",
        )],
        Ok(v) => {
            if v.get("config_version").is_some() && v.get("backends").is_some() {
                vec![Finding::pass("router-config-parses", "current schema")]
            } else {
                let n = v.get("providers").and_then(|p| p.as_array()).map(|a| a.len());
                vec![Finding::fail(
                    "router-config-parses",
                    format!(
                        "{}: pre-2.23 schema{}",
                        path.display(),
                        n.map(|n| format!(" ({} providers)", n)).unwrap_or_default()
                    ),
                    "this build wants `config_version` + `backends`. Third-party \
                     `base_url` providers have NO representation in the current \
                     schema (BYO was removed 2026-10-23), so a migration would \
                     silently drop them — move the file aside instead and keep it.",
                )]
            }
        }
    }
}

/// CHECK 5: the binary on PATH is the same edition as this one.
///
/// Row 2 of GOAL-operability. On 2026-10-28 I built without
/// `--features router-ee`, installed it over production's EE install, checked
/// `--version`, saw `savants 2.23.22` matching what was there before, and
/// called the install verified. It was not: `router statusline` is gated at
/// `main.rs:733` and had silently stopped existing, so Claude Code's
/// statusline went blank and I then misdiagnosed it as a `router.json` schema
/// problem.
///
/// `--version` now prints `2.23.22+ee` or `2.23.22+oss`, which makes the
/// mismatch visible by eye. This check makes it visible without an eye.
///
/// Two installs being different editions is NOT automatically wrong -- a dev
/// tree is routinely OSS while the installed copy is EE. What is wrong is an
/// OSS binary serving a config that names an EE-only command, and
/// `check_settings_commands` already catches that. So the finding here is
/// scoped to what it can prove: the editions differ, and that is the first
/// thing to look at when an EE command vanished.
pub fn check_edition_match(f: &HostFacts) -> Vec<Finding> {
    let mut out = vec![];
    for (path, version_line) in &f.other_binaries {
        match edition_of(version_line) {
            Some(e) if e == f.running_edition => out.push(Finding::pass(
                "edition-match",
                format!("{} is {}, same as this build", path.display(), e),
            )),
            Some(e) => out.push(Finding::fail(
                "edition-match",
                format!(
                    "{} is {} ({}), this build is {}",
                    path.display(),
                    e,
                    version_line.trim(),
                    f.running_edition
                ),
                "if an EE-only command (router statusline) stopped resolving, \
                 this is why. Rebuild and reinstall with `cargo build \
                 --release --features router-ee`. If the difference is \
                 deliberate, nothing is broken.",
            )),
            None => out.push(Finding::fail(
                // Pre-2.23.23 binaries print bare semver with no edition at
                // all. That is exactly the version string that hid the production
                // mistake -- `savants 2.23.22` from both an OSS and an EE
                // build -- so name it rather than passing it in silence.
                "edition-visible",
                format!(
                    "{} reports {:?}, which carries no edition",
                    path.display(),
                    version_line.trim()
                ),
                "that build predates the edition tag, so its version string \
                 cannot tell an OSS build from an EE one -- which is how an \
                 OSS binary got installed over an EE one on production. Reinstall \
                 from a build of 2.23.23 or later.",
            )),
        }
    }
    out
}

/// Pull the `+ee` / `+oss` suffix out of a version string.
///
/// Accepts the whole `savants 2.23.22+ee` line as printed, not just the
/// version, because that is what the installed binary actually emits.
fn edition_of(version_line: &str) -> Option<&str> {
    let tail = version_line.rsplit('+').next()?;
    if tail == version_line {
        return None; // no '+' at all
    }
    let tail = tail.trim();
    // Guard against a build-metadata suffix that is not ours, e.g. the
    // `+build.7` a release pipeline might append. Only our two values count;
    // anything else reads as "no edition information", which is the honest
    // answer rather than a confident wrong one.
    if tail == "ee" || tail == "oss" {
        Some(tail)
    } else {
        None
    }
}



/// CHECK 7: a small context window against a large irreducible tool floor.
///
/// The production compaction loop, 2026-11-09. Established from the client's own
/// payload, after an adversarial audit refuted two earlier explanations of
/// mine (a missing `context_window` on /v1/models, and the router rejecting
/// Claude Code's `[1m]` suffix -- both real defects, neither the cause):
///
///   auto_mode re-selected plain `claude-opus-5` at 08:30:42
///   -> Claude Code assumes a 200,000-token window for that id
///   -> 117,380 of 172,149 input tokens were TOOL SCHEMAS
///   -> 86% full on arrival, so it compacted
///   -> compaction sheds CONVERSATION only, so the floor returned at once
///   -> compacted again at 13:03, 13:07, 13:11 ... for hours
///
/// Neither half is a fault alone: a 200k window is fine with a small tool
/// payload, and a 117k payload is fine in a 1M window. The PAIRING is the
/// defect, and it is arithmetic rather than opinion -- when the floor exceeds
/// the auto-compact threshold, no amount of compaction can get below it.
///
/// Claude Code's auto-compact fires near 92% of the window. A floor above
/// that is a guaranteed loop; a floor above 50% is a session with no room to
/// work. Both are reported, with their numbers, because the operator cannot
/// act on "context pressure" but can act on "80k of tools in a 200k window".
pub fn check_compaction_headroom(f: &HostFacts) -> Vec<Finding> {
    // EVERY recently-active session, not just the newest.
    //
    // 2026-11-11: this examined only the single newest transcript across all
    // projects, and reported "ok, 11%" while TWO other sessions sat at 64% and
    // 67% of a 200k window -- the exact shape it exists to catch. The owner
    // asked about one of them by name and the check had never looked at it.
    // "Which session is newest" is not "which session is at risk".
    f.active_sessions
        .iter()
        .flat_map(|sess| one_session_headroom(sess))
        .collect()
}

/// Headroom for ONE session. Split out so the caller can fan over all of them.
fn one_session_headroom(sess: &SessionShape) -> Vec<Finding> {
    // Both halves are required. A window with no measured floor, or a floor
    // with no known window, is UNKNOWN -- absence is not safety.
    let (Some(window), Some(tool_bytes)) = (sess.window, sess.tool_bytes) else {
        return Vec::new();
    };
    if window == 0 {
        return Vec::new();
    }
    // Bytes per token, MEASURED rather than assumed.
    //
    // production, 2026-11-09: a 427,600-byte tool payload arrived as 117,380
    // cache-read tokens, so 3.64 bytes/token on real JSON schemas. A first
    // version used 4, which put the same payload at 53% instead of the actual
    // 58% -- below the threshold, so the check could not fire on the very
    // incident it was written for. Stored as hundredths to keep it integer.
    const BYTES_PER_TOKEN_X100: u64 = 364;
    let floor_tokens = tool_bytes.saturating_mul(100) / BYTES_PER_TOKEN_X100;
    let pct = floor_tokens.saturating_mul(100) / window;
    let where_ = sess.path.display();
    let model = sess.model.as_deref().unwrap_or("unknown");

    // Thresholds from a MEASURED trigger, 2026-11-10.
    //
    // Read from 14 `compact_boundary` records in production's own transcript -- the
    // `preTokens` each auto-compaction fired at, against its 200,000-token
    // window:
    //
    //     172,540 = 86.3%   <- earliest observed trigger
    //     ...
    //     184,453 = 92.2%   <- latest
    //     n=10, mean 88.6%
    //
    // So auto-compact fires anywhere from ~86%, not at a fixed 92%. An earlier
    // version of this check assumed 92% and compared the FLOOR against it,
    // which could never fire: 92% of 200k is ~718KB of schemas. The real floor
    // was 117,380 tokens (58%), and compaction triggered at 86% because
    // CONVERSATION sat on top of it.
    //
    // The question is therefore "how much room is left between the floor and
    // the EARLIEST trigger", not "does the floor exceed the trigger". At 55%
    // of the window the floor leaves ~31 points of working room before the
    // 86.3% line -- and every compact lands straight back near it, which is
    // the loop observed at 13:03/13:07/13:11, every four minutes for hours.
    const EARLIEST_OBSERVED_TRIGGER_PCT: u64 = 86;
    let _ = EARLIEST_OBSERVED_TRIGGER_PCT; // documents the 55 below
    if pct >= 55 {
        return vec![Finding::fail(
            "compaction-headroom",
            format!(
                "{where_}: ~{floor_tokens} tokens of tool schemas ({}KB) in a \
                 {window}-token window on '{model}' -- {pct}% of the window \
                 before a single message. Auto-compact was measured firing \
                 from 86% of the window, and compaction cannot shed tool \
                 schemas, so this session will compact repeatedly and make \
                 no progress.",
                tool_bytes / 1024
            ),
            "Switch the session to a 1M-window model (append `[1m]` to the \
             model name), or disable MCP servers this project does not call \
             (`/mcp`). Clearing the conversation will NOT help: the floor is \
             re-sent on every request."
                .to_string(),
        )];
    }
    if pct >= 30 {
        return vec![Finding::fail(
            "compaction-headroom",
            format!(
                "{where_}: ~{floor_tokens} tokens of tool schemas ({}KB) in a \
                 {window}-token window on '{model}' -- {pct}% of the window is \
                 gone before any conversation.",
                tool_bytes / 1024
            ),
            "Workable but tight. A 1M-window model (`[1m]`) or fewer MCP \
             servers would give the session room."
                .to_string(),
        )];
    }
    vec![Finding::pass(
        "compaction-headroom",
        format!("~{floor_tokens} tool tokens in a {window}-token window ({pct}%)"),
    )]
}

/// The per-workspace model selections in `~/.claude.json`.
///
/// Only `claude-savants-*` ids are ours to judge: a real Claude id is resolved
/// by Anthropic, not by this router, so flagging one would be a false failure.
fn check_workspace_model_slots(f: &HostFacts, advertised: Option<&[String]>) -> Vec<Finding> {
    let Some((path, body)) = &f.claude_json else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(slots) = v.get("clientDataCacheSlots").and_then(|s| s.as_object()) else {
        return Vec::new();
    };
    let Some(served) = advertised else {
        return Vec::new(); // unknown: the pinned-model check already reports that
    };

    let stale: Vec<String> = slots
        .iter()
        .filter_map(|(slot, cfg)| {
            let m = cfg.get("model")?.as_str()?;
            let ours = m.starts_with("claude-savants-");
            let known = served.iter().any(|s| s.eq_ignore_ascii_case(m));
            (ours && !known).then(|| format!("{m} (slot {slot})"))
        })
        .collect();

    if stale.is_empty() {
        return Vec::new();
    }
    vec![Finding::fail(
        "workspace-model-slot-stale",
        format!(
            "{} selects a model this router does not serve: {}",
            path.display(),
            stale.join(", ")
        ),
        "Pick a served model in Claude Code's model picker, or clear the `model` \
         field on those clientDataCacheSlots entries. Clearing ANTHROPIC_MODEL in \
         settings.json does NOT clear these."
            .to_string(),
    )]
}


/// The newest Claude Code session's shape, for the headroom check.
///
/// Streams the transcript's TAIL. These files reach 600MB+ on a long session
/// (production's was 642MB), and `doctor` must not read one into memory -- the same
/// reasoning as `ctx_segment` in commands/router.rs, which learned it at
/// 147MB and 150ms per keystroke. A seek to the last few MB finds the newest
/// `prompt_snapshot` and model attachment in every real case; if it does not,
/// the fields stay `None` and the check reports nothing rather than guessing.
fn recent_session_shapes() -> Vec<SessionShape> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let projects = home.join(".claude").join("projects");
    let Ok(dirs_iter) = std::fs::read_dir(&projects) else {
        return Vec::new();
    };
    // One session per project: the newest. A project's older transcripts are
    // history, and a resume lands on the newest -- which is what `claude -c`
    // does. Bounded so a machine with many projects cannot make `doctor` slow.
    let mut newest_per_project: Vec<PathBuf> = Vec::new();
    for proj in dirs_iter.flatten() {
        let Ok(entries) = std::fs::read_dir(proj.path()) else {
            continue;
        };
        let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().is_some_and(|x| x == "jsonl") {
                if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                    if best.as_ref().is_none_or(|(bm, _)| m > *bm) {
                        best = Some((m, path));
                    }
                }
            }
        }
        if let Some((_, p)) = best {
            newest_per_project.push(p);
        }
    }
    newest_per_project
        .iter()
        .take(24)
        .filter_map(|p| shape_of(p))
        .collect()
}

/// The shape of one transcript, or `None` when it yields neither a model nor a
/// tool payload.
fn shape_of(path: &std::path::Path) -> Option<SessionShape> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    const TAIL: u64 = 8 * 1024 * 1024;
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let content = String::from_utf8_lossy(&buf);

    let mut model = None;
    let mut window = None;
    let mut tool_bytes = None;
    // Newest-last, so a later line overwrites an earlier one.
    for line in content.lines() {
        // A seek lands mid-line; that fragment is not JSON and simply fails to
        // parse, which is the correct outcome.
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(a) = v.get("attachment") {
            match a.get("type").and_then(|t| t.as_str()) {
                Some("model") => {
                    if let Some(m) = a
                        .get("identity")
                        .and_then(|i| i.get("modelId"))
                        .and_then(|x| x.as_str())
                    {
                        model = Some(m.to_string());
                    }
                }
                Some("prompt_snapshot") => {
                    if let Some(tools) = a.get("tools") {
                        tool_bytes = Some(serde_json::to_vec(tools).map(|b| b.len() as u64).ok()?);
                    }
                }
                _ => {}
            }
        }
        if let Some(w) = v
            .get("context_window")
            .and_then(|c| c.get("context_window_size"))
            .and_then(|x| x.as_u64())
        {
            window = Some(w);
        }
    }
    // The transcript does NOT carry context_window: that field arrives on the
    // statusline's stdin, not in the session log. Verified on production -- the last
    // 8MB of a live transcript has the model and the tool payload but
    // `window = None`, so the check claimed nothing and was dead in practice.
    //
    // So derive it from the model id, which the transcript DOES record. The
    // `[1m]` suffix is Claude Code's own marker for the 1M variant and is the
    // same signal the client uses; absent it, Claude Code assumes 200k, which
    // is exactly what it reported for plain `claude-opus-5`
    // (`context_window_size: 200000`, captured 2026-11-09).
    let window = window.or_else(|| {
        let m = model.as_deref()?;
        Some(if m.contains("[1m]") { 1_000_000 } else { 200_000 })
    });
    Some(SessionShape { path: path.to_path_buf(), model, window, tool_bytes })
}
/// The model ids the running router advertises, or `None` if it did not answer.
///
/// The base URL comes from `settings.json`'s own `ANTHROPIC_BASE_URL`, because
/// that is the router the client will actually talk to -- the same reasoning as
/// `other_binaries`, which probed PATH first and found nothing while
/// settings.json pointed elsewhere.
fn advertised_models(settings: &[(PathBuf, String)]) -> Option<Vec<String>> {
    let base = settings.iter().find_map(|(_, body)| {
        serde_json::from_str::<serde_json::Value>(body)
            .ok()?
            .get("env")?
            .get("ANTHROPIC_BASE_URL")?
            .as_str()
            .map(str::to_string)
    })?;
    let url = format!("{}/v1/models", base.trim_end_matches('/'));
    let out = std::process::Command::new("curl")
        .args(["-s", "--max-time", "5", &url])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let ids: Vec<String> = v
        .get("data")?
        .as_array()?
        .iter()
        .filter_map(|m| m.get("id")?.as_str().map(str::to_string))
        .collect();
    Some(ids)
}
/// Every check. Pure: the same `HostFacts` always yields the same findings.
pub fn diagnose(f: &HostFacts) -> Vec<Finding> {
    let mut out = check_mcp_ports(f);
    out.extend(check_settings_commands(f));
    out.extend(check_pidfile(f));
    out.extend(check_router_config(f));
    out.extend(check_edition_match(f));
    out.extend(check_pinned_model(f, f.advertised_models.as_deref()));
    out.extend(check_compaction_headroom(f));
    out
}

/// Render, and return the process exit code. Non-zero if anything failed, so
/// an install script can gate on it — the thing I skipped twice on production.
pub fn render(findings: &[Finding]) -> (String, i32) {
    use std::fmt::Write as _;
    let mut s = String::new();
    let failed: Vec<&Finding> = findings.iter().filter(|f| !f.ok).collect();
    let _ = writeln!(s, "=== savants doctor ===");
    for f in findings.iter().filter(|f| f.ok) {
        let _ = writeln!(s, "  ok    {}: {}", f.check, f.detail);
    }
    for f in &failed {
        let _ = writeln!(s, "\n  FAIL  {}: {}", f.check, f.detail);
        let _ = writeln!(s, "        -> {}", f.remedy);
    }
    let _ = writeln!(
        s,
        "\n  {} checked, {} failed",
        findings.len(),
        failed.len()
    );
    (s, if failed.is_empty() { 0 } else { 1 })
}

// ===========================================================================
// The host side: the only part that touches the world.
// ===========================================================================

fn port_open(port: u16) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;
    let Ok(mut addrs) = format!("127.0.0.1:{port}").to_socket_addrs() else {
        return false;
    };
    addrs.any(|a| TcpStream::connect_timeout(&a, Duration::from_millis(300)).is_ok())
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn command_resolves(cmd: &str) -> bool {
    // Run it with --help: a subcommand that exists prints help and exits 0;
    // an unknown one exits non-zero with "unrecognized subcommand".
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    let Some((bin, args)) = parts.split_first() else { return false };
    std::process::Command::new(bin)
        .args(args)
        .arg("--help")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The candidate list, as a pure function of the configs and PATH.
///
/// Extracted because reverting this to PATH-only broke no test: the
/// basename rule was tested directly, so it could be correct and never
/// called. Everything that touches the world stays in `other_binaries`.
pub fn binary_candidates(
    settings: &[(PathBuf, String)],
    on_path: Option<&str>,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![];
    for (_, text) in settings {
        for exe in savants_executables_named_in(text) {
            out.push(PathBuf::from(exe));
        }
    }
    if let Some(p) = on_path {
        out.push(PathBuf::from(p));
    }
    out
}

/// Every other savants binary this host will actually run, with its version.
///
/// Candidates are the executables the loaded configs name, plus PATH. Probing
/// PATH alone found nothing on a machine where `settings.json` pointed at a
/// different-edition binary -- the mismatch was real and invisible.
fn other_binaries(settings: &[(PathBuf, String)]) -> Vec<(PathBuf, String)> {
    let on_path = std::process::Command::new("sh")
        .arg("-c")
        .arg("command -v savants")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());

    let candidates = binary_candidates(settings, on_path.as_deref());

    let me = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let mut seen: Vec<PathBuf> = vec![];
    let mut out = vec![];
    for c in candidates {
        let Ok(real) = c.canonicalize() else { continue };
        // One build is not a mismatch.
        if Some(&real) == me.as_ref() || seen.contains(&real) {
            continue;
        }
        seen.push(real.clone());
        let Ok(v) = std::process::Command::new(&real).arg("--version").output() else {
            continue;
        };
        if !v.status.success() {
            continue;
        }
        let Ok(text) = String::from_utf8(v.stdout) else { continue };
        let text = text.trim().to_string();
        if !text.is_empty() {
            out.push((c, text));
        }
    }
    out
}

/// Executable paths in a settings file whose basename is our binary.
///
/// Shares the basename rule with `check_settings_commands` for the same
/// reason: `cmd.contains("savants")` matched
/// `.claude/hooks/detect-missed-savants.sh` and produced a confident wrong
/// remedy.
pub fn savants_executables_named_in(settings_text: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(settings_text) else {
        return vec![];
    };
    let mut cmds: Vec<String> = vec![];
    if let Some(c) = v.pointer("/statusLine/command").and_then(|c| c.as_str()) {
        cmds.push(c.to_string());
    }
    for (_, entries) in v.get("hooks").and_then(|h| h.as_object()).into_iter().flatten() {
        for e in entries.as_array().into_iter().flatten() {
            for h in e.get("hooks").and_then(|h| h.as_array()).into_iter().flatten() {
                if let Some(c) = h.get("command").and_then(|c| c.as_str()) {
                    cmds.push(c.to_string());
                }
            }
        }
    }
    let mut out = vec![];
    for cmd in cmds {
        let Some(first) = cmd.split_whitespace().next() else { continue };
        let first = first.trim_matches('"');
        let base = first.rsplit('/').next().unwrap_or(first);
        if (base == "savants" || base == "savants.exe") && !out.contains(&first.to_string()) {
            out.push(first.to_string());
        }
    }
    out
}

fn read_if(path: PathBuf) -> Option<(PathBuf, String)> {
    std::fs::read_to_string(&path).ok().map(|t| (path, t))
}

pub fn run() {
    let home = dirs::home_dir().unwrap_or_default();
    let savants = home.join(".savants");
    let cwd = std::env::current_dir().unwrap_or_default();

    let mut mcp_files = vec![];
    for p in [cwd.join(".mcp.json"), home.join(".mcp.json")] {
        if let Some(x) = read_if(p) {
            mcp_files.push(x);
        }
    }
    let mut settings_files = vec![];
    for p in [
        home.join(".claude").join("settings.json"),
        home.join(".claude").join("settings.local.json"),
        cwd.join(".claude").join("settings.json"),
        cwd.join(".claude").join("settings.local.json"),
    ] {
        if let Some(x) = read_if(p) {
            settings_files.push(x);
        }
    }

    // Computed before the struct, because `settings_files` is moved into it.
    let other = other_binaries(&settings_files);
    // Ask the running router what it serves. None on any failure -- a silent
    // router is unknown, never "serves nothing".
    let advertised = advertised_models(&settings_files);

    let facts = HostFacts {
        mcp_files,
        settings_files,
        pidfile: read_if(savants.join("savants.pid")),
        router_json: read_if(savants.join("router.json")),
        claude_json: read_if(home.join(".claude.json")),
        active_sessions: recent_session_shapes(),
        port_open,
        pid_alive,
        command_resolves,
        running_edition: env!("SAVANTS_EDITION"),
        other_binaries: other,
        advertised_models: advertised,
    };

    let (out, code) = render(&diagnose(&facts));
    print!("{out}");
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    //! Each check gets a pass case, a fail case, and the production failure it was
    //! written for. `HostFacts` carries the world as function pointers, so
    //! every test is hermetic -- no port, no process, no file.
    //!
    //! That shape is deliberate. The 2026-10-28 replay harness read this
    //! repo's own dirty tree, so the `commit` rule's predicate was true by
    //! construction for all 4,954 turns and its 34 blocks measured the
    //! harness rather than the hook. A checker that reads global state cannot
    //! be tested without becoming that.

    use super::*;

    fn no_port(_: u16) -> bool { false }
    fn all_ports(_: u16) -> bool { true }
    fn dead_pid(_: u32) -> bool { false }
    fn live_pid(_: u32) -> bool { true }
    fn no_cmd(_: &str) -> bool { false }
    fn all_cmds(_: &str) -> bool { true }

    fn facts() -> HostFacts {
        HostFacts {
            mcp_files: vec![],
            settings_files: vec![],
            pidfile: None,
            router_json: None,
            claude_json: None,
            active_sessions: Vec::new(),
            port_open: all_ports,
            pid_alive: live_pid,
            command_resolves: all_cmds,
            // Default to a matched pair, so the edition check is silent in
            // every test that is not about it. A default of "mismatched"
            // would add a phantom finding to 18 unrelated assertions.
            running_edition: "ee",
            other_binaries: vec![(
                PathBuf::from("/usr/local/bin/savants"),
                "savants 2.23.23+ee".to_string(),
            )],
            // No pin exists by default, so check 6 is silent regardless of
            // this value; pin tests set it explicitly.
            advertised_models: None,
        }
    }

    fn f(path: &str, body: &str) -> (PathBuf, String) {
        (PathBuf::from(path), body.to_string())
    }

    // ---- check 1: the mcp port -------------------------------------------

    /// THE PRODUCTION FAILURE, verbatim. `.mcp.json` set SAVANTS_PORT=16379 with
    /// nothing bound, and Claude Code reported "Connection refused -- a
    /// firewall or proxy may be blocking it" on every API call. The error
    /// named the network; the cause was this file.
    #[test]
    fn a_dead_mcp_port_is_caught_and_names_the_env_var() {
        let mut h = facts();
        h.port_open = no_port;
        h.mcp_files = vec![f(
            "/repo/.mcp.json",
            r#"{"mcpServers":{"savants":{"command":"savants","args":["serve"],
                "env":{"SAVANTS_HOST":"localhost","SAVANTS_PORT":"16379"}}}}"#,
        )];
        let out = check_mcp_ports(&h);
        let bad: Vec<&Finding> = out.iter().filter(|x| !x.ok).collect();
        assert_eq!(bad.len(), 1, "{:?}", out);
        assert!(bad[0].detail.contains("SAVANTS_PORT=16379"), "{:?}", bad[0]);
        assert!(bad[0].detail.contains("savants"), "the server name must appear");
        assert!(
            bad[0].remedy.contains("cloud mode"),
            "the remedy must say the env is unnecessary in the default mode: {:?}",
            bad[0].remedy
        );
        assert!(
            bad[0].remedy.contains("Connection refused"),
            "the remedy must connect the cause to the symptom the operator saw"
        );
    }

    #[test]
    fn a_listening_mcp_port_passes() {
        let mut h = facts();
        h.mcp_files = vec![f(
            "/repo/.mcp.json",
            r#"{"mcpServers":{"s":{"env":{"SAVANTS_PORT":"6379"}}}}"#,
        )];
        let out = check_mcp_ports(&h);
        assert!(out.iter().all(|x| x.ok), "{:?}", out);
    }

    #[test]
    fn an_mcp_server_with_no_port_env_is_not_a_finding() {
        // The FIXED state: cloud mode needs no host/port, so there is nothing
        // to check and the checker must stay quiet rather than invent a pass.
        let mut h = facts();
        h.port_open = no_port;
        h.mcp_files = vec![f(
            "/repo/.mcp.json",
            r#"{"mcpServers":{"savants":{"command":"savants","args":["serve"]}}}"#,
        )];
        assert!(check_mcp_ports(&h).is_empty());
    }

    #[test]
    fn a_non_port_env_var_is_ignored() {
        // Only `*_PORT` is a port. Treating SAVANTS_MEMORY=savants as one
        // would try to parse "savants" as u16 and report nonsense.
        let mut h = facts();
        h.port_open = no_port;
        h.mcp_files = vec![f(
            "/repo/.mcp.json",
            r#"{"mcpServers":{"s":{"env":{"SAVANTS_MEMORY":"savants","SAVANTS_HOST":"localhost"}}}}"#,
        )];
        assert!(check_mcp_ports(&h).is_empty());
    }

    #[test]
    fn malformed_mcp_json_is_reported_not_skipped() {
        let mut h = facts();
        h.mcp_files = vec![f("/repo/.mcp.json", "{not json")];
        let out = check_mcp_ports(&h);
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok);
        assert!(out[0].remedy.contains("ignores the whole file"), "{:?}", out[0]);
    }

    // ---- check 2: settings commands --------------------------------------

    /// THE OTHER PRODUCTION FAILURE, and it was mine: I installed an OSS build over
    /// an EE install, so `settings.json`'s `savants router statusline` named a
    /// subcommand that build does not have. `--version` printed `2.23.22`
    /// either way.
    #[test]
    fn a_settings_command_missing_from_this_build_is_caught() {
        let mut h = facts();
        h.command_resolves = no_cmd;
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"statusLine":{"command":"/home/u/.savants/bin/savants router statusline"}}"#,
        )];
        let out = check_settings_commands(&h);
        let bad: Vec<&Finding> = out.iter().filter(|x| !x.ok).collect();
        assert_eq!(bad.len(), 1, "{:?}", out);
        assert!(bad[0].detail.contains("router statusline"), "{:?}", bad[0]);
        assert!(
            bad[0].remedy.contains("--features router-ee"),
            "the remedy must name the feature flag: {:?}", bad[0].remedy
        );
        assert!(
            bad[0].remedy.contains("--version"),
            "it must say why --version could not tell you"
        );
    }

    /// THE FALSE POSITIVE THIS CHECK SHIPPED WITH. The first version matched
    /// `cmd.contains("savants")`, which hit any path containing the repo name:
    /// it flagged a shell hook as a missing subcommand and offered to rebuild
    /// with --features router-ee. A checker whose false positive suggests the
    /// wrong remedy is worse than no checker.
    #[test]
    fn a_shell_script_whose_path_contains_savants_is_not_our_binary() {
        let mut h = facts();
        h.command_resolves = no_cmd;
        h.settings_files = vec![f(
            "/repo/.claude/settings.json",
            r#"{"hooks":{"PostToolUse":[{"hooks":[{"command":"\"$CLAUDE_PROJECT_DIR\"/.claude/hooks/detect-missed-savants.sh"}]}]}}"#,
        )];
        assert!(
            check_settings_commands(&h).is_empty(),
            "a .sh hook was judged against our subcommand list"
        );
    }

    #[test]
    fn a_python_hook_is_someone_elses_contract() {
        let mut h = facts();
        h.command_resolves = no_cmd;
        h.settings_files = vec![f(
            "/repo/.claude/settings.json",
            r#"{"hooks":{"Stop":[{"hooks":[{"command":"python3","args":["/p/continuum-stop.py"]}]}]}}"#,
        )];
        assert!(check_settings_commands(&h).is_empty());
    }

    #[test]
    fn our_binary_with_no_subcommand_is_not_checked() {
        // `savants` alone has nothing to resolve; --help always succeeds, so
        // checking it would be a guaranteed pass that proves nothing.
        let mut h = facts();
        h.command_resolves = no_cmd;
        h.settings_files = vec![f(
            "/repo/.claude/settings.json",
            r#"{"statusLine":{"command":"/usr/bin/savants"}}"#,
        )];
        assert!(check_settings_commands(&h).is_empty());
    }

    #[test]
    fn hook_args_are_joined_onto_the_command() {
        // `{"command":"savants","args":["hook","post-tool"]}` must resolve as
        // "savants hook post-tool", not as the bare binary.
        let mut h = facts();
        h.command_resolves = no_cmd;
        h.settings_files = vec![f(
            "/repo/.claude/settings.json",
            r#"{"hooks":{"PostToolUse":[{"hooks":[{"command":"/b/savants","args":["hook","post-tool"]}]}]}}"#,
        )];
        let out = check_settings_commands(&h);
        assert_eq!(out.len(), 1, "{:?}", out);
        assert!(out[0].detail.contains("hook post-tool"), "{:?}", out[0]);
    }

    // ---- check 3: the pidfile --------------------------------------------

    /// THE THIRD PRODUCTION FAILURE. A pidfile naming a dead process made
    /// `savants status` report "Context: not connected" on a working host,
    /// which sent me looking for a graph server that was never running.
    #[test]
    fn a_stale_pidfile_is_caught_and_the_remedy_is_a_command() {
        let mut h = facts();
        h.pid_alive = dead_pid;
        h.pidfile = Some(f("/home/u/.savants/savants.pid", "1492722\n"));
        let out = check_pidfile(&h);
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok);
        assert!(out[0].detail.contains("1492722"), "{:?}", out[0]);
        assert!(out[0].remedy.starts_with("mv "), "a runnable remedy: {:?}", out[0].remedy);
        assert!(out[0].remedy.contains("not connected"),
                "it must connect to the symptom the operator saw");
    }

    #[test]
    fn a_live_pidfile_passes_and_a_missing_one_is_not_a_failure() {
        let mut h = facts();
        h.pidfile = Some(f("/p/savants.pid", "42"));
        assert!(check_pidfile(&h)[0].ok);

        let h2 = facts(); // no pidfile at all
        let out = check_pidfile(&h2);
        assert!(out[0].ok, "absence of a pidfile is not a fault: {:?}", out[0]);
    }

    #[test]
    fn a_malformed_pidfile_is_a_failure_not_a_pass() {
        // Unparseable is indistinguishable from stale to every reader, so it
        // must not fall through to "ok".
        let mut h = facts();
        h.pidfile = Some(f("/p/savants.pid", "not-a-pid"));
        let out = check_pidfile(&h);
        assert!(!out[0].ok, "{:?}", out[0]);
        assert!(out[0].detail.contains("not a pid"));
    }

    // ---- check 4: the router config --------------------------------------

    /// THE FOURTH PRODUCTION FAILURE. `router.json parse error: missing field
    /// config_version` named a field and nothing else -- not that the schema
    /// had changed, nor that 18 of its 20 providers have no representation in
    /// the new one, so a "migration" would be a silent deletion.
    #[test]
    fn a_pre_223_router_config_is_caught_and_warns_against_migrating() {
        let mut h = facts();
        h.router_json = Some(f(
            "/home/u/.savants/router.json",
            r#"{"port":8787,"active_mode":"affordability","providers":[
                {"name":"a","type":"openai"},{"name":"b","type":"openai"}]}"#,
        ));
        let out = check_router_config(&h);
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok);
        assert!(out[0].detail.contains("pre-2.23"), "{:?}", out[0]);
        assert!(out[0].detail.contains("2 providers"),
                "the count is what makes the loss concrete: {:?}", out[0]);
        assert!(out[0].remedy.contains("silently drop"),
                "the remedy must warn that migrating deletes: {:?}", out[0].remedy);
        assert!(out[0].remedy.contains("move the file aside"));
    }

    #[test]
    fn the_current_schema_passes_and_an_absent_config_is_fine() {
        let mut h = facts();
        h.router_json = Some(f(
            "/p/router.json",
            r#"{"config_version":1,"backends":[],"failover_order":[]}"#,
        ));
        assert!(check_router_config(&h)[0].ok);

        let h2 = facts();
        assert!(check_router_config(&h2)[0].ok, "no router.json is not a fault");
    }

    #[test]
    fn invalid_json_in_the_router_config_is_distinguished_from_a_schema_change() {
        let mut h = facts();
        h.router_json = Some(f("/p/router.json", "{broken"));
        let out = check_router_config(&h);
        assert!(!out[0].ok);
        assert!(out[0].detail.contains("not valid JSON"),
                "a syntax error and a schema change need different remedies: {:?}", out[0]);
    }

    // ---- the whole thing -------------------------------------------------

    /// PRODUCTION, RECONSTRUCTED: all four failures at once. This is the state the
    /// host was actually in on 2026-10-28, and the state in which Claude Code
    /// reported only "Connection refused".
    /// A FALSE POSITIVE the review found, and the reason this check is
    /// scoped rather than generic.
    ///
    /// 2026-10-29: the port check fired on any `*_PORT` in any MCP server and
    /// always probed 127.0.0.1, so a third-party `my-smtp-tool` with
    /// `SMTP_HOST=smtp.example.com, SMTP_PORT=587` produced a FAIL telling
    /// the user to remove SMTP_PORT "if it runs in cloud mode" — a savants
    /// remedy for someone else's server, about a host we never contacted.
    ///
    /// This module's own doc says "a checker whose false positive suggests
    /// the wrong remedy is worse than no checker". It was that checker.
    #[test]
    fn a_third_party_mcp_server_with_a_remote_port_is_not_flagged() {
        let mut h = facts();
        h.port_open = no_port; // nothing is listening anywhere
        h.mcp_files = vec![f(
            "/home/user/.mcp.json",
            r#"{"mcpServers":{"my-smtp-tool":{"command":"smtp-mcp",
                "env":{"SMTP_HOST":"smtp.example.com","SMTP_PORT":"587"}}}}"#,
        )];

        let findings = diagnose(&h);
        let port_findings: Vec<&Finding> = findings
            .iter()
            .filter(|x| x.check == "mcp-port-listening")
            .collect();
        assert!(
            port_findings.is_empty(),
            "a remote port in someone else's MCP server must not be probed on \
             loopback, nor carry a savants remedy: {port_findings:?}"
        );
    }

    /// The OURS key filter, isolated. The remote-host case above is caught by
    /// the host check, so reverting the key filter alone left that test green
    /// — a mutation found it. This fixture has NO `*_HOST` at all, so only
    /// the key filter can refuse it.
    #[test]
    fn a_third_party_port_with_no_host_declared_is_still_not_ours() {
        let mut h = facts();
        h.port_open = no_port;
        h.mcp_files = vec![f(
            "/home/user/.mcp.json",
            r#"{"mcpServers":{"postgres-mcp":{"command":"pg-mcp",
                "env":{"PGPORT":"5432","DATABASE_PORT":"5432"}}}}"#,
        )];
        let findings = diagnose(&h);
        let port_findings: Vec<&Finding> = findings
            .iter()
            .filter(|x| x.check == "mcp-port-listening")
            .collect();
        assert!(
            port_findings.is_empty(),
            "PGPORT and DATABASE_PORT are not keys savants sets; probing them \
             on loopback and attaching a savants remedy is the false positive: \
             {port_findings:?}"
        );
    }

    /// And the converse: OUR port, with no host or a local one, must still be
    /// checked — the scoping must not turn the check off.
    #[test]
    fn our_own_local_port_is_still_checked() {
        let mut h = facts();
        h.port_open = no_port;
        h.mcp_files = vec![f(
            "/repo/.mcp.json",
            r#"{"mcpServers":{"savants":{"command":"savants","args":["serve"],
                "env":{"SAVANTS_HOST":"localhost","SAVANTS_PORT":"16379"}}}}"#,
        )];
        let findings = diagnose(&h);
        assert!(
            findings
                .iter()
                .any(|x| x.check == "mcp-port-listening" && !x.ok),
            "SAVANTS_PORT on localhost with nothing listening is the production \
             failure and must still FAIL: {findings:?}"
        );
    }

    #[test]
    fn productions_broken_state_produces_four_findings_and_a_nonzero_exit() {
        let mut h = facts();
        h.port_open = no_port;
        h.pid_alive = dead_pid;
        h.command_resolves = no_cmd;
        h.mcp_files = vec![f(
            "/home/user/git/bernadinm/savants/.mcp.json",
            r#"{"mcpServers":{"savants":{"command":"/home/user/.savants/bin/savants",
                "args":["serve"],"env":{"SAVANTS_HOST":"localhost",
                "SAVANTS_MEMORY":"savants","SAVANTS_PORT":"16379"}}}}"#,
        )];
        h.settings_files = vec![f(
            "/home/user/.claude/settings.json",
            r#"{"statusLine":{"command":"/home/user/.savants/bin/savants router statusline"}}"#,
        )];
        h.pidfile = Some(f("/home/user/.savants/savants.pid", "1492722"));
        h.router_json = Some(f(
            "/home/user/.savants/router.json",
            r#"{"port":8787,"providers":[{"name":"anthropic","type":"anthropic"}]}"#,
        ));

        let findings = diagnose(&h);
        let bad: Vec<&Finding> = findings.iter().filter(|x| !x.ok).collect();
        assert_eq!(bad.len(), 4, "expected all four production failures: {:?}", findings);

        let checks: Vec<&str> = bad.iter().map(|x| x.check.as_str()).collect();
        for expected in [
            "mcp-port-listening",
            "settings-command-resolves",
            "pidfile-live",
            "router-config-parses",
        ] {
            assert!(checks.contains(&expected), "missing {expected}: {:?}", checks);
        }

        // EVERY failure must carry a remedy. A diagnosis the reader cannot act
        // on is just a different error message.
        for x in &bad {
            assert!(!x.remedy.is_empty(), "no remedy on {:?}", x.check);
        }

        let (out, code) = render(&findings);
        assert_eq!(code, 1, "an install script must be able to gate on this");
        assert!(out.contains("4 failed"), "{out}");
        assert!(out.contains("->"), "the remedy must be rendered, not just stored");
    }

    #[test]
    fn a_healthy_host_exits_zero() {
        let (out, code) = render(&diagnose(&facts()));
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("0 failed"), "{out}");
    }

    // ---- check 5: the edition ---------------------------------------------

    /// THE OTHER PRODUCTION FAILURE, reconstructed. An OSS binary on PATH, an EE
    /// build asking. Before this check the only symptom was a statusline that
    /// silently stopped rendering.
    #[test]
    fn an_oss_binary_on_path_under_an_ee_build_is_a_finding() {
        let mut fa = facts();
        fa.running_edition = "ee";
        fa.other_binaries = vec![(PathBuf::from("/usr/local/bin/savants"), "savants 2.23.23+oss".into())];
        let out = check_edition_match(&fa);
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok);
        assert!(out[0].detail.contains("oss"), "names what is installed: {}", out[0].detail);
        assert!(out[0].detail.contains("ee"), "and what is asking: {}", out[0].detail);
        assert!(
            out[0].remedy.contains("--features router-ee"),
            "and the remedy is the rebuild: {}",
            out[0].remedy
        );
    }

    /// The mirror case. An EE binary installed, an OSS dev build asking --
    /// also a mismatch, and also worth saying, because the dev build is the
    /// one whose behaviour will differ from production.
    #[test]
    fn the_mismatch_is_reported_in_both_directions() {
        let mut fa = facts();
        fa.running_edition = "oss";
        fa.other_binaries = vec![(PathBuf::from("/usr/local/bin/savants"), "savants 2.23.23+ee".into())];
        let out = check_edition_match(&fa);
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok);
    }

    #[test]
    fn matching_editions_pass() {
        let mut fa = facts();
        fa.running_edition = "oss";
        fa.other_binaries = vec![(PathBuf::from("/usr/local/bin/savants"), "savants 2.23.23+oss".into())];
        let out = check_edition_match(&fa);
        assert_eq!(out.len(), 1);
        assert!(out[0].ok, "{}", out[0].detail);
    }

    /// `savants 2.23.22` -- the exact string that printed from BOTH builds on
    /// 2026-10-28 and let the wrong binary pass as verified. A version with no
    /// edition is itself the finding; treating it as "probably fine" is the
    /// mistake this row exists to remove.
    #[test]
    fn a_version_with_no_edition_is_itself_the_finding() {
        let mut fa = facts();
        fa.running_edition = "ee";
        fa.other_binaries = vec![(PathBuf::from("/home/user/.savants/bin/savants"), "savants 2.23.22".into())];
        let out = check_edition_match(&fa);
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok);
        assert!(
            out[0].detail.contains("no edition"),
            "says what is missing: {}",
            out[0].detail
        );
    }

    /// Nothing on PATH is not this check's business. A source tree with no
    /// install is a normal state, and check_settings_commands already reports
    /// it when a config points at the absent binary.
    #[test]
    fn nothing_installed_produces_no_edition_finding() {
        let mut fa = facts();
        fa.other_binaries = vec![];
        assert!(check_edition_match(&fa).is_empty());
    }

    /// A `+build.7` from a release pipeline is not an edition. Reading it as
    /// one would report a mismatch against a build that is fine.
    #[test]
    fn a_foreign_build_suffix_is_not_read_as_an_edition() {
        assert_eq!(edition_of("savants 2.23.23+ee"), Some("ee"));
        assert_eq!(edition_of("savants 2.23.23+oss"), Some("oss"));
        assert_eq!(edition_of("savants 2.23.23"), None);
        assert_eq!(edition_of("savants 2.23.23+build.7"), None);
    }

    /// THE PARSE TRAP, pinned as a test.
    ///
    /// update_check::is_newer splits on '.' with filter_map(parse), so
    /// "2.23.22+ee" yields [2, 23] and the patch silently becomes 0. Had the
    /// edition been appended to SAVANTS_VERSION itself, every EE user would
    /// have been told forever to "update" to the OSS version they already
    /// pass. SAVANTS_VERSION must stay pure semver; SAVANTS_LONG_VERSION is
    /// the display string.
    #[test]
    fn the_comparison_version_stays_pure_semver() {
        let v = env!("SAVANTS_VERSION");
        assert!(
            !v.contains('+'),
            "SAVANTS_VERSION is the update-check comparison key and must not \
             carry build metadata; got {:?}",
            v
        );
        let parsed: Vec<u32> = v.split('.').filter_map(|s| s.parse().ok()).collect();
        assert_eq!(
            parsed.len(),
            v.split('.').count(),
            "every component of {:?} must parse, or is_newer drops it",
            v
        );
    }

    /// And the display string DOES carry it, for the same binary.
    #[test]
    fn the_display_version_carries_the_edition() {
        let long = env!("SAVANTS_LONG_VERSION");
        let short = env!("SAVANTS_VERSION");
        assert!(long.starts_with(short), "{long} should extend {short}");
        assert_eq!(
            edition_of(long),
            Some(env!("SAVANTS_EDITION")),
            "the display version must agree with the compiled edition"
        );
    }

    /// Built with --features router-ee, so the edition must say so. This is
    /// the assertion that would have failed on the OSS binary I installed over
    /// production's EE install.
    #[cfg(feature = "router-ee")]
    #[test]
    fn an_ee_build_reports_itself_as_ee() {
        assert_eq!(env!("SAVANTS_EDITION"), "ee");
    }

    #[cfg(not(feature = "router-ee"))]
    #[test]
    fn an_oss_build_reports_itself_as_oss() {
        assert_eq!(env!("SAVANTS_EDITION"), "oss");
    }


    /// WIRING. Removing check_edition_match from `diagnose` failed nothing in
    /// the first round -- every test above calls the check directly, so the
    /// check could be correct and unreachable at the same time. This asserts
    /// `savants doctor` actually runs it, which is the only thing an operator
    /// sees.
    #[test]
    fn doctor_actually_runs_the_edition_check() {
        let mut fa = facts();
        fa.running_edition = "ee";
        fa.other_binaries = vec![(PathBuf::from("/usr/local/bin/savants"), "savants 2.23.23+oss".into())];
        let all = diagnose(&fa);
        let found = all.iter().find(|f| f.check == "edition-match");
        let found = found.expect("diagnose must include the edition check");
        assert!(!found.ok);
        let (text, code) = render(&all);
        assert_eq!(code, 1, "and a mismatch must make `savants doctor` exit non-zero");
        assert!(
            text.contains("edition-match"),
            "and it must appear in the rendered report: {text}"
        );
    }


    /// THE DEFECT THE LIVE RUN FOUND. The first version of this check probed
    /// `command -v savants` only. On this machine savants is not on PATH, so
    /// it reported nothing -- while `settings.json` pointed the statusline at
    /// `~/.savants/bin/savants`, which prints `savants 2.23.22` with no
    /// edition against an `+ee` dev build. A real finding of exactly the production
    /// shape, invisible. The candidate set has to be the binaries a config
    /// will actually invoke.
    #[test]
    fn candidates_come_from_the_configs_not_just_path() {
        let settings = r#"{
          "statusLine": {"command": "/home/user/.savants/bin/savants router statusline"},
          "hooks": {
            "PostToolUse": [{"hooks": [
              {"command": "/home/user/git/savants/target/debug/savants", "args": ["hook","post-tool"]},
              {"command": "$CLAUDE_PROJECT_DIR/.claude/hooks/detect-missed-savants.sh"},
              {"command": "python3", "args": ["x.py"]}
            ]}]
          }
        }"#;
        let found = savants_executables_named_in(settings);
        assert!(
            found.contains(&"/home/user/.savants/bin/savants".to_string()),
            "the statusline binary is a candidate: {found:?}"
        );
        assert!(
            found.contains(&"/home/user/git/savants/target/debug/savants".to_string()),
            "and so is a hook binary: {found:?}"
        );
        assert_eq!(found.len(), 2, "and nothing else is: {found:?}");
        assert!(
            !found.iter().any(|c| c.contains("detect-missed-savants.sh")),
            "a shell script whose NAME contains savants is not our binary -- \
             the `contains(\"savants\")` version of this rule produced a \
             confident wrong remedy for exactly that path: {found:?}"
        );
    }

    /// The live case end to end: an edition-less binary named by the
    /// statusline, under an `+ee` build, is reported.
    #[test]
    fn an_edition_less_statusline_binary_is_reported() {
        let mut fa = facts();
        fa.running_edition = "ee";
        fa.other_binaries = vec![(
            PathBuf::from("/home/user/.savants/bin/savants"),
            "savants 2.23.22".into(),
        )];
        let out = check_edition_match(&fa);
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok);
        assert!(
            out[0].detail.contains(".savants/bin/savants"),
            "and it names WHICH binary, since a host can have several: {}",
            out[0].detail
        );
    }

    /// Several binaries, several findings -- a host can run more than two
    /// builds, and reporting only the first would hide the rest.
    #[test]
    fn every_other_binary_is_reported_not_just_the_first() {
        let mut fa = facts();
        fa.running_edition = "ee";
        fa.other_binaries = vec![
            (PathBuf::from("/a/savants"), "savants 2.23.23+oss".into()),
            (PathBuf::from("/b/savants"), "savants 2.23.22".into()),
            (PathBuf::from("/c/savants"), "savants 2.23.23+ee".into()),
        ];
        let out = check_edition_match(&fa);
        assert_eq!(out.len(), 3);
        assert_eq!(out.iter().filter(|f| f.ok).count(), 1, "only /c matches");
    }


    /// WIRING for the candidate set. Reverting to PATH-only broke nothing,
    /// because the basename rule was tested on its own. This asserts the
    /// candidate list actually consults the configs.
    #[test]
    fn the_candidate_list_consults_the_configs() {
        let settings = vec![f(
            "/home/user/.claude/settings.json",
            r#"{"statusLine": {"command": "/home/user/.savants/bin/savants router statusline"}}"#,
        )];
        let with_path = binary_candidates(&settings, Some("/usr/local/bin/savants"));
        assert!(
            with_path.contains(&PathBuf::from("/home/user/.savants/bin/savants")),
            "the config-named binary must be a candidate: {with_path:?}"
        );
        assert!(
            with_path.contains(&PathBuf::from("/usr/local/bin/savants")),
            "and so must PATH: {with_path:?}"
        );
        // The live case: nothing on PATH, a config pointing somewhere real.
        let no_path = binary_candidates(&settings, None);
        assert_eq!(
            no_path,
            vec![PathBuf::from("/home/user/.savants/bin/savants")],
            "with nothing on PATH the config binary is still checked -- this \
             is the machine where the first version found nothing at all"
        );
    }


    // ---- check 6: a pinned model the router does not serve ---------------

    /// THE PRODUCTION OUTAGE, verbatim. settings.json pinned
    /// `claude-savants-opus`; `/v1/models` advertised only
    /// `claude-savants-637bb9`. 88 requests 404'd and the customer saw
    /// "all 2 configured backend(s) failed".
    #[test]
    fn a_pinned_model_the_router_does_not_serve_is_a_failure() {
        let mut h = facts();
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:4100",
                       "ANTHROPIC_MODEL":"claude-savants-opus"}}"#,
        )];
        h.advertised_models = Some(vec!["claude-savants-637bb9".to_string()]);

        let out = check_pinned_model(&h, h.advertised_models.as_deref());
        assert_eq!(out.len(), 1, "expected exactly one finding, got {out:?}");
        assert!(!out[0].ok, "a pin nothing serves must FAIL: {:?}", out[0]);
        assert!(
            out[0].detail.contains("claude-savants-opus"),
            "must name the pin: {:?}",
            out[0].detail
        );
        assert!(
            out[0].detail.contains("claude-savants-637bb9"),
            "must list what IS served, or the operator cannot fix it: {:?}",
            out[0].detail
        );
        assert!(
            !out[0].remedy.is_empty(),
            "a failure without a remedy is what cost three hours"
        );
    }

    #[test]
    fn a_pin_the_router_serves_passes() {
        let mut h = facts();
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:4100",
                       "ANTHROPIC_MODEL":"claude-savants-637bb9"}}"#,
        )];
        h.advertised_models = Some(vec!["claude-savants-637bb9".to_string()]);
        let out = check_pinned_model(&h, h.advertised_models.as_deref());
        assert_eq!(out.len(), 1);
        assert!(out[0].ok, "{:?}", out[0]);
    }

    /// The healthy default, and the configuration this incident was fixed to:
    /// no pin at all, discovery picks. Must produce NO finding -- a warning
    /// here would train operators to ignore check 6.
    #[test]
    fn no_pin_is_not_a_finding() {
        let mut h = facts();
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:4100"}}"#,
        )];
        h.advertised_models = Some(vec!["claude-savants-637bb9".to_string()]);
        assert!(
            check_pinned_model(&h, h.advertised_models.as_deref()).is_empty(),
            "no pin is the healthy state"
        );
    }

    /// Absence is not negation. A router that did not answer cannot clear a
    /// pin, and must not be reported as though it had.
    #[test]
    fn an_unreachable_router_reports_unknown_not_pass() {
        let mut h = facts();
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:4100",
                       "ANTHROPIC_MODEL":"claude-savants-opus"}}"#,
        )];
        h.advertised_models = None;

        let out = check_pinned_model(&h, None);
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok, "unverified must not pass: {:?}", out[0]);
        assert_eq!(out[0].check, "pinned-model-unverified");
        assert!(
            !out[0].detail.contains("does not serve"),
            "must not claim the pin is wrong when we could not check: {:?}",
            out[0].detail
        );
    }

    /// An empty advertised list is DIFFERENT from an unreachable router: the
    /// router answered and serves nothing, so the pin really is unservable.
    #[test]
    fn an_empty_model_list_is_a_real_failure_not_unknown() {
        let mut h = facts();
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"env":{"ANTHROPIC_MODEL":"claude-savants-opus"}}"#,
        )];
        let out = check_pinned_model(&h, Some(&[]));
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok);
        assert_eq!(out[0].check, "pinned-model-resolves");
        assert!(out[0].detail.contains("none"), "{:?}", out[0].detail);
    }

    /// The check must actually be reachable from `diagnose`. An unwired check
    /// is this repo's recurring defect: 18 of 31 guards existed and never ran.
    #[test]
    fn diagnose_actually_runs_the_pinned_model_check() {
        let mut h = facts();
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:4100",
                       "ANTHROPIC_MODEL":"claude-savants-opus"}}"#,
        )];
        h.advertised_models = Some(vec!["claude-savants-637bb9".to_string()]);
        let all = diagnose(&h);
        assert!(
            all.iter().any(|x| x.check == "pinned-model-resolves" && !x.ok),
            "diagnose() must include the pinned-model failure; findings: {:?}",
            all.iter().map(|x| &x.check).collect::<Vec<_>>()
        );
    }

    /// Case-insensitive: an id typed in a different case is the same model and
    /// must not be reported as a broken pin.
    #[test]
    fn pin_matching_ignores_case() {
        let mut h = facts();
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"env":{"ANTHROPIC_MODEL":"CLAUDE-SAVANTS-637BB9"}}"#,
        )];
        let out = check_pinned_model(&h, Some(&["claude-savants-637bb9".to_string()]));
        assert!(out[0].ok, "{:?}", out[0]);
    }


    // ---- check 6b: the SECOND model store, ~/.claude.json ----------------

    /// Verbatim from production after the first fix was declared complete: three
    /// slots still selected savants ids the router does not serve, and the
    /// model picker showed `claude-savants-opus` ticked. Clearing
    /// env.ANTHROPIC_MODEL did not touch this store.
    fn production_claude_json() -> (PathBuf, String) {
        f(
            "/home/u/.claude.json",
            r#"{"clientDataCacheSlots":{
                 "bi1-879844a28d411bc7":{"model":"claude-opus-5"},
                 "bi1-49b06e61a4db9ed5":{"model":"claude-savants-opus"},
                 "bi1-ec04c66b08e08e46":{"model":"claude-savants-coder"},
                 "bi1-2616eafbf2c55cf6":{"model":"claude-fable-5-1"}}}"#,
        )
    }

    #[test]
    fn a_stale_workspace_model_slot_is_a_failure() {
        let mut h = facts();
        h.claude_json = Some(production_claude_json());
        let served = vec!["claude-savants-637bb9".to_string()];
        let out = check_pinned_model(&h, Some(&served));

        let slot = out
            .iter()
            .find(|x| x.check == "workspace-model-slot-stale")
            .expect("the claude.json store must be checked too; findings: see check names");
        assert!(!slot.ok);
        assert!(slot.detail.contains("claude-savants-opus"), "{:?}", slot.detail);
        assert!(slot.detail.contains("claude-savants-coder"), "{:?}", slot.detail);
        assert!(
            slot.remedy.contains("does NOT clear these"),
            "the remedy must say settings.json is not enough, which is the \
             mistake this check exists for: {:?}",
            slot.remedy
        );
    }

    /// A real Claude model id is Anthropic's to resolve, not this router's.
    /// Flagging one would make the check cry wolf on every normal machine.
    #[test]
    fn non_savants_model_selections_are_left_alone() {
        let mut h = facts();
        h.claude_json = Some(f(
            "/home/u/.claude.json",
            r#"{"clientDataCacheSlots":{
                 "a":{"model":"claude-opus-5"},
                 "b":{"model":"claude-sonnet-5"},
                 "c":{"model":"claude-fable-5-1"}}}"#,
        ));
        let served = vec!["claude-savants-637bb9".to_string()];
        assert!(
            !check_pinned_model(&h, Some(&served))
                .iter()
                .any(|x| x.check == "workspace-model-slot-stale"),
            "real Claude ids must not be reported as stale savants pins"
        );
    }

    #[test]
    fn a_served_savants_selection_is_silent() {
        let mut h = facts();
        h.claude_json = Some(f(
            "/home/u/.claude.json",
            r#"{"clientDataCacheSlots":{"a":{"model":"claude-savants-637bb9"}}}"#,
        ));
        let served = vec!["claude-savants-637bb9".to_string()];
        assert!(
            !check_pinned_model(&h, Some(&served))
                .iter()
                .any(|x| x.check == "workspace-model-slot-stale")
        );
    }

    /// Absence is not negation: with no advertised list we cannot judge a slot.
    #[test]
    fn slots_are_not_judged_when_the_router_is_unreachable() {
        let mut h = facts();
        h.claude_json = Some(production_claude_json());
        assert!(
            !check_pinned_model(&h, None)
                .iter()
                .any(|x| x.check == "workspace-model-slot-stale"),
            "a silent router cannot prove a slot is stale"
        );
    }

    /// Usage-history keys name old models too (`costUSD` blobs on production kept
    /// `claude-savants-opus`). Those are records, not selections, and deleting
    /// them would destroy billing history -- so they must not trip the check.
    #[test]
    fn usage_history_naming_an_old_model_is_not_a_stale_selection() {
        let mut h = facts();
        h.claude_json = Some(f(
            "/home/u/.claude.json",
            r#"{"projects":{"/x":{"modelUsage":{
                 "claude-savants-opus":{"inputTokens":138819,"costUSD":1.08}}}},
                "clientDataCacheSlots":{"a":{"model":"claude-savants-637bb9"}}}"#,
        ));
        let served = vec!["claude-savants-637bb9".to_string()];
        assert!(
            !check_pinned_model(&h, Some(&served))
                .iter()
                .any(|x| x.check == "workspace-model-slot-stale"),
            "historical usage is data, not configuration"
        );
    }

    /// A slot with no model field at all (what the production fix left behind) is
    /// the healthy cleared state.
    #[test]
    fn a_cleared_slot_is_not_a_finding() {
        let mut h = facts();
        h.claude_json = Some(f(
            "/home/u/.claude.json",
            r#"{"clientDataCacheSlots":{"a":{"at":123},"b":{"model":"claude-opus-5"}}}"#,
        ));
        let served = vec!["claude-savants-637bb9".to_string()];
        assert!(
            !check_pinned_model(&h, Some(&served))
                .iter()
                .any(|x| x.check == "workspace-model-slot-stale")
        );
    }


    /// The THIRD pin store, found only because the session broke again after
    /// the first two were cleared: settings.json carries a top-level "model"
    /// key alongside env.ANTHROPIC_MODEL, and this check read only the latter.
    #[test]
    fn a_top_level_model_key_is_also_a_pin() {
        let mut h = facts();
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"model":"claude-savants-opus"}"#,
        )];
        let served = vec!["claude-savants-637bb9".to_string()];
        let out = check_pinned_model(&h, Some(&served));
        let fail = out
            .iter()
            .find(|x| x.check == "pinned-model-resolves" && !x.ok)
            .expect("a top-level \"model\" pin must be checked too");
        assert!(fail.detail.contains("claude-savants-opus"), "{:?}", fail.detail);
    }

    /// A real Claude id in the top-level key is normal configuration.
    #[test]
    fn a_top_level_model_key_naming_a_real_model_is_fine() {
        let mut h = facts();
        h.settings_files = vec![f(
            "/home/u/.claude/settings.json",
            r#"{"model":"opus[1m]"}"#,
        )];
        let served = vec!["claude-savants-637bb9".to_string()];
        assert!(
            check_pinned_model(&h, Some(&served)).iter().all(|x| x.ok),
            "only savants-branded ids are ours to judge"
        );
    }


    // ---- check 7: compaction headroom ------------------------------------

    fn shape(model: &str, window: u64, tool_bytes: u64) -> super::SessionShape {
        super::SessionShape {
            path: PathBuf::from("/home/u/.claude/projects/p/s.jsonl"),
            model: Some(model.to_string()),
            window: Some(window),
            tool_bytes: Some(tool_bytes),
        }
    }

    /// THE PRODUCTION LOOP, with its real numbers. 427.6KB of tool schemas measured
    /// from the session's own prompt_snapshot, against the 200,000-token
    /// window Claude Code reported for plain `claude-opus-5`.
    #[test]
    fn a_tool_floor_above_the_compact_threshold_is_a_failure() {
        let mut h = facts();
        h.active_sessions = vec![shape("claude-opus-5", 200_000, 427_600)];
        let out = check_compaction_headroom(&h);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(!out[0].ok, "{:?}", out[0]);
        let d = &out[0].detail;
        assert!(d.contains("200000"), "must name the window: {d}");
        assert!(d.contains("claude-opus-5"), "must name the model: {d}");
        assert!(
            d.contains("compact") || d.contains("92%"),
            "must say WHY this loops: {d}"
        );
        assert!(
            out[0].remedy.contains("[1m]"),
            "the remedy must name the 1M variant, which is the actual fix: {:?}",
            out[0].remedy
        );
        assert!(
            out[0].remedy.contains("NOT help"),
            "must say clearing the conversation does not help -- the floor is \
             re-sent every request, and that is the non-obvious part: {:?}",
            out[0].remedy
        );
    }

    /// The SAME floor in a 1M window is fine. Neither half is a fault alone;
    /// the pairing is. A check that flagged the payload alone would fire on
    /// every healthy session.
    #[test]
    fn the_same_tool_floor_in_a_1m_window_passes() {
        let mut h = facts();
        h.active_sessions = vec![shape("claude-opus-5[1m]", 1_000_000, 427_600)];
        let out = check_compaction_headroom(&h);
        assert_eq!(out.len(), 1);
        assert!(out[0].ok, "427KB in a 1M window is 10%, not a fault: {:?}", out[0]);
    }

    /// A small window with a small payload is also fine.
    #[test]
    fn a_small_window_with_a_small_payload_passes() {
        let mut h = facts();
        h.active_sessions = vec![shape("claude-opus-5", 200_000, 40_000)];
        assert!(check_compaction_headroom(&h)[0].ok);
    }

    /// Between 50% and 92%: workable, but worth saying. Graded separately so
    /// the loud finding stays rare and therefore read.
    #[test]
    fn a_tight_but_workable_floor_is_reported_without_claiming_a_loop() {
        let mut h = facts();
        // 80,000 tokens of 200,000 = 40%: tight, not a guaranteed loop.
        h.active_sessions = vec![shape("claude-opus-5", 200_000, 320_000)];
        let out = check_compaction_headroom(&h);
        assert_eq!(out.len(), 1);
        assert!(!out[0].ok);
        assert!(
            !out[0].detail.contains("will compact repeatedly"),
            "must not claim a guaranteed loop below the threshold: {:?}",
            out[0].detail
        );
    }

    /// Absence is not safety. A missing window, a missing payload, or no
    /// transcript at all must yield NO finding -- never a pass, and never a
    /// failure invented from a half-measurement.
    #[test]
    fn an_unmeasured_session_claims_nothing() {
        let mut h = facts();
        assert!(check_compaction_headroom(&h).is_empty(), "no session");

        h.active_sessions = vec![super::SessionShape {
            path: PathBuf::from("/x"),
            model: Some("claude-opus-5".into()),
            window: None,
            tool_bytes: Some(427_600),
        }];
        assert!(check_compaction_headroom(&h).is_empty(), "window unknown");

        h.active_sessions = vec![super::SessionShape {
            path: PathBuf::from("/x"),
            model: Some("claude-opus-5".into()),
            window: Some(200_000),
            tool_bytes: None,
        }];
        assert!(check_compaction_headroom(&h).is_empty(), "payload unknown");

        h.active_sessions = vec![super::SessionShape {
            path: PathBuf::from("/x"),
            model: None,
            window: Some(0),
            tool_bytes: Some(1),
        }];
        assert!(check_compaction_headroom(&h).is_empty(), "a zero window is not a measurement");
    }

    /// A healthy newest session must not MASK an at-risk one.
    ///
    /// 2026-11-11, found by the owner asking about a session by name. The
    /// check examined only the single newest transcript across all projects
    /// and reported "ok, 11%" while two others sat at 64% and 67% of a 200k
    /// window -- the exact shape it exists to catch. "Which session is
    /// newest" is not "which session is at risk".
    #[test]
    fn an_at_risk_session_is_found_even_when_the_newest_is_healthy() {
        let mut h = facts();
        h.active_sessions = vec![
            // newest, healthy: a 1M window
            shape("claude-opus-5[1m]", 1_000_000, 427_600),
            // and an at-risk one behind it
            shape("claude-fable-5-1", 200_000, 469_360),
        ];
        let out = check_compaction_headroom(&h);
        assert_eq!(out.len(), 2, "every session must be reported: {out:?}");
        assert!(
            out.iter().any(|x| !x.ok && x.detail.contains("claude-fable-5-1")),
            "the at-risk session must FAIL, not be hidden behind the healthy \
             newest one: {out:?}"
        );
        assert!(
            out.iter().any(|x| x.ok && x.detail.contains("1000000")),
            "the healthy one must still pass: {out:?}"
        );
    }

    /// The trigger is MEASURED, and the message must not claim otherwise.
    ///
    /// 2026-11-10: read from 14 `compact_boundary` records in production's own
    /// transcript. Auto-compaction fired at preTokens 172,540..184,453 against
    /// a 200,000-token window = 86.3%..92.2%, mean 88.6%. An earlier version
    /// of this check asserted "fires near 92%", which was my inference, and it
    /// was wrong at the low end by six points -- the owner's session compacted
    /// at 86%, and a check built on 92% would have called that healthy.
    #[test]
    fn the_message_cites_the_measured_trigger_not_a_guess() {
        let mut h = facts();
        h.active_sessions = vec![shape("claude-opus-5", 200_000, 427_600)];
        let out = check_compaction_headroom(&h);
        let d = &out[0].detail;
        assert!(
            d.contains("86%"),
            "the message must cite the EARLIEST measured trigger, since that \
             is the one that bites: {d}"
        );
        assert!(
            !d.contains("92%"),
            "92% was an inference and is wrong at the low end by six points: {d}"
        );
    }

    /// The loop threshold must sit below the earliest observed trigger with
    /// real room to spare. At or above it, the check would only fire on a
    /// session already compacting -- too late to be a warning.
    #[test]
    fn the_threshold_leaves_working_room_below_the_trigger() {
        let mut h = facts();
        // 55% of the window is the documented threshold. A floor just under it
        // must NOT raise the loop finding...
        h.active_sessions = vec![shape("claude-opus-5", 200_000, 390_000)];
        let out = check_compaction_headroom(&h);
        assert!(
            !out[0].detail.contains("compact repeatedly"),
            "a floor below the threshold must not claim a guaranteed loop: {:?}",
            out[0].detail
        );
        // ...and one just over it must.
        h.active_sessions = vec![shape("claude-opus-5", 200_000, 410_000)];
        let out = check_compaction_headroom(&h);
        assert!(
            out[0].detail.contains("compact repeatedly"),
            "a floor over the threshold must name the loop: {:?}",
            out[0].detail
        );
    }

    /// The check must be reachable from `diagnose`. An unwired check is this
    /// repo's recurring defect -- 18 of 31 guards once existed and never ran.
    #[test]
    fn diagnose_actually_runs_the_headroom_check() {
        let mut h = facts();
        h.active_sessions = vec![shape("claude-opus-5", 200_000, 427_600)];
        assert!(
            diagnose(&h).iter().any(|x| x.check == "compaction-headroom" && !x.ok),
            "diagnose() must include the headroom failure"
        );
    }

}
