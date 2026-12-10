//! Model backend adapters (Anthropic with explicit cache breakpoints,
//! OpenAI-compatible with byte-stable prefix, and deterministic MockClient).

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};

use fe_ctx::ContextSections;
use reqwest::Client;
use serde_json::{json, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("API error ({status}): {body}")]
    Api { status: u16, body: String },
    #[error("unexpected response shape: {0}")]
    MalformedResponse(String),
    #[error("mock script exhausted after {0} calls")]
    MockExhausted(usize),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmReply {
    pub text: String,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait LlmClient: Send + Sync {
    fn complete<'a>(&'a self, sections: &'a ContextSections) -> BoxFuture<'a, Result<LlmReply, LlmError>>;
}

/// Anthropic Messages API adapter with two explicit `cache_control` breakpoints:
/// one at the end of Section ① (`prefix`) and one at the end of Section ② (`checkpoint`).
pub struct AnthropicClient {
    http: Client,
    api_key: String,
    model: String,
    base_url: String,
    max_tokens: u32,
}

impl AnthropicClient {
    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            http: Client::new(),
            api_key: api_key.into(),
            model: model.into(),
            base_url: "https://api.anthropic.com".to_string(),
            max_tokens: 1024,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn build_request_json(&self, sections: &ContextSections) -> Value {
        let user_content = if sections.events.is_empty() {
            "START".to_string()
        } else {
            sections.events.join("\n")
        };

        json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "system": [
                {
                    "type": "text",
                    "text": sections.prefix,
                    "cache_control": { "type": "ephemeral" }
                },
                {
                    "type": "text",
                    "text": sections.checkpoint,
                    "cache_control": { "type": "ephemeral" }
                }
            ],
            "messages": [
                {
                    "role": "user",
                    "content": user_content
                }
            ]
        })
    }
}

impl LlmClient for AnthropicClient {
    fn complete<'a>(&'a self, sections: &'a ContextSections) -> BoxFuture<'a, Result<LlmReply, LlmError>> {
        Box::pin(async move {
            let url = format!("{}/v1/messages", self.base_url);
            let body = self.build_request_json(sections);
            let resp = self
                .http
                .post(&url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
                .header("anthropic-beta", "prompt-caching-2024-07-31")
                .json(&body)
                .send()
                .await?;

            let status = resp.status();
            let text_body = resp.text().await?;
            if !status.is_success() {
                return Err(LlmError::Api {
                    status: status.as_u16(),
                    body: text_body,
                });
            }

            let v: Value = serde_json::from_str(&text_body)
                .map_err(|e| LlmError::MalformedResponse(e.to_string()))?;
            let reply_text = v["content"]
                .as_array()
                .and_then(|arr| arr.iter().find_map(|item| item["text"].as_str()))
                .ok_or_else(|| LlmError::MalformedResponse("missing content[0].text".into()))?
                .to_string();

            let input_tokens = v["usage"]["input_tokens"].as_u64().unwrap_or(0);
            let cached_tokens = v["usage"]["cache_read_input_tokens"].as_u64().unwrap_or(0);
            let output_tokens = v["usage"]["output_tokens"].as_u64().unwrap_or(0);

            Ok(LlmReply {
                text: reply_text,
                input_tokens,
                cached_tokens,
                output_tokens,
            })
        })
    }
}

/// OpenAI-compatible Chat Completions adapter keeping the system prefix byte-identical
/// to maximize automatic prefix caching.
pub struct OpenAiClient {
    http: Client,
    api_key: String,
    model: String,
    base_url: String,
    max_tokens: u32,
}

impl OpenAiClient {
    pub fn new(
        api_key: impl Into<String>,
        model: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            http: Client::new(),
            api_key: api_key.into(),
            model: model.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            max_tokens: 1024,
        }
    }

    pub fn build_request_json(&self, sections: &ContextSections) -> Value {
        let mut user_content = sections.checkpoint.clone();
        if !sections.events.is_empty() {
            user_content.push('\n');
            user_content.push_str(&sections.events.join("\n"));
        }

        json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "temperature": 0,
            "messages": [
                {
                    "role": "system",
                    "content": sections.prefix
                },
                {
                    "role": "user",
                    "content": user_content
                }
            ]
        })
    }
}

impl LlmClient for OpenAiClient {
    fn complete<'a>(&'a self, sections: &'a ContextSections) -> BoxFuture<'a, Result<LlmReply, LlmError>> {
        Box::pin(async move {
            let url = format!("{}/chat/completions", self.base_url);
            let body = self.build_request_json(sections);
            let resp = self
                .http
                .post(&url)
                .bearer_auth(&self.api_key)
                .json(&body)
                .send()
                .await?;

            let status = resp.status();
            let text_body = resp.text().await?;
            if !status.is_success() {
                return Err(LlmError::Api {
                    status: status.as_u16(),
                    body: text_body,
                });
            }

            let v: Value = serde_json::from_str(&text_body)
                .map_err(|e| LlmError::MalformedResponse(e.to_string()))?;
            let reply_text = v["choices"][0]["message"]["content"]
                .as_str()
                .ok_or_else(|| {
                    LlmError::MalformedResponse("missing choices[0].message.content".into())
                })?
                .to_string();

            let input_tokens = v["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
            let cached_tokens = v["usage"]["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0);
            let output_tokens = v["usage"]["completion_tokens"].as_u64().unwrap_or(0);

            Ok(LlmReply {
                text: reply_text,
                input_tokens,
                cached_tokens,
                output_tokens,
            })
        })
    }
}

/// Deterministic script-driven LLM mock for offline integration & recovery tests.
pub struct MockClient {
    replies: Vec<String>,
    cursor: AtomicUsize,
}

impl MockClient {
    pub fn from_replies(replies: Vec<String>) -> Self {
        Self {
            replies,
            cursor: AtomicUsize::new(0),
        }
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, LlmError> {
        let content = std::fs::read_to_string(path)?;
        let has_delim = content.lines().any(|l| l.trim() == "===");
        let replies = if has_delim {
            let mut blocks = Vec::new();
            let mut cur = Vec::new();
            for line in content.lines() {
                if line.trim() == "===" {
                    let block = cur.join("\n").trim().to_string();
                    if !block.is_empty() {
                        blocks.push(block);
                    }
                    cur.clear();
                } else if !line.trim_start().starts_with('#') {
                    cur.push(line.trim_end());
                }
            }
            let tail = cur.join("\n").trim().to_string();
            if !tail.is_empty() {
                blocks.push(tail);
            }
            blocks
        } else {
            content
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(ToString::to_string)
                .collect()
        };
        Ok(Self::from_replies(replies))
    }

    /// Advance cursor to skip turns already recorded in WAL after crash recovery.
    pub fn skip_completed_turns(&self, completed_count: usize) {
        self.cursor.store(completed_count, Ordering::SeqCst);
    }

    pub fn calls_made(&self) -> usize {
        self.cursor.load(Ordering::SeqCst)
    }
}

impl LlmClient for MockClient {
    fn complete<'a>(&'a self, sections: &'a ContextSections) -> BoxFuture<'a, Result<LlmReply, LlmError>> {
        Box::pin(async move {
            let idx = self.cursor.fetch_add(1, Ordering::SeqCst);
            let Some(text) = self.replies.get(idx) else {
                return Err(LlmError::MockExhausted(idx));
            };
            let input_tokens = sections.estimated_tokens() as u64;
            let cached_tokens = (sections.prefix.len() + sections.checkpoint.len()).div_ceil(4) as u64;
            let output_tokens = text.len().div_ceil(4) as u64;
            Ok(LlmReply {
                text: text.clone(),
                input_tokens,
                cached_tokens,
                output_tokens,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fe_ctx::{default_system_prefix, ContextManager};

    #[tokio::test]
    async fn anthropic_payload_has_two_cache_breakpoints() {
        let client = AnthropicClient::new("test-key", "claude-sonnet-4-5");
        let mut ctx = ContextManager::new(default_system_prefix(), "test");
        ctx.append_event("A:1:exec R0 ls".to_string());
        let sections = ctx.render_sections();
        let payload = client.build_request_json(&sections);

        let sys = payload["system"].as_array().unwrap();
        assert_eq!(sys.len(), 2);
        assert_eq!(sys[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(sys[1]["cache_control"]["type"], "ephemeral");
        assert_eq!(sys[0]["text"], sections.prefix);
        assert_eq!(sys[1]["text"], sections.checkpoint);
    }

    #[tokio::test]
    async fn openai_payload_keeps_system_prefix_byte_identical() {
        let client = OpenAiClient::new("k", "gpt-4o", "https://api.openai.com/v1");
        let mut ctx = ContextManager::new(default_system_prefix(), "test");
        let p1 = client.build_request_json(&ctx.render_sections());
        ctx.append_event("A:1:exec R0 uname -a".to_string());
        let p2 = client.build_request_json(&ctx.render_sections());

        assert_eq!(p1["messages"][0]["content"], p2["messages"][0]["content"]);
    }

    #[tokio::test]
    async fn mock_client_returns_sequentially() {
        let mock = MockClient::from_replies(vec![
            "exec R0 ls /tmp".into(),
            "done all good".into(),
        ]);
        let ctx = ContextManager::new(default_system_prefix(), "test");
        let sec = ctx.render_sections();

        let r1 = mock.complete(&sec).await.unwrap();
        assert_eq!(r1.text, "exec R0 ls /tmp");
        let r2 = mock.complete(&sec).await.unwrap();
        assert_eq!(r2.text, "done all good");
        assert!(matches!(mock.complete(&sec).await, Err(LlmError::MockExhausted(2))));
    }

    #[tokio::test]
    async fn mock_client_parses_multiline_delimited_script() {
        let dir = std::env::temp_dir().join("fe_llm_mock_multiline.txt");
        std::fs::write(
            &dir,
            "# header comment\nB:max=4,t=10s\n1 ls /tmp\nR\n===\ndone batch finished\n",
        )
        .unwrap();
        let mock = MockClient::from_file(&dir).unwrap();
        let _ = std::fs::remove_file(&dir);

        let ctx = ContextManager::new(default_system_prefix(), "test");
        let sec = ctx.render_sections();
        let r1 = mock.complete(&sec).await.unwrap();
        assert!(r1.text.starts_with("B:max=4,t=10s"));
        assert!(r1.text.ends_with("\nR"));
        let r2 = mock.complete(&sec).await.unwrap();
        assert_eq!(r2.text, "done batch finished");
    }
}
