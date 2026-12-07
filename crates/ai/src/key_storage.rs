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

use crate::route::{AiRoute, RouteSource};
use crate::{AiError, same_provider};
use dbcrust_secrets::legacy::ai_keys as legacy;
use dbcrust_secrets::{RecordId, SecretError};
use genai::adapter::AdapterKind;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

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

/// Adapters genai can authenticate without a key dbcrust found: oMLX runs
/// keyless (its `OMLX_API_KEY` is optional), and Bedrock's API adapter also
/// reads AWS's own `AWS_BEARER_TOKEN_BEDROCK`, which is not the env var
/// [`env_var_name`] reports. For these a missing key is not an error here:
/// the request goes to genai, which decides.
pub fn genai_authenticates_itself(adapter: AdapterKind) -> bool {
    matches!(adapter, AdapterKind::Omlx | AdapterKind::BedrockApi)
}

/// Whether a request or listing for `route` must fail early, with a message
/// naming `\ai setup`, when no key is found (or the store fails). Not under a
/// subscription (OAuth), not for keyless or self-authenticating adapters, and
/// not with a custom endpoint a gateway may serve keyless — unless genai
/// ignores that endpoint for the adapter, so the request goes to the real
/// provider after all.
pub fn preflight_requires_key(route: &AiRoute) -> bool {
    route.source != RouteSource::Subscription
        && requires_api_key(route.adapter)
        && !genai_authenticates_itself(route.adapter)
        && (route.endpoint.is_none() || route.endpoint_is_ignored())
}

/// Whether `\ai provider <chosen>` should offer to store a key (when none is
/// found): only for a key the resolved route would actually read. Not under a
/// subscription, not when the model's own prefix sends the request to another
/// provider, and — with a custom endpoint — only when the route's adapter is
/// the chosen one: a key stored for `openai` is never read by an
/// `openai_resp` route on a custom endpoint, so prompting would just overwrite
/// `ai:openai` every time.
pub fn should_prompt_for_key(route: &AiRoute, chosen: AdapterKind) -> bool {
    route.source != RouteSource::Subscription
        && requires_api_key(chosen)
        && same_provider(route.adapter, chosen)
        && (route.endpoint.is_none() || route.adapter == chosen)
}

/// After `\ai setup` stored a key for `stored_for`: a diagnostic when the
/// final route would not read it. With a custom endpoint a `gpt-5*` model is
/// the `openai_resp` adapter, which does not read the key stored for `openai`.
/// It says what the route does, not where a key should go: the same records
/// serve api.openai.com, so a gateway key must not end up there by advice. The
/// one hint offered is safe: `openai::<model>` routes through the `openai`
/// adapter, which reads that key, for a gateway that speaks Chat Completions.
pub fn setup_key_note(route: &AiRoute, stored_for: AdapterKind) -> Option<String> {
    if route.source == RouteSource::Subscription
        || route.endpoint.is_none()
        || route.adapter == stored_for
        || !same_provider(route.adapter, stored_for)
    {
        return None;
    }
    let mut note = format!(
        "Note: with a custom endpoint, model \"{}\" uses the {} adapter, which does not read a key saved in the secure store for {}.",
        route.model,
        route.adapter.as_str(),
        stored_for.as_lower_str(),
    );
    if stored_for == AdapterKind::OpenAI {
        let name = route
            .model
            .split_once("::")
            .map_or(route.model.as_str(), |(_, name)| name);
        note.push_str(&format!(
            " If the endpoint speaks Chat Completions, \\ai model openai::{name} uses the {} adapter, which does.",
            stored_for.as_str()
        ));
    }
    Some(note)
}

/// The warning `\ai provider` prints, before it asks for a key, when a custom
/// endpoint is configured: that endpoint receives the requests and any API key
/// the route sends. `None` when it does not apply — under a subscription,
/// without an endpoint, for a provider that has no key to send (a custom
/// `genai_N` provider can still authenticate from `GENAI_<N>_API_KEY`), or when
/// genai ignores the override for the route. The endpoint is shown as
/// scheme, host and port only.
pub fn custom_endpoint_warning(route: &AiRoute) -> Option<String> {
    let endpoint = route.endpoint.as_deref()?;
    if route.source == RouteSource::Subscription
        || route.endpoint_is_ignored()
        || !(requires_api_key(route.adapter) || matches!(route.adapter, AdapterKind::Custom(_)))
    {
        return None;
    }
    Some(format!(
        "Warning: a custom endpoint is configured ({}); requests and any API key are configured to go there. Run \\ai setup to change it.",
        crate::route::display_endpoint(endpoint)
    ))
}

/// The variable genai itself reads for a custom `genai_<N>` provider
/// (`GENAI_<N>_API_KEY`) when it is set. genai uses it whenever dbcrust finds no
/// key of its own, so the provider is not keyless then.
fn genai_custom_key_env(adapter: AdapterKind, env: fn(&str) -> Option<String>) -> Option<String> {
    let AdapterKind::Custom(n) = adapter else {
        return None;
    };
    let name = format!("GENAI_{n}_API_KEY");
    env(&name).is_some().then_some(name)
}

/// The `API key:` line of `\ai status`, from the resolved route and its key
/// lookup.
pub fn key_status_line(route: &AiRoute, lookup: &Result<Option<FoundKey>, AiError>) -> String {
    key_status_line_with(route, lookup, process_env)
}

/// [`key_status_line`] with the environment injected: pure, so the wording is
/// tested.
fn key_status_line_with(
    route: &AiRoute,
    lookup: &Result<Option<FoundKey>, AiError>,
    env: fn(&str) -> Option<String>,
) -> String {
    if let Some(name) = genai_custom_key_env(route.adapter, env) {
        let line = format!("API key: environment variable {name} (read by genai)");
        match lookup {
            Ok(None) => return line,
            Err(e) => return format!("{line}; an optional stored key could not be read: {e}"),
            Ok(Some(_)) => {}
        }
    }
    match lookup {
        Ok(Some(found)) => format!("API key: {}", found.source),
        Ok(None) if !requires_api_key(route.adapter) => {
            "API key: not required (keyless provider)".to_string()
        }
        Ok(None) if genai_authenticates_itself(route.adapter) => {
            "API key: none stored (optional: genai may authenticate another way)".to_string()
        }
        Ok(None) if route.endpoint.is_some() && !route.endpoint_is_ignored() => {
            "API key: none for this endpoint (sent only if set for this provider)".to_string()
        }
        Ok(None) => "API key: NOT SET (run \\ai setup)".to_string(),
        Err(e) if !requires_api_key(route.adapter) => format!(
            "API key: not required (keyless provider); an optional stored key could not be read: {e}"
        ),
        Err(e) => format!("API key: unavailable ({e})"),
    }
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

/// The places a key lookup reads besides the secret store (which tests
/// replace with `with_store_override`): the process environment and the
/// legacy keychain / `ai_keys.enc`. Both are function pointers so a test can
/// give a lookup a fixed answer instead of touching the real environment or
/// the shared legacy file.
#[derive(Clone, Copy)]
pub(crate) struct KeySources {
    pub env: fn(&str) -> Option<String>,
    pub legacy: fn(&str) -> Option<String>,
}

impl Default for KeySources {
    fn default() -> Self {
        KeySources {
            env: process_env,
            legacy: legacy::read_named,
        }
    }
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
    find_key_with(route, &KeySources::default())
}

pub(crate) fn find_key_with(
    route: &AiRoute,
    sources: &KeySources,
) -> Result<Option<FoundKey>, AiError> {
    KeyFlow::with_sources(*sources).find_key(route)
}

/// The key lookups of one interactive command (`\ai setup`, `\ai model`,
/// `\ai provider`). Each record is read at most once and the answer reused;
/// once the secure store fails — a cancelled unlock, a wrong passphrase, a
/// locked or missing keychain — it is not asked again. So one command shows at
/// most one unlock prompt. A flow ends with its command: the next one asks
/// again.
#[derive(Default)]
pub struct KeyFlow {
    sources: KeySources,
    seen: Mutex<Seen>,
}

/// What a [`KeyFlow`] has learned. Holds keys: no `Debug`.
#[derive(Default)]
struct Seen {
    store: HashMap<String, Option<String>>,
    legacy: HashMap<String, Option<String>>,
    store_failure: Option<String>,
}

impl Seen {
    /// The store's record. The store is asked only for an id not read yet, and
    /// only while it has not failed.
    fn stored(&mut self, id: &str) -> Option<String> {
        if let Some(known) = self.store.get(id) {
            return known.clone();
        }
        if self.store_failure.is_some() {
            return None;
        }
        match dbcrust_secrets::default_store().get_secret(id) {
            Ok(value) => {
                let value = value.map(|key| key.to_string());
                self.store.insert(id.to_string(), value.clone());
                value
            }
            Err(e) => {
                self.store_failure = Some(e.to_string());
                None
            }
        }
    }
}

impl KeyFlow {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_sources(sources: KeySources) -> Self {
        KeyFlow {
            sources,
            seen: Mutex::default(),
        }
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// [`find_key`] within this flow.
    pub fn find_key(&self, route: &AiRoute) -> Result<Option<FoundKey>, AiError> {
        let env = self.sources.env;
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
        let mut seen = self.seen();
        for candidate in candidates {
            let id = store_id(candidate);
            if let Some(key) = seen.stored(&id) {
                return Ok(Some(FoundKey {
                    key,
                    source: KeySource::Store(id),
                }));
            }
            let name = legacy_key_name(candidate);
            let legacy = seen
                .legacy
                .entry(name.clone())
                .or_insert_with(|| (self.sources.legacy)(&name));
            if let Some(key) = legacy.clone() {
                return Ok(Some(FoundKey {
                    key,
                    source: KeySource::Legacy(name),
                }));
            }
        }

        match &seen.store_failure {
            // A locked store is not a missing key: say what to do.
            Some(e) => Err(AiError::KeyStorageError(e.clone())),
            None => Ok(None),
        }
    }

    /// [`store_api_key`] within this flow: a cancelled or refused unlock here
    /// also stops the later lookups from asking again.
    pub fn store_api_key(
        &self,
        adapter: AdapterKind,
        key: &str,
        method: &KeyStorageMethod,
    ) -> Result<(), AiError> {
        if *method != KeyStorageMethod::SecretStore {
            return store_api_key(adapter, key, method);
        }
        let id = store_id(adapter);
        match dbcrust_secrets::default_store().put_secret(&id, key) {
            Ok(()) => {
                self.seen().store.insert(id, Some(key.to_string()));
                Ok(())
            }
            Err(e) => {
                if matches!(e, SecretError::Locked(_) | SecretError::Denied(_)) {
                    self.seen().store_failure = Some(e.to_string());
                }
                Err(storage_error(e))
            }
        }
    }

    /// Whether the other adapter of `listed`'s provider (OpenAI and OpenAI
    /// Responses) would send a different key than `listed` does: two different
    /// keys are stored, one under each. A bare pick from `listed`'s models
    /// could then change keys, so [`crate::route::model_to_save`] keeps the
    /// listed adapter. `false` with one key, the same key twice, an environment
    /// variable, a custom endpoint (picks keep the adapter there anyway), or no
    /// readable key.
    ///
    /// Unknown is `false` too: with a locked or cancelled store a pick is saved
    /// as if there were one key (bare on the default endpoint), rather than
    /// moved to another API on a guess. Both adapters use the same host there.
    pub fn sibling_uses_another_key(&self, listed: &AiRoute) -> bool {
        if listed.endpoint.is_some() || listed.source == RouteSource::Subscription {
            return false;
        }
        let siblings: Vec<AdapterKind> = credential_siblings(listed.adapter)
            .into_iter()
            .filter(|sibling| same_provider(*sibling, listed.adapter))
            .collect();
        if siblings.is_empty() {
            return false;
        }
        let Ok(Some(used)) = self.find_key(listed) else {
            return false;
        };
        siblings.into_iter().any(|sibling| {
            matches!(
                self.find_key(&AiRoute::for_listing(sibling, None)),
                Ok(Some(other)) if other.expose() != used.expose()
            )
        })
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
    use dbcrust_secrets::testing::{CancelledPassphrase, FaultyBackend};
    use dbcrust_secrets::{
        FixedPassphrase, KdfParams, KeySource as SecretsKeySource, MemoryBackend,
        PassphraseFileBackend, SecretStore, with_store_override,
    };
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

    fn no_legacy(_: &str) -> Option<String> {
        None
    }

    /// Neither the process environment nor the shared legacy `ai_keys.enc`:
    /// the lookup sees only the injected store.
    const NO_SOURCES: KeySources = KeySources {
        env: no_env,
        legacy: no_legacy,
    };

    fn route_for(adapter: AdapterKind, endpoint: Option<&str>) -> AiRoute {
        AiRoute::for_listing(adapter, endpoint)
    }

    fn found(route: &AiRoute) -> Option<(String, KeySource)> {
        find_key_with(route, &NO_SOURCES)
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
            let env = KeySources {
                env: |name| (name == "ANTHROPIC_API_KEY").then(|| "  from-env \n".to_string()),
                ..NO_SOURCES
            };
            let key = find_key_with(&route, &env).unwrap().unwrap();
            assert_eq!(key.expose(), "from-env");
            assert_eq!(key.source, KeySource::Env("ANTHROPIC_API_KEY"));
            // a blank variable is not a key
            let blank = KeySources {
                env: |_| Some("  ".to_string()),
                ..NO_SOURCES
            };
            let key = find_key_with(&route, &blank).unwrap().unwrap();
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

    /// A pick from the list keeps the key the list was fetched with. Only two
    /// different keys under `openai` and `openai_resp` need a prefix for that.
    #[rstest::rstest]
    // both stored: the pick that would change adapter keeps the listed one
    #[case(Some("k1"), Some("k2"), "gpt-5.1", "gpt-4o", "openai_resp::gpt-4o")]
    #[case(Some("k1"), Some("k2"), "gpt-4o", "gpt-5-mini", "openai::gpt-5-mini")]
    // …a pick that stays on the adapter is bare
    #[case(Some("k1"), Some("k2"), "gpt-5.1", "gpt-5-mini", "gpt-5-mini")]
    #[case(Some("k1"), Some("k2"), "gpt-4o", "gpt-4o-mini", "gpt-4o-mini")]
    // one record (what `\ai setup` writes), or the same key twice: bare
    #[case(Some("k1"), None, "gpt-5.1", "gpt-4o", "gpt-4o")]
    #[case(Some("k1"), None, "gpt-4o", "gpt-5-mini", "gpt-5-mini")]
    #[case(None, Some("k2"), "gpt-5.1", "gpt-4o", "gpt-4o")]
    #[case(None, Some("k2"), "gpt-4o", "gpt-5-mini", "gpt-5-mini")]
    #[case(Some("k1"), Some("k1"), "gpt-5.1", "gpt-4o", "gpt-4o")]
    #[case(None, None, "gpt-5.1", "gpt-4o", "gpt-4o")]
    fn a_pick_keeps_the_key_the_list_was_fetched_with(
        #[case] openai: Option<&str>,
        #[case] openai_resp: Option<&str>,
        #[case] current: &str,
        #[case] picked: &str,
        #[case] saved: &str,
    ) {
        use crate::config::AiConfig;
        use crate::route::{model_to_save, picker_route, resolve};
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            for (adapter, key) in [
                (AdapterKind::OpenAI, openai),
                (AdapterKind::OpenAIResp, openai_resp),
            ] {
                if let Some(key) = key {
                    store_api_key(adapter, key, &KeyStorageMethod::SecretStore).unwrap();
                }
            }
            let config = AiConfig {
                enabled: true,
                provider: "openai".to_string(),
                model: current.to_string(),
                ..AiConfig::default()
            };
            let listed = picker_route(&config);
            let other = KeyFlow::with_sources(NO_SOURCES).sibling_uses_another_key(&listed);
            let model = model_to_save(&config, &listed, picked, other).unwrap();
            assert_eq!(model, saved);
            let next = resolve(&AiConfig { model, ..config });
            assert_eq!(found(&next).map(|k| k.0), found(&listed).map(|k| k.0));
        });
    }

    #[test]
    fn a_second_key_matters_only_where_a_pick_could_switch_to_it() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            for (adapter, key) in [
                (AdapterKind::OpenAI, "k-openai"),
                (AdapterKind::Gemini, "g"),
                (AdapterKind::GeminiIx, "g-ix"),
            ] {
                store_api_key(adapter, key, &KeyStorageMethod::SecretStore).unwrap();
            }
            let differs = |adapter, endpoint, sources: &KeySources| {
                KeyFlow::with_sources(*sources)
                    .sibling_uses_another_key(&route_for(adapter, endpoint))
            };
            // a legacy record of the other adapter is a second key too
            assert!(differs(AdapterKind::OpenAI, None, &LEGACY));
            assert!(differs(AdapterKind::OpenAIResp, None, &LEGACY));
            // the environment variable serves both adapters
            let env = KeySources {
                env: |_| Some("env-key".to_string()),
                ..LEGACY
            };
            assert!(!differs(AdapterKind::OpenAI, None, &env));
            // a custom endpoint keeps the adapter without asking
            assert!(!differs(
                AdapterKind::OpenAI,
                Some("http://gw.invalid/v1/"),
                &LEGACY
            ));
            // Gemini's pair is two providers for a pick: always exact already
            assert!(!differs(AdapterKind::Gemini, None, &NO_SOURCES));
            assert!(!differs(AdapterKind::Anthropic, None, &LEGACY));
        });
        let faulty = Arc::new(FaultyBackend::new(MemoryBackend::new()));
        faulty.fail_get_with(SecretError::Locked("passphrase needed".to_string()));
        let locked = Arc::new(SecretStore::with_backend(faulty, None));
        with_store_override(locked, || {
            let route = route_for(AdapterKind::OpenAI, None);
            assert!(!KeyFlow::with_sources(NO_SOURCES).sibling_uses_another_key(&route));
        });
    }

    /// The lookups `\ai model` and `\ai setup` make, against a real encrypted
    /// file whose unlock prompt the user cancels: one prompt per command.
    #[rstest::rstest]
    #[case::model(false)]
    #[case::setup_storing_a_key(true)]
    fn a_cancelled_unlock_is_not_asked_again_in_the_same_flow(#[case] stores_a_key: bool) {
        use crate::config::AiConfig;
        use crate::route::{model_to_save, picker_route, setup_default_model};
        let dir = std::env::temp_dir().join(format!("dbcrust_ai_flow_{}", uuid::Uuid::new_v4()));
        let file = |passphrase| {
            let backend =
                PassphraseFileBackend::in_dir(&dir, SecretsKeySource::Passphrase(passphrase))
                    .with_kdf_params(KdfParams::INSECURE_FOR_TESTS);
            Arc::new(SecretStore::with_backend(Arc::new(backend), None))
        };
        with_store_override(
            file(Arc::new(FixedPassphrase::new("correct horse"))),
            || {
                for (adapter, key) in [(AdapterKind::OpenAI, "k1"), (AdapterKind::OpenAIResp, "k2")]
                {
                    store_api_key(adapter, key, &KeyStorageMethod::SecretStore).unwrap();
                }
            },
        );

        dbcrust_core::tls::install_default_crypto_provider();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let prompt = Arc::new(CancelledPassphrase::default());
        let config = AiConfig {
            enabled: true,
            provider: "openai".to_string(),
            model: "claude-sonnet-4-6".to_string(),
            ..AiConfig::default()
        };
        with_store_override(file(prompt.clone()), || {
            let flow = KeyFlow::with_sources(NO_SOURCES);
            if stores_a_key {
                let stored =
                    flow.store_api_key(AdapterKind::OpenAI, "new", &KeyStorageMethod::SecretStore);
                assert!(matches!(stored, Err(AiError::KeyStorageError(_))));
            }
            let listed = route_for(AdapterKind::OpenAI, None);
            // setup's preselected model
            let other = flow.sibling_uses_another_key(&listed);
            assert!(!other, "unknown keys are not different keys");
            setup_default_model(&config, &config, &listed, other);
            // the listing says why there is no list, without a request
            let listing = runtime.block_on(crate::model_listing::list_models_in(
                &listed,
                &flow,
                crate::http::Proxies::Off,
            ));
            assert!(
                matches!(&listing, Err(AiError::KeyStorageError(m)) if m.contains("cancelled")),
                "{listing:?}"
            );
            // …and the pick after it
            let other = flow.sibling_uses_another_key(&listed);
            assert_eq!(
                model_to_save(&config, &picker_route(&config), "gpt-4o", other).as_deref(),
                Some("gpt-4o")
            );
            assert!(flow.find_key(&listed).is_err());
            assert_eq!(prompt.asked(), 1);

            // the next command may ask again
            assert!(KeyFlow::with_sources(NO_SOURCES).find_key(&listed).is_err());
            assert_eq!(prompt.asked(), 2);
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_flow_reads_each_record_once() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store.clone(), || {
            let flow = KeyFlow::with_sources(NO_SOURCES);
            let route = route_for(AdapterKind::Anthropic, None);
            let key = |flow: &KeyFlow| {
                flow.find_key(&route)
                    .unwrap()
                    .map(|k| k.expose().to_string())
            };
            flow.store_api_key(
                AdapterKind::Anthropic,
                "one",
                &KeyStorageMethod::SecretStore,
            )
            .unwrap();
            assert_eq!(key(&flow).as_deref(), Some("one"));
            store.delete("ai:anthropic").unwrap();
            assert_eq!(key(&flow).as_deref(), Some("one"));
            assert_eq!(key(&KeyFlow::with_sources(NO_SOURCES)), None);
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
            let err =
                find_key_with(&route_for(AdapterKind::OpenAIResp, None), &NO_SOURCES).unwrap_err();
            assert!(matches!(err, AiError::KeyStorageError(_)), "{err}");
            assert!(err.to_string().contains("locked"), "{err}");
            // …but an environment key still works without touching the store
            let env = KeySources {
                env: |_| Some("env-key".to_string()),
                ..NO_SOURCES
            };
            let key = find_key_with(&route_for(AdapterKind::OpenAIResp, None), &env)
                .unwrap()
                .unwrap();
            assert_eq!(key.source, KeySource::Env("OPENAI_API_KEY"));
        });
    }

    /// Legacy records by name, standing in for the keychain and the shared
    /// `ai_keys.enc` (which other tests in the process also use).
    fn legacy_cohere_and_resp(name: &str) -> Option<String> {
        match name {
            "cohere_api_key" => Some("legacy-cohere".to_string()),
            "openai_resp_api_key" => Some("legacy-resp".to_string()),
            _ => None,
        }
    }

    const LEGACY: KeySources = KeySources {
        env: no_env,
        legacy: legacy_cohere_and_resp,
    };

    #[test]
    fn a_legacy_key_is_the_last_resort_and_the_store_wins() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            let adapter = AdapterKind::Cohere;
            let route = route_for(adapter, None);
            assert_eq!(legacy_key_name(adapter), "cohere_api_key");
            let key = find_key_with(&route, &LEGACY).unwrap().unwrap();
            assert_eq!(key.expose(), "legacy-cohere");
            assert_eq!(key.source, KeySource::Legacy("cohere_api_key".to_string()));
            // a provider with no legacy record has nothing
            assert!(
                find_key_with(&route_for(AdapterKind::Groq, None), &LEGACY)
                    .unwrap()
                    .is_none()
            );
            store_api_key(adapter, "store-key", &KeyStorageMethod::SecretStore).unwrap();
            let key = find_key_with(&route, &LEGACY).unwrap().unwrap();
            assert_eq!(key.expose(), "store-key");
            assert_eq!(key.source, KeySource::Store("ai:cohere".to_string()));
        });
    }

    #[test]
    fn the_exact_adapters_legacy_key_beats_a_sibling_store_record() {
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            store_api_key(
                AdapterKind::OpenAI,
                "k-openai",
                &KeyStorageMethod::SecretStore,
            )
            .unwrap();
            let route = route_for(AdapterKind::OpenAIResp, None);
            let key = find_key_with(&route, &LEGACY).unwrap().unwrap();
            assert_eq!(key.expose(), "legacy-resp");
            // with a custom endpoint the legacy record of the exact adapter is
            // still the only candidate
            let gateway = route_for(AdapterKind::OpenAIResp, Some("http://gw.invalid/v1/"));
            assert_eq!(
                find_key_with(&gateway, &LEGACY).unwrap().unwrap().expose(),
                "legacy-resp"
            );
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
    fn preflight_is_skipped_where_genai_can_authenticate_another_way() {
        let route = |adapter, endpoint| route_for(adapter, endpoint);
        // an ordinary keyed provider on its default endpoint: required
        assert!(preflight_requires_key(&route(AdapterKind::Anthropic, None)));
        assert!(preflight_requires_key(&route(
            AdapterKind::OpenAIResp,
            None
        )));
        // a gateway may be keyless
        assert!(!preflight_requires_key(&route(
            AdapterKind::Anthropic,
            Some("http://gw.invalid/")
        )));
        // …unless genai ignores the endpoint: the real provider gets the request
        assert!(preflight_requires_key(&route(
            AdapterKind::Zai,
            Some("http://gw.invalid/")
        )));
        // keyless adapters
        assert!(!preflight_requires_key(&route(AdapterKind::Ollama, None)));
        // oMLX works without a key; Bedrock can use AWS_BEARER_TOKEN_BEDROCK alone
        for adapter in [AdapterKind::Omlx, AdapterKind::BedrockApi] {
            assert!(genai_authenticates_itself(adapter), "{adapter}");
            assert!(!preflight_requires_key(&route(adapter, None)), "{adapter}");
        }
    }

    #[test]
    fn should_prompt_only_for_a_key_the_route_reads() {
        use crate::config::AiConfig;
        let cfg = |provider: &str, model: &str, endpoint: Option<&str>| AiConfig {
            enabled: true,
            provider: provider.to_string(),
            model: model.to_string(),
            endpoint: endpoint.map(str::to_string),
            ..AiConfig::default()
        };
        let route = |c: &AiConfig| crate::route::resolve(c);
        let gateway = Some("http://gw.invalid/v1/");

        // default endpoint: the sibling serves the route, so prompt
        let c = cfg("openai", "gpt-5.1", None);
        assert!(should_prompt_for_key(&route(&c), AdapterKind::OpenAI));
        // custom endpoint + gpt-5*: the route reads `openai_resp`, not `ai:openai`
        let c = cfg("openai", "gpt-5.1", gateway);
        assert_eq!(route(&c).adapter, AdapterKind::OpenAIResp);
        assert!(!should_prompt_for_key(&route(&c), AdapterKind::OpenAI));
        // custom endpoint + a chat model: the route is `openai`, so prompt
        let c = cfg("openai", "gpt-4o", gateway);
        assert!(should_prompt_for_key(&route(&c), AdapterKind::OpenAI));
        // the model's own prefix sends the request elsewhere
        let c = cfg("openai", "anthropic::claude-sonnet-4-6", None);
        assert!(!should_prompt_for_key(&route(&c), AdapterKind::OpenAI));
        // keyless provider
        let c = cfg("ollama", "llama3.1", None);
        assert!(!should_prompt_for_key(&route(&c), AdapterKind::Ollama));
        // a subscription uses no key
        let c = AiConfig {
            auth_method: crate::config::AiAuthMethod::ChatgptSubscription,
            ..cfg("openai", "gpt-5.5", None)
        };
        assert!(!should_prompt_for_key(&route(&c), AdapterKind::OpenAI));
    }

    #[test]
    fn setup_says_what_the_route_reads_and_gives_no_advice_on_where_to_put_a_key() {
        use crate::config::AiConfig;
        let cfg = |model: &str, endpoint: Option<&str>| AiConfig {
            enabled: true,
            provider: "openai".to_string(),
            model: model.to_string(),
            endpoint: endpoint.map(str::to_string),
            ..AiConfig::default()
        };
        let note = |c: &AiConfig| setup_key_note(&crate::route::resolve(c), AdapterKind::OpenAI);

        let text = note(&cfg("gpt-5.1", Some("http://gw.invalid/v1/"))).unwrap();
        // diagnostic: what the route does, and the one safe way out
        assert!(text.contains("OpenAIResp adapter"), "{text}");
        assert!(
            text.contains("does not read a key saved in the secure store for openai"),
            "{text}"
        );
        assert!(text.contains("\\ai model openai::gpt-5.1"), "{text}");
        // no advice on where to put a key, no claim about what was stored,
        // and the endpoint is not repeated
        assert!(!text.contains("OPENAI_API_KEY"), "{text}");
        assert!(!text.contains("ai:openai_resp"), "{text}");
        assert!(!text.contains("openai_resp record"), "{text}");
        assert!(!text.contains("just stored"), "{text}");
        assert!(!text.contains("gw.invalid"), "{text}");
        // nothing to say when the route finds the key
        assert_eq!(note(&cfg("gpt-5.1", None)), None);
        assert_eq!(note(&cfg("gpt-4o", Some("http://gw.invalid/v1/"))), None);
    }

    #[test]
    fn the_openai_namespace_hint_reads_the_stored_openai_key() {
        use crate::config::AiConfig;
        let config = AiConfig {
            enabled: true,
            provider: "openai".to_string(),
            model: "openai::gpt-5.1".to_string(),
            endpoint: Some("http://gw.invalid/v1/".to_string()),
            ..AiConfig::default()
        };
        let route = crate::route::resolve(&config);
        assert_eq!(route.adapter, AdapterKind::OpenAI);
        // the route the hint points at needs no note, and finds `ai:openai`
        assert_eq!(setup_key_note(&route, AdapterKind::OpenAI), None);
        let store = Arc::new(SecretStore::in_memory());
        with_store_override(store, || {
            store_api_key(
                AdapterKind::OpenAI,
                "k-openai",
                &KeyStorageMethod::SecretStore,
            )
            .unwrap();
            const NONE: KeySources = KeySources {
                env: |_| None,
                legacy: |_| None,
            };
            let found = find_key_with(&route, &NONE).unwrap().unwrap();
            assert_eq!(found.expose(), "k-openai");
            assert_eq!(found.source, KeySource::Store("ai:openai".to_string()));
        });
    }

    #[test]
    fn the_endpoint_warning_applies_only_where_a_key_could_go() {
        use crate::config::{AiAuthMethod, AiConfig};
        let cfg = |provider: &str, model: &str, endpoint: Option<&str>| AiConfig {
            enabled: true,
            provider: provider.to_string(),
            model: model.to_string(),
            endpoint: endpoint.map(str::to_string),
            ..AiConfig::default()
        };
        let warn = |c: &AiConfig| custom_endpoint_warning(&crate::route::resolve(c));
        let gateway = Some("https://user:s3cret@gw.example.com:8443/v1/?token=abc");

        let text = warn(&cfg("openai", "gpt-5.1", gateway)).unwrap();
        assert!(text.contains("https://gw.example.com:8443"), "{text}");
        assert!(
            text.contains("requests and any API key are configured to go there"),
            "{text}"
        );
        assert!(
            !text.contains("s3cret") && !text.contains("token"),
            "{text}"
        );
        // also under `auto`: the route's adapter decides, not the argument
        assert!(warn(&cfg("auto", "claude-sonnet-4-6", gateway)).is_some());
        // none: no endpoint, keyless adapter, an adapter that ignores it, a subscription
        assert_eq!(warn(&cfg("openai", "gpt-5.1", None)), None);
        assert_eq!(warn(&cfg("ollama", "llama3.1", gateway)), None);
        // genai can authenticate a `genai_N` provider from GENAI_<N>_API_KEY,
        // and the endpoint override applies to it
        assert!(warn(&cfg("auto", "genai_1::gemma", gateway)).is_some());
        assert_eq!(
            warn(&cfg("anthropic", "zai_coding::glm-4.6", gateway)),
            None
        );
        assert_eq!(
            warn(&cfg("anthropic", "baidu-coding-openai::x", gateway)),
            None
        );
        // `baidu-coding-anthropic` does reach the gateway
        assert!(warn(&cfg("anthropic", "baidu-coding-anthropic::x", gateway)).is_some());
        let subscription = AiConfig {
            auth_method: AiAuthMethod::ChatgptSubscription,
            ..cfg("openai", "gpt-5.5", gateway)
        };
        assert_eq!(warn(&subscription), None);
    }

    #[test]
    fn the_status_line_is_a_function_of_the_lookup() {
        let locked = || {
            Err(AiError::KeyStorageError(
                "the secure store is locked".to_string(),
            ))
        };
        let line = |adapter, endpoint: Option<&str>, lookup: Result<Option<FoundKey>, AiError>| {
            key_status_line(&route_for(adapter, endpoint), &lookup)
        };

        let found = Ok(Some(FoundKey {
            key: "k".to_string(),
            source: KeySource::Store("ai:anthropic".to_string()),
        }));
        assert_eq!(
            line(AdapterKind::Anthropic, None, found),
            "API key: secure store (ai:anthropic)"
        );
        assert!(line(AdapterKind::Anthropic, None, Ok(None)).contains("NOT SET"));
        assert!(
            line(AdapterKind::Anthropic, Some("http://gw/"), Ok(None))
                .contains("none for this endpoint")
        );
        // the endpoint is ignored: the real provider gets the request
        assert!(line(AdapterKind::Zai, Some("http://gw/"), Ok(None)).contains("NOT SET"));
        assert!(line(AdapterKind::Omlx, None, Ok(None)).contains("genai may authenticate"));

        // a locked store is shown, never "NOT SET"
        let text = line(AdapterKind::Anthropic, None, locked());
        assert!(
            text.contains("unavailable") && text.contains("locked"),
            "{text}"
        );
        // a keyless provider needs no key; the lock is mentioned, not an error
        let text = line(AdapterKind::Ollama, None, locked());
        assert!(text.starts_with("API key: not required"), "{text}");
        assert!(text.contains("locked"), "{text}");
        assert_eq!(
            line(AdapterKind::Ollama, None, Ok(None)),
            "API key: not required (keyless provider)"
        );
    }

    #[test]
    fn a_custom_providers_env_key_is_reported() {
        fn genai_1_key(name: &str) -> Option<String> {
            (name == "GENAI_1_API_KEY").then(|| "sk-secret".to_string())
        }
        let line = |adapter, env: fn(&str) -> Option<String>, lookup| {
            key_status_line_with(&route_for(adapter, None), &lookup, env)
        };
        let custom = AdapterKind::Custom(1);
        assert_eq!(
            line(custom, genai_1_key, Ok(None)),
            "API key: environment variable GENAI_1_API_KEY (read by genai)"
        );
        let locked = Err(AiError::KeyStorageError("locked".to_string()));
        let text = line(custom, genai_1_key, locked);
        assert!(
            text.contains("GENAI_1_API_KEY") && text.contains("locked"),
            "{text}"
        );
        // another number, or nothing set: keyless
        for (adapter, env) in [
            (AdapterKind::Custom(2), genai_1_key as fn(&str) -> _),
            (custom, no_env),
        ] {
            assert!(line(adapter, env, Ok(None)).contains("keyless"));
        }
        // a key dbcrust found is what is sent
        let found = Ok(Some(FoundKey {
            key: "k".to_string(),
            source: KeySource::Store("ai:custom".to_string()),
        }));
        assert_eq!(
            line(custom, genai_1_key, found),
            "API key: secure store (ai:custom)"
        );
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
