//! AI integration module for DBCrust.
//!
//! Provider and model handling is delegated to the [`genai`] crate, which
//! supports 25+ providers (OpenAI, Anthropic, Gemini, Ollama, Groq, DeepSeek,
//! xAI, OpenRouter, Z.AI, GitHub Copilot, …) over their native protocols.
//! dbcrust only supplies a model string, optional custom endpoint, and an
//! [`key_storage`]-backed credential resolver. [`route::resolve`] is the single
//! decision of where a request goes; everything else reads its result.
//!
//! The [`generate`] / [`generate_stream`] helpers are deliberately task-agnostic
//! so AI assistance can be reused beyond text-to-SQL (query optimization,
//! error explanation, etc.).

pub mod agent;
pub mod chatgpt_auth;
pub mod config;
pub mod conversation;
mod http;
pub mod key_storage;
pub mod model_listing;
pub mod prompt_templates;
mod provider_text;
pub mod route;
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

impl AiError {
    /// A failure reported by genai or reqwest on `route`. The variant holds
    /// only what [`provider_text::render`] makes of it (the provider's text with
    /// its URLs reduced, or for an endpoint that may hold credentials a summary
    /// of typed data), so `Display`, `Debug` and logs show no more than that.
    pub(crate) fn from_provider(err: &genai::Error, route: &route::AiRoute) -> Self {
        AiError::RequestFailed(provider_text::render(err, route))
    }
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

/// Whether two adapters are the same provider for routing purposes. OpenAI and
/// OpenAIResp are one provider: genai routes `gpt-5*`/`*codex*` models through
/// the Responses API (OpenAIResp), and forcing them back under an `openai::`
/// namespace would demote them to the legacy chat endpoint.
pub fn same_provider(a: AdapterKind, b: AdapterKind) -> bool {
    let openai_family = |k: AdapterKind| matches!(k, AdapterKind::OpenAI | AdapterKind::OpenAIResp);
    a == b || (openai_family(a) && openai_family(b))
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

/// Process inputs of a request that tests replace: the environment and legacy
/// files the key lookup reads, and the proxies of the HTTP client genai sends
/// with ([`http::client`]).
#[derive(Default)]
pub(crate) struct ClientInputs {
    pub keys: key_storage::KeySources,
    pub proxies: http::Proxies,
}

/// A genai client together with the route it was built for. The model handed
/// to genai comes from the same route the credentials were resolved for, so
/// the two cannot disagree. The fields are private and the client's resolvers
/// refuse any other adapter ([`ensure_routed_adapter`]): the credential it
/// holds is for that route only.
pub struct AiClient {
    client: Client,
    route: route::AiRoute,
}

impl AiClient {
    /// The explicit adapter + model of the request: genai never re-infers it.
    pub fn model_iden(&self) -> ModelIden {
        ModelIden::new(self.route.adapter, self.route.model.clone())
    }
}

/// Refuse to hand the route's credential to a request for another adapter.
fn ensure_routed_adapter(
    requested: AdapterKind,
    routed: AdapterKind,
) -> Result<(), genai::resolver::Error> {
    if requested == routed {
        return Ok(());
    }
    Err(genai::resolver::Error::Custom(format!(
        "this client was built for {}, not {}",
        routed.as_str(),
        requested.as_str()
    )))
}

/// Build a `genai` client for [`route::resolve`]'s route, wired to dbcrust's
/// credential chain (env → secret store → legacy, see
/// [`key_storage::find_key`]) and its endpoint override. In
/// ChatGPT-subscription mode the client instead targets the Codex backend with
/// the OAuth bearer. The key is resolved once, here.
pub fn build_client(ai_config: &AiConfig, mode: &ResolvedAuthMode) -> Result<AiClient, AiError> {
    build_client_with(ai_config, mode, &ClientInputs::default())
}

pub(crate) fn build_client_with(
    ai_config: &AiConfig,
    mode: &ResolvedAuthMode,
    inputs: &ClientInputs,
) -> Result<AiClient, AiError> {
    if !ai_config.enabled {
        return Err(AiError::NotConfigured);
    }

    let route = route::resolve(ai_config);
    // Before any credential: an unusable endpoint gets none.
    let endpoint = route.genai_endpoint()?;
    let adapter = route.adapter;
    let mut builder = Client::builder().with_reqwest(http::client(inputs.proxies)?);

    match (route.source, mode) {
        (
            route::RouteSource::Subscription,
            ResolvedAuthMode::ChatGptSubscription { access_token, .. },
        ) => {
            // No API-key preflight: auth is the OAuth bearer, and the endpoint
            // is forced — the Codex backend only speaks the Responses API.
            let access = access_token.clone();
            let endpoint =
                endpoint.unwrap_or_else(|| Endpoint::from_static(chatgpt_auth::CHATGPT_CODEX_BASE));
            let target_resolver = ServiceTargetResolver::from_resolver_fn(
                move |mut target: ServiceTarget| -> Result<ServiceTarget, genai::resolver::Error> {
                    ensure_routed_adapter(target.model.adapter_kind, adapter)?;
                    target.endpoint = endpoint.clone();
                    target.auth = AuthData::from_single(access.clone());
                    Ok(target)
                },
            );
            builder = builder.with_service_target_resolver(target_resolver);
        }
        (route::RouteSource::Subscription, ResolvedAuthMode::ApiKey)
        | (_, ResolvedAuthMode::ChatGptSubscription { .. }) => {
            return Err(AiError::RequestFailed(
                "the auth mode does not match the configured route".to_string(),
            ));
        }
        _ => {
            // Pre-flight the API key: without it a missing key surfaces later
            // as a raw provider error that never mentions `\ai setup`. A
            // custom endpoint (self-hosted gateway) may legitimately run
            // keyless, and some adapters authenticate another way (oMLX,
            // Bedrock's own token variable): there neither a missing key nor a
            // failing store stops the request, genai decides.
            let preflight = key_storage::preflight_requires_key(&route);
            let key = match key_storage::find_key_with(&route, &inputs.keys) {
                Ok(Some(found)) => {
                    found.note_use();
                    Some(found.expose().to_string())
                }
                Ok(None) if preflight => {
                    return Err(AiError::MissingApiKey(route.adapter.as_str().to_string()));
                }
                Ok(None) => None,
                Err(e) if preflight => return Err(e),
                Err(e) => {
                    tracing::debug!("API key unavailable for {}: {e}", route.adapter);
                    None
                }
            };

            // `None` lets genai proceed without a key (local providers) or
            // fall back to its own resolution.
            builder = builder.with_auth_resolver(AuthResolver::from_resolver_fn(
                move |requested: ModelIden| -> Result<Option<AuthData>, genai::resolver::Error> {
                    ensure_routed_adapter(requested.adapter_kind, adapter)?;
                    Ok(key.clone().map(AuthData::from_single))
                },
            ));

            // Override the endpoint for self-hosted / OpenAI-compatible gateways.
            if let Some(endpoint) = endpoint {
                builder = builder.with_service_target_resolver(
                    ServiceTargetResolver::from_resolver_fn(
                        move |mut target: ServiceTarget| -> Result<ServiceTarget, genai::resolver::Error> {
                            target.endpoint = endpoint.clone();
                            Ok(target)
                        },
                    ),
                );
            }
        }
    }

    let client = builder
        .build()
        .map_err(|e| AiError::from_provider(&e, &route))?;
    Ok(AiClient { client, route })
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
    run_agent_step_with(ai_config, req, &ClientInputs::default()).await
}

pub(crate) async fn run_agent_step_with(
    ai_config: &AiConfig,
    req: &ChatRequest,
    inputs: &ClientInputs,
) -> Result<AgentStep, AiError> {
    let mode = resolve_auth_mode(ai_config).await?;
    let prepared = build_client_with(ai_config, &mode, inputs)?;
    let opts = chat_options(ai_config, &mode).with_capture_tool_calls(true);
    let req = with_tool_strictness(req, prepared.route.adapter);

    let chat_res = prepared
        .client
        .exec_chat_stream(prepared.model_iden(), req, Some(&opts))
        .await
        .map_err(|e| AiError::from_provider(&e, &prepared.route))?;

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
            Err(e) => return Err(AiError::from_provider(&e, &prepared.route)),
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
    generate_with(ai_config, system_prompt, messages, &ClientInputs::default()).await
}

pub(crate) async fn generate_with(
    ai_config: &AiConfig,
    system_prompt: &str,
    messages: &[(MessageRole, String)],
    inputs: &ClientInputs,
) -> Result<AiResponse, AiError> {
    let mode = resolve_auth_mode(ai_config).await?;

    // The Codex backend is SSE-only — aggregate the stream for callers that
    // asked for a non-streaming completion.
    if matches!(mode, ResolvedAuthMode::ChatGptSubscription { .. }) {
        return generate_via_stream(ai_config, &mode, system_prompt, messages, inputs).await;
    }

    let prepared = build_client_with(ai_config, &mode, inputs)?;
    let req = build_request(system_prompt, messages);
    let opts = chat_options(ai_config, &mode);

    let res = prepared
        .client
        .exec_chat(prepared.model_iden(), req, Some(&opts))
        .await
        .map_err(|e| AiError::from_provider(&e, &prepared.route))?;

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
    inputs: &ClientInputs,
) -> Result<AiResponse, AiError> {
    let prepared = build_client_with(ai_config, mode, inputs)?;
    let req = build_request(system_prompt, messages);
    let opts = chat_options(ai_config, mode);

    let chat_res = prepared
        .client
        .exec_chat_stream(prepared.model_iden(), req, Some(&opts))
        .await
        .map_err(|e| AiError::from_provider(&e, &prepared.route))?;

    let mut stream = chat_res.stream;
    let mut content = String::new();
    let mut received_any = false;
    while let Some(event) = next_stream_event(&mut stream, received_any).await? {
        received_any = true;
        match event {
            Ok(ChatStreamEvent::Chunk(chunk)) => content.push_str(&chunk.content),
            Ok(ChatStreamEvent::End(_)) => break,
            Ok(_) => {}
            Err(e) => return Err(AiError::from_provider(&e, &prepared.route)),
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
    generate_stream_with(
        ai_config,
        system_prompt,
        messages,
        tx,
        &ClientInputs::default(),
    )
    .await
}

pub(crate) async fn generate_stream_with(
    ai_config: &AiConfig,
    system_prompt: &str,
    messages: &[(MessageRole, String)],
    tx: mpsc::Sender<AiStreamEvent>,
    inputs: &ClientInputs,
) -> Result<(), AiError> {
    let mode = resolve_auth_mode(ai_config).await?;
    let prepared = build_client_with(ai_config, &mode, inputs)?;
    let req = build_request(system_prompt, messages);
    let opts = chat_options(ai_config, &mode);

    let chat_res = prepared
        .client
        .exec_chat_stream(prepared.model_iden(), req, Some(&opts))
        .await
        .map_err(|e| AiError::from_provider(&e, &prepared.route))?;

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
                // what the consumer is sent is the rendered text, never genai's
                let text = provider_text::render(&e, &prepared.route);
                let _ = tx.send(AiStreamEvent::Error(text.clone())).await;
                return Err(AiError::RequestFailed(text));
            }
        }
    }

    let _ = tx.send(AiStreamEvent::Done).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key_storage::{KeyStorageMethod, store_api_key};
    use crate::route::{RouteSource, resolve};
    use dbcrust_secrets::testing::FaultyBackend;
    use dbcrust_secrets::{MemoryBackend, SecretError, SecretStore, with_store_override};
    use std::sync::Arc;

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

    fn subscription_config(model: &str) -> AiConfig {
        AiConfig {
            auth_method: AiAuthMethod::ChatgptSubscription,
            ..config_with("auto", model)
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn no_legacy(_: &str) -> Option<String> {
        None
    }

    /// Key sources that read neither the process environment nor the shared
    /// legacy `ai_keys.enc`: a developer's real key cannot reach a test.
    pub(crate) const NO_KEY_SOURCES: key_storage::KeySources = key_storage::KeySources {
        env: no_env,
        legacy: no_legacy,
    };

    /// Inputs that never read the process environment and never go through a
    /// proxy: a developer's real key or proxy settings cannot reach a test.
    fn test_inputs() -> ClientInputs {
        dbcrust_core::tls::install_default_crypto_provider();
        ClientInputs {
            keys: NO_KEY_SOURCES,
            proxies: http::Proxies::Off,
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// The service target genai resolves for a built client: what a request
    /// would be sent to, with which adapter and key.
    fn target_of(prepared: &AiClient) -> ServiceTarget {
        runtime()
            .block_on(
                prepared
                    .client
                    .resolve_service_target(prepared.model_iden()),
            )
            .unwrap()
    }

    fn built(config: &AiConfig) -> Result<AiClient, AiError> {
        build_client_with(config, &ResolvedAuthMode::ApiKey, &test_inputs())
    }

    fn with_keys<R>(keys: &[(AdapterKind, &str)], f: impl FnOnce() -> R) -> R {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            for (adapter, key) in keys {
                store_api_key(*adapter, key, &KeyStorageMethod::SecretStore).unwrap();
            }
            f()
        })
    }

    fn key_of(target: &ServiceTarget) -> String {
        match &target.auth {
            AuthData::Key(key) => key.clone(),
            _ => panic!("no resolved key"),
        }
    }

    #[test]
    fn the_key_setup_stores_for_openai_serves_gpt5_requests() {
        // `\ai setup` stores `ai:openai`; genai sends gpt-5* to OpenAIResp.
        // The pre-flight and the request must look in the same place.
        with_keys(&[(AdapterKind::OpenAI, "k-openai")], || {
            for (provider, model) in [("openai", "gpt-5.1"), ("auto", "gpt-5.1")] {
                let prepared = built(&config_with(provider, model)).unwrap();
                assert_eq!(prepared.route.adapter, AdapterKind::OpenAIResp);
                let target = target_of(&prepared);
                assert_eq!(target.model.adapter_kind, AdapterKind::OpenAIResp);
                assert_eq!(key_of(&target), "k-openai");
            }
        });
    }

    #[test]
    fn the_exact_adapters_key_wins_over_its_sibling() {
        with_keys(
            &[
                (AdapterKind::OpenAI, "k-openai"),
                (AdapterKind::OpenAIResp, "k-resp"),
            ],
            || {
                let target = target_of(&built(&config_with("openai", "gpt-5.1")).unwrap());
                assert_eq!(key_of(&target), "k-resp");
                let target = target_of(&built(&config_with("openai", "gpt-4o")).unwrap());
                assert_eq!(target.model.adapter_kind, AdapterKind::OpenAI);
                assert_eq!(key_of(&target), "k-openai");
            },
        );
    }

    #[test]
    fn a_missing_key_names_the_route_not_the_configured_provider() {
        with_keys(&[(AdapterKind::Anthropic, "k-anthropic")], || {
            // the model's namespace decides: a Groq request needs a Groq key
            let config = config_with("anthropic", "groq::llama-3.3-70b-versatile");
            match built(&config) {
                Err(AiError::MissingApiKey(name)) => assert_eq!(name, "Groq"),
                other => panic!("{:?}", other.map(|c| c.route)),
            }
            // and the namespace's own key serves it
            let target =
                target_of(&built(&config_with("openai", "anthropic::claude-sonnet-4-6")).unwrap());
            assert_eq!(target.model.adapter_kind, AdapterKind::Anthropic);
            assert_eq!(key_of(&target), "k-anthropic");
        });
    }

    #[test]
    fn a_locked_store_is_reported_as_locked() {
        let faulty = Arc::new(FaultyBackend::new(MemoryBackend::new()));
        faulty.fail_get_with(SecretError::Locked("passphrase needed".to_string()));
        let store = Arc::new(SecretStore::with_backend(faulty, None));
        with_store_override(store, || {
            match built(&config_with("openai", "gpt-5.1")) {
                Err(AiError::KeyStorageError(message)) => {
                    assert!(message.contains("locked"), "{message}")
                }
                other => panic!("{:?}", other.map(|c| c.route)),
            }
            // a custom endpoint may be keyless: it still builds
            let mut config = config_with("openai", "gpt-5.1");
            config.endpoint = Some("http://gw.invalid/v1/".to_string());
            assert!(built(&config).is_ok());
        });
    }

    #[test]
    fn a_custom_endpoint_does_not_send_a_sibling_key() {
        with_keys(&[(AdapterKind::OpenAI, "k-openai")], || {
            let mut config = config_with("openai", "gpt-5.1");
            config.endpoint = Some("http://gw.invalid/v1/".to_string());
            let prepared = built(&config).unwrap();
            let target = target_of(&prepared);
            assert_eq!(target.endpoint.base_url(), "http://gw.invalid/v1/");
            assert!(
                !matches!(&target.auth, AuthData::Key(key) if key == "k-openai"),
                "the sibling's key must not go to a gateway"
            );
        });
        with_keys(&[(AdapterKind::OpenAIResp, "k-resp")], || {
            let mut config = config_with("openai", "gpt-5.1");
            config.endpoint = Some("http://gw.invalid/v1/".to_string());
            assert_eq!(key_of(&target_of(&built(&config).unwrap())), "k-resp");
        });
    }

    #[test]
    fn a_client_refuses_to_authenticate_another_adapter() {
        let resolve_as = |prepared: &AiClient, adapter: AdapterKind| {
            runtime().block_on(
                prepared
                    .client
                    .resolve_service_target(ModelIden::new(adapter, "some-model")),
            )
        };
        let assert_refused = |prepared: &AiClient, adapter: AdapterKind| {
            let error = resolve_as(prepared, adapter).expect_err("another adapter");
            assert!(
                error.to_string().contains("this client was built for"),
                "{error}"
            );
        };
        with_keys(&[(AdapterKind::OpenAI, "k-openai")], || {
            // keyed, and keyless (genai would fall back to its own env lookup)
            for model in ["gpt-4o", "llama3.1"] {
                let prepared = built(&config_with("auto", model)).unwrap();
                assert!(resolve_as(&prepared, prepared.route.adapter).is_ok());
                // the same family is another adapter too
                for other in [AdapterKind::Anthropic, AdapterKind::OpenAIResp] {
                    assert_refused(&prepared, other);
                }
            }
            // the subscription bearer, which Z.AI would send to its own host
            let mode = ResolvedAuthMode::ChatGptSubscription {
                access_token: "bearer".to_string(),
                account_id: "account".to_string(),
                session_id: "session".to_string(),
            };
            let prepared =
                build_client_with(&subscription_config("gpt-5.5"), &mode, &test_inputs()).unwrap();
            for other in [AdapterKind::Zai, AdapterKind::OpenAI] {
                assert_refused(&prepared, other);
            }
        });
    }

    #[test]
    fn typo_namespace_keeps_todays_wire_route() {
        // genai sends an unknown namespace to Ollama (local). A prompt that
        // stays local today must not start going to a remote provider because
        // `ai.provider` is openai.
        with_keys(&[(AdapterKind::OpenAI, "k-openai")], || {
            for provider in ["auto", "openai"] {
                let prepared = built(&config_with(provider, "typo::gpt-5.1")).unwrap();
                assert_eq!(prepared.route.adapter, AdapterKind::Ollama);
                let target = target_of(&prepared);
                assert_eq!(target.model.adapter_kind, AdapterKind::Ollama);
                assert!(
                    !matches!(&target.auth, AuthData::Key(key) if key == "k-openai"),
                    "the OpenAI key must not go to the local route"
                );
            }
        });
    }

    #[test]
    fn subscription_targets_the_codex_backend_without_any_key() {
        // an empty store and no env: only the OAuth bearer is used
        with_keys(&[], || {
            let mode = ResolvedAuthMode::ChatGptSubscription {
                access_token: "bearer".to_string(),
                account_id: "account".to_string(),
                session_id: "session".to_string(),
            };
            let mut config = subscription_config("gpt-5.5");
            config.provider = "anthropic".to_string();
            config.endpoint = Some("http://gw.invalid/v1/".to_string());
            let prepared = build_client_with(&config, &mode, &test_inputs()).unwrap();
            assert_eq!(prepared.route.source, RouteSource::Subscription);
            let target = target_of(&prepared);
            assert_eq!(target.model.adapter_kind, AdapterKind::OpenAIResp);
            assert_eq!(target.endpoint.base_url(), chatgpt_auth::CHATGPT_CODEX_BASE);
            assert_eq!(key_of(&target), "bearer");

            // a mode that does not match the config is refused, not guessed
            assert!(build_client_with(&config, &ResolvedAuthMode::ApiKey, &test_inputs()).is_err());
            assert!(
                build_client_with(&config_with("auto", "gpt-4o"), &mode, &test_inputs()).is_err()
            );
        });
    }

    /// With the key stored only under `ai:gemini`, a bare `gemini-4*` model
    /// must pass the pre-flight and the service target genai resolves must be
    /// the Gemini adapter with that key; Interactions shares the credential.
    #[test]
    fn test_gemini_4_uses_the_gemini_key_and_adapter() {
        with_keys(&[(AdapterKind::Gemini, "gemini-key")], || {
            for provider in ["auto", "gemini"] {
                let prepared = built(&config_with(provider, "gemini-4-flash")).unwrap();
                let target = target_of(&prepared);
                assert_eq!(target.model.adapter_kind, AdapterKind::Gemini);
                assert_eq!(key_of(&target), "gemini-key");
            }
            // Interactions is the same Google credential
            for (provider, model) in [
                ("gemini_ix", "gemini-4-flash"),
                ("auto", "gemini_ix::gemini-4-flash"),
            ] {
                let prepared = built(&config_with(provider, model)).unwrap();
                let target = target_of(&prepared);
                assert_eq!(target.model.adapter_kind, AdapterKind::GeminiIx);
                assert_eq!(key_of(&target), "gemini-key");
            }
        });
        with_keys(&[(AdapterKind::GeminiIx, "ix-key")], || {
            let target = target_of(&built(&config_with("gemini_ix", "gemini-4-flash")).unwrap());
            assert_eq!(key_of(&target), "ix-key");
        });
    }

    fn agent_request() -> ChatRequest {
        ChatRequest::default()
            .append_message(ChatMessage::user("hi"))
            .with_tools(agent::agent_tools())
    }

    #[test]
    fn test_openai_resp_tools_are_sent_non_strict() {
        // API-key mode, gpt-5* → Responses; ChatGPT subscription → Responses
        for config in [
            config_with("auto", "gpt-5.1"),
            config_with("openai", "gpt-5.1"),
            subscription_config("gpt-5.5"),
            // the subscription pins Responses whatever the model name says
            subscription_config("gpt-4o"),
        ] {
            let adapter = resolve(&config).adapter;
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
            let adapter = resolve(&config_with(provider, model)).adapter;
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

    /// Run `run_agent_step` against a local one-shot HTTP server and return the
    /// JSON body the provider would have received. Loopback only, a fixture key
    /// only, no proxy (the client is built with `no_proxy`) and the process
    /// environment is never read for a key; every wait is bounded.
    fn captured_agent_body(provider: &str, model: &str) -> serde_json::Value {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};
        const LIMIT: Duration = Duration::from_secs(60);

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
        let body = with_keys(&[(resolve(&config).adapter, "test-key")], || {
            let rt = runtime();
            // The one-shot server answers 500; only the request matters. The
            // request itself is bounded too, so a failure cannot hang.
            let _ = rt.block_on(async {
                tokio::time::timeout(
                    LIMIT,
                    run_agent_step_with(&config, &agent_request(), &test_inputs()),
                )
                .await
            });
            rx.recv_timeout(LIMIT).expect("provider request body")
        });
        server.join().unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn test_agent_request_body_strict_flag_on_the_wire() {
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

    /// A loopback server that answers one request with `reply` and returns the
    /// head of what it received (`None` if nothing arrived before `stop` was
    /// set or the limit passed). Bounded: it never waits more than ten seconds.
    fn serve_one(
        reply: Vec<u8>,
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<Option<String>>,
    ) {
        serve_one_with(move |_| reply)
    }

    /// [`serve_one`] with a reply built from the port the server got, for a
    /// provider that echoes the URL it was called on.
    fn serve_one_with(
        reply: impl FnOnce(u16) -> Vec<u8> + Send + 'static,
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<Option<String>>,
    ) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut conn = loop {
                match listener.accept() {
                    Ok((conn, _)) => break conn,
                    Err(_) if flag.load(Ordering::SeqCst) || Instant::now() >= deadline => {
                        return None;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            };
            conn.set_nonblocking(false).ok()?;
            conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
            conn.set_write_timeout(Some(Duration::from_secs(5))).ok()?;
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            // the head, then the body its Content-Length announces: replying
            // (and closing) with request bytes unread resets the connection on
            // Windows and macOS before the client has read the answer
            let mut total = None;
            loop {
                if total.is_none()
                    && let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    total = Some(end + 4 + length);
                }
                if total.is_some_and(|t| data.len() >= t) {
                    break;
                }
                let n = conn.read(&mut buf).ok()?;
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
            }
            let _ = conn.write_all(&reply(port));
            Some(String::from_utf8_lossy(&data).to_string())
        });
        (port, stop, handle)
    }

    /// genai 0.7.6 ignores an endpoint override when it builds a Z.AI chat
    /// request (it replaces the target's endpoint) and a Baidu one, except
    /// `baidu-coding-anthropic`, which goes through `AnthropicAdapter` and uses
    /// the endpoint it is given. Z.AI's model listing would honour the override
    /// (so it sends nothing here); Baidu's list is static and sends nothing.
    /// The wire rows are what a genai upgrade can change: if one fails,
    /// `chat_ignores_endpoint_override` must be revisited.
    ///
    /// Loopback only, fixture keys, no proxy from the environment. Requests
    /// for any non-loopback host go through an explicit loopback "proxy" that
    /// records the request line (`CONNECT host:port`) and refuses it, whatever
    /// the scheme, so nothing leaves the machine.
    #[test]
    fn endpoint_override_is_ignored_by_genai() {
        use std::sync::atomic::Ordering;
        const REFUSE: &[u8] =
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        dbcrust_core::tls::install_default_crypto_provider();

        // (model, adapter, the chat request goes to the provider's own host)
        for (model, adapter, own_host) in [
            (
                "zai_coding::glm-4.6",
                AdapterKind::Zai,
                Some("api.z.ai:443"),
            ),
            (
                "baidu::ernie-4.5-8k",
                AdapterKind::Baidu,
                Some("qianfan.baidubce.com:443"),
            ),
            (
                "baidu-coding-openai::x",
                AdapterKind::Baidu,
                Some("qianfan.baidubce.com:443"),
            ),
            // the one Baidu namespace that reaches the gateway
            ("baidu-coding-anthropic::x", AdapterKind::Baidu, None),
        ] {
            let (gateway_port, gateway_stop, gateway) = serve_one(REFUSE.to_vec());
            let (proxy_port, proxy_stop, proxy) = serve_one(REFUSE.to_vec());

            // `provider = "anthropic"` and a custom endpoint, as in the report
            let mut config = config_with("anthropic", model);
            config.endpoint = Some(format!("http://127.0.0.1:{gateway_port}/v1/"));
            let route = resolve(&config);
            assert_eq!(route.adapter, adapter, "{model}");
            assert_eq!(route.endpoint_is_ignored(), own_host.is_some(), "{model}");

            let inputs = proxied_inputs(proxy_port);

            with_keys(&[(adapter, "fixture-key")], || {
                let rt = runtime();
                // 1. listing: Z.AI is refused before any request, Baidu's
                // static list answers without one
                let listing = rt.block_on(model_listing::list_models_with(&route, &inputs));
                if adapter == AdapterKind::Zai {
                    let err = listing.unwrap_err();
                    assert!(
                        err.to_string().contains("always uses its own endpoint"),
                        "{err}"
                    );
                } else {
                    assert!(!listing.expect("static list").is_empty(), "{model}");
                }
                // 2. the chat request goes where genai sends it
                let prepared =
                    build_client_with(&config, &ResolvedAuthMode::ApiKey, &inputs).unwrap();
                let chat = rt.block_on(async {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(60),
                        prepared
                            .client
                            .exec_chat(prepared.model_iden(), agent_request(), None),
                    )
                    .await
                });
                assert!(matches!(chat, Ok(Err(_))), "{model}: {chat:?}");
            });

            proxy_stop.store(true, Ordering::SeqCst);
            gateway_stop.store(true, Ordering::SeqCst);
            let proxied = proxy.join().unwrap();
            let at_gateway = gateway.join().unwrap();
            match own_host {
                Some(host) => {
                    assert_eq!(at_gateway, None, "{model}: the gateway must see nothing");
                    let head =
                        proxied.unwrap_or_else(|| panic!("{model}: no chat request was made"));
                    assert!(
                        head.starts_with(&format!("CONNECT {host} HTTP/1.1")),
                        "{model}: {head}"
                    );
                }
                None => {
                    assert_eq!(proxied, None, "{model}: nothing may leave the machine");
                    let head =
                        at_gateway.unwrap_or_else(|| panic!("{model}: the gateway got nothing"));
                    assert!(head.starts_with("POST /v1/messages "), "{model}: {head}");
                    assert!(
                        head.to_ascii_lowercase().contains("x-api-key: fixture-key"),
                        "{model}: {head}"
                    );
                }
            }
        }
    }

    /// The control for the test above: on an adapter that does honour the
    /// override, listing reaches the gateway, with the stored key.
    #[test]
    fn listing_reaches_the_gateway_for_adapters_that_honour_the_override() {
        use std::sync::atomic::Ordering;
        let json = br#"{"data":[{"id":"gateway-model"}]}"#;
        let mut reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            json.len()
        )
        .into_bytes();
        reply.extend_from_slice(json);
        let (port, stop, gateway) = serve_one(reply);

        let mut config = config_with("openai", "gpt-4o");
        config.endpoint = Some(format!("http://127.0.0.1:{port}/v1/"));
        let route = resolve(&config);
        assert!(!route.endpoint_is_ignored());
        let names = with_keys(&[(route.adapter, "fixture-key")], || {
            runtime()
                .block_on(model_listing::list_models_with(&route, &test_inputs()))
                .unwrap()
        });
        assert_eq!(names, vec!["gateway-model".to_string()]);
        stop.store(true, Ordering::SeqCst);
        let head = gateway.join().unwrap().expect("the gateway got a request");
        assert!(head.starts_with("GET /v1/models "), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer fixture-key"),
            "{head}"
        );
    }

    /// Test inputs whose HTTP client sends every non-loopback request to the
    /// loopback "proxy" on `proxy_port`: it sees the absolute URL a plain-HTTP
    /// request was built for, and nothing leaves the machine.
    fn proxied_inputs(proxy_port: u16) -> ClientInputs {
        ClientInputs {
            keys: NO_KEY_SOURCES,
            proxies: http::Proxies::Loopback(proxy_port),
        }
    }

    /// The head of the one request `run` makes through the loopback proxy.
    fn proxied_request(
        run: impl FnOnce(&ClientInputs, &tokio::runtime::Runtime),
    ) -> Option<String> {
        use std::sync::atomic::Ordering;
        const REFUSE: &[u8] =
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (port, stop, proxy) = serve_one(REFUSE.to_vec());
        run(&proxied_inputs(port), &runtime());
        stop.store(true, Ordering::SeqCst);
        proxy.join().unwrap()
    }

    /// genai appends paths to the endpoint by string concatenation in most
    /// places (`{base_url}models`), so a slash-less `http://gateway` would send
    /// the key to the host `gatewaymodels`. Whatever the spelling, the listing
    /// and the chat request go to the configured host, under its path.
    #[rstest::rstest]
    #[case("openai", "gpt-4o", "models", "chat/completions")]
    #[case("openai_resp", "gpt-5.1", "models", "responses")]
    #[case("anthropic", "claude-sonnet-4-6", "models", "messages")]
    #[case("ollama", "llama3.1", "api/tags", "api/chat")]
    #[case("cohere", "command-r-plus", "models", "chat")]
    fn every_endpoint_spelling_reaches_the_configured_host(
        #[case] provider: &str,
        #[case] model: &str,
        #[case] list_path: &str,
        #[case] chat_path: &str,
    ) {
        dbcrust_core::tls::install_default_crypto_provider();
        for (endpoint, base) in [
            ("http://gateway.invalid", "http://gateway.invalid/"),
            ("http://gateway.invalid/", "http://gateway.invalid/"),
            ("http://gateway.invalid/v1", "http://gateway.invalid/v1/"),
            ("http://gateway.invalid/v1/", "http://gateway.invalid/v1/"),
            // the URL parser reads this as `http://gateway.invalid/`
            ("http:gateway.invalid", "http://gateway.invalid/"),
            (
                "  HTTP://Gateway.invalid/v1#frag ",
                "http://gateway.invalid/v1/",
            ),
        ] {
            let mut config = config_with(provider, model);
            config.endpoint = Some(endpoint.to_string());
            let route = resolve(&config);
            with_keys(&[(route.adapter, "fixture-key")], || {
                let head = proxied_request(|inputs, rt| {
                    let _ = rt.block_on(model_listing::list_models_with(&route, inputs));
                })
                .unwrap_or_else(|| panic!("{provider} {endpoint}: no listing request"));
                let line = format!("GET {base}{list_path} HTTP/1.1");
                assert!(head.starts_with(&line), "{endpoint}: {head}");

                let head = proxied_request(|inputs, rt| {
                    let prepared =
                        build_client_with(&config, &ResolvedAuthMode::ApiKey, inputs).unwrap();
                    let _ = rt.block_on(async {
                        tokio::time::timeout(
                            std::time::Duration::from_secs(60),
                            prepared
                                .client
                                .exec_chat(prepared.model_iden(), agent_request(), None),
                        )
                        .await
                    });
                })
                .unwrap_or_else(|| panic!("{provider} {endpoint}: no chat request"));
                let line = format!("POST {base}{chat_path} HTTP/1.1");
                assert!(head.starts_with(&line), "{endpoint}: {head}");
            });
        }
    }

    fn redirect_reply(status: &str, location: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    #[derive(Debug, Clone, Copy)]
    enum Sent {
        Chat,
        Stream,
        Listing,
    }

    /// A gateway that redirects to another origin gets the key; the other
    /// origin gets no request at all. reqwest's default policy would follow,
    /// keeping `x-api-key` and `x-goog-api-key`.
    #[rstest::rstest]
    fn a_redirect_to_another_origin_is_not_followed(
        #[values(
            ("anthropic", "claude-sonnet-4-6", "x-api-key: fixture-key"),
            ("gemini", "gemini-2.5-pro", "x-goog-api-key: fixture-key"),
            ("openai", "gpt-4o", "authorization: bearer fixture-key"),
            ("openai", "gpt-5.1", "authorization: bearer fixture-key"),
        )]
        provider: (&str, &str, &str),
        #[values(Sent::Chat, Sent::Stream, Sent::Listing)] sent: Sent,
        #[values("302 Found", "307 Temporary Redirect")] status: &str,
        // another port, or only another host name
        #[values("127.0.0.1", "localhost")] other_host: &str,
    ) {
        use std::sync::atomic::Ordering;
        let (provider, model, header) = provider;

        let (other_port, other_stop, other) = serve_one(Vec::new());
        let location = format!("http://{other_host}:{other_port}/elsewhere");
        let (port, stop, gateway) = serve_one(redirect_reply(status, &location));

        let mut config = config_with(provider, model);
        config.endpoint = Some(format!("http://127.0.0.1:{port}/v1/"));
        let route = resolve(&config);
        let error = with_keys(&[(route.adapter, "fixture-key")], || {
            runtime().block_on(async {
                let inputs = test_inputs();
                let request = async {
                    let built =
                        || build_client_with(&config, &ResolvedAuthMode::ApiKey, &inputs).unwrap();
                    match sent {
                        Sent::Chat => {
                            let prepared = built();
                            prepared
                                .client
                                .exec_chat(prepared.model_iden(), agent_request(), None)
                                .await
                                .err()
                                .map(|e| e.to_string())
                        }
                        Sent::Stream => run_agent_step_with(&config, &agent_request(), &inputs)
                            .await
                            .err()
                            .map(|e| e.to_string()),
                        Sent::Listing => model_listing::list_models_with(&route, &inputs)
                            .await
                            .err()
                            .map(|e| e.to_string()),
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(10), request)
                    .await
                    .expect("a bounded request")
            })
        });
        let error = error.expect("a refused redirect is an error");
        assert!(!error.contains("fixture-key"), "{error}");

        stop.store(true, Ordering::SeqCst);
        other_stop.store(true, Ordering::SeqCst);
        let head = gateway.join().unwrap().expect("the gateway got a request");
        assert!(head.to_ascii_lowercase().contains(header), "{head}");
        assert_eq!(other.join().unwrap(), None, "the redirect was followed");
    }

    /// A refused redirect is rendered like any other failure. The gateway's
    /// `Location` repeats the endpoint's secrets: with an endpoint that is not
    /// plain only the summary is shown, with a plain one both URLs are cut to
    /// their origin. The other origin never gets a request.
    #[rstest::rstest]
    #[case::userinfo("http://user:FIXTUREPW@127.0.0.1:{p}/v1/", false)]
    #[case::path_and_query("http://127.0.0.1:{p}/FIXTUREPATH/v1/?key=FIXTUREKEY", false)]
    #[case::plain("http://127.0.0.1:{p}/v1/", true)]
    fn a_refused_redirect_shows_no_more_of_the_endpoint(
        #[case] template: &str,
        #[case] plain: bool,
        #[values("302 Found", "307 Temporary Redirect")] status: &str,
    ) {
        use std::sync::atomic::Ordering;
        for entry in ENTRIES {
            let (other_port, other_stop, other) = serve_one(Vec::new());
            let location =
                format!("http://127.0.0.1:{other_port}/FIXTURELOCATION/ECHOMARK?key=FIXTUREKEY");
            let (port, stop, gateway) = serve_one(redirect_reply(status, &location));
            let endpoint = template.replace("{p}", &port.to_string());
            assert_eq!(route::endpoint_is_plain(&endpoint), plain, "{endpoint}");

            let (err, events) = failure_of(entry, &endpoint);
            stop.store(true, Ordering::SeqCst);
            other_stop.store(true, Ordering::SeqCst);
            gateway.join().unwrap().expect("the gateway got a request");
            assert_eq!(other.join().unwrap(), None, "the redirect was followed");

            let ctx = format!("{entry:?} {template:?} {status}");
            if matches!(entry, Entry::GenerateStream) {
                assert!(
                    events.iter().any(|e| matches!(e, AiStreamEvent::Error(_))),
                    "{ctx}: {events:?}"
                );
            }
            if !plain {
                assert_summary_only(&err, &events, &endpoint, &ctx);
                for text in shown_texts(&err, &events) {
                    assert!(
                        text.contains("redirect not followed (OpenAI at "),
                        "{ctx}: {text}"
                    );
                    assert!(
                        !text.contains(&other_port.to_string()),
                        "{ctx}: the target is hidden too: {text}"
                    );
                }
                continue;
            }
            for text in shown_texts(&err, &events) {
                assert!(text.contains("redirect"), "{ctx}: {text}");
                for hidden in ["FIXTURE", "ECHOMARK", "/v1", "fixture-key"] {
                    assert!(!text.contains(hidden), "{ctx}: {text}");
                }
            }
        }
    }

    /// Within one origin a redirect is still followed, with the key.
    #[test]
    fn a_redirect_within_the_origin_is_followed() {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};

        let json = r#"{"data":[{"id":"moved-model"}]}"#;
        let replies = [
            redirect_reply("307 Temporary Redirect", "/v2/models"),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                json.len()
            )
            .into_bytes(),
        ];
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let gateway = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut heads = Vec::new();
            for reply in replies {
                let mut conn = loop {
                    match listener.accept() {
                        Ok((conn, _)) => break conn,
                        Err(_) if Instant::now() >= deadline => return heads,
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                };
                conn.set_nonblocking(false).unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                while !data.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf) {
                        Ok(n) if n > 0 => data.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let _ = conn.write_all(&reply);
                heads.push(String::from_utf8_lossy(&data).to_ascii_lowercase());
            }
            heads
        });

        let mut config = config_with("anthropic", "claude-sonnet-4-6");
        config.endpoint = Some(format!("http://127.0.0.1:{port}/v1/"));
        let route = resolve(&config);
        let names = with_keys(&[(route.adapter, "fixture-key")], || {
            runtime()
                .block_on(model_listing::list_models_with(&route, &test_inputs()))
                .unwrap()
        });
        assert_eq!(names, vec!["moved-model".to_string()]);
        let heads = gateway.join().unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(heads[1].starts_with("get /v2/models "), "{}", heads[1]);
        assert!(heads[1].contains("x-api-key: fixture-key"), "{}", heads[1]);
    }

    /// An endpoint that is not an http(s) URL with a host is refused before a
    /// credential is looked up, and the message does not repeat it.
    #[test]
    fn an_unusable_endpoint_is_refused_without_a_request() {
        dbcrust_core::tls::install_default_crypto_provider();
        for endpoint in [
            "gateway.invalid/s3cret",
            "s3cret.invalid:8080",
            "ftp://gateway.invalid/s3cret",
            "http://",
            "not a url s3cret",
        ] {
            let mut config = config_with("openai", "gpt-4o");
            config.endpoint = Some(endpoint.to_string());
            let route = resolve(&config);
            // a store that fails on any read: reaching it would change the error
            let faulty = Arc::new(FaultyBackend::new(MemoryBackend::new()));
            faulty.fail_get_with(SecretError::Locked("must not be read".to_string()));
            let store = Arc::new(SecretStore::with_backend(faulty, None));
            with_store_override(store, || {
                let head = proxied_request(|inputs, rt| {
                    let listing = rt
                        .block_on(model_listing::list_models_with(&route, inputs))
                        .unwrap_err();
                    let request = build_client_with(&config, &ResolvedAuthMode::ApiKey, inputs)
                        .err()
                        .expect("refused");
                    for error in [listing, request] {
                        let text = error.to_string();
                        assert!(text.contains("invalid AI endpoint"), "{endpoint}: {text}");
                        assert!(!text.contains("s3cret"), "{text}");
                    }
                });
                assert_eq!(head, None, "{endpoint}");
            });
        }
    }

    /// `\ai model` on a gateway: list, pick a model genai would send to the
    /// other OpenAI adapter, and the saved model must keep the adapter and the
    /// key record the listing used.
    #[rstest::rstest]
    #[case("gpt-4o", "gpt-5-mini", AdapterKind::OpenAI, "openai::gpt-5-mini")]
    #[case("gpt-5.1", "gpt-4o", AdapterKind::OpenAIResp, "openai_resp::gpt-4o")]
    fn a_pick_on_a_custom_endpoint_keeps_the_listings_adapter_and_key(
        #[case] current: &str,
        #[case] picked: &str,
        #[case] adapter: AdapterKind,
        #[case] saved: &str,
    ) {
        use std::sync::atomic::Ordering;
        let json = format!(r#"{{"data":[{{"id":"{picked}"}}]}}"#);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
            json.len()
        )
        .into_bytes();
        let (port, stop, gateway) = serve_one(reply);

        let mut config = config_with("openai", current);
        config.endpoint = Some(format!("http://127.0.0.1:{port}/v1/"));
        let listed = resolve(&config);
        assert_eq!(listed.adapter, adapter);

        with_keys(&[(adapter, "fixture-key")], || {
            let names = runtime()
                .block_on(model_listing::list_models_with(&listed, &test_inputs()))
                .unwrap();
            assert_eq!(names, vec![picked.to_string()]);

            let model = route::model_to_save(&config, &listed, &names[0], false).unwrap();
            assert_eq!(model, saved);
            let config = AiConfig {
                model,
                ..config.clone()
            };
            let next = resolve(&config);
            assert_eq!(next.adapter, adapter);
            let record = |route: &route::AiRoute| {
                key_storage::find_key_with(route, &NO_KEY_SOURCES)
                    .unwrap()
                    .map(|found| found.source)
            };
            let used = key_storage::KeySource::Store(key_storage::store_id(adapter));
            assert_eq!(record(&listed), Some(used.clone()));
            assert_eq!(record(&next), Some(used));
            let target = target_of(&built(&config).unwrap());
            assert_eq!(target.model.adapter_kind, adapter);
            assert_eq!(key_of(&target), "fixture-key");
        });
        stop.store(true, Ordering::SeqCst);
        gateway
            .join()
            .unwrap()
            .expect("the gateway got the listing");
    }

    /// `provider = "openai"` on a gateway that only speaks the Responses API:
    /// picking `gpt-4o` saves `openai_resp::gpt-4o`, and the next `\ai model`
    /// must still list and save for that adapter, not for `openai`.
    #[test]
    fn a_saved_pick_prefix_is_not_second_guessed_by_the_next_pick() {
        use std::sync::atomic::Ordering;
        let mut config = config_with("openai", "gpt-5.1");
        with_keys(
            &[
                (AdapterKind::OpenAI, "chat-key"),
                (AdapterKind::OpenAIResp, "resp-key"),
            ],
            || {
                for (picked, saved) in [("gpt-4o", "openai_resp::gpt-4o"), ("gpt-5.1", "gpt-5.1")] {
                    let json = format!(r#"{{"data":[{{"id":"{picked}"}}]}}"#);
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    )
                    .into_bytes();
                    let (port, stop, gateway) = serve_one(reply);
                    config.endpoint = Some(format!("http://127.0.0.1:{port}/v1/"));

                    // what `\ai model` lists
                    let listed = resolve(&config);
                    assert_eq!(listed.adapter, AdapterKind::OpenAIResp, "{}", config.model);
                    let names = runtime()
                        .block_on(model_listing::list_models_with(&listed, &test_inputs()))
                        .unwrap();
                    config.model =
                        route::model_to_save(&config, &listed, &names[0], false).unwrap();
                    assert_eq!(config.model, saved);

                    let target = target_of(&built(&config).unwrap());
                    assert_eq!(target.model.adapter_kind, AdapterKind::OpenAIResp);
                    assert_eq!(key_of(&target), "resp-key");
                    stop.store(true, Ordering::SeqCst);
                    let head = gateway
                        .join()
                        .unwrap()
                        .expect("the gateway got the listing");
                    assert!(head.contains("resp-key"), "{head}");
                }
            },
        );
    }

    #[test]
    fn a_namespaced_listed_id_is_sent_whole_to_the_listed_adapter() {
        // what `model_to_save` stores for a gateway's `zai::glm-4.6`
        let body = captured_agent_body("openai", "openai::zai::glm-4.6");
        assert_eq!(body["model"], "zai::glm-4.6", "{body}");
    }

    #[test]
    fn an_openai_prefixed_gpt5_pick_is_a_chat_completions_request() {
        let body = captured_agent_body("openai", "openai::gpt-5-mini");
        assert_eq!(body["model"], "gpt-5-mini", "{body}");
        assert!(body.get("messages").is_some(), "{body}");
        assert!(body.get("input").is_none(), "{body}");
    }

    #[test]
    fn preflight_does_not_stop_adapters_genai_can_authenticate() {
        // oMLX works without a key; Bedrock can use AWS_BEARER_TOKEN_BEDROCK
        // alone. With nothing stored (and no environment), genai decides.
        with_keys(&[], || {
            for model in ["omlx::x", "bedrock_api::x"] {
                let prepared = built(&config_with("auto", model)).unwrap();
                assert!(matches!(
                    prepared.route.adapter,
                    AdapterKind::Omlx | AdapterKind::BedrockApi
                ));
            }
            // an ordinary keyed provider still fails early
            assert!(matches!(
                built(&config_with("auto", "groq::x")),
                Err(AiError::MissingApiKey(_))
            ));
            // and a keyed adapter with a locked store is still reported
            let faulty = Arc::new(FaultyBackend::new(MemoryBackend::new()));
            faulty.fail_get_with(SecretError::Locked("passphrase needed".to_string()));
            let store = Arc::new(SecretStore::with_backend(faulty, None));
            with_store_override(store, || {
                assert!(built(&config_with("auto", "omlx::x")).is_ok());
                assert!(matches!(
                    built(&config_with("auto", "groq::x")),
                    Err(AiError::KeyStorageError(_))
                ));
            });
        });
    }

    // -- error text and the configured endpoint --------------------------------

    #[derive(Clone, Copy, Debug)]
    enum Entry {
        AgentStep,
        Generate,
        GenerateStream,
        Listing,
    }

    const ENTRIES: [Entry; 4] = [
        Entry::AgentStep,
        Entry::Generate,
        Entry::GenerateStream,
        Entry::Listing,
    ];

    /// Run one entry point against `endpoint` (provider `openai`, model
    /// `gpt-4o`, a fixture key, the no-proxy client) and return its error,
    /// together with what the stream consumer was sent. Every wait is bounded.
    fn failure_of(entry: Entry, endpoint: &str) -> (AiError, Vec<AiStreamEvent>) {
        let mut config = config_with("openai", "gpt-4o");
        config.endpoint = Some(endpoint.to_string());
        let route = resolve(&config);
        let inputs = test_inputs();
        let messages = [(MessageRole::User, "hi".to_string())];
        // A hang detector, not the behaviour under test: 10 s failed on a loaded
        // machine (load 56: two cases in 1 of 10 runs). The fake servers stop on a flag, so a
        // passing test never waits for it.
        let limit = std::time::Duration::from_secs(60);
        with_keys(&[(route.adapter, "fixture-key")], || {
            runtime().block_on(async {
                let mut events = Vec::new();
                let result = tokio::time::timeout(limit, async {
                    match entry {
                        Entry::AgentStep => run_agent_step_with(&config, &agent_request(), &inputs)
                            .await
                            .map(|_| ()),
                        Entry::Generate => generate_with(&config, "sys", &messages, &inputs)
                            .await
                            .map(|_| ()),
                        Entry::GenerateStream => {
                            let (tx, mut rx) = mpsc::channel(16);
                            let result =
                                generate_stream_with(&config, "sys", &messages, tx, &inputs).await;
                            while let Ok(event) = rx.try_recv() {
                                events.push(event);
                            }
                            result
                        }
                        Entry::Listing => model_listing::list_models_with(&route, &inputs)
                            .await
                            .map(|_| ()),
                    }
                })
                .await
                .expect("the request must not hang");
                (result.expect_err("the request must fail"), events)
            })
        })
    }

    /// The text of `err` (`Display` and `Debug`) and of every error event sent
    /// to a stream consumer.
    fn shown_texts(err: &AiError, events: &[AiStreamEvent]) -> Vec<String> {
        let mut texts = vec![err.to_string(), format!("{err:?}")];
        for event in events {
            if let AiStreamEvent::Error(text) = event {
                texts.push(text.clone());
            }
        }
        texts
    }

    /// The port a connection to `127.0.0.1` is refused on at once on every
    /// platform (a bound but non-listening socket is not: macOS drops the SYN).
    const REFUSED_PORT: u16 = 1;

    /// Endpoints that are not plain, each spelling a reviewer used: `{p}` is
    /// the port, every secret contains `FIXTURE`.
    const SECRET_ENDPOINTS: [&str; 16] = [
        "http://user:FIXTUREPW@127.0.0.1:{p}/v1/",
        "http://127.0.0.1:{p}/FIXTUREPATH/v1/?key=FIXTUREKEY",
        "http://127.0.0.1:{p}/v1/?api-version=x&key=FIXTUREKEY",
        "http://127.0.0.1:{p}/v1/#FIXTUREFRAG",
        "http://127.0.0.1:{p}/sk-FIXTUREPATH/v1/",
        "http://127.0.0.1:{p}/FIXTUREPATH1234567890/v1/",
        "http://127.0.0.1:{p}/FIXTURE%50ATH/v1/",
        "http://us%65r:FIXTURE%50W@127.0.0.1:{p}/v1/",
        "http://127.0.0.1:{p}/it's-FIXTUREPATH/v1/",
        "http://127.0.0.1:{p}/a`b-FIXTUREPATH/v1/",
        "http://127.0.0.1:{p}/FIXTURE\tPATH/v1/",
        "gw.example.invalid:{p}/FIXTUREPATH/v1",
        "Localhost:{p}/FIXTUREPATH/v1",
        "http:127.0.0.1:{p}/FIXTUREPATH1234567890/https://public",
        "not a url FIXTUREPW FIXTUREPATH FIXTUREKEY FIXTUREFRAG",
        "http://127.0.0.1:{p}/FIXTUREPATH/v1/?key=FIXTUREKEY#FIXTUREFRAG",
    ];

    /// What a gateway puts in an error body: the endpoint raw, JSON-escaped
    /// (`\/` as PHP writes it, `&` as Go does), percent-encoded and its
    /// path alone.
    fn echoes(endpoint: &str) -> Vec<String> {
        let path = endpoint.splitn(4, '/').nth(3).unwrap_or(endpoint);
        let percent = endpoint
            .bytes()
            .map(|b| match b {
                b if b.is_ascii_alphanumeric() => (b as char).to_string(),
                b => format!("%{b:02X}"),
            })
            .collect::<String>();
        vec![
            endpoint.to_string(),
            endpoint.replace('/', "\\/").replace('&', "\\u0026"),
            percent,
            format!("Cannot POST /{path}"),
        ]
    }

    fn error_body(status: &str, message: &str) -> Vec<u8> {
        let body = serde_json::json!({"error": {"message": message}}).to_string();
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// Whether `route::resolve` accepts the endpoint for requests.
    fn is_usable(endpoint: &str) -> bool {
        let mut config = config_with("openai", "gpt-4o");
        config.endpoint = Some(endpoint.to_string());
        resolve(&config).genai_endpoint().is_ok()
    }

    /// An endpoint refused before any request: the fixed message, with nothing
    /// of the endpoint in it.
    fn assert_refused_without_endpoint_text(err: &AiError, events: &[AiStreamEvent], ctx: &str) {
        for text in shown_texts(err, events) {
            assert!(text.contains("invalid AI endpoint"), "{ctx}: {text}");
            for part in ["FIXTURE", "example.invalid", "127.0.0.1", "Localhost"] {
                assert!(!text.contains(part), "{ctx}: {text}");
            }
        }
    }

    /// For an endpoint that is not plain no provider text is shown at all: only
    /// the summary, with the host.
    fn assert_summary_only(err: &AiError, events: &[AiStreamEvent], endpoint: &str, ctx: &str) {
        let shown = route::display_endpoint(endpoint);
        for text in shown_texts(err, events) {
            assert!(!text.contains("FIXTURE"), "{ctx}: {text}");
            assert!(!text.contains("ECHOMARK"), "{ctx}: {text}");
            assert!(text.contains("Details are hidden"), "{ctx}: {text}");
            assert!(text.contains(&shown), "{ctx}: no {shown} in {text}");
            // the model can equal a deployment id or come from a listing
            assert!(!text.contains("gpt-4o"), "{ctx}: {text}");
        }
    }

    #[test]
    fn a_refused_connection_with_a_secret_endpoint_shows_only_the_host() {
        // one endpoint per kind of secret: Windows takes about two seconds to
        // report each refusal, and the rest of the table goes through the
        // gateway test below
        for template in [
            "http://user:FIXTUREPW@127.0.0.1:{p}/v1/",
            "http://127.0.0.1:{p}/FIXTUREPATH/v1/?key=FIXTUREKEY",
            "http://127.0.0.1:{p}/v1/#FIXTUREFRAG",
            "http://127.0.0.1:{p}/sk-FIXTUREPATH/v1/",
        ] {
            let endpoint = template.replace("{p}", &REFUSED_PORT.to_string());
            for entry in ENTRIES {
                let (err, events) = failure_of(entry, &endpoint);
                let ctx = format!("{entry:?} {template:?}");
                assert!(matches!(err, AiError::RequestFailed(_)), "{ctx}: {err:?}");
                assert_summary_only(&err, &events, &endpoint, &ctx);
                assert!(
                    err.to_string().contains("cannot connect (OpenAI"),
                    "{ctx}: {err}"
                );
            }
        }
    }

    #[test]
    fn a_gateway_echoing_a_secret_endpoint_is_never_quoted() {
        use std::sync::atomic::Ordering;
        for template in SECRET_ENDPOINTS {
            for entry in ENTRIES {
                for echo in 0..4 {
                    let t = template.to_string();
                    let (port, stop, server) = serve_one_with(move |port| {
                        let endpoint = t.replace("{p}", &port.to_string());
                        error_body(
                            "502 Bad Gateway",
                            &format!("ECHOMARK {}", echoes(&endpoint)[echo]),
                        )
                    });
                    let endpoint = template.replace("{p}", &port.to_string());
                    let (err, events) = failure_of(entry, &endpoint);
                    stop.store(true, Ordering::SeqCst);
                    server.join().unwrap();
                    let ctx = format!("{entry:?} {template:?} echo {echo}");
                    if !is_usable(&endpoint) {
                        assert_refused_without_endpoint_text(&err, &events, &ctx);
                        continue;
                    }
                    assert_summary_only(&err, &events, &endpoint, &ctx);
                    // the status comes from the typed error, wherever genai
                    // wrapped it, also when the origin is not shown
                    for text in shown_texts(&err, &events) {
                        assert!(text.contains("HTTP error 502 (OpenAI at "), "{ctx}: {text}");
                    }
                }
            }
        }
    }

    /// A long token of letters only has nothing to tell it from a word but its
    /// length. Echoed on its own it carries no scheme for the URL reduction and
    /// no shape the generic redaction knows, so the endpoint must not be plain.
    #[test]
    fn a_gateway_echoing_a_long_alphabetic_segment_is_never_quoted() {
        use std::sync::atomic::Ordering;
        const TOKEN: &str = "FIXTUREqwhzkvbnmrtplsdgjxcyaeiouQWHZKVBN";
        assert_eq!(TOKEN.len(), 40);
        assert!(TOKEN.bytes().all(|b| b.is_ascii_alphabetic()));
        for entry in ENTRIES {
            let (port, stop, server) = serve_one_with(|_| {
                error_body(
                    "502 Bad Gateway",
                    &format!("ECHOMARK unknown tenant {TOKEN}"),
                )
            });
            let endpoint = format!("http://127.0.0.1:{port}/{TOKEN}/v1/");
            let (err, events) = failure_of(entry, &endpoint);
            stop.store(true, Ordering::SeqCst);
            server.join().unwrap();
            let ctx = format!("{entry:?}");
            assert_summary_only(&err, &events, &endpoint, &ctx);
            for text in shown_texts(&err, &events) {
                assert!(!text.contains(TOKEN), "{ctx}: {text}");
                assert!(text.contains("HTTP error 502 (OpenAI at "), "{ctx}: {text}");
            }
            if matches!(entry, Entry::GenerateStream) {
                assert!(
                    events.iter().any(|e| matches!(e, AiStreamEvent::Error(_))),
                    "{ctx}: {events:?}"
                );
            }
        }
    }

    /// Only Azure's own version formats pass under `api-version`: anything else
    /// could be a token, and a gateway can echo it on its own.
    #[test]
    fn a_gateway_echoing_an_opaque_api_version_is_never_quoted() {
        use std::sync::atomic::Ordering;
        const TOKEN: &str = "FIXTUREq7Rk2mZp9Xw4Ln8";
        for entry in ENTRIES {
            let (port, stop, server) = serve_one_with(|_| {
                error_body(
                    "502 Bad Gateway",
                    &format!("ECHOMARK unknown version {TOKEN}"),
                )
            });
            let endpoint = format!("http://127.0.0.1:{port}/v1/?api-version={TOKEN}");
            let (err, events) = failure_of(entry, &endpoint);
            stop.store(true, Ordering::SeqCst);
            server.join().unwrap();
            let ctx = format!("{entry:?}");
            assert_summary_only(&err, &events, &endpoint, &ctx);
            if matches!(entry, Entry::GenerateStream) {
                assert!(
                    events.iter().any(|e| matches!(e, AiStreamEvent::Error(_))),
                    "{ctx}: {events:?}"
                );
            }
        }
    }

    /// Kind and status of a failure come from the typed error through all four
    /// entry points, however genai wrapped it (the streaming ones box it).
    #[rstest::rstest]
    #[case::unauthorized("401 Unauthorized", "application/json", "HTTP error 401 (")]
    #[case::rate_limited("429 Too Many Requests", "application/json", "HTTP error 429 (")]
    #[case::bad_gateway("502 Bad Gateway", "application/json", "HTTP error 502 (")]
    fn a_failure_status_survives_in_the_summary(
        #[case] status: &'static str,
        #[case] content_type: &'static str,
        #[case] expected: &'static str,
    ) {
        use std::sync::atomic::Ordering;
        for entry in ENTRIES {
            let (port, stop, server) = serve_one_with(move |_| {
                let body = r#"{"error":{"message":"ECHOMARK"}}"#;
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
            });
            let endpoint = format!("http://127.0.0.1:{port}/v1/?key=FIXTUREKEY");
            let (err, events) = failure_of(entry, &endpoint);
            stop.store(true, Ordering::SeqCst);
            server.join().unwrap();
            let ctx = format!("{entry:?} {status}");
            assert_summary_only(&err, &events, &endpoint, &ctx);
            for text in shown_texts(&err, &events) {
                assert!(text.contains(expected), "{ctx}: {text}");
            }
        }
    }

    /// A 200 that is not what the client asked for is an invalid response, not
    /// an HTTP error. Streaming reports the status (genai keeps it); the
    /// non-streaming call has none to report.
    #[test]
    fn an_html_page_with_status_200_is_an_invalid_response() {
        use std::sync::atomic::Ordering;
        for entry in ENTRIES {
            let (port, stop, server) = serve_one_with(|_| {
                let body = "<html>FIXTUREPATH ECHOMARK</html>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
            });
            let endpoint = format!("http://127.0.0.1:{port}/v1/?key=FIXTUREKEY");
            let (err, events) = failure_of(entry, &endpoint);
            stop.store(true, Ordering::SeqCst);
            server.join().unwrap();
            let ctx = format!("{entry:?}");
            assert_summary_only(&err, &events, &endpoint, &ctx);
            for text in shown_texts(&err, &events) {
                assert!(!text.contains("HTTP error"), "{ctx}: {text}");
                assert!(text.contains("invalid response"), "{ctx}: {text}");
            }
            if matches!(entry, Entry::AgentStep | Entry::GenerateStream) {
                for text in shown_texts(&err, &events) {
                    assert!(text.contains("invalid response 200 ("), "{ctx}: {text}");
                }
            }
        }
    }

    #[test]
    fn a_failed_stream_with_a_secret_endpoint_shows_only_the_host() {
        use std::sync::atomic::Ordering;
        for entry in [Entry::AgentStep, Entry::Generate, Entry::GenerateStream] {
            let (port, stop, server) = serve_one_with(|port| {
                // a valid chunk first, then the provider fails and quotes the URL
                let chunk = r#"data: {"id":"c1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"partial"},"finish_reason":null}]}"#;
                let error = format!(
                    r#"data: {{"error":{{"message":"ECHOMARK upstream at http://user:FIXTUREPW@127.0.0.1:{port}/FIXTUREPATH?key=FIXTUREKEY failed","type":"server_error"}}}}"#
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{chunk}\n\n{error}\n\n"
                )
                .into_bytes()
            });
            let endpoint = format!("http://user:FIXTUREPW@127.0.0.1:{port}/v1/?key=FIXTUREKEY");
            let (err, events) = failure_of(entry, &endpoint);
            stop.store(true, Ordering::SeqCst);
            server.join().unwrap();
            assert_summary_only(&err, &events, &endpoint, &format!("{entry:?}"));
            if matches!(entry, Entry::GenerateStream) {
                assert!(
                    matches!(events.first(), Some(AiStreamEvent::TextDelta(t)) if t == "partial"),
                    "the chunk before the failure reached the consumer: {events:?}"
                );
                let errors = events
                    .iter()
                    .filter(|e| matches!(e, AiStreamEvent::Error(_)))
                    .count();
                assert_eq!(errors, 1, "{events:?}");
            }
        }
    }

    /// Plain endpoints: the provider's text is shown, its URLs reduced.
    #[rstest::rstest]
    #[case::openai_like("/v1/")]
    #[case::azure_deployment("/openai/deployments/my-gpt4o-prod?api-version=2024-02-01")]
    #[case::project_path("/api/projects/my-project/openai/v1/")]
    fn a_plain_endpoint_keeps_the_provider_message(#[case] path: &'static str) {
        use std::sync::atomic::Ordering;
        for entry in ENTRIES {
            let (port, stop, server) = serve_one_with(move |port| {
                error_body(
                    "404 Not Found",
                    &format!(
                        "The API deployment my-gpt4o-prod (api-version 2024-02-01) for model gpt-4o does not exist, see http://127.0.0.1:{port}/openai/docs?key=ECHOKEY"
                    ),
                )
            });
            let endpoint = format!("http://127.0.0.1:{port}{path}");
            assert!(route::endpoint_is_plain(&endpoint), "{endpoint}");
            let (err, events) = failure_of(entry, &endpoint);
            stop.store(true, Ordering::SeqCst);
            server.join().unwrap();
            for text in shown_texts(&err, &events) {
                let ctx = format!("{entry:?} {path}: {text}");
                assert!(text.contains("404"), "{ctx}");
                assert!(text.contains("The API deployment my-gpt4o-prod"), "{ctx}");
                assert!(text.contains("api-version 2024-02-01"), "{ctx}");
                assert!(text.contains("for model gpt-4o"), "{ctx}");
                // the URL the provider quoted is cut to its host
                assert!(text.contains(&format!("http://127.0.0.1:{port}")), "{ctx}");
                assert!(
                    !text.contains("ECHOKEY") && !text.contains("/openai/docs"),
                    "{ctx}"
                );
                assert!(!text.contains("Details are hidden"), "{ctx}");
            }
        }
    }

    #[test]
    fn a_plain_endpoint_that_refuses_the_connection_names_the_host() {
        let endpoint = format!("http://127.0.0.1:{REFUSED_PORT}/v1/");
        for entry in ENTRIES {
            let (err, events) = failure_of(entry, &endpoint);
            for text in shown_texts(&err, &events) {
                assert!(
                    text.contains(&format!("http://127.0.0.1:{REFUSED_PORT}")),
                    "{text}"
                );
                assert!(!text.contains("invalid endpoint"), "{text}");
                assert!(!text.contains("Details are hidden"), "{text}");
            }
        }
    }
}
