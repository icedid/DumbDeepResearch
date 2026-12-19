use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::warn;

const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
const OLLAMA_TAGS_TIMEOUT_MS: u64 = 4000;
const DEFAULT_OLLAMA_GENERATE_TIMEOUT_SECS: u64 = 90;
const DEFAULT_KEEP_ALIVE: &str = "10m";

#[derive(Serialize)]
struct OllamaGenerateRequest<'a> {
    model: &'a str,
    prompt: &'a str,
    stream: bool,
    format: &'a str,
    keep_alive: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    think: Option<bool>,
    options: OllamaGenerateOptions,
}

#[derive(Serialize)]
struct OllamaGenerateOptions {
    temperature: f32,
    num_predict: i32,
}

#[derive(Deserialize)]
struct OllamaGenerateResponse {
    response: String,
    #[serde(default)]
    done_reason: Option<String>,
}

#[derive(Deserialize)]
struct OllamaTagsResponse {
    models: Vec<OllamaModelInfo>,
}

#[derive(Deserialize)]
struct OllamaModelInfo {
    name: String,
}

/// Successful JSON response envelope produced by Ollama `/api/generate`.
#[derive(Debug, Clone)]
pub struct OllamaJsonOutput {
    pub model: String,
    pub value: serde_json::Value,
    pub elapsed_ms: u128,
}

/// Shared, concurrency-guarded client for local Ollama JSON generation.
#[derive(Clone)]
pub struct OllamaClient {
    http: reqwest::Client,
    base_url: String,
    model_override: Option<String>,
    semaphore: Arc<Semaphore>,
}

impl OllamaClient {
    /// Builds an `OllamaClient` targeting `base_url` with an optional model override.
    pub fn new(base_url: impl Into<String>, model_override: Option<String>) -> Self {
        let timeout_secs = std::env::var("DDR_OLLAMA_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&s| s >= 5)
            .unwrap_or(DEFAULT_OLLAMA_GENERATE_TIMEOUT_SECS);
        let concurrency = std::env::var("DDR_OLLAMA_CONCURRENCY")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 8);

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            http,
            base_url: base_url.into().trim().trim_end_matches('/').to_string(),
            model_override: model_override
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty()),
            semaphore: Arc::new(Semaphore::new(concurrency)),
        }
    }

    /// Builds an `OllamaClient` from `DDR_OLLAMA_URL` and `DDR_OLLAMA_MODEL`.
    pub fn from_env() -> Self {
        let base_url =
            std::env::var("DDR_OLLAMA_URL").unwrap_or_else(|_| DEFAULT_OLLAMA_URL.to_string());
        let model_override = std::env::var("DDR_OLLAMA_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self::new(base_url, model_override)
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn is_configured(&self) -> bool {
        !self.base_url.is_empty()
    }

    /// Resolves the model name from explicit config, `DDR_OLLAMA_MODEL`, or `/api/tags`.
    pub async fn resolve_model(&self) -> Option<String> {
        if let Some(explicit) = &self.model_override {
            return Some(explicit.clone());
        }
        if let Ok(explicit) = std::env::var("DDR_OLLAMA_MODEL") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if self.base_url.is_empty() {
            return None;
        }

        let resp = self
            .http
            .get(format!("{}/api/tags", self.base_url))
            .timeout(Duration::from_millis(OLLAMA_TAGS_TIMEOUT_MS))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }

        let tags = resp.json::<OllamaTagsResponse>().await.ok()?;
        for prefix in ["qwen3", "qwen2.5", "llama3", "mistral", "gemma"] {
            if let Some(found) = tags
                .models
                .iter()
                .find(|m| m.name.contains(prefix) && !m.name.contains("coder"))
            {
                return Some(found.name.clone());
            }
            if let Some(found) = tags.models.iter().find(|m| m.name.contains(prefix)) {
                return Some(found.name.clone());
            }
        }
        tags.models.first().map(|m| m.name.clone())
    }

    /// Executes a structured JSON `/api/generate` request against Ollama, serializing GPU access
    /// and retrying once without `think` if a model rejects the `think` parameter.
    pub async fn generate_json(
        &self,
        prompt: &str,
        temperature: f32,
        num_predict: i32,
        task_label: &str,
    ) -> Result<OllamaJsonOutput, String> {
        if !self.is_configured() {
            return Err("Ollama URL is empty".to_string());
        }

        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| "Ollama semaphore closed".to_string())?;

        let Some(model) = self.resolve_model().await else {
            return Err(format!(
                "Ollama unreachable at {} or no models installed",
                self.base_url
            ));
        };

        let think_flag = is_thinking_model(&model).then_some(false);
        let url = format!("{}/api/generate", self.base_url);
        let started = Instant::now();

        let body = OllamaGenerateRequest {
            model: &model,
            prompt,
            stream: false,
            format: "json",
            keep_alive: DEFAULT_KEEP_ALIVE,
            think: think_flag,
            options: OllamaGenerateOptions {
                temperature,
                num_predict,
            },
        };

        let mut resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|err| format!("{task_label} request to {model} failed: {err}"))?;

        // Non-thinking models may reject `think`; retry once without the field.
        if resp.status() == reqwest::StatusCode::BAD_REQUEST && think_flag.is_some() {
            let retry_body = OllamaGenerateRequest {
                model: &model,
                prompt,
                stream: false,
                format: "json",
                keep_alive: DEFAULT_KEEP_ALIVE,
                think: None,
                options: OllamaGenerateOptions {
                    temperature,
                    num_predict,
                },
            };
            resp = self
                .http
                .post(&url)
                .json(&retry_body)
                .send()
                .await
                .map_err(|err| format!("{task_label} retry to {model} failed: {err}"))?;
        }

        if !resp.status().is_success() {
            return Err(format!(
                "{task_label} on {model} returned HTTP {}",
                resp.status()
            ));
        }

        let gen_resp = resp
            .json::<OllamaGenerateResponse>()
            .await
            .map_err(|err| format!("{task_label} failed to decode Ollama envelope: {err}"))?;

        if gen_resp.done_reason.as_deref() == Some("length") {
            warn!(
                %model,
                task = task_label,
                num_predict,
                "Ollama response hit num_predict length limit; output may be truncated"
            );
        }

        let value = parse_json_object(&gen_resp.response).ok_or_else(|| {
            format!(
                "{task_label} on {model} returned non-schema JSON (done_reason={:?})",
                gen_resp.done_reason
            )
        })?;

        Ok(OllamaJsonOutput {
            model,
            value,
            elapsed_ms: started.elapsed().as_millis(),
        })
    }
}

/// Returns `true` for reasoning/thinking model families that support `think: false`.
pub fn is_thinking_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("qwen3") || lower.contains("deepseek-r1") || lower.contains("qwq")
}

/// Parses a JSON object directly or from inside surrounding prose / Markdown fences.
pub fn parse_json_object(raw: &str) -> Option<serde_json::Value> {
    if let Ok(parsed @ serde_json::Value::Object(_)) = serde_json::from_str::<serde_json::Value>(raw)
    {
        return Some(parsed);
    }
    let trimmed = raw.trim();
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(&trimmed[start..=end]).ok()? {
        parsed @ serde_json::Value::Object(_) => Some(parsed),
        _ => None,
    }
}

/// Extracts a trimmed string field from a JSON object, returning empty string if absent/non-string.
pub fn json_str(obj: &serde_json::Value, key: &str) -> String {
    obj.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

/// Extracts an `f32` field from a JSON number or numeric string, falling back to `default`.
pub fn json_f32(obj: &serde_json::Value, key: &str, default: f32) -> f32 {
    let Some(val) = obj.get(key) else {
        return default;
    };
    if let Some(n) = val.as_f64() {
        return n as f32;
    }
    if let Some(s) = val.as_str() {
        if let Ok(n) = s.trim().parse::<f32>() {
            return n;
        }
    }
    default
}

/// Extracts a `usize` field from a JSON integer or numeric string, falling back to `default`.
pub fn json_usize(obj: &serde_json::Value, key: &str, default: usize) -> usize {
    let Some(val) = obj.get(key) else {
        return default;
    };
    if let Some(n) = val.as_u64() {
        return n as usize;
    }
    if let Some(s) = val.as_str() {
        if let Ok(n) = s.trim().parse::<usize>() {
            return n;
        }
    }
    default
}
