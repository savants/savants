//! Anthropic Messages API ↔ OpenAI Chat Completions API translation (#42, P0.3).
//!
//! This is the tested core `#51` (Savants Router) inherits per `docs/proxy-evaluation.md` —
//! translation logic lives here, once, typed and tested; `#51`'s job is backend selection and
//! failover, not re-deriving this state machine. `src/commands/proxy.rs` is the thin HTTP
//! wrapper that calls into this module; nothing in this file does I/O.
//!
//! ## Scope
//! - Non-streaming request translation: Anthropic `POST /v1/messages` body → OpenAI
//!   `POST /v1/chat/completions` body ([`anthropic_request_to_openai`]).
//! - Non-streaming response translation: OpenAI chat-completion response → Anthropic message
//!   response ([`openai_response_to_anthropic`]).
//! - Streaming: [`AnthropicStreamEncoder`] consumes OpenAI `chat.completion.chunk` events one at
//!   a time and emits the corresponding Anthropic SSE event(s)
//!   (`message_start`/`content_block_start`/`content_block_delta`/`content_block_stop`/
//!   `message_delta`/`message_stop`).
//! - `stop_reason` ↔ `finish_reason` mapping ([`finish_reason_to_stop_reason`] /
//!   [`stop_reason_to_finish_reason`]).
//! - Error body passthrough ([`openai_error_to_anthropic`]) — never drop the upstream message.
//!
//! ## Known limitations (documented, not silently swallowed)
//! - Multiple OpenAI `choices` are not supported (Anthropic's Messages API has no concept of
//!   multiple completions per request) — only `choices[0]` is translated; this mirrors what every
//!   Anthropic-facing client expects since Claude Code never requests `n > 1`.
//! - If a tool call's `arguments` string is not valid JSON by the time streaming closes the
//!   block, [`openai_response_to_anthropic`] falls back to `{}` for the non-streaming path rather
//!   than failing the whole response — the raw string is preserved in the block under
//!   `_raw_arguments` for debuggability. Streaming passes `partial_json` straight through
//!   uninterpreted (Anthropic clients parse it incrementally themselves), so this limitation is
//!   non-streaming-only.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

// ===========================================================================
// Anthropic types
// ===========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicRequest {
    pub model: String,
    pub max_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<AnthropicSystem>,
    pub messages: Vec<AnthropicMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<AnthropicTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
    #[serde(default)]
    pub stream: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnthropicSystem {
    Text(String),
    Blocks(Vec<AnthropicSystemBlock>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicSystemBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicMessage {
    pub role: String,
    pub content: AnthropicContent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnthropicContent {
    Text(String),
    Blocks(Vec<AnthropicContentBlock>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnthropicContentBlock {
    Text {
        text: String,
    },
    /// Reasoning-model chain of thought.
    ///
    /// 2026-10-17: this variant did not exist, and serde's tagged-enum
    /// deserialization REJECTS an unmodelled tag rather than skipping it —
    /// probed directly: "unknown variant `thinking`, expected one of `text`,
    /// `tool_use`, `tool_result`". So the whole response failed to parse and
    /// the hop surfaced a transport error, not a partial answer. The cloud
    /// translator happened to drop reasoning content before it reached here,
    /// which hid this; fixing the cloud without this variant would have
    /// turned silent content loss into a hard failure on every reasoning
    /// model.
    ///
    /// `signature` is optional: Anthropic attaches one to its own thinking
    /// blocks, translated ones have none, and demanding it would reject the
    /// very responses this variant exists to accept.
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Thinking withheld by the upstream. Modelled for the same reason as
    /// `Thinking`: an unmodelled tag is a parse failure, not a skipped block.
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<Value>,
        #[serde(default)]
        is_error: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub response_type: String,
    pub role: String,
    pub model: String,
    pub content: Vec<AnthropicContentBlock>,
    pub stop_reason: Option<String>,
    pub stop_sequence: Option<String>,
    pub usage: AnthropicUsage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

/// One Anthropic SSE event: `event: <event>\ndata: <json>\n\n`.
#[derive(Debug, Clone, PartialEq)]
pub struct AnthropicSseEvent {
    pub event: String,
    pub data: Value,
}

impl AnthropicSseEvent {
    pub fn to_sse(&self) -> String {
        format!("event: {}\ndata: {}\n\n", self.event, self.data)
    }
}

// ===========================================================================
// OpenAI types
// ===========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiRequest {
    pub model: String,
    pub messages: Vec<OpenAiMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<OpenAiTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    #[serde(default)]
    pub stream: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<OpenAiToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: OpenAiFunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiFunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiTool {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: OpenAiFunctionDef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiFunctionDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiChatResponse {
    pub id: String,
    #[serde(default)]
    pub model: String,
    pub choices: Vec<OpenAiChoice>,
    #[serde(default)]
    pub usage: Option<OpenAiUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiChoice {
    pub index: u32,
    pub message: OpenAiMessage,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    #[serde(default)]
    pub total_tokens: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiChunk {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub model: String,
    pub choices: Vec<OpenAiChunkChoice>,
    #[serde(default)]
    pub usage: Option<OpenAiUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiChunkChoice {
    #[serde(default)]
    pub index: u32,
    pub delta: OpenAiDelta,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenAiDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<OpenAiToolCallDelta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiToolCallDelta {
    pub index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<OpenAiFunctionCallDelta>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenAiFunctionCallDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

// ===========================================================================
// stop_reason <-> finish_reason
// ===========================================================================

pub fn finish_reason_to_stop_reason(finish_reason: &str) -> &'static str {
    match finish_reason {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        // "content_filter" and anything unrecognized: no Anthropic equivalent exists, and
        // surfacing an error here would be worse than a graceful (if imprecise) end_turn --
        // the client already has whatever content came through.
        _ => "end_turn",
    }
}

pub fn stop_reason_to_finish_reason(stop_reason: &str) -> &'static str {
    match stop_reason {
        "end_turn" | "stop_sequence" => "stop",
        "max_tokens" => "length",
        "tool_use" => "tool_calls",
        _ => "stop",
    }
}

// ===========================================================================
// Request translation: Anthropic -> OpenAI
// ===========================================================================

pub fn anthropic_request_to_openai(req: &AnthropicRequest) -> OpenAiRequest {
    let mut messages = Vec::new();

    if let Some(system) = &req.system {
        let text = match system {
            AnthropicSystem::Text(s) => s.clone(),
            AnthropicSystem::Blocks(blocks) => blocks
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n"),
        };
        if !text.is_empty() {
            messages.push(OpenAiMessage {
                role: "system".to_string(),
                content: Some(text),
                tool_calls: vec![],
                tool_call_id: None,
            });
        }
    }

    for m in &req.messages {
        match &m.content {
            AnthropicContent::Text(text) => {
                messages.push(OpenAiMessage {
                    role: m.role.clone(),
                    content: Some(text.clone()),
                    tool_calls: vec![],
                    tool_call_id: None,
                });
            }
            AnthropicContent::Blocks(blocks) => {
                // Anthropic interleaves text/tool_use/tool_result in one content array; OpenAI
                // needs them split: text+tool_calls collapse into one assistant message, each
                // tool_result becomes its own separate `role: tool` message (OpenAI requires
                // one tool message per tool_call_id, immediately after the assistant turn that
                // issued it).
                let mut text_parts = Vec::new();
                let mut tool_calls = Vec::new();
                let mut tool_results: Vec<(String, String)> = Vec::new();

                for block in blocks {
                    match block {
                        AnthropicContentBlock::Text { text } => text_parts.push(text.clone()),
                        // Prior-turn reasoning replayed by the client. The
                        // OpenAI chat shape has no slot for it — `reasoning_content`
                        // is response-only — and folding it into the prompt text
                        // would feed the model its own chain of thought as though
                        // the user had written it. Dropped on the REQUEST leg only;
                        // the response leg carries it through as a thinking block.
                        AnthropicContentBlock::Thinking { .. }
                        | AnthropicContentBlock::RedactedThinking { .. } => {}
                        AnthropicContentBlock::ToolUse { id, name, input } => {
                            tool_calls.push(OpenAiToolCall {
                                id: id.clone(),
                                call_type: "function".to_string(),
                                function: OpenAiFunctionCall {
                                    name: name.clone(),
                                    arguments: serde_json::to_string(input)
                                        .unwrap_or_else(|_| "{}".to_string()),
                                },
                            });
                        }
                        AnthropicContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => {
                            let content_str = match content {
                                Some(Value::String(s)) => s.clone(),
                                Some(other) => other.to_string(),
                                None => String::new(),
                            };
                            tool_results.push((tool_use_id.clone(), content_str));
                        }
                    }
                }

                let joined_text = text_parts.join("\n");
                if !tool_calls.is_empty() {
                    messages.push(OpenAiMessage {
                        role: m.role.clone(),
                        content: if joined_text.is_empty() {
                            None
                        } else {
                            Some(joined_text)
                        },
                        tool_calls,
                        tool_call_id: None,
                    });
                } else if !joined_text.is_empty() {
                    messages.push(OpenAiMessage {
                        role: m.role.clone(),
                        content: Some(joined_text),
                        tool_calls: vec![],
                        tool_call_id: None,
                    });
                }

                for (tool_use_id, content_str) in tool_results {
                    messages.push(OpenAiMessage {
                        role: "tool".to_string(),
                        content: Some(content_str),
                        tool_calls: vec![],
                        tool_call_id: Some(tool_use_id),
                    });
                }
            }
        }
    }

    let tools = req
        .tools
        .iter()
        .map(|t| OpenAiTool {
            tool_type: "function".to_string(),
            function: OpenAiFunctionDef {
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: t.input_schema.clone(),
            },
        })
        .collect();

    let tool_choice = req.tool_choice.as_ref().map(translate_tool_choice_to_openai);

    OpenAiRequest {
        model: req.model.clone(),
        messages,
        tools,
        tool_choice,
        max_tokens: Some(req.max_tokens),
        temperature: req.temperature,
        stop: if req.stop_sequences.is_empty() {
            None
        } else {
            Some(req.stop_sequences.clone())
        },
        stream: req.stream,
    }
}

/// Anthropic `tool_choice` (`{"type":"auto"|"any"|"tool","name"?}`) -> OpenAI's shape
/// (`"auto"|"required"|"none"|{"type":"function","function":{"name"}}`).
fn translate_tool_choice_to_openai(tc: &Value) -> Value {
    match tc.get("type").and_then(|t| t.as_str()) {
        Some("auto") => json!("auto"),
        Some("any") => json!("required"),
        Some("none") => json!("none"),
        Some("tool") => {
            let name = tc.get("name").and_then(|n| n.as_str()).unwrap_or("");
            json!({"type": "function", "function": {"name": name}})
        }
        // Unrecognized shape: fail open to "auto" rather than dropping the request's intent
        // entirely or panicking on a field a future Anthropic API version might add.
        _ => json!("auto"),
    }
}

// ===========================================================================
// Response translation: OpenAI -> Anthropic
// ===========================================================================

pub fn openai_response_to_anthropic(resp: &OpenAiChatResponse) -> AnthropicResponse {
    // Only choices[0] is translated -- see module-level "Known limitations".
    let choice = resp.choices.first();
    let msg = choice.map(|c| &c.message);

    let mut content = Vec::new();
    if let Some(msg) = msg {
        if let Some(text) = &msg.content {
            if !text.is_empty() {
                content.push(AnthropicContentBlock::Text { text: text.clone() });
            }
        }
        for tc in &msg.tool_calls {
            let input = serde_json::from_str::<Value>(&tc.function.arguments).unwrap_or_else(|_| {
                json!({ "_raw_arguments": tc.function.arguments })
            });
            content.push(AnthropicContentBlock::ToolUse {
                id: tc.id.clone(),
                name: tc.function.name.clone(),
                input,
            });
        }
    }

    let stop_reason = choice
        .and_then(|c| c.finish_reason.as_deref())
        .map(|fr| finish_reason_to_stop_reason(fr).to_string());

    let usage = resp
        .usage
        .as_ref()
        .map(|u| AnthropicUsage {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
        })
        .unwrap_or(AnthropicUsage {
            input_tokens: 0,
            output_tokens: 0,
        });

    let id = match resp.id.strip_prefix("chatcmpl-") {
        Some(rest) => format!("msg_{}", rest),
        None => format!("msg_{}", resp.id),
    };

    AnthropicResponse {
        id,
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        model: resp.model.clone(),
        content,
        stop_reason,
        stop_sequence: None,
        usage,
    }
}

// ===========================================================================
// Error passthrough
// ===========================================================================

/// Translate an OpenAI-shaped error body (`{"error":{"message","type","code"}}`) into an
/// Anthropic-shaped one (`{"type":"error","error":{"type","message"}}`). Never drops the
/// upstream message, even for an unrecognized `type`.
pub fn openai_error_to_anthropic(openai_err: &Value) -> Value {
    let message = openai_err["error"]["message"]
        .as_str()
        .unwrap_or("unknown upstream error")
        .to_string();
    let openai_type = openai_err["error"]["type"].as_str().unwrap_or("");

    // Only mapped to Anthropic's own known error types when we're confident of the
    // equivalence; anything else (including future OpenAI error types we've never seen)
    // falls back to "api_error" but keeps the real message -- never invent a message.
    let mapped_type = match openai_type {
        "invalid_request_error" => "invalid_request_error",
        "authentication_error" => "authentication_error",
        "permission_error" => "permission_error",
        "not_found_error" => "not_found_error",
        "rate_limit_error" => "rate_limit_error",
        _ => "api_error",
    };

    json!({
        "type": "error",
        "error": {
            "type": mapped_type,
            "message": message,
        }
    })
}

// ===========================================================================
// Streaming: OpenAI chunk stream -> Anthropic SSE events
// ===========================================================================

#[derive(Debug, Clone, PartialEq)]
enum OpenBlock {
    None,
    Text { index: u32 },
    ToolUse { index: u32, openai_tool_index: u32 },
}

/// Stateful translator: feed it OpenAI `chat.completion.chunk` payloads in arrival order, get
/// back the Anthropic SSE events to forward to the client. One instance per in-flight request.
pub struct AnthropicStreamEncoder {
    message_id: String,
    model: String,
    next_content_index: u32,
    open_block: OpenBlock,
    /// Fallback output-token count if a chunk's `finish_reason` arrives without a `usage`
    /// object (some OpenAI-compatible backends only send usage on the very last chunk, some
    /// send none at all until the connection closes) -- see `on_chunk`'s finish handling.
    output_tokens: u32,
}

impl AnthropicStreamEncoder {
    pub fn new(message_id: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            message_id: message_id.into(),
            model: model.into(),
            next_content_index: 0,
            open_block: OpenBlock::None,
            output_tokens: 0,
        }
    }

    /// Emits `message_start` (and the `ping` Anthropic always sends right after). Call once,
    /// before the first [`Self::on_chunk`].
    pub fn message_start(&mut self, input_tokens: u32) -> Vec<AnthropicSseEvent> {
        vec![
            AnthropicSseEvent {
                event: "message_start".to_string(),
                data: json!({
                    "type": "message_start",
                    "message": {
                        "id": self.message_id,
                        "type": "message",
                        "role": "assistant",
                        "content": [],
                        "model": self.model,
                        "stop_reason": Value::Null,
                        "stop_sequence": Value::Null,
                        "usage": {"input_tokens": input_tokens, "output_tokens": 0}
                    }
                }),
            },
            AnthropicSseEvent {
                event: "ping".to_string(),
                data: json!({"type": "ping"}),
            },
        ]
    }

    /// Feed one OpenAI stream chunk, get back zero or more Anthropic SSE events.
    pub fn on_chunk(&mut self, chunk: &OpenAiChunk) -> Vec<AnthropicSseEvent> {
        let mut events = Vec::new();
        let Some(choice) = chunk.choices.first() else {
            return events;
        };

        // --- text delta ---
        if let Some(text) = &choice.delta.content {
            if !text.is_empty() {
                if let OpenBlock::Text { index } = self.open_block {
                    events.push(self.text_delta_event(index, text));
                } else {
                    if let Some(close) = self.close_open_block() {
                        events.push(close);
                    }
                    let index = self.open_text_block();
                    events.push(self.text_block_start_event(index));
                    events.push(self.text_delta_event(index, text));
                }
                self.output_tokens += 1; // rough estimate; real count comes from usage below
            }
        }

        // --- tool-call deltas ---
        for tc_delta in &choice.delta.tool_calls {
            let same_block = matches!(
                self.open_block,
                OpenBlock::ToolUse { openai_tool_index, .. } if openai_tool_index == tc_delta.index
            );

            if !same_block {
                if let Some(close) = self.close_open_block() {
                    events.push(close);
                }
                let index = self.open_tool_block(tc_delta.index);
                let id = tc_delta.id.clone().unwrap_or_default();
                let name = tc_delta
                    .function
                    .as_ref()
                    .and_then(|f| f.name.clone())
                    .unwrap_or_default();
                events.push(AnthropicSseEvent {
                    event: "content_block_start".to_string(),
                    data: json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}
                    }),
                });
                if let Some(args) = tc_delta.function.as_ref().and_then(|f| f.arguments.as_deref()) {
                    if !args.is_empty() {
                        events.push(self.input_json_delta_event(index, args));
                    }
                }
            } else if let OpenBlock::ToolUse { index, .. } = self.open_block {
                if let Some(args) = tc_delta.function.as_ref().and_then(|f| f.arguments.as_deref()) {
                    events.push(self.input_json_delta_event(index, args));
                }
            }
        }

        // --- finish ---
        if let Some(finish_reason) = &choice.finish_reason {
            if let Some(close) = self.close_open_block() {
                events.push(close);
            }
            let stop_reason = finish_reason_to_stop_reason(finish_reason);
            let output_tokens = chunk
                .usage
                .as_ref()
                .map(|u| u.completion_tokens)
                .unwrap_or(self.output_tokens);
            events.push(AnthropicSseEvent {
                event: "message_delta".to_string(),
                data: json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": stop_reason, "stop_sequence": Value::Null},
                    "usage": {"output_tokens": output_tokens}
                }),
            });
            events.push(AnthropicSseEvent {
                event: "message_stop".to_string(),
                data: json!({"type": "message_stop"}),
            });
        }

        events
    }

    fn open_text_block(&mut self) -> u32 {
        let index = self.next_content_index;
        self.next_content_index += 1;
        self.open_block = OpenBlock::Text { index };
        index
    }

    fn open_tool_block(&mut self, openai_tool_index: u32) -> u32 {
        let index = self.next_content_index;
        self.next_content_index += 1;
        self.open_block = OpenBlock::ToolUse {
            index,
            openai_tool_index,
        };
        index
    }

    fn close_open_block(&mut self) -> Option<AnthropicSseEvent> {
        let index = match self.open_block {
            OpenBlock::Text { index } => Some(index),
            OpenBlock::ToolUse { index, .. } => Some(index),
            OpenBlock::None => None,
        };
        self.open_block = OpenBlock::None;
        index.map(|index| AnthropicSseEvent {
            event: "content_block_stop".to_string(),
            data: json!({"type": "content_block_stop", "index": index}),
        })
    }

    fn text_block_start_event(&self, index: u32) -> AnthropicSseEvent {
        AnthropicSseEvent {
            event: "content_block_start".to_string(),
            data: json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {"type": "text", "text": ""}
            }),
        }
    }

    fn text_delta_event(&self, index: u32, text: &str) -> AnthropicSseEvent {
        AnthropicSseEvent {
            event: "content_block_delta".to_string(),
            data: json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {"type": "text_delta", "text": text}
            }),
        }
    }

    fn input_json_delta_event(&self, index: u32, partial_json: &str) -> AnthropicSseEvent {
        AnthropicSseEvent {
            event: "content_block_delta".to_string(),
            data: json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {"type": "input_json_delta", "partial_json": partial_json}
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    // --- reasoning models: the 2026-10-17 content-loss defect -----------
    //
    // A `thinking` block used to make the WHOLE response fail to parse
    // (serde rejects an unmodelled tag rather than skipping it), so a
    // reasoning model's answer could not survive this hop at all. These
    // assert the round trip, and each fails against the pre-fix enum.

    #[test]
    fn a_thinking_block_does_not_reject_the_whole_response() {
        // The exact probe that diagnosed it: pre-fix this returned
        // Err("unknown variant `thinking`, expected one of `text`,
        // `tool_use`, `tool_result`") and the hop reported a transport
        // failure instead of an answer.
        let body = r#"{"id":"msg_x","type":"message","role":"assistant","model":"test-model",
            "content":[{"type":"thinking","thinking":"let me count"},
                       {"type":"text","text":"One, two, three."}],
            "stop_reason":"end_turn","stop_sequence":null,
            "usage":{"input_tokens":35,"output_tokens":16}}"#;
        let r: super::AnthropicResponse =
            serde_json::from_str(body).expect("a thinking block must parse, not reject");
        assert_eq!(r.content.len(), 2, "both blocks survive");
        match &r.content[0] {
            super::AnthropicContentBlock::Thinking { thinking, .. } => {
                assert_eq!(thinking, "let me count")
            }
            other => panic!("first block should be thinking, got {:?}", other),
        }
        match &r.content[1] {
            super::AnthropicContentBlock::Text { text } => assert_eq!(text, "One, two, three."),
            other => panic!("second block should be text, got {:?}", other),
        }
    }

    #[test]
    fn a_thinking_block_without_a_signature_still_parses() {
        // Anthropic signs its own thinking blocks; translated ones carry no
        // signature. Requiring the field would reject exactly the responses
        // this variant exists to accept.
        let body = r#"{"id":"m","type":"message","role":"assistant","model":"d",
            "content":[{"type":"thinking","thinking":"x"}],
            "stop_reason":"end_turn","stop_sequence":null,
            "usage":{"input_tokens":1,"output_tokens":1}}"#;
        let r: super::AnthropicResponse = serde_json::from_str(body).expect("unsigned thinking parses");
        assert_eq!(r.content.len(), 1);
    }

    #[test]
    fn redacted_thinking_parses_too() {
        let body = r#"{"id":"m","type":"message","role":"assistant","model":"d",
            "content":[{"type":"redacted_thinking","data":"AAA"}],
            "stop_reason":"end_turn","stop_sequence":null,
            "usage":{"input_tokens":1,"output_tokens":1}}"#;
        let r: super::AnthropicResponse = serde_json::from_str(body).expect("redacted_thinking parses");
        assert_eq!(r.content.len(), 1);
    }

    use super::*;

    // -----------------------------------------------------------------
    // Fixtures — realistic payloads matching the documented API shapes,
    // not toy strings. IDs/formats mirror real Anthropic/OpenAI output.
    // -----------------------------------------------------------------

    fn anthropic_request_simple_json() -> &'static str {
        r#"{
            "model": "claude-opus-4-6-20260805",
            "max_tokens": 1024,
            "system": "You are a helpful coding assistant.",
            "messages": [
                {"role": "user", "content": "What does this function do?"}
            ],
            "temperature": 1.0,
            "stop_sequences": ["\n\nHuman:"],
            "stream": false
        }"#
    }

    fn anthropic_request_system_blocks_json() -> &'static str {
        r#"{
            "model": "claude-opus-4-6-20260805",
            "max_tokens": 512,
            "system": [
                {"type": "text", "text": "You are Claude Code."},
                {"type": "text", "text": "Always use tools when available."}
            ],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "List the files here."}]}
            ]
        }"#
    }

    fn anthropic_request_with_tools_json() -> &'static str {
        r#"{
            "model": "claude-opus-4-6-20260805",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": "What's the weather in Nairobi?"}
            ],
            "tools": [
                {
                    "name": "get_weather",
                    "description": "Get the current weather for a location",
                    "input_schema": {
                        "type": "object",
                        "properties": {
                            "location": {"type": "string", "description": "City name"}
                        },
                        "required": ["location"]
                    }
                }
            ],
            "tool_choice": {"type": "auto"}
        }"#
    }

    fn anthropic_request_tool_round_trip_json() -> &'static str {
        r#"{
            "model": "claude-opus-4-6-20260805",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": "What's the weather in Nairobi?"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "Let me check that for you."},
                        {
                            "type": "tool_use",
                            "id": "toolu_01A09q90qw90lq917835lq9",
                            "name": "get_weather",
                            "input": {"location": "Nairobi"}
                        }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_01A09q90qw90lq917835lq9",
                            "content": "24C, partly cloudy"
                        }
                    ]
                }
            ],
            "tools": [
                {
                    "name": "get_weather",
                    "description": "Get the current weather for a location",
                    "input_schema": {"type": "object", "properties": {"location": {"type": "string"}}}
                }
            ]
        }"#
    }

    fn openai_response_simple_json() -> &'static str {
        r#"{
            "id": "chatcmpl-9abc123XYZ456def789",
            "object": "chat.completion",
            "created": 1755000000,
            "model": "savants-spike-cpu",
            "choices": [
                {
                    "index": 0,
                    "message": {"role": "assistant", "content": "It reverses the input list."},
                    "finish_reason": "stop"
                }
            ],
            "usage": {"prompt_tokens": 42, "completion_tokens": 8, "total_tokens": 50}
        }"#
    }

    fn openai_response_tool_calls_json() -> &'static str {
        r#"{
            "id": "chatcmpl-9def456ABC123ghi789",
            "object": "chat.completion",
            "created": 1755000001,
            "model": "savants-spike-cpu",
            "choices": [
                {
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [
                            {
                                "id": "call_9f8e7d6c5b4a3210",
                                "type": "function",
                                "function": {
                                    "name": "get_weather",
                                    "arguments": "{\"location\": \"Nairobi\"}"
                                }
                            }
                        ]
                    },
                    "finish_reason": "tool_calls"
                }
            ],
            "usage": {"prompt_tokens": 55, "completion_tokens": 12, "total_tokens": 67}
        }"#
    }

    fn openai_response_malformed_tool_args_json() -> &'static str {
        r#"{
            "id": "chatcmpl-badargs0001",
            "model": "savants-spike-cpu",
            "choices": [
                {
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [
                            {
                                "id": "call_badargs",
                                "type": "function",
                                "function": {"name": "get_weather", "arguments": "{location: Nairobi"}
                            }
                        ]
                    },
                    "finish_reason": "tool_calls"
                }
            ],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        }"#
    }

    fn openai_error_json(err_type: &str) -> Value {
        json!({
            "error": {
                "message": "The model `nonexistent-model` does not exist",
                "type": err_type,
                "param": Value::Null,
                "code": Value::Null
            }
        })
    }

    // -----------------------------------------------------------------
    // stop_reason <-> finish_reason
    // -----------------------------------------------------------------

    #[test]
    fn finish_reason_stop_maps_to_end_turn() {
        assert_eq!(finish_reason_to_stop_reason("stop"), "end_turn");
    }

    #[test]
    fn finish_reason_length_maps_to_max_tokens() {
        assert_eq!(finish_reason_to_stop_reason("length"), "max_tokens");
    }

    #[test]
    fn finish_reason_tool_calls_maps_to_tool_use() {
        assert_eq!(finish_reason_to_stop_reason("tool_calls"), "tool_use");
    }

    #[test]
    fn finish_reason_function_call_legacy_maps_to_tool_use() {
        assert_eq!(finish_reason_to_stop_reason("function_call"), "tool_use");
    }

    #[test]
    fn finish_reason_content_filter_maps_to_end_turn() {
        // Anthropic has no direct equivalent; end_turn is the safe non-error default.
        assert_eq!(finish_reason_to_stop_reason("content_filter"), "end_turn");
    }

    #[test]
    fn finish_reason_unknown_falls_back_to_end_turn() {
        assert_eq!(finish_reason_to_stop_reason("some_future_reason"), "end_turn");
    }

    #[test]
    fn stop_reason_end_turn_maps_to_stop() {
        assert_eq!(stop_reason_to_finish_reason("end_turn"), "stop");
    }

    #[test]
    fn stop_reason_max_tokens_maps_to_length() {
        assert_eq!(stop_reason_to_finish_reason("max_tokens"), "length");
    }

    #[test]
    fn stop_reason_tool_use_maps_to_tool_calls() {
        assert_eq!(stop_reason_to_finish_reason("tool_use"), "tool_calls");
    }

    #[test]
    fn stop_reason_stop_sequence_maps_to_stop() {
        assert_eq!(stop_reason_to_finish_reason("stop_sequence"), "stop");
    }

    // -----------------------------------------------------------------
    // Request translation: Anthropic -> OpenAI
    // -----------------------------------------------------------------

    #[test]
    fn simple_request_translates_system_and_user_message() {
        let req: AnthropicRequest = serde_json::from_str(anthropic_request_simple_json()).unwrap();
        let out = anthropic_request_to_openai(&req);

        assert_eq!(out.model, "claude-opus-4-6-20260805");
        assert_eq!(out.max_tokens, Some(1024));
        assert_eq!(out.temperature, Some(1.0));
        assert_eq!(out.stop, Some(vec!["\n\nHuman:".to_string()]));
        assert!(!out.stream);

        assert_eq!(out.messages.len(), 2, "expected [system, user], got {:?}", out.messages);
        assert_eq!(out.messages[0].role, "system");
        assert_eq!(out.messages[0].content.as_deref(), Some("You are a helpful coding assistant."));
        assert_eq!(out.messages[1].role, "user");
        assert_eq!(out.messages[1].content.as_deref(), Some("What does this function do?"));
    }

    #[test]
    fn system_blocks_are_joined_into_one_system_message() {
        let req: AnthropicRequest =
            serde_json::from_str(anthropic_request_system_blocks_json()).unwrap();
        let out = anthropic_request_to_openai(&req);

        assert_eq!(out.messages[0].role, "system");
        let sys = out.messages[0].content.as_deref().unwrap();
        assert!(sys.contains("You are Claude Code."));
        assert!(sys.contains("Always use tools when available."));
    }

    #[test]
    fn tools_translate_input_schema_to_parameters() {
        let req: AnthropicRequest = serde_json::from_str(anthropic_request_with_tools_json()).unwrap();
        let out = anthropic_request_to_openai(&req);

        assert_eq!(out.tools.len(), 1);
        let t = &out.tools[0];
        assert_eq!(t.tool_type, "function");
        assert_eq!(t.function.name, "get_weather");
        assert_eq!(t.function.description, "Get the current weather for a location");
        assert_eq!(
            t.function.parameters["properties"]["location"]["type"],
            json!("string")
        );

        // tool_choice: {"type":"auto"} -> "auto"
        assert_eq!(out.tool_choice, Some(json!("auto")));
    }

    #[test]
    fn tool_choice_any_maps_to_required() {
        let mut req: AnthropicRequest =
            serde_json::from_str(anthropic_request_with_tools_json()).unwrap();
        req.tool_choice = Some(json!({"type": "any"}));
        let out = anthropic_request_to_openai(&req);
        assert_eq!(out.tool_choice, Some(json!("required")));
    }

    #[test]
    fn tool_choice_specific_tool_maps_to_openai_function_choice() {
        let mut req: AnthropicRequest =
            serde_json::from_str(anthropic_request_with_tools_json()).unwrap();
        req.tool_choice = Some(json!({"type": "tool", "name": "get_weather"}));
        let out = anthropic_request_to_openai(&req);
        assert_eq!(
            out.tool_choice,
            Some(json!({"type": "function", "function": {"name": "get_weather"}}))
        );
    }

    #[test]
    fn tool_use_and_tool_result_round_trip_through_request_translation() {
        let req: AnthropicRequest =
            serde_json::from_str(anthropic_request_tool_round_trip_json()).unwrap();
        let out = anthropic_request_to_openai(&req);

        // [system? none here, user, assistant(text+tool_calls), tool]
        assert_eq!(out.messages.len(), 3, "got {:#?}", out.messages);

        assert_eq!(out.messages[0].role, "user");
        assert_eq!(out.messages[0].content.as_deref(), Some("What's the weather in Nairobi?"));

        let assistant = &out.messages[1];
        assert_eq!(assistant.role, "assistant");
        assert_eq!(assistant.content.as_deref(), Some("Let me check that for you."));
        assert_eq!(assistant.tool_calls.len(), 1);
        assert_eq!(assistant.tool_calls[0].id, "toolu_01A09q90qw90lq917835lq9");
        assert_eq!(assistant.tool_calls[0].call_type, "function");
        assert_eq!(assistant.tool_calls[0].function.name, "get_weather");
        let args: Value = serde_json::from_str(&assistant.tool_calls[0].function.arguments).unwrap();
        assert_eq!(args, json!({"location": "Nairobi"}));

        let tool_msg = &out.messages[2];
        assert_eq!(tool_msg.role, "tool");
        assert_eq!(tool_msg.tool_call_id.as_deref(), Some("toolu_01A09q90qw90lq917835lq9"));
        assert_eq!(tool_msg.content.as_deref(), Some("24C, partly cloudy"));
    }

    // -----------------------------------------------------------------
    // Response translation: OpenAI -> Anthropic
    // -----------------------------------------------------------------

    #[test]
    fn simple_response_translates_text_and_usage() {
        let resp: OpenAiChatResponse = serde_json::from_str(openai_response_simple_json()).unwrap();
        let out = openai_response_to_anthropic(&resp);

        assert_eq!(out.response_type, "message");
        assert_eq!(out.role, "assistant");
        assert_eq!(out.model, "savants-spike-cpu");
        assert!(out.id.starts_with("msg_"), "got id {}", out.id);
        assert_eq!(out.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(out.usage.input_tokens, 42);
        assert_eq!(out.usage.output_tokens, 8);

        assert_eq!(out.content.len(), 1);
        match &out.content[0] {
            AnthropicContentBlock::Text { text } => assert_eq!(text, "It reverses the input list."),
            other => panic!("expected Text block, got {:?}", other),
        }
    }

    #[test]
    fn tool_calls_response_translates_to_tool_use_block_with_parsed_input() {
        let resp: OpenAiChatResponse =
            serde_json::from_str(openai_response_tool_calls_json()).unwrap();
        let out = openai_response_to_anthropic(&resp);

        assert_eq!(out.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(out.content.len(), 1);
        match &out.content[0] {
            AnthropicContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_9f8e7d6c5b4a3210");
                assert_eq!(name, "get_weather");
                assert_eq!(input, &json!({"location": "Nairobi"}));
            }
            other => panic!("expected ToolUse block, got {:?}", other),
        }
    }

    #[test]
    fn malformed_tool_arguments_fall_back_without_failing_the_whole_response() {
        let resp: OpenAiChatResponse =
            serde_json::from_str(openai_response_malformed_tool_args_json()).unwrap();
        let out = openai_response_to_anthropic(&resp);

        match &out.content[0] {
            AnthropicContentBlock::ToolUse { input, .. } => {
                assert_eq!(input["_raw_arguments"], json!("{location: Nairobi"));
            }
            other => panic!("expected ToolUse block, got {:?}", other),
        }
    }

    // -----------------------------------------------------------------
    // Error passthrough
    // -----------------------------------------------------------------

    #[test]
    fn known_error_type_maps_and_preserves_message() {
        let err = openai_error_json("invalid_request_error");
        let out = openai_error_to_anthropic(&err);
        assert_eq!(out["type"], json!("error"));
        assert_eq!(out["error"]["type"], json!("invalid_request_error"));
        assert_eq!(
            out["error"]["message"],
            json!("The model `nonexistent-model` does not exist")
        );
    }

    #[test]
    fn rate_limit_error_type_maps() {
        let err = openai_error_json("rate_limit_error");
        let out = openai_error_to_anthropic(&err);
        assert_eq!(out["error"]["type"], json!("rate_limit_error"));
    }

    #[test]
    fn unknown_error_type_falls_back_to_api_error_but_keeps_message() {
        let err = openai_error_json("some_new_openai_error_type");
        let out = openai_error_to_anthropic(&err);
        assert_eq!(out["error"]["type"], json!("api_error"));
        assert_eq!(
            out["error"]["message"],
            json!("The model `nonexistent-model` does not exist"),
            "message must never be dropped, even for an unrecognized error type"
        );
    }

    // -----------------------------------------------------------------
    // Streaming: OpenAI chunks -> Anthropic SSE events
    // -----------------------------------------------------------------

    fn chunk(json_str: &str) -> OpenAiChunk {
        serde_json::from_str(json_str).unwrap()
    }

    #[test]
    fn message_start_emits_message_start_then_ping() {
        let mut enc = AnthropicStreamEncoder::new("msg_01Stream000", "savants-spike-cpu");
        let events = enc.message_start(37);

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "message_start");
        assert_eq!(events[0].data["type"], json!("message_start"));
        assert_eq!(events[0].data["message"]["id"], json!("msg_01Stream000"));
        assert_eq!(events[0].data["message"]["role"], json!("assistant"));
        assert_eq!(events[0].data["message"]["model"], json!("savants-spike-cpu"));
        assert_eq!(events[0].data["message"]["usage"]["input_tokens"], json!(37));

        assert_eq!(events[1].event, "ping");
        assert_eq!(events[1].data["type"], json!("ping"));
    }

    #[test]
    fn text_delta_stream_opens_block_deltas_and_closes_on_finish() {
        let mut enc = AnthropicStreamEncoder::new("msg_01Stream001", "savants-spike-cpu");
        enc.message_start(10);

        // First chunk: role-only delta (OpenAI convention), no content yet -> no events.
        let e0 = enc.on_chunk(&chunk(
            r#"{"id":"c1","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#,
        ));
        assert!(e0.is_empty(), "role-only delta should not emit an Anthropic event, got {:?}", e0);

        // Second chunk: first text fragment -> content_block_start + content_block_delta.
        let e1 = enc.on_chunk(&chunk(
            r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"Hel"},"finish_reason":null}]}"#,
        ));
        assert_eq!(e1.len(), 2, "got {:?}", e1);
        assert_eq!(e1[0].event, "content_block_start");
        assert_eq!(e1[0].data["content_block"]["type"], json!("text"));
        assert_eq!(e1[0].data["index"], json!(0));
        assert_eq!(e1[1].event, "content_block_delta");
        assert_eq!(e1[1].data["delta"]["type"], json!("text_delta"));
        assert_eq!(e1[1].data["delta"]["text"], json!("Hel"));

        // Third chunk: more text -> just a delta, block already open.
        let e2 = enc.on_chunk(&chunk(
            r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}"#,
        ));
        assert_eq!(e2.len(), 1);
        assert_eq!(e2[0].event, "content_block_delta");
        assert_eq!(e2[0].data["delta"]["text"], json!("lo"));

        // Final chunk: finish_reason stop -> content_block_stop, message_delta, message_stop.
        let e3 = enc.on_chunk(&chunk(
            r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}"#,
        ));
        assert_eq!(e3.len(), 3, "got {:?}", e3);
        assert_eq!(e3[0].event, "content_block_stop");
        assert_eq!(e3[0].data["index"], json!(0));
        assert_eq!(e3[1].event, "message_delta");
        assert_eq!(e3[1].data["delta"]["stop_reason"], json!("end_turn"));
        assert_eq!(e3[1].data["usage"]["output_tokens"], json!(2));
        assert_eq!(e3[2].event, "message_stop");
    }

    #[test]
    fn tool_call_delta_stream_opens_tool_use_block_and_accumulates_input_json() {
        let mut enc = AnthropicStreamEncoder::new("msg_01Stream002", "savants-spike-cpu");
        enc.message_start(20);

        // First tool-call chunk: id + name present -> content_block_start (tool_use).
        let e0 = enc.on_chunk(&chunk(
            r#"{"id":"c2","choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_abc123","type":"function","function":{"name":"get_weather","arguments":""}}
            ]},"finish_reason":null}]}"#,
        ));
        assert_eq!(e0.len(), 1, "got {:?}", e0);
        assert_eq!(e0[0].event, "content_block_start");
        assert_eq!(e0[0].data["content_block"]["type"], json!("tool_use"));
        assert_eq!(e0[0].data["content_block"]["id"], json!("call_abc123"));
        assert_eq!(e0[0].data["content_block"]["name"], json!("get_weather"));

        // Argument fragments stream in -> input_json_delta events, passed through raw.
        let e1 = enc.on_chunk(&chunk(
            r#"{"id":"c2","choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":"{\"location\""}}
            ]},"finish_reason":null}]}"#,
        ));
        assert_eq!(e1.len(), 1);
        assert_eq!(e1[0].event, "content_block_delta");
        assert_eq!(e1[0].data["delta"]["type"], json!("input_json_delta"));
        assert_eq!(e1[0].data["delta"]["partial_json"], json!("{\"location\""));

        let e2 = enc.on_chunk(&chunk(
            r#"{"id":"c2","choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":": \"Nairobi\"}"}}
            ]},"finish_reason":null}]}"#,
        ));
        assert_eq!(e2[0].data["delta"]["partial_json"], json!(": \"Nairobi\"}"));

        // finish_reason tool_calls -> content_block_stop, message_delta(stop_reason=tool_use), message_stop.
        let e3 = enc.on_chunk(&chunk(
            r#"{"id":"c2","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":20,"completion_tokens":9,"total_tokens":29}}"#,
        ));
        assert_eq!(e3.len(), 3, "got {:?}", e3);
        assert_eq!(e3[0].event, "content_block_stop");
        assert_eq!(e3[1].event, "message_delta");
        assert_eq!(e3[1].data["delta"]["stop_reason"], json!("tool_use"));
        assert_eq!(e3[2].event, "message_stop");
    }

    #[test]
    fn to_sse_formats_event_and_data_lines() {
        let ev = AnthropicSseEvent {
            event: "ping".to_string(),
            data: json!({"type": "ping"}),
        };
        assert_eq!(ev.to_sse(), "event: ping\ndata: {\"type\":\"ping\"}\n\n");
    }

    // -----------------------------------------------------------------
    // Sanity: the real fixtures used above still deserialize under serde's
    // strict field expectations (catches drift from the documented shapes).
    // -----------------------------------------------------------------

    #[test]
    fn all_fixtures_deserialize_without_error() {
        let _: AnthropicRequest = serde_json::from_str(anthropic_request_simple_json()).unwrap();
        let _: AnthropicRequest =
            serde_json::from_str(anthropic_request_system_blocks_json()).unwrap();
        let _: AnthropicRequest = serde_json::from_str(anthropic_request_with_tools_json()).unwrap();
        let _: AnthropicRequest =
            serde_json::from_str(anthropic_request_tool_round_trip_json()).unwrap();
        let _: OpenAiChatResponse = serde_json::from_str(openai_response_simple_json()).unwrap();
        let _: OpenAiChatResponse =
            serde_json::from_str(openai_response_tool_calls_json()).unwrap();
        let _: OpenAiChatResponse =
            serde_json::from_str(openai_response_malformed_tool_args_json()).unwrap();
    }
}

