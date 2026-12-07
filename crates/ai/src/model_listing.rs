//! Live model listing for the `\ai setup` wizard and `\ai model` picker.
//!
//! Uses genai's `Client::all_model_names`, which queries the provider's
//! live `/models` endpoint with the credentials of the request route — so the list
//! reflects what the configured API key can actually access. Every failure
//! (no key, network down, provider without a listing endpoint) falls back to
//! a small curated suggestion list; free text is always allowed.

use std::time::Duration;

use genai::Client;
use genai::adapter::AdapterKind;
use genai::resolver::{AuthData, Endpoint, ProviderConfig};

use crate::route::{AiRoute, RouteSource, ZAI_CODING};
use crate::{AiError, ClientInputs, key_storage};

/// Sentinel entry appended to every picker list — selecting it falls through
/// to a free-text prompt.
pub const CUSTOM_MODEL_OPTION: &str = "Enter custom model…";

/// The coding plan's base URL: genai 0.7.6 (`adapters/zai/adapter_impl.rs`)
/// swaps it in for `zai_coding::` chat requests, but not for a listing.
const ZAI_CODING_BASE: &str = "https://api.z.ai/api/coding/paas/v4/";

/// Where the listing is sent: the route's endpoint override, else the coding
/// plan's base for a `zai_coding::` route, else genai's default. An unusable
/// override is an error ([`AiRoute::genai_endpoint`]).
fn listing_endpoint(route: &AiRoute) -> Result<Option<Endpoint>, AiError> {
    let coding = route.adapter == AdapterKind::Zai && route.namespace() == Some(ZAI_CODING);
    Ok(route
        .genai_endpoint()?
        .or_else(|| coding.then(|| Endpoint::from_static(ZAI_CODING_BASE))))
}

/// Fetch the live model list for the route's provider, authenticating with
/// the key [`key_storage::find_key`] resolves for it and querying the route's
/// endpoint ([`listing_endpoint`]). Sorted and deduped. A ChatGPT subscription has no listing
/// endpoint ([`chatgpt_subscription_models`] is its list): that is an error
/// here, never a request. So is an endpoint override on Z.AI
/// ([`AiRoute::listing_endpoint_is_ignored`]): genai ignores it for Z.AI's chat
/// requests but its listing would honour it and send the provider's key to a
/// gateway the requests never reach; the caller shows the suggestions instead.
/// (Baidu's list is static and sends nothing.) A failing
/// store is an error too when the provider needs a key and the endpoint is the
/// default one ([`key_storage::preflight_requires_key`]). `keys` is the
/// command's [`key_storage::KeyFlow`], so a listing and the decisions around it
/// ask the store to unlock once.
pub async fn list_models(
    route: &AiRoute,
    keys: &key_storage::KeyFlow,
) -> Result<Vec<String>, AiError> {
    list_models_in(route, keys, ClientInputs::default().proxies).await
}

/// A listing that is a flow of its own, with every input replaced.
#[cfg(test)]
pub(crate) async fn list_models_with(
    route: &AiRoute,
    inputs: &ClientInputs,
) -> Result<Vec<String>, AiError> {
    let keys = key_storage::KeyFlow::with_sources(inputs.keys);
    list_models_in(route, &keys, inputs.proxies).await
}

pub(crate) async fn list_models_in(
    route: &AiRoute,
    keys: &key_storage::KeyFlow,
    proxies: crate::http::Proxies,
) -> Result<Vec<String>, AiError> {
    if route.source == RouteSource::Subscription {
        return Err(AiError::RequestFailed(
            "the ChatGPT subscription has no model listing".to_string(),
        ));
    }
    let adapter = route.adapter;
    if route.listing_endpoint_is_ignored() {
        return Err(AiError::RequestFailed(format!(
            "{} always uses its own endpoint, so a custom endpoint has no model list to query",
            adapter.as_str()
        )));
    }
    // Before any credential: an unusable endpoint gets none.
    let endpoint = listing_endpoint(route)?;
    let auth = match keys.find_key(route) {
        Ok(Some(found)) => {
            found.note_use();
            Some(AuthData::from_single(found.expose()))
        }
        Ok(None) => None,
        // On the default endpoint a locked store is the reason there is no
        // list: say so instead of failing at the provider with no key.
        Err(e) if key_storage::preflight_requires_key(route) => return Err(e),
        Err(e) => {
            tracing::debug!("no API key for the model listing: {e}");
            None
        }
    };
    let provider_config = ProviderConfig::from((endpoint, auth));

    let client = Client::builder()
        .with_reqwest(crate::http::client(proxies)?)
        .build()
        .map_err(|e| AiError::RequestFailed(e.to_string()))?;
    let names = tokio::time::timeout(
        Duration::from_secs(10),
        client.all_model_names(adapter, provider_config),
    )
    .await
    .map_err(|_| AiError::RequestFailed("model listing timed out".to_string()))?
    .map_err(|e| AiError::RequestFailed(e.to_string()))?;

    let mut names: Vec<String> = names
        .into_iter()
        .filter(|n| !is_obviously_non_chat(adapter, n))
        .collect();
    names.sort();
    names.dedup();
    if names.is_empty() {
        return Err(AiError::RequestFailed(
            "provider returned no models".to_string(),
        ));
    }
    Ok(names)
}

/// Drop ids that clearly aren't chat models (OpenAI's /models mixes in
/// embeddings, audio, image and moderation endpoints). Conservative on
/// purpose: when in doubt, keep the id.
fn is_obviously_non_chat(adapter: AdapterKind, name: &str) -> bool {
    const NON_CHAT_MARKERS: &[&str] = &[
        "embedding",
        "whisper",
        "tts-",
        "dall-e",
        "moderation",
        "audio",
        "transcribe",
        "image",
        "realtime",
    ];
    // Cohere's live list is unfiltered: embedding and rerank models sit next
    // to the chat ones. Prefixes, and Cohere only — `rerank`/`embed-` are
    // ordinary substrings of ids on gateways (OpenRouter, Together, …).
    const COHERE_NON_CHAT_PREFIXES: &[&str] = &["embed-", "rerank"];
    let lower = name.to_lowercase();
    NON_CHAT_MARKERS.iter().any(|m| lower.contains(m))
        || (adapter == AdapterKind::Cohere
            && COHERE_NON_CHAT_PREFIXES
                .iter()
                .any(|p| lower.starts_with(p)))
}

/// Curated fallback suggestions when live listing is unavailable.
/// Non-exhaustive by design — the picker always offers a custom entry.
pub fn curated_models(adapter: AdapterKind) -> Vec<&'static str> {
    match adapter {
        AdapterKind::Anthropic => vec!["claude-sonnet-4-6", "claude-opus-4-8", "claude-haiku-4-5"],
        AdapterKind::OpenAI | AdapterKind::OpenAIResp => {
            vec!["gpt-5.1", "gpt-5", "gpt-5-mini", "gpt-4o"]
        }
        AdapterKind::Gemini => vec!["gemini-2.5-pro", "gemini-2.5-flash"],
        AdapterKind::Ollama => vec!["llama3.1", "qwen2.5-coder", "mistral"],
        AdapterKind::Groq => vec!["llama-3.3-70b-versatile", "llama-3.1-8b-instant"],
        AdapterKind::DeepSeek => vec!["deepseek-chat", "deepseek-reasoner"],
        AdapterKind::Xai => vec!["grok-4", "grok-3-mini"],
        AdapterKind::Cohere => vec!["command-a-03-2025", "command-r-plus"],
        AdapterKind::OpenRouter => vec!["openai/gpt-5.1", "anthropic/claude-sonnet-4.6"],
        AdapterKind::Zai => vec!["glm-4.6"],
        AdapterKind::Together => vec!["meta-llama/Llama-3.3-70B-Instruct-Turbo"],
        AdapterKind::GithubCopilot => vec!["openai/gpt-4.1-mini"],
        _ => crate::default_model_for(adapter)
            .map(|m| vec![m])
            .unwrap_or_default(),
    }
}

/// Models reachable through the ChatGPT-subscription (Codex backend) route.
/// That backend has no /models endpoint, so this curated set is the picker
/// source in subscription mode. Suggestions only — custom entry still works.
pub fn chatgpt_subscription_models() -> Vec<&'static str> {
    vec![
        "gpt-5.5",
        "gpt-5.5-codex",
        "gpt-5-codex",
        "codex-mini-latest",
    ]
}

/// Assemble the picker options from a live result (or its failure) plus the
/// curated fallback and the currently configured model. Returns the options
/// and whether the curated fallback was used.
pub fn build_model_options(
    live: Result<Vec<String>, AiError>,
    curated: &[&str],
    current: &str,
) -> (Vec<String>, bool) {
    let (mut options, used_fallback) = match live {
        Ok(models) => (models, false),
        Err(_) => (curated.iter().map(|s| s.to_string()).collect(), true),
    };
    let current = current.trim();
    if !current.is_empty() && !options.iter().any(|m| m == current) {
        options.insert(0, current.to_string());
    }
    let mut seen = std::collections::HashSet::new();
    options.retain(|m| seen.insert(m.clone()));
    options.push(CUSTOM_MODEL_OPTION.to_string());
    (options, used_fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_model_options_live() {
        let live = Ok(vec!["a-model".to_string(), "b-model".to_string()]);
        let (options, fallback) = build_model_options(live, &["curated"], "b-model");
        assert!(!fallback);
        // current model already present — not duplicated, sentinel last
        assert_eq!(options, vec!["a-model", "b-model", CUSTOM_MODEL_OPTION]);
    }

    #[test]
    fn test_build_model_options_fallback_injects_current() {
        let live = Err(AiError::RequestFailed("nope".to_string()));
        let (options, fallback) = build_model_options(live, &["curated-1"], "my-model");
        assert!(fallback);
        assert_eq!(options, vec!["my-model", "curated-1", CUSTOM_MODEL_OPTION]);
    }

    #[test]
    fn test_build_model_options_dedupes_keeping_the_order() {
        // two listed ids can map to the same saved string
        let live = Ok(["openai::a", "b", "openai::a"].map(String::from).to_vec());
        let (options, _) = build_model_options(live, &[], "b");
        assert_eq!(options, vec!["openai::a", "b", CUSTOM_MODEL_OPTION]);
    }

    #[test]
    fn a_zai_coding_listing_uses_the_coding_plans_base() {
        let listed = |model: &str, endpoint: Option<&str>| {
            let route = crate::route::resolve(&crate::config::AiConfig {
                model: model.to_string(),
                endpoint: endpoint.map(str::to_string),
                ..Default::default()
            });
            listing_endpoint(&route)
                .unwrap()
                .map(|e| e.base_url().to_string())
        };
        assert_eq!(
            listed("zai_coding::glm-4.6", None).as_deref(),
            Some("https://api.z.ai/api/coding/paas/v4/")
        );
        // the regular API is genai's default, and an override is never replaced
        assert_eq!(listed("zai::glm-4.6", None), None);
        assert_eq!(listed("glm-4.6", None), None);
        assert_eq!(
            listed("zai_coding::glm-4.6", Some("http://gw")).as_deref(),
            Some("http://gw/")
        );
    }

    #[test]
    fn test_build_model_options_empty_current() {
        let live = Err(AiError::RequestFailed("nope".to_string()));
        let (options, _) = build_model_options(live, &["curated-1"], "");
        assert_eq!(options, vec!["curated-1", CUSTOM_MODEL_OPTION]);
    }

    #[test]
    fn test_curated_models_cover_suggested_providers() {
        for adapter in crate::suggested_providers() {
            assert!(
                !curated_models(adapter).is_empty() || !key_storage::requires_api_key(adapter),
                "no curated fallback for {adapter}"
            );
        }
    }

    #[test]
    fn test_non_chat_filter() {
        for adapter in [AdapterKind::OpenAI, AdapterKind::Cohere] {
            assert!(is_obviously_non_chat(adapter, "text-embedding-3-small"));
            assert!(is_obviously_non_chat(adapter, "whisper-1"));
            assert!(is_obviously_non_chat(adapter, "gpt-image-1"));
            assert!(!is_obviously_non_chat(adapter, "command-a-03-2025"));
            assert!(!is_obviously_non_chat(adapter, "command-r-plus"));
            assert!(!is_obviously_non_chat(adapter, "gpt-5.1"));
            assert!(!is_obviously_non_chat(adapter, "claude-sonnet-4-6"));
        }
    }

    #[test]
    fn test_cohere_filter_drops_embed_and_rerank_prefixes() {
        let cohere = AdapterKind::Cohere;
        assert!(is_obviously_non_chat(cohere, "embed-english-v3.0"));
        assert!(is_obviously_non_chat(cohere, "embed-v4.0"));
        assert!(is_obviously_non_chat(cohere, "rerank-v3.5"));
        assert!(is_obviously_non_chat(cohere, "rerank-multilingual-v3.0"));
        // prefixes only: a marker in the middle of an id is not enough
        assert!(!is_obviously_non_chat(cohere, "command-rerank-assistant"));
    }

    #[test]
    fn test_embed_and_rerank_markers_are_cohere_only() {
        for adapter in [
            AdapterKind::OpenRouter,
            AdapterKind::Together,
            AdapterKind::Ollama,
            AdapterKind::OpenAI,
        ] {
            assert!(!is_obviously_non_chat(adapter, "embed-english-v3.0"));
            assert!(!is_obviously_non_chat(adapter, "rerank-v3.5"));
            assert!(!is_obviously_non_chat(adapter, "my-rerank-chat-model"));
            // the generic markers still apply everywhere
            assert!(is_obviously_non_chat(adapter, "text-embedding-3-small"));
        }
    }

    #[tokio::test]
    async fn test_subscription_has_no_listing() {
        use crate::config::{AiAuthMethod, AiConfig};
        let subscription = crate::route::resolve(&AiConfig {
            auth_method: AiAuthMethod::ChatgptSubscription,
            ..AiConfig::default()
        });
        // refused before any request or key lookup
        assert!(matches!(
            list_models(&subscription, &key_storage::KeyFlow::new()).await,
            Err(AiError::RequestFailed(m)) if m.contains("no model listing")
        ));
    }
}
