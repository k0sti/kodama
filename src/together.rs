use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::budget::{
    Budget, BudgetExceeded, BudgetSnapshot, Hold, LOCAL_PREFIX, ModelPricing, Usage,
};

pub const DEFAULT_MODEL: &str = "deepseek-ai/DeepSeek-V4.1-Flash";
pub const DEFAULT_BASE_URL: &str = "https://api.together.xyz/v1";
/// Where `local/MODEL` names go, unless `KODAMA_LOCAL_URL` says otherwise.
pub const DEFAULT_LOCAL_URL: &str = "http://localhost:11434/v1";
/// The most one reply may cost in tokens when the caller sets no limit.
const MAX_REPLY_TOKENS: u32 = 16 * 1024;
/// A shorter reply can't hold a useful script.
const MIN_REPLY_TOKENS: f64 = 256.0;
pub const DEFAULT_CONTEXT_WINDOW: u64 = 1_048_576;

static INIT_CRYPTO: Once = Once::new();

pub(crate) fn ensure_crypto_provider() {
    INIT_CRYPTO.call_once(|| {
        // Use ring so builds do not require cmake/C++ toolchains for aws-lc-sys.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// API key wrapper that never exposes its value in `Debug` or `Display`.
#[derive(Clone)]
pub struct SecretKey(String);

impl SecretKey {
    pub fn from_string(raw: String) -> Result<Self, String> {
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            return Err("Together API key is empty".to_string());
        }
        Ok(Self(trimmed))
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|e| {
            format!(
                "failed to read Together API key file {}: {e}",
                path.display()
            )
        })?;
        Self::from_string(raw)
    }

    /// Resolves the default key path without embedding user-specific paths in code:
    /// 1. `KODAMA_TOGETHER_KEY_FILE`
    /// 2. `$XDG_CONFIG_HOME/kodama/secrets/together-api-key`
    /// 3. `$HOME/.config/kodama/secrets/together-api-key`
    pub fn default_path() -> Result<PathBuf, String> {
        if let Ok(path) = std::env::var("KODAMA_TOGETHER_KEY_FILE") {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                return Ok(PathBuf::from(trimmed));
            }
        }
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                return Ok(PathBuf::from(trimmed)
                    .join("kodama")
                    .join("secrets")
                    .join("together-api-key"));
            }
        }
        let home = std::env::var("HOME")
            .map_err(|_| "neither KODAMA_TOGETHER_KEY_FILE nor HOME is set".to_string())?;
        Ok(PathBuf::from(home)
            .join(".config")
            .join("kodama")
            .join("secrets")
            .join("together-api-key"))
    }

    /// Save the key where only this user reads it.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
        if let Some(folder) = path.parent() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(folder)?;
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        writeln!(file, "{}", self.0)
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey([REDACTED])")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    TextDelta(String),
    ThoughtDelta(String),
}

#[derive(Debug, Clone)]
pub struct ChatResponse {
    /// False when accounting used the full input rate because cache detail was absent.
    pub cache_reported: bool,
    /// True if the provider exhausted its generation limit.
    pub truncated: bool,
    pub text: String,
    pub reasoning: String,
    pub usage: Usage,
    pub cost_usd: f64,
    pub budget: BudgetSnapshot,
}

#[derive(Debug)]
pub enum ChatError {
    /// The answer stopped before its end, so its cost is not known.
    Incomplete,
    Cancelled,
    Budget(BudgetExceeded),
    Transport(String),
    Protocol(String),
}

impl fmt::Display for ChatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => f.write_str("Incomplete provider response"),
            Self::Cancelled => f.write_str("request cancelled"),
            Self::Budget(err) => write!(f, "{err}"),
            Self::Transport(msg) => write!(f, "provider HTTP error: {msg}"),
            Self::Protocol(msg) => write!(f, "provider response error: {msg}"),
        }
    }
}

impl std::error::Error for ChatError {}

pub trait ChatClient: Send + Sync {
    fn chat(
        &self,
        messages: &[ChatMessage],
        cancelled: &AtomicBool,
        on_event: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError>;

    /// One answer of at most `limit` tokens, paid for by a reserved chat turn.
    fn chat_limited(
        &self,
        _limit: u32,
        messages: &[ChatMessage],
        cancelled: &AtomicBool,
        on_event: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        self.chat(messages, cancelled, on_event)
    }

    /// Whether the exact price of a chat turn is known.
    fn supports_chat_only(&self) -> bool {
        self.model() == DEFAULT_MODEL
    }

    fn model(&self) -> &str;
    fn context_window(&self) -> u64;
    fn budget(&self) -> &Budget;

    /// A client for a helper agent, with its own budget and maybe another model.
    fn child(&self, _budget: Budget, _model: Option<&str>) -> Result<Arc<dyn ChatClient>, String> {
        Err("this host offers no helper agents".into())
    }
}

#[derive(Debug, Clone)]
pub struct TogetherConfig {
    pub base_url: String,
    pub model: String,
    pub api_key: SecretKey,
    pub budget: Budget,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

impl TogetherConfig {
    /// Use the model server on this computer. The provider's key must never reach it.
    fn go_local(&mut self) {
        self.base_url =
            std::env::var("KODAMA_LOCAL_URL").unwrap_or_else(|_| DEFAULT_LOCAL_URL.to_string());
        self.api_key = SecretKey("local".into());
    }

    /// A `local/NAME` model, which costs nothing and needs no key. None for other names.
    pub fn local(model: &str, budget: Budget) -> Option<Self> {
        model.starts_with(LOCAL_PREFIX).then(|| {
            let mut config = Self {
                base_url: String::new(),
                model: model.into(),
                api_key: SecretKey(String::new()),
                budget,
                max_tokens: None,
                temperature: None,
            };
            config.go_local();
            config
        })
    }
}

pub struct TogetherClient {
    reasoning_enabled: Option<bool>,
    config: TogetherConfig,
    agent: ureq::Agent,
}

impl TogetherClient {
    /// Select a reasoning mode on hybrid models. Leave unset for other providers.
    pub fn with_reasoning(mut self, enabled: bool) -> Self {
        self.reasoning_enabled = Some(enabled);
        self
    }
    pub fn new(config: TogetherConfig) -> Self {
        ensure_crypto_provider();
        let agent_config = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_recv_response(Some(Duration::from_secs(120)))
            .timeout_recv_body(Some(Duration::from_secs(300)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build();
        Self {
            config,
            reasoning_enabled: None,
            agent: ureq::Agent::new_with_config(agent_config),
        }
    }

    /// Set aside the most this request can cost and return its reply limit.
    fn reserve(&self, messages: &[ChatMessage]) -> Result<(Hold, u32), BudgetExceeded> {
        let budget = &self.config.budget;
        let price = ModelPricing::for_model(&self.config.model);
        // A token is at least one byte. The rest covers the chat template.
        let input = messages.iter().fold(1024, |total, message| {
            total + 128 + message.role.len() + message.content.len()
        });
        let input = input as f64 * price.input_per_million / 1e6;
        let limit = self.config.max_tokens.unwrap_or(MAX_REPLY_TOKENS);
        let per_token = price.output_per_million / 1e6;
        let affordable = if per_token > 0.0 {
            ((budget.available() - input) / per_token + 1e-6).floor()
        } else {
            f64::from(limit)
        };
        let wanted = MIN_REPLY_TOKENS.min(f64::from(limit));
        let tokens = affordable.clamp(wanted, f64::from(limit).max(wanted));
        let hold = budget.hold(input + tokens * per_token)?;
        Ok((hold, tokens as u32))
    }

    /// Account for a request that ended without a usage report. The provider
    /// may still bill it, so count what was sent and received so far.
    fn estimate(&self, messages: &[ChatMessage], received: usize) {
        let sent: usize = messages.iter().map(|m| m.content.len()).sum();
        let usage = Usage {
            prompt_tokens: sent.div_ceil(4) as u64,
            cached_tokens: 0,
            completion_tokens: received.div_ceil(4) as u64,
        };
        let _ = self.config.budget.record(&self.config.model, usage);
    }
}

#[derive(Serialize)]
struct ReasoningMode {
    enabled: bool,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningMode>,
    model: &'a str,
    messages: &'a [ChatMessage],
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    usage: Option<ApiUsage>,
}

#[derive(Deserialize)]
struct StreamChoice {
    finish_reason: Option<String>,
    #[serde(default)]
    delta: Option<StreamDelta>,
    #[serde(default)]
    message: Option<StreamDelta>,
}

impl StreamChunk {
    fn truncated(&self) -> bool {
        self.choices
            .first()
            .and_then(|c| c.finish_reason.as_deref())
            == Some("length")
    }
}

#[derive(Deserialize, Default)]
struct StreamDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
}

#[derive(Deserialize, Default)]
struct ApiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Deserialize, Default)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

impl ApiUsage {
    fn cached(&self) -> Option<u64> {
        self.prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
    }
}

impl From<ApiUsage> for Usage {
    fn from(u: ApiUsage) -> Self {
        Self {
            prompt_tokens: u.prompt_tokens,
            cached_tokens: u.cached().unwrap_or(0),
            completion_tokens: u.completion_tokens,
        }
    }
}

impl TogetherClient {
    fn request(
        &self,
        limit: Option<u32>,
        messages: &[ChatMessage],
        cancelled: &AtomicBool,
        on_event: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        if cancelled.load(Ordering::SeqCst) {
            return Err(ChatError::Cancelled);
        }
        self.config
            .budget
            .check_available()
            .map_err(ChatError::Budget)?;
        let (_hold, max_tokens) = match limit {
            Some(limit) => (None, limit),
            None => {
                let (hold, tokens) = self.reserve(messages).map_err(ChatError::Budget)?;
                (Some(hold), tokens)
            }
        };

        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let payload = ChatCompletionRequest {
            reasoning: self
                .reasoning_enabled
                .map(|enabled| ReasoningMode { enabled }),
            model: self
                .config
                .model
                .strip_prefix(LOCAL_PREFIX)
                .unwrap_or(&self.config.model),
            messages,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            max_tokens: Some(max_tokens),
            temperature: self.config.temperature,
        };
        let body_json = serde_json::to_string(&payload)
            .map_err(|e| ChatError::Protocol(format!("failed to encode request: {e}")))?;

        let auth = format!("Bearer {}", self.config.api_key.as_str());
        let response = self
            .agent
            .post(&url)
            .header("Authorization", &auth)
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream, application/json")
            .send(body_json.as_bytes())
            .map_err(|e| ChatError::Transport(e.to_string()))?;

        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        if status >= 300 {
            let err_body = response
                .into_body()
                .read_to_string()
                .unwrap_or_else(|_| String::new());
            let snippet: String = err_body.chars().take(400).collect();
            return Err(ChatError::Transport(format!("HTTP {status}: {snippet}")));
        }

        let mut truncated = false;
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut usage = Usage::default();
        let mut cache_reported = false;

        if content_type.contains("text/event-stream") {
            let reader = BufReader::new(response.into_body().into_reader());
            let mut completed = false;
            for line_res in reader.lines() {
                if cancelled.load(Ordering::SeqCst) {
                    if usage.total_tokens() > 0 {
                        let _ = self.config.budget.record(&self.config.model, usage);
                    } else {
                        self.estimate(messages, text.len() + reasoning.len());
                    }
                    return Err(ChatError::Cancelled);
                }
                let line = line_res.map_err(|e| {
                    self.estimate(messages, text.len() + reasoning.len());
                    ChatError::Transport(e.to_string())
                })?;
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with(':') {
                    continue;
                }
                let Some(data) = trimmed.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    completed = true;
                    break;
                }
                let chunk: StreamChunk = serde_json::from_str(data)
                    .map_err(|e| ChatError::Protocol(format!("bad SSE JSON chunk: {e}")))?;
                truncated |= chunk.truncated();
                if let Some(u) = chunk.usage {
                    cache_reported = u.cached().is_some();
                    usage = u.into();
                }
                if let Some(choice) = chunk.choices.into_iter().next()
                    && let Some(delta) = choice.delta.or(choice.message)
                {
                    if let Some(thought) = delta.reasoning_content.or(delta.reasoning)
                        && !thought.is_empty()
                    {
                        reasoning.push_str(&thought);
                        on_event(ChatEvent::ThoughtDelta(thought));
                    }
                    if let Some(content) = delta.content
                        && !content.is_empty()
                    {
                        text.push_str(&content);
                        on_event(ChatEvent::TextDelta(content));
                    }
                }
            }
            if !completed {
                self.estimate(messages, text.len() + reasoning.len());
                return Err(ChatError::Incomplete);
            }
        } else {
            let raw = response
                .into_body()
                .read_to_string()
                .map_err(|e| ChatError::Transport(e.to_string()))?;
            if cancelled.load(Ordering::SeqCst) {
                self.estimate(messages, raw.len());
                return Err(ChatError::Cancelled);
            }
            let chunk: StreamChunk = serde_json::from_str(&raw)
                .map_err(|e| ChatError::Protocol(format!("bad JSON response: {e}")))?;
            truncated = chunk.truncated();
            if let Some(u) = chunk.usage {
                cache_reported = u.cached().is_some();
                usage = u.into();
            }
            if let Some(choice) = chunk.choices.into_iter().next()
                && let Some(msg) = choice.message.or(choice.delta)
            {
                if let Some(thought) = msg.reasoning_content.or(msg.reasoning)
                    && !thought.is_empty()
                {
                    reasoning.push_str(&thought);
                    on_event(ChatEvent::ThoughtDelta(thought));
                }
                if let Some(content) = msg.content
                    && !content.is_empty()
                {
                    text.push_str(&content);
                    on_event(ChatEvent::TextDelta(content));
                }
            }
        }

        let record = self.config.budget.record(&self.config.model, usage);
        Ok(ChatResponse {
            cache_reported,
            truncated,
            text,
            reasoning,
            usage,
            cost_usd: record.call_cost_usd,
            budget: record.snapshot,
        })
    }
}

impl ChatClient for TogetherClient {
    fn chat(
        &self,
        messages: &[ChatMessage],
        cancelled: &AtomicBool,
        on_event: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        self.request(None, messages, cancelled, on_event)
    }

    fn chat_limited(
        &self,
        limit: u32,
        messages: &[ChatMessage],
        cancelled: &AtomicBool,
        on_event: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        self.request(Some(limit), messages, cancelled, on_event)
    }

    fn supports_chat_only(&self) -> bool {
        self.config.model == DEFAULT_MODEL && self.config.base_url == DEFAULT_BASE_URL
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn context_window(&self) -> u64 {
        DEFAULT_CONTEXT_WINDOW
    }

    fn budget(&self) -> &Budget {
        &self.config.budget
    }

    fn child(&self, budget: Budget, model: Option<&str>) -> Result<Arc<dyn ChatClient>, String> {
        let mut config = self.config.clone();
        config.budget = budget;
        if let Some(model) = model
            && model != config.model
        {
            if model.starts_with(LOCAL_PREFIX) {
                config.go_local();
            } else if config.model.starts_with(LOCAL_PREFIX) {
                return Err(format!("only local models are available, not '{model}'"));
            } else if !ModelPricing::known(model) {
                return Err(format!("the price of model '{model}' is not known"));
            }
            config.model = model.into();
        }
        let mut client = Self::new(config);
        client.reasoning_enabled = self.reasoning_enabled;
        Ok(Arc::new(client))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_key_debug_is_redacted() {
        let key = SecretKey::from_string("sk-super-secret-value\n".to_string()).unwrap();
        let debug = format!("{key:?}");
        assert!(!debug.contains("super-secret"));
        assert!(debug.contains("REDACTED"));
    }

    fn client(cap: f64, model: &str) -> TogetherClient {
        TogetherClient::new(TogetherConfig {
            base_url: DEFAULT_BASE_URL.into(),
            model: model.into(),
            api_key: SecretKey("secret".into()),
            budget: Budget::with_logging(cap, false),
            max_tokens: None,
            temperature: None,
        })
    }

    #[test]
    fn a_reply_is_limited_to_what_the_budget_can_pay() {
        let messages = [ChatMessage::user("hello")];
        let rich = client(1.0, DEFAULT_MODEL);
        let (hold, tokens) = rich.reserve(&messages).unwrap();
        assert_eq!(tokens, MAX_REPLY_TOKENS);
        assert!(rich.budget().available() < 1.0);
        drop(hold);
        assert_eq!(rich.budget().available(), 1.0);
        let (_hold, tokens) = client(0.002, DEFAULT_MODEL).reserve(&messages).unwrap();
        assert!((1000..2000).contains(&tokens));
        assert!(client(0.0005, DEFAULT_MODEL).reserve(&messages).is_err());
    }

    #[test]
    fn a_local_helper_costs_nothing_and_never_gets_the_key() {
        let main = client(1.0, DEFAULT_MODEL);
        assert!(
            main.child(main.budget().child(0.1), Some("unpriced"))
                .is_err()
        );
        let mut config = main.config.clone();
        config.model = "local/qwen".into();
        let local = TogetherClient::new(config);
        assert_eq!(local.reserve(&[]).unwrap().1, MAX_REPLY_TOKENS);
        local.estimate(&[ChatMessage::user("text")], 100);
        assert_eq!(local.budget().snapshot().spent_usd, 0.0);
        assert!(local.child(Budget::new(0.1), Some(DEFAULT_MODEL)).is_err());
    }
}

#[test]
fn length_can_arrive_without_delta_before_usage() {
    let mut truncated = false;
    for chunk in [
        r#"{"choices":[{"delta":{"content":"partial"},"finish_reason":null}]}"#,
        r#"{"choices":[{"finish_reason":"length"}]}"#,
        r#"{"choices":[]}"#,
    ] {
        truncated |= serde_json::from_str::<StreamChunk>(chunk)
            .unwrap()
            .truncated();
    }
    assert!(truncated);
    assert!(
        !serde_json::from_str::<StreamChunk>(r#"{"choices":[{"finish_reason":"stop"}]}"#)
            .unwrap()
            .truncated()
    );
}

#[test]
fn absent_cache_usage_is_distinct_from_zero() {
    for (details, expected) in [
        ("null", None),
        ("{}", None),
        (r#"{"cached_tokens":null}"#, None),
        (r#"{"cached_tokens":0}"#, Some(0)),
        (r#"{"cached_tokens":42}"#, Some(42)),
    ] {
        let data = format!(r#"{{"prompt_tokens":50,"prompt_tokens_details":{details}}}"#);
        let u: ApiUsage = serde_json::from_str(&data).unwrap();
        assert_eq!(u.cached(), expected);
        assert_eq!(Usage::from(u).cached_tokens, expected.unwrap_or(0));
    }
}
