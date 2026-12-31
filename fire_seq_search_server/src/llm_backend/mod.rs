pub mod model_fetch;
pub mod process;

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

#[derive(thiserror::Error, Debug)]
pub enum LlmError {
    #[error("failed to spawn llama-server: {0}")]
    Spawn(String),
    #[error("backend not healthy: {0}")]
    HealthCheck(String),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("response decode error: {0}")]
    Decode(String),
    #[error("backend error: {0}")]
    Backend(String),
    /// The server turned the request away for a reason that has nothing to do
    /// with its content: starting up, over a quota, wrong key, unknown model.
    #[error("backend not available: {0}")]
    Unavailable(String),
    #[error("config error: {0}")]
    Config(String),
}

impl LlmError {
    fn from_status(what: &str, status: reqwest::StatusCode, body: &str) -> Self {
        let text = format!("{what} {status}: {body}");
        match status.as_u16() {
            401 | 403 | 404 | 429 | 502 | 503 | 504 => LlmError::Unavailable(text),
            _ => LlmError::Backend(text),
        }
    }

    /// True if sending something else would have failed just the same, so the
    /// thing to do is wait, not give up on this one input.
    pub fn is_unavailable(&self) -> bool {
        match self {
            LlmError::Unavailable(_) => true,
            LlmError::Http(e) => e.is_connect(),
            _ => false,
        }
    }
}

/// Which OpenAI-compatible server an `External` endpoint actually is. They all
/// speak `/v1/chat/completions`, but differ in the edges: only llama-server
/// exposes `/health` for our readiness probe and understands the
/// `chat_template_kwargs.enable_thinking` control; Ollama/OpenAI reject unknown
/// request fields and (for OpenAI) need a Bearer key. Embeddings stay local on
/// bge-m3 regardless — this only shapes the chat path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum LlmFlavour {
    /// Local llama.cpp `llama-server` (or our bundled llamafile).
    #[default]
    #[value(name = "llama-server")]
    LlamaServer,
    /// Ollama's OpenAI-compatible endpoint.
    #[value(name = "ollama")]
    Ollama,
    /// A remote OpenAI-compatible API (OpenAI and work-alikes).
    #[value(name = "openai")]
    OpenAi,
}

impl LlmFlavour {
    /// Only llama-server exposes a `/health` endpoint we can poll for readiness.
    /// For the others we skip the probe and let the first real request surface
    /// any error.
    fn has_health_endpoint(self) -> bool {
        matches!(self, LlmFlavour::LlamaServer)
    }

    /// Only llama-server (with `--jinja`) understands `enable_thinking`. Sending
    /// it to Ollama/OpenAI risks a 400 on unknown fields, so omit it there.
    fn supports_enable_thinking(self) -> bool {
        matches!(self, LlmFlavour::LlamaServer)
    }
}

pub enum EndpointSource {
    External {
        url: String,
        flavour: LlmFlavour,
        /// Optional Bearer token, attached to every request when present.
        api_key: Option<String>,
    },
    Spawn {
        model: PathBuf,
        port: u16,
        /// GPU layers to offload (`-ngl`). Reinterpreted as a fallback policy by
        /// the spawn layer: `> 0` means "try GPU, fall back to CPU if the backend
        /// fails to come up" (the default `99`); `0` means "force CPU, skip the
        /// doomed GPU attempt". See `process::spawn`.
        gpu_layers: u32,
        extra_args: Vec<String>,
    },
}

pub struct LlmBackendConfig {
    pub embed: EndpointSource,
    pub chat: EndpointSource,
    pub embed_model_name: String,
    pub chat_model_name: String,
    pub llama_server_bin: PathBuf,
}

pub(crate) struct EndpointHandle {
    pub url: String,
    pub child: Option<std::process::Child>,
    pub flavour: LlmFlavour,
    pub api_key: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelState {
    Up,
    Down,
    /// Not asked yet, and this kind of server has nothing to probe.
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
pub struct ModelStatus {
    pub name: String,
    /// `host:port`. Never the whole URL, which may hold a password.
    pub address: String,
    /// This server started the model itself, so restarting one restarts both.
    pub managed: bool,
    pub state: ModelState,
    pub error: Option<String>,
}

/// How the last request to an endpoint went, for servers without `/health`.
#[derive(Default)]
struct LastCall(Mutex<Option<Result<(), String>>>);

impl LastCall {
    fn record<T>(&self, result: &Result<T, LlmError>) {
        let seen = match result {
            Err(e) if e.is_unavailable() => Err(e.to_string()),
            // No answer in time or half an answer: says nothing for certain.
            Err(LlmError::Http(_)) => return,
            _ => Ok(()),
        };
        *self.0.lock().unwrap() = Some(seen);
    }
}

pub struct LlmBackend {
    embed: EndpointHandle,
    chat: EndpointHandle,
    embed_last: LastCall,
    chat_last: LastCall,
    embed_model_name: String,
    chat_model_name: String,
    /// What people are shown; the names above are what the servers are sent.
    embed_label: String,
    chat_label: String,
    client: reqwest::Client,
}

#[derive(Serialize)]
struct EmbedRequest<'a> {
    model: &'a str,
    input: &'a [String],
}

#[derive(Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedDatum>,
}

#[derive(Deserialize)]
struct EmbedDatum {
    embedding: Vec<f32>,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<Message>,
    // Omitted entirely for non-llama-server flavours, which may 400 on the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<ChatTemplateKwargs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

/// Per-call settings. Dropped for the `openai` flavour, whose newer models
/// reject both fields.
#[derive(Clone, Copy, Default)]
pub struct ChatOptions {
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: Message,
}

#[derive(Serialize)]
struct StreamChatRequest<'a> {
    model: &'a str,
    messages: Vec<Message>,
    stream: bool,
    // Omitted entirely for non-llama-server flavours, which may 400 on the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<ChatTemplateKwargs>,
}

// Disables the Qwen3-family thinking trace via the jinja chat template.
// Without this, every chat call generates thousands of reasoning tokens
// before the actual answer — summarizing one note then takes ~100s and the
// summary backlog drains at roughly 1/min. The `/no_think` magic string in
// the prompt is a Qwen3-original convention that the Qwen3.5 build ignores;
// this flag is the supported control.
#[derive(Serialize, Clone, Copy)]
struct ChatTemplateKwargs {
    enable_thinking: bool,
}

const NO_THINK: ChatTemplateKwargs = ChatTemplateKwargs { enable_thinking: false };

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
}

#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: StreamDelta,
}

#[derive(Deserialize, Default)]
struct StreamDelta {
    #[serde(default)]
    content: Option<String>,
}

impl LlmBackend {
    pub async fn launch(cfg: LlmBackendConfig) -> Result<Self, LlmError> {
        let bin = cfg.llama_server_bin;
        let embed_label = label(&cfg.embed_model_name, &cfg.embed);
        let chat_label = label(&cfg.chat_model_name, &cfg.chat);
        let embed = process::resolve_endpoint(cfg.embed, &bin, true).await?;
        let chat = process::resolve_endpoint(cfg.chat, &bin, false).await?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| LlmError::Config(e.to_string()))?;
        Ok(Self {
            embed,
            chat,
            embed_last: LastCall::default(),
            chat_last: LastCall::default(),
            embed_model_name: cfg.embed_model_name,
            chat_model_name: cfg.chat_model_name,
            embed_label,
            chat_label,
            client,
        })
    }

    pub async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        let result = self.embed_request(texts).await;
        self.embed_last.record(&result);
        result
    }

    async fn embed_request(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        let url = format!("{}/v1/embeddings", self.embed.url);
        let req = EmbedRequest {
            model: &self.embed_model_name,
            input: texts,
        };
        let mut rb = self.client.post(&url).json(&req);
        if let Some(key) = &self.embed.api_key {
            rb = rb.bearer_auth(key);
        }
        let resp = rb.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::from_status("embed", status, &body));
        }
        let body: EmbedResponse = resp
            .json()
            .await
            .map_err(|e| LlmError::Decode(e.to_string()))?;
        Ok(body.data.into_iter().map(|d| d.embedding).collect())
    }

    pub async fn chat(&self, messages: Vec<Message>) -> Result<String, LlmError> {
        self.chat_with(messages, ChatOptions::default()).await
    }

    pub async fn chat_with(
        &self,
        messages: Vec<Message>,
        options: ChatOptions,
    ) -> Result<String, LlmError> {
        let result = self.chat_request(messages, options).await;
        self.chat_last.record(&result);
        result
    }

    async fn chat_request(
        &self,
        messages: Vec<Message>,
        options: ChatOptions,
    ) -> Result<String, LlmError> {
        let options = match self.chat.flavour {
            LlmFlavour::OpenAi => ChatOptions::default(),
            _ => options,
        };
        let url = format!("{}/v1/chat/completions", self.chat.url);
        let req = ChatRequest {
            model: &self.chat_model_name,
            messages,
            chat_template_kwargs: self.chat_template_kwargs(),
            temperature: options.temperature,
            max_tokens: options.max_tokens,
        };
        let mut rb = self
            .client
            .post(&url)
            // Override the client-wide 60s timeout: summarizing a long page on
            // CPU/limited-GPU can take longer than that. Same rationale as
            // chat_stream below.
            .timeout(Duration::from_secs(600))
            .json(&req);
        if let Some(key) = &self.chat.api_key {
            rb = rb.bearer_auth(key);
        }
        let resp = rb.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::from_status("chat", status, &body));
        }
        let body: ChatResponse = resp
            .json()
            .await
            .map_err(|e| LlmError::Decode(e.to_string()))?;
        body.choices
            .into_iter()
            .next()
            .map(|c| strip_think_artifact(&c.message.content))
            .ok_or_else(|| LlmError::Decode("no choices in chat response".into()))
    }

    /// Streaming chat completion. Returns a channel receiver yielding content
    /// deltas as they arrive from llama-server (`stream: true`). The terminal
    /// `data: [DONE]` sentinel ends the stream; transport errors are delivered
    /// as the final `Err` item. Used by `/ask`.
    pub async fn chat_stream(
        &self,
        messages: Vec<Message>,
    ) -> Result<futures::channel::mpsc::Receiver<Result<String, LlmError>>, LlmError> {
        let result = self.chat_stream_request(messages).await;
        self.chat_last.record(&result);
        result
    }

    async fn chat_stream_request(
        &self,
        messages: Vec<Message>,
    ) -> Result<futures::channel::mpsc::Receiver<Result<String, LlmError>>, LlmError> {
        use futures::{SinkExt, StreamExt};

        let url = format!("{}/v1/chat/completions", self.chat.url);
        let req = StreamChatRequest {
            model: &self.chat_model_name,
            messages,
            stream: true,
            chat_template_kwargs: self.chat_template_kwargs(),
        };
        let mut rb = self
            .client
            .post(&url)
            // Override the client-wide 60s timeout: a streamed answer can take
            // longer than that to finish on CPU, and the timeout covers the
            // whole response body.
            .timeout(Duration::from_secs(600))
            .json(&req);
        if let Some(key) = &self.chat.api_key {
            rb = rb.bearer_auth(key);
        }
        let resp = rb.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::from_status("chat stream", status, &body));
        }

        let (mut tx, rx) = futures::channel::mpsc::channel::<Result<String, LlmError>>(64);
        tokio::spawn(async move {
            let mut byte_stream = resp.bytes_stream();
            let mut buf: Vec<u8> = Vec::new();
            'outer: while let Some(chunk) = byte_stream.next().await {
                let bytes = match chunk {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = tx.send(Err(LlmError::Http(e))).await;
                        return;
                    }
                };
                buf.extend_from_slice(&bytes);
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    // A complete SSE line; it's UTF-8 (JSON from the server).
                    let line = String::from_utf8_lossy(&line);
                    let line = line.trim();
                    let payload = match line.strip_prefix("data:") {
                        Some(p) => p.trim(),
                        None => continue, // comment/keepalive/blank line
                    };
                    if payload.is_empty() {
                        continue;
                    }
                    if payload == "[DONE]" {
                        break 'outer;
                    }
                    match serde_json::from_str::<StreamChunk>(payload) {
                        Ok(sc) => {
                            if let Some(choice) = sc.choices.into_iter().next() {
                                if let Some(content) = choice.delta.content {
                                    if !content.is_empty()
                                        && tx.send(Ok(content)).await.is_err()
                                    {
                                        return; // receiver dropped (client gone)
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            // Non-JSON data line — ignore rather than abort.
                        }
                    }
                }
            }
        });
        Ok(rx)
    }

    /// The `enable_thinking=false` kwarg, but only for chat flavours that accept
    /// it (llama-server). For Ollama/OpenAI we send nothing rather than risk a
    /// 400 on an unknown field.
    fn chat_template_kwargs(&self) -> Option<ChatTemplateKwargs> {
        if self.chat.flavour.supports_enable_thinking() {
            Some(NO_THINK)
        } else {
            None
        }
    }

    /// (embedding model, chat model), asked just now where that is possible.
    pub async fn status(&self) -> (ModelStatus, ModelStatus) {
        futures::join!(
            self.model_status(&self.embed, &self.embed_label, &self.embed_last),
            self.model_status(&self.chat, &self.chat_label, &self.chat_last),
        )
    }

    /// True if a model is certain to be out of reach. A server without
    /// `/health` never is: only the next real request can tell.
    pub async fn is_down(&self) -> bool {
        let (embed, chat) = futures::join!(self.probe(&self.embed), self.probe(&self.chat));
        [embed, chat].into_iter().flatten().any(|p| p.is_err())
    }

    async fn model_status(&self, endpoint: &EndpointHandle, name: &str, last: &LastCall) -> ModelStatus {
        let seen = match self.probe(endpoint).await {
            Some(probe) => Some(probe),
            None => last.0.lock().unwrap().clone(),
        };
        let (state, error) = match seen {
            None => (ModelState::Unknown, None),
            Some(Ok(())) => (ModelState::Up, None),
            Some(Err(e)) => (ModelState::Down, Some(clip(&e, 300))),
        };
        ModelStatus {
            name: name.to_string(),
            address: address(&endpoint.url),
            managed: endpoint.child.is_some(),
            state,
            error,
        }
    }

    /// `None` if this kind of server has no `/health`.
    async fn probe(&self, endpoint: &EndpointHandle) -> Option<Result<(), String>> {
        if !endpoint.flavour.has_health_endpoint() {
            return None;
        }
        let url = format!("{}/health", endpoint.url);
        Some(match self.client.get(&url).timeout(Duration::from_secs(2)).send().await {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) if r.status().as_u16() == 503 => Err("still loading".to_string()),
            Ok(r) => Err(format!("answered {}", r.status())),
            Err(e) if e.is_timeout() => Err("no answer within 2 seconds".to_string()),
            Err(_) => Err("nothing is running at this address".to_string()),
        })
    }

    /// Name of the chat model, for people to read.
    pub fn chat_model_label(&self) -> &str {
        &self.chat_label
    }

    pub fn child_pids(&self) -> Vec<u32> {
        let mut pids = Vec::new();
        if let Some(c) = &self.embed.child {
            pids.push(c.id());
        }
        if let Some(c) = &self.chat.child {
            pids.push(c.id());
        }
        pids
    }
}

/// A model nobody named is called `default`, which tells the user nothing: use
/// its file name, or else where it runs.
fn label(name: &str, source: &EndpointSource) -> String {
    match source {
        _ if name != "default" => name.to_string(),
        EndpointSource::Spawn { model, .. } => {
            model.file_stem().unwrap_or_default().to_string_lossy().into_owned()
        }
        EndpointSource::External { url, .. } => address(url),
    }
}

/// `host:port` of a URL, without a password that may be in it.
fn address(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => {
            let host = u.host_str().unwrap_or_default();
            u.port_or_known_default().map_or(host.to_string(), |p| format!("{host}:{p}"))
        }
        Err(_) => String::new(),
    }
}

/// The first `max` characters, for text that ends up in front of the user.
pub(crate) fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// With `enable_thinking=false`, Qwen3-family Jinja templates still seed the
/// assistant turn with an empty `<think>\n\n</think>` block. The opener is
/// usually consumed by the template before the model emits anything, but the
/// closer can leak into `message.content` as a bare `</think>` prefix; in rare
/// cases the model emits both tags around empty/whitespace content. Strip
/// either shape so callers see only the real answer.
fn strip_think_artifact(s: &str) -> String {
    let trimmed = s.trim_start();
    let rest = if let Some(after_open) = trimmed.strip_prefix("<think>") {
        match after_open.find("</think>") {
            Some(i) => &after_open[i + "</think>".len()..],
            None => trimmed, // unterminated — leave it alone
        }
    } else if let Some(after_close) = trimmed.strip_prefix("</think>") {
        after_close
    } else {
        trimmed
    };
    rest.trim_start().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embed_response_deserializes() {
        let json = r#"{"data":[{"embedding":[0.1,0.2,0.3]},{"embedding":[0.4,0.5,0.6]}]}"#;
        let parsed: EmbedResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.data.len(), 2);
        assert_eq!(parsed.data[0].embedding, vec![0.1, 0.2, 0.3]);
    }

    #[test]
    fn an_unnamed_model_is_shown_by_file_or_address() {
        let file = EndpointSource::Spawn {
            model: PathBuf::from("~/llm/Qwen3.5-9B-UD-Q4_K_XL.gguf"), port: 1, gpu_layers: 0, extra_args: vec![],
        };
        let server = EndpointSource::External {
            url: "http://me:secret@box:8081/x".into(), flavour: LlmFlavour::LlamaServer, api_key: None,
        };
        assert_eq!(label("default", &file), "Qwen3.5-9B-UD-Q4_K_XL");
        assert_eq!(label("default", &server), "box:8081");
        assert_eq!(label("qwen4", &server), "qwen4");
    }

    #[test]
    fn chat_response_deserializes() {
        let json = r#"{"choices":[{"message":{"role":"assistant","content":"hello"}}]}"#;
        let parsed: ChatResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.choices[0].message.content, "hello");
    }

    #[test]
    fn strip_think_artifact_handles_bare_close() {
        // The most common shape: opener consumed by the template, closer leaks.
        let out = strip_think_artifact("</think>  American Express stock note.");
        assert_eq!(out, "American Express stock note.");
    }

    #[test]
    fn strip_think_artifact_handles_empty_block() {
        // Less common: both tags around an empty/whitespace body.
        let out = strip_think_artifact("<think>\n\n</think>\n\nThe answer.");
        assert_eq!(out, "The answer.");
    }

    #[test]
    fn strip_think_artifact_preserves_clean_response() {
        // Steady-state with enable_thinking=false and a model that obeys.
        let out = strip_think_artifact("Just the summary.");
        assert_eq!(out, "Just the summary.");
    }

    #[test]
    fn strip_think_artifact_leaves_unterminated_block_alone() {
        // Don't pretend to understand truncated/malformed content.
        let input = "<think>still thinking when stream cut";
        let out = strip_think_artifact(input);
        assert_eq!(out, input);
    }

    #[test]
    fn flavour_capabilities() {
        // llama-server is the only one we probe or send enable_thinking to.
        assert!(LlmFlavour::LlamaServer.has_health_endpoint());
        assert!(LlmFlavour::LlamaServer.supports_enable_thinking());
        for f in [LlmFlavour::Ollama, LlmFlavour::OpenAi] {
            assert!(!f.has_health_endpoint());
            assert!(!f.supports_enable_thinking());
        }
    }

    #[test]
    fn chat_request_includes_kwargs_when_some() {
        let req = ChatRequest {
            model: "default",
            messages: vec![],
            chat_template_kwargs: Some(NO_THINK),
            temperature: None,
            max_tokens: None,
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(s.contains(r#""chat_template_kwargs":{"enable_thinking":false}"#));
    }

    #[test]
    fn chat_request_omits_kwargs_when_none() {
        // Ollama/OpenAI path: the field must not appear at all, not as null.
        let req = ChatRequest {
            model: "default",
            messages: vec![],
            chat_template_kwargs: None,
            temperature: None,
            max_tokens: None,
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(!s.contains("chat_template_kwargs"));
        assert!(!s.contains("temperature") && !s.contains("max_tokens"));
    }

    #[test]
    fn stream_request_carries_stream_flag_and_conditional_kwargs() {
        // chat_stream builds a *separate* struct from chat(); guard it too so the
        // streaming path can't regress the flavour handling independently.
        let with = StreamChatRequest {
            model: "default",
            messages: vec![],
            stream: true,
            chat_template_kwargs: Some(NO_THINK),
        };
        let s = serde_json::to_string(&with).unwrap();
        assert!(s.contains(r#""stream":true"#));
        assert!(s.contains(r#""chat_template_kwargs":{"enable_thinking":false}"#));

        let without = StreamChatRequest {
            model: "default",
            messages: vec![],
            stream: true,
            chat_template_kwargs: None,
        };
        let s = serde_json::to_string(&without).unwrap();
        assert!(s.contains(r#""stream":true"#));
        assert!(!s.contains("chat_template_kwargs"));
    }

    #[test]
    fn flavour_default_is_llama_server() {
        // Load-bearing: the CLI default, spawned backends, and remote embed all
        // rely on LlamaServer being the default flavour.
        assert_eq!(LlmFlavour::default(), LlmFlavour::LlamaServer);
    }

    #[test]
    fn embed_request_serializes() {
        let inputs = vec!["a".to_string(), "b".to_string()];
        let req = EmbedRequest {
            model: "default",
            input: &inputs,
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(s.contains(r#""model":"default""#));
        assert!(s.contains(r#""input":["a","b"]"#));
    }
}
