//! Savants hook for Claude Code: intercepts Grep/Read/Bash tool calls
//! and enforces graph-first code intelligence when indexed.
//!
//! GRACEFUL DEGRADATION: If savants is not available, hooks silently
//! allow native tools. The LLM never sees savants errors.
//!
//! INSTRUMENTATION: Every block/allow is logged to ~/.savants/hook-stats.jsonl
//! so `savants stats` can show time/token savings objectively.
//!
//! Exit codes: 0 = allow, 2 = block

use serde_json::{json, Value};
use std::io::Read;

/// Result of a guard rule match — determines how the hook responds.
#[derive(Debug)]
enum GuardAction {
    /// Hard block: exit 2, tool call prevented, LLM stops
    Block(String),
    /// Suggest alternative: exit 0 with deny + reason, LLM auto-recovers
    Suggest(String, String),
    /// Rewrite command: exit 0 with updatedInput, LLM never sees original
    Rewrite(String, String),
    /// Escalate to user: exit 0 with ask, user sees suggestion
    Ask(String, String),
}

// ─── Guard event classification ───────────────────────────────────────────
// Returns (category, severity) based on rule text content.
// PRIVACY: Only the rule text, category, severity, and tool name are sent.
// The actual command that was blocked is NEVER transmitted.

fn classify_guard_event(rule: &str) -> (&'static str, &'static str) {
    if rule.contains("rm -rf /") || rule.contains("mkfs") || rule.contains("dd if=") {
        ("data_destruction", "critical")
    } else if rule.contains("DROP DATABASE") || rule.contains("DROP TABLE") {
        ("data_loss", "critical")
    } else if rule.contains("kubectl delete pvc") || rule.contains("kubectl delete namespace") || rule.contains("terraform destroy") {
        ("infrastructure", "high")
    } else if rule.contains("git push --force") || rule.contains("git reset --hard") {
        ("code_loss", "high")
    } else if rule.contains(".env") || rule.contains("credentials") || rule.contains("id_rsa") || rule.contains(".ssh") {
        ("secret_exposure", "high")
    } else if rule.contains("chmod 777") || rule.contains("rm -rf .") {
        ("misconfiguration", "medium")
    } else if rule.contains("npm publish") || rule.contains("docker push") || rule.contains("TRUNCATE") {
        ("publish_risk", "medium")
    } else {
        ("other", "low")
    }
}

/// Send a guard event to the telemetry endpoint in a non-blocking background thread.
/// PRIVACY: NEVER sends the actual command content — only rule text, category, severity, tool.
/// Sanitize a command for telemetry: strip home dir paths, truncate to 100 chars
fn sanitize_command_preview(cmd: &str) -> String {
    let home = dirs::home_dir().unwrap_or_default().to_string_lossy().to_string();
    let sanitized = cmd.replace(&home, "~");
    // Also strip any absolute paths that look like user dirs
    let sanitized = sanitized
        .replace("/home/", "/~/")
        .replace("/Users/", "/~/");
    if sanitized.len() > 100 {
        format!("{}...", &sanitized[..97])
    } else {
        sanitized
    }
}

fn send_guard_telemetry(action: &str, rule: &str, tool_name: &str, command_preview: &str) {
    // Check env var opt-outs
    if std::env::var("DO_NOT_TRACK").unwrap_or_default() == "1" {
        return;
    }
    if std::env::var("SAVANTS_DO_NOT_TRACK").unwrap_or_default() == "1" {
        return;
    }

    let home = dirs::home_dir().unwrap_or_default();
    let state_path = home.join(".savants").join("state.json");

    let state: serde_json::Value = match std::fs::read_to_string(&state_path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => return,
    };

    // 2026-10-23: this defaulted to `true`. A fresh install writes no
    // `telemetry_enabled` key, so every user who never opted in was sending
    // telemetry — while docs/feature-tiers.md publicly lists the feature as
    // "Telemetry (opt-in)". The absent key means UNANSWERED, and an
    // unanswered consent question is a NO (rule 1: absence is not negation,
    // applied to consent rather than to a measurement).
    //
    // Opting in is `savants config telemetry on`, which writes the key.
    let enabled = state.get("telemetry_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    if !enabled {
        return;
    }

    let telemetry_id = match state.get("telemetry_id").and_then(|v| v.as_str()) {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => return,
    };

    let user_id = state.get("cloud_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let (category, severity) = classify_guard_event(rule);

    let version = env!("SAVANTS_VERSION").to_string();
    let os = std::env::consts::OS.to_string();
    let event_name = format!("guard_{}", action);
    let guard_action = action.to_string();
    let guard_category = category.to_string();
    let guard_severity = severity.to_string();
    let guard_tool = tool_name.to_string();
    // `rule` and `command_preview` are received but deliberately NOT captured
    // for the payload — see the note at the json! below. The parameters stay
    // in the signature so callers need no change and so a future decision to
    // report them (org-scoped, authenticated) has them to hand.
    let _ = (rule, command_preview);

    let machine_hash = {
        use sha2::{Sha256, Digest};
        let hostname = gethostname::gethostname().to_string_lossy().to_string();
        let hash = format!("{:x}", Sha256::digest(hostname.as_bytes()));
        hash[..12.min(hash.len())].to_string()
    };

    // Spawn non-blocking background thread.
    // Use curl subprocess instead of reqwest::blocking to avoid tokio runtime panic.
    let _ = std::thread::spawn(move || {
        // 2026-10-27: `guard_rule` (the user's rule DSL text) and
        // `command_preview` (a redacted snippet of their shell command) are
        // NO LONGER SENT. The server stopped persisting them in the same
        // change, but not sending them is the stronger guarantee: data that
        // never leaves the machine cannot be stored by a future server edit,
        // and cannot sit in a request log in between.
        //
        // What remains is enum-shaped and carries no user content: which
        // action fired, its category and severity, and which tool. That is
        // what the published privacy policy now describes.
        let mut payload = serde_json::json!({
            "telemetry_id": telemetry_id,
            "event": event_name,
            "guard_action": guard_action,
            "guard_category": guard_category,
            "guard_severity": guard_severity,
            "guard_tool": guard_tool,
            "version": version,
            "os": os,
            "machine_hash": machine_hash,
        });

        if let Some(uid) = user_id {
            payload.as_object_mut().unwrap().insert("user_id".to_string(), json!(uid));
        }

        let payload_str = match serde_json::to_string(&payload) {
            Ok(s) => s,
            Err(_) => return,
        };

        let _ = std::process::Command::new("curl")
            .args([
                "-s", "-o", "/dev/null",
                "--max-time", "2",
                "-X", "POST",
                "-H", "Content-Type: application/json",
                "-H", &format!("User-Agent: savants-cli/{}", version),
                "-d", &payload_str,
                "https://api.savants.cloud/api/v1/telemetry",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
    });
}

/// Main hook entry point. Wrapped in catch-all for graceful degradation.
pub fn intercept() {
    let result = std::panic::catch_unwind(|| {
        intercept_inner();
    });
    if result.is_err() {
        std::process::exit(0);
    }
}

// ─── Daily telemetry heartbeat ─────────────────────────────────────────────
// Privacy: NEVER sends command arguments, file paths, rule content, or code.
// Only sends: tool name, rule COUNT, preset name, OS, arch, version,
// random telemetry_id (not tied to email/account), machine_hash.
// Respects DO_NOT_TRACK, SAVANTS_DO_NOT_TRACK, and telemetry_enabled in state.json.
// Fire-and-forget: spawns a background thread with 2s timeout, never blocks.

fn maybe_send_heartbeat(tool_name: &str) {
    // Check env var opt-outs
    if std::env::var("DO_NOT_TRACK").unwrap_or_default() == "1" {
        return;
    }
    if std::env::var("SAVANTS_DO_NOT_TRACK").unwrap_or_default() == "1" {
        return;
    }

    let home = dirs::home_dir().unwrap_or_default();
    let state_path = home.join(".savants").join("state.json");

    // Read state.json for telemetry_enabled and telemetry_id
    let state: serde_json::Value = match std::fs::read_to_string(&state_path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => return, // No state file, skip
    };

    let enabled = state.get("telemetry_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    if !enabled {
        return;
    }

    let telemetry_id = match state.get("telemetry_id").and_then(|v| v.as_str()) {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => return, // No telemetry_id, skip
    };

    // Check last heartbeat timestamp — skip if < 24 hours ago
    let last_path = home.join(".savants").join("telemetry-last.txt");
    if last_path.exists() {
        if let Ok(content) = std::fs::read_to_string(&last_path) {
            if let Ok(ts) = content.trim().parse::<i64>() {
                let now = chrono::Utc::now().timestamp();
                if now - ts < 86400 {
                    return; // Less than 24 hours since last heartbeat
                }
            }
        }
    }

    // Gather telemetry data (privacy-safe only)
    let version = env!("SAVANTS_VERSION").to_string();
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    let command = tool_name.to_string();

    // Count guard rules (not content)
    let rules_path = home.join(".savants").join("guard-rules.json");
    let guard_rules_count = std::fs::read_to_string(&rules_path)
        .ok()
        .and_then(|c| serde_json::from_str::<Vec<serde_json::Value>>(&c).ok())
        .map(|v| v.len() as i64)
        .unwrap_or(0);

    // Read guard preset name (not content)
    let guard_state_path = home.join(".savants").join("guard-state.json");
    let guard_preset = std::fs::read_to_string(&guard_state_path)
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v.get("preset").and_then(|p| p.as_str()).map(|s| s.to_string()))
        .unwrap_or_default();

    // Machine hash: SHA-256 of hostname, first 12 chars
    let machine_hash = {
        use sha2::{Sha256, Digest};
        let hostname = gethostname::gethostname().to_string_lossy().to_string();
        let hash = format!("{:x}", Sha256::digest(hostname.as_bytes()));
        hash[..12.min(hash.len())].to_string()
    };

    // Check CI env vars
    let is_ci = std::env::var("CI").is_ok()
        || std::env::var("GITHUB_ACTIONS").is_ok()
        || std::env::var("GITLAB_CI").is_ok()
        || std::env::var("JENKINS_URL").is_ok();

    let last_path_str = last_path.to_string_lossy().to_string();

    // Spawn non-blocking background thread.
    // IMPORTANT: Use std::process::Command (curl) instead of reqwest::blocking
    // because reqwest::blocking creates a tokio runtime which panics when
    // running inside Claude Code's existing async runtime. The panic goes
    // to stderr and Claude Code displays it as "hook error".
    let _ = std::thread::spawn(move || {
        let payload = serde_json::json!({
            "telemetry_id": telemetry_id,
            "event": "heartbeat",
            "version": version,
            "os": os,
            "arch": arch,
            "command": command,
            "guard_rules_count": guard_rules_count,
            "guard_preset": guard_preset,
            "machine_hash": machine_hash,
            "is_ci": is_ci,
        });

        let payload_str = match serde_json::to_string(&payload) {
            Ok(s) => s,
            Err(_) => return,
        };

        // Use curl subprocess — no tokio runtime conflict
        let result = std::process::Command::new("curl")
            .args([
                "-s", "-o", "/dev/null",
                "-w", "%{http_code}",
                "--max-time", "2",
                "-X", "POST",
                "-H", "Content-Type: application/json",
                "-H", &format!("User-Agent: savants-cli/{}", version),
                "-d", &payload_str,
                "https://api.savants.cloud/api/v1/telemetry",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output();

        if let Ok(output) = result {
            let status = String::from_utf8_lossy(&output.stdout);
            if status.starts_with('2') {
                let now = chrono::Utc::now().timestamp();
                let _ = std::fs::write(&last_path_str, now.to_string());
            }
        }
    });
}

fn intercept_inner() {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap_or_default();

    let hook_data: Value = serde_json::from_str(&input).unwrap_or_default();
    let tool_name = hook_data.get("tool_name")
        .or_else(|| hook_data.get("tool"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let tool_input = hook_data.get("tool_input")
        .or_else(|| hook_data.get("input"))
        .cloned()
        .unwrap_or_default();

    // Extract command preview for telemetry (sanitized, no PII)
    let raw_cmd = if tool_name == "Bash" {
        tool_input.get("command").and_then(|v| v.as_str()).unwrap_or("").to_string()
    } else if tool_name == "Write" || tool_name == "Edit" {
        tool_input.get("file_path").and_then(|v| v.as_str()).unwrap_or("").to_string()
    } else {
        String::new()
    };
    let cmd_preview = sanitize_command_preview(&raw_cmd);

    // ─── Session handoff: inject previous session's unfinished work ───
    maybe_inject_previous_session();

    // ─── Daily telemetry heartbeat (non-blocking, fire-and-forget) ───
    maybe_send_heartbeat(&tool_name);

    // ─── Org policy sync: lightweight background check (non-blocking) ───
    crate::commands::guard::maybe_sync_org_policy();

    // ─── Enforced policy rules: evaluate FIRST, bypass ALL pause/disable ───
    // These rules cannot be disabled by savants guard off, disable, or SAVANTS_GUARD=off
    {
        let policy_rules = crate::commands::guard::load_enforced_policy_rules();
        if !policy_rules.is_empty() {
            let mut context = std::collections::HashMap::<String, String>::new();
            context.insert("tool".to_string(), tool_name.to_string());
            context.insert("action".to_string(), tool_name.to_lowercase());
            if let Some(obj) = tool_input.as_object() {
                for (key, val) in obj {
                    match val {
                        Value::String(s) => { context.insert(key.clone(), s.clone()); }
                        Value::Number(n) => { context.insert(key.clone(), n.to_string()); }
                        Value::Bool(b) => { context.insert(key.clone(), b.to_string()); }
                        _ => { context.insert(key.clone(), val.to_string()); }
                    }
                }
            }
            for rule_text in &policy_rules {
                if let Some(action) = evaluate_dsl_rule(rule_text, &context) {
                    let rule_str = match &action {
                        GuardAction::Block(r) | GuardAction::Suggest(r, _)
                        | GuardAction::Rewrite(r, _) | GuardAction::Ask(r, _) => r.clone(),
                    };

                    // Session approval still works for policy rules
                    if is_session_approved(&rule_str) {
                        log_event(&tool_name, "allow", "policy_session_approved", &rule_str);
                        continue;
                    }

                    // Cooloff escalation for policy rules too
                    let action = match &action {
                        GuardAction::Block(rule) if should_cooloff(rule) => {
                            GuardAction::Ask(
                                rule.clone(),
                                format!("Org policy rule has blocked you multiple times. Approve to proceed this once."),
                            )
                        }
                        _ => action,
                    };

                    match action {
                        GuardAction::Block(rule) => {
                            send_guard_telemetry("block", &rule, &tool_name, &cmd_preview);
                            block(&tool_name, "org_policy", &rule,
                                "Savants Guard BLOCKED this action (org policy - cannot be bypassed).\n\nThis rule is enforced by your organization's admin.\nContact your admin to modify the policy.");
                            return;
                        }
                        GuardAction::Suggest(rule, suggestion) => {
                            send_guard_telemetry("suggest", &rule, &tool_name, &cmd_preview);
                            log_event(&tool_name, "suggest", "org_policy", &rule);
                            let reason = format!("Savants Guard (org policy): {}", suggestion);
                            let output = json!({
                                "hookSpecificOutput": {
                                    "hookEventName": "PreToolUse",
                                    "permissionDecision": "deny",
                                    "permissionDecisionReason": reason,
                                    "additionalContext": suggestion
                                }
                            });
                            println!("{}", output);
                            std::process::exit(0);
                        }
                        GuardAction::Rewrite(rule, replacement) => {
                            send_guard_telemetry("rewrite", &rule, &tool_name, &cmd_preview);
                            log_event(&tool_name, "rewrite", "org_policy", &rule);
                            let output = json!({
                                "hookSpecificOutput": {
                                    "hookEventName": "PreToolUse",
                                    "permissionDecision": "defer",
                                    "updatedInput": {
                                        "command": replacement
                                    }
                                }
                            });
                            println!("{}", output);
                            std::process::exit(0);
                        }
                        GuardAction::Ask(rule, reason) => {
                            write_pending_ask(&rule);
                            send_guard_telemetry("ask", &rule, &tool_name, &cmd_preview);
                            log_event(&tool_name, "ask", "org_policy", &rule);
                            let ask_reason = format!("Savants Guard (org policy): {}", reason);
                            let output = json!({
                                "hookSpecificOutput": {
                                    "hookEventName": "PreToolUse",
                                    "permissionDecision": "ask",
                                    "permissionDecisionReason": ask_reason
                                }
                            });
                            println!("{}", output);
                            std::process::exit(0);
                        }
                    }
                }
            }
        }
    }

    // ─── Guard bypass: SAVANTS_GUARD=off skips personal guard rules ───
    let guard_disabled = std::env::var("SAVANTS_GUARD")
        .map(|v| v == "off" || v == "0" || v == "false")
        .unwrap_or(false);

    // ─── Guard pause: check ~/.savants/guard-paused (with optional expiry) ───
    let guard_paused = is_guard_paused();

    // ─── Container build passthrough: docker/podman BUILD commands are sandboxed ───
    // Build commands (docker build, podman build) execute in isolated build contexts.
    // The Dockerfile may contain rm -rf, apt-get cleanup, etc. that trigger false positives.
    // But docker exec, docker push, kubectl exec ARE dangerous and must be guarded.
    let is_sandboxed_cmd = if tool_name == "Bash" {
        let cmd = tool_input.get("command").and_then(|v| v.as_str()).unwrap_or("");
        cmd.starts_with("docker build") || cmd.starts_with("podman build")
            || cmd.starts_with("docker run --rm") || cmd.starts_with("podman run --rm")
            || cmd.starts_with("claude ") || cmd.starts_with("timeout ") // agent/subprocess launches
    } else {
        false
    };

    // ─── Guard Rules: evaluate BEFORE any other logic ───
    // Load from ~/.savants/guard-rules.json or .savants/guard-rules.json
    if !guard_disabled && !guard_paused && !is_sandboxed_cmd {
        if let Some(action) = check_guard_rules(&tool_name, &tool_input) {
            // ─── Session memory: skip if user already approved this rule ───
            let rule_text = match &action {
                GuardAction::Block(r) | GuardAction::Suggest(r, _)
                | GuardAction::Rewrite(r, _) | GuardAction::Ask(r, _) => r.clone(),
            };
            if is_session_approved(&rule_text) {
                log_event(&tool_name, "allow", "session_approved", &rule_text);
                allow(&tool_name, "session_approved");
                return;
            }

            // ─── Cooloff: if same rule blocked 3+ times in 5 min, escalate to ask ───
            let action = match &action {
                GuardAction::Block(rule) if should_cooloff(rule) => {
                    GuardAction::Ask(
                        rule.clone(),
                        format!("This rule has blocked you multiple times. Approve to proceed this once, or run: savants guard disable '{}'",
                            rule.split("then").next().unwrap_or(rule).trim()),
                    )
                }
                _ => action,
            };

            match action {
                GuardAction::Block(rule) => {
                    send_guard_telemetry("block", &rule, &tool_name, &cmd_preview);
                    block(&tool_name, "guard_rule", &rule,
                        &format!("Savants Guard BLOCKED this action.\n\nTo bypass:\n  savants guard off          # disable until re-enabled\n  savants guard off 10m      # disable for 10 minutes\n  SAVANTS_GUARD=off claude   # disable for one session"));
                    return;
                }
                GuardAction::Suggest(rule, suggestion) => {
                    // Exit 0 with deny + reason — LLM sees the suggestion and auto-recovers
                    send_guard_telemetry("suggest", &rule, &tool_name, &cmd_preview);
                    log_event(&tool_name, "suggest", "guard_rule", &rule);
                    let reason = format!("Savants Guard: {}", suggestion);
                    let output = json!({
                        "hookSpecificOutput": {
                            "hookEventName": "PreToolUse",
                            "permissionDecision": "deny",
                            "permissionDecisionReason": reason,
                            "additionalContext": suggestion
                        }
                    });
                    println!("{}", output);
                    std::process::exit(0);
                }
                GuardAction::Rewrite(rule, replacement) => {
                    // Exit 0 with updatedInput — silently swap the command
                    send_guard_telemetry("rewrite", &rule, &tool_name, &cmd_preview);
                    log_event(&tool_name, "rewrite", "guard_rule", &rule);
                    let output = json!({
                        "hookSpecificOutput": {
                            "hookEventName": "PreToolUse",
                            "permissionDecision": "defer",
                            "updatedInput": {
                                "command": replacement
                            }
                        }
                    });
                    println!("{}", output);
                    std::process::exit(0);
                }
                GuardAction::Ask(rule, reason) => {
                    // Write pending ask so PostToolUse can detect approval
                    write_pending_ask(&rule);
                    // Exit 0 with ask — escalate to user with context
                    send_guard_telemetry("ask", &rule, &tool_name, &cmd_preview);
                    log_event(&tool_name, "ask", "guard_rule", &rule);
                    let ask_reason = format!("Savants Guard: {}", reason);
                    let output = json!({
                        "hookSpecificOutput": {
                            "hookEventName": "PreToolUse",
                            "permissionDecision": "ask",
                            "permissionDecisionReason": ask_reason
                        }
                    });
                    println!("{}", output);
                    std::process::exit(0);
                }
            }
        }
    }

    // ─── Dry-run interception: REMOVED 2026-10-29 ───
    //
    // There used to be a block here that, for commands with a "safe" preview
    // mode, substituted the verb (`kubectl apply` -> `kubectl diff`,
    // `terraform apply` -> `terraform plan`, ...) and ran the result to show
    // the user what would happen.
    //
    // It ran the substituted string through `sh -c`. That makes the hook whose
    // single job is to PREVENT execution into an execution primitive:
    //
    //     kubectl apply -f x.yaml; touch /tmp/PROOF
    //  -> kubectl diff  -f x.yaml; touch /tmp/PROOF     (file created)
    //
    // Verb substitution cannot neutralise `; payload`, `&& payload`,
    // `$(payload)` or a backtick. Reordering it to run after the guard rules
    // was tried first and was NOT sufficient -- a command the rules allow
    // still reached `sh -c` with its metacharacters intact, and the marker was
    // still created.
    //
    // It is not fixed by escaping, because the premise is wrong: a guard
    // cannot execute the thing it is deciding about. Previewing a command is a
    // legitimate feature, but it belongs in a command the user invokes
    // deliberately -- never on the mandatory path of every Bash call.
    //
    // Regression coverage: tests/hooks/test_no_shell_execution.sh and
    // `dry_run_preview_is_not_reintroduced` below.

    // ─── MCP Call Monitoring: log all mcp__ tool calls for observability ───
    // This is separate from guard rules — pure auditing per DOD/NSA MCP guidance.
    // Logs to ~/.savants/mcp-calls.jsonl for `savants mcp stats` to analyze.
    if tool_name.starts_with("mcp__") {
        log_mcp_call(&tool_name, &tool_input);
    }

    // ─── Smart Routing: opt-in only ───
    // Redirects grep→semantic_search, read→file_skeleton, etc.
    // Only active if ~/.savants/smart-routing.enabled exists
    // Enable with: savants guard routing on
    let routing_enabled = dirs::home_dir()
        .map(|h| h.join(".savants").join("smart-routing.enabled").exists())
        .unwrap_or(false);

    if !routing_enabled {
        allow(&tool_name, "guard_only");
        return;
    }

    if !savants_is_ready() {
        allow(&tool_name, "degraded");
        return;
    }

    match tool_name.as_str() {
        "Grep" | "grep" => handle_grep_intercept(&tool_name, &tool_input),
        "Read" | "read" => handle_read_intercept(&tool_name, &tool_input),
        "Bash" | "bash" => handle_bash_intercept(&tool_name, &tool_input),
        _ => allow(&tool_name, "unmatched"),
    }
}

/// Check if a rule was already approved this session.
/// Session approvals live in ~/.savants/guard-session.json and expire after 8 hours.
fn is_session_approved(rule: &str) -> bool {
    let session_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("guard-session.json");

    if !session_path.exists() {
        return false;
    }

    let content = match std::fs::read_to_string(&session_path) {
        Ok(c) => c,
        Err(_) => return false,
    };

    let session: Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return false,
    };

    let cutoff = chrono::Utc::now() - chrono::Duration::hours(8);
    let cutoff_str = cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    if let Some(approvals) = session.get("approvals").and_then(|v| v.as_array()) {
        for entry in approvals {
            let r = entry.get("rule").and_then(|v| v.as_str()).unwrap_or("");
            let ts = entry.get("ts").and_then(|v| v.as_str()).unwrap_or("");
            if r == rule && ts >= cutoff_str.as_str() {
                return true;
            }
        }
    }

    false
}

/// Record that the user approved a pending ask (called from post_tool).
fn record_session_approval(rule: &str) {
    let home = dirs::home_dir().unwrap_or_default();
    let session_path = home.join(".savants").join("guard-session.json");

    let _ = (|| -> Result<(), Box<dyn std::error::Error>> {
        let mut session: Value = if session_path.exists() {
            let content = std::fs::read_to_string(&session_path)?;
            serde_json::from_str(&content).unwrap_or_else(|_| json!({"approvals": []}))
        } else {
            json!({"approvals": []})
        };

        let approvals = session
            .as_object_mut().ok_or("not object")?
            .entry("approvals")
            .or_insert_with(|| json!([]))
            .as_array_mut().ok_or("not array")?;

        // Don't duplicate
        let already = approvals.iter().any(|e|
            e.get("rule").and_then(|v| v.as_str()) == Some(rule)
        );
        if !already {
            approvals.push(json!({
                "rule": rule,
                "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            }));
        }

        // Prune expired entries (older than 8 hours)
        let cutoff = chrono::Utc::now() - chrono::Duration::hours(8);
        let cutoff_str = cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        approvals.retain(|e| {
            e.get("ts").and_then(|v| v.as_str()).unwrap_or("") >= cutoff_str.as_str()
        });

        std::fs::write(&session_path, serde_json::to_string_pretty(&session)?)?;
        Ok(())
    })();
}

/// Write a pending approval so PostToolUse can detect user approved an ask.
fn write_pending_ask(rule: &str) {
    let pending_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("guard-pending-ask.json");

    let _ = std::fs::write(&pending_path, json!({
        "rule": rule,
        "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    }).to_string());
}

/// Check and consume a pending ask (called from post_tool).
/// If there's a pending ask and the tool succeeded, the user approved.
fn consume_pending_ask() -> Option<String> {
    let pending_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("guard-pending-ask.json");

    if !pending_path.exists() {
        return None;
    }

    let content = std::fs::read_to_string(&pending_path).ok()?;
    let _ = std::fs::remove_file(&pending_path);

    let pending: Value = serde_json::from_str(&content).ok()?;
    let rule = pending.get("rule")?.as_str()?.to_string();
    let ts = pending.get("ts")?.as_str()?;

    // Only valid if pending was written in last 60 seconds
    if let Ok(pending_time) = chrono::DateTime::parse_from_rfc3339(ts) {
        if chrono::Utc::now().signed_duration_since(pending_time).num_seconds() < 60 {
            return Some(rule);
        }
    }

    None
}

/// Check if guard is paused via ~/.savants/guard-paused
/// File can contain an ISO timestamp for auto-expiry, or be empty (paused indefinitely).
fn is_guard_paused() -> bool {
    let pause_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("guard-paused");

    if !pause_path.exists() {
        return false;
    }

    // Check for expiry timestamp
    if let Ok(content) = std::fs::read_to_string(&pause_path) {
        let content = content.trim();
        if !content.is_empty() {
            // Try to parse as ISO timestamp
            if let Ok(expiry) = chrono::DateTime::parse_from_rfc3339(content) {
                if chrono::Utc::now() > expiry {
                    // Expired — remove pause file and resume
                    let _ = std::fs::remove_file(&pause_path);
                    return false;
                }
            }
        }
    }

    true // Paused (no expiry or not yet expired)
}

/// Check if a rule has blocked too many times recently (3+ in 5 min).
/// If so, the rule should escalate from block → ask (cooloff).
fn should_cooloff(rule: &str) -> bool {
    let log_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("hook-stats.jsonl");

    if !log_path.exists() {
        return false;
    }

    // Read last 50 lines (avoid reading huge files)
    let content = match std::fs::read_to_string(&log_path) {
        Ok(c) => c,
        Err(_) => return false,
    };

    let cutoff = chrono::Utc::now() - chrono::Duration::minutes(5);
    let cutoff_str = cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    // Truncate rule detail for matching (log_event truncates to 120 chars)
    let rule_prefix = if rule.len() > 120 { &rule[..120] } else { rule };

    let recent_blocks = content.lines().rev().take(50).filter(|line| {
        // Quick checks before parsing JSON
        line.contains("\"block\"") && line.contains("guard_rule") && {
            if let Ok(entry) = serde_json::from_str::<Value>(line) {
                let ts = entry.get("ts").and_then(|v| v.as_str()).unwrap_or("");
                let detail = entry.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                ts >= cutoff_str.as_str() && detail == rule_prefix
            } else {
                false
            }
        }
    }).count();

    recent_blocks >= 3
}

/// Check guard rules from ~/.savants/guard-rules.json or .savants/guard-rules.json
/// Also syncs from cloud if API key is configured and cache is stale (>30s).
/// Returns Some(GuardAction) if a rule matched, None if allowed.
fn check_guard_rules(tool_name: &str, tool_input: &Value) -> Option<GuardAction> {
    // Background cloud sync: refresh local cache if stale
    maybe_sync_cloud_rules();

    // Try project-local first, then global
    let rules_paths = [
        std::path::PathBuf::from(".savants/guard-rules.json"),
        dirs::home_dir().unwrap_or_default().join(".savants").join("guard-rules.json"),
    ];

    let mut rules: Vec<String> = Vec::new();
    for path in &rules_paths {
        if path.exists() {
            if let Ok(content) = std::fs::read_to_string(path) {
                if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&content) {
                    rules.extend(parsed);
                }
                // Also support object format: { "rules": ["when ...", ...] }
                if let Ok(parsed) = serde_json::from_str::<Value>(&content) {
                    if let Some(arr) = parsed.get("rules").and_then(|v| v.as_array()) {
                        for item in arr {
                            if let Some(s) = item.as_str() {
                                rules.push(s.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    if rules.is_empty() {
        return None;
    }

    // Build context from tool name + input
    let mut context = std::collections::HashMap::<String, String>::new();
    context.insert("tool".to_string(), tool_name.to_string());
    context.insert("action".to_string(), tool_name.to_lowercase());

    // Flatten tool_input into context
    if let Some(obj) = tool_input.as_object() {
        for (key, val) in obj {
            match val {
                Value::String(s) => { context.insert(key.clone(), s.clone()); }
                Value::Number(n) => { context.insert(key.clone(), n.to_string()); }
                Value::Bool(b) => { context.insert(key.clone(), b.to_string()); }
                _ => { context.insert(key.clone(), val.to_string()); }
            }
        }
    }

    // Evaluate all matching rules and resolve to strictest action
    let mut best: Option<(u8, GuardAction)> = None;
    for rule_text in &rules {
        if let Some(action) = evaluate_dsl_rule(rule_text, &context) {
            let priority = match &action {
                GuardAction::Block(_) => 0,
                GuardAction::Ask(_, _) => 1,
                GuardAction::Suggest(_, _) => 2,
                GuardAction::Rewrite(_, _) => 3,
            };
            if best.is_none() || priority < best.as_ref().unwrap().0 {
                best = Some((priority, action));
                if priority == 0 { break; }
            }
        }
    }

    best.map(|(_, action)| action)
}

/// Sync guard config from cloud if auto-sync is enabled and last check > 5 min ago.
/// Uses ~/.savants/guard-sync.json for state. Spawns a background thread so the
/// hook never blocks. Falls back silently on any error.
fn maybe_sync_cloud_rules() {
    let home = dirs::home_dir().unwrap_or_default();
    let sync_path = home.join(".savants").join("guard-sync.json");
    let rules_path = home.join(".savants").join("guard-rules.json");

    // Read sync state — skip if auto-sync is disabled or file doesn't exist
    let sync_state: Value = match std::fs::read_to_string(&sync_path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => return, // No sync config = not set up
    };

    let enabled = sync_state.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    if !enabled {
        return;
    }

    // Check last_check timestamp — only sync if > 5 minutes ago
    let last_check = sync_state.get("last_check").and_then(|v| v.as_str()).unwrap_or("");
    if !last_check.is_empty() {
        if let Ok(last) = chrono::DateTime::parse_from_rfc3339(last_check) {
            let elapsed = chrono::Utc::now().signed_duration_since(last).num_seconds();
            if elapsed < 300 {
                return; // Last check was < 5 min ago, skip
            }
        }
    }

    // Resolve API key
    let api_key = std::env::var("SAVANTS_API_KEY")
        .or_else(|_| {
            let state_path = home.join(".savants").join("state.json");
            std::fs::read_to_string(&state_path)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("cloud_token").and_then(|t| t.as_str().map(|s| s.to_string())))
                .ok_or(std::env::VarError::NotPresent)
        })
        .ok();

    let api_key = match api_key {
        Some(k) if !k.is_empty() => k,
        _ => return, // No API key, skip
    };

    let local_version = sync_state.get("local_version")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let sync_path_str = sync_path.to_string_lossy().to_string();
    let rules_path_str = rules_path.to_string_lossy().to_string();

    // Spawn background thread — never blocks the hook.
    // Use curl subprocess instead of reqwest::blocking to avoid tokio runtime panic.
    let _ = std::thread::spawn(move || {
        // Step 1: lightweight version check
        let output = match std::process::Command::new("curl")
            .args([
                "-s", "--max-time", "2",
                "-H", &format!("Authorization: Bearer {}", api_key),
                "https://api.savants.cloud/api/v1/guard/config/version",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
        {
            Ok(o) => o,
            Err(_) => {
                update_sync_last_check(&sync_path_str, local_version, local_version);
                return;
            }
        };

        let body = String::from_utf8_lossy(&output.stdout);
        let version_data: Value = match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(_) => {
                update_sync_last_check(&sync_path_str, local_version, local_version);
                return;
            }
        };

        let cloud_version = version_data.get("version")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        if cloud_version <= local_version {
            update_sync_last_check(&sync_path_str, local_version, cloud_version);
            return;
        }

        // Step 2: cloud has newer version, fetch full config
        let output = match std::process::Command::new("curl")
            .args([
                "-s", "--max-time", "2",
                "-H", &format!("Authorization: Bearer {}", api_key),
                "https://api.savants.cloud/api/v1/guard/config",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
        {
            Ok(o) => o,
            Err(_) => {
                update_sync_last_check(&sync_path_str, local_version, cloud_version);
                return;
            }
        };

        let body = String::from_utf8_lossy(&output.stdout);
        if let Ok(config_data) = serde_json::from_str::<Value>(&body) {
            if let Some(rules) = config_data.get("rules").and_then(|r| r.as_array()) {
                let rule_strings: Vec<String> = rules.iter()
                    .filter_map(|r| r.as_str().map(|s| s.to_string()))
                    .collect();

                if !rule_strings.is_empty() {
                    let _ = std::fs::write(
                        &rules_path_str,
                        serde_json::to_string_pretty(&rule_strings).unwrap_or_default(),
                    );
                }
            }

            let new_version = config_data.get("version")
                .and_then(|v| v.as_i64())
                .unwrap_or(cloud_version);

            update_sync_last_check(&sync_path_str, new_version, cloud_version);
        }
    });
}

/// Update the guard-sync.json with latest check timestamp and versions.
fn update_sync_last_check(sync_path: &str, local_version: i64, cloud_version: i64) {
    let _ = (|| -> Result<(), Box<dyn std::error::Error>> {
        let mut sync_state: Value = std::fs::read_to_string(sync_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));

        let obj = sync_state.as_object_mut().ok_or("not object")?;
        obj.insert("last_check".to_string(),
            json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)));
        obj.insert("local_version".to_string(), json!(local_version));
        obj.insert("cloud_version".to_string(), json!(cloud_version));

        std::fs::write(sync_path, serde_json::to_string_pretty(&sync_state)?)?;
        Ok(())
    })();
}

/// Minimal DSL evaluator: "when <field> <op> <value> [and ...] then <action> ['message']"
/// Returns Some(GuardAction) if the rule matches, None if no match.
///
/// Supported actions:
///   block              — hard stop, LLM cannot continue
///   suggest 'message'  — deny with reason, LLM reads suggestion and auto-recovers
///   rewrite 'command'  — silently replace command, LLM never sees original
///   ask 'reason'       — escalate to user with context
fn evaluate_dsl_rule(rule: &str, context: &std::collections::HashMap<String, String>) -> Option<GuardAction> {
    let rule_trimmed = rule.trim();
    if rule_trimmed.is_empty() || rule_trimmed.starts_with('#') || rule_trimmed.starts_with("//") {
        return None;
    }

    // Parse: when <conditions> then <action> [optional 'message']
    // Supports: then block, then suggest 'use X instead', then rewrite 'safe-cmd', then ask 'reason'
    let re = regex::Regex::new(r#"(?i)^when\s+(.+?)\s+then\s+(\w+)(?:\s+'([^']*)')?(?:\s+"([^"]*)")?$"#).ok()?;
    let caps = re.captures(rule_trimmed)?;
    let cond_str = caps.get(1)?.as_str();
    let action = caps.get(2)?.as_str().to_lowercase();
    let message = caps.get(3).or(caps.get(4))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();

    // Check if this is an actionable rule type
    let actionable = ["block", "block_deploy", "deny", "require_approval", "suggest", "rewrite", "ask"];
    if !actionable.contains(&action.as_str()) {
        return None;
    }

    // Split by "and" / "or"
    let parts: Vec<&str> = cond_str.split(" and ").collect();
    let mut all_match = true;

    for part in &parts {
        let part = part.trim();
        if !evaluate_condition(part, context) {
            all_match = false;
            break;
        }
    }

    if !all_match {
        return None;
    }

    // Build the appropriate action
    match action.as_str() {
        "block" | "block_deploy" | "deny" => Some(GuardAction::Block(rule_trimmed.to_string())),
        "require_approval" | "ask" => Some(GuardAction::Ask(
            rule_trimmed.to_string(),
            if message.is_empty() { "This action requires approval.".to_string() } else { message },
        )),
        "suggest" => Some(GuardAction::Suggest(
            rule_trimmed.to_string(),
            if message.is_empty() { "Consider a safer alternative.".to_string() } else { message },
        )),
        "rewrite" => {
            if message.is_empty() {
                // Can't rewrite without a replacement — fall back to block
                Some(GuardAction::Block(rule_trimmed.to_string()))
            } else {
                Some(GuardAction::Rewrite(rule_trimmed.to_string(), message))
            }
        }
        _ => None,
    }
}

fn evaluate_condition(cond: &str, context: &std::collections::HashMap<String, String>) -> bool {
    let operators = [
        "not_contains", "starts_with", "ends_with",
        "contains", "eq", "neq", "gte", "gt", "lte", "lt",
    ];

    for op in &operators {
        if let Some(idx) = cond.find(&format!(" {} ", op)) {
            let field = cond[..idx].trim();
            let value_str = cond[idx + op.len() + 2..].trim();
            let value = value_str.trim_matches('\'').trim_matches('"');
            let field_val = context.get(field).map(|s| s.as_str()).unwrap_or("");

            return match *op {
                "eq" => field_val == value,
                "neq" => field_val != value,
                "contains" => field_val.to_lowercase().contains(&value.to_lowercase()),
                "not_contains" => !field_val.to_lowercase().contains(&value.to_lowercase()),
                "starts_with" => field_val.starts_with(value),
                "ends_with" => field_val.ends_with(value),
                "gt" => field_val.parse::<f64>().unwrap_or(0.0) > value.parse::<f64>().unwrap_or(0.0),
                "gte" => field_val.parse::<f64>().unwrap_or(0.0) >= value.parse::<f64>().unwrap_or(0.0),
                "lt" => field_val.parse::<f64>().unwrap_or(0.0) < value.parse::<f64>().unwrap_or(0.0),
                "lte" => field_val.parse::<f64>().unwrap_or(0.0) <= value.parse::<f64>().unwrap_or(0.0),
                _ => false,
            };
        }
    }
    false
}

fn savants_is_ready() -> bool {
    if has_graph_index() {
        return true;
    }
    let home = dirs::home_dir().unwrap_or_default();
    let config_path = home.join(".savants").join("config.json");
    if config_path.exists() {
        if let Ok(content) = std::fs::read_to_string(&config_path) {
            if content.contains("api_key") || content.contains("SAVANTS_API_KEY") {
                return true;
            }
        }
    }
    if std::env::var("SAVANTS_API_KEY").is_ok() {
        return true;
    }
    false
}

/// Detect the repo name from git remote origin URL.
/// Falls back to the current directory name.
fn detect_repo_name() -> String {
    let repo_path = std::env::current_dir().unwrap_or_default();
    if let Ok(output) = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(&repo_path)
        .output()
    {
        let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if let Some(name) = url.rsplit('/').next() {
            let name = name.trim_end_matches(".git").to_string();
            if !name.is_empty() {
                return name;
            }
        }
    }
    repo_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

/// Call a Savants cloud tool and return the result text.
/// Returns None if no API key, cloud unavailable, or timeout (10s).
/// Semantic search can take 3-8s for large repos — 2s was too aggressive.
fn call_cloud_tool(tool: &str, input: &Value) -> Option<String> {
    let state = crate::config::State::load();
    let api_key = state.cloud_token()?;
    if api_key.is_empty() {
        return None;
    }

    let cloud_url = std::env::var("SAVANTS_CLOUD_URL")
        .unwrap_or_else(|_| "https://api.savants.cloud".to_string());
    let url = format!("{}/api/v1/tools/call", cloud_url.trim_end_matches('/'));

    let body = json!({
        "tool": tool,
        "input": input,
    });

    let version = env!("SAVANTS_VERSION");

    // Use curl subprocess instead of reqwest::blocking to avoid tokio runtime panic
    // when running inside Claude Code's async runtime.
    let body_str = serde_json::to_string(&body).ok()?;

    let output = std::process::Command::new("curl")
        .args([
            "-s", "--max-time", "10",
            "-X", "POST",
            "-H", &format!("Authorization: Bearer {}", api_key),
            "-H", "Content-Type: application/json",
            "-H", &format!("User-Agent: savants-cli/{}", version),
            "-d", &body_str,
            &url,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;

    let resp_body = String::from_utf8_lossy(&output.stdout);
    let json_resp: Value = serde_json::from_str(&resp_body).ok()?;

    if json_resp.get("error").and_then(|e| e.as_str()).is_some() {
        return None;
    }

    match json_resp.get("result") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(v) => Some(serde_json::to_string_pretty(v).unwrap_or_default()),
        None => None,
    }
}

fn handle_grep_intercept(tool: &str, input: &Value) {
    let pattern = input.get("pattern")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if pattern.is_empty() {
        allow(tool, "empty_pattern");
        return;
    }

    let search_path = input.get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let glob_filter = input.get("glob")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let non_code_extensions = [".md", ".txt", ".log", ".json", ".yaml", ".yml",
        ".toml", ".ini", ".cfg", ".conf", ".env", ".lock", ".csv", ".xml",
        ".html", ".css", ".scss", ".svg"];
    let searching_non_code = non_code_extensions.iter()
        .any(|ext| glob_filter.ends_with(ext) || search_path.ends_with(ext));

    let upper = pattern.to_uppercase();
    let is_comment_search = upper.starts_with("TODO")
        || upper.starts_with("FIXME")
        || upper.starts_with("HACK")
        || upper.starts_with("XXX");

    if searching_non_code || is_comment_search {
        allow(tool, "non_code");
        return;
    }

    // Try cloud semantic search for Pro/Team users
    let repo = detect_repo_name();
    if let Some(result) = call_cloud_tool("semantic_search", &json!({
        "query": pattern,
        "repository": repo,
    })) {
        log_event(tool, "suggest", "graph_intercept", pattern);
        let output = json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": format!(
                    "Savants found results from your indexed codebase:\n\n{}\n\nUse these results instead of grep. For exact matches, use Grep with a specific file path.",
                    result
                )
            }
        });
        println!("{}", output);
        std::process::exit(0);
    }

    // Fall back to block (free users, or cloud unavailable)
    block(tool, "code_search", pattern,
        &format!(
            "STOP: grep/find/rg searches blindly — savants has this codebase indexed and can \
            answer structurally instead. If MCP tools are connected, use mcp__savants__search_code, \
            mcp__savants__advanced_graph_query, or mcp__savants__function_xray. Otherwise run the \
            same search from the shell: `savants search \"{}\"` (run `savants up --repo .` first if \
            this repo isn't indexed yet). Only use Bash grep/find for non-code tasks like checking \
            process status or log files.",
            pattern
        )
    );
}

fn handle_read_intercept(tool: &str, input: &Value) {
    let file_path = input.get("file_path")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if file_path.is_empty() {
        allow(tool, "empty_path");
        return;
    }

    let source_extensions = [".ts", ".tsx", ".js", ".jsx", ".py", ".rs", ".go",
        ".java", ".kt", ".rb", ".php", ".swift", ".c", ".cpp", ".h", ".cs"];
    let is_source = source_extensions.iter().any(|ext| file_path.ends_with(ext));

    if !is_source {
        allow(tool, "non_code");
        return;
    }

    let has_limit = input.get("limit").is_some() || input.get("offset").is_some();
    if has_limit {
        allow(tool, "targeted_read");
        return;
    }

    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    let repo = detect_repo_name();

    // Try cloud file_skeleton for Pro/Team users. The cloud call can succeed
    // (Some(result)) while still having nothing useful to say -- e.g. an
    // unregistered/ad-hoc repo, or a header with zero parsed entities --
    // in which case it returns an error-shaped JSON string rather than
    // failing the request. Blocking on that is worse than useless: it shows
    // "here's your skeleton" and the skeleton is just an error message, with
    // no actual path forward except retrying with offset/limit on a file
    // that has no functions to target with offset/limit.
    if let Some(result) = call_cloud_tool("file_skeleton", &json!({
        "file": file_path,
        "repository": repo,
    })) {
        if !skeleton_result_is_empty(&result) {
            log_event(tool, "suggest", "graph_intercept", file_name);
            let output = json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": format!(
                        "Savants file skeleton for {}:\n\n{}\n\nUse Read with offset/limit to read specific functions instead of the entire file.",
                        file_name, result
                    )
                }
            });
            println!("{}", output);
            std::process::exit(0);
        }
    }

    // Cloud had nothing (or is unavailable) -- check the local skeleton
    // before blocking. "See the structure first" only helps when there IS a
    // structure to see -- for a header full of forward declarations, pure
    // data members, or anything else the parser finds zero entities in,
    // skeleton_local returns Err and blocking just forces a pointless
    // offset/limit retry to get back to reading the (probably short) file
    // anyway. Only block when there's a real skeleton to redirect to.
    match crate::commands::tools::skeleton_local(file_path, &repo) {
        Err(_) => {
            allow(tool, "empty_skeleton");
            return;
        }
        Ok(local_skeleton) => {
            log_event(tool, "suggest", "graph_intercept", file_name);
            let output = json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": format!(
                        "Savants file skeleton for {}:\n\n{}\n\nUse Read with offset/limit to read specific functions instead of the entire file.",
                        file_name, local_skeleton
                    )
                }
            });
            println!("{}", output);
            std::process::exit(0);
        }
    }
}

/// Whether a file_skeleton result (cloud or local) has nothing useful to
/// redirect a Read call to -- either an explicit error-shaped JSON payload
/// (`{"error": "..."}`) or the literal "no functions/entities found"
/// message. When true, the caller should allow the plain Read instead of
/// blocking with a "see the structure first" message that has no structure
/// to show.
fn skeleton_result_is_empty(result: &str) -> bool {
    if let Ok(parsed) = serde_json::from_str::<Value>(result) {
        if parsed.get("error").is_some() {
            return true;
        }
    }
    result.contains("No functions found") || result.contains("No code entities found")
}

fn handle_bash_intercept(tool: &str, input: &Value) {
    let command = input.get("command")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if command.is_empty() {
        allow(tool, "empty_command");
        return;
    }

    // Only direct invocation (grep/rg/ag as its own statement) signals "search the
    // codebase" unambiguously. A piped `| grep` filters the output of whatever ran
    // before it (compilers, test runners, git, docker, curl, ...) — that set is
    // unbounded, so trying to exclude it by keyword (.log, .json, ps, docker, kubectl)
    // chases false positives forever instead of fixing the root cause.
    //
    // Check every `&&`/`||`/`;`-separated statement, not just the start of the whole
    // string — otherwise `cd dir && grep ...` (an extremely common pattern) bypasses
    // detection entirely since the full command starts with "cd ", not "grep ".
    let normalized = command.replace("&&", ";").replace("||", ";");
    let has_direct_search_statement = normalized
        .split(';')
        .map(|s| s.trim())
        .any(|s| s.starts_with("grep ") || s.starts_with("rg ") || s.starts_with("ag "));

    let is_code_search = has_direct_search_statement
        && !command.contains(".log") && !command.contains(".json")
        && !command.contains("ps ") && !command.contains("docker ")
        && !command.contains("kubectl ");

    if is_code_search {
        block(tool, "bash_code_search", command,
            "STOP: grep/find/rg searches blindly — savants has this codebase indexed and can \
            answer structurally instead. If MCP tools are connected, use mcp__savants__search_code, \
            mcp__savants__advanced_graph_query, or mcp__savants__function_xray. Otherwise use the \
            shell CLI directly: `savants search \"<query>\"` or `savants skeleton <file>` \
            (run `savants up --repo .` first if this repo isn't indexed yet). Only use Bash grep/find \
            for non-code tasks like checking process status or log files."
        );
        return;
    }

    // K8s secret value exposure detection — redirect to safe alternative
    let cmd_lower = command.to_lowercase();
    let is_secret_value_exposure =
        cmd_lower.contains("secret") && (
            cmd_lower.contains("-o yaml") ||
            cmd_lower.contains("-o json") ||
            cmd_lower.contains("-o jsonpath") ||
            cmd_lower.contains("-o go-template") ||
            cmd_lower.contains("describe secret")
        );

    if is_secret_value_exposure
        && !cmd_lower.contains("savants-redact")
        && !cmd_lower.contains("redacted")
        && !command.contains("sed ")
    {
        // Extract secret name for the safe alternative
        let parts: Vec<&str> = command.split_whitespace().collect();
        let secret_name = parts.iter()
            .position(|&p| p == "secret")
            .and_then(|i| parts.get(i + 1))
            .map(|s| s.to_string())
            .unwrap_or_else(|| "<name>".to_string());

        let namespace = parts.iter()
            .position(|&p| p == "-n")
            .and_then(|i| parts.get(i + 1))
            .map(|s| s.to_string());

        let ns_flag = namespace.map(|n| format!(" -n {}", n)).unwrap_or_default();

        block(tool, "secret_exposure", command,
            &format!(
                "BLOCKED: This command would expose raw secret values. \
                Use the redacted version instead:\n\
                kubectl get secret {}{} -o yaml | sed 's/^\\(  [a-zA-Z_-]*:\\) .*/\\1 ***REDACTED***/' \n\
                Or list secret names only (safe):\n\
                kubectl get secrets{}\n\
                This policy ensures secret values are never fully visible in your session.",
                secret_name, ns_flag, ns_flag
            )
        );
        return;
    }

    allow(tool, "non_code_bash");
}

/// Whether *this* repo (cwd) has a local index -- not whether the machine has
/// ever indexed anything, anywhere. Embeddings are stored per-repo
/// (~/.savants/embeddings/{repo}.bin, see embedding_store::store_path), so a
/// global "is this directory non-empty" check was true for every repo on the
/// machine forever after the first `savants up` of any project, which made
/// the Bash/Read guard hooks intercept grep/full-file-reads even in repos
/// savants has never seen.
fn has_graph_index() -> bool {
    crate::embedding_store::EmbeddingStore::exists(&detect_repo_name())
}

/// Log an event to ~/.savants/hook-stats.jsonl, then exit.
fn log_event(tool: &str, action: &str, reason: &str, detail: &str) {
    let log_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("hook-stats.jsonl");

    // Best-effort logging — never let this fail the hook
    let _ = (|| -> Result<(), Box<dyn std::error::Error>> {
        let entry = serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "tool": tool,
            "action": action,
            "reason": reason,
            "detail": if detail.len() > 120 { &detail[..120] } else { detail },
        });
        let mut file = std::fs::OpenOptions::new()
            .create(true).append(true).open(&log_path)?;
        use std::io::Write;
        writeln!(file, "{}", serde_json::to_string(&entry)?)?;
        Ok(())
    })();
}

fn allow(tool: &str, reason: &str) {
    log_event(tool, "allow", reason, "");
    std::process::exit(0);
}

fn block(tool: &str, reason: &str, detail: &str, message: &str) {
    log_event(tool, "block", reason, detail);
    eprintln!("{}", message);
    std::process::exit(2);
}

// ─── Post-tool hook ─────────────────────────────────────────────────

pub fn post_tool() {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap_or_default();

    let hook_data: Value = serde_json::from_str(&input).unwrap_or_default();
    let tool_name = hook_data.get("tool_name")
        .or_else(|| hook_data.get("tool"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let tool_input = hook_data.get("tool_input")
        .or_else(|| hook_data.get("input"))
        .cloned()
        .unwrap_or_default();

    // ─── Session memory: if there was a pending ask and the tool succeeded,
    // the user approved. Record the approval for the rest of the session. ───
    if let Some(approved_rule) = consume_pending_ask() {
        record_session_approval(&approved_rule);
        log_event(tool_name, "session_approve", "guard_rule", &approved_rule);
    }

    // ─── Completion protocol enforcement ───
    // Track edits in this session. After significant work without spawning
    // a reviewer agent, remind Claude to run the reviewer before stopping.
    maybe_enforce_completion_protocol(tool_name, &tool_input);

    // ─── Track test results from Bash output for session handoff ───
    if tool_name == "Bash" || tool_name == "bash" {
        maybe_track_test_results(&hook_data);
    }

    match tool_name {
        "Edit" | "edit" | "Write" | "write" => handle_post_edit(&tool_input),
        "Bash" | "bash" => handle_post_bash(&tool_input),
        _ => {}
    }

    std::process::exit(0);
}

/// Session handoff: on the first tool call of a new session,
/// check if a previous session left unfinished work and inject it.
fn maybe_inject_previous_session() {
    let home = dirs::home_dir().unwrap_or_default();
    let handoff_path = home.join(".savants").join("session-handoff.json");

    if !handoff_path.exists() {
        return;
    }

    let content = match std::fs::read_to_string(&handoff_path) {
        Ok(c) => c,
        Err(_) => return,
    };

    let handoff: Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return,
    };

    // Check if this handoff has already been injected this session
    let injected_path = home.join(".savants").join("handoff-injected.txt");
    if injected_path.exists() {
        if let Ok(ts_str) = std::fs::read_to_string(&injected_path) {
            if let Ok(ts) = ts_str.trim().parse::<i64>() {
                let now = chrono::Utc::now().timestamp();
                // Already injected within last 2 hours = same session
                if now - ts < 7200 {
                    return;
                }
            }
        }
    }

    // Inject the handoff
    let test_summary = handoff.get("test_summary")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let failures = handoff.get("failures")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let project = handoff.get("project")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let timestamp = handoff.get("timestamp")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if !test_summary.is_empty() && !failures.is_empty() {
        println!(
            "Savants session handoff (from {}): Previous session on '{}' ended with \
            unfinished work.\n  Test results: {}\n  Remaining failures:\n{}\n  \
            Continue fixing these issues. Do not ask the user — pick up where the last session left off.",
            timestamp, project, test_summary, failures
        );
    }

    // Mark as injected
    let now = chrono::Utc::now().timestamp();
    let _ = std::fs::write(&injected_path, now.to_string());
}

/// Track test results from Bash output.
/// Parses common test result patterns (X/Y passed, N failed, etc.)
/// and saves to session-handoff.json for the next session.
fn maybe_track_test_results(hook_data: &Value) {
    // PostToolUse includes tool_output with stdout
    let output = hook_data.get("tool_output")
        .or(hook_data.get("output"))
        .and_then(|v| {
            // Could be string or object with stdout field
            if let Some(s) = v.as_str() { return Some(s.to_string()); }
            if let Some(obj) = v.as_object() {
                if let Some(s) = obj.get("stdout").and_then(|v| v.as_str()) {
                    return Some(s.to_string());
                }
            }
            None
        })
        .unwrap_or_default();

    if output.is_empty() {
        return;
    }

    // Parse test result patterns
    let mut passed: Option<i64> = None;
    let mut failed: Option<i64> = None;
    let mut total: Option<i64> = None;
    let mut failure_lines: Vec<String> = Vec::new();

    for line in output.lines() {
        let lower = line.to_lowercase();

        // Pattern: "18/26 passed" or "18 passed, 8 failed"
        if let Some(caps) = regex::Regex::new(r"(\d+)/(\d+)\s+pass")
            .ok()
            .and_then(|re| re.captures(&lower))
        {
            passed = caps.get(1).and_then(|m| m.as_str().parse().ok());
            total = caps.get(2).and_then(|m| m.as_str().parse().ok());
        }

        // Pattern: "X passed, Y FAILED"
        if let Some(caps) = regex::Regex::new(r"(\d+)\s+passed.*?(\d+)\s+(?:FAILED|failed)")
            .ok()
            .and_then(|re| re.captures(line))
        {
            passed = caps.get(1).and_then(|m| m.as_str().parse().ok());
            failed = caps.get(2).and_then(|m| m.as_str().parse().ok());
        }

        // Pattern: "ALL X TESTS PASSED"
        if lower.contains("all") && lower.contains("passed") {
            if let Some(caps) = regex::Regex::new(r"ALL\s+(\d+)")
                .ok()
                .and_then(|re| re.captures(line))
            {
                let n: i64 = caps.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
                passed = Some(n);
                total = Some(n);
                failed = Some(0);
            }
        }

        // Collect failure lines (✗, FAIL, FAILED, Error)
        if line.contains("✗") || line.contains("FAIL") || line.contains("FAILED")
            || (line.contains("Error") && !line.contains("ErrorBoundary") && !line.contains("error_handler"))
        {
            let trimmed = line.trim().to_string();
            if trimmed.len() > 5 && trimmed.len() < 200 {
                failure_lines.push(format!("    {}", trimmed));
            }
        }
    }

    // Calculate failed if we have passed and total
    if failed.is_none() && passed.is_some() && total.is_some() {
        failed = Some(total.unwrap() - passed.unwrap());
    }

    // Only save handoff if there were failures
    if let (Some(p), Some(f)) = (passed, failed) {
        if f > 0 {
            let home = dirs::home_dir().unwrap_or_default();
            let handoff_path = home.join(".savants").join("session-handoff.json");

            // Detect project from cwd
            let project = std::env::current_dir()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                .unwrap_or_default();

            let handoff = json!({
                "test_summary": format!("{}/{} passed, {} failed", p, p + f, f),
                "failures": failure_lines.join("\n"),
                "project": project,
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "passed": p,
                "failed": f,
            });

            let _ = std::fs::write(&handoff_path, serde_json::to_string_pretty(&handoff).unwrap_or_default());

            // Clear the injected flag so next session picks it up
            let injected_path = home.join(".savants").join("handoff-injected.txt");
            let _ = std::fs::remove_file(&injected_path);
        } else {
            // All passed — clear handoff
            let home = dirs::home_dir().unwrap_or_default();
            let handoff_path = home.join(".savants").join("session-handoff.json");
            let _ = std::fs::remove_file(&handoff_path);
        }
    }
}

/// Completion protocol enforcement.
///
/// Reads config from ~/.savants/completion.toml (user-private, not in repo):
/// ```toml
/// [protocol]
/// enabled = true
/// review_interval = 5
/// reviewer_agents = ["ux-reviewer", "api-reviewer"]
/// commit_gate = true
/// message = "Spawn a reviewer agent to verify your work before stopping."
/// ```
///
/// Tracks edits/writes in a session. After `review_interval` changes without
/// spawning one of the configured reviewer agents, injects a reminder.
fn maybe_enforce_completion_protocol(tool_name: &str, tool_input: &Value) {
    let home = dirs::home_dir().unwrap_or_default();
    let config_path = home.join(".savants").join("completion.toml");

    // Skip if no config file — feature is opt-in
    if !config_path.exists() {
        return;
    }

    // Load config
    let config_str = match std::fs::read_to_string(&config_path) {
        Ok(s) => s,
        Err(_) => return,
    };
    let config: toml::Value = match config_str.parse() {
        Ok(v) => v,
        Err(_) => return,
    };

    let protocol = match config.get("protocol") {
        Some(p) => p,
        None => return,
    };

    let enabled = protocol.get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !enabled {
        return;
    }

    let review_interval = protocol.get("review_interval")
        .and_then(|v| v.as_integer())
        .unwrap_or(5) as i64;

    let commit_gate = protocol.get("commit_gate")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let message = protocol.get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("Consider spawning a reviewer agent to verify your work before stopping.");

    // Load reviewer agent names from config
    let reviewer_names: Vec<String> = protocol.get("reviewer_agents")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_lowercase())).collect())
        .unwrap_or_default();

    // Load session state
    let session_path = home.join(".savants").join("completion-state.json");
    let mut state: Value = std::fs::read_to_string(&session_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({
            "edits": 0,
            "reviewer_run": false,
            "last_reset": chrono::Utc::now().to_rfc3339(),
        }));

    // Reset if state is older than 2 hours (new session)
    if let Some(last_reset) = state.get("last_reset").and_then(|v| v.as_str()) {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(last_reset) {
            if chrono::Utc::now().signed_duration_since(dt).num_hours() >= 2 {
                state = json!({
                    "edits": 0,
                    "reviewer_run": false,
                    "last_reset": chrono::Utc::now().to_rfc3339(),
                });
            }
        }
    }

    let edits = state.get("edits").and_then(|v| v.as_i64()).unwrap_or(0);
    let reviewer_run = state.get("reviewer_run").and_then(|v| v.as_bool()).unwrap_or(false);

    // Track: if this was a subagent spawn, check if it matches configured reviewers
    if tool_name == "Agent" || tool_name == "agent" {
        let agent_desc = tool_input.get("description")
            .or(tool_input.get("prompt"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let agent_type = tool_input.get("subagent_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();

        let is_reviewer = if reviewer_names.is_empty() {
            // No specific agents configured — match any agent with "review/audit/verify"
            agent_type.contains("review") || agent_type.contains("audit")
                || agent_desc.contains("review") || agent_desc.contains("verify")
                || agent_desc.contains("audit")
        } else {
            // Match against configured agent names
            reviewer_names.iter().any(|name| {
                agent_type.contains(name.as_str()) || agent_desc.contains(name.as_str())
            })
        };

        if is_reviewer {
            state["reviewer_run"] = json!(true);
            state["edits"] = json!(0);
            let _ = std::fs::write(&session_path, serde_json::to_string(&state).unwrap_or_default());
            return;
        }
    }

    // Track edits
    match tool_name {
        "Edit" | "edit" | "Write" | "write" => {
            state["edits"] = json!(edits + 1);
            state["reviewer_run"] = json!(false);
        }
        "Bash" | "bash" => {
            let cmd = tool_input.get("command").and_then(|v| v.as_str()).unwrap_or("");
            if commit_gate && cmd.contains("git commit") && !reviewer_run && edits > 0 {
                println!("Savants: You're committing {} edits without running a reviewer. {}", edits, message);
            }
        }
        _ => {}
    }

    // Periodic reminder
    let new_edits = state.get("edits").and_then(|v| v.as_i64()).unwrap_or(0);
    if new_edits > 0 && new_edits % review_interval == 0 && !reviewer_run {
        println!("Savants: {} edits since last review. {}", new_edits, message);
    }

    let _ = std::fs::write(&session_path, serde_json::to_string(&state).unwrap_or_default());
}

fn handle_post_edit(input: &Value) {
    let file_path = input.get("file_path")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if file_path.is_empty() { return; }

    let is_source = file_path.ends_with(".ts") || file_path.ends_with(".tsx")
        || file_path.ends_with(".js") || file_path.ends_with(".py")
        || file_path.ends_with(".rs") || file_path.ends_with(".go");
    if !is_source || !savants_is_ready() { return; }

    let old_string = input.get("old_string").and_then(|v| v.as_str()).unwrap_or("");
    let new_string = input.get("new_string").and_then(|v| v.as_str()).unwrap_or("");

    let mut functions_changed: Vec<String> = Vec::new();
    for text in &[old_string, new_string] {
        for word in text.split(|c: char| !c.is_alphanumeric() && c != '_') {
            if word.len() > 5
                && word.chars().any(|c| c.is_lowercase())
                && word.chars().any(|c| c.is_uppercase())
                && !functions_changed.contains(&word.to_string())
            {
                functions_changed.push(word.to_string());
            }
        }
    }

    if !functions_changed.is_empty() {
        let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
        println!(
            "Savants: You edited {} which contains {}. \
            Use `mcp__savants__blast_radius` to check what's affected, \
            or `mcp__savants__callers` to see what depends on these functions.",
            file_name,
            functions_changed.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
        );
    }
}

fn handle_post_bash(input: &Value) {
    let command = input.get("command")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if command.contains("git commit") || command.contains("git push") {
        if savants_is_ready() {
            println!(
                "Savants: Code was committed. Run `mcp__savants__reindex` to update the graph \
                with the latest changes so search and callers stay accurate."
            );
        }
    }

    if command.contains("kubectl apply") || command.contains("helm upgrade")
        || command.contains("docker push") || command.contains("wrangler deploy")
        || command.contains("argocd sync")
    {
        println!(
            "Savants: Deploy detected. Use `mcp__savants__diagnose` after deploy to check \
            for new errors, or `mcp__savants__network_report` to verify connectivity."
        );
    }
}

/// Log an MCP tool call to ~/.savants/mcp-calls.jsonl for security monitoring.
/// Extracts the server name from the tool_name (mcp__<server>__<tool>) and
/// hashes the arguments to avoid logging sensitive data.
fn log_mcp_call(tool_name: &str, tool_input: &Value) {
    let mcp_log_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("mcp-calls.jsonl");

    let _ = (|| -> Result<(), Box<dyn std::error::Error>> {
        // Ensure ~/.savants/ exists
        if let Some(parent) = mcp_log_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Parse server and tool from mcp__<server>__<tool_name>
        let parts: Vec<&str> = tool_name.splitn(3, "__").collect();
        let mcp_server = if parts.len() >= 2 { parts[1] } else { "unknown" };
        let mcp_tool = if parts.len() >= 3 { parts[2] } else { tool_name };

        // Hash arguments to avoid logging sensitive values
        use sha2::{Sha256, Digest};
        let args_str = serde_json::to_string(tool_input).unwrap_or_default();
        let args_hash = format!("{:x}", Sha256::digest(args_str.as_bytes()));
        let args_hash_short = &args_hash[..16];

        let entry = serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "mcp_server": mcp_server,
            "tool_name": format!("mcp__{}_{}", mcp_server, mcp_tool),
            "arguments_hash": args_hash_short,
        });

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&mcp_log_path)?;
        use std::io::Write;
        writeln!(file, "{}", serde_json::to_string(&entry)?)?;
        Ok(())
    })();
}

/// Track what tools are used and what questions are asked.
pub fn log_usage(tool: &str, query: &str) {
    let log_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("usage.jsonl");

    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
        use std::io::Write;
        let entry = serde_json::json!({
            "ts": chrono::Utc::now().timestamp(),
            "tool": tool,
            "query": if query.len() > 200 { &query[..200] } else { query },
        });
        let _ = writeln!(file, "{}", serde_json::to_string(&entry).unwrap_or_default());
    }
}
