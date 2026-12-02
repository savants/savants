use colored::*;
use crate::config::State;

const CLOUD_ENDPOINT: &str = "https://api.savants.cloud";

pub async fn run() {
    let state = State::load();

    // Use the durable API key (falls back to the device token only if no
    // durable key was ever saved) -- not `cloud_device_token` alone. That
    // short-lived device JWT has no refresh flow; keying this off it meant
    // `savants usage` could report "not connected" purely from a device
    // session expiring while the durable key still worked fine. See
    // ENGINEERING-STANDARDS.md §8 / task #60.
    let token = match state.cloud_token() {
        Some(t) if !t.is_empty() => t,
        _ => {
            println!("{}", "Not connected to savants.cloud".yellow());
            println!("  Run {} to connect.", "savants connect".cyan());
            return;
        }
    };

    println!("{}", "Savants Usage".bold());
    println!();

    let client = reqwest::Client::new();
    let resp = match client.get(&format!("{}/api/v1/usage", CLOUD_ENDPOINT))
        .header("Authorization", format!("Bearer {}", token))
        .send().await
    {
        Ok(r) if r.status().is_success() => {
            r.json::<serde_json::Value>().await.unwrap_or_default()
        }
        Ok(r) if r.status().as_u16() == 401 => {
            println!("  {} Session expired. Run {} again.", "●".red(), "savants connect".cyan());
            return;
        }
        Ok(r) => {
            println!("  {} Cloud returned: {}", "●".red(), r.status());
            return;
        }
        Err(e) => {
            println!("  {} Could not reach savants.cloud: {}", "●".red(), e);
            return;
        }
    };

    // 2026-10-29. Three of the five fields this function read DO NOT EXIST in
    // the response, and each `unwrap_or` turned that into a confident lie:
    //
    //   CLI read              server sends     printed
    //   "period"              "month"          Period: ?
    //   "total_cost_cents"    (nothing)        Total cost: $0.00
    //   "free_remaining"      (nothing)        (quota line suppressed)
    //
    // So the command reported "Total cost: $0.00" while the router ledger held
    // $14.79 of real spend. The operator saw "$1.18 paid" on the statusline and
    // $0.00 here and asked which was true. Neither was: the statusline had a
    // 100x divisor bug (fixed in commands/router.rs) and this figure was
    // invented by `unwrap_or(0)` on an absent key.
    //
    // An absent field is UNKNOWN, never zero -- the same rule as
    // `telemetry_enabled`, applied to money. $0.00 is a measurement; a missing
    // key is the absence of one, and printing the former for the latter tells
    // the customer their spend is nil.
    //
    // The endpoint has no cost data at all (keys: breakdown, limit, month,
    // org_id, plan, remaining, total_calls, value). It counts MCP TOOL CALLS.
    // The router ledger counts LLM REQUESTS IT PROXIED, which is a different
    // population -- 2601 vs 2837 here -- so one cannot be substituted for the
    // other. Until the endpoint reports cost, this command says where the
    // number lives instead of fabricating one.
    let period = resp
        .get("month")
        .or_else(|| resp.get("period"))
        .and_then(|v| v.as_str());
    let total_calls = resp.get("total_calls").and_then(|v| v.as_i64());
    let total_cost_cents = resp.get("total_cost_cents").and_then(|v| v.as_i64());
    let plan = resp.get("plan").and_then(|v| v.as_str());
    let free_remaining = resp.get("free_remaining").and_then(|v| v.as_i64()).unwrap_or(-1);

    println!("  Period:     {}", period.unwrap_or("not reported").cyan());
    println!("  Plan:       {}", plan.unwrap_or("not reported").green());
    match total_calls {
        Some(n) => println!("  Total calls: {}", n.to_string().bold()),
        None => println!("  Total calls: {}", "not reported".dimmed()),
    }
    match total_cost_cents {
        Some(c) => println!("  Total cost:  ${:.2}", c as f64 / 100.0),
        None => {
            println!("  Total cost:  {}", "not reported by this endpoint".dimmed());
            println!(
                "               {} counts MCP tool calls, not spend.",
                "savants usage".dimmed()
            );
            println!(
                "               For routed LLM spend: {}",
                "savants router status".cyan()
            );
        }
    }
    println!();

    if free_remaining >= 0 {
        if free_remaining > 0 {
            println!("  Free tier:   {} calls remaining", free_remaining.to_string().green());
        } else {
            println!("  {} Free tier exhausted.", "●".yellow());
            println!("    Upgrade to PAYG: {}", "https://savants.cloud/billing".cyan());
        }
        println!();
    }

    // Per-tool breakdown
    if let Some(tools) = resp.get("by_tool").and_then(|v| v.as_array()) {
        if !tools.is_empty() {
            println!("  {:<25} {:>6} {:>8} {:>10}", "Tool".dimmed(), "Calls".dimmed(), "Avg ms".dimmed(), "Cost".dimmed());
            println!("  {}", "-".repeat(55).dimmed());
            for tool in tools {
                let name = tool.get("tool").and_then(|v| v.as_str()).unwrap_or("?");
                let calls = tool.get("calls").and_then(|v| v.as_i64()).unwrap_or(0);
                let avg_ms = tool.get("avg_duration_ms").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let cost_cents = tool.get("cost_cents").and_then(|v| v.as_i64()).unwrap_or(0);

                let cost_str = if cost_cents == 0 {
                    "free".green().to_string()
                } else {
                    format!("${:.2}", cost_cents as f64 / 100.0)
                };

                println!("  {:<25} {:>6} {:>7.0}ms {:>10}", name, calls, avg_ms, cost_str);
            }
        }
    }
}
