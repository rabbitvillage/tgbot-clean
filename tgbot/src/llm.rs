use crate::{config::Config, model::{ChatMsg, ToolCall}};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use std::{fmt, sync::{atomic::{AtomicBool, AtomicU64, Ordering}, Arc}, time::{Duration, Instant}};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

/// Why a model call failed, coarse enough to tell a chat user what to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Busy,
    Quota,
    Timeout,
    TooLong,
    Filtered,
    NoVision,
    Config,
    Unavailable,
    Interrupted,
    Empty,
}

impl Failure {
    pub fn code(self) -> &'static str {
        match self {
            Failure::Busy => "busy", Failure::Quota => "quota", Failure::Timeout => "timeout",
            Failure::TooLong => "too_long", Failure::Filtered => "filtered", Failure::NoVision => "no_vision",
            Failure::Config => "config", Failure::Unavailable => "unavailable",
            Failure::Interrupted => "interrupted", Failure::Empty => "empty",
        }
    }
    /// Plain-language notice for the chat. Provider details stay in the log.
    pub fn notice(self) -> &'static str {
        match self {
            Failure::Busy => "模型服務目前太忙，請過一兩分鐘再試。",
            Failure::Quota => "模型服務的額度已用完，請通知管理員處理。",
            Failure::Timeout => "模型太久沒有回應，請稍後再試，或把問題拆短一點。",
            Failure::TooLong => "這次內容太長，模型處理不了。可以縮短問題，或請管理員用 /reset 清除近期對話。",
            Failure::Filtered => "這個請求被模型服務的內容規則擋下，換個說法再試試。",
            Failure::NoVision => "目前設定的模型看不了圖片，請通知管理員更換支援看圖的模型。",
            Failure::Config => "模型服務設定有誤（金鑰或模型名稱），請通知管理員檢查。",
            Failure::Unavailable => "模型服務暫時連不上，請稍後再試。",
            Failure::Interrupted => "模型回覆到一半中斷了，請再問一次。",
            Failure::Empty => "模型這次沒有產生內容，請換個說法再試。",
        }
    }
}

#[derive(Debug)]
pub struct ModelError { pub failure: Failure, pub status: Option<u16>, pub detail: String }

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // "model returned empty" is matched by the dashboard's journal counter.
        let label = if self.failure == Failure::Empty { "model returned empty text".to_string() } else { format!("model failed ({})", self.failure.code()) };
        match (self.status, self.detail.is_empty()) {
            (Some(code), false) => write!(f, "{label}: HTTP {code}: {}", self.detail),
            (Some(code), true) => write!(f, "{label}: HTTP {code}"),
            (None, false) => write!(f, "{label}: {}", self.detail),
            (None, true) => write!(f, "{label}"),
        }
    }
}

impl std::error::Error for ModelError {}

pub(crate) fn fail(failure: Failure, status: Option<u16>, detail: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ModelError { failure, status, detail: detail.into() })
}

/// The classified failure behind an error, if it came from a model call.
pub fn failure_of(error: &anyhow::Error) -> Option<Failure> {
    error.downcast_ref::<ModelError>().map(|e| e.failure)
}

/// Pull a short, single-line message out of a provider error body.
pub fn provider_message(body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let text = parsed.as_ref().and_then(|v| {
        v.pointer("/error/message").or_else(|| v.get("message")).or_else(|| v.get("error")).and_then(Value::as_str).map(str::to_string)
    }).unwrap_or_else(|| body.to_string());
    let code = parsed.as_ref().and_then(|v| v.pointer("/error/code").or_else(|| v.pointer("/error/type")))
        .and_then(|c| c.as_str().map(str::to_string).or_else(|| c.as_i64().map(|n| n.to_string())));
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = match code { Some(c) if !text.contains(&c) => format!("[{c}] {text}"), _ => text };
    crate::clip(&text, 300)
}

/// Map an HTTP status plus provider message to a failure class.
pub fn classify(status: u16, message: &str) -> Failure {
    let m = message.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| m.contains(w));
    if has(&["insufficient_quota", "quota", "billing", "credit", "balance", "余额", "餘額"]) { return Failure::Quota; }
    if has(&["context_length", "context length", "maximum context", "too many tokens", "too long", "max_tokens", "token limit", "request too large"]) {
        return Failure::TooLong;
    }
    if has(&["content_filter", "content policy", "content_policy", "safety", "moderation", "flagged"]) { return Failure::Filtered; }
    if has(&["image", "vision", "multimodal", "image_url"]) && matches!(status, 0 | 400 | 404 | 415 | 422) { return Failure::NoVision; }
    match status {
        401..=404 => Failure::Config,
        413 => Failure::TooLong,
        408 | 504 | 524 => Failure::Timeout,
        429 => Failure::Busy,
        400 | 422 => Failure::Config,
        500..=599 => Failure::Unavailable,
        _ if has(&["overloaded", "rate limit", "rate_limit", "busy"]) => Failure::Busy,
        _ => Failure::Unavailable,
    }
}

#[derive(Clone)]
pub struct Llm {
    client: Client,
    cfg: Arc<Config>,
    interactive: Arc<Semaphore>,
    background: Arc<Semaphore>,
    memory: Arc<Semaphore>,
    /// Set once a gateway rejects tool definitions; later replies go out without them.
    tools_off: Arc<AtomicBool>,
}

/// Which model lane a non-streaming call uses. Memory extraction has its own lane so a
/// long extraction never starves unsolicited replies, and vice versa.
pub enum Slot { Memory, Held(OwnedSemaphorePermit) }

/// Tools offered on a streamed turn. With `answer_now` they stay declared, so earlier tool
/// messages remain valid, but the model is told to reply in text this time.
#[derive(Clone, Copy)]
pub struct Tools<'a> { pub spec: &'a Value, pub answer_now: bool }

/// What one streamed turn produced: a reply, or a request to run tools first.
#[derive(Debug)]
pub enum Turn { Answer(String), Tools(Vec<ToolCall>) }

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    messages: &'a [ChatMsg],
    stream: bool,
    /// Providers that support it answer faster with less hidden reasoning. Omitted when unset so
    /// gateways that reject unknown fields keep working.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    /// Sent only when tools are on offer, so plain calls look exactly as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a str>,
}

/// Ids for tool calls whose provider sent none; unique for the life of the process.
static NEXT_CALL: AtomicU64 = AtomicU64::new(1);

/// The review turn is a strict JSON exchange: the model may output nothing but a
/// verdict object, and any other shape is a failure the caller fails open on.
const REVIEW_PROMPT: &str = "你是貼圖審核器。閱讀給你的狀態 JSON，只回覆一個 JSON 物件：{\"verdict\":\"approve\"} 或 {\"verdict\":\"reject\"}，不要輸出任何其他文字。";

impl Llm {
    pub fn new(cfg: Arc<Config>) -> Result<Self> {
        // No client-wide timeout: a streamed reply may legitimately run longer than one
        // request budget. Each call bounds its own waiting instead.
        Ok(Self {
            client: Client::builder().connect_timeout(Duration::from_secs(8))
                .redirect(reqwest::redirect::Policy::none())
                .pool_idle_timeout(Duration::from_secs(90)).build()?,
            interactive: Arc::new(Semaphore::new(cfg.reply_parallel)),
            background: Arc::new(Semaphore::new(cfg.background_parallel)),
            memory: Arc::new(Semaphore::new(cfg.background_parallel)),
            tools_off: Arc::new(AtomicBool::new(false)),
            cfg,
        })
    }

    /// False once the gateway has shown it cannot take tool definitions.
    pub fn tools_available(&self) -> bool { !self.tools_off.load(Ordering::Relaxed) }

    /// `effort` narrows hidden reasoning for calls that do not need it; `None` leaves the
    /// provider default untouched.
    async fn post(&self, model: &str, messages: &[ChatMsg], stream: bool, wait: Duration, effort: Option<&str>,
                  tools: Option<Tools<'_>>) -> Result<reqwest::Response> {
        let request = self.client.post(format!("{}/chat/completions", self.cfg.llm_base))
            .bearer_auth(&self.cfg.llm_key).json(&Request { model, messages, stream, reasoning_effort: effort,
                tools: tools.map(|t| t.spec), tool_choice: tools.filter(|t| t.answer_now).map(|_| "none") });
        let request = if stream { request } else { request.timeout(wait) };
        // Do not format reqwest errors: keep request details out of chat-facing text.
        let response = tokio::time::timeout(wait, request.send()).await
            .map_err(|_| fail(Failure::Timeout, None, "no response headers in time"))?
            .map_err(|e| if e.is_timeout() { fail(Failure::Timeout, None, "request timed out") }
                else { fail(Failure::Unavailable, None, "model connection failed") })?;
        let status = response.status();
        if status.is_success() { return Ok(response); }
        let code = status.as_u16();
        let body = tokio::time::timeout(Duration::from_secs(5), response.bytes()).await.ok().and_then(Result::ok).unwrap_or_default();
        let message = provider_message(&String::from_utf8_lossy(&body[..body.len().min(8192)]));
        Err(fail(classify(code, &message), Some(code), message))
    }

    /// A background slot for an unsolicited reply, or None when the lane is busy. Take it
    /// before spending any attempt budget.
    pub fn background_slot(&self) -> Option<OwnedSemaphorePermit> {
        self.background.clone().try_acquire_owned().ok()
    }

    pub async fn complete(&self, model: &str, messages: Vec<ChatMsg>, slot: Slot, max_chars: usize) -> Result<String> {
        let wait = matches!(slot, Slot::Memory);
        let _permit = match slot {
            Slot::Memory => self.memory.clone().acquire_owned().await.context("model queue closed")?,
            Slot::Held(permit) => permit,
        };
        let budget = Duration::from_secs(if wait { self.cfg.request_secs } else { self.cfg.small_secs });
        match self.complete_once(model, &messages, budget, max_chars).await {
            Ok(text) => Ok(text),
            Err(primary) => {
                // A configured fallback takes over whenever the primary model cannot answer.
                let Some(fallback) = self.cfg.fallback_model.as_deref() else { return Err(primary) };
                if fallback == model { return Err(primary) };
                eprintln!("{}", serde_json::json!({"event":"model_fallback","from":model,"to":fallback,
                    "kind":failure_of(&primary).map(Failure::code),"error":primary.to_string()}));
                self.complete_once(fallback, &messages, budget, max_chars).await
                    .map_err(|second| fallback_failed(fallback, second, primary))
            }
        }
    }

    async fn complete_once(&self, model: &str, messages: &[ChatMsg], budget: Duration, max_chars: usize) -> Result<String> {
        let response = self.post(model, messages, false, budget, self.cfg.small_effort.as_deref(), None).await?;
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| if e.is_timeout() { fail(Failure::Timeout, None, "response body timed out") }
                else { fail(Failure::Interrupted, None, "model response interrupted") })?;
            if bytes.len()+chunk.len() > 256000 { bail!("model response too large"); }
            bytes.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| fail(Failure::Unavailable, None, "invalid model response"))?;
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let message = provider_message(&serde_json::json!({"error":error}).to_string());
            return Err(fail(classify(0, &message), None, message));
        }
        let finish = value.pointer("/choices/0/finish_reason").and_then(Value::as_str);
        let text = value.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or("");
        if text.trim().is_empty() {
            return Err(if finish == Some("content_filter") { fail(Failure::Filtered, None, "finish_reason=content_filter") }
                else { fail(Failure::Empty, None, format!("finish_reason={}", finish.unwrap_or("none"))) });
        }
        if text.chars().count() > max_chars { bail!("model output exceeds configured bound"); }
        Ok(text.to_string())
    }

    /// One non-streaming review turn: no tools, no fallback, a short bounded
    /// timeout and a tiny output cap. Only a strict verdict object answers;
    /// timeout, transport failure, non-2xx, bad JSON and any other verdict are
    /// errors the caller must fail open on. The state travels as chat messages
    /// only — credentials, file ids and internal URLs must never enter it.
    pub async fn review(&self, state: &Value) -> Result<bool> {
        let wait = Duration::from_secs(self.cfg.request_secs.min(20));
        let messages = vec![
            ChatMsg::new("system", REVIEW_PROMPT),
            ChatMsg::new("user", state.to_string()),
        ];
        let response = self
            .post(
                &self.cfg.llm_model,
                &messages,
                false,
                wait,
                self.cfg.small_effort.as_deref(),
                None,
            )
            .await?;
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                if e.is_timeout() {
                    fail(Failure::Timeout, None, "review body timed out")
                } else {
                    fail(Failure::Interrupted, None, "review response interrupted")
                }
            })?;
            if bytes.len() + chunk.len() > 16384 {
                bail!("review response too large");
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| fail(Failure::Unavailable, None, "invalid review response"))?;
        let text = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let verdict: Value = serde_json::from_str(text)
            .map_err(|_| fail(Failure::Empty, None, "review output is not JSON"))?;
        match verdict.get("verdict").and_then(Value::as_str) {
            Some("approve") => Ok(true),
            Some("reject") => Ok(false),
            _ => Err(fail(Failure::Empty, None, "review verdict missing")),
        }
    }

    /// A watch channel coalesces previews: Telegram edits never delay reading model bytes.
    /// With `tools` on offer the turn may end in tool calls instead of text; the caller runs
    /// them and streams again.
    pub async fn stream(&self, messages: &[ChatMsg], preview: &watch::Sender<String>, chat: i64,
                        tools: Option<Tools<'_>>) -> Result<Turn> {
        let started = Instant::now();
        let _permit = self.interactive.clone().acquire_owned().await.context("model queue closed")?;
        let queue_ms = started.elapsed().as_millis();
        let offered = tools.filter(|_| self.tools_available());
        match self.stream_with_fallback(messages, preview, chat, started, queue_ms, offered).await {
            Err(error) if offered.is_some() && rejects_tools(&error) => {
                // This gateway or model cannot take tools: answer without them from now on
                // instead of failing every reply.
                self.tools_off.store(true, Ordering::Relaxed);
                eprintln!("{}", serde_json::json!({"event":"tools_unsupported","error":error.to_string()}));
                let plain: Vec<ChatMsg> = messages.iter().filter(|m| m.tool_calls.is_empty() && m.tool_call_id.is_none()).cloned().collect();
                self.stream_with_fallback(&plain, preview, chat, started, queue_ms, None).await
            }
            other => other,
        }
    }

    async fn stream_with_fallback(&self, messages: &[ChatMsg], preview: &watch::Sender<String>, chat: i64,
                                  started: Instant, queue_ms: u128, tools: Option<Tools<'_>>) -> Result<Turn> {
        let primary = match self.stream_once(&self.cfg.llm_model, messages, preview, chat, started, queue_ms, tools).await {
            Ok(turn) => return Ok(turn),
            Err(error) => error,
        };
        // A tool rejection is the caller's to handle; switching models would only hide it.
        if tools.is_some() && rejects_tools(&primary) { return Err(primary); }
        // A configured fallback takes over whenever the primary model cannot answer.
        let Some(fallback) = self.cfg.fallback_model.as_deref() else { return Err(primary) };
        if fallback == self.cfg.llm_model { return Err(primary) };
        eprintln!("{}", serde_json::json!({"event":"model_fallback","from":self.cfg.llm_model,"to":fallback,
            "kind":failure_of(&primary).map(Failure::code),"error":primary.to_string()}));
        self.stream_once(fallback, messages, preview, chat, started, queue_ms, tools).await
            .map_err(|second| fallback_failed(fallback, second, primary))
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_once(&self, model: &str, messages: &[ChatMsg], preview: &watch::Sender<String>, chat: i64,
                         started: Instant, queue_ms: u128, tools: Option<Tools<'_>>) -> Result<Turn> {
        let budget = Duration::from_secs(self.cfg.request_secs);
        let response = self.post(model, messages, true, budget, self.cfg.reasoning_effort.as_deref(), tools).await?;
        let mut stream = response.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut full = String::new();
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut complete = false;
        let mut first_token_ms = None;
        let mut last = Instant::now() - Duration::from_secs(1);
        // Idle gap per chunk, plus an absolute ceiling so a trickling stream still ends.
        let ceiling = Instant::now() + budget * 5;
        loop {
            let wait = budget.min(ceiling.saturating_duration_since(Instant::now()));
            let next = match tokio::time::timeout(wait, stream.next()).await {
                Ok(next) => next,
                Err(_) if full.is_empty() => return Err(fail(Failure::Timeout, None, "no model output in time")),
                Err(_) => return Err(fail(Failure::Timeout, None, "model output stalled")),
            };
            let Some(chunk) = next else { break };
            let chunk = chunk.map_err(|_| fail(Failure::Interrupted, None, "model stream interrupted"))?;
            for event in decoder.push(&chunk)? {
                complete |= append_event(&event, &mut full, &mut calls)?;
            }
            if !full.is_empty() && first_token_ms.is_none() { first_token_ms = Some(started.elapsed().as_millis()); }
            if clip_to_reply_limit(&mut full, &mut calls, self.cfg.reply_chars) {
                complete = true;
            }
            if last.elapsed() >= Duration::from_millis(80) && !full.is_empty() {
                preview.send_replace(full.clone());
                last = Instant::now();
            }
            if complete { break; }
        }
        if !complete {
            for event in decoder.finish()? { complete |= append_event(&event,&mut full,&mut calls)?; }
        }
        if !complete { return Err(fail(Failure::Interrupted, None, "model stream ended before completion")); }
        // Some providers skip ids; results must still be matched to their calls.
        calls.retain(|c| !c.name.is_empty());
        for call in calls.iter_mut().filter(|c| c.id.is_empty()) {
            call.id = format!("call_{}", NEXT_CALL.fetch_add(1, Ordering::Relaxed));
        }
        eprintln!("{}",serde_json::json!({"event":"model_stream_complete","chat_id":chat,
            "queue_ms":queue_ms,"first_token_ms":first_token_ms.unwrap_or_else(|| started.elapsed().as_millis()),
            "total_ms":started.elapsed().as_millis(),"output_chars":full.chars().count(),"tool_calls":calls.len()}));
        if !calls.is_empty() { return Ok(Turn::Tools(calls)); }
        if full.trim().is_empty() { return Err(fail(Failure::Empty, None, "stream finished without text")); }
        preview.send_replace(full.clone());
        Ok(Turn::Answer(full))
    }
}

/// The user is told why their request failed; a broken fallback must not mask the cause.
fn fallback_failed(fallback: &str, second: anyhow::Error, primary: anyhow::Error) -> anyhow::Error {
    eprintln!("{}", serde_json::json!({"event":"model_fallback_failed","to":fallback,
        "kind":failure_of(&second).map(Failure::code),"error":second.to_string()}));
    primary
}

/// A client error that names tools or functions: the gateway or model cannot take them.
/// Our own stream-shape errors (Interrupted) are not a verdict on tool support.
fn rejects_tools(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ModelError>().map(|e| {
        let detail = e.detail.to_lowercase();
        e.failure != Failure::Interrupted && matches!(e.status, None | Some(400 | 404 | 422))
            && (detail.contains("tool") || detail.contains("function"))
    }).unwrap_or(false)
}

/// A turn that reaches the reply cap is finished as text: the streamed text is the
/// answer. Tool calls cut off mid-stream would carry incomplete arguments, so they are
/// dropped together with the overrun instead of being run — running them used to throw
/// the already-streamed text away and break assistant/tool pairing in later rounds.
/// Message structure stays valid either way: an answered turn pushes no tool messages.
fn clip_to_reply_limit(full: &mut String, calls: &mut Vec<ToolCall>, reply_chars: usize) -> bool {
    if full.chars().count() < reply_chars {
        return false;
    }
    *full = crate::clip(full, reply_chars.saturating_sub(12));
    full.push_str("\n（已達回覆長度上限）");
    calls.clear();
    true
}

fn append_event(event: &str, out: &mut String, calls: &mut Vec<ToolCall>) -> Result<bool> {
    if event.trim() == "[DONE]" { return Ok(true); }
    let data: Value = serde_json::from_str(event).map_err(|_| fail(Failure::Interrupted, None, "invalid model stream event"))?;
    if let Some(error) = data.get("error").filter(|e| !e.is_null()) {
        let message = provider_message(&serde_json::json!({"error":error}).to_string());
        return Err(fail(classify(0, &message), None, message));
    }
    if let Some(s) = data.pointer("/choices/0/delta/content").and_then(Value::as_str) { out.push_str(s); }
    if let Some(s) = data.pointer("/choices/0/delta/refusal").and_then(Value::as_str) { out.push_str(s); }
    // Tool calls arrive in pieces keyed by index: an id and name first, then argument text.
    for (position, item) in data.pointer("/choices/0/delta/tool_calls").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let index = item.get("index").and_then(Value::as_u64).map(|i| i as usize).unwrap_or(position);
        if index >= 8 { return Err(fail(Failure::Interrupted, None, "too many tool calls in one turn")); }
        if calls.len() <= index { calls.resize_with(index + 1, ToolCall::default); }
        let call = &mut calls[index];
        if let Some(id) = item.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) { call.id = id.to_string(); }
        if let Some(name) = item.pointer("/function/name").and_then(Value::as_str) {
            // Most providers send the name once; some repeat it whole in later pieces.
            if call.name.is_empty() { call.name = name.to_string(); } else if name != call.name { call.name.push_str(name); }
        }
        if let Some(args) = item.pointer("/function/arguments").and_then(Value::as_str) {
            call.arguments.push_str(args);
            if call.arguments.len() > 8192 { return Err(fail(Failure::Interrupted, None, "tool call arguments too large")); }
        }
    }
    let finish = data.pointer("/choices/0/finish_reason").and_then(Value::as_str);
    if finish == Some("content_filter") && out.trim().is_empty() {
        return Err(fail(Failure::Filtered, None, "finish_reason=content_filter"));
    }
    Ok(data.pointer("/choices/0/finish_reason").map(|v| !v.is_null()).unwrap_or(false))
}

/// Decode UTF-8 only after a complete line exists. Handles LF, CRLF and split code points.
#[derive(Default)]
pub struct SseDecoder { pending: Vec<u8>, data: Vec<String>, event_bytes: usize }

impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>> {
        if self.pending.len()+bytes.len() > 262144 { bail!("stream buffer exceeds limit"); }
        self.pending.extend_from_slice(bytes);
        let mut output = Vec::new();
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.pending.drain(..=end).collect();
            line.pop();
            if line.last() == Some(&b'\r') { line.pop(); }
            self.line(&line, &mut output)?;
        }
        Ok(output)
    }
    fn line(&mut self, bytes: &[u8], output: &mut Vec<String>) -> Result<()> {
        let line = std::str::from_utf8(bytes).context("invalid UTF-8 in model stream")?;
        if line.is_empty() {
            if !self.data.is_empty() { output.push(self.data.join("\n")); self.data.clear(); }
            self.event_bytes = 0;
        } else if let Some(value) = line.strip_prefix("data:") {
            self.event_bytes += value.len();
            if self.event_bytes > 262144 { bail!("stream event exceeds limit"); }
            self.data.push(value.strip_prefix(' ').unwrap_or(value).to_string());
        }
        Ok(())
    }
    pub fn finish(&mut self) -> Result<Vec<String>> {
        let mut output = Vec::new();
        if !self.pending.is_empty() {
            let mut tail = std::mem::take(&mut self.pending);
            if tail.last() == Some(&b'\r') { tail.pop(); }
            self.line(&tail,&mut output)?;
        }
        self.line(&[],&mut output)?;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> ChatMsg { ChatMsg::new("user", "hi") }

    #[test]
    fn an_absent_effort_is_left_out_of_the_request_body() {
        // Gateways that do not know reasoning_effort reject the whole request, so the field
        // must disappear entirely rather than be sent as null.
        let body = serde_json::to_value(Request { model: "m", messages: &[message()], stream: false, reasoning_effort: None, tools: None, tool_choice: None }).unwrap();
        assert!(!body.as_object().unwrap().contains_key("reasoning_effort"), "unset effort must be omitted: {body}");
        assert!(!body.as_object().unwrap().contains_key("tools"), "no tools unless offered: {body}");

        let body = serde_json::to_value(Request { model: "m", messages: &[message()], stream: false, reasoning_effort: Some("minimal"), tools: None, tool_choice: None }).unwrap();
        assert_eq!(body["reasoning_effort"], "minimal");
    }

    #[test]
    fn tool_calls_are_assembled_from_streamed_pieces() {
        let events = [
            r#"{"choices":[{"delta":{"role":"assistant","content":null,"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"web_search","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"query\":\"台北"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":" 天氣\"}"}},{"index":1,"id":"call_b","function":{"name":"read_webpage","arguments":"{\"url\":\"https://a.example/\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ];
        let (mut text, mut calls) = (String::new(), Vec::new());
        let mut done = false;
        for e in events { done |= append_event(e, &mut text, &mut calls).unwrap(); }
        assert!(done && text.is_empty());
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].id.as_str(), calls[0].name.as_str(), calls[0].arguments.as_str()), ("call_a", "web_search", r#"{"query":"台北 天氣"}"#));
        assert_eq!(calls[1].name, "read_webpage");
        // A provider that repeats the whole name in every piece must not double it.
        let mut again = Vec::new();
        for _ in 0..2 { append_event(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"web_search"}}]}}]}"#, &mut text, &mut again).unwrap(); }
        assert_eq!(again[0].name, "web_search");
    }

    #[test]
    fn only_tool_complaints_count_as_a_tool_rejection() {
        assert!(rejects_tools(&fail(Failure::Config, Some(400), "tools is not supported with this model")));
        assert!(rejects_tools(&fail(Failure::Config, None, "[invalid_request] function calling is unavailable")));
        assert!(!rejects_tools(&fail(Failure::Busy, Some(429), "rate limit on tool usage")));
        assert!(!rejects_tools(&fail(Failure::Config, Some(401), "invalid api key")));
        assert!(!rejects_tools(&fail(Failure::Interrupted, None, "too many tool calls in one turn")));
    }

    #[test]
    fn hitting_the_reply_cap_keeps_the_text_and_drops_half_finished_calls() {
        let mut full = "x".repeat(60);
        let mut calls = vec![ToolCall {
            id: "call_1".into(),
            name: "web_search".into(),
            arguments: "{\"query\":\"台".into(),
        }];
        assert!(
            clip_to_reply_limit(&mut full, &mut calls, 50),
            "the cap trips"
        );
        assert!(full.starts_with('x') && full.ends_with("（已達回覆長度上限）"));
        assert!(
            calls.is_empty(),
            "a call cut off mid-stream must not run; the text is the reply"
        );
        // Under the cap nothing changes: a normal tool turn keeps its calls.
        let mut full = "short".to_string();
        let mut calls = vec![ToolCall::default()];
        assert!(!clip_to_reply_limit(&mut full, &mut calls, 50));
        assert_eq!(full, "short");
        assert_eq!(calls.len(), 1);
    }
}
