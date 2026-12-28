//! LLM providers behind one trait. Keys are read at call time from the
//! environment / OS keychain (see `secrets`), never from the repo.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{secrets, Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: String, // "user" | "assistant"
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ChatResponse {
    pub text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model: String,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Stable id: "anthropic", "gemini", "openai", "ollama", "simulated".
    fn id(&self) -> &'static str;
    fn model(&self) -> &str;
    /// Whether the provider can be called right now (key present / local).
    fn available(&self) -> bool;
    async fn complete(&self, req: &ChatRequest) -> Result<ChatResponse>;
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .expect("http client")
}

fn key(id: &str) -> Result<String> {
    secrets::api_key(id).ok_or_else(|| {
        Error::Provider(format!(
            "no API key for {id}: export {} in the environment",
            secrets::env_var_for(id).unwrap_or("?")
        ))
    })
}

fn u(v: &Value, ptr: &str) -> u64 {
    v.pointer(ptr).and_then(Value::as_u64).unwrap_or(0)
}

// ---------------------------------------------------------------- Anthropic
pub struct Anthropic {
    pub model: String,
}

#[async_trait]
impl LlmProvider for Anthropic {
    fn id(&self) -> &'static str {
        "anthropic"
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn available(&self) -> bool {
        secrets::api_key("anthropic").is_some()
    }
    async fn complete(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let body = json!({
            "model": self.model,
            "max_tokens": req.max_tokens,
            "system": req.system,
            "messages": req.messages,
        });
        let v: Value = http()
            .post("https://api.anthropic.com/v1/messages")
            .header("x-api-key", key("anthropic")?)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let text = v["content"]
            .as_array()
            .map(|a| a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join(""))
            .unwrap_or_default();
        Ok(ChatResponse {
            text,
            input_tokens: u(&v, "/usage/input_tokens"),
            output_tokens: u(&v, "/usage/output_tokens"),
            model: self.model.clone(),
        })
    }
}

// ------------------------------------------------------------------- OpenAI
pub struct OpenAi {
    pub model: String,
}

#[async_trait]
impl LlmProvider for OpenAi {
    fn id(&self) -> &'static str {
        "openai"
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn available(&self) -> bool {
        secrets::api_key("openai").is_some()
    }
    async fn complete(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let mut msgs = vec![json!({"role": "system", "content": req.system})];
        msgs.extend(req.messages.iter().map(|m| json!({"role": m.role, "content": m.content})));
        let v: Value = http()
            .post("https://api.openai.com/v1/chat/completions")
            .bearer_auth(key("openai")?)
            .json(&json!({"model": self.model, "messages": msgs, "max_completion_tokens": req.max_tokens}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(ChatResponse {
            text: v.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or("").to_string(),
            input_tokens: u(&v, "/usage/prompt_tokens"),
            output_tokens: u(&v, "/usage/completion_tokens"),
            model: self.model.clone(),
        })
    }
}

// ------------------------------------------------------------------- Gemini
pub struct Gemini {
    pub model: String,
}

#[async_trait]
impl LlmProvider for Gemini {
    fn id(&self) -> &'static str {
        "gemini"
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn available(&self) -> bool {
        secrets::api_key("gemini").is_some()
    }
    async fn complete(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let contents: Vec<Value> = req
            .messages
            .iter()
            .map(|m| {
                let role = if m.role == "assistant" { "model" } else { "user" };
                json!({"role": role, "parts": [{"text": m.content}]})
            })
            .collect();
        let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent", self.model);
        let v: Value = http()
            .post(url)
            .header("x-goog-api-key", key("gemini")?)
            .json(&json!({
                "systemInstruction": {"parts": [{"text": req.system}]},
                "contents": contents,
                "generationConfig": {"maxOutputTokens": req.max_tokens}
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let text = v
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(""))
            .unwrap_or_default();
        Ok(ChatResponse {
            text,
            input_tokens: u(&v, "/usageMetadata/promptTokenCount"),
            output_tokens: u(&v, "/usageMetadata/candidatesTokenCount"),
            model: self.model.clone(),
        })
    }
}

// ------------------------------------------------------------------- Ollama
pub struct Ollama {
    pub model: String,
    pub host: String,
}

impl Ollama {
    pub fn from_env(model: &str) -> Self {
        Self {
            model: model.to_string(),
            host: std::env::var("OLLAMA_HOST").unwrap_or_else(|_| "http://127.0.0.1:11434".into()),
        }
    }
}

#[async_trait]
impl LlmProvider for Ollama {
    fn id(&self) -> &'static str {
        "ollama"
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn available(&self) -> bool {
        true // local; failure surfaces as a connection error on call
    }
    async fn complete(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let mut msgs = vec![json!({"role": "system", "content": req.system})];
        msgs.extend(req.messages.iter().map(|m| json!({"role": m.role, "content": m.content})));
        let v: Value = http()
            .post(format!("{}/api/chat", self.host.trim_end_matches('/')))
            .json(&json!({"model": self.model, "messages": msgs, "stream": false}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(ChatResponse {
            text: v.pointer("/message/content").and_then(Value::as_str).unwrap_or("").to_string(),
            input_tokens: u(&v, "/prompt_eval_count"),
            output_tokens: u(&v, "/eval_count"),
            model: self.model.clone(),
        })
    }
}

// ---------------------------------------------------------------- Simulated
/// Deterministic offline provider: works with no keys and no network.
pub struct Simulated;

#[async_trait]
impl LlmProvider for Simulated {
    fn id(&self) -> &'static str {
        "simulated"
    }
    fn model(&self) -> &str {
        "simulated"
    }
    fn available(&self) -> bool {
        true
    }
    async fn complete(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let last = req.messages.last().map(|m| m.content.as_str()).unwrap_or("");
        let text = format!(
            "[simulated] Plan for: {last}\n1. Load matching playbook\n2. Call workspace tools\n3. Save results to Project Library"
        );
        Ok(ChatResponse {
            input_tokens: super::budget::estimate_tokens(&req.system) + super::budget::estimate_tokens(last),
            output_tokens: super::budget::estimate_tokens(&text),
            text,
            model: "simulated".into(),
        })
    }
}
