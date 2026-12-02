//! API key and token resolution: env vars -> the secret store -> legacy.
//!
//! Keyed by `genai`'s [`AdapterKind`] (the provider), so dbcrust does not keep
//! its own provider enum. Env var names come from genai's `default_key_env_name`.
//!
//! Keys live in the shared secret store (`dbcrust_secrets`) under
//! `ai:<provider>` (API keys) and `oauth:<name>` (OAuth/token blobs). There
//! is **no** fallback to a weaker store: a locked or unavailable store is an
//! error. The pre-store locations — the old `dbcrust` keychain entries and
//! the machine-key `ai_keys.enc` file — are read only so existing users
//! keep working until `dbcrust secrets migrate` has moved them.

use crate::AiError;
use crate::route::AiRoute;
use dbcrust_secrets::legacy::ai_keys as legacy;
use dbcrust_secrets::{RecordId, SecretError};
use genai::adapter::AdapterKind;

#[derive(Debug, Clone, PartialEq)]
pub enum KeyStorageMethod {
    /// The DBCrust secret store (OS keychain or passphrase-encrypted file).
    SecretStore,
    EnvVarHint,
}

impl std::fmt::Display for KeyStorageMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeyStorageMethod::SecretStore => write!(f, "the secure store"),
            KeyStorageMethod::EnvVarHint => write!(f, "Environment variable"),
        }
    }
}

/// Standard env var name for a provider's key (e.g. `ANTHROPIC_API_KEY`).
/// `None` for providers genai treats as keyless (e.g. Ollama).
pub fn env_var_name(adapter: AdapterKind) -> Option<&'static str> {
    adapter.default_key_env_name()
}

/// Whether this provider needs an API key at all (local providers don't).
pub fn requires_api_key(adapter: AdapterKind) -> bool {
    env_var_name(adapter).is_some()
}

/// Store id of a provider's API key: `ai:<provider>`.
pub fn store_id(adapter: AdapterKind) -> String {
    RecordId::ai(adapter.as_lower_str())
}

/// Name the *legacy* keychain entry and `ai_keys.enc` line used.
fn legacy_key_name(adapter: AdapterKind) -> String {
    legacy::legacy_key_name(adapter.as_lower_str())
}

fn storage_error(error: SecretError) -> AiError {
    AiError::KeyStorageError(error.to_string())
}

/// Where a resolved key came from. Never carries the key itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// An environment variable (by name).
    Env(&'static str),
    /// The secret store, by record id (`ai:<provider>`).
    Store(String),
    /// The pre-store keychain / `ai_keys.enc` location, by legacy name.
    Legacy(String),
}

impl std::fmt::Display for KeySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeySource::Env(name) => write!(f, "environment variable {name}"),
            KeySource::Store(id) => write!(f, "secure store ({id})"),
            KeySource::Legacy(name) => {
                write!(f, "legacy store ({name}; run `dbcrust secrets migrate`)")
            }
        }
    }
}

/// A key and where it was found. `Debug` never prints the key.
pub struct FoundKey {
    key: String,
    pub source: KeySource,
}

impl FoundKey {
    pub fn expose(&self) -> &str {
        &self.key
    }

    /// Print the one-time migration hint when a legacy key is about to be
    /// used. Lookups for display (`\ai status`) do not call this.
    pub fn note_use(&self) {
        if matches!(self.source, KeySource::Legacy(_)) {
            dbcrust_secrets::hints::hint_legacy_secret_used();
        }
    }
}

impl std::fmt::Debug for FoundKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FoundKey")
            .field("key", &"<redacted>")
            .field("source", &self.source)
            .finish()
    }
}

/// Adapters whose key is the same credential as `adapter`'s: the ones genai
/// gives the same default key env var. No list of our own — a genai upgrade
/// that adds or removes a pairing fails `credential_pairs_are_exactly_the_known_ones`.
pub fn credential_siblings(adapter: AdapterKind) -> Vec<AdapterKind> {
    let Some(env) = env_var_name(adapter) else {
        return Vec::new();
    };
    AdapterKind::all()
        .iter()
        .copied()
        .filter(|other| *other != adapter && env_var_name(*other) == Some(env))
        .collect()
}

pub(crate) fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The one key lookup for a route, shared by the request pre-flight, the
/// request itself, model listing and `\ai status`.
///
/// Order: the environment variable (shared by sibling adapters); then, for
/// the route's exact adapter first and its same-credential siblings after, the
/// secret store and then the legacy locations. Siblings are consulted only on
/// genai's default endpoint — with a custom endpoint a key must not start
/// going to a gateway it is not sent to today, so only the exact adapter's
/// records apply. Nothing is written, moved or deleted.
///
/// `Ok(None)` means no key anywhere. A locked or failing store is an `Err`
/// (unless a key was found elsewhere): it is not a missing key.
pub fn find_key(route: &AiRoute) -> Result<Option<FoundKey>, AiError> {
    find_key_with(route, process_env)
}

pub(crate) fn find_key_with(
    route: &AiRoute,
    env: fn(&str) -> Option<String>,
) -> Result<Option<FoundKey>, AiError> {
    let adapter = route.adapter;

    // 1. Environment variable (highest priority)
    if let Some(name) = env_var_name(adapter)
        && let Some(value) = env(name)
    {
        let value = value.trim();
        if !value.is_empty() {
            return Ok(Some(FoundKey {
                key: value.to_string(),
                source: KeySource::Env(name),
            }));
        }
    }

    // 2./3. The exact adapter, then its siblings: store, then legacy
    let mut candidates = vec![adapter];
    if route.endpoint.is_none() {
        candidates.extend(credential_siblings(adapter));
    }
    let mut store_problem = None;
    for candidate in candidates {
        // After a store failure (locked, no keychain) do not ask it again for
        // every sibling — a passphrase prompt would repeat.
        if store_problem.is_none() {
            let id = store_id(candidate);
            match dbcrust_secrets::default_store().get_secret(&id) {
                Ok(Some(key)) => {
                    return Ok(Some(FoundKey {
                        key: key.to_string(),
                        source: KeySource::Store(id),
                    }));
                }
                Ok(None) => {}
                Err(e) => store_problem = Some(e),
            }
        }
        let name = legacy_key_name(candidate);
        if let Some(key) = legacy::read_named(&name) {
            return Ok(Some(FoundKey {
                key,
                source: KeySource::Legacy(name),
            }));
        }
    }

    match store_problem {
        // A locked store is not a missing key: say what to do.
        Some(e) => Err(storage_error(e)),
        None => Ok(None),
    }
}

/// Store an API key with the chosen method.
pub fn store_api_key(
    adapter: AdapterKind,
    key: &str,
    method: &KeyStorageMethod,
) -> Result<(), AiError> {
    match method {
        KeyStorageMethod::SecretStore => dbcrust_secrets::default_store()
            .put_secret(&store_id(adapter), key)
            .map_err(storage_error),
        KeyStorageMethod::EnvVarHint => {
            // Never echo the key itself — it would persist in terminal
            // scrollback, tmux logs, and session recordings
            let _ = key;
            let env_name = env_var_name(adapter).unwrap_or("DBCRUST_AI_API_KEY");
            println!(
                "\nAdd this to your shell profile (paste your key in place of the placeholder):\n  export {env_name}=<your-api-key>"
            );
            Ok(())
        }
    }
}

// --- Named secrets (generic storage shared by API keys and OAuth tokens) ---

/// Name under which the ChatGPT-subscription OAuth tokens are stored.
pub const CHATGPT_TOKENS_SECRET: &str = legacy::CHATGPT_TOKENS_SECRET;

/// Store a named secret (`oauth:<name>`). Fails closed: a locked or
/// unavailable store is an error, never a weaker fallback.
pub fn store_named_secret(name: &str, value: &str) -> Result<(), AiError> {
    dbcrust_secrets::default_store()
        .put_secret(&RecordId::oauth(name), value)
        .map_err(storage_error)
}

/// Load a named secret: the store, then the legacy locations (read-only).
pub fn load_named_secret(name: &str) -> Option<String> {
    match dbcrust_secrets::default_store().get_secret(&RecordId::oauth(name)) {
        Ok(Some(value)) => return Some(value.to_string()),
        Ok(None) => {}
        Err(e) => tracing::debug!("named secret unavailable: {e}"),
    }
    let legacy = legacy::read_named(name)?;
    dbcrust_secrets::hints::hint_legacy_secret_used();
    Some(legacy)
}

/// Delete a named secret from the store and the legacy locations. Missing
/// entries are not errors.
pub fn delete_named_secret(name: &str) {
    let _ = dbcrust_secrets::default_store().delete(&RecordId::oauth(name));
    legacy::delete_named(name);
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbcrust_secrets::testing::FaultyBackend;
    use dbcrust_secrets::{MemoryBackend, SecretStore, with_store_override};
    use std::sync::Arc;

    // Tests never touch the developer's real keychain: the default store is
    // an injected in-memory backend, and the config dir auto-isolates to
    // /tmp/dbcrust_test_{pid} in test builds.

    #[test]
    fn named_secret_round_trip_uses_the_store_and_never_creates_ai_keys_enc() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store.clone(), || {
            store_named_secret("unit_test_secret", "s3cret-value").unwrap();
            assert_eq!(
                load_named_secret("unit_test_secret").as_deref(),
                Some("s3cret-value")
            );
            assert!(
                store
                    .get_secret("oauth:unit_test_secret")
                    .unwrap()
                    .is_some()
            );
            // overwrite
            store_named_secret("unit_test_secret", "v2").unwrap();
            assert_eq!(load_named_secret("unit_test_secret").as_deref(), Some("v2"));

            delete_named_secret("unit_test_secret");
            assert!(load_named_secret("unit_test_secret").is_none());
            // deleting a missing entry is fine
            delete_named_secret("unit_test_secret");
        });
        // No weak legacy file is ever written
        if let Some(path) = legacy::ai_keys_path() {
            assert!(
                !path.exists()
                    || !std::fs::read_to_string(path)
                        .unwrap()
                        .contains("unit_test_secret")
            );
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn route_for(adapter: AdapterKind, endpoint: Option<&str>) -> AiRoute {
        AiRoute::for_listing(adapter, endpoint)
    }

    fn found(route: &AiRoute) -> Option<(String, KeySource)> {
        find_key_with(route, no_env)
            .unwrap()
            .map(|f| (f.expose().to_string(), f.source))
    }

    #[test]
    fn api_key_is_stored_under_ai_provider_id() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store.clone(), || {
            let adapter = AdapterKind::Anthropic;
            store_api_key(adapter, "sk-ant-test", &KeyStorageMethod::SecretStore).unwrap();
            assert_eq!(store_id(adapter), "ai:anthropic");
            assert_eq!(
                &*store.get_secret("ai:anthropic").unwrap().unwrap(),
                "sk-ant-test"
            );
            assert_eq!(
                found(&route_for(adapter, None)),
                Some((
                    "sk-ant-test".to_string(),
                    KeySource::Store("ai:anthropic".to_string())
                ))
            );
        });
    }

    #[test]
    fn env_var_wins_over_every_stored_key() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            store_api_key(
                AdapterKind::Anthropic,
                "stored",
                &KeyStorageMethod::SecretStore,
            )
            .unwrap();
            let route = route_for(AdapterKind::Anthropic, None);
            let env =
                |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "  from-env \n".to_string());
            let key = find_key_with(&route, env).unwrap().unwrap();
            assert_eq!(key.expose(), "from-env");
            assert_eq!(key.source, KeySource::Env("ANTHROPIC_API_KEY"));
            // a blank variable is not a key
            let blank = |_: &str| Some("  ".to_string());
            let key = find_key_with(&route, blank).unwrap().unwrap();
            assert_eq!(key.source, KeySource::Store("ai:anthropic".to_string()));
        });
    }

    /// The credential pairs `\ai setup` and genai disagree on today: a key
    /// stored for one adapter must serve its sibling, the exact adapter first.
    #[test]
    fn sibling_keys_are_found_exact_adapter_first() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            let resp = route_for(AdapterKind::OpenAIResp, None);

            // nothing stored
            assert_eq!(found(&resp), None);

            // only the sibling's record (what `\ai setup` writes for openai)
            store_api_key(
                AdapterKind::OpenAI,
                "k-openai",
                &KeyStorageMethod::SecretStore,
            )
            .unwrap();
            assert_eq!(
                found(&resp),
                Some((
                    "k-openai".to_string(),
                    KeySource::Store("ai:openai".to_string())
                ))
            );

            // both: the exact adapter's record wins
            store_api_key(
                AdapterKind::OpenAIResp,
                "k-resp",
                &KeyStorageMethod::SecretStore,
            )
            .unwrap();
            assert_eq!(
                found(&resp),
                Some((
                    "k-resp".to_string(),
                    KeySource::Store("ai:openai_resp".to_string())
                ))
            );
            // and the other direction
            assert_eq!(
                found(&route_for(AdapterKind::OpenAI, None)),
                Some((
                    "k-openai".to_string(),
                    KeySource::Store("ai:openai".to_string())
                ))
            );

            // an unrelated provider never borrows it
            assert_eq!(found(&route_for(AdapterKind::Anthropic, None)), None);
            assert_eq!(found(&route_for(AdapterKind::Groq, None)), None);
        });
    }

    #[test]
    fn gemini_and_interactions_share_a_key() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            store_api_key(AdapterKind::Gemini, "g", &KeyStorageMethod::SecretStore).unwrap();
            assert_eq!(
                found(&route_for(AdapterKind::GeminiIx, None)).map(|k| k.1),
                Some(KeySource::Store("ai:gemini".to_string()))
            );
        });
    }

    #[test]
    fn a_custom_endpoint_uses_the_exact_adapters_record_only() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            store_api_key(
                AdapterKind::OpenAI,
                "k-openai",
                &KeyStorageMethod::SecretStore,
            )
            .unwrap();
            let gateway = route_for(AdapterKind::OpenAIResp, Some("http://gw.invalid/v1/"));
            // the sibling's key must not start going to a gateway
            assert_eq!(found(&gateway), None);
            store_api_key(
                AdapterKind::OpenAIResp,
                "k-resp",
                &KeyStorageMethod::SecretStore,
            )
            .unwrap();
            assert_eq!(found(&gateway).map(|k| k.0), Some("k-resp".to_string()));
        });
    }

    #[test]
    fn a_failing_store_is_reported_not_called_missing() {
        let faulty = Arc::new(FaultyBackend::new(MemoryBackend::new()));
        faulty.fail_get_with(SecretError::Locked("passphrase needed".to_string()));
        let store = Arc::new(SecretStore::with_backend(faulty, None));
        with_store_override(store, || {
            let err = find_key_with(&route_for(AdapterKind::OpenAIResp, None), no_env).unwrap_err();
            assert!(matches!(err, AiError::KeyStorageError(_)), "{err}");
            assert!(err.to_string().contains("locked"), "{err}");
            // …but an environment key still works without touching the store
            let env = |_: &str| Some("env-key".to_string());
            let key = find_key_with(&route_for(AdapterKind::OpenAIResp, None), env)
                .unwrap()
                .unwrap();
            assert_eq!(key.source, KeySource::Env("OPENAI_API_KEY"));
        });
    }

    /// Writes one legacy `ai_keys.enc` line and removes it again. Uses an
    /// adapter no other test touches (the file is shared by the process).
    struct LegacyLine(String);

    impl LegacyLine {
        fn write(adapter: AdapterKind, key: &str) -> Option<Self> {
            let path = legacy::ai_keys_path()?;
            let name = legacy_key_name(adapter);
            let line = format!(
                "{name}={}\n",
                dbcrust_secrets::legacy::password_encryption::legacy_encrypt_for_tests(key)
            );
            std::fs::create_dir_all(path.parent()?).ok()?;
            let mut existing = std::fs::read_to_string(&path).unwrap_or_default();
            existing.push_str(&line);
            std::fs::write(&path, existing).ok()?;
            Some(LegacyLine(name))
        }
    }

    impl Drop for LegacyLine {
        fn drop(&mut self) {
            legacy::delete_named(&self.0);
        }
    }

    #[test]
    fn a_legacy_key_is_the_last_resort_and_the_store_wins() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            let adapter = AdapterKind::Cohere;
            let route = route_for(adapter, None);
            let Some(_line) = LegacyLine::write(adapter, "legacy-key") else {
                return; // no config dir in this environment
            };
            let (key, source) = found(&route).expect("legacy key");
            assert_eq!(key, "legacy-key");
            assert_eq!(source, KeySource::Legacy(legacy_key_name(adapter)));
            store_api_key(adapter, "store-key", &KeyStorageMethod::SecretStore).unwrap();
            assert_eq!(found(&route).unwrap().0, "store-key");
        });
    }

    #[test]
    fn credential_pairs_are_exactly_the_known_ones() {
        // Adapters sharing a default key env var are one credential. This is
        // what lets a key stored for `openai` serve `openai_resp`. A genai
        // upgrade that adds a pair, or splits one, must be reviewed here.
        let mut groups: std::collections::BTreeMap<&str, Vec<AdapterKind>> = Default::default();
        for adapter in AdapterKind::all() {
            if let Some(env) = env_var_name(*adapter) {
                groups.entry(env).or_default().push(*adapter);
            }
        }
        let mut shared: Vec<Vec<AdapterKind>> = groups
            .into_values()
            .filter(|group| group.len() > 1)
            .collect();
        for group in &mut shared {
            group.sort_by_key(|a| a.as_lower_str());
        }
        shared.sort_by_key(|group| group[0].as_lower_str());
        assert_eq!(
            shared,
            vec![
                vec![AdapterKind::Gemini, AdapterKind::GeminiIx],
                vec![AdapterKind::OpenAI, AdapterKind::OpenAIResp],
            ],
            "adapters sharing an API key env var changed; review credential_siblings"
        );

        // …and each pair talks to the same default host, so a shared key
        // never goes somewhere the exact adapter's key would not.
        dbcrust_core::tls::install_default_crypto_provider();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = genai::Client::new().unwrap();
        for group in shared {
            let mut hosts = Vec::new();
            for adapter in &group {
                let target = rt
                    .block_on(client.resolve_service_target(genai::ModelIden::new(*adapter, "m")))
                    .unwrap();
                hosts.push(target.endpoint.base_url().to_string());
            }
            assert!(
                hosts.windows(2).all(|pair| pair[0] == pair[1]),
                "{group:?} no longer share a default endpoint: {hosts:?}"
            );
        }
    }

    #[test]
    fn found_key_debug_never_prints_the_key() {
        let key = FoundKey {
            key: "sk-secret".to_string(),
            source: KeySource::Env("X"),
        };
        assert!(!format!("{key:?}").contains("sk-secret"));
    }

    #[test]
    fn locked_store_fails_closed_without_a_weak_fallback() {
        let faulty = Arc::new(FaultyBackend::new(MemoryBackend::new()));
        faulty.fail_put_with(SecretError::Locked("passphrase needed".to_string()));
        let store = Arc::new(SecretStore::with_backend(faulty, None));
        with_store_override(store, || {
            let err = store_named_secret("unit_test_locked", "value").unwrap_err();
            let message = err.to_string();
            assert!(message.contains("locked"), "{message}");
            assert!(message.contains("dbcrust secrets unlock"), "{message}");
            if let Some(path) = legacy::ai_keys_path() {
                assert!(
                    !path.exists()
                        || !std::fs::read_to_string(path)
                            .unwrap()
                            .contains("unit_test_locked"),
                    "a locked store must not downgrade to ai_keys.enc"
                );
            }
        });
    }
}
