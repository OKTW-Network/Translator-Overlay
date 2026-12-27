//! OpenAI-compatible HTTP request/response types and parsers.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use translator_core::{ApiConfig, HttpApi, PipelineStatus, ReplyMode, http_client};

use crate::{Completion, TranslateError};

/// OpenAI `strict` requires every property in `required` and `additionalProperties: false`.
/// xAI 400s if `items` is an array (tuple form); keep `items` an object and use `anyOf`.
pub fn translation_json_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "b": {
                "type": "array",
                "items": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 2,
                    "items": {
                        "anyOf": [
                            { "type": "integer" },
                            { "type": "string" }
                        ]
                    }
                }
            }
        },
        "required": ["b"],
        "additionalProperties": false
    })
}

/// Plain-text replies are not JSON, so they never get the schema.
fn wants_schema(api: &ApiConfig) -> bool {
    api.structured_outputs && api.reply_mode == ReplyMode::Structured
}

/// Error when a Chat Completions reply has no usable text.
const NO_CHAT_CONTENT: &str = "no choices/content in response";

fn is_false(v: &bool) -> bool {
    !*v
}

/// Chat Completions request body. Optional sampling fields are omitted when unset.
#[derive(Debug, Clone, Serialize)]
pub struct ChatCompletionRequestBody<'a> {
    pub model: &'a str,
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "is_false")]
    pub stream: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub prompt_cache_key: &'a str,
    pub prompt_cache_retention: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
}

/// Body fragment used when calling the Responses API (`store: false` + encrypted reasoning).
#[derive(Debug, Clone, Serialize)]
pub struct ResponsesRequestBody<'a> {
    pub model: &'a str,
    pub input: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "is_false")]
    pub stream: bool,
    pub store: bool,
    pub include: &'a [&'a str],
    #[serde(skip_serializing_if = "str::is_empty")]
    pub prompt_cache_key: &'a str,
    pub prompt_cache_retention: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<serde_json::Value>,
}

pub fn chat_completion_body<'a>(api: &'a ApiConfig, messages: &'a [ChatMessage], session_id: &'a str) -> ChatCompletionRequestBody<'a> {
    let messages = if api.send_reasoning_content {
        messages.to_vec()
    } else {
        messages
            .iter()
            .map(|m| ChatMessage {
                reasoning_content: None,
                ..m.clone()
            })
            .collect()
    };
    ChatCompletionRequestBody {
        model: &api.model,
        messages,
        stream: api.stream,
        prompt_cache_key: session_id,
        prompt_cache_retention: "24h",
        temperature: api.temperature,
        top_p: api.top_p,
        top_k: api.top_k,
        max_tokens: api.max_tokens,
        reasoning_effort: api.reasoning_effort.as_deref(),
        service_tier: api.service_tier.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        response_format: wants_schema(api).then(|| {
            serde_json::json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "translation_blocks",
                    "strict": true,
                    "schema": translation_json_schema()
                }
            })
        }),
    }
}

pub fn responses_request_body<'a>(api: &'a ApiConfig, items: &[ResponseItem], session_id: &'a str) -> ResponsesRequestBody<'a> {
    ResponsesRequestBody {
        model: &api.model,
        input: responses_input(items),
        stream: api.stream,
        store: false,
        include: &["reasoning.encrypted_content"],
        prompt_cache_key: session_id,
        prompt_cache_retention: "24h",
        temperature: api.temperature,
        top_p: api.top_p,
        top_k: api.top_k,
        max_output_tokens: api.max_tokens,
        reasoning: api
            .reasoning_effort
            .as_deref()
            .map(|effort| serde_json::json!({ "effort": effort })),
        service_tier: api.service_tier.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        text: wants_schema(api).then(|| {
            serde_json::json!({
                "format": {
                    "type": "json_schema",
                    "name": "translation_blocks",
                    "strict": true,
                    "schema": translation_json_schema()
                }
            })
        }),
    }
}

/// One item in a stateless Responses `input` list (authored message or API output).
#[derive(Debug, Clone, PartialEq)]
pub enum ResponseItem {
    Message {
        role: String,
        content: String,
        reasoning_content: Option<String>,
    },
    /// Pass-through `/responses` output item (reasoning or assistant message).
    Output(serde_json::Value),
}

impl ResponseItem {
    pub fn message(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self::Message {
            role: role.into(),
            content: content.into(),
            reasoning_content: None,
        }
    }

    pub fn to_input_value(&self) -> serde_json::Value {
        match self {
            Self::Message { role, content, .. } if role == "assistant" => serde_json::json!({
                "type": "message",
                "role": role,
                "content": [{ "type": "output_text", "text": content }],
            }),
            Self::Message { role, content, .. } => serde_json::json!({
                "role": role,
                "content": content,
            }),
            Self::Output(v) => v.clone(),
        }
    }
}

fn responses_input(items: &[ResponseItem]) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let mut v = item.to_input_value();
        let is_reasoning = v.get("type").and_then(serde_json::Value::as_str) == Some("reasoning");
        if is_reasoning && let Some(obj) = v.as_object_mut() {
            obj.entry("summary").or_insert(serde_json::json!([]));
        }
        // Meta HTTP 400 if `reasoning` sits immediately before `user`.
        let next_user = matches!(items.get(i + 1), Some(ResponseItem::Message { role, .. }) if role == "user");
        let prev_asst = matches!(out.last(), Some(p) if p.get("role").and_then(serde_json::Value::as_str) == Some("assistant"));
        if is_reasoning && next_user && prev_asst {
            let n = out.len();
            out.push(v);
            out.swap(n - 1, n);
        } else {
            out.push(v);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl ChatMessage {
    #[cfg(test)]
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
            reasoning_content: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            reasoning_content: None,
        }
    }
}

pub fn completion_from_http_body(http_api: HttpApi, body: &str) -> Result<Completion, TranslateError> {
    let trimmed = body.trim();
    if looks_like_sse(trimmed) {
        let mut acc = SseAcc::new(http_api);
        for ev in drain_sse_events(&mut trimmed.to_string(), true) {
            acc.push(&ev)?;
        }
        return acc.finish();
    }
    match http_api {
        HttpApi::ChatCompletions => extract_chat_completion(trimmed),
        HttpApi::Responses => extract_responses_completion(trimmed),
    }
}

fn looks_like_sse(s: &str) -> bool {
    let t = s.trim_start();
    t.starts_with("data:") || t.starts_with("event:") || t.starts_with(':')
}

/// Parse OpenAI-compatible `GET /models` JSON (`data[].id`).
pub(crate) fn parse_openai_model_ids(body: &str) -> Result<Vec<String>, TranslateError> {
    let value: Value = serde_json::from_str(body).map_err(|e| TranslateError::Parse(e.to_string()))?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| TranslateError::Parse("models response missing data".into()))?;
    let ids: Vec<String> = data
        .iter()
        .filter_map(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect();
    if ids.is_empty() {
        return Err(TranslateError::Parse("models list is empty".into()));
    }
    Ok(ids)
}

pub(crate) async fn list_http_models(
    api: &ApiConfig,
    cancel: &CancellationToken,
    max_wait: Duration,
) -> Result<Vec<String>, TranslateError> {
    let base = api.base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(TranslateError::MissingBaseUrl);
    }
    let url = format!("{base}/models");
    let mut req = http_client(None)?.get(&url);
    if !api.api_key.trim().is_empty() {
        req = req.bearer_auth(api.api_key.trim());
    }
    let fetch = async {
        let response = req.send().await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(TranslateError::ApiStatus {
                status: status.as_u16(),
                body,
            });
        }
        parse_openai_model_ids(&body)
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(TranslateError::Cancelled),
        result = timeout(max_wait, fetch) => {
            result.unwrap_or_else(|_| Err(TranslateError::Other("model list timed out".into())))
        }
    }
}

pub(crate) async fn consume_http_response(
    mut response: reqwest::Response,
    http_api: HttpApi,
    stream: bool,
    cancel: &CancellationToken,
    on_status: &mut impl FnMut(Option<PipelineStatus>),
    on_text: &mut impl FnMut(&str),
) -> Result<Completion, TranslateError> {
    let status = response.status();
    if !status.is_success() {
        let body = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(TranslateError::Cancelled),
            result = response.text() => result?,
        };
        return Err(TranslateError::ApiStatus {
            status: status.as_u16(),
            body,
        });
    }
    if !stream {
        let body = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(TranslateError::Cancelled),
            result = response.text() => result?,
        };
        return completion_from_http_body(http_api, &body);
    }
    let mut thinking = false;
    let mut on_thinking = |now: bool| {
        if std::mem::replace(&mut thinking, now) != now {
            on_status(now.then_some(PipelineStatus::Thinking { tokens: None }));
        }
    };
    let result = consume_sse_response(&mut response, http_api, cancel, &mut on_thinking, on_text).await;
    // An error or cancel can cut the stream mid-thought.
    on_thinking(false);
    result
}

async fn consume_sse_response(
    response: &mut reqwest::Response,
    http_api: HttpApi,
    cancel: &CancellationToken,
    on_thinking: &mut impl FnMut(bool),
    on_text: &mut impl FnMut(&str),
) -> Result<Completion, TranslateError> {
    let mut raw = Vec::new();
    let mut buf = String::new();
    let mut is_sse = false;
    let mut acc = SseAcc::new(http_api);

    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(TranslateError::Cancelled),
            result = response.chunk() => result?,
        };
        match chunk {
            Some(bytes) => raw.extend_from_slice(&bytes),
            None => break,
        }
        let text = take_utf8_prefix(&mut raw);
        if text.is_empty() {
            continue;
        }
        buf.push_str(&text);
        if is_sse || looks_like_sse(&buf) {
            is_sse = true;
            push_sse_events(&mut buf, &mut acc, on_thinking, on_text, false)?;
        }
    }

    if is_sse {
        push_sse_events(&mut buf, &mut acc, on_thinking, on_text, true)?;
        acc.finish()
    } else {
        completion_from_http_body(http_api, &buf)
    }
}

/// Decode `bytes` up to a character cut off at the end, which waits for the next chunk.
/// An invalid byte becomes U+FFFD instead of holding back everything after it.
fn take_utf8_prefix(bytes: &mut Vec<u8>) -> String {
    let mut out = String::new();
    loop {
        let (valid, invalid) = match std::str::from_utf8(bytes) {
            Ok(s) => (s.len(), None),
            Err(e) => (e.valid_up_to(), e.error_len()),
        };
        out.push_str(&String::from_utf8_lossy(&bytes[..valid]));
        match invalid {
            Some(n) => {
                out.push(char::REPLACEMENT_CHARACTER);
                bytes.drain(..valid + n);
            }
            None => {
                bytes.drain(..valid);
                return out;
            }
        }
    }
}

fn push_sse_events(
    buf: &mut String,
    acc: &mut SseAcc,
    on_thinking: &mut impl FnMut(bool),
    on_text: &mut impl FnMut(&str),
    flush: bool,
) -> Result<(), TranslateError> {
    for ev in drain_sse_events(buf, flush) {
        if acc.push(&ev)? {
            on_text(acc.live_text());
        }
        on_thinking(acc.thinking());
    }
    Ok(())
}

fn extract_chat_completion(response_json: &str) -> Result<Completion, TranslateError> {
    #[derive(Deserialize)]
    struct Root {
        choices: Vec<Choice>,
    }
    #[derive(Deserialize)]
    struct Choice {
        message: Msg,
    }
    #[derive(Deserialize)]
    struct Msg {
        content: Option<String>,
        refusal: Option<String>,
        reasoning_content: Option<String>,
        reasoning: Option<serde_json::Value>,
    }

    let root: Root = serde_json::from_str(response_json).map_err(|e| TranslateError::Parse(e.to_string()))?;
    let msg = root
        .choices
        .into_iter()
        .next()
        .map(|c| c.message)
        .ok_or_else(|| TranslateError::Parse(NO_CHAT_CONTENT.into()))?;
    if let Some(refusal) = msg.refusal.filter(|s| !s.is_empty()) {
        return Err(TranslateError::Parse(format!("model refused: {refusal}")));
    }
    let text = msg.content.ok_or_else(|| TranslateError::Parse(NO_CHAT_CONTENT.into()))?;
    if text.trim().is_empty() {
        return Err(TranslateError::Parse(NO_CHAT_CONTENT.into()));
    }
    Ok(chat_completion_result(text, chat_reasoning_text(msg.reasoning_content.as_deref(), msg.reasoning.as_ref())))
}

fn chat_reasoning_text(reasoning_content: Option<&str>, reasoning: Option<&serde_json::Value>) -> Option<String> {
    if let Some(s) = reasoning_content.filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    match reasoning {
        Some(serde_json::Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn chat_completion_result(text: String, reasoning_content: Option<String>) -> Completion {
    // Clone is intentional: history needs its own owned copy.
    let content = text.clone();
    Completion {
        replay_items: vec![ResponseItem::Message {
            role: "assistant".to_string(),
            content,
            reasoning_content,
        }],
        text,
    }
}

pub(crate) fn extract_responses_completion(response_json: &str) -> Result<Completion, TranslateError> {
    let root: serde_json::Value = serde_json::from_str(response_json).map_err(|e| TranslateError::Parse(e.to_string()))?;
    extract_responses_value(&root)
}

fn extract_responses_value(root: &serde_json::Value) -> Result<Completion, TranslateError> {
    let output = root
        .get("output")
        .and_then(|v| v.as_array())
        .ok_or_else(|| TranslateError::Parse("no output in responses body".into()))?;

    let mut text = String::new();
    let mut replay_items = Vec::new();

    for item in output {
        let ty = item.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
        match ty {
            "reasoning" => {
                let non_empty_array = |key: &str| item.get(key).is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
                let has_content = item
                    .get("encrypted_content")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    || non_empty_array("summary")
                    || non_empty_array("content");
                if has_content {
                    replay_items.push(ResponseItem::Output(item.clone()));
                }
            }
            "message" => {
                let role = item.get("role").and_then(serde_json::Value::as_str).unwrap_or("assistant");
                let mut content_text = String::new();
                match item.get("content") {
                    Some(serde_json::Value::String(s)) => content_text = s.clone(),
                    Some(serde_json::Value::Array(parts)) => {
                        for part in parts {
                            if part.get("type").and_then(serde_json::Value::as_str) == Some("refusal") {
                                let refusal = part.get("refusal").and_then(serde_json::Value::as_str).unwrap_or("model refused");
                                return Err(TranslateError::Parse(format!("model refused: {refusal}")));
                            }
                            let Some(piece) = part.get("text").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) else {
                                continue;
                            };
                            if !content_text.is_empty() {
                                content_text.push('\n');
                            }
                            content_text.push_str(piece);
                        }
                    }
                    _ => {}
                }
                if role != "assistant" || content_text.is_empty() {
                    continue;
                }
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&content_text);
                replay_items.push(ResponseItem::Output(item.clone()));
            }
            _ => {}
        }
    }

    if text.trim().is_empty() {
        return Err(TranslateError::Parse("no message/content in responses output".into()));
    }
    Ok(Completion { text, replay_items })
}

enum SseAcc {
    Chat(ChatSse),
    Responses(ResponsesSse),
}

impl SseAcc {
    fn new(http_api: HttpApi) -> Self {
        match http_api {
            HttpApi::ChatCompletions => Self::Chat(ChatSse::default()),
            HttpApi::Responses => Self::Responses(ResponsesSse::default()),
        }
    }

    fn push(&mut self, ev: &SseEvent) -> Result<bool, TranslateError> {
        match self {
            Self::Chat(acc) => acc.push(ev),
            Self::Responses(acc) => acc.push(ev),
        }
    }

    fn live_text(&self) -> &str {
        match self {
            Self::Chat(acc) => &acc.text,
            Self::Responses(acc) => &acc.delta_text,
        }
    }

    /// Reasoning has started and the answer has not.
    fn thinking(&self) -> bool {
        match self {
            Self::Chat(acc) => !acc.reasoning.is_empty() && acc.text.is_empty(),
            Self::Responses(acc) => acc.reasoning_open,
        }
    }

    fn finish(self) -> Result<Completion, TranslateError> {
        match self {
            Self::Chat(acc) => acc.finish(),
            Self::Responses(acc) => acc.finish(),
        }
    }
}

#[derive(Default)]
struct ChatSse {
    text: String,
    reasoning: String,
    refusal: Option<String>,
}

impl ChatSse {
    fn push(&mut self, ev: &SseEvent) -> Result<bool, TranslateError> {
        if ev.data.trim() == "[DONE]" {
            return Ok(false);
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&ev.data) else {
            return Ok(false);
        };
        if let Some(err) = stream_event_error(ev.event.as_deref(), &v) {
            return Err(err);
        }
        let before = self.text.len();
        apply_chat_delta(&v, &mut self.text, &mut self.refusal, &mut self.reasoning);
        Ok(self.text.len() > before)
    }

    fn finish(self) -> Result<Completion, TranslateError> {
        if let Some(refusal) = self.refusal.filter(|s| !s.is_empty()) {
            return Err(TranslateError::Parse(format!("model refused: {refusal}")));
        }
        if self.text.trim().is_empty() {
            return Err(TranslateError::Parse(NO_CHAT_CONTENT.into()));
        }
        Ok(chat_completion_result(self.text, (!self.reasoning.is_empty()).then_some(self.reasoning)))
    }
}

fn apply_chat_delta(v: &serde_json::Value, text: &mut String, refusal: &mut Option<String>, reasoning: &mut String) {
    let Some(choices) = v.get("choices").and_then(|c| c.as_array()) else {
        return;
    };
    for choice in choices {
        let delta = choice.get("delta").or_else(|| choice.get("message"));
        let Some(delta) = delta else {
            continue;
        };
        if let Some(r) = delta.get("refusal").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            *refusal = Some(r.to_string());
        }
        match delta.get("content") {
            Some(serde_json::Value::String(s)) => text.push_str(s),
            Some(serde_json::Value::Array(parts)) => {
                for part in parts {
                    if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                        text.push_str(t);
                    }
                }
            }
            _ => {}
        }
        if let Some(piece) = chat_reasoning_text(delta.get("reasoning_content").and_then(serde_json::Value::as_str), delta.get("reasoning"))
        {
            reasoning.push_str(&piece);
        }
    }
}

#[derive(Default)]
struct ResponsesSse {
    delta_text: String,
    completed: Option<serde_json::Value>,
    items: Vec<serde_json::Value>,
    /// The latest output item is a reasoning one still streaming.
    reasoning_open: bool,
}

impl ResponsesSse {
    fn push(&mut self, ev: &SseEvent) -> Result<bool, TranslateError> {
        if ev.data.trim() == "[DONE]" {
            return Ok(false);
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&ev.data) else {
            return Ok(false);
        };
        if let Some(err) = stream_event_error(ev.event.as_deref(), &v) {
            return Err(err);
        }
        let ty = ev
            .event
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| v.get("type").and_then(serde_json::Value::as_str))
            .unwrap_or("");
        let before = self.delta_text.len();
        match ty {
            "response.completed" => {
                self.completed = Some(v.get("response").cloned().unwrap_or(v));
            }
            "response.output_item.added" => {
                self.reasoning_open = v.pointer("/item/type").and_then(serde_json::Value::as_str) == Some("reasoning");
            }
            "response.output_item.done" => {
                self.reasoning_open = false;
                if let Some(item) = v.get("item") {
                    self.items.push(item.clone());
                }
            }
            "response.output_text.delta" => {
                if let Some(piece) = v.get("delta").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) {
                    self.delta_text.push_str(piece);
                }
            }
            _ => {}
        }
        Ok(self.delta_text.len() > before)
    }

    fn finish(self) -> Result<Completion, TranslateError> {
        if let Some(resp) = self.completed {
            return extract_responses_value(&resp);
        }
        if !self.items.is_empty() {
            return extract_responses_value(&serde_json::json!({ "output": self.items }));
        }
        if !self.delta_text.trim().is_empty() {
            return Ok(Completion {
                text: self.delta_text,
                replay_items: Vec::new(),
            });
        }
        Err(TranslateError::Parse("no message/content in responses output".into()))
    }
}

struct SseEvent {
    event: Option<String>,
    data: String,
}

fn stream_event_error(event: Option<&str>, v: &serde_json::Value) -> Option<TranslateError> {
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return Some(stream_api_error(err));
    }
    if let Some(err) = v.pointer("/response/error").filter(|e| !e.is_null()) {
        return Some(stream_api_error(err));
    }
    let ty = event
        .filter(|s| !s.is_empty())
        .or_else(|| v.get("type").and_then(serde_json::Value::as_str))
        .unwrap_or("");
    match ty {
        "error" | "response.failed" => Some(TranslateError::ApiStatus {
            status: 500,
            body: v.to_string(),
        }),
        "response.incomplete" => Some(TranslateError::Parse(format!(
            "response incomplete: {}",
            v.pointer("/response/incomplete_details/reason")
                .or_else(|| v.get("reason"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown")
        ))),
        _ => None,
    }
}

fn stream_api_error(err: &serde_json::Value) -> TranslateError {
    let msg = err
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| err.as_str())
        .unwrap_or("stream error");
    TranslateError::ApiStatus {
        status: 500,
        body: msg.to_string(),
    }
}

fn drain_sse_events(buf: &mut String, flush: bool) -> Vec<SseEvent> {
    let n = buf.replace("\r\n", "\n");
    let mut events = Vec::new();
    let mut start = 0;
    while let Some(rel) = n[start..].find("\n\n") {
        let end = start + rel;
        if let Some(ev) = parse_sse_block(&n[start..end]) {
            events.push(ev);
        }
        start = end + 2;
    }
    if flush {
        if let Some(ev) = parse_sse_block(&n[start..]) {
            events.push(ev);
        }
        buf.clear();
    } else {
        *buf = n[start..].to_string();
    }
    events
}

fn parse_sse_block(block: &str) -> Option<SseEvent> {
    let mut event = None;
    let mut data = String::new();
    for line in block.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            let rest = rest.trim_prefix(' ');
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest);
        }
    }
    if data.is_empty() { None } else { Some(SseEvent { event, data }) }
}

#[cfg(test)]
pub(crate) struct ScriptedHttpServer {
    pub(crate) base_url: String,
    expected: usize,
    served: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(test)]
impl ScriptedHttpServer {
    pub(crate) fn spawn<F>(count: usize, handler: F) -> Self
    where
        F: Fn(usize, String, std::net::TcpStream) + Send + Sync + 'static,
    {
        use std::{
            io::{BufRead, BufReader, ErrorKind, Read},
            net::TcpListener,
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            time::Instant,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let served = Arc::new(AtomicUsize::new(0));
        let served_srv = Arc::clone(&served);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut workers = Vec::with_capacity(count);
            for idx in 0..count {
                let stream = loop {
                    match listener.accept() {
                        Ok((s, _)) => break Some(s),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            if stop_srv.load(Ordering::Acquire) || Instant::now() >= deadline {
                                break None;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break None,
                    }
                };
                let Some(stream) = stream else { break };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                served_srv.fetch_add(1, Ordering::Release);
                let handler = Arc::clone(&handler);
                workers.push(std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_head = String::new();
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        req_head.push_str(&line);
                        if line == "\r\n" {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0u8; len];
                    let _ = reader.read_exact(&mut body);
                    handler(idx, req_head, stream);
                }));
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            expected: count,
            served,
            stop,
            handle: Some(handle),
        }
    }

    pub(crate) fn finish(mut self) {
        use std::sync::atomic::Ordering;
        if let Some(handle) = self.handle.take() {
            handle.join().unwrap();
        }
        assert_eq!(self.served.load(Ordering::Acquire), self.expected, "unexpected request count to ScriptedHttpServer");
    }
}

#[cfg(test)]
impl Drop for ScriptedHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;

    #[test]
    fn utf8_prefix_replaces_bad_bytes_and_waits_for_cut_chars() {
        // A stray byte, then `中` cut after its second byte.
        let mut raw = b"ab\xffcd\xe4\xb8".to_vec();
        assert_eq!(take_utf8_prefix(&mut raw), "ab\u{fffd}cd");
        raw.push(0xad);
        assert_eq!(take_utf8_prefix(&mut raw), "中");
        assert!(raw.is_empty());
    }

    #[test]
    fn translation_schema_keeps_items_as_object() {
        let schema = translation_json_schema();
        let pair = &schema["properties"]["b"]["items"];
        assert_eq!(pair["type"], "array");
        assert_eq!(pair["minItems"], 2);
        assert_eq!(pair["maxItems"], 2);
        assert!(pair["items"].is_object(), "{pair}");
        assert!(pair["items"]["anyOf"].is_array());
        assert!(pair.get("prefixItems").is_none());
    }

    #[test]
    fn chat_body_has_stream_and_prompt_cache_key() {
        let api = ApiConfig::default();
        let messages = [ChatMessage::user("hi")];
        let json = serde_json::to_value(chat_completion_body(&api, &messages, "sess-1")).unwrap();
        assert_eq!(json["stream"], true);
        assert_eq!(json["prompt_cache_key"], "sess-1");
        assert_eq!(json["prompt_cache_retention"], "24h");
        assert!(json.get("temperature").is_none());
        assert_eq!(json["response_format"]["type"], "json_schema");
        assert_eq!(json["response_format"]["json_schema"]["name"], "translation_blocks");
        assert_eq!(json["response_format"]["json_schema"]["strict"], true);
    }

    #[test]
    fn chat_body_omits_empty_cache_key_and_response_format_when_off() {
        let api = ApiConfig {
            structured_outputs: false,
            ..ApiConfig::default()
        };
        let messages = [ChatMessage::user("hi")];
        let json = serde_json::to_value(chat_completion_body(&api, &messages, "")).unwrap();
        assert!(json.get("prompt_cache_key").is_none());
        assert_eq!(json["prompt_cache_retention"], "24h");
        assert!(json.get("response_format").is_none());
        assert_eq!(json["stream"], true);
    }

    #[test]
    fn chat_and_responses_bodies_omit_stream_when_off() {
        let api = ApiConfig {
            stream: false,
            ..ApiConfig::default()
        };
        let messages = [ChatMessage::user("hi")];
        let chat = serde_json::to_value(chat_completion_body(&api, &messages, "sess-1")).unwrap();
        assert!(chat.get("stream").is_none());

        let items = [ResponseItem::message("user", "hi")];
        let responses = serde_json::to_value(responses_request_body(&api, &items, "sess-1")).unwrap();
        assert!(responses.get("stream").is_none());
    }

    #[test]
    fn optional_api_params_included_when_set() {
        let api = ApiConfig {
            temperature: Some(0.2),
            top_k: Some(40),
            reasoning_effort: Some("medium".to_string()),
            ..ApiConfig::default()
        };
        let messages = [ChatMessage::user("hi")];
        let json = serde_json::to_value(chat_completion_body(&api, &messages, "s")).unwrap();
        let temp = json["temperature"].as_f64().unwrap();
        assert!((temp - 0.2).abs() < 1e-5);
        assert_eq!(json["top_k"], 40);
        assert_eq!(json["reasoning_effort"], "medium");
        assert!(json.get("service_tier").is_none());
        assert!(json.get("top_p").is_none());
    }

    #[test]
    fn service_tier_is_forwarded_verbatim_and_omitted_when_unset_or_blank() {
        let messages = [ChatMessage::user("hi")];
        let items = [ResponseItem::message("user", "hi")];
        for blank in [None, Some("   ".to_string())] {
            let api = ApiConfig {
                service_tier: blank,
                ..ApiConfig::default()
            };
            let chat = serde_json::to_value(chat_completion_body(&api, &messages, "s")).unwrap();
            let responses = serde_json::to_value(responses_request_body(&api, &items, "s")).unwrap();
            assert!(chat.get("service_tier").is_none());
            assert!(responses.get("service_tier").is_none());
        }

        let api = ApiConfig {
            service_tier: Some(" priority ".to_string()),
            ..ApiConfig::default()
        };
        let chat = serde_json::to_value(chat_completion_body(&api, &messages, "s")).unwrap();
        let responses = serde_json::to_value(responses_request_body(&api, &items, "s")).unwrap();
        assert_eq!(chat["service_tier"], "priority");
        assert_eq!(responses["service_tier"], "priority");
    }

    #[test]
    fn responses_body_is_stateless_and_omits_unset_params() {
        let api = ApiConfig {
            model: "grok-4.6".into(),
            ..ApiConfig::default()
        };
        let items = [ResponseItem::message("user", "hi")];
        let json = serde_json::to_value(responses_request_body(&api, &items, "sess-1")).unwrap();
        assert_eq!(json["model"], "grok-4.6");
        assert_eq!(json["stream"], true);
        assert_eq!(json["store"], false);
        assert_eq!(json["include"], serde_json::json!(["reasoning.encrypted_content"]));
        assert_eq!(json["prompt_cache_key"], "sess-1");
        assert_eq!(json["prompt_cache_retention"], "24h");
        assert_eq!(json["input"][0]["role"], "user");
        assert_eq!(json["input"][0]["content"], "hi");
        assert!(json.get("temperature").is_none());
        assert!(json.get("top_p").is_none());
        assert!(json.get("top_k").is_none());
        assert!(json.get("max_output_tokens").is_none());
        assert!(json.get("reasoning").is_none());
        assert!(json.get("previous_response_id").is_none());
        assert!(json.get("max_tokens").is_none());
    }

    #[test]
    fn responses_body_maps_tokens_and_effort() {
        let api = ApiConfig {
            max_tokens: Some(256),
            reasoning_effort: Some("high".into()),
            temperature: Some(0.2),
            top_k: Some(40),
            ..ApiConfig::default()
        };
        let items = [
            ResponseItem::message("system", "sys"),
            ResponseItem::message("user", "u"),
            ResponseItem::Output(serde_json::json!({
                "type": "reasoning",
                "id": "rs_1",
                "encrypted_content": "enc",
            })),
            ResponseItem::Output(serde_json::json!({
                "type": "message",
                "id": "msg_1",
                "role": "assistant",
                "status": "completed",
                "content": [{ "type": "output_text", "text": "a" }],
            })),
        ];
        let json = serde_json::to_value(responses_request_body(&api, &items, "sess-2")).unwrap();
        assert_eq!(json["max_output_tokens"], 256);
        assert_eq!(json["reasoning"]["effort"], "high");
        assert!((json["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-5);
        assert_eq!(json["top_k"], 40);
        assert!(json.get("reasoning_effort").is_none());
        assert_eq!(json["input"][2]["type"], "reasoning");
        assert_eq!(json["input"][2]["encrypted_content"], "enc");
        assert_eq!(json["input"][2]["id"], "rs_1");
        assert_eq!(json["input"][2]["summary"], serde_json::json!([]));
        assert_eq!(json["input"][3]["type"], "message");
        assert_eq!(json["input"][3]["id"], "msg_1");
        assert_eq!(json["input"][3]["content"][0]["text"], "a");
    }

    #[test]
    fn responses_body_structured_outputs_toggle() {
        let items = [ResponseItem::message("user", "hi")];
        let on = serde_json::to_value(responses_request_body(&ApiConfig::default(), &items, "sess-1")).unwrap();
        assert_eq!(on["text"]["format"]["type"], "json_schema");
        assert_eq!(on["text"]["format"]["name"], "translation_blocks");
        assert_eq!(on["text"]["format"]["strict"], true);

        let off_api = ApiConfig {
            structured_outputs: false,
            ..ApiConfig::default()
        };
        let off = serde_json::to_value(responses_request_body(&off_api, &items, "sess-1")).unwrap();
        assert!(off.get("text").is_none());

        let plain = ApiConfig {
            reply_mode: ReplyMode::PlainText,
            ..ApiConfig::default()
        };
        assert!(
            serde_json::to_value(responses_request_body(&plain, &items, "sess-1"))
                .unwrap()
                .get("text")
                .is_none()
        );
        let messages = [ChatMessage::user("hi")];
        assert!(
            serde_json::to_value(chat_completion_body(&plain, &messages, "sess-1"))
                .unwrap()
                .get("response_format")
                .is_none()
        );
    }

    #[test]
    fn chat_json_body_without_sse_is_accepted() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"hello"}}]}"#;
        let completion = completion_from_http_body(HttpApi::ChatCompletions, body).unwrap();
        assert_eq!(completion.text, "hello");
        assert_eq!(completion.replay_items.len(), 1);
        assert_matches!(
            &completion.replay_items[0],
            ResponseItem::Message { role, content, reasoning_content } if role == "assistant" && content == "hello" && reasoning_content.is_none()
        );
    }

    #[test]
    fn responses_json_body_without_sse_is_accepted() {
        let body = r#"{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}]}"#;
        let completion = completion_from_http_body(HttpApi::Responses, body).unwrap();
        assert_eq!(completion.text, "hi");
        assert_eq!(completion.replay_items.len(), 1);
    }

    #[test]
    fn chat_sse_accumulates_deltas() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n\
                    data: [DONE]\n\n";
        let completion = completion_from_http_body(HttpApi::ChatCompletions, body).unwrap();
        assert_eq!(completion.text, "hello");
        assert_eq!(completion.replay_items.len(), 1);
        assert_matches!(
            &completion.replay_items[0],
            ResponseItem::Message { content, reasoning_content, .. } if content == "hello" && reasoning_content.is_none()
        );
    }

    #[test]
    fn chat_sse_reports_refusal() {
        let body = "data: {\"choices\":[{\"delta\":{\"refusal\":\"I can't help with that.\"}}]}\n\n";
        let err = completion_from_http_body(HttpApi::ChatCompletions, body).unwrap_err();
        assert!(err.to_string().contains("I can't help with that."), "{err}");
        assert!(!err.is_retryable());
    }

    #[test]
    fn chat_sse_keeps_deltas_when_a_later_event_has_message() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n\
                    data: {\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n\
                    data: [DONE]\n\n";
        let completion = completion_from_http_body(HttpApi::ChatCompletions, body).unwrap();
        assert_eq!(completion.text, "hello");
        assert_eq!(completion.replay_items.len(), 1);
    }

    #[test]
    fn chat_sse_error_event_is_retryable() {
        let body = "data: {\"error\":{\"message\":\"overloaded\",\"type\":\"server_error\"}}\n\n";
        let err = completion_from_http_body(HttpApi::ChatCompletions, body).unwrap_err();
        assert!(err.to_string().contains("overloaded"), "{err}");
        assert!(err.is_retryable());
    }

    #[test]
    fn responses_sse_accumulates_output_text_delta() {
        let body = "event: response.output_text.delta\n\
                    data: {\"type\":\"response.output_text.delta\",\"delta\":\"hel\"}\n\n\
                    event: response.output_text.delta\n\
                    data: {\"type\":\"response.output_text.delta\",\"delta\":\"lo\"}\n\n";
        let completion = completion_from_http_body(HttpApi::Responses, body).unwrap();
        assert_eq!(completion.text, "hello");
        assert!(completion.replay_items.is_empty());
    }

    #[test]
    fn responses_sse_uses_completed_snapshot() {
        let body = "event: response.completed\n\
                    data: {\"type\":\"response.completed\",\"response\":{\"output\":[\
                      {\"type\":\"reasoning\",\"encrypted_content\":\"encblob\"},\
                      {\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}\
                    ]}}\n\n";
        let completion = completion_from_http_body(HttpApi::Responses, body).unwrap();
        assert_eq!(completion.text, "hi");
        assert_eq!(completion.replay_items.len(), 2);
    }

    #[test]
    fn responses_sse_falls_back_to_output_item_done() {
        let body = "event: response.output_item.done\n\
                    data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"encrypted_content\":\"enc\"}}\n\n\
                    event: response.output_item.done\n\
                    data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\n";
        let completion = completion_from_http_body(HttpApi::Responses, body).unwrap();
        assert_eq!(completion.text, "ok");
        assert_eq!(completion.replay_items.len(), 2);
    }

    #[test]
    fn responses_sse_failed_does_not_commit_partial_items() {
        let body = "event: response.output_item.done\n\
                    data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"partial\"}]}}\n\n\
                    event: response.failed\n\
                    data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"server overloaded\"}}}\n\n";
        let err = completion_from_http_body(HttpApi::Responses, body).unwrap_err();
        assert!(err.to_string().contains("server overloaded"), "{err}");
        assert!(err.is_retryable());
    }

    #[test]
    fn responses_sse_incomplete_is_not_success() {
        let body = "event: response.output_item.done\n\
                    data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"cut\"}]}}\n\n\
                    event: response.incomplete\n\
                    data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n";
        let err = completion_from_http_body(HttpApi::Responses, body).unwrap_err();
        assert!(err.to_string().contains("max_output_tokens"), "{err}");
        assert!(!err.is_retryable());
    }

    #[test]
    fn chat_reasoning_json_variants() {
        let cases = [
            (r#"{"choices":[{"message":{"role":"assistant","content":"hi","reasoning_content":"think step"}}]}"#, Some("think step")),
            (r#"{"choices":[{"message":{"role":"assistant","content":"hi","reasoning":"alt think"}}]}"#, Some("alt think")),
            (
                r#"{"choices":[{"message":{"role":"assistant","content":"hi","reasoning_content":"primary","reasoning":"secondary"}}]}"#,
                Some("primary"),
            ),
            (r#"{"choices":[{"message":{"role":"assistant","content":"hi"}}]}"#, None),
        ];
        for (body, expected) in cases {
            let c = completion_from_http_body(HttpApi::ChatCompletions, body).unwrap();
            assert_eq!(c.text, "hi");
            assert!(
                matches!(&c.replay_items[0], ResponseItem::Message { reasoning_content, .. } if reasoning_content.as_deref() == expected),
                "body={body}"
            );
        }
    }

    #[test]
    fn sse_thinks_until_the_answer_starts() {
        for (http_api, body, expected) in [
            (
                HttpApi::ChatCompletions,
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"a\"}}]}\n\n\
                 data: {\"choices\":[{\"delta\":{\"reasoning\":\"b\"}}]}\n\n\
                 data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
                &[true, true, false][..],
            ),
            (
                HttpApi::Responses,
                "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\"}}\n\n\
                 data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"a\"}\n\n\
                 data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\"}}\n\n\
                 data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\"}}\n\n\
                 data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
                &[true, true, false, false, false],
            ),
        ] {
            let mut seen = Vec::new();
            push_sse_events(&mut body.to_owned(), &mut SseAcc::new(http_api), &mut |now| seen.push(now), &mut |_| {}, true).unwrap();
            assert_eq!(seen, expected, "{http_api:?}");
        }
    }

    #[test]
    fn chat_sse_reasoning_variants() {
        for (body, expected) in [
            (
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n\
                  data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"step\"}}]}\n\n\
                  data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                  data: [DONE]\n\n",
                "think step",
            ),
            (
                "data: {\"choices\":[{\"delta\":{\"reasoning\":\"r1\"}}]}\n\n\
                  data: {\"choices\":[{\"delta\":{\"reasoning\":\" r2\"}}]}\n\n\
                  data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                  data: [DONE]\n\n",
                "r1 r2",
            ),
        ] {
            let c = completion_from_http_body(HttpApi::ChatCompletions, body).unwrap();
            assert_eq!(c.text, "hi");
            assert!(
                matches!(&c.replay_items[0], ResponseItem::Message { reasoning_content: Some(s), .. } if s == expected),
                "expected {expected}"
            );
        }
    }

    #[test]
    fn responses_reasoning_keep_or_drop() {
        let cases = [
            (
                r#"{"output":[{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"thinking"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}]}"#,
                2,
                true,
            ),
            (
                r#"{"output":[{"type":"reasoning","id":"rs_1","content":[{"type":"reasoning_text","text":"step by step"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}]}"#,
                2,
                true,
            ),
            (
                r#"{"output":[{"type":"reasoning","id":"rs_1","encrypted_content":"","summary":[{"type":"summary_text","text":"x"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}]}"#,
                2,
                true,
            ),
            (
                r#"{"output":[{"type":"reasoning","id":"rs_1"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}]}"#,
                1,
                false,
            ),
            (
                r#"{"output":[{"type":"reasoning","id":"rs_1","summary":[]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}]}"#,
                1,
                false,
            ),
            (
                r#"{"output":[{"type":"reasoning","id":"rs_1","content":[]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}]}"#,
                1,
                false,
            ),
        ];
        for (body, len, has_reasoning) in cases {
            let c = completion_from_http_body(HttpApi::Responses, body).unwrap();
            assert_eq!(c.replay_items.len(), len, "body={body}");
            if has_reasoning {
                assert!(
                    matches!(&c.replay_items[0], ResponseItem::Output(v) if v.get("type").and_then(|x| x.as_str()) == Some("reasoning")),
                    "body={body}"
                );
            } else {
                assert!(
                    matches!(&c.replay_items[0], ResponseItem::Output(v) if v.get("type").and_then(|x| x.as_str()) == Some("message")),
                    "body={body}"
                );
            }
        }
        let body = "event: response.output_item.done\n\
                    data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"think\"}]}}\n\n\
                    event: response.output_item.done\n\
                    data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\n";
        let c = completion_from_http_body(HttpApi::Responses, body).unwrap();
        assert_eq!(c.text, "ok");
        assert_eq!(c.replay_items.len(), 2);
    }

    #[test]
    fn chat_history_serializes_reasoning_for_next_turn() {
        let msgs = vec![
            ChatMessage {
                role: "system".into(),
                content: "sys".into(),
                reasoning_content: None,
            },
            ChatMessage {
                role: "assistant".into(),
                content: "hello".into(),
                reasoning_content: Some("prior think".into()),
            },
        ];
        let api = ApiConfig {
            send_reasoning_content: false,
            ..ApiConfig::default()
        };
        let json = serde_json::to_value(chat_completion_body(&api, &msgs, "sess-1")).unwrap();
        assert!(json["messages"][1].get("reasoning_content").is_none());
        let json = serde_json::to_value(chat_completion_body(&ApiConfig::default(), &msgs, "sess-1")).unwrap();
        assert_eq!(json["messages"][1]["reasoning_content"], "prior think");
        assert!(json["messages"][0].get("reasoning_content").is_none());
    }

    fn assistant_output(id: &str, text: &str) -> ResponseItem {
        ResponseItem::Output(serde_json::json!({
            "type": "message",
            "id": id,
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text }],
        }))
    }

    #[test]
    fn responses_input_moves_reasoning_before_assistant() {
        let items = [
            ResponseItem::message("system", "sys"),
            ResponseItem::message("user", "q1"),
            assistant_output("msg_1", "a1"),
            ResponseItem::Output(serde_json::json!({
                "type": "reasoning",
                "id": "rs_1",
                "encrypted_content": "enc",
            })),
            ResponseItem::message("user", "q2"),
        ];
        let json = serde_json::to_value(responses_request_body(&ApiConfig::default(), &items, "s")).unwrap();
        let input = json["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], "system");
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[2]["type"], "reasoning");
        assert_eq!(input[2]["id"], "rs_1");
        assert_eq!(input[2]["summary"], serde_json::json!([]));
        assert_eq!(input[3]["type"], "message");
        assert_eq!(input[3]["id"], "msg_1");
        assert_eq!(input[4]["role"], "user");
        assert_eq!(input[4]["content"], "q2");
    }

    #[test]
    fn responses_input_keeps_reasoning_then_message() {
        let items = [
            ResponseItem::message("user", "q1"),
            ResponseItem::Output(serde_json::json!({
                "type": "reasoning",
                "id": "rs_1",
                "encrypted_content": "enc",
                "summary": [{ "type": "summary_text", "text": "t" }],
            })),
            assistant_output("msg_1", "a1"),
            ResponseItem::message("user", "q2"),
        ];
        let json = serde_json::to_value(responses_request_body(&ApiConfig::default(), &items, "s")).unwrap();
        let input = json["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[1]["summary"][0]["text"], "t");
        assert_eq!(input[2]["id"], "msg_1");
        assert_eq!(input[3]["role"], "user");
    }

    #[test]
    fn parse_openai_model_ids_keeps_order_and_skips_empty() {
        let body = r#"{
            "object": "list",
            "data": [
                { "id": "gpt-4o-mini", "object": "model" },
                { "id": " gpt-4o ", "object": "model" },
                { "id": "gpt-4o-mini", "object": "model" },
                { "id": "", "object": "model" },
                { "object": "model" }
            ]
        }"#;
        assert_eq!(parse_openai_model_ids(body).unwrap(), ["gpt-4o-mini", "gpt-4o", "gpt-4o-mini"]);
    }

    #[test]
    fn parse_openai_model_ids_rejects_empty_or_malformed() {
        assert!(parse_openai_model_ids(r#"{"object":"list","data":[]}"#).is_err());
        assert!(parse_openai_model_ids(r#"{"object":"list"}"#).is_err());
        assert!(parse_openai_model_ids("not-json").is_err());
    }

    #[test]
    fn sse_and_response_parser_edge_cases() {
        // CRLF frames, `:comment` ignored, multi-line `data:` joined by `\n`, flush without trailing blank line.
        let mut raw = ": ping\r\n\r\ndata: line1\r\ndata: line2\r\n".to_string();
        let events = drain_sse_events(&mut raw, true);
        assert!(raw.is_empty());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");

        // ResponseItem::Message assistant serializes with output_text part.
        let asst = ResponseItem::message("assistant", "done").to_input_value();
        assert_eq!(asst["type"], "message");
        assert_eq!(asst["role"], "assistant");
        assert_eq!(asst["content"][0]["type"], "output_text");
        assert_eq!(asst["content"][0]["text"], "done");

        // extract_chat_completion rejects empty choices, null content, and whitespace content.
        for bad in [
            r#"{"choices":[]}"#,
            r#"{"choices":[{"message":{"role":"assistant","content":null}}]}"#,
            r#"{"choices":[{"message":{"role":"assistant","content":"  \n\t "}}]}"#,
        ] {
            assert_matches!(extract_chat_completion(bad), Err(TranslateError::Parse(_)), "bad={bad}");
        }

        // ResponsesSse precedence: response.completed wins over output_item.done and delta_text.
        let precedence = "event: response.output_text.delta\n\
                          data: {\"type\":\"response.output_text.delta\",\"delta\":\"from_delta\"}\n\n\
                          event: response.output_item.done\n\
                          data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"from_item\"}]}}\n\n\
                          event: response.completed\n\
                          data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"from_completed\"}]}]}}\n\n";
        assert_eq!(completion_from_http_body(HttpApi::Responses, precedence).unwrap().text, "from_completed");

        // stream_event_error variants: `error` object, `/response/error`, bare `event: error`
        for body in [
            "data: {\"error\":\"boom\"}\n\n",
            "data: {\"response\":{\"error\":{\"message\":\"resp fail\"}}}\n\n",
            "event: error\ndata: {\"type\":\"error\"}\n\n",
        ] {
            assert_matches!(completion_from_http_body(HttpApi::Responses, body), Err(TranslateError::ApiStatus { status: 500, .. }));
        }
    }

    #[tokio::test]
    async fn consume_http_and_sse_responses_handle_status_flush_fallback_and_cancel() {
        use std::{
            io::Write,
            sync::{Arc, Mutex},
        };

        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let hold_rx = Arc::new(Mutex::new(Some(hold_rx)));
        let hold_rx_cb = Arc::clone(&hold_rx);

        let (split_tx, split_rx) = std::sync::mpsc::channel::<()>();
        let split_rx = Arc::new(Mutex::new(Some(split_rx)));
        let split_rx_cb = Arc::clone(&split_rx);

        let server = ScriptedHttpServer::spawn(5, move |idx, _head, mut sock| match idx {
            // Non-streaming 200 JSON
            0 => {
                let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok_json"}}]}"#;
                let _ = write!(sock, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
            // Error status 429
            1 => {
                let body = "rate limited";
                let _ = write!(sock, "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
            // Synchronized physical TCP chunk split: send event 1 ("你") + first UTF-8 byte of "好",
            // wait until the client receives "你", then send the remaining bytes without trailing `\n\n`.
            2 => {
                let _ = sock.set_nodelay(true);
                let _ = write!(sock, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
                let p1 = b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe4\xbd\xa0\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"\xe5";
                let p2 = b"\xa5\xbd\"}}]}";
                let _ = sock.write_all(p1);
                let _ = sock.flush();
                if let Some(rx) = split_rx_cb.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                let _ = sock.write_all(p2);
                let _ = sock.flush();
            }
            // Stream requested, plain JSON returned (non-SSE fallback in consume_sse_response)
            3 => {
                let body = r#"{"choices":[{"message":{"role":"assistant","content":"plain_fallback"}}]}"#;
                let _ = write!(sock, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}");
            }
            // Cancel mid-stream: send first event, then wait until test releases channel
            _ => {
                let _ = write!(
                    sock,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {{\"choices\":[{{\"delta\":{{\"content\":\"first\"}}}}]}}\n\n"
                );
                let _ = sock.flush();
                if let Some(rx) = hold_rx_cb.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
        });

        let client = http_client(None).unwrap();
        let cancel = CancellationToken::new();

        let r0 = client.post(format!("{}/chat/completions", server.base_url)).send().await.unwrap();
        let c0 = consume_http_response(r0, HttpApi::ChatCompletions, false, &cancel, &mut |_| {}, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(c0.text, "ok_json");

        let r1 = client.post(format!("{}/chat/completions", server.base_url)).send().await.unwrap();
        let e1 = consume_http_response(r1, HttpApi::ChatCompletions, false, &cancel, &mut |_| {}, &mut |_| {})
            .await
            .unwrap_err();
        assert_matches!(e1, TranslateError::ApiStatus { status: 429, ref body } if body == "rate limited");

        let mut live = Vec::new();
        let r2 = client.post(format!("{}/chat/completions", server.base_url)).send().await.unwrap();
        let c2 = consume_http_response(r2, HttpApi::ChatCompletions, true, &cancel, &mut |_| {}, &mut |t| {
            live.push(t.to_string());
            if t == "你" {
                let _ = split_tx.send(());
            }
        })
        .await
        .unwrap();
        assert_eq!(c2.text, "你好");
        assert_eq!(live, ["你", "你好"]);

        let r3 = client.post(format!("{}/chat/completions", server.base_url)).send().await.unwrap();
        let c3 = consume_http_response(r3, HttpApi::ChatCompletions, true, &cancel, &mut |_| {}, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(c3.text, "plain_fallback");

        let mid_cancel = CancellationToken::new();
        let trigger = mid_cancel.clone();
        let r4 = client.post(format!("{}/chat/completions", server.base_url)).send().await.unwrap();
        let e4 = consume_http_response(r4, HttpApi::ChatCompletions, true, &mid_cancel, &mut |_| {}, &mut |_| trigger.cancel())
            .await
            .unwrap_err();
        let _ = hold_tx.send(());
        server.finish();
        assert!(e4.is_cancelled());
    }

    #[tokio::test]
    async fn list_http_models_normalizes_url_sends_bearer_and_handles_errors() {
        use std::{
            io::Write,
            sync::{Arc, Mutex},
        };

        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_srv = Arc::clone(&captured);
        let server = ScriptedHttpServer::spawn(2, move |idx, head, mut sock| {
            captured_srv.lock().unwrap().push(head);
            if idx == 0 {
                let body = r#"{"data":[{"id":"m1"},{"id":"m2"}]}"#;
                let _ = write!(sock, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            } else {
                let body = "upstream error";
                let _ =
                    write!(sock, "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });

        let empty_err = list_http_models(
            &ApiConfig {
                base_url: "  ".into(),
                ..ApiConfig::default()
            },
            &CancellationToken::new(),
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert_matches!(empty_err, TranslateError::MissingBaseUrl);

        let api = ApiConfig {
            base_url: format!("{}/v1///", server.base_url),
            api_key: " secret-key ".into(),
            ..ApiConfig::default()
        };
        let models = list_http_models(&api, &CancellationToken::new(), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(models, ["m1", "m2"]);

        let err = list_http_models(&api, &CancellationToken::new(), Duration::from_secs(2))
            .await
            .unwrap_err();
        assert_matches!(err, TranslateError::ApiStatus { status: 500, .. });
        server.finish();

        let heads = captured.lock().unwrap();
        assert!(heads[0].starts_with("GET /v1/models "), "got: {}", heads[0]);
        assert!(
            heads[0].lines().any(|l| l.eq_ignore_ascii_case("authorization: Bearer secret-key")),
            "missing bearer header in {}",
            heads[0]
        );
    }
}
