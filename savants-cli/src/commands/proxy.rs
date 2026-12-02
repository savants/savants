//! `savants proxy` (#42, P0.3) — minimal runnable Anthropic↔OpenAI translation proxy.
//!
//! Thin HTTP wrapper around `crate::anthropic_translate` (all translation logic, all the
//! tests, live there — this file does I/O only). Serves the one route Claude Code actually
//! calls (`POST /v1/messages`, Anthropic's Messages API), forwards to an OpenAI-compatible
//! backend's `/chat/completions`, and translates the response back — non-streaming and
//! streaming (SSE) both. See `docs/proxy-evaluation.md` for why this exists as a Rust
//! subcommand instead of shipping LiteLLM to customers.
//!
//! `--backend-key` is the *backend's* API key (e.g. a vLLM `VLLM_API_KEY`) — never the operator's
//! real Anthropic key, never OAuth. Point Claude Code at this proxy with:
//! ```text
//! ANTHROPIC_BASE_URL=http://127.0.0.1:4000 ANTHROPIC_API_KEY=anything claude
//! ```
//! (Claude Code requires *some* value in `ANTHROPIC_API_KEY`; this proxy does not check it —
//! auth to the real backend happens via `--backend-key`, forwarded server-side.)

use crate::anthropic_translate::{
    anthropic_request_to_openai, openai_error_to_anthropic, openai_response_to_anthropic,
    AnthropicRequest, AnthropicStreamEncoder, OpenAiChatResponse, OpenAiChunk,
};
use axum::{
    body::{Body, Bytes},
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use colored::*;
use futures::StreamExt;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Clone)]
struct ProxyState {
    backend_url: String,
    backend_key: String,
    client: reqwest::Client,
}

pub async fn run(listen: String, backend: String, backend_key: String) {
    let state = Arc::new(ProxyState {
        backend_url: backend.trim_end_matches('/').to_string(),
        backend_key,
        client: reqwest::Client::new(),
    });

    let app = Router::new()
        .route("/v1/messages", post(handle_messages))
        .route("/health", axum::routing::get(|| async { "ok" }))
        .with_state(state.clone());

    println!("{}", "savants proxy".bold());
    println!("  listening:  {}", format!("http://{}", listen).cyan());
    println!("  route:      POST /v1/messages  (Anthropic Messages API)");
    println!("  backend:    {}", format!("{}/chat/completions", state.backend_url).cyan());
    println!();
    println!("  Point Claude Code at this proxy:");
    println!(
        "    {} {}",
        "ANTHROPIC_BASE_URL=".dimmed(),
        format!("http://{} ANTHROPIC_API_KEY=anything claude", listen).green()
    );
    println!();

    let listener = match tokio::net::TcpListener::bind(&listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{}: failed to bind {}: {}", "Error".red(), listen, e);
            std::process::exit(1);
        }
    };

    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("{}: proxy server error: {}", "Error".red(), e);
        std::process::exit(1);
    }
}

fn error_response(status: StatusCode, message: &str) -> Response {
    let body = json!({
        "type": "error",
        "error": {"type": "api_error", "message": message}
    });
    (status, Json(body)).into_response()
}

async fn handle_messages(State(state): State<Arc<ProxyState>>, body: Bytes) -> Response {
    let anthropic_req: AnthropicRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("invalid Anthropic Messages request body: {}", e),
            )
        }
    };

    let wants_stream = anthropic_req.stream;
    let model = anthropic_req.model.clone();
    let openai_req = anthropic_request_to_openai(&anthropic_req);

    let url = format!("{}/chat/completions", state.backend_url);
    let mut req_builder = state.client.post(&url).json(&openai_req);
    if !state.backend_key.is_empty() {
        req_builder = req_builder.bearer_auth(&state.backend_key);
    }

    let resp = match req_builder.send().await {
        Ok(r) => r,
        Err(e) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("backend request to {} failed: {}", url, e),
            )
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let body_bytes = resp.bytes().await.unwrap_or_default();
        let err_val: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| {
            json!({"error": {"message": String::from_utf8_lossy(&body_bytes).to_string(), "type": "api_error"}})
        });
        let anthropic_err = openai_error_to_anthropic(&err_val);
        let mapped_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return (mapped_status, Json(anthropic_err)).into_response();
    }

    if wants_stream {
        stream_translated_response(resp, model)
    } else {
        match resp.json::<OpenAiChatResponse>().await {
            Ok(openai_resp) => {
                let anthropic_resp = openai_response_to_anthropic(&openai_resp);
                (StatusCode::OK, Json(anthropic_resp)).into_response()
            }
            Err(e) => error_response(
                StatusCode::BAD_GATEWAY,
                &format!("backend returned a response this proxy couldn't parse: {}", e),
            ),
        }
    }
}

/// Consume the backend's OpenAI-shaped SSE stream and re-emit it as Anthropic-shaped SSE,
/// chunk by chunk, via `AnthropicStreamEncoder`. Backend SSE framing is the standard
/// `data: <json>\n\n` lines terminated by a literal `data: [DONE]\n\n`.
pub(crate) fn stream_translated_response(resp: reqwest::Response, model: String) -> Response {
    stream_translated_sse(resp.bytes_stream(), model)
}

/// The same translation over an already-opened body stream, so a caller that
/// has consumed part of the body can hand back the WHOLE of it.
///
/// Needed by W1 (docs/design/FAILOVER-ARCHITECTURE.md §3.6): the streaming
/// forwarder reads the first content chunk off the socket to decide whether a
/// backend actually started generating, and `response.bytes_stream()` then
/// yields only the remainder. Translating that remainder would drop the
/// user's first tokens.
pub(crate) fn stream_translated_sse(
    body: impl futures::Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
    model: String,
) -> Response {
    let message_id = format!("msg_{}", uuid::Uuid::new_v4().simple());

    let sse_stream = async_stream::stream! {
        let mut encoder = AnthropicStreamEncoder::new(message_id, model);
        // Input token count isn't known at stream start from most OpenAI-compatible backends
        // (usage typically only arrives on the final chunk, if at all) -- 0 is a documented
        // placeholder, not a real count. Anthropic clients treat message_start's usage as
        // provisional and reconcile against message_delta's usage at stream end anyway.
        for ev in encoder.message_start(0) {
            yield Ok::<Bytes, std::io::Error>(Bytes::from(ev.to_sse()));
        }

        let mut buf = String::new();
        let mut byte_stream = Box::pin(body);
        while let Some(next) = byte_stream.next().await {
            let bytes = match next {
                Ok(b) => b,
                Err(_) => break,
            };
            buf.push_str(&String::from_utf8_lossy(&bytes));

            while let Some(pos) = buf.find("\n\n") {
                let block: String = buf.drain(..pos + 2).collect();
                for line in block.lines() {
                    let Some(data) = line.strip_prefix("data: ").or_else(|| line.strip_prefix("data:")) else {
                        continue;
                    };
                    let data = data.trim();
                    if data.is_empty() || data == "[DONE]" {
                        continue;
                    }
                    match serde_json::from_str::<OpenAiChunk>(data) {
                        Ok(openai_chunk) => {
                            for ev in encoder.on_chunk(&openai_chunk) {
                                yield Ok::<Bytes, std::io::Error>(Bytes::from(ev.to_sse()));
                            }
                        }
                        Err(_) => continue, // malformed/unknown line from backend -- skip, don't kill the stream
                    }
                }
            }
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(Body::from_stream(sse_stream))
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to build stream response"))
}
