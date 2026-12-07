//! AI integration module for DBCrust.
//!
//! Provider and model handling is delegated to the [`genai`] crate, which
//! supports 25+ providers (OpenAI, Anthropic, Gemini, Ollama, Groq, DeepSeek,
//! xAI, OpenRouter, Z.AI, GitHub Copilot, …) over their native protocols.
//! dbcrust only supplies a model string, optional custom endpoint, and an
//! [`key_storage`]-backed credential resolver.
//!
//! The [`generate`] / [`generate_stream`] helpers are deliberately task-agnostic
//! so AI assistance can be reused beyond text-to-SQL (query optimization,
//! error explanation, etc.).

pub mod agent;
pub mod chatgpt_auth;
pub mod config;
pub mod conversation;
pub mod key_storage;
pub mod model_listing;
pub mod prompt_templates;
pub mod schema_context;
pub mod session;
pub mod streaming;
#[cfg(test)]
mod test_isolation; // canaries for the dbcrust-secrets `test-mode` wiring
#[cfg(test)]
mod tls_tests;

pub use session::AiSession;

// Re-exported so the root crate (provider wizard, `\config`) names the
// provider enum without depending on genai itself.
pub use genai::adapter::AdapterKind;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent};
use genai::resolver::{AuthData, AuthResolver, Endpoint, ServiceTargetResolver};
use genai::{Client, ModelIden, ServiceTarget};
use thiserror::Error;
use tokio::sync::mpsc;

use self::config::{AiAuthMethod, AiConfig};

#[derive(Error, Debug)]
pub enum AiError {
    #[error("Missing API key for {0}. Run \\ai setup to configure.")]
    MissingApiKey(String),
    #[error("Request failed: {}", dbcrust_core::password_sanitizer::redact_text(.0))]
    RequestFailed(String),
    #[error("AI not configured. Run \\ai setup to get started.")]
    NotConfigured,
    #[error("Key storage error: {}", dbcrust_core::password_sanitizer::redact_text(.0))]
    KeyStorageError(String),
    #[error("generation cancelled")]
    Cancelled,
    #[error("OAuth error: {}", dbcrust_core::password_sanitizer::redact_text(.0))]
    OAuth(String),
    #[error(
        "Not signed in to ChatGPT. Run \\ai login first, or make ~/.codex/auth.json available to this process."
    )]
    NotLoggedIn,
    #[error("ChatGPT token refresh failed: {} Run \\ai login again.", dbcrust_core::password_sanitizer::redact_text(.0))]
    TokenRefreshFailed(String),
}

#[derive(Debug, Clone)]
pub enum AiStreamEvent {
    TextDelta(String),
    Done,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct AiResponse {
    pub content: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MessageRole {
    System,
    User,
    Assistant,
}

/// Curated list of provider keys shown in the `\ai setup` wizard. This is a UX
/// convenience only — any `genai`-supported model string works via `\ai model`,
/// so this list does not need to be exhaustive or kept perfectly in sync.
pub fn suggested_providers() -> Vec<AdapterKind> {
    [
        "anthropic",
        "openai",
        "gemini",
        "ollama",
        "groq",
        "deepseek",
        "xai",
        "open_router",
        "zai",
        "github_copilot",
        "cohere",
        "together",
    ]
    .iter()
    .filter_map(|s| AdapterKind::from_lower_str(s))
    .collect()
}

/// The adapter genai itself picks for a model string (namespace first, then
/// name prefix). genai maps unrecognized names to Ollama (local); `unwrap_or`
/// is just a safety net. This is what a request would use if sent as-is.
fn genai_route(model: &str) -> AdapterKind {
    AdapterKind::from_model(model).unwrap_or(AdapterKind::Ollama)
}

/// Provider inferred from the configured model string (e.g. `claude-*` → Anthropic).
///
/// One deliberate difference from genai: a bare `gemini-4*` name is the
/// Gemini provider here, although genai 0.7.6 routes it to the new GeminiIx
/// (Interactions) adapter. Keys are stored under `ai:gemini` and requests keep
/// the `generateContent` endpoint ([`qualified_model`] forces that), so
/// credential lookup and the request cannot disagree. GeminiIx stays reachable
/// explicitly: `provider = "gemini_ix"` or a `gemini_ix::` namespace.
pub fn provider_for_model(model: &str) -> AdapterKind {
    match genai_route(model) {
        AdapterKind::GeminiIx if !model.contains("::") => AdapterKind::Gemini,
        adapter => adapter,
    }
}

/// Provider forced via `ai.provider`, unless it is `"auto"` (or invalid).
pub fn explicit_provider(ai_config: &AiConfig) -> Option<AdapterKind> {
    let provider = ai_config.provider.trim().to_lowercase();
    if provider.is_empty() || provider == "auto" {
        return None;
    }
    AdapterKind::from_lower_str(&provider)
}

/// The provider requests actually use: explicit `ai.provider`, else inferred
/// from the model name (the behavior of configs predating the field).
pub fn effective_provider(ai_config: &AiConfig) -> AdapterKind {
    explicit_provider(ai_config).unwrap_or_else(|| provider_for_model(&ai_config.model))
}

/// Whether two adapters are the same provider for routing purposes. OpenAI and
/// OpenAIResp are one provider: genai routes `gpt-5*`/`*codex*` models through
/// the Responses API (OpenAIResp), and forcing them back under an `openai::`
/// namespace would demote them to the legacy chat endpoint.
pub fn same_provider(a: AdapterKind, b: AdapterKind) -> bool {
    let openai_family = |k: AdapterKind| matches!(k, AdapterKind::OpenAI | AdapterKind::OpenAIResp);
    a == b || (openai_family(a) && openai_family(b))
}

/// Model string handed to genai. When the provider dbcrust resolved (explicit
/// `ai.provider`, else [`provider_for_model`]) disagrees with what genai would
/// infer from the bare name, force it with the `provider::model` namespace
/// genai understands. User-supplied namespaces always win.
pub fn qualified_model(ai_config: &AiConfig) -> String {
    let model = ai_config.model.clone();
    if model.contains("::") {
        return model;
    }
    let chosen = effective_provider(ai_config);
    if same_provider(chosen, genai_route(&model)) {
        model
    } else {
        format!("{}::{}", chosen.as_lower_str(), model)
    }
}

/// Curated default model per provider — a wizard suggestion only, never a
/// restriction (free text always wins, and `\ai model` lists live models).
/// `None` for providers we don't curate a default for.
pub fn default_model_for(adapter: AdapterKind) -> Option<&'static str> {
    Some(match adapter {
        AdapterKind::Anthropic => "claude-sonnet-4-6",
        AdapterKind::OpenAI | AdapterKind::OpenAIResp => "gpt-5.1",
        AdapterKind::Gemini => "gemini-2.5-pro",
        AdapterKind::Ollama => "llama3.1",
        AdapterKind::Groq => "llama-3.3-70b-versatile",
        AdapterKind::DeepSeek => "deepseek-chat",
        AdapterKind::Xai => "grok-4",
        AdapterKind::Cohere => "command-a-03-2025",
        _ => return None,
    })
}

/// Auth resolved for one request. In subscription mode the token refresh has
/// already happened here, BEFORE the genai client is built, so the service
/// target resolver can stay a plain sync closure.
pub enum ResolvedAuthMode {
    ApiKey,
    ChatGptSubscription {
        access_token: String,
        account_id: String,
        session_id: String,
    },
}

/// Stable per-process session id sent to the Codex backend.
fn session_id() -> &'static str {
    static SESSION_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SESSION_ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

pub async fn resolve_auth_mode(ai_config: &AiConfig) -> Result<ResolvedAuthMode, AiError> {
    match ai_config.auth_method {
        AiAuthMethod::ApiKey => Ok(ResolvedAuthMode::ApiKey),
        AiAuthMethod::ChatgptSubscription => {
            let (access_token, account_id) = chatgpt_auth::current_access().await?;
            Ok(ResolvedAuthMode::ChatGptSubscription {
                access_token,
                account_id,
                session_id: session_id().to_string(),
            })
        }
    }
}

/// Model string handed to genai for this request.
fn request_model(ai_config: &AiConfig, mode: &ResolvedAuthMode) -> String {
    match mode {
        ResolvedAuthMode::ApiKey => qualified_model(ai_config),
        // The target resolver pins adapter + endpoint; bare names route fine.
        ResolvedAuthMode::ChatGptSubscription { .. } => ai_config.model.clone(),
    }
}

/// The adapter genai will use for this request (what its wire format follows).
fn request_adapter(ai_config: &AiConfig, mode: &ResolvedAuthMode) -> AdapterKind {
    match mode {
        ResolvedAuthMode::ApiKey => genai_route(&qualified_model(ai_config)),
        // The target resolver pins the Codex backend, which speaks Responses.
        ResolvedAuthMode::ChatGptSubscription { .. } => AdapterKind::OpenAIResp,
    }
}

/// Pin `strict: false` on every tool that leaves it unset, when the adapter is
/// OpenAI Responses. genai 0.7.6 omits an unset `strict` there (0.7.0-rc.4 sent
/// `false`), and the API then may normalise the schema to strict mode, which
/// makes every optional argument required — the agent's `schema` and `analyze`
/// would be forced, and `analyze: true` runs the query. Other adapters
/// (Anthropic in particular) keep the request exactly as built.
fn with_tool_strictness(req: &ChatRequest, adapter: AdapterKind) -> ChatRequest {
    let mut req = req.clone();
    if adapter == AdapterKind::OpenAIResp {
        for tool in req.tools.iter_mut().flatten() {
            tool.strict.get_or_insert(false);
        }
    }
    req
}

/// Build a `genai` client wired to dbcrust's credential chain (env → OS keyring
/// → encrypted file) and an optional custom endpoint. In ChatGPT-subscription
/// mode the client instead targets the Codex backend with the OAuth bearer.
pub fn build_client(ai_config: &AiConfig, mode: &ResolvedAuthMode) -> Result<Client, AiError> {
    if !ai_config.enabled {
        return Err(AiError::NotConfigured);
    }

    // genai's reqwest ships without a bundled rustls provider
    dbcrust_core::tls::install_default_crypto_provider();

    if let ResolvedAuthMode::ChatGptSubscription { access_token, .. } = mode {
        // No API-key preflight: auth is the OAuth bearer, and endpoint + adapter
        // are forced — the Codex backend only speaks the Responses API.
        let access = access_token.clone();
        let target_resolver = ServiceTargetResolver::from_resolver_fn(
            move |target: ServiceTarget| -> Result<ServiceTarget, genai::resolver::Error> {
                Ok(ServiceTarget {
                    endpoint: Endpoint::from_static(chatgpt_auth::CHATGPT_CODEX_BASE),
                    auth: AuthData::from_single(access.clone()),
                    model: ModelIden::new(AdapterKind::OpenAIResp, target.model.model_name.clone()),
                })
            },
        );
        return Client::builder()
            .with_service_target_resolver(target_resolver)
            .build()
            .map_err(|e| AiError::RequestFailed(e.to_string()));
    }

    // Pre-flight the API key: the auth resolver below maps failures to
    // Ok(None), so without this check a missing key surfaces later as a raw
    // provider error that never mentions `\ai setup`. Custom endpoints
    // (self-hosted gateways) may legitimately run keyless — skip for those.
    let has_custom_endpoint = ai_config
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some();
    let adapter = effective_provider(ai_config);
    if !has_custom_endpoint
        && key_storage::requires_api_key(adapter)
        && key_storage::resolve_api_key(adapter).is_err()
    {
        return Err(AiError::MissingApiKey(adapter.as_str().to_string()));
    }

    // Resolve API keys through dbcrust's own storage instead of genai's
    // default env-var lookup. Returning `Ok(None)` lets genai proceed without a
    // key (local providers like Ollama) or fall back to its own resolution.
    let auth_resolver = AuthResolver::from_resolver_fn(
        |model_iden: ModelIden| -> Result<Option<AuthData>, genai::resolver::Error> {
            match key_storage::resolve_api_key(model_iden.adapter_kind) {
                Ok(key) => Ok(Some(AuthData::from_single(key))),
                Err(_) => Ok(None),
            }
        },
    );

    let mut builder = Client::builder().with_auth_resolver(auth_resolver);

    // Override the endpoint for self-hosted / OpenAI-compatible gateways.
    if let Some(endpoint) = ai_config.endpoint.clone().filter(|s| !s.trim().is_empty()) {
        let target_resolver = ServiceTargetResolver::from_resolver_fn(
            move |mut target: ServiceTarget| -> Result<ServiceTarget, genai::resolver::Error> {
                target.endpoint = Endpoint::from_owned(endpoint.clone());
                Ok(target)
            },
        );
        builder = builder.with_service_target_resolver(target_resolver);
    }

    builder
        .build()
        .map_err(|e| AiError::RequestFailed(e.to_string()))
}

fn build_request(system_prompt: &str, messages: &[(MessageRole, String)]) -> ChatRequest {
    let mut req = ChatRequest::default().with_system(system_prompt);
    for (role, content) in messages {
        let msg = match role {
            MessageRole::System => ChatMessage::system(content.clone()),
            MessageRole::User => ChatMessage::user(content.clone()),
            MessageRole::Assistant => ChatMessage::assistant(content.clone()),
        };
        req = req.append_message(msg);
    }
    req
}

fn chat_options(ai_config: &AiConfig, mode: &ResolvedAuthMode) -> ChatOptions {
    match mode {
        ResolvedAuthMode::ApiKey => ChatOptions::default()
            .with_max_tokens(ai_config.max_tokens)
            .with_temperature(ai_config.temperature as f64),
        ResolvedAuthMode::ChatGptSubscription {
            account_id,
            session_id,
            ..
        } => {
            // The Codex backend rejects sampling parameters with
            // 400 "Unsupported parameter" (verified live for both
            // temperature and max_output_tokens) — send neither.
            ChatOptions::default().with_extra_headers(vec![
                ("chatgpt-account-id".to_string(), account_id.clone()),
                (
                    "OpenAI-Beta".to_string(),
                    "responses=experimental".to_string(),
                ),
                ("originator".to_string(), "dbcrust".to_string()),
                ("session_id".to_string(), session_id.clone()),
            ])
        }
    }
}

/// Provider silence budget: time to the first stream event (covers connect,
/// auth, and model spin-up), then a longer idle budget between events. A
/// stalled or silently-retrying transport must become a visible error, never
/// an indefinite hang.
const FIRST_EVENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
const IDLE_EVENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

async fn next_stream_event<S, T>(stream: &mut S, received_any: bool) -> Result<Option<T>, AiError>
where
    S: futures_util::Stream<Item = T> + Unpin,
{
    use futures_util::StreamExt;
    let budget = if received_any {
        IDLE_EVENT_TIMEOUT
    } else {
        FIRST_EVENT_TIMEOUT
    };
    tokio::time::timeout(budget, stream.next())
        .await
        .map_err(|_| {
            AiError::RequestFailed(format!(
                "no response from the provider after {}s",
                budget.as_secs()
            ))
        })
}

/// One agentic round-trip result, owned so the caller can re-append the tool
/// calls (which preserves provider thought signatures).
pub struct AgentStep {
    pub text: Option<String>,
    pub tool_calls: Vec<genai::chat::ToolCall>,
    /// Why the provider ended the round, when it says so. A token limit means a
    /// tool call may be incomplete.
    pub stop_reason: Option<genai::chat::StopReason>,
}

/// Execute a single tool-enabled chat round. The caller threads the growing
/// `ChatRequest` (system + history + tools) and appends the tool calls and
/// `ToolResponse`s before the next call.
///
/// Runs over a STREAMING request with `capture_tool_calls` enabled, then reads
/// the assembled tool calls from the stream end. This is deliberate: the
/// ChatGPT-subscription (Codex/OpenAIResp) backend is SSE-only and rejects
/// non-streaming `exec_chat`, and streaming-with-capture works for every API-key
/// provider too — so one path serves both. The captured tool calls retain their
/// `thought_signatures`, so re-appending them preserves Gemini's required
/// thought-signature ordering.
pub async fn run_agent_step(ai_config: &AiConfig, req: &ChatRequest) -> Result<AgentStep, AiError> {
    let mode = resolve_auth_mode(ai_config).await?;
    let client = build_client(ai_config, &mode)?;
    let opts = chat_options(ai_config, &mode).with_capture_tool_calls(true);
    let model = request_model(ai_config, &mode);
    let req = with_tool_strictness(req, request_adapter(ai_config, &mode));

    let chat_res = client
        .exec_chat_stream(model.as_str(), req, Some(&opts))
        .await
        .map_err(|e| AiError::RequestFailed(e.to_string()))?;

    let mut stream = chat_res.stream;
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut stop_reason = None;
    let mut received_any = false;
    while let Some(event) = next_stream_event(&mut stream, received_any).await? {
        received_any = true;
        match event {
            Ok(ChatStreamEvent::Chunk(chunk)) => text.push_str(&chunk.content),
            Ok(ChatStreamEvent::End(end)) => {
                stop_reason = end.captured_stop_reason.clone();
                if let Some(captured) = end.captured_into_tool_calls() {
                    tool_calls = captured;
                }
                break;
            }
            // Start / ReasoningChunk / ToolCallChunk / … carry no final text here;
            // the assembled tool calls arrive in End via capture_tool_calls.
            Ok(_) => {}
            Err(e) => return Err(AiError::RequestFailed(e.to_string())),
        }
    }

    let text = if text.trim().is_empty() {
        None
    } else {
        Some(text)
    };
    Ok(AgentStep {
        text,
        tool_calls,
        stop_reason,
    })
}

/// Non-streaming completion. Reusable for any AI task (not just SQL).
pub async fn generate(
    ai_config: &AiConfig,
    system_prompt: &str,
    messages: &[(MessageRole, String)],
) -> Result<AiResponse, AiError> {
    let mode = resolve_auth_mode(ai_config).await?;

    // The Codex backend is SSE-only — aggregate the stream for callers that
    // asked for a non-streaming completion.
    if matches!(mode, ResolvedAuthMode::ChatGptSubscription { .. }) {
        return generate_via_stream(ai_config, &mode, system_prompt, messages).await;
    }

    let client = build_client(ai_config, &mode)?;
    let req = build_request(system_prompt, messages);
    let opts = chat_options(ai_config, &mode);
    let model = request_model(ai_config, &mode);

    let res = client
        .exec_chat(model.as_str(), req, Some(&opts))
        .await
        .map_err(|e| AiError::RequestFailed(e.to_string()))?;

    Ok(AiResponse {
        content: res.first_text().unwrap_or_default().to_string(),
        model: ai_config.model.clone(),
    })
}

/// Run the streaming path and fold the deltas into one response (no terminal
/// output) — used where the backend does not accept non-streaming requests.
async fn generate_via_stream(
    ai_config: &AiConfig,
    mode: &ResolvedAuthMode,
    system_prompt: &str,
    messages: &[(MessageRole, String)],
) -> Result<AiResponse, AiError> {
    let client = build_client(ai_config, mode)?;
    let req = build_request(system_prompt, messages);
    let opts = chat_options(ai_config, mode);
    let model = request_model(ai_config, mode);

    let chat_res = client
        .exec_chat_stream(model.as_str(), req, Some(&opts))
        .await
        .map_err(|e| AiError::RequestFailed(e.to_string()))?;

    let mut stream = chat_res.stream;
    let mut content = String::new();
    let mut received_any = false;
    while let Some(event) = next_stream_event(&mut stream, received_any).await? {
        received_any = true;
        match event {
            Ok(ChatStreamEvent::Chunk(chunk)) => content.push_str(&chunk.content),
            Ok(ChatStreamEvent::End(_)) => break,
            Ok(_) => {}
            Err(e) => return Err(AiError::RequestFailed(e.to_string())),
        }
    }

    Ok(AiResponse {
        content,
        model: ai_config.model.clone(),
    })
}

/// Streaming completion. Sends [`AiStreamEvent`]s on `tx` as text arrives.
/// Reusable for any AI task (not just SQL).
pub async fn generate_stream(
    ai_config: &AiConfig,
    system_prompt: &str,
    messages: &[(MessageRole, String)],
    tx: mpsc::Sender<AiStreamEvent>,
) -> Result<(), AiError> {
    let mode = resolve_auth_mode(ai_config).await?;
    let client = build_client(ai_config, &mode)?;
    let req = build_request(system_prompt, messages);
    let opts = chat_options(ai_config, &mode);
    let model = request_model(ai_config, &mode);

    let chat_res = client
        .exec_chat_stream(model.as_str(), req, Some(&opts))
        .await
        .map_err(|e| AiError::RequestFailed(e.to_string()))?;

    let mut stream = chat_res.stream;
    let mut received_any = false;
    loop {
        let event = match next_stream_event(&mut stream, received_any).await {
            Ok(Some(event)) => event,
            Ok(None) => break,
            Err(e) => {
                // The consumer learns via the channel; the caller via Err.
                let _ = tx.send(AiStreamEvent::Error(e.to_string())).await;
                return Err(e);
            }
        };
        received_any = true;
        match event {
            Ok(ChatStreamEvent::Chunk(chunk)) => {
                let _ = tx.send(AiStreamEvent::TextDelta(chunk.content)).await;
            }
            Ok(ChatStreamEvent::End(_)) => {
                let _ = tx.send(AiStreamEvent::Done).await;
                return Ok(());
            }
            // Start / ReasoningChunk / other events carry no assistant text.
            Ok(_) => {}
            Err(e) => {
                let _ = tx.send(AiStreamEvent::Error(e.to_string())).await;
                return Err(AiError::RequestFailed(e.to_string()));
            }
        }
    }

    let _ = tx.send(AiStreamEvent::Done).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_providers_match_the_legacy_keychain_probe_list() {
        // `secrets::legacy::ai_keys` probes the old keychain entries from a
        // static list so `secrets`/`secrets_cli` need not depend on `ai`
        let names: Vec<&str> = suggested_providers()
            .into_iter()
            .map(|adapter| adapter.as_lower_str())
            .collect();
        assert_eq!(
            names,
            dbcrust_secrets::legacy::ai_keys::SUGGESTED_PROVIDER_NAMES
        );
    }

    #[test]
    fn test_suggested_providers_resolve() {
        // Guards against genai renaming the lowercase provider keys we pass to
        // AdapterKind::from_lower_str — every curated key must still resolve.
        let providers = suggested_providers();
        assert_eq!(
            providers.len(),
            12,
            "a curated provider key failed to resolve"
        );
        assert!(providers.contains(&AdapterKind::Anthropic));
        assert!(providers.contains(&AdapterKind::OpenAI));
    }

    #[test]
    fn test_provider_for_model_inference() {
        assert_eq!(
            provider_for_model("claude-sonnet-4-6"),
            AdapterKind::Anthropic
        );
        assert_eq!(provider_for_model("gpt-4o"), AdapterKind::OpenAI);
        // genai treats unrecognized model names as local Ollama models. For a
        // custom OpenAI-compatible endpoint, use `openai::model` or set `endpoint`.
        assert_eq!(provider_for_model("some-custom-model"), AdapterKind::Ollama);
    }

    #[test]
    fn test_build_client_disabled_is_not_configured() {
        let config = AiConfig {
            enabled: false,
            ..Default::default()
        };
        assert!(matches!(
            build_client(&config, &ResolvedAuthMode::ApiKey),
            Err(AiError::NotConfigured)
        ));
    }

    fn config_with(provider: &str, model: &str) -> AiConfig {
        AiConfig {
            enabled: true,
            provider: provider.to_string(),
            model: model.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_effective_provider() {
        // auto → inferred from model (legacy behavior)
        let config = config_with("auto", "claude-sonnet-4-6");
        assert!(explicit_provider(&config).is_none());
        assert_eq!(effective_provider(&config), AdapterKind::Anthropic);

        // explicit provider wins over the model name
        let config = config_with("groq", "llama-3.3-70b-versatile");
        assert_eq!(effective_provider(&config), AdapterKind::Groq);

        // invalid provider value falls back to inference, not a panic
        let config = config_with("not-a-provider", "gpt-4o");
        assert!(explicit_provider(&config).is_none());
        assert_eq!(effective_provider(&config), AdapterKind::OpenAI);
    }

    #[rstest::rstest]
    // auto: bare model passes through untouched
    #[case("auto", "gpt-4o", "gpt-4o")]
    // provider agrees with inference: no namespace needed
    #[case("anthropic", "claude-sonnet-4-6", "claude-sonnet-4-6")]
    // OpenAI family: gpt-5* infers OpenAIResp — must NOT be namespaced back
    // under openai:: or it loses the Responses API routing
    #[case("openai", "gpt-5.1", "gpt-5.1")]
    // provider disagrees with inference: force the namespace
    #[case("groq", "llama-3.3-70b-versatile", "groq::llama-3.3-70b-versatile")]
    // a user-supplied namespace always wins, even a conflicting one
    #[case(
        "openai",
        "anthropic::claude-sonnet-4-6",
        "anthropic::claude-sonnet-4-6"
    )]
    // genai 0.7.6 sends bare gemini-4* to the Interactions adapter; dbcrust
    // keeps it on Gemini (auto and explicit), where the `ai:gemini` key lives
    #[case("auto", "gemini-4-flash", "gemini::gemini-4-flash")]
    #[case("gemini", "gemini-4-flash", "gemini::gemini-4-flash")]
    #[case("auto", "gemini-2.5-pro", "gemini-2.5-pro")]
    #[case("gemini", "gemini-2.5-pro", "gemini-2.5-pro")]
    // an explicit gemini_ix provider or namespace still selects Interactions
    #[case("gemini_ix", "gemini-4-flash", "gemini-4-flash")]
    #[case("gemini_ix", "gemini-2.5-pro", "gemini_ix::gemini-2.5-pro")]
    #[case("auto", "gemini_ix::gemini-4-flash", "gemini_ix::gemini-4-flash")]
    #[case("auto", "gemini::gemini-4-flash", "gemini::gemini-4-flash")]
    fn test_qualified_model(#[case] provider: &str, #[case] model: &str, #[case] expected: &str) {
        assert_eq!(qualified_model(&config_with(provider, model)), expected);
    }

    #[test]
    fn test_default_model_for_prefix_inference() {
        // Where the curated default has a recognizable prefix, genai must infer
        // the same provider back — guards against typos in the curated ids.
        for adapter in [
            AdapterKind::Anthropic,
            AdapterKind::Gemini,
            AdapterKind::DeepSeek,
        ] {
            let model = default_model_for(adapter).unwrap();
            assert_eq!(provider_for_model(model), adapter, "default for {adapter}");
        }
        // OpenAI's default routes through the Responses API — same family.
        let model = default_model_for(AdapterKind::OpenAI).unwrap();
        assert!(same_provider(
            provider_for_model(model),
            AdapterKind::OpenAI
        ));
    }

    #[rstest::rstest]
    #[case("auto", "gemini-4-flash", AdapterKind::Gemini)]
    #[case("gemini", "gemini-4-flash", AdapterKind::Gemini)]
    #[case("auto", "gemini-2.5-pro", AdapterKind::Gemini)]
    #[case("gemini_ix", "gemini-4-flash", AdapterKind::GeminiIx)]
    #[case("gemini_ix", "gemini-2.5-pro", AdapterKind::GeminiIx)]
    #[case("auto", "gemini_ix::gemini-4-flash", AdapterKind::GeminiIx)]
    fn test_gemini_effective_provider_and_wire_adapter_agree(
        #[case] provider: &str,
        #[case] model: &str,
        #[case] expected: AdapterKind,
    ) {
        let config = config_with(provider, model);
        assert_eq!(effective_provider(&config), expected);
        // what genai will actually route the request to
        assert_eq!(
            request_adapter(&config, &ResolvedAuthMode::ApiKey),
            expected
        );
    }

    /// With the key stored only under `ai:gemini`, a bare `gemini-4*` model must
    /// pass the pre-flight and get that key from the auth resolver, and the
    /// service target genai resolves must be the Gemini adapter.
    #[test]
    fn test_gemini_4_uses_the_gemini_key_and_adapter() {
        // `resolve_api_key` falls back to the legacy `ai_keys.enc`, which
        // follows DBCRUST_CONFIG_DIR: never let it point at a real file.
        if std::env::var_os(dbcrust_secrets::paths::CONFIG_DIR_ENV).is_some() {
            return;
        }
        if key_storage::env_var_name(AdapterKind::Gemini)
            .is_some_and(|name| std::env::var_os(name).is_some())
            || key_storage::env_var_name(AdapterKind::GeminiIx)
                .is_some_and(|name| std::env::var_os(name).is_some())
        {
            return; // a developer's env var would mask the store lookup
        }
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            key_storage::store_api_key(
                AdapterKind::Gemini,
                "gemini-key",
                &key_storage::KeyStorageMethod::SecretStore,
            )
            .unwrap();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();

            for provider in ["auto", "gemini"] {
                let config = config_with(provider, "gemini-4-flash");
                let client = build_client(&config, &ResolvedAuthMode::ApiKey)
                    .expect("pre-flight must find the ai:gemini key");
                let target = rt
                    .block_on(client.resolve_service_target(qualified_model(&config).as_str()))
                    .unwrap();
                assert_eq!(target.model.adapter_kind, AdapterKind::Gemini);
                assert_eq!(target.auth.single_key_value().unwrap(), "gemini-key");
            }

            // Explicit Interactions needs its own `ai:gemini_ix` key.
            let config = config_with("gemini_ix", "gemini-4-flash");
            assert!(matches!(
                build_client(&config, &ResolvedAuthMode::ApiKey),
                Err(AiError::MissingApiKey(_))
            ));
            let config = config_with("auto", "gemini_ix::gemini-4-flash");
            assert!(matches!(
                build_client(&config, &ResolvedAuthMode::ApiKey),
                Err(AiError::MissingApiKey(_))
            ));
            key_storage::store_api_key(
                AdapterKind::GeminiIx,
                "ix-key",
                &key_storage::KeyStorageMethod::SecretStore,
            )
            .unwrap();
            for (provider, model) in [
                ("gemini_ix", "gemini-4-flash"),
                ("auto", "gemini_ix::gemini-4-flash"),
            ] {
                let config = config_with(provider, model);
                let client = build_client(&config, &ResolvedAuthMode::ApiKey).unwrap();
                let target = rt
                    .block_on(client.resolve_service_target(qualified_model(&config).as_str()))
                    .unwrap();
                assert_eq!(target.model.adapter_kind, AdapterKind::GeminiIx);
                assert_eq!(target.auth.single_key_value().unwrap(), "ix-key");
            }
        });
    }

    fn subscription_mode() -> ResolvedAuthMode {
        ResolvedAuthMode::ChatGptSubscription {
            access_token: "token".to_string(),
            account_id: "account".to_string(),
            session_id: "session".to_string(),
        }
    }

    fn agent_request() -> ChatRequest {
        ChatRequest::default()
            .append_message(ChatMessage::user("hi"))
            .with_tools(agent::agent_tools())
    }

    #[test]
    fn test_openai_resp_tools_are_sent_non_strict() {
        // API-key mode, gpt-5* → Responses; ChatGPT subscription → Responses
        for (config, mode) in [
            (config_with("auto", "gpt-5.1"), ResolvedAuthMode::ApiKey),
            (config_with("openai", "gpt-5.1"), ResolvedAuthMode::ApiKey),
            (config_with("auto", "gpt-5.5"), subscription_mode()),
            // the subscription pins Responses whatever the model name says
            (config_with("auto", "gpt-4o"), subscription_mode()),
        ] {
            let adapter = request_adapter(&config, &mode);
            assert_eq!(adapter, AdapterKind::OpenAIResp, "{}", config.model);
            let req = with_tool_strictness(&agent_request(), adapter);
            let tools = req.tools.as_ref().unwrap();
            assert_eq!(tools.len(), 4);
            assert!(tools.iter().all(|t| t.strict == Some(false)));
        }
    }

    #[test]
    fn test_other_adapters_keep_tools_unset() {
        for (provider, model) in [
            ("auto", "claude-sonnet-4-6"),
            ("auto", "gpt-4o"),
            ("auto", "gemini-2.5-pro"),
            ("groq", "llama-3.3-70b-versatile"),
        ] {
            let config = config_with(provider, model);
            let adapter = request_adapter(&config, &ResolvedAuthMode::ApiKey);
            assert_ne!(adapter, AdapterKind::OpenAIResp, "{model}");
            let req = with_tool_strictness(&agent_request(), adapter);
            assert!(req.tools.unwrap().iter().all(|t| t.strict.is_none()));
        }
    }

    #[test]
    fn test_explicit_tool_strictness_is_preserved() {
        let req =
            ChatRequest::default().with_tools(vec![genai::chat::Tool::new("t").with_strict(true)]);
        let req = with_tool_strictness(&req, AdapterKind::OpenAIResp);
        assert_eq!(req.tools.unwrap()[0].strict, Some(true));
    }

    /// Why the wire test cannot run safely here, if it cannot. reqwest honours
    /// the proxy variables (and, on macOS/Windows, the OS proxy settings, which
    /// do not always exempt loopback) and a real provider key in the environment
    /// wins over the in-memory store, so either would let the test's request
    /// leave loopback. Process env is never modified; the test skips.
    fn wire_test_skip_reason(adapters: &[AdapterKind]) -> Option<String> {
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            return Some("the OS proxy settings could apply".to_string());
        }
        const PROXY_VARS: &[&str] = &[
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ];
        for var in PROXY_VARS {
            if std::env::var_os(var).is_some() {
                return Some(format!("{var} is set"));
            }
        }
        for adapter in adapters {
            if let Some(var) = key_storage::env_var_name(*adapter)
                && std::env::var_os(var).is_some()
            {
                return Some(format!("{var} is set"));
            }
        }
        None
    }

    /// Run `run_agent_step` against a local one-shot HTTP server and return the
    /// JSON body the provider would have received. Loopback only, a fixture key
    /// only, and every wait is bounded. No external network.
    fn captured_agent_body(provider: &str, model: &str) -> serde_json::Value {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};
        const LIMIT: Duration = Duration::from_secs(10);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            // Bounded accept: a client that never connects must not hang us.
            let deadline = Instant::now() + LIMIT;
            let mut conn = loop {
                match listener.accept() {
                    Ok((conn, _)) => break conn,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return; // tx dropped: the test reports it
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            };
            conn.set_nonblocking(false).unwrap();
            conn.set_write_timeout(Some(LIMIT)).unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 8192];
            let body = loop {
                // One deadline for the whole exchange, not one per read.
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || conn.set_read_timeout(Some(left)).is_err() {
                    return;
                }
                let Ok(n) = conn.read(&mut buf) else { return };
                if n == 0 {
                    return; // closed before the body arrived
                }
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let len = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if data.len() >= split + 4 + len {
                        break data[split + 4..split + 4 + len].to_vec();
                    }
                }
            };
            let _ = tx.send(body);
            let _ = conn.write_all(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            );
        });

        let mut config = config_with(provider, model);
        config.endpoint = Some(format!("http://127.0.0.1:{port}/v1/"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        let body = dbcrust_secrets::with_store_override(store, || {
            let adapter = request_adapter(&config, &ResolvedAuthMode::ApiKey);
            key_storage::store_api_key(
                adapter,
                "test-key",
                &key_storage::KeyStorageMethod::SecretStore,
            )
            .unwrap();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            // The one-shot server answers 500; only the request matters. The
            // request itself is bounded too, so a failure cannot hang.
            let _ = rt.block_on(async {
                tokio::time::timeout(LIMIT, run_agent_step(&config, &agent_request())).await
            });
            rx.recv_timeout(LIMIT).expect("provider request body")
        });
        server.join().unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn test_agent_request_body_strict_flag_on_the_wire() {
        if let Some(reason) =
            wire_test_skip_reason(&[AdapterKind::OpenAIResp, AdapterKind::Anthropic])
        {
            eprintln!("skipping: {reason}; the test must only reach loopback with a fixture key");
            return;
        }
        // gpt-5* → Responses API: every tool carries an explicit strict:false
        let body = captured_agent_body("auto", "gpt-5.1");
        let tools = body["tools"].as_array().expect("tools in the body");
        assert_eq!(tools.len(), 4, "{body}");
        for tool in tools {
            assert_eq!(tool["strict"], serde_json::json!(false), "{tool}");
        }

        // Anthropic: the body is unchanged — no strict field at all
        let body = captured_agent_body("auto", "claude-sonnet-4-6");
        let tools = body["tools"].as_array().expect("tools in the body");
        assert_eq!(tools.len(), 4, "{body}");
        for tool in tools {
            assert!(tool.get("strict").is_none(), "{tool}");
        }
    }
}
