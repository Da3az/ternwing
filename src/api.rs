//! OpenAI-compatible chat-completions client with SSE streaming.
//!
//! Guarantees: connect timeout, idle-read timeout, retries with backoff before the first
//! byte, and cancellation at every await point.

use std::time::Duration;

use serde_json::{Value, json};

use crate::cancel::Cancel;
use crate::config::Config;
use crate::message::{FunctionCall, Message, Role, ToolCall};

#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

pub enum Delta<'a> {
    Text(&'a str),
    Reasoning(&'a str),
}

pub struct Completion {
    pub message: Message,
    pub usage: Option<Usage>,
    pub finish_reason: Option<String>,
}

#[derive(Debug)]
pub enum ApiError {
    Cancelled,
    Timeout(String),
    Http(u16, String),
    Network(String),
    Protocol(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Cancelled => write!(f, "cancelled"),
            ApiError::Timeout(s) => write!(f, "timeout: {s}"),
            ApiError::Http(code, body) => write!(f, "HTTP {code}: {body}"),
            ApiError::Network(s) => write!(f, "network error: {s}"),
            ApiError::Protocol(s) => write!(f, "bad response: {s}"),
        }
    }
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    url: String,
    key: Option<String>,
    model: String,
    max_tokens_field: String,
    max_output_tokens: u64,
    temperature: Option<f32>,
    idle_timeout: Duration,
}

impl Client {
    pub fn new(cfg: &Config) -> Result<Client, String> {
        // reqwest is built without a default crypto provider; install ring once.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent(concat!("tern/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        Ok(Client {
            http,
            url: format!("{}/chat/completions", cfg.base_url),
            key: cfg.api_key.clone(),
            model: cfg.model.clone(),
            max_tokens_field: cfg.max_tokens_field.clone(),
            max_output_tokens: cfg.max_output_tokens,
            temperature: cfg.temperature,
            idle_timeout: Duration::from_secs(cfg.idle_timeout_secs.max(5)),
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
    }

    fn body(&self, messages: &[Message], tools: &[Value]) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        body[self.max_tokens_field.as_str()] = json!(self.max_output_tokens);
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        body
    }

    /// Streams one completion. `on_delta` receives text/reasoning fragments as they arrive.
    pub async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        cancel: &Cancel,
        on_delta: &mut (dyn FnMut(Delta<'_>) + Send),
    ) -> Result<Completion, ApiError> {
        let body = serde_json::to_vec(&self.body(messages, tools))
            .map_err(|e| ApiError::Protocol(e.to_string()))?;
        let mut response = self.send_with_retry(body, cancel).await?;
        let mut acc = Accumulator::default();
        let mut buf: Vec<u8> = Vec::new();

        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(ApiError::Cancelled),
                r = tokio::time::timeout(self.idle_timeout, response.chunk()) => match r {
                    Err(_) => return Err(ApiError::Timeout(format!(
                        "no data for {}s", self.idle_timeout.as_secs()))),
                    Ok(Err(e)) => return Err(ApiError::Network(e.to_string())),
                    Ok(Ok(c)) => c,
                },
            };
            let Some(bytes) = chunk else { break };
            buf.extend_from_slice(&bytes);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    return acc.finish();
                }
                acc.feed(data, on_delta)?;
            }
        }
        acc.finish()
    }

    async fn send_with_retry(
        &self,
        body: Vec<u8>,
        cancel: &Cancel,
    ) -> Result<reqwest::Response, ApiError> {
        const ATTEMPTS: u32 = 5;
        let mut last_err = ApiError::Network("no attempt made".into());
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                let wait = match &last_err {
                    ApiError::Http(429, _) => Duration::from_secs(2u64.pow(attempt + 1)),
                    _ => Duration::from_secs(2u64.pow(attempt)),
                };
                tokio::select! {
                    _ = cancel.cancelled() => return Err(ApiError::Cancelled),
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            let mut req = self
                .http
                .post(&self.url)
                .header("content-type", "application/json")
                .body(body.clone());
            if let Some(key) = &self.key {
                req = req.bearer_auth(key);
            }
            let sent = tokio::select! {
                _ = cancel.cancelled() => return Err(ApiError::Cancelled),
                r = tokio::time::timeout(self.idle_timeout, req.send()) => r,
            };
            match sent {
                Err(_) => last_err = ApiError::Timeout("waiting for response headers".into()),
                Ok(Err(e)) => last_err = ApiError::Network(e.to_string()),
                Ok(Ok(resp)) => {
                    let status = resp.status().as_u16();
                    if (200..300).contains(&status) {
                        return Ok(resp);
                    }
                    let text = resp.text().await.unwrap_or_default();
                    let text = crate::util::head_chars(&text, 2_000).to_string();
                    let err = ApiError::Http(status, text);
                    if status == 429 || status >= 500 {
                        last_err = err;
                    } else {
                        return Err(err);
                    }
                }
            }
        }
        Err(last_err)
    }
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct Accumulator {
    content: String,
    reasoning: String,
    calls: Vec<PartialCall>,
    usage: Option<Usage>,
    finish_reason: Option<String>,
}

impl Accumulator {
    fn feed(
        &mut self,
        data: &str,
        on_delta: &mut (dyn FnMut(Delta<'_>) + Send),
    ) -> Result<(), ApiError> {
        let v: Value = serde_json::from_str(data).map_err(|e| {
            ApiError::Protocol(format!("{e}: {}", crate::util::head_chars(data, 200)))
        })?;
        if let Some(err) = v.get("error") {
            return Err(ApiError::Protocol(err.to_string()));
        }
        if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
            self.usage = Some(Usage {
                prompt_tokens: u["prompt_tokens"].as_u64().unwrap_or(0),
                completion_tokens: u["completion_tokens"].as_u64().unwrap_or(0),
            });
        }
        let Some(choice) = v["choices"].get(0) else {
            return Ok(());
        };
        if let Some(r) = choice["finish_reason"].as_str() {
            self.finish_reason = Some(r.to_string());
        }
        let delta = &choice["delta"];
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            self.content.push_str(t);
            on_delta(Delta::Text(t));
        }
        // DeepSeek uses `reasoning_content`, OpenRouter uses `reasoning`.
        let reasoning = delta["reasoning_content"]
            .as_str()
            .or_else(|| delta["reasoning"].as_str());
        if let Some(t) = reasoning.filter(|t| !t.is_empty()) {
            self.reasoning.push_str(t);
            on_delta(Delta::Reasoning(t));
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for (pos, c) in calls.iter().enumerate() {
                let idx = c["index"].as_u64().map_or(pos, |i| i as usize);
                while self.calls.len() <= idx {
                    self.calls.push(PartialCall::default());
                }
                let slot = &mut self.calls[idx];
                if let Some(id) = c["id"].as_str() {
                    slot.id.push_str(id);
                }
                if let Some(n) = c["function"]["name"].as_str() {
                    slot.name.push_str(n);
                }
                if let Some(a) = c["function"]["arguments"].as_str() {
                    slot.arguments.push_str(a);
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Completion, ApiError> {
        let tool_calls: Vec<ToolCall> = self
            .calls
            .into_iter()
            .filter(|c| !c.name.is_empty())
            .enumerate()
            .map(|(i, c)| ToolCall {
                id: if c.id.is_empty() {
                    format!("call_{i}")
                } else {
                    c.id
                },
                kind: "function".into(),
                function: FunctionCall {
                    name: c.name,
                    arguments: if c.arguments.trim().is_empty() {
                        "{}".into()
                    } else {
                        c.arguments
                    },
                },
            })
            .collect();
        if self.content.is_empty() && tool_calls.is_empty() && self.finish_reason.is_none() {
            return Err(ApiError::Protocol(
                "stream ended without any content".into(),
            ));
        }
        Ok(Completion {
            message: Message {
                role: Role::Assistant,
                content: if self.content.is_empty() && !tool_calls.is_empty() {
                    None
                } else {
                    Some(self.content)
                },
                tool_calls,
                tool_call_id: None,
                reasoning_content: if self.reasoning.is_empty() {
                    None
                } else {
                    Some(self.reasoning)
                },
            },
            usage: self.usage,
            finish_reason: self.finish_reason,
        })
    }
}
