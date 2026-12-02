//! MCP-layer guard enforcement: evaluates guard rules from
//! ~/.savants/guard-rules.json and .savants/guard-rules.json
//! before dispatching any tool call.
//!
//! This runs inside the MCP server itself, so guards work with
//! ANY MCP client (Claude Code, OpenCode, Cursor, etc.), not just
//! Claude Code's PreToolUse hooks.

use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug)]
pub enum GuardAction {
    Block(String),
    Suggest(String, String),
    Rewrite(String, String),
    Ask(String, String),
}

/// Check guard rules against a tool call. Returns Some(action) if blocked/restricted.
pub fn check_guard_rules(tool_name: &str, tool_input: &Value) -> Option<GuardAction> {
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

    // Also load enforced org policy
    let policy_path = dirs::home_dir().unwrap_or_default().join(".savants").join("org-policy.json");
    if policy_path.exists() {
        if let Ok(content) = std::fs::read_to_string(&policy_path) {
            if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&content) {
                rules.extend(parsed);
            }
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

    if rules.is_empty() {
        return None;
    }

    let mut context = HashMap::<String, String>::new();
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

/// Format a guard action as an MCP error message for the client.
pub fn guard_error_message(action: &GuardAction) -> String {
    match action {
        GuardAction::Block(rule) => {
            format!("[savants guard] BLOCKED by rule: {}", rule)
        }
        GuardAction::Ask(rule, reason) => {
            format!("[savants guard] Requires approval: {} — {}", rule, reason)
        }
        GuardAction::Suggest(rule, suggestion) => {
            format!("[savants guard] Blocked with suggestion: {} — {}", rule, suggestion)
        }
        GuardAction::Rewrite(rule, _) => {
            format!("[savants guard] Rewritten by rule: {}", rule)
        }
    }
}

fn evaluate_dsl_rule(rule: &str, context: &HashMap<String, String>) -> Option<GuardAction> {
    let rule_trimmed = rule.trim();
    if rule_trimmed.is_empty() || rule_trimmed.starts_with('#') || rule_trimmed.starts_with("//") {
        return None;
    }

    let re = regex::Regex::new(r#"(?i)^when\s+(.+?)\s+then\s+(\w+)(?:\s+'([^']*)')?(?:\s+"([^"]*)")?$"#).ok()?;
    let caps = re.captures(rule_trimmed)?;
    let cond_str = caps.get(1)?.as_str();
    let action = caps.get(2)?.as_str().to_lowercase();
    let message = caps.get(3).or(caps.get(4))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();

    let actionable = ["block", "block_deploy", "deny", "require_approval", "suggest", "rewrite", "ask"];
    if !actionable.contains(&action.as_str()) {
        return None;
    }

    let parts: Vec<&str> = cond_str.split(" and ").collect();
    for part in &parts {
        if !evaluate_condition(part.trim(), context) {
            return None;
        }
    }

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
                Some(GuardAction::Block(rule_trimmed.to_string()))
            } else {
                Some(GuardAction::Rewrite(rule_trimmed.to_string(), message))
            }
        }
        _ => None,
    }
}

fn evaluate_condition(cond: &str, context: &HashMap<String, String>) -> bool {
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
