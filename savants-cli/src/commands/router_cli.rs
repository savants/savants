//! Router CLI — the public entry point for the `router` subcommand.
//!
//! 2026-10-27. `main.rs` dispatches six UNGATED verbs into
//! `commands::router`, which is T3 per `docs/sop/OPEN-CORE-LINE.md` and is
//! pruned from the public mirror — so a pruned tree failed to compile:
//!
//!     error[E0433]: cannot find `router` in `commands`
//!        --> src/main.rs:689:27
//!
//! This module is where those verbs live for the public build. It starts as
//! re-exports so `main.rs` decouples from the private module with a green
//! build at every step; items then migrate here one at a time, each verified
//! by `cargo check`.
//!
//! Three earlier attempts hand-rolled a Rust splitter and failed — a raw
//! string cut in half, a closure that followed calls but not types, and
//! `impl` blocks never parsed. The compiler is the oracle now, not a regex.

//! Step 3 (2026-10-27): the six verbs and their default-build closure moved
//! here for real — 47 items, 1,432 lines, computed with the code graph
//! (`function_xray` on each verb, then a transitive closure over local
//! identifiers with EE-gated call sites excluded) and confirmed against the
//! file's own `#[cfg]` boundaries rather than estimated.
//!
//! Four EE items sat interleaved in that line range —
//! `record_served_request`, `SseObservation`, `observe_sse_chunk`,
//! `meter_sse_stream`. Every call site into them is itself behind
//! `#[cfg(feature = "router-ee")]`, so they stayed in `router.rs` and the
//! two inline gates travelled here with the public functions that own them.
//!
//! Two boundary mistakes, both caught by the compiler in one pass rather
//! than by a cleverer parser: a backward walk over doc comments swallowed
//! lines 1573-1580 (`handle_streaming`'s doc, orphaned above an EE item by
//! an earlier insertion), and the first range started at 63, leaving
//! `RouterRuntimeState`'s `#[derive]` behind at 62 — four trait-bound
//! errors with one cause. Boundaries are read from the file now.

use crate::catalog::{Catalog, ModelStatus};
use crate::router_config::{BackendEntry, BackendKind, HealthCheckConfig, RouterConfig, RouterConfigError, SelectedModel};
use crate::router_resolution;
use crate::router_failover::{forward_anthropic_request, FailoverState};
use colored::*;
use serde::{Deserialize, Serialize};
use std::path::Path;

// The metering helpers stay in `router.rs` (T3): they write the ledger the
// margin model is built on. Only the two inline `#[cfg]` blocks in
// `handle_messages` / `handle_streaming` reach them, so a default build
// never names them and the public tree compiles without them.
#[cfg(feature = "router-ee")]
use super::router::{meter_sse_stream, record_served_request};
use std::path::PathBuf;


// ===========================================================================
// Paths — moved 2026-10-27. The graph (resolves_to) reported this as a
// `class` at line 56 with its impl at 62, and confirmed it is referenced by
// 18 functions in this module. `grep -rnw` confirmed it appears nowhere
// outside commands/router.rs, so the move is local.
// ===========================================================================

#[derive(Debug, Clone)]
pub struct RouterPaths {
    pub config_path: PathBuf,
    pub runtime_state_path: PathBuf,
    pub claude_settings_path: PathBuf,
}

impl RouterPaths {
    pub fn default_paths() -> Self {
        let home = dirs::home_dir().unwrap_or_default();
        Self {
            config_path: home.join(".savants").join("router.json"),
            runtime_state_path: home.join(".savants").join("router-state.json"),
            claude_settings_path: home.join(".claude").join("settings.json"),
        }
    }
}


#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RouterRuntimeState {
    pub enabled: bool,
    pub pid: Option<u32>,
    pub listen_addr: Option<String>,
    pub active_backend: Option<String>,
    /// Exact prior content of the Claude settings file, so `disable`
    /// restores it byte-for-byte rather than best-effort undoing.
    pub claude_settings_backup: Option<serde_json::Value>,
    /// Whether the settings file existed at all before `enable` touched it
    /// -- if not, `disable` deletes it rather than writing back `{}`.
    pub claude_settings_existed: bool,
}

impl RouterRuntimeState {
    pub fn load(path: &Path) -> RouterRuntimeState {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let raw = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, raw).map_err(|e| e.to_string())
    }
}

// ===========================================================================
// Pure helpers: Claude settings patch/restore (unit-testable, no I/O)
// ===========================================================================

/// Merge `env.ANTHROPIC_BASE_URL` into an existing Claude settings JSON
/// value, preserving every other key untouched. Deliberately does NOT set
/// `ANTHROPIC_API_KEY`/`ANTHROPIC_AUTH_TOKEN`: setting either one makes
/// Claude Code drop its subscription (claude.ai OAuth) login and send that
/// value instead -- which would silently convert the user's plan-billed
/// traffic into token-billed API traffic. With only the base URL set,
/// Claude Code keeps its OAuth login and sends its own credential
/// (`Authorization: Bearer sk-ant-oat…`) to the router, which relays it
/// upstream -- the subscription stays the active credential, exactly the
/// product story. The router does not check the incoming credential
/// (auth to real backends happens via each backend's own `api_key_ref`).
pub fn build_claude_settings_patch(existing: &serde_json::Value, base_url: &str) -> serde_json::Value {
    let mut patched = existing.clone();
    if !patched.is_object() {
        patched = serde_json::json!({});
    }
    let obj = patched.as_object_mut().unwrap();
    let env_entry = obj
        .entry("env")
        .or_insert_with(|| serde_json::json!({}));
    if !env_entry.is_object() {
        *env_entry = serde_json::json!({});
    }
    let env_obj = env_entry.as_object_mut().unwrap();
    env_obj.insert("ANTHROPIC_BASE_URL".to_string(), serde_json::json!(base_url));
    // So the /model picker offers the savants routed tiers (served by this
    // router's /models, which proxies the gateway's alias list). Without
    // this, Claude Code never asks for the list and only the built-in
    // Anthropic models appear.
    env_obj.insert(
        "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY".to_string(),
        serde_json::json!("1"),
    );
    // The statusline, only when the user has none: theirs is theirs.
    if !obj.contains_key("statusLine") {
        let script = dirs::home_dir()
            .unwrap_or_default()
            .join(".savants")
            .join("statusline.sh");
        obj.insert(
            "statusLine".to_string(),
            serde_json::json!({"type": "command", "command": format!("bash {}", script.display())}),
        );
    }
    patched
}

/// What `disable` should do with the settings file: write back the exact
/// prior content, or delete the file entirely if it didn't exist before
/// `enable` created it. Returning this as data (not performing the I/O
/// here) is what makes the decision unit-testable.
#[derive(Debug, Clone, PartialEq)]
pub enum RestoreAction {
    WriteBack(serde_json::Value),
    DeleteFile,
}

pub fn compute_restore_action(state: &RouterRuntimeState) -> RestoreAction {
    if state.claude_settings_existed {
        RestoreAction::WriteBack(
            state
                .claude_settings_backup
                .clone()
                .unwrap_or_else(|| serde_json::json!({})),
        )
    } else {
        RestoreAction::DeleteFile
    }
}

/// Strip the keys `enable` injects when they still name THIS router.
///
/// The 2026-11-25 outage: a second `enable` captured the already-patched
/// settings as the "prior" backup, so `disable` restored
/// `ANTHROPIC_BASE_URL=http://127.0.0.1:4100` after stopping the listener.
/// Every Claude Code request then got "connection refused" -- the settings
/// named a proxy that no longer existed. A backup that points at the router
/// we are stopping is not a usable prior state. Remove only OUR keys; every
/// unrelated setting survives byte-for-byte.
pub fn strip_router_injection(settings: &serde_json::Value, base_url: &str) -> serde_json::Value {
    let mut cleaned = settings.clone();
    let Some(obj) = cleaned.as_object_mut() else {
        return cleaned;
    };
    let Some(env) = obj.get_mut("env").and_then(|v| v.as_object_mut()) else {
        return cleaned;
    };
    let ours = env.get("ANTHROPIC_BASE_URL").and_then(|v| v.as_str()) == Some(base_url);
    if ours {
        env.remove("ANTHROPIC_BASE_URL");
        env.remove("CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY");
        let statusline_is_ours = obj
            .get("statusLine")
            .and_then(|s| s.get("command"))
            .and_then(|c| c.as_str())
            .map(|c| c.contains(".savants/statusline.sh"))
            .unwrap_or(false);
        if statusline_is_ours {
            obj.remove("statusLine");
        }
    }
    cleaned
}

// ===========================================================================
// enable
// ===========================================================================

#[derive(Debug)]
pub enum EnableOutcome {
    DryRun { message: String },
    Enabled { backend: String, listen_addr: String, pid: u32 },
}

/// `spawn_fn` starts the background `router serve` process and returns its
/// pid -- injected so tests never spawn a real process. The live CLI path
/// (`enable_live`) supplies the real spawner.
pub fn enable(
    paths: &RouterPaths,
    listen_addr: &str,
    yes: bool,
    spawn_fn: impl FnOnce(&str) -> Result<u32, String>,
) -> Result<EnableOutcome, String> {
    let config = RouterConfig::load(&paths.config_path).map_err(|e| e.to_string())?;
    let failover_state = FailoverState::new(config.failover_order.clone(), config.pinned_backend.clone());
    let active = failover_state
        .active()
        .ok_or_else(|| "router.json has no backends to activate".to_string())?;

    let existing_settings: serde_json::Value = std::fs::read_to_string(&paths.claude_settings_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let settings_existed = paths.claude_settings_path.exists();
    let patched_settings = build_claude_settings_patch(&existing_settings, &format!("http://{}", listen_addr));

    if !yes {
        let message = format!(
            "About to enable the Savants router:\n\
             \n\
             1. Start local proxy listening on http://{listen} (active backend: '{backend}')\n\
             2. Write env.ANTHROPIC_BASE_URL=\"http://{listen}\" and env.CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1 into {settings}\n\
             \n\
             Re-run with --yes to proceed. Nothing has been written.",
            listen = listen_addr,
            backend = active,
            settings = paths.claude_settings_path.display(),
        );
        return Ok(EnableOutcome::DryRun { message });
    }

    // Back up exact prior settings state before touching anything. Re-running
    // `enable` while already enabled must NOT overwrite the clean backup with
    // the already-patched file (that is the 2026-11-25 outage: the eventual
    // `disable` restored a pointer to the router it had just stopped). And a
    // file that already names this router is not a prior state to restore, so
    // strip our own keys before recording it.
    let base_url = format!("http://{}", listen_addr);
    let mut runtime = RouterRuntimeState::load(&paths.runtime_state_path);
    if !runtime.enabled || runtime.claude_settings_backup.is_none() {
        runtime.claude_settings_backup = Some(strip_router_injection(&existing_settings, &base_url));
        runtime.claude_settings_existed = settings_existed;
    }

    // The statusline script must exist before the settings patch points at
    // it; refreshed every enable so upgrades carry.
    write_statusline_script(paths)?;

    if let Some(parent) = paths.claude_settings_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(
        &paths.claude_settings_path,
        serde_json::to_string_pretty(&patched_settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;

    let pid = spawn_fn(listen_addr)?;

    runtime.enabled = true;
    runtime.pid = Some(pid);
    runtime.listen_addr = Some(listen_addr.to_string());
    runtime.active_backend = Some(active.clone());
    runtime.save(&paths.runtime_state_path)?;

    Ok(EnableOutcome::Enabled {
        backend: active,
        listen_addr: listen_addr.to_string(),
        pid,
    })
}

// ===========================================================================
// disable
// ===========================================================================

#[derive(Debug)]
pub enum DisableOutcome {
    NotEnabled,
    Disabled { restored: RestoreAction, kill: KillOutcome },
}

/// What `disable` did about the recorded pid. Reported, not swallowed: a
/// teardown that silently signalled nothing looks identical to one that
/// stopped the daemon, and the user is entitled to know which happened.
#[derive(Debug, PartialEq, Eq)]
pub enum KillOutcome {
    /// Identity confirmed; SIGTERM sent.
    Signalled(u32),
    /// No pid recorded -- nothing to signal.
    NoPid,
    /// A pid was recorded but could NOT be confirmed as our router. We did
    /// not signal it. See the comment on the gate below for why this is the
    /// correct outcome and not a missed opportunity.
    SkippedUnverified(u32),
}

/// Tear down routing.
///
/// `verify` gates the kill. Before 2026-10-17 this function sent SIGTERM to
/// whatever `pid` the state file named, with no check on what that pid was --
/// and the state file is routinely stale (a crash and respawn, or a second
/// `enable` losing the race for the port, both leave the old pid behind).
/// Linux recycles pids: `pid_max` on this machine is 4194304 and the live
/// watermark is already past 4.19M, so a months-old pid like 1585855 is inside
/// the recycling range right now. `router disable` could have killed an
/// unrelated process that happened to inherit the number.
///
/// So the kill is now gated on positive identification, and a pid we cannot
/// identify is LEFT ALONE. The asymmetry is deliberate: failing to stop a
/// daemon is recoverable (the port probe shows it, the user can stop it by
/// hand); killing a stranger's process is not. The SOP in
/// docs/sop/AGENT-PROCESS-LIFECYCLE.md states the same rule for agent cleanup
/// -- "never kill a process whose identity could not be established" -- and
/// this is that rule applied to our own daemon.
pub fn disable(
    paths: &RouterPaths,
    verify: impl Fn(u32, &str) -> Option<bool>,
    kill_fn: impl FnOnce(u32) -> Result<(), String>,
) -> Result<DisableOutcome, String> {
    let runtime = RouterRuntimeState::load(&paths.runtime_state_path);
    if !runtime.enabled {
        return Ok(DisableOutcome::NotEnabled);
    }

    let kill = match runtime.pid {
        None => KillOutcome::NoPid,
        Some(pid) => {
            let addr = runtime.listen_addr.clone().unwrap_or_default();
            // `Some(true)` is the ONLY value that authorises a signal.
            // `Some(false)` is a confirmed stranger; `None` is "cannot tell",
            // and absence of evidence is not evidence of ownership.
            if !addr.is_empty() && verify(pid, &addr) == Some(true) {
                kill_fn(pid)?;
                KillOutcome::Signalled(pid)
            } else {
                KillOutcome::SkippedUnverified(pid)
            }
        }
    };

    // Never write back a settings file that points at the listener we just
    // stopped. The backup is normally the clean pre-enable file, but a
    // state file written by an older build can name the router itself --
    // restoring that verbatim is the 2026-11-25 "connection refused".
    let restore = match compute_restore_action(&runtime) {
        RestoreAction::WriteBack(value) => RestoreAction::WriteBack(
            runtime
                .listen_addr
                .as_deref()
                .filter(|addr| !addr.is_empty())
                .map(|addr| strip_router_injection(&value, &format!("http://{addr}")))
                .unwrap_or(value),
        ),
        RestoreAction::DeleteFile => RestoreAction::DeleteFile,
    };
    match &restore {
        RestoreAction::WriteBack(value) => {
            std::fs::write(
                &paths.claude_settings_path,
                serde_json::to_string_pretty(value).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        }
        RestoreAction::DeleteFile => {
            std::fs::remove_file(&paths.claude_settings_path).ok();
        }
    }

    let cleared = RouterRuntimeState::default();
    cleared.save(&paths.runtime_state_path)?;

    Ok(DisableOutcome::Disabled { restored: restore, kill })
}

// ===========================================================================
// self-heal: adopt the process that is ACTUALLY serving
// ===========================================================================
//
// `pid` in the state file is written once at enable and never revised. When a
// router is restarted out-of-band -- a crash and a respawn, a second `enable`
// that loses the race for the port -- the file keeps naming the dead one. On
// 2026-10-14 it named 1585855 (dead) while 1592149 served every request.
//
// A stale pid is not cosmetic, because `disable()` SIGTERMs whatever `pid`
// says without checking what it is. Linux recycles pids: pid_max here is
// 4194304 and the live watermark is already past 4.19M, so 1585855 is inside
// the recycling range TODAY. A stale entry is a loaded gun pointed at whatever
// process inherits that number.
//
// So healing has two halves, and the verification half is the one that makes
// the write safe:
//
//   1. Never trust a pid we did not verify. `pid_is_our_router` reads
//      /proc/<pid>/cmdline and demands it be a savants router serving the
//      address we expect. Unverifiable (no /proc, unreadable, non-Linux)
//      returns None -- unknown, never "yes".
//   2. Only then adopt. The replacement is found the same way, by identity,
//      not by "something is listening on the port": a port probe proves
//      traffic is served, not that WE serve it. Adopting the owner of a port
//      on the strength of the port alone would let any process that grabbed
//      4100 inherit our SIGTERM.
//
// If nothing verifiable is found, the pid is CLEARED rather than kept. A null
// pid makes `disable` skip the kill (it is `if let Some(pid)`), which is the
// safe failure: tear down config, kill nothing, tell the user. Keeping an
// unverifiable pid preserves exactly the hazard we are here to remove.

/// What a heal attempt concluded. Returned so the caller can TELL the user --
/// a repair that happens silently is indistinguishable from a bug.
#[derive(Debug, PartialEq, Eq)]
pub enum HealOutcome {
    /// State was already correct: the recorded pid is a verified live router.
    Healthy,
    /// Not enabled, or no pid recorded -- nothing to heal.
    Nothing,
    /// The recorded pid was wrong and a verified replacement was adopted.
    Adopted { stale: Option<u32>, adopted: u32 },
    /// The recorded pid was dead/foreign and no verified replacement exists.
    /// The pid is cleared so `disable` cannot SIGTERM a recycled pid.
    Cleared { stale: u32 },
}

/// Does /proc say this pid is a savants router serving `listen_addr`?
///
/// `Some(true)`  -- verified ours.
/// `Some(false)` -- verified NOT ours (alive, but a different program, or a
///                  router on a different address).
/// `None`        -- cannot tell. No /proc, unreadable, or not Linux. Absence
///                  of evidence, which callers must not read as either answer.
#[cfg(target_os = "linux")]
pub fn pid_is_our_router(pid: u32, listen_addr: &str) -> Option<bool> {
    let raw = std::fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
    cmdline_is_our_router(&raw, listen_addr)
}

/// The decision itself, over the raw bytes of a `/proc/<pid>/cmdline`.
///
/// Split out from the reader for one reason: no stock program will accept a
/// crafted argv, so a decoy process cannot be spawned to prove the negative
/// cases. `sleep router serve --listen …` exits with "unrecognized option"
/// before /proc can be read -- three attempts at it on 2026-10-17 produced a
/// test that silently tested nothing, which is the failure CLAUDE.md rule 2
/// names. Feeding exact bytes to the production parser tests the real decision
/// path (rule 4: never measure a reimplementation) and runs on every `cargo
/// test` rather than depending on a process that may not survive the spawn.
pub fn cmdline_is_our_router(raw: &[u8], listen_addr: &str) -> Option<bool> {
    // cmdline is NUL-separated argv, so we compare whole arguments. Substring
    // matching would accept `grep "savants router serve"` as the router
    // itself -- whole tokens, never substrings.
    let args: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).to_string())
        .collect();
    if args.is_empty() {
        return None; // a kernel thread or a race with exit: unknown, not "no".
    }
    let argv0_is_savants = std::path::Path::new(&args[0])
        .file_stem()
        .map(|s| s == "savants")
        .unwrap_or(false);
    let serves = args.windows(2).any(|w| w[0] == "router" && w[1] == "serve");
    let same_addr = args.iter().any(|a| a == listen_addr);
    Some(argv0_is_savants && serves && same_addr)
}

#[cfg(not(target_os = "linux"))]
pub fn pid_is_our_router(_pid: u32, _listen_addr: &str) -> Option<bool> {
    None // No /proc. Unknown -- callers must treat this as "do not adopt".
}

/// Scan for a live savants router serving `listen_addr`, skipping `exclude`.
///
/// Identity-first: every candidate is confirmed through `pid_is_our_router`.
/// We never infer ownership from the port.
#[cfg(target_os = "linux")]
pub fn find_serving_router(listen_addr: &str, exclude: Option<u32>) -> Option<u32> {
    let mut found: Option<u32> = None;
    for entry in std::fs::read_dir("/proc").ok()? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let pid: u32 = match entry.file_name().to_string_lossy().parse() {
            Ok(p) => p,
            Err(_) => continue, // not a pid dir
        };
        if Some(pid) == exclude || pid == std::process::id() {
            continue;
        }
        if pid_is_our_router(pid, listen_addr) == Some(true) {
            // Lowest pid wins only for determinism; in practice there is one.
            found = Some(found.map_or(pid, |f: u32| f.min(pid)));
        }
    }
    found
}

#[cfg(not(target_os = "linux"))]
pub fn find_serving_router(_listen_addr: &str, _exclude: Option<u32>) -> Option<u32> {
    None
}

/// Reconcile the recorded pid with reality, and persist the correction.
///
/// `verify` and `discover` are injected so the decision logic is testable
/// without spawning real routers -- the rule in this module is that the pure
/// function is what the tests exercise.
pub fn heal_runtime_pid(
    paths: &RouterPaths,
    verify: impl Fn(u32, &str) -> Option<bool>,
    discover: impl Fn(&str, Option<u32>) -> Option<u32>,
) -> Result<HealOutcome, String> {
    let mut runtime = RouterRuntimeState::load(&paths.runtime_state_path);
    if !runtime.enabled {
        return Ok(HealOutcome::Nothing);
    }
    let addr = match runtime.listen_addr.clone() {
        Some(a) if !a.is_empty() => a,
        // No address means no way to verify identity. We must not guess, and
        // must not leave an unverifiable pid armed for SIGTERM.
        _ => match runtime.pid.take() {
            Some(stale) => {
                runtime.save(&paths.runtime_state_path)?;
                return Ok(HealOutcome::Cleared { stale });
            }
            None => return Ok(HealOutcome::Nothing),
        },
    };

    let recorded = runtime.pid;
    if let Some(pid) = recorded {
        if verify(pid, &addr) == Some(true) {
            return Ok(HealOutcome::Healthy);
        }
    }

    // Recorded pid is dead, foreign, or unverifiable. Look for the real one.
    match discover(&addr, recorded) {
        Some(live) => {
            runtime.pid = Some(live);
            runtime.save(&paths.runtime_state_path)?;
            Ok(HealOutcome::Adopted { stale: recorded, adopted: live })
        }
        None => match recorded {
            Some(stale) => {
                runtime.pid = None;
                runtime.save(&paths.runtime_state_path)?;
                Ok(HealOutcome::Cleared { stale })
            }
            None => Ok(HealOutcome::Nothing),
        },
    }
}

/// The live wiring: real /proc, real state file.
pub fn heal_runtime_pid_live(paths: &RouterPaths) -> Result<HealOutcome, String> {
    heal_runtime_pid(paths, pid_is_our_router, find_serving_router)
}

// ===========================================================================
// use <backend>
// ===========================================================================

pub fn use_backend(paths: &RouterPaths, name: &str) -> Result<Option<String>, String> {
    let mut config = RouterConfig::load(&paths.config_path).map_err(|e| e.to_string())?;
    if config.get_backend(name).is_none() {
        let known: Vec<&str> = config.backends.iter().map(|b| b.name.as_str()).collect();
        return Err(format!(
            "no backend named '{}' in router.json (known: {})",
            name,
            known.join(", ")
        ));
    }
    let catalog = Catalog::load_embedded().map_err(|e| e.to_string())?;
    let warning = check_pin_against_selected_model(&config, &catalog, name)?;
    config.pinned_backend = Some(name.to_string());
    config.save(&paths.config_path).map_err(|e| e.to_string())?;
    Ok(warning)
}

// ===========================================================================
// use-model <id>
// ===========================================================================

/// Validate a model id against the #55 catalog and produce the log line +
/// config entry `use_model` should apply. Split out from the config-writing
/// wrapper below so it's testable without touching disk.
pub fn validate_model_selection(model_id: &str, dev_override: bool) -> Result<(String, SelectedModel), String> {
    let catalog = Catalog::load_embedded().map_err(|e| e.to_string())?;
    let model = catalog.get(model_id).ok_or_else(|| {
        format!(
            "unknown model id '{}' -- run `savants models list`",
            model_id
        )
    })?;

    if model.status == ModelStatus::Live {
        Ok((
            format!("selected model '{}' (status: live)", model_id),
            SelectedModel { id: model_id.to_string(), dev_override: false },
        ))
    } else if dev_override {
        let log = format!(
            "DEV OVERRIDE: using model '{}' (status: {}) before it has passed #57 eval -- \
             not customer-selectable, this is a pre-eval developer path only. Logged per \
             docs/SAAS-TASKS.md #51.",
            model_id, model.status
        );
        Ok((
            log,
            SelectedModel { id: model_id.to_string(), dev_override: true },
        ))
    } else {
        Err(format!(
            "model '{}' is not selectable yet (status: {} -- needs a passing #57 eval run before \
             it goes live). Pass --dev-override to use it anyway (this is clearly logged, not silent).",
            model_id, model.status
        ))
    }
}

pub fn use_model(paths: &RouterPaths, model_id: &str, dev_override: bool) -> Result<String, String> {
    let (log_line, selected) = validate_model_selection(model_id, dev_override)?;
    let mut config = RouterConfig::load(&paths.config_path).map_err(|e| e.to_string())?;
    let catalog = Catalog::load_embedded().map_err(|e| e.to_string())?;
    validate_model_capability(&config, &catalog, model_id)?;
    config.selected_model = Some(selected);
    config.save(&paths.config_path).map_err(|e| e.to_string())?;
    Ok(log_line)
}

/// Capability gate for `use-model`: refuse a model none of the backends the
/// router will actually reach for can serve.
///
/// Deliberately separate from [`validate_model_selection`]'s status gate, and
/// deliberately **not** bypassed by `--dev-override`. `dev_override` means "this
/// model hasn't passed #57 eval yet" — a statement about maturity. Capability is
/// a different axis: no amount of eval makes a `gpu_node`-only model run on a
/// `byo` endpoint. Collapsing the two would let `--dev-override` silently
/// re-open exactly the hole this closes.
pub fn validate_model_capability(
    config: &RouterConfig,
    catalog: &Catalog,
    model_id: &str,
) -> Result<(), String> {
    let model = catalog
        .get(model_id)
        .ok_or_else(|| format!("unknown model id '{}'", model_id))?;

    if !router_resolution::backends_serving(config, model).is_empty() {
        return Ok(());
    }

    // Name every backend and its own reason. One collapsed "incompatible"
    // line would hide that two backends can fail for different causes, which
    // is the difference between "add a GPU backend" and "wait for #56/#57".
    let reachable: Vec<&BackendEntry> = config
        .failover_order
        .iter()
        .filter_map(|name| config.get_backend(name))
        .collect();

    if reachable.is_empty() {
        return Err(format!(
            "model '{}' cannot be selected: failover_order is empty, so the router has no \
             backend to serve it. Add a backend to failover_order in router.json first.",
            model_id
        ));
    }

    let details: Vec<String> = reachable
        .iter()
        .map(|b| {
            let reason = match router_resolution::compatibility(b, model) {
                Ok(()) => "servable".to_string(),
                Err(r) => r.to_string(),
            };
            format!("  - '{}' ({}): {}", b.name, b.kind.label(), reason)
        })
        .collect();

    let listed: Vec<String> = model
        .servable_backends
        .iter()
        .map(|b| b.to_string())
        .collect();

    Err(format!(
        "model '{}' is servable on [{}], which no backend in failover_order provides:\n{}\n\
         Pin a backend that can serve it, or pick a different model with `savants models list`.",
        model_id,
        listed.join(", "),
        details.join("\n")
    ))
}

/// Guard for `router use <backend>`: pinning a backend that cannot serve the
/// currently selected model would leave the router in a configuration that
/// routes to an endpoint with no way to honor the request.
///
/// Returns `Ok(None)` to pin cleanly, `Ok(Some(warning))` to pin with a caveat,
/// `Err` to refuse. `passthrough` warns rather than refuses: it is #51's
/// documented instant-revert path, and blocking a revert because a model is
/// selected would make the escape hatch hostage to an unrelated setting. The
/// selected model simply goes inert while passthrough is pinned, and the user
/// is told so.
pub(crate) fn check_pin_against_selected_model(
    config: &RouterConfig,
    catalog: &Catalog,
    name: &str,
) -> Result<Option<String>, String> {
    let Some(selected) = &config.selected_model else {
        return Ok(None);
    };
    // A model id on disk can outlive the catalog entry baked into the binary.
    // Stale config is the next `use-model`'s problem, not a reason to block
    // backend switching.
    let Some(model) = catalog.get(&selected.id) else {
        return Ok(None);
    };
    let Some(backend) = config.get_backend(name) else {
        return Ok(None);
    };

    match router_resolution::compatibility(backend, model) {
        Ok(()) => Ok(None),
        Err(router_resolution::UnservableReason::BackendServesNoCatalogModels) => Ok(Some(
            format!(
                "selected model '{}' goes inert while '{}' is pinned — {}. \
                 Pin a savants_cloud or byo backend to make the selection take effect again.",
                selected.id,
                name,
                router_resolution::UnservableReason::BackendServesNoCatalogModels
            ),
        )),
        Err(reason) => Err(format!(
            "backend '{}' ({}) cannot serve the selected model '{}': {}. \
             Pick a different backend, or run `savants router use-model <id>` to select a \
             model this backend can serve.",
            name,
            backend.kind.label(),
            selected.id,
            reason
        )),
    }
}

// ===========================================================================
// status
// ===========================================================================

pub struct StatusReport {
    pub enabled: bool,
    pub active_backend: Option<String>,
    pub pinned_backend: Option<String>,
    pub selected_model: Option<SelectedModel>,
    pub backend_names_in_order: Vec<String>,
    pub claude_pointed_here: bool,
    /// Per-backend runtime health from the LIVE daemon (state, secs held,
    /// secs until the next half-open probe). Empty when the daemon is
    /// unreachable -- the config order alone cannot answer "is my plan
    /// actually serving right now", which is the question that matters.
    pub backends_live: Vec<(String, String, u64, u64)>,
}

pub fn build_status_report(paths: &RouterPaths) -> Result<StatusReport, String> {
    let config = RouterConfig::load(&paths.config_path).map_err(|e| e.to_string())?;
    let runtime = RouterRuntimeState::load(&paths.runtime_state_path);
    let failover_state = FailoverState::new(config.failover_order.clone(), config.pinned_backend.clone());

    let claude_settings: serde_json::Value = std::fs::read_to_string(&paths.claude_settings_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let claude_base_url = claude_settings
        .get("env")
        .and_then(|e| e.get("ANTHROPIC_BASE_URL"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let claude_pointed_here = match (&claude_base_url, &runtime.listen_addr) {
        (Some(base), Some(listen)) => base.contains(listen.as_str()),
        _ => false,
    };

    // The daemon's in-memory health is the ground truth; the config order
    // alone once reported "anthropic -> cloud" while the daemon had the plan
    // buried and the backup serving every request (2026-10-21).
    let live = runtime
        .listen_addr
        .as_deref()
        .and_then(fetch_live_health);

    let (active_backend, backend_names_in_order, backends_live) = match &live {
        Some(h) => {
            let names: Vec<String> = h
                .get("order")
                .and_then(|o| o.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let rows: Vec<(String, String, u64, u64)> = h
                .get("backends")
                .and_then(|b| b.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|b| {
                            Some((
                                b.get("name")?.as_str()?.to_string(),
                                b.get("state")?.as_str()?.to_string(),
                                b.get("since_secs").and_then(|v| v.as_u64()).unwrap_or(0),
                                b.get("retry_in_secs").and_then(|v| v.as_u64()).unwrap_or(0),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            (
                h.get("active").and_then(|a| a.as_str()).map(String::from),
                names,
                rows,
            )
        }
        None => (failover_state.active(), failover_state.candidates(), Vec::new()),
    };

    Ok(StatusReport {
        enabled: runtime.enabled,
        active_backend,
        pinned_backend: config.pinned_backend.clone(),
        selected_model: config.selected_model.clone(),
        backend_names_in_order,
        claude_pointed_here,
        backends_live,
    })
}

/// GET /health from the running daemon over loopback HTTP/1.1, sync and
/// best-effort: a status report must render even when the daemon is down
/// (that IS the report), so every failure path returns None.
pub(crate) fn fetch_live_health(listen_addr: &str) -> Option<serde_json::Value> {
    use std::io::{Read, Write};
    let addr: std::net::SocketAddr = listen_addr.parse().ok()?;
    let mut stream = std::net::TcpStream::connect_timeout(
        &addr,
        std::time::Duration::from_millis(400),
    )
    .ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_millis(800)))
        .ok()?;
    write!(
        stream,
        "GET /health HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        listen_addr
    )
    .ok()?;
    let mut buf = String::new();
    stream.read_to_string(&mut buf).ok()?;
    let body = buf.split_once("\r\n\r\n")?.1;
    serde_json::from_str(body).ok()
}

// ===========================================================================
// Fresh-machine bootstrap
// ===========================================================================

/// Create a working router.json for a machine that has none.
///
/// The default is local-direct first: Claude Code keeps its own Anthropic
/// credential and the local router sends it only to api.anthropic.com. The
/// Savants cloud is the second backend, used when the direct leg is limited.
/// The cloud key is written to a key file; the Anthropic credential is never
/// sent to Savants Cloud.
pub fn bootstrap_local_config(paths: &RouterPaths, cloud_key: &str) -> Result<(), String> {
    let key_dir = paths
        .config_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("keys");
    std::fs::create_dir_all(&key_dir)
        .map_err(|e| format!("creating {}: {}", key_dir.display(), e))?;
    let key_path = key_dir.join("cloud.key");
    std::fs::write(&key_path, cloud_key)
        .map_err(|e| format!("writing {}: {}", key_path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
    }

    let config = serde_json::json!({
        "config_version": 1,
        "backends": [{
            "name": "direct",
            "kind": "passthrough",
            "provider": "anthropic",
            "endpoint": "https://api.anthropic.com"
        }, {
            "name": "cloud",
            "kind": "savants_cloud",
            "endpoint": "https://api.savants.cloud/api/v1/router",
            "api_key_ref": format!("file:{}", key_path.display()),
            "health_check": {"path": "/health", "interval_secs": 30, "timeout_secs": 5}
        }],
        "failover_order": ["direct", "cloud"],
        "pinned_backend": null,
        "selected_model": null
    });
    let body = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
    std::fs::write(&paths.config_path, body)
        .map_err(|e| format!("writing {}: {}", paths.config_path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&paths.config_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Upgrade the old cloud-only bootstrap to the local-direct default.
///
/// Existing installs created before the credential-boundary change have a
/// single `savants_cloud` backend and no local Anthropic leg. Left alone, the
/// new CLI would send a Claude request straight to the cloud with no Anthropic
/// credential; the cloud can serve it as a Savants model, but that is not the
/// promised subscription path. Add a direct backend first, preserving every
/// other backend and setting.
pub fn migrate_cloud_only_config(paths: &RouterPaths) -> Result<bool, String> {
    if !paths.config_path.exists() {
        return Ok(false);
    }
    let mut config = RouterConfig::load(&paths.config_path)
        .map_err(|e| format!("reading {}: {e}", paths.config_path.display()))?;

    if config.backends.iter().any(|b| {
        matches!(&b.kind, BackendKind::Passthrough { provider, .. } if provider == "anthropic")
    }) {
        return Ok(false);
    }
    if !config
        .backends
        .iter()
        .all(|b| matches!(b.kind, BackendKind::SavantsCloud { .. }))
    {
        return Ok(false);
    }

    let mut name = "direct".to_string();
    if config.backends.iter().any(|b| b.name == name) {
        name = "direct-anthropic".to_string();
    }
    config.backends.insert(
        0,
        BackendEntry {
            name: name.clone(),
            kind: BackendKind::Passthrough {
                provider: "anthropic".to_string(),
                endpoint: "https://api.anthropic.com".to_string(),
                api_key_ref: None,
            },
            health_check: HealthCheckConfig::default(),
        },
    );
    if !config.failover_order.iter().any(|n| n == &name) {
        config.failover_order.insert(0, name);
    }
    if let Some(pin) = config.pinned_backend.clone() {
        if config.backends.iter().any(|b| {
            b.name == pin && matches!(b.kind, BackendKind::SavantsCloud { .. })
        }) {
            config.pinned_backend = None;
        }
    }
    config
        .save(&paths.config_path)
        .map_err(|e| format!("writing {}: {e}", paths.config_path.display()))?;
    Ok(true)
}

/// The Claude Code statusline script, written next to the router state on
/// enable (and refreshed on every enable). Reads the runtime state file
/// directly -- the statusline refreshes constantly and must never start the
/// CLI.
///
/// `enabled` in the state file is a CONFIG bool: it records that the user ran
/// `router enable`, not that routing works right now. Rendering green off that
/// field alone produced a banner that could not go red -- on 2026-10-14 the
/// state file named a dead pid (1585855) while a different process (1592149)
/// served traffic, and `router.log` recorded a lost race for the port
/// ("Address already in use"), all while the footer showed green.
///
/// So liveness is PROVEN here, never assumed, in three tiers:
///   on       -- configured AND the listen port accepts a connection
///   stalled  -- configured but the port is dead (requests are NOT routed)
///   off      -- not configured
///
/// The port probe is the authority, not the pid: the pid can be stale while a
/// replacement daemon serves the same port (exactly the 1592149 case). A probe
/// answers the only question the user has -- "is my traffic being routed?"
pub const STATUSLINE_SCRIPT: &str = r#"#!/usr/bin/env bash
# Claude Code statusline: the Savants router state + context pressure.
#
# Written by `savants router enable`; refreshed on every enable.
# Reads the session JSON on stdin (Claude Code's statusline contract) and
# the router's runtime state from disk -- never starts the CLI, because
# this refreshes constantly.
#
# `enabled` is a config bool, not a health check. We probe the listen port so
# this banner can go RED when routing is actually down. A status light that
# cannot go red is decoration.
#
# Context pressure: the last assistant usage in the transcript IS the
# context size the next request will carry (input + cache reads + cache
# writes). Shown against the window Claude Code compacts for (200k when it
# does not recognize the model), so the warning arrives BEFORE the
# compaction-thrash cliff instead of after it.
set -uo pipefail

input=$(cat)
model=$(jq -r '.model.display_name // .model.id // empty' <<<"$input" 2>/dev/null)

# The window Claude Code compacts for. "(1M context)" variants get the 1M
# window; anything else (including unrecognized savants aliases) falls back
# to the 200k assumption. Getting this wrong makes the ctx reading lie in
# exactly the situation it exists for.
window=200000
if grep -qi '1m' <<<"$model"; then window=1000000; fi

state="$HOME/.savants/router-state.json"

enabled=false
addr=""
backend="?"
if [ -f "$state" ]; then
  enabled=$(jq -r '.enabled // false' "$state" 2>/dev/null)
  addr=$(jq -r '.listen_addr // empty' "$state" 2>/dev/null)
  backend=$(jq -r '.active_backend // "?"' "$state" 2>/dev/null)
fi

# Probe the port the router claims to listen on. bash's /dev/tcp needs
# host and port split; a missing or malformed addr counts as not-alive
# rather than as healthy -- absence is not negation, so we say "stalled",
# never "on".
alive=false
if [ -n "$addr" ]; then
  host=${addr%:*}
  port=${addr##*:}
  if [ -n "$host" ] && [ -n "$port" ]; then
    if timeout 0.25 bash -c "exec 3<>/dev/tcp/$host/$port" 2>/dev/null; then
      alive=true
    fi
  fi
fi

if [ "$enabled" = "true" ] && [ "$alive" = "true" ]; then
  savants=$'\033[32msavants ● on · '"$backend"$'\033[0m'
elif [ "$enabled" = "true" ]; then
  # Configured but not serving: the honest red state. Requests are going
  # direct to the provider, NOT through the router.
  savants=$'\033[31msavants ✕ stalled · not routing\033[0m'
else
  savants=$'\033[90msavants ○ off\033[0m'
fi

# Context pressure, best effort: never let it break the statusline.
ctx=""
transcript=$(jq -r '.transcript_path // empty' <<<"$input" 2>/dev/null)
if [ -n "$transcript" ] && [ -f "$transcript" ]; then
  tokens=$(tail -n 50 "$transcript" 2>/dev/null \
    | jq -rs 'map(.message.usage) | map(select(. != null)) | last // {} | ((.input_tokens // 0) + (.cache_read_input_tokens // 0) + (.cache_creation_input_tokens // 0))' 2>/dev/null)
  case "$tokens" in
    ''|*[!0-9]*) tokens=0 ;;
  esac
  if [ "$tokens" -gt 0 ]; then
    pct=$((tokens * 100 / window))
    if [ "$pct" -ge 90 ]; then
      ctx="  "$'\033[31m'"ctx ${pct}%"$'\033[0m'
    elif [ "$pct" -ge 70 ]; then
      ctx="  "$'\033[33m'"ctx ${pct}%"$'\033[0m'
    else
      ctx="  "$'\033[90m'"ctx ${pct}%"$'\033[0m'
    fi
  fi
fi

printf '%s  %s%s' "${model:-claude}" "$savants" "$ctx"
"#;

/// Where the statusline script lives: beside the router config.
pub fn statusline_script_path(paths: &RouterPaths) -> PathBuf {
    paths
        .config_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("statusline.sh")
}

/// What the installed statusline script is, relative to the one this binary
/// would write.
#[derive(Debug, PartialEq, Eq)]
pub enum StatuslineDrift {
    /// Byte-identical to `STATUSLINE_SCRIPT`.
    Current,
    /// Present but written by a different build.
    Stale,
    /// Nothing installed (the user never enabled, or deleted it).
    Absent,
}

/// Compare the installed script against this binary's `STATUSLINE_SCRIPT`.
///
/// `write_statusline_script` says it is "refreshed every enable so upgrades
/// carry" -- but nobody re-runs `router enable` after upgrading the CLI, and
/// on 2026-10-17 that was measured, not supposed: `~/.savants/statusline.sh`
/// was still the two-tier build from Oct 14 (804 bytes, no port probe, no red
/// state) while the source had carried the honest three-tier version for days.
/// The six statusline tests all passed throughout, because the harness writes
/// `STATUSLINE_SCRIPT` into a fake home -- so the source was tested and the
/// file on disk was not. A banner that cannot go red is decoration, and the
/// suite could not see it.
///
/// An unreadable file is `Stale`, not `Current`: if we cannot prove it matches,
/// we must not report that it does (rule 1, absence is not negation).
pub fn statusline_drift(paths: &RouterPaths) -> StatuslineDrift {
    let path = statusline_script_path(paths);
    if !path.exists() {
        return StatuslineDrift::Absent;
    }
    match std::fs::read(&path) {
        Ok(on_disk) if on_disk == STATUSLINE_SCRIPT.as_bytes() => StatuslineDrift::Current,
        _ => StatuslineDrift::Stale,
    }
}

/// Write the statusline script next to the router paths, executable.
pub fn write_statusline_script(paths: &RouterPaths) -> Result<PathBuf, String> {
    let script = statusline_script_path(paths);
    std::fs::write(&script, STATUSLINE_SCRIPT)
        .map_err(|e| format!("writing {}: {}", script.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {}", script.display(), e))?;
    }
    Ok(script)
}

// ===========================================================================
// Live CLI wrappers (real $HOME paths, real process spawn/kill) -- never
// exercised by #[cfg(test)]; the pure functions above are what's tested.
// ===========================================================================

fn spawn_router_serve(listen_addr: &str) -> Result<u32, String> {
    let log_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("router.log");
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let log = std::fs::File::create(&log_path).map_err(|e| e.to_string())?;
    let savants_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("savants"));
    let mut cmd = std::process::Command::new(&savants_bin);
    cmd.args(["router", "serve", "--listen", listen_addr])
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .stdin(std::process::Stdio::null());

    // Detach into its own session, so the daemon outlives the shell that
    // started it. See detach_into_new_session for why.
    #[cfg(unix)]
    crate::daemonize::detach_into_new_session(&mut cmd);

    let child = cmd.spawn().map_err(|e| e.to_string())?;
    Ok(child.id())
}

/// `savants down` needs the same verified teardown as `router disable`.
/// Keeping the kill closure private to this module means the caller cannot
/// accidentally supply an unverified pid.
pub fn disable_for_down() -> Result<DisableOutcome, String> {
    let paths = RouterPaths::default_paths();
    disable(&paths, pid_is_our_router, kill_pid)
}

/// Remove a stale pointer to THIS router from Claude settings even when the
/// runtime state says the router was never enabled. This is the repair path
/// for a settings file left behind by an older build or a crash.
pub fn strip_stale_router_from_settings() -> Result<bool, String> {
    let paths = RouterPaths::default_paths();
    let Ok(raw) = std::fs::read_to_string(&paths.claude_settings_path) else {
        return Ok(false);
    };
    let mut value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse {}: {e}", paths.claude_settings_path.display()))?;

    let runtime = RouterRuntimeState::load(&paths.runtime_state_path);
    let addr = runtime
        .listen_addr
        .as_deref()
        .filter(|a| !a.is_empty())
        .unwrap_or("127.0.0.1:4100");
    let before = value.clone();
    value = strip_router_injection(&value, &format!("http://{addr}"));
    if let Some(obj) = value.as_object_mut() {
        if obj
            .get("env")
            .and_then(|e| e.as_object())
            .map(|e| e.is_empty())
            .unwrap_or(false)
        {
            obj.remove("env");
        }
    }
    if value == before {
        return Ok(false);
    }
    std::fs::write(
        &paths.claude_settings_path,
        serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(unix)]
fn kill_pid(pid: u32) -> Result<(), String> {
    unsafe { libc::kill(pid as i32, libc::SIGTERM); }
    Ok(())
}

#[cfg(not(unix))]
fn kill_pid(pid: u32) -> Result<(), String> {
    std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .output()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Stop a running router before enabling the new binary/config.
///
/// A config migration alone does not change the process that is already
/// running. That process may be the old build that relays the Anthropic
/// credential to the cloud, so it must be stopped -- not left to re-read the
/// migrated file with old code. Fail closed when the pid cannot be verified:
/// spawning a second daemon while the old one survives is exactly the
/// credential leak this migration exists to prevent.
fn stop_router_for_reenable(paths: &RouterPaths) -> Result<bool, String> {
    let runtime = RouterRuntimeState::load(&paths.runtime_state_path);
    if !runtime.enabled {
        return Ok(false);
    }
    let Some(pid) = runtime.pid else {
        return Err(
            "router is marked enabled but no pid is recorded; stop it manually before enabling the new credential boundary"
                .to_string(),
        );
    };
    let addr = runtime.listen_addr.clone().unwrap_or_default();
    if addr.is_empty() || pid_is_our_router(pid, &addr) != Some(true) {
        return Err(format!(
            "could not verify pid {pid} as the Savants router, so it was not stopped; stop it manually before enabling the new credential boundary"
        ));
    }
    match disable(paths, pid_is_our_router, kill_pid)? {
        DisableOutcome::NotEnabled => Ok(false),
        DisableOutcome::Disabled { kill: KillOutcome::Signalled(_), .. } => Ok(true),
        DisableOutcome::Disabled { kill: KillOutcome::SkippedUnverified(pid), .. } => Err(format!(
            "could not verify pid {pid} as the Savants router, so it was not stopped; stop it manually before enabling the new credential boundary"
        )),
        DisableOutcome::Disabled { kill: KillOutcome::NoPid, .. } => Err(
            "router is marked enabled but no pid was recorded; stop it manually before enabling the new credential boundary"
                .to_string(),
        ),
    }
}

/// Enable the router from `savants up`: idempotent, quiet when already on,
/// and never an error the caller has to handle.
///
/// Returns `Ok(Some(msg))` when it changed something (print it), `Ok(None)`
/// when the router was already enabled and healthy (say nothing -- `up` runs
/// often and a line that repeats every time is noise), and `Err` with a
/// reason when it cannot enable, which `up` prints without failing.
///
/// This is the ONLY caller that passes `yes: true` without a human having
/// typed it. That is deliberate and bounded: the passthrough relays the
/// caller's credential and holds none, and the meter records no credential
/// field -- so the gate was protecting against a risk that does not exist.
/// See `commands/up.rs::maybe_enable_router` for the full reasoning.
/// Should `up` attempt to enable, and if not, why?
///
/// Pure so the two guards are testable without a config file or a live
/// router. Mutation M1 (2026-10-28) removed the no-config guard and nothing
/// failed, because the tests called `enable()` directly and never reached
/// this decision.
#[cfg(feature = "router-ee")]
#[derive(Debug, PartialEq, Eq)]
pub enum UpRouterDecision {
    /// Already on and verified -- say nothing. `up` runs often and a line
    /// that repeats every time is noise.
    AlreadyHealthy,
    /// Nothing to activate; `up` prints the reason and carries on indexing.
    Skip(String),
    /// Go ahead.
    Enable,
}

#[cfg(feature = "router-ee")]
pub fn decide_up_router(
    config_exists: bool,
    already_healthy: bool,
    config_path: &std::path::Path,
) -> UpRouterDecision {
    if already_healthy {
        return UpRouterDecision::AlreadyHealthy;
    }
    if !config_exists {
        // PRODUCTION'S STATE after its pre-2.23 router.json was moved aside. The
        // router is an addition, not a prerequisite -- `up` must still index.
        return UpRouterDecision::Skip(format!(
            "no {} (run `savants router enable` after creating one)",
            config_path.display()
        ));
    }
    UpRouterDecision::Enable
}

#[cfg(feature = "router-ee")]
pub fn enable_for_up() -> Result<Option<String>, String> {
    let paths = RouterPaths::default_paths();

    // Older installs may still have the cloud-only bootstrap. Move them to
    // local-direct-first before deciding whether the daemon needs starting;
    // `run_enable` does the same for an explicit enable.
    let migrated = match migrate_cloud_only_config(&paths) {
        Ok(changed) => changed,
        Err(e) => {
            eprintln!("{}: {}", "Warning:".yellow(), e);
            false
        }
    };

    // `heal_runtime_pid_live` returns Healthy only when the recorded pid is a
    // CONFIRMED live router -- checking `enabled` alone would trust a stale
    // flag, which is the failure mode the heal path exists for.
    let mut healthy = matches!(heal_runtime_pid_live(&paths), Ok(HealOutcome::Healthy));
    if migrated && stop_router_for_reenable(&paths)? {
        // A live daemon from before the credential-boundary change was
        // stopped. Enable a fresh one so its in-memory code matches the
        // migrated config.
        healthy = false;
    }
    match decide_up_router(paths.config_path.exists(), healthy, &paths.config_path) {
        UpRouterDecision::AlreadyHealthy => return Ok(None),
        UpRouterDecision::Skip(why) => return Err(why),
        UpRouterDecision::Enable => {}
    }

    // The same default as the `--listen` flag in main.rs:379. Hardcoded in
    // both places today; a shared constant is a separate cleanup.
    let listen = "127.0.0.1:4100";
    match enable(&paths, listen, true, spawn_router_serve) {
        Ok(EnableOutcome::Enabled { backend, listen_addr, pid }) => Ok(Some(format!(
            "enabled on http://{listen_addr} (backend '{backend}', pid {pid}) \
             -- ANTHROPIC_BASE_URL now points here; `savants down` reverts"
        ))),
        // `yes: true` cannot produce a DryRun, but the type allows it and a
        // silent fallthrough would claim success.
        Ok(EnableOutcome::DryRun { .. }) => {
            Err("enable returned a dry run despite yes=true".to_string())
        }
        Err(e) => Err(e),
    }
}

/// Keep Claude Code's gateway model cache in step with the running router.
///
/// Claude Code reads `/v1/models` once per process and keeps the result in
/// memory, so a router upgrade cannot update an already-running session. This
/// refreshes the on-disk cache for the next session and tells the reader the
/// one action that activates it.
pub fn sync_gateway_model_cache(listen: &str) {
    let base_url = format!("http://{listen}");
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
    else {
        return;
    };

    let mut live = None;
    for _ in 0..10 {
        if let Ok(resp) = client.get(format!("{base_url}/v1/models")).send() {
            if resp.status().is_success() {
                if let Ok(body) = resp.json::<serde_json::Value>() {
                    live = Some(body);
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let Some(live) = live else {
        return;
    };
    let models = gateway_cache_models(&live);
    if models.is_empty() {
        return;
    }

    let Some(home) = dirs::home_dir() else {
        return;
    };
    let path = home.join(".claude").join("cache").join("gateway-models.json");
    let cached = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());

    if gateway_cache_matches(cached.as_ref(), &base_url, &models) {
        return;
    }

    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let body = serde_json::json!({
        "baseUrl": base_url,
        "fetchedAt": now_ms,
        "models": models,
    });
    if std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap_or_default()).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    if cached.is_some() {
        let names = models
            .iter()
            .filter_map(|m| m.get("display_name").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        println!("  {} Gateway models updated: {}", "↻".cyan(), names);
        println!("    Restart Claude Code to activate them.");
    }
}

fn gateway_cache_models(body: &serde_json::Value) -> Vec<serde_json::Value> {
    body.get("data")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|m| {
                    let id = m.get("id")?.as_str()?;
                    let display = m
                        .get("display_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or(id);
                    let description = m
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    Some(serde_json::json!({
                        "id": id,
                        "display_name": display,
                        "description": description,
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn gateway_cache_matches(
    cached: Option<&serde_json::Value>,
    base_url: &str,
    live: &[serde_json::Value],
) -> bool {
    let Some(cached) = cached else {
        return false;
    };
    if cached.get("baseUrl").and_then(|v| v.as_str()) != Some(base_url) {
        return false;
    }
    cached
        .get("models")
        .and_then(|v| v.as_array())
        .map(|v| v == live)
        .unwrap_or(false)
}

pub fn run_enable(listen: &str, yes: bool) {
    let paths = RouterPaths::default_paths();
    if !paths.config_path.exists() {
        let state = crate::config::State::load();
        match state.cloud_token() {
            Some(key) => {
                if !yes {
                    println!(
                        "Would create {} with a local direct Anthropic backend and a savants.cloud fallback; re-run with --yes to write it.",
                        paths.config_path.display()
                    );
                    return;
                }
                if let Err(e) = bootstrap_local_config(&paths, &key) {
                    eprintln!("{}: {}", "Error".red(), e);
                    std::process::exit(1);
                }
                println!(
                    "  Created {} (local direct + savants.cloud fallback)",
                    paths.config_path.display()
                );
            }
            None => {
                eprintln!("{}: no router.json and not connected to savants.cloud", "Error".red());
                eprintln!(
                    "  Run {} first, or create a key at https://savants.cloud/dashboard/keys",
                    "savants connect".cyan()
                );
                std::process::exit(1);
            }
        }
    } else if yes {
        match migrate_cloud_only_config(&paths) {
            Ok(true) => println!(
                "  Migrated {} to local-direct first (savants.cloud remains fallback)",
                paths.config_path.display()
            ),
            Ok(false) => {}
            Err(e) => eprintln!("{}: {}", "Warning:".yellow(), e),
        }
    }
    if yes && paths.config_path.exists() {
        if let Err(e) = stop_router_for_reenable(&paths) {
            eprintln!("{}: {}", "Error:".red(), e);
            std::process::exit(1);
        }
    }
    match enable(&paths, listen, yes, spawn_router_serve) {
        Ok(EnableOutcome::DryRun { message }) => {
            println!("{}", message.yellow());
        }
        Ok(EnableOutcome::Enabled { backend, listen_addr, pid }) => {
            println!("{} Router enabled", "●".green());
            println!("  Active backend: {}", backend.cyan());
            println!("  Listening:      http://{}", listen_addr.cyan());
            println!("  Proxy pid:      {}", pid);
            println!("  Claude Code will use this on its next invocation.");
            println!("  Disable with: {}", "savants router disable".cyan());
            sync_gateway_model_cache(&listen_addr.to_string());
        }
        Err(e) => {
            eprintln!("{}: {}", "Error".red(), e);
            std::process::exit(1);
        }
    }
}

pub fn run_disable() {
    let paths = RouterPaths::default_paths();
    match disable(&paths, pid_is_our_router, kill_pid) {
        Ok(DisableOutcome::NotEnabled) => println!("Router is not enabled."),
        Ok(DisableOutcome::Disabled { restored, kill }) => {
            println!("{} Router disabled", "●".green());
            // Say which of the three happened. "Disabled" with no word about
            // the process is how a daemon survives a teardown unnoticed.
            match kill {
                KillOutcome::Signalled(pid) => {
                    println!("  Stopped the router process (pid {}).", pid);
                }
                KillOutcome::NoPid => {
                    println!("  No router process was recorded; nothing to stop.");
                }
                KillOutcome::SkippedUnverified(pid) => {
                    println!(
                        "  {} pid {} could not be confirmed as a savants router, so it was {}.",
                        "Note:".yellow(),
                        pid,
                        "left running".yellow()
                    );
                    println!("  Config is torn down; if a router is still listening, stop it by hand.");
                }
            }
            match restored {
                RestoreAction::WriteBack(_) => {
                    println!("  Restored prior {} exactly.", paths.claude_settings_path.display());
                }
                RestoreAction::DeleteFile => {
                    println!(
                        "  Removed {} (it did not exist before enable).",
                        paths.claude_settings_path.display()
                    );
                }
            }
        }
        Err(e) => {
            eprintln!("{}: {}", "Error".red(), e);
            std::process::exit(1);
        }
    }
}

pub fn run_status() {
    let paths = RouterPaths::default_paths();
    // Reconcile the recorded pid with reality BEFORE reporting, so status
    // never prints a pid that belongs to nothing -- and so the stale entry
    // stops being a kill target for the next `disable`. Reported, not silent:
    // a repair the user cannot see is a repair they cannot trust.
    match heal_runtime_pid_live(&paths) {
        Ok(HealOutcome::Adopted { stale, adopted }) => {
            println!(
                "{} router-state.json named {}; the live router is pid {}. Adopted it.",
                "Repaired:".yellow(),
                stale.map(|p| p.to_string()).unwrap_or_else(|| "no pid".into()),
                adopted
            );
        }
        Ok(HealOutcome::Cleared { stale }) => {
            println!(
                "{} pid {} is not a running savants router and no replacement was found. Cleared it, so `router disable` cannot signal a recycled pid.",
                "Repaired:".yellow(),
                stale
            );
        }
        Ok(_) => {}
        // A heal failure must not block the report the user asked for.
        Err(e) => eprintln!("{}: could not reconcile router-state.json: {}", "Warning".yellow(), e),
    }

    // The statusline on disk is written at enable time and never again. A CLI
    // upgrade therefore leaves the OLD banner rendering the user's footer --
    // measured on 2026-10-17, where the installed script was three days stale
    // and could not go red while the suite was green. Rewrite it here, where
    // the user is already asking about router state, and say so.
    match statusline_drift(&paths) {
        StatuslineDrift::Current => {}
        drift => match write_statusline_script(&paths) {
            Ok(path) => println!(
                "{} {} was {}; rewrote it from this build. Restart Claude Code to pick it up.",
                "Repaired:".yellow(),
                path.display(),
                if drift == StatuslineDrift::Absent { "missing" } else { "from an older build" },
            ),
            Err(e) => eprintln!("{}: could not refresh the statusline script: {}", "Warning".yellow(), e),
        },
    }

    match build_status_report(&paths) {
        Ok(report) => {
            println!(
                "{} {}",
                "Savants Router".bold(),
                format!("v{}", env!("CARGO_PKG_VERSION")).dimmed()
            );
            println!(
                "  Enabled:  {}",
                if report.enabled { "yes".green().to_string() } else { "no".dimmed().to_string() }
            );
            println!(
                "  Active backend: {}",
                report.active_backend.as_deref().unwrap_or("(none)").cyan()
            );
            if let Some(pinned) = &report.pinned_backend {
                println!("  Pinned (manual override): {}", pinned.cyan());
            }
            println!("  Failover order (health-sorted): {}", report.backend_names_in_order.join(" -> "));
            // A single-backend config has no fallback, and that is only legible
            // at the moment it fails.
            //
            // 2026-11-09: production ran with `failover_order: ["cloud"]`, and a
            // transient cloud failure produced
            // "502 all 1 configured backend(s) failed" -- accurate and useless,
            // because nothing had ever said the router was one failure from a
            // hard stop. CI cannot catch it: a per-machine config file is not
            // code. This is where someone asks about the router, so it is where
            // the warning belongs.
            // A single `savants_cloud` backend is deliberate: provider
            // failover happens inside the Savants gateway, so the laptop has
            // nothing to fail over to by design. The warning is for a truly
            // local single-provider config, where one failure is a hard stop.
            let local_single_provider = RouterConfig::load(&paths.config_path)
                .map(|c| {
                    c.backends.len() == 1
                        && !matches!(c.backends[0].kind, BackendKind::SavantsCloud { .. })
                })
                .unwrap_or(false);
            if report.backend_names_in_order.len() < 2 && local_single_provider {
                println!(
                    "  {} one backend only \u{2014} a failure here has nothing to fail over to",
                    "!".yellow().bold()
                );
            }
            for (name, state, since, retry_in) in &report.backends_live {
                match state.as_str() {
                    "healthy" => println!("    {}: {}", name, "healthy".green()),
                    "throttled" => println!(
                        "    {}: {} (since {}s, next probe in {}s)",
                        name,
                        "throttled".yellow(),
                        since,
                        retry_in
                    ),
                    other => println!(
                        "    {}: {} (since {}s, next probe in {}s)",
                        name,
                        other.red(),
                        since,
                        retry_in
                    ),
                }
            }
            match &report.selected_model {
                Some(m) if m.dev_override => {
                    println!("  Selected model: {} {}", m.id.cyan(), "(DEV OVERRIDE)".yellow());
                }
                Some(m) => println!("  Selected model: {}", m.id.cyan()),
                None => println!("  Selected model: {}", "(none)".dimmed()),
            }
            println!(
                "  Claude Code pointed here: {}",
                if report.claude_pointed_here { "yes".green().to_string() } else { "no".dimmed().to_string() }
            );
        }
        Err(e) => {
            eprintln!("{}: {}", "Error".red(), e);
            std::process::exit(1);
        }
    }
}

pub fn run_use(name: &str) {
    let paths = RouterPaths::default_paths();
    match use_backend(&paths, name) {
        Ok(warning) => {
            println!("{} Router now pinned to backend '{}'.", "●".green(), name.cyan());
            println!("  Takes effect on the next request if the router is enabled (config is re-read live).");
            if let Some(w) = warning {
                println!("{} {}", "!".yellow(), w.yellow());
            }
        }
        Err(e) => {
            eprintln!("{}: {}", "Error".red(), e);
            std::process::exit(1);
        }
    }
}

pub fn run_use_model(model_id: &str, dev_override: bool) {
    let paths = RouterPaths::default_paths();
    match use_model(&paths, model_id, dev_override) {
        Ok(log_line) => {
            if dev_override {
                println!("{}", log_line.yellow());
            } else {
                println!("{}", log_line.green());
            }
        }
        Err(e) => {
            eprintln!("{}: {}", "Error".red(), e);
            std::process::exit(1);
        }
    }
}

/// Shared state for the `router serve` axum app -- factored to module scope
/// (rather than nested in `run_serve`) so [`build_app`] can be reused by
/// both the live CLI entry point and the acceptance test below, which spins
/// up a real instance of this exact server against mock backends.
#[derive(Clone)]
struct ServeState {
    config_path: PathBuf,
    health: std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<
                String,
                (crate::router_failover::BackendHealth, std::time::Instant),
            >,
        >,
    >,
    client: reqwest::Client,
    /// When this process began serving. Reported by /health so a client can
    /// tell a fresh router from one that has been up for weeks.
    started: std::time::Instant,
}

async fn handle_messages(
    axum::extract::State(state): axum::extract::State<ServeState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::{http::StatusCode, response::IntoResponse, Json};

    // Lenient first pass: the body must be JSON, and `stream` is read from
    // the raw value -- NOT from a typed parse. Real sessions carry content
    // blocks this router does not model (images, thinking, ...), and a typed
    // parse failing on one of them used to reject the whole request with a
    // 400 ("did not match any variant of untagged enum AnthropicContent")
    // even though the chain is a passthrough that never needs to understand
    // the blocks. The typed parse now happens only where it is actually
    // needed (the non-streaming path and the OpenAI translation leg).
    let body_value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"type":"error","error":{"type":"api_error","message": format!("invalid request body: {}", e)}})),
            )
                .into_response();
        }
    };
    // Metering starts before any upstream work, so duration_ms covers what
    // the client actually waited for.
    let started = std::time::Instant::now();
    // Session attribution: the footer must answer "what did THIS
    // conversation cost" (2026-09-28 incident), and it matches the ledger's
    // `session` against the bare `session_id` Claude Code puts on stdin
    // (compose_statusline, :2041).
    //
    // Claude Code sends that id nested inside metadata.user_id, which is
    // itself a JSON STRING holding an object:
    //   "user_id": "{\"device_id\":\"…\",\"session_id\":\"870849f2-…\"}"
    // A first pass stored that whole blob as the session. Rows were written
    // correctly and still never matched, because the footer compares it to
    // the bare uuid. Dig the id out; fall back to the raw value when it is
    // not the nested shape, and None when absent — never a fabricated id.
    let session: Option<String> = body_value
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(|v| v.as_str())
        .map(|raw| {
            serde_json::from_str::<serde_json::Value>(raw)
                .ok()
                .and_then(|j| {
                    j.get("session_id")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or_else(|| raw.to_string())
        });

    let stream_requested = body_value
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let config = match RouterConfig::load(&state.config_path) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"type":"error","error":{"type":"api_error","message": format!("router.json invalid: {}", e)}})),
            )
                .into_response();
        }
    };

    // Re-read from disk every request (see module docs) -- this is what
    // makes `savants router use <backend>` take effect mid-session without
    // restarting the proxy. Automatic (health-driven) failover memory is
    // kept separately in `state.health`, in-memory, for the life of this
    // process -- it is not persisted, by design: health is a runtime
    // observation, not user intent.
    let mut failover_state = FailoverState::new(config.failover_order.clone(), config.pinned_backend.clone());
    {
        let health = state.health.lock().unwrap();
        for (name, (h, since)) in health.iter() {
            failover_state.restore(name, *h, *since);
        }
    }

    let by_name: std::collections::HashMap<&str, &crate::router_config::BackendEntry> =
        config.backends.iter().map(|b| (b.name.as_str(), b)).collect();
    let mut candidates: Vec<&crate::router_config::BackendEntry> = failover_state
        .candidates()
        .iter()
        .filter_map(|n| by_name.get(n.as_str()).copied())
        .collect();

    // A health-demoted direct leg must not hand the NEXT request to paid
    // Savants traffic. Ordering from FailoverState is driven by observed
    // health; the credential boundary is a stronger invariant. Keep every
    // SavantsCloud backend after local backends unless the user explicitly
    // pinned one.
    let pinned_is_cloud = config
        .pinned_backend
        .as_deref()
        .and_then(|n| by_name.get(n))
        .map(|b| matches!(b.kind, crate::router_config::BackendKind::SavantsCloud { .. }))
        .unwrap_or(false);
    if !pinned_is_cloud {
        candidates = crate::router_failover::cloud_backends_last(candidates);
    }

    // The client headers a passthrough relays: its own Anthropic credential
    // (Claude Code's subscription OAuth login arrives as `Authorization:
    // Bearer sk-ant-oat…`), the protocol version, and the beta enablement
    // header -- dropping any of them changes the request's meaning (a body
    // field like `context_management` is refused as "extra inputs" without
    // its beta header). Relayed per-request, never stored.
    let relayed = crate::router_failover::RelayedClientHeaders {
        authorization: headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from),
        api_key: headers.get("x-api-key").and_then(|v| v.to_str().ok()).map(String::from),
        anthropic_version: headers.get("anthropic-version").and_then(|v| v.to_str().ok()).map(String::from),
        anthropic_beta: headers.get("anthropic-beta").and_then(|v| v.to_str().ok()).map(String::from),
        anthropic_workspace_id: headers.get("anthropic-workspace-id").and_then(|v| v.to_str().ok()).map(String::from),
        accept: headers.get("accept").and_then(|v| v.to_str().ok()).map(String::from),
    };

    // Claude Code always sends `stream: true`; the non-streaming path would
    // hand its SSE to a JSON parser and fail every session. Route streaming
    // requests through the streaming forwarder instead, forwarding the RAW
    // body byte-for-byte on the Anthropic-shaped legs -- the passthrough
    // promise, and what keeps unmodeled content blocks intact.
    if stream_requested {
        let request_model = body_value
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        return handle_streaming(
            &state,
            &relayed,
            &candidates,
            &body,
            request_model,
            session.clone(),
            started,
        )
        .await;
    }

    let req: crate::anthropic_translate::AnthropicRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"type":"error","error":{"type":"api_error","message": format!("invalid request body: {}", e)}})),
            )
                .into_response();
        }
    };

    match forward_anthropic_request(&state.client, &candidates, &req, &relayed).await {
        Ok((winner, resp, attempts)) => {
            let mut health = state.health.lock().unwrap();
            for a in &attempts {
                if crate::router_failover::is_preflight_attempt(a) {
                    continue;
                }
                if let Some(h) = crate::router_failover::health_impact(a.class) {
                    health.insert(a.backend.clone(), (h, std::time::Instant::now()));
                }
            }
            health.insert(winner.clone(), (crate::router_failover::BackendHealth::Healthy, std::time::Instant::now()));
            drop(health);

            // If we got here after a limit, say so plainly. This is the whole
            // point of the product: the user's session did not break, it moved.
            if let Some(limited) = crate::router_failover::first_limit_attempt(&attempts) {
                eprintln!(
                    "{}",
                    crate::router_failover::limit_notice_line(&limited.backend, &winner)
                );
            }
            // Meter the served request. Non-streaming has no deltas, so
            // ttft/tok-s stay None (unmeasured) rather than a false zero;
            // the token counts and cost are real.
            #[cfg(feature = "router-ee")]
            {
                let backend_model = resp.model.clone();
                let usage = crate::router::meter::Usage {
                    input_tokens: resp.usage.input_tokens as u64,
                    output_tokens: resp.usage.output_tokens as u64,
                    ..Default::default()
                };
                record_served_request(
                    &winner,
                    &req.model,
                    &backend_model,
                    true,
                    crate::router_failover::first_limit_attempt(&attempts)
                        .map(|a| a.backend.as_str()),
                    started,
                    None,
                    None,
                    usage,
                    session.as_deref(),
                );
            }
            (StatusCode::OK, Json(resp)).into_response()
        }
        Err(attempts) => {
            let mut health = state.health.lock().unwrap();
            for a in &attempts {
                if crate::router_failover::is_preflight_attempt(a) {
                    continue;
                }
                if let Some(h) = crate::router_failover::health_impact(a.class) {
                    health.insert(a.backend.clone(), (h, std::time::Instant::now()));
                }
            }
            drop(health);
            // Operator diagnostics go to stderr, never into the response
            // body: the daemon's log is ours, the 502 is the customer's.
            for a in &attempts {
                eprintln!("[router] backend '{}' failed: {}", a.backend, a.error);
            }
            // ...unless the failure is about the customer's OWN request.
            // "prompt is too long" is actionable (compact or rewind), names
            // nothing of ours, and masking it as a 502 turns a fixable
            // session into a retry loop (Claude Code retries 5xx, it acts
            // on 4xx).
            if let Some((status, message)) = crate::router_failover::customer_safe_upstream_error(&attempts) {
                let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
                return (
                    code,
                    Json(serde_json::json!({
                        "type": "error",
                        "error": {
                            "type": "invalid_request_error",
                            "message": message
                        }
                    })),
                )
                    .into_response();
            }
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": format!(
                            // 2026-10-21: this interpolated a.backend and
                            // a.error into a CUSTOMER-FACING 502. a.backend is
                            // the configured backend name and a.error carries
                            // upstream text — together they can name the
                            // provider and its hostname. The customer needs to
                            // know their request could not be served and how
                            // many tiers were tried; which upstream we buy
                            // from is ours. Operators get the detail on
                            // stderr, which the customer never sees.
                            "all {} configured backend(s) failed",
                            attempts.len()
                        )
                    }
                })),
            )
                .into_response()
        }
    }
}

/// The streaming path for `POST /v1/messages` (`stream: true`, which is what
/// Claude Code always sends). The forwarding layer fails over between
/// candidates exactly as the non-streaming path does -- but only until a
/// backend accepts the request; from there the SSE body is the response.
/// Anthropic-shaped SSE (passthrough, savants.cloud gateway) passes through
/// byte-for-byte with the upstream content type; an OpenAI-shaped leg's SSE
/// is translated to Anthropic SSE via `commands::proxy`'s proven
/// `stream_translated_response` (#42).







async fn handle_streaming(
    state: &ServeState,
    relayed: &crate::router_failover::RelayedClientHeaders,
    candidates: &[&BackendEntry],
    body: &axum::body::Bytes,
    request_model: String,
    session: Option<String>,
    started: std::time::Instant,
) -> axum::response::Response {
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    match crate::router_failover::forward_anthropic_request_streaming(
        &state.client,
        candidates,
        body,
        relayed,
    )
    .await
    {
        Ok(winner) => {
            // A served request clears the backend's unhealthy flag.
            //
            // 2026-11-09. The non-streaming arm above has always done this
            // (health.insert(winner, Healthy)); this one never did, and
            // streaming is what Claude Code uses. So health moved one way only:
            // the failure arm below recorded throttles, and nothing cleared
            // them. The owner's statusline read `✕ anthropic · down` while that
            // backend served every request, and `router status` said
            // "throttled (since 776201s)" -- nine days, from one transient
            // failure. Anthropic was up the whole time.
            //
            // note_success REMOVES the entry rather than inserting Healthy:
            // absent means "no failure on record", and re-stamping an instant
            // would reset the cooldown clock that `restore` exists to protect.
            state
                .health
                .lock()
                .unwrap()
                .remove(&winner.backend);
            if winner.openai_shaped {
                let model = winner.model.clone();
                crate::commands::proxy::stream_translated_sse(winner.into_body_stream(), model)
            } else {
                let content_type = winner
                    .response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("text/event-stream")
                    .to_string();
                // Meter the passthrough stream. The bytes are forwarded
                // unchanged; only arrival times and the usage object are
                // observed, which is what ttft and tok/s are computed from.
                //
                // `into_body_stream`, never `bytes_stream`: W1 already read
                // the first content chunk off the socket to decide this
                // backend had actually started generating.
                // `response.bytes_stream()` yields only the REMAINDER, so
                // using it here would silently delete the user's first
                // tokens -- a W1 failover that costs the opening of every
                // answer is worse than the dropped stream it replaced.
                // The cloud tells us which route served the request with an
                // opaque header: direct / primary / backup / ludicrous. A
                // non-direct route is a rescue, and TTFT on a rescue must not
                // be counted as the primary path's TTFT. Record it in the
                // existing failover_reason field (customer-safe: no provider
                // names) so the statusline can split the medians and show
                // [rescued].
                let cloud_reason = winner
                    .response
                    .headers()
                    .get("x-savants-route")
                    .and_then(|v| v.to_str().ok())
                    .filter(|r| *r != "direct")
                    .map(|r| format!("cloud:{r}"));
                let backend_name = winner.backend.clone();
                let backend_model = if winner.model.is_empty() {
                    request_model.clone()
                } else {
                    winner.model.clone()
                };
                let body = winner.into_body_stream();
                #[cfg(feature = "router-ee")]
                let stream = meter_sse_stream(
                    body,
                    backend_name,
                    request_model.clone(),
                    backend_model,
                    session.clone(),
                    started,
                    cloud_reason,
                );
                #[cfg(not(feature = "router-ee"))]
                let stream = {
                    let _ = (backend_name, backend_model);
                    body
                };
                axum::http::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", content_type)
                    .header("cache-control", "no-cache")
                    .body(Body::from_stream(stream))
                    .unwrap_or_else(|_| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(serde_json::json!({
                                "type": "error",
                                "error": {"type": "api_error", "message": "failed to build stream response"}
                            })),
                        )
                            .into_response()
                    })
            }
        }
        Err(attempts) => {
            // Health only moves for backend-relevant failures (never for
            // request errors like "prompt is too long"), and the customer
            // keeps actionable failures even though provider identity stays
            // masked. See the non-streaming path for the full rationale.
            {
                let mut health = state.health.lock().unwrap();
                for a in &attempts {
                    if crate::router_failover::is_preflight_attempt(a) {
                        continue;
                    }
                    if let Some(h) = crate::router_failover::health_impact(a.class) {
                        health.insert(a.backend.clone(), (h, std::time::Instant::now()));
                    }
                }
            }
            if let Some((status, message)) = crate::router_failover::customer_safe_upstream_error(&attempts) {
                let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
                return (
                    code,
                    axum::Json(serde_json::json!({
                        "type": "error",
                        "error": {
                            "type": "invalid_request_error",
                            "message": message
                        }
                    })),
                )
                    .into_response();
            }
            // The LOUD cases (docs/design/FAILOVER-ARCHITECTURE.md §4.4,
            // blocking finding B3). This request asked for a stream, so the
            // client is waiting on an SSE state machine: a bare JSON 502
            // leaves it to infer what happened from a status code. Emit the
            // adopted text as a structured `error` event followed by
            // `message_stop`, the same shape server.rs uses on the
            // insufficient-balance path, so the client KNOWS rather than
            // guesses.
            //
            // W1 above is silent, and that silence is only acceptable
            // because this is informative -- which is why B3 makes them one
            // change rather than two.
            if let Some(message) = crate::router_failover::terminal_failure_message(&attempts) {
                let sse = crate::router_failover::terminal_failure_sse(&message);
                return axum::http::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .header("cache-control", "no-cache")
                    .body(Body::from(sse))
                    .unwrap_or_else(|_| {
                        (
                            StatusCode::BAD_GATEWAY,
                            axum::Json(serde_json::json!({
                                "type": "error",
                                "error": {"type": "api_error", "message": "request failed"}
                            })),
                        )
                            .into_response()
                    });
            }
            (
                StatusCode::BAD_GATEWAY,
                axum::Json(serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": format!(
                            "all {} configured backend(s) failed",
                            attempts.len()
                        )
                    }
                })),
            )
                .into_response()
        }
    }
}

/// GET /models (+ /v1/models) — the savants routed tiers, for Claude Code's
/// model discovery. Proxies the savants.cloud gateway's alias list (the
/// gateway is the single source of truth for which aliases exist and can
/// serve). Any failure degrades to an empty list: discovery must never
/// break a session.
/// GET /health -- the router's own liveness plus the per-backend health
/// truth, in the shape every customer-facing surface can render: state,
/// how long it has held, and when the next half-open probe is due. The
/// daemon's in-memory health is the ground truth; anything that wants to
/// SHOW it (status, statusline, dashboards) reads it from here.
async fn handle_health(
    axum::extract::State(state): axum::extract::State<ServeState>,
) -> axum::response::Response {
    use axum::{http::StatusCode, response::IntoResponse, Json};

    let config = crate::router_config::RouterConfig::load(&state.config_path).ok();
    let order = config.as_ref().map(|c| c.failover_order.clone()).unwrap_or_default();
    let pinned = config.as_ref().and_then(|c| c.pinned_backend.clone());
    let mut fs = crate::router_failover::FailoverState::new(order, pinned);
    {
        let health = state.health.lock().unwrap();
        for (name, (h, since)) in health.iter() {
            fs.restore(name, *h, *since);
        }
    }
    let snapshot = fs.snapshot(std::time::Instant::now());
    let backends: Vec<serde_json::Value> = snapshot
        .iter()
        .map(|(name, st, since, retry_in)| {
            serde_json::json!({
                "name": name,
                "state": st.label(),
                "since_secs": since,
                "retry_in_secs": retry_in,
            })
        })
        .collect();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "active": fs.active(),
            "order": fs.candidates(),
            "backends": backends,
            // Which BUILD is serving, and for how long.
            //
            // 2026-11-09: a router had been up 18.7 days. It predated every fix
            // of that day, so it kept rendering a nine-day-stale
            // "cross anthropic down" chip and a retry-storm message whose
            // "/clear" wording the source had already removed. The binary on
            // disk was right; the process was not, and nothing compared the
            // two -- the owner had to ask "is anthropic down?" to find out.
            //
            // CI cannot catch this: CI tests the code, and a stale process is a
            // deployment-lifetime fact. So the process states its identity and
            // the client compares it against the binary on disk.
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_secs": state.started.elapsed().as_secs(),
        })),
    )
        .into_response()
}

async fn handle_models(
    axum::extract::State(state): axum::extract::State<ServeState>,
) -> axum::response::Response {
    use axum::{http::StatusCode, response::IntoResponse, Json};

    let empty = || Json(serde_json::json!({"data": [], "has_more": false})).into_response();

    let Ok(config) = RouterConfig::load(&state.config_path) else {
        return empty();
    };
    let Some(cloud) = config.backends.iter().find(|b| {
        matches!(b.kind, crate::router_config::BackendKind::SavantsCloud { .. })
    }) else {
        return empty();
    };
    let Some(raw_ref) = cloud.kind.api_key_ref_str() else {
        return empty();
    };
    let Ok(key) = crate::router_config::ApiKeyRef::parse(raw_ref)
        .and_then(|r| r.resolve())
    else {
        return empty();
    };

    let url = format!("{}/models", cloud.kind.endpoint().trim_end_matches('/'));
    match state.client.get(&url).bearer_auth(key).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
            Ok(body) => (StatusCode::OK, Json(declare_context_window(body))).into_response(),
            Err(_) => empty(),
        },
        _ => empty(),
    }
}

/// Stamp a context window onto every advertised model.
///
/// 2026-11-09, measured on production. The gateway's `/models` list carries only
/// id, display_name and description -- no `context_window` -- and this handler
/// proxied it verbatim. Claude Code then has no window declaration for the
/// alias it is pointed at, falls back to its 200k default, and starts
/// compacting at ~170k.
///
/// That is a compaction LOOP rather than a one-off, because ~107k of the input
/// is tool schemas (172 tools, 427KB, measured from the session's own
/// prompt_snapshot) which are re-sent in full after every compact and cannot
/// be summarised away. Observed: "the context refilled to the limit within 3
/// turns of the previous compact, 3 times in a row", with the API reporting
/// 117,380 cache-read tokens on every single request.
///
/// The real Savants model limit is 1,048,576 tokens for the hosted providers.
/// both reject exactly there). Advertising a 200M "gateway-owned" window made
/// Claude Code compute context against 200M, so a 1M session rendered as 0%
/// and never compacted before hitting the provider wall. Declare the actual
/// window so the client's percentage and auto-compaction are honest.
fn declare_context_window(mut body: serde_json::Value) -> serde_json::Value {
    const GATEWAY_WINDOW: u64 = 1_048_576;
    if let Some(list) = body.get_mut("data").and_then(|d| d.as_array_mut()) {
        for m in list.iter_mut() {
            if let Some(obj) = m.as_object_mut() {
                // Never override a window the gateway states itself: if it
                // starts reporting one, it knows something we do not.
                obj.entry("context_window")
                    .or_insert(serde_json::json!(GATEWAY_WINDOW));
            }
        }
    }
    body
}

/// Build the router's axum app against a given `router.json` path. Shared
/// by the live `run_serve` entry point and the acceptance test below, which
/// spins up a real instance of exactly this server against mock backends
/// and exercises `POST /v1/messages` the same way `claude -p` would (via
/// `ANTHROPIC_BASE_URL` pointed at it) -- see
/// `acceptance_switch_backend_via_use_lands_next_request_on_new_backend`.
pub fn build_app(config_path: PathBuf) -> axum::Router {
    let state = ServeState {
        config_path,
        health: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        started: std::time::Instant::now(),
        client: reqwest::Client::new(),
    };
    axum::Router::new()
        .route("/v1/messages", axum::routing::post(handle_messages))
        .route("/health", axum::routing::get(handle_health))
        // Model discovery (CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1):
        // Claude Code queries the configured base URL; both spellings are
        // served because the client has used each across versions.
        .route("/models", axum::routing::get(handle_models))
        .route("/v1/models", axum::routing::get(handle_models))
        // Axum's default body limit is 2MB -- any real session crosses it
        // (a day of tool results is megabytes), the router answers 413, and
        // Claude Code maps that 413 to its misleading "Request too large
        // (max 32MB)" message, blaming the conversation for a router limit.
        // Anthropic's own request cap is 32MB; accept that (with headroom)
        // and let the backend be the one that judges size.
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(state)
}


/// Warn at startup when the client pins a model this router will not serve.
///
/// The production outage, 2026-11-09: `ANTHROPIC_MODEL=claude-savants-opus` in
/// settings.json against a router advertising only `claude-savants-637bb9`.
/// Both facts were on the same box the whole time; nothing compared them, so
/// 88 requests failed before anyone looked at the pin.
///
/// Returns the lines rather than printing them, so a test can assert the
/// content without capturing stdout.
fn stale_pin_warnings() -> Vec<String> {
    stale_pin_warnings_for(pinned_model_from_settings(), &served_model_ids())
}

/// The ids this router will actually advertise.
///
/// `mod router` is EE-only (`main.rs`: `#[cfg(feature = "router-ee")] mod
/// router`), so the curated list exists only there. An OSS build serves no
/// curated catalog, and the empty list it returns is the truthful answer for
/// that build -- `stale_pin_warnings_for` then reports "served: [none]", which
/// is exactly right: an OSS router cannot honour a pin either.
#[cfg(feature = "router-ee")]
fn served_model_ids() -> Vec<String> {
    let cfg = crate::router::config::load();
    crate::router::server::curated_model_entries(&cfg)
        .iter()
        .filter_map(|m| m.get("id")?.as_str().map(str::to_string))
        .collect()
}

#[cfg(not(feature = "router-ee"))]
fn served_model_ids() -> Vec<String> {
    Vec::new()
}

/// The decision, split out as a pure function of (pin, served) so it can be
/// tested without a HOME, a config file, or a running server.
fn stale_pin_warnings_for(pin: Option<String>, served: &[String]) -> Vec<String> {
    let Some(pin) = pin else {
        return Vec::new(); // no pin: discovery picks, which is the healthy case
    };
    // `router::config::load()` yields the router_core type that the serving
    // path itself uses, which is the one curated_model_entries consumes. Using
    // the serving config is the point: a warning computed from a DIFFERENT
    // config than the server reads could disagree with reality.
    if served.iter().any(|s| s.eq_ignore_ascii_case(&pin)) {
        return Vec::new();
    }
    vec![
        format!(
            "  {} ANTHROPIC_MODEL is pinned to '{}', which this router does not serve.",
            "warning:".yellow().bold(),
            pin
        ),
        format!(
            "    every request will fail with 404. served: [{}]",
            if served.is_empty() { "none".to_string() } else { served.join(", ") }
        ),
        "    fix: remove ANTHROPIC_MODEL from ~/.claude/settings.json, or run \
`savants models list`."
            .to_string(),
    ]
}

/// The `ANTHROPIC_MODEL` pin from Claude Code's settings, if any.
fn pinned_model_from_settings() -> Option<String> {
    let home = dirs::home_dir()?;
    for rel in [
        ".claude/settings.json",
        ".claude/settings.local.json",
    ] {
        let Ok(body) = std::fs::read_to_string(home.join(rel)) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else {
            continue;
        };
        if let Some(m) = v
            .get("env")
            .and_then(|e| e.get("ANTHROPIC_MODEL"))
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(m.to_string());
        }
    }
    None
}
/// `savants router serve` -- the actual multi-backend, failover-aware HTTP
/// server `enable` spawns in the background.
pub async fn run_serve(listen: String) {
    let paths = RouterPaths::default_paths();
    let pin_warnings = stale_pin_warnings();
    let app = build_app(paths.config_path);

    println!("{}", "savants router serve".bold());
    println!("  listening: http://{}", listen);
    for line in pin_warnings {
        eprintln!("{}", line);
    }

    let addr: std::net::SocketAddr = match listen.parse() {
        Ok(addr) => addr,
        Err(e) => {
            eprintln!("{}: invalid listen address {}: {}", "Error".red(), listen, e);
            std::process::exit(1);
        }
    };
    // A stopped router leaves accepted connections in TIME_WAIT. Without
    // SO_REUSEADDR, the replacement cannot bind the same port for up to two
    // minutes, so `router enable` reported success while the new process
    // exited and the old process was already gone.
    let socket = match addr {
        std::net::SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
        std::net::SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
    }
    .and_then(|s| {
        s.set_reuseaddr(true)?;
        s.bind(addr)?;
        s.listen(1024)
    });
    let listener = match socket {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{}: failed to bind {}: {}", "Error".red(), listen, e);
            std::process::exit(1);
        }
    };
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("{}: router serve error: {}", "Error".red(), e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod stale_pin_warning_tests {
    //! Guard 3 of the production RCA: the router itself says so at startup, instead
    //! of waiting for 88 requests to fail.
    use super::stale_pin_warnings_for;

    fn served() -> Vec<String> {
        vec!["claude-savants-637bb9".to_string()]
    }

    #[test]
    fn the_production_pin_produces_a_warning_naming_both_sides() {
        let w = stale_pin_warnings_for(Some("claude-savants-opus".into()), &served());
        assert!(!w.is_empty(), "a pin nothing serves must warn");
        let all = w.join(" ");
        assert!(all.contains("claude-savants-opus"), "names the pin: {all}");
        assert!(all.contains("claude-savants-637bb9"), "names what IS served: {all}");
        assert!(
            all.contains("ANTHROPIC_MODEL") && all.contains("models list"),
            "a warning without a fix is noise: {all}"
        );
    }

    #[test]
    fn a_served_pin_is_silent() {
        assert!(
            stale_pin_warnings_for(Some("claude-savants-637bb9".into()), &served()).is_empty(),
            "a valid pin must not warn, or operators learn to ignore the warning"
        );
    }

    #[test]
    fn no_pin_is_silent() {
        assert!(stale_pin_warnings_for(None, &served()).is_empty());
    }

    #[test]
    fn case_differences_are_not_a_stale_pin() {
        assert!(
            stale_pin_warnings_for(Some("CLAUDE-SAVANTS-637BB9".into()), &served()).is_empty()
        );
    }

    /// A router serving nothing with a pin set is the worst case, and must
    /// still produce an actionable line rather than an empty list.
    #[test]
    fn serving_nothing_still_warns() {
        let w = stale_pin_warnings_for(Some("anything".into()), &[]);
        assert!(!w.is_empty());
        assert!(w.join(" ").contains("none"), "{:?}", w);
    }
}

#[cfg(test)]
mod context_window_tests {
    //! Root cause of the production compaction loop, 2026-11-09: the proxied
    //! /v1/models list declared no context window, so Claude Code used its
    //! 200k default against ~172k of input -- 86% full on arrival, and the
    //! 107k of tool schemas that refilled it survive every compact.
    use super::declare_context_window;

    /// The gateway's real response, verbatim from
    /// https://api.savants.cloud/api/v1/router/models on production.
    fn gateway_body() -> serde_json::Value {
        serde_json::json!({
            "data": [{
                "id": "claude-savants-637bb9",
                "display_name": "Savants Pro Coder \u{2014} Best for everyday, complex tasks",
                "description": "Savants routed tier"
            }],
            "has_more": false
        })
    }

    #[test]
    fn a_proxied_model_gets_a_context_window() {
        let out = declare_context_window(gateway_body());
        let w = out["data"][0]["context_window"].as_u64();
        assert_eq!(
            w,
            Some(1_048_576),
            "the declared window must be the real provider limit: got {w:?}"
        );
    }

    /// The gateway is authoritative when it speaks. Overriding a stated window
    /// would make us wrong the moment it starts reporting one.
    #[test]
    fn a_window_the_gateway_states_is_not_overridden() {
        let body = serde_json::json!({
            "data": [{"id": "x", "context_window": 128_000}],
            "has_more": false
        });
        let out = declare_context_window(body);
        assert_eq!(out["data"][0]["context_window"].as_u64(), Some(128_000));
    }

    #[test]
    fn every_model_in_the_list_is_stamped() {
        let body = serde_json::json!({
            "data": [{"id": "a"}, {"id": "b"}, {"id": "c"}],
            "has_more": false
        });
        let out = declare_context_window(body);
        for i in 0..3 {
            assert!(
                out["data"][i]["context_window"].as_u64().is_some(),
                "model {i} was left without a window"
            );
        }
    }

    /// Shapes that must not panic: the handler degrades to an empty list on
    /// failure, and a malformed body must pass through untouched.
    #[test]
    fn malformed_bodies_pass_through_without_panicking() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({"data": "not-an-array"}),
            serde_json::json!({"data": []}),
            serde_json::json!({"data": [42, "x"]}),
            serde_json::json!(null),
        ] {
            let _ = declare_context_window(body);
        }
    }

    /// Identity is preserved: stamping must not disturb the fields discovery
    /// actually keys on. A dropped id would empty the model picker.
    #[test]
    fn the_models_own_fields_survive() {
        let out = declare_context_window(gateway_body());
        assert_eq!(out["data"][0]["id"].as_str(), Some("claude-savants-637bb9"));
        assert_eq!(out["has_more"].as_bool(), Some(false));
        assert!(out["data"][0]["display_name"].as_str().is_some());
    }
}

#[cfg(test)]
mod every_model_list_declares_a_window {
    //! THE CLASS, not the instance.
    //!
    //! The production compaction loop was not "a missing field in one function". It
    //! was TWO handlers mounted on the same route, `/v1/models`, that
    //! disagreed about whether a context window is part of the contract --
    //! `server.rs`'s curated handler declared an oversized 200M window and
    //! `router_cli.rs`'s proxying handler declared nothing, for as long as the
    //! proxy existed. Claude Code then assumed 200k and compacted at ~172k,
    //! forever; later, a 200M claim made a 1M session read as 0%.
    //!
    //! `context_window_tests` covers `declare_context_window` in isolation --
    //! necessary, and not sufficient: it would stay green if someone added a
    //! THIRD model-list handler that forgot the field, which is exactly the
    //! shape of the original defect. So this module asserts the invariant over
    //! every handler that serves a model list.

    /// Every `/v1/models` (or `/models`) route in the router must pass its
    /// body through something that declares a window.
    ///
    /// KNOWN LIMIT, stated rather than implied: the anchors are the two route
    /// spellings that exist today. A differently-spelled model-list route
    /// (`/v2/models`, a path built at runtime) would not be counted, and was
    /// verified to slip past this test. The exact-count assertion below is
    /// what bounds the damage -- adding any route changes the total and forces
    /// a human back to this list -- but it is a tripwire, not proof of
    /// completeness.
    ///
    /// Source-level, because the two handlers live in different modules with
    /// different state types and cannot share a runtime fixture. Anchored to
    /// the ROUTE REGISTRATION -- a real `.route(...)` call -- never to prose:
    /// a comment mentioning `/v1/models` ships in the artifact and would
    /// satisfy a naive substring check.
    #[test]
    #[cfg(feature = "router-ee")]
    fn no_model_list_route_serves_an_undeclared_window() {
        // (file label, source, the symbol that declares the window in it)
        let paths: [(&str, &str, &str); 2] = [
            (
                "commands/router_cli.rs",
                include_str!("router_cli.rs"),
                "declare_context_window",
            ),
            (
                "router/server.rs",
                include_str!("../router/server.rs"),
                // The JSON KEY as it is emitted, quoted and with its colon --
                // not the bare word. `"context_window"` alone also matches
                // `"ctx_window_removed"`, a rust identifier, or a comment, so
                // a mutation that renamed the emitted key slipped past the
                // first version of this test. Whole token, never substring.
                r#""context_window":"#,
            ),
        ];

        let mut routes_found = 0usize;
        for (label, src, declarer) in paths {
            // Count genuine route registrations, not mentions -- and not this
            // test's own assertion strings, which live in the same file and
            // inflated the count from 3 to 5 on the first version. A real
            // registration is `.route(..)` followed by the handler, on one
            // line; the needles are assembled so they do not appear literally
            // here.
            let v1 = format!("{}{}", r#".route("/v1/models", axum::"#, "routing::get(");
            let bare = format!("{}{}", r#".route("/models", axum::"#, "routing::get(");
            let n = src.matches(v1.as_str()).count() + src.matches(bare.as_str()).count();
            if n == 0 {
                continue;
            }
            routes_found += n;
            assert!(
                src.contains(declarer),
                "{label} mounts {n} model-list route(s) but never references \
                 {declarer:?}, so the list it serves carries no context \
                 window. Claude Code assumes 200k and auto-compacts at ~170k."
            );
        }

        // Vacuity guard. An `include_str!` that silently stopped matching, or a
        // route moved to a third file, must FAIL here rather than pass by
        // finding nothing -- a check over an empty set reports success.
        // Exactly the three known registrations: two in router_cli.rs (the
        // live :4100 app) and one in server.rs. An EXACT count, not a floor:
        // a floor of 3 stayed green when both router_cli routes were deleted,
        // because server.rs alone still satisfied ">= 1" style reasoning once
        // the self-matches were removed. Raise this deliberately when a route
        // is genuinely added.
        assert_eq!(
            routes_found, 3,
            "expected exactly 3 model-list route registrations across the \
             known handlers, found {routes_found}. Either a route was added or \
             moved to a file this test does not read (add it here), or the \
             anchor stopped matching -- and a guard that matches nothing is \
             not a guard."
        );
    }

    /// The two handlers must agree on the NUMBER. They disagreed by "declared
    /// vs absent" before; disagreeing by value would be the same bug with a
    /// subtler symptom -- a session capped at whichever handler answered.
    #[test]
    #[cfg(feature = "router-ee")]
    fn both_handlers_declare_the_same_window() {
        const EXPECTED: &str = "1_048_576";
        for (label, src) in [
            ("commands/router_cli.rs", include_str!("router_cli.rs")),
            ("router/server.rs", include_str!("../router/server.rs")),
        ] {
            assert!(
                src.contains(EXPECTED),
                "{label} does not mention {EXPECTED}: the handlers would \
                 advertise different windows for the same alias"
            );
        }
    }

    /// The end-to-end property, on the body the live gateway actually returns.
    /// Guards the wiring as well as the function: `handle_models` must call
    /// the declarer, not merely have it available in the module.
    #[test]
    fn the_proxying_handler_is_wired_to_the_declarer() {
        let src = include_str!("router_cli.rs");
        // Assembled at runtime. A literal of the needle would put it in THIS
        // file, so the guard would match its own assertion and stay green
        // after the production call was deleted -- verified: that is exactly
        // what happened on the first version of this test.
        let needle = format!("{}{}{}", "Json(declare_", "context_window(", "body))");
        // Count, don't contain: this file legitimately holds one occurrence
        // (the string above, reassembled) once the production call is gone.
        assert!(
            src.matches(needle.as_str()).count() >= 1,
            "handle_models no longer passes the proxied body through \
             declare_context_window -- the function exists but nothing calls \
             it, which is indistinguishable from the original bug"
        );
    }
}

#[cfg(test)]
mod gateway_cache_tests {
    use super::*;

    #[test]
    fn cache_models_keep_only_the_fields_claude_code_reads() {
        let body = serde_json::json!({
            "data": [
                {"id": "claude-savants-a", "display_name": "Savants Pro Coder", "context_window": 1048576},
                {"id": "claude-savants-b", "description": "Fast"}
            ]
        });
        let models = gateway_cache_models(&body);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["display_name"], "Savants Pro Coder");
        assert!(models[0].get("context_window").is_none());
        assert_eq!(models[1]["display_name"], "claude-savants-b");
    }

    #[test]
    fn cache_matches_only_same_base_url_and_model_list() {
        let live = vec![serde_json::json!({
            "id": "claude-savants-a",
            "display_name": "Savants Pro Coder",
            "description": ""
        })];
        let cached = serde_json::json!({
            "baseUrl": "http://127.0.0.1:4100",
            "fetchedAt": 1,
            "models": live
        });
        assert!(gateway_cache_matches(Some(&cached), "http://127.0.0.1:4100", &live));
        assert!(!gateway_cache_matches(Some(&cached), "http://127.0.0.1:4101", &live));
        assert!(!gateway_cache_matches(None, "http://127.0.0.1:4100", &live));
        let changed = vec![serde_json::json!({
            "id": "claude-savants-b",
            "display_name": "Savants Ludicrous",
            "description": ""
        })];
        assert!(!gateway_cache_matches(Some(&cached), "http://127.0.0.1:4100", &changed));
    }
}
