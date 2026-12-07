//! The one place that decides where an AI request goes.
//!
//! [`resolve`] turns the configuration into an [`AiRoute`]: the genai adapter,
//! why it was chosen, the endpoint override and the model string handed to
//! genai. Requests, the credential pre-flight, `\ai status`, the model
//! listing and the provider/model commands all read that one value, so the
//! wire and the diagnostics cannot disagree.
//!
//! Precedence (highest first):
//!
//! 1. the ChatGPT subscription (the Codex backend, whatever the model says);
//! 2. a model string containing `::` — genai's own pick for the whole string,
//!    an unknown namespace included (genai then infers from the whole string:
//!    `typo::gpt-5.1` is Ollama, `gpt-typo::x` is OpenAI; so do we);
//! 3. a valid `ai.provider`;
//! 4. inference from the bare model name.
//!
//! Requests hand genai an explicit [`genai::ModelIden`] built from the route,
//! so genai never re-infers an adapter that differs from the one reported.

use genai::adapter::AdapterKind;
use genai::resolver::Endpoint;

use crate::chatgpt_auth::CHATGPT_CODEX_BASE;
use crate::config::{AiAuthMethod, AiConfig};
use crate::{AiError, default_model_for, same_provider};

/// Why a route points where it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteSource {
    /// ChatGPT sign-in: the Codex backend speaking the Responses API.
    Subscription,
    /// The model string carries a `provider::` namespace.
    Namespace,
    /// `ai.provider` names the provider.
    Config,
    /// No provider configured: inferred from the bare model name.
    Inferred,
}

impl RouteSource {
    /// Short phrase for `\ai status` and the commands' messages.
    pub fn describe(self) -> &'static str {
        match self {
            RouteSource::Subscription => "ChatGPT subscription",
            RouteSource::Namespace => "from the model's provider:: prefix",
            RouteSource::Config => "from config",
            RouteSource::Inferred => "inferred from the model name",
        }
    }
}

/// A resolved request route.
#[derive(Clone, PartialEq, Eq)]
pub struct AiRoute {
    /// The genai adapter the request is sent through.
    pub adapter: AdapterKind,
    pub source: RouteSource,
    /// Endpoint override. `None` is genai's default endpoint for the adapter.
    /// A usable one is a base URL ending in `/` ([`resolve`] normalizes it); an
    /// unusable one is kept as configured and refused by
    /// [`AiRoute::genai_endpoint`], the only way it reaches genai.
    /// May carry userinfo or a query token: print it only through
    /// [`AiRoute::shown_endpoint`]. Crate-private so it cannot change without
    /// `typed_endpoint`, which redaction judges: read it with
    /// [`AiRoute::endpoint`], replace it with [`AiRoute::set_endpoint`].
    pub(crate) endpoint: Option<String>,
    /// The same override as the user typed it (trimmed). Requests never use
    /// it; what may be shown is judged on it ([`endpoint_is_plain`],
    /// [`display_endpoint`]), because normalizing can move text between parts
    /// of a URL: `https:///SECRET/v1` becomes `https://secret/v1/`.
    pub(crate) typed_endpoint: Option<String>,
    /// Model string handed to genai alongside `adapter`. Namespaces that carry
    /// meaning for genai (`zai_coding::`) are kept.
    pub model: String,
}

// Manual: the derived `Debug` would print the raw endpoint.
impl std::fmt::Debug for AiRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiRoute")
            .field("adapter", &self.adapter)
            .field("source", &self.source)
            .field("endpoint", &self.shown_endpoint())
            .field("model", &self.model)
            .finish()
    }
}

/// An `http(s)` endpoint reduced to scheme, host and port. The userinfo, path
/// and query of a configured endpoint can hold credentials
/// (`https://user:pass@gw/…`, `?token=…`), so `\ai provider`, `\ai status`,
/// warnings, `Debug` and the error summary go through this and never show the
/// raw string. Anything that is not an `http(s)` URL with a host (another
/// scheme's "host" could be a secret) shows as `<invalid endpoint>`. Error text
/// from genai or reqwest follows [`endpoint_is_plain`] and
/// [`crate::provider_text`].
pub fn display_endpoint(endpoint: &str) -> String {
    match http_parts(endpoint.trim()) {
        Some(_) => url_origin(endpoint),
        None => INVALID_ENDPOINT.to_string(),
    }
}

/// The authority and the rest of an endpoint **as typed**: `http://` or
/// `https://` (any case) at the very start, then a host. The URL parser is
/// laxer: it skips missing and extra slashes, so `https:///SECRET/v1` has the
/// host `secret` for it, and `http:gw/SECRET/https://x` is a valid URL.
fn http_parts(endpoint: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = endpoint.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = rest.strip_prefix("//")?;
    let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    (!authority.is_empty() && !authority.contains(char::is_control)).then_some((authority, path))
}

/// Any URL reduced to `scheme://host[:port]`, or `<invalid endpoint>`. For text
/// a provider wrote (`hf://org/model` stays readable there); an endpoint the
/// user configured goes through [`display_endpoint`].
pub(crate) fn url_origin(url: &str) -> String {
    let Ok(url) = url::Url::parse(url.trim()) else {
        return INVALID_ENDPOINT.to_string();
    };
    match url.host_str() {
        Some(host) => match url.port() {
            Some(port) => format!("{}://{host}:{port}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        },
        None => INVALID_ENDPOINT.to_string(),
    }
}

pub(crate) const INVALID_ENDPOINT: &str = "<invalid endpoint>";

/// Prefixes of provider API keys: a path segment that starts with one is
/// taken for a credential.
const KEY_PREFIXES: [&str; 9] = [
    "sk-", "sk_", "gsk_", "xai-", "pplx-", "aiza", "hf_", "ghp_", "glpat-",
];

/// Whether the configured `endpoint` is one whose error text may be shown
/// (see [`crate::provider_text`]): only then does a provider's own message,
/// with its URLs reduced, reach the user. It is judged as typed, not as the URL
/// parser normalises it (a gateway can echo the text it was given): true only
/// for an `http(s)` URL with a host and
/// - no `@` in the authority (an empty userinfo included), no backslash, no
///   fragment;
/// - no query, except Azure's single `api-version=` with a value in one of its
///   version formats: `v1`, `latest`, `preview`, or a date `YYYY-MM-DD`,
///   optionally followed by `-preview` or `-preview.N` (one or two digits);
/// - no path segment, as typed, that could be a credential: one with a
///   character outside `[A-Za-z0-9._~-]` (a percent-escape included), a known
///   key prefix such as `sk-`, [`LONG_SEGMENT`] characters or more, or `.`/`..`.
///
/// The length rule ignores what the characters are: a token of letters only
/// looks like a word, and once a gateway echoes it on its own nothing else
/// would remove it. The price is that a long readable name (an Azure
/// deployment, a project id) gets the summary instead of the provider's text.
/// A shorter token with none of the other marks still counts as plain.
///
/// A scheme-less `host:8443/SECRET/v1` is not a URL with a host, so it fails.
pub fn endpoint_is_plain(endpoint: &str) -> bool {
    // the URL parser silently drops tabs and newlines and reads `\` as `/`
    if endpoint.is_empty()
        || endpoint
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return false;
    }
    let Ok(url) = url::Url::parse(endpoint) else {
        return false;
    };
    let Some((authority, path)) = http_parts(endpoint) else {
        return false;
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none_or(is_api_version)
        && !authority.contains('@')
        && path
            .split('/')
            .skip(1)
            .all(|s| s != "." && s != ".." && !could_be_credential(s))
}

/// Whether `query` is a lone `api-version` in a format Azure uses. The value is
/// matched by shape, not just by its characters: a token under that name would
/// otherwise count as plain, and a gateway can echo it on its own.
fn is_api_version(query: &str) -> bool {
    let Some(value) = query.strip_prefix("api-version=") else {
        return false;
    };
    if matches!(value, "v1" | "latest" | "preview") {
        return true;
    }
    let Some((date, suffix)) = value.split_at_checked("YYYY-MM-DD".len()) else {
        return false;
    };
    let dated = date.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 => b == b'-',
        _ => b.is_ascii_digit(),
    });
    let revision = |n: &str| (1..=2).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit());
    dated
        && (matches!(suffix, "" | "-preview")
            || suffix.strip_prefix("-preview.").is_some_and(revision))
}

/// A path segment this long could be a token, whatever it is made of.
const LONG_SEGMENT: usize = 16;

fn could_be_credential(segment: &str) -> bool {
    let plain_chars = segment
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b));
    let lower = segment.to_ascii_lowercase();
    !plain_chars
        || KEY_PREFIXES.iter().any(|p| lower.starts_with(p))
        || segment.len() >= LONG_SEGMENT
}

/// Namespace under which genai sends Z.AI chat requests to the coding plan.
pub(crate) const ZAI_CODING: &str = "zai_coding";

/// Namespace under which genai sends Baidu chat requests through the Anthropic
/// adapter, which takes the endpoint it is given.
const BAIDU_CODING_ANTHROPIC: &str = "baidu-coding-anthropic";

/// The namespaces genai maps to an adapter besides the provider keys: the whole
/// list of `AdapterKind::from_model_namespace` in genai 0.7.6.
const GENAI_ALIAS_NAMESPACES: [&str; 3] =
    [ZAI_CODING, "baidu-coding-openai", BAIDU_CODING_ANTHROPIC];

/// Whether genai sends chat requests to a fixed host whatever endpoint
/// override is set. genai 0.7.6: Z.AI replaces the target's endpoint in
/// `to_web_request_data` (the `zai_coding::` namespace picks the coding plan's),
/// and Baidu builds its URL from the model's namespace — except
/// `baidu-coding-anthropic`, which goes through `AnthropicAdapter` and uses the
/// endpoint it is given. A custom endpoint therefore never receives Z.AI's or
/// Baidu's (other than `baidu-coding-anthropic`) chat requests. The
/// `endpoint_override_is_ignored_by_genai` test pins this on the wire.
fn chat_ignores_endpoint_override(adapter: AdapterKind, namespace: Option<&str>) -> bool {
    match adapter {
        AdapterKind::Zai => true,
        AdapterKind::Baidu => namespace != Some(BAIDU_CODING_ANTHROPIC),
        _ => false,
    }
}

impl AiRoute {
    /// A route for listing a provider's models: no model, the endpoint the
    /// listing should query.
    pub fn for_listing(adapter: AdapterKind, endpoint: Option<&str>) -> Self {
        AiRoute {
            adapter,
            source: RouteSource::Config,
            endpoint: clean_endpoint(endpoint),
            typed_endpoint: typed_endpoint(endpoint),
            model: String::new(),
        }
    }

    /// The normalized endpoint override requests use. May carry credentials:
    /// print [`AiRoute::shown_endpoint`] instead.
    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    /// Replaces the endpoint override, keeping the typed copy that redaction
    /// judges in sync with the normalized one requests use.
    pub fn set_endpoint(&mut self, endpoint: Option<&str>) {
        self.endpoint = clean_endpoint(endpoint);
        self.typed_endpoint = typed_endpoint(endpoint);
    }

    /// The endpoint override as it may be printed: the scheme, host and port
    /// of what the user typed ([`display_endpoint`]).
    pub fn shown_endpoint(&self) -> Option<String> {
        self.typed_endpoint.as_deref().map(display_endpoint)
    }

    /// The endpoint override as genai takes it, and the one place it becomes
    /// genai's. genai builds most URLs by appending to the base
    /// (`{base}models`), so only a normalized http(s) base ending in `/` is
    /// handed over: no suffix can then change the host. Anything else is an
    /// error, to be returned before a credential is looked up. The message
    /// does not repeat the endpoint, which may hold credentials.
    pub fn genai_endpoint(&self) -> Result<Option<Endpoint>, AiError> {
        let Some(endpoint) = self.endpoint.as_deref() else {
            return Ok(None);
        };
        normalize_endpoint(endpoint)
            .map(|url| Some(Endpoint::from_owned(url)))
            .ok_or_else(|| {
                AiError::RequestFailed(
                    "invalid AI endpoint: expected http://host[:port][/path] or https://… (set ai.endpoint)"
                        .to_string(),
                )
            })
    }

    /// The endpoint override is set but genai will not use it for this
    /// route's chat requests ([`chat_ignores_endpoint_override`]).
    pub fn endpoint_is_ignored(&self) -> bool {
        self.endpoint.is_some() && chat_ignores_endpoint_override(self.adapter, self.namespace())
    }

    /// Model listing would send a request to the endpoint override although
    /// the chat requests never reach it. Only Z.AI: genai's Baidu list is
    /// static and sends nothing (checked against genai 0.7.6).
    pub fn listing_endpoint_is_ignored(&self) -> bool {
        self.endpoint.is_some() && self.adapter == AdapterKind::Zai
    }

    /// The `provider::` prefix of the model string, if any.
    pub fn namespace(&self) -> Option<&str> {
        namespace_of(&self.model)
    }

    /// The namespace listed ids keep when a bare id would route elsewhere: the
    /// model's own prefix (`zai_coding`, `genai_1`), else the adapter's key. An
    /// unknown prefix is no namespace: it is part of the name genai infers from.
    pub fn listing_namespace(&self) -> &str {
        match self.namespace() {
            Some(ns) if !self.has_unknown_namespace() => ns,
            _ => self.adapter.as_lower_str(),
        }
    }

    /// A `::` prefix genai gives no meaning to: neither a provider key nor an
    /// alias such as `zai_coding`. genai then infers the adapter from the whole
    /// string — `typo::gpt-5.1` is Ollama (local), `gpt-typo::x` is OpenAI. It
    /// does not "name its own provider". Also true for `provider = "genai_1"`,
    /// which qualifies the model as `custom::…`.
    pub fn has_unknown_namespace(&self) -> bool {
        self.namespace().is_some_and(|ns| !namespace_is_known(ns))
    }

    /// Why the route is not what the configuration reads like, when that is
    /// because of an unknown prefix. Pure, shared by `\ai status`, `\ai model`
    /// and `\ai provider`.
    pub fn routing_warning(&self) -> Option<String> {
        let ns = self.namespace().filter(|ns| !namespace_is_known(ns))?;
        let adapter = self.adapter.as_str();
        // Ollama is local only on its own endpoint: with a custom one the
        // request goes wherever that points.
        let local = if self.adapter == AdapterKind::Ollama && self.endpoint.is_none() {
            " (local)"
        } else {
            ""
        };
        Some(if self.source == RouteSource::Namespace {
            format!(
                "\"{ns}::\" is not a known provider prefix; genai picks {adapter}{local} from the whole model name"
            )
        } else {
            // `provider = "genai_N"`: genai reaches a custom provider only
            // through a `genai_N::` model prefix.
            format!(
                "the configured provider cannot be forced onto this model; requests go to {adapter}{local} (a custom provider needs a \"genai_N::model\" name)"
            )
        })
    }
}

/// Whether genai gives `namespace::` a meaning: a provider key, or one of its
/// aliases. Anything else is just the start of the name genai infers from —
/// even one that reads like a model (`gpt-5::x`).
fn namespace_is_known(namespace: &str) -> bool {
    AdapterKind::from_lower_str(namespace).is_some() || GENAI_ALIAS_NAMESPACES.contains(&namespace)
}

fn namespace_of(model: &str) -> Option<&str> {
    model.split_once("::").map(|(ns, _)| ns)
}

/// An http(s) URL with a host, re-serialized (`http:gw` is `http://gw/`) with a
/// path ending in `/` and no fragment. `None` for anything else.
fn normalize_endpoint(endpoint: &str) -> Option<String> {
    let mut url = url::Url::parse(endpoint.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    url.set_fragment(None);
    Some(url.into())
}

/// The configured endpoint as typed, surrounding blanks aside.
fn typed_endpoint(endpoint: Option<&str>) -> Option<String> {
    endpoint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The route's endpoint from the configured one: blank is the default, a usable
/// one is normalized, an unusable one is kept so it is refused, never silently
/// replaced by the provider's default.
fn clean_endpoint(endpoint: Option<&str>) -> Option<String> {
    let endpoint = endpoint.map(str::trim).filter(|s| !s.is_empty())?;
    Some(normalize_endpoint(endpoint).unwrap_or_else(|| endpoint.to_string()))
}

/// The provider named by `ai.provider`, unless it is `auto`, empty or invalid.
fn configured_provider(config: &AiConfig) -> Option<AdapterKind> {
    let provider = config.provider.trim().to_lowercase();
    if provider.is_empty() || provider == "auto" {
        return None;
    }
    AdapterKind::from_lower_str(&provider)
}

/// What genai itself picks for a model string (namespace first, then name
/// prefix); unrecognized names are local Ollama models. An unknown namespace
/// is not special: genai infers from the whole string.
fn genai_adapter(model: &str) -> AdapterKind {
    AdapterKind::from_model(model).unwrap_or(AdapterKind::Ollama)
}

/// The provider a model string infers when nothing else is configured.
///
/// One deliberate difference from genai: a bare `gemini-4*` name is the Gemini
/// provider here, although genai 0.7.6 routes it to the Interactions adapter
/// (GeminiIx). The Interactions adapter stays reachable through
/// `provider = "gemini_ix"` or a `gemini_ix::` namespace.
pub fn inferred_adapter(model: &str) -> AdapterKind {
    match genai_adapter(model) {
        AdapterKind::GeminiIx if !model.contains("::") => AdapterKind::Gemini,
        adapter => adapter,
    }
}

/// The route for `config`. Pure: no I/O, no credentials, no environment.
pub fn resolve(config: &AiConfig) -> AiRoute {
    if config.auth_method == AiAuthMethod::ChatgptSubscription {
        return AiRoute {
            adapter: AdapterKind::OpenAIResp,
            source: RouteSource::Subscription,
            endpoint: Some(CHATGPT_CODEX_BASE.to_string()),
            typed_endpoint: Some(CHATGPT_CODEX_BASE.to_string()),
            model: config.model.clone(),
        };
    }

    let endpoint = clean_endpoint(config.endpoint.as_deref());
    let typed_endpoint = typed_endpoint(config.endpoint.as_deref());
    let model = config.model.as_str();

    // A namespaced model wins over `ai.provider`: genai routes the whole
    // string, and so do we. An unknown namespace stays where genai sends it.
    if model.contains("::") {
        return AiRoute {
            adapter: genai_adapter(model),
            source: RouteSource::Namespace,
            endpoint,
            typed_endpoint,
            model: model.to_string(),
        };
    }

    let provider = configured_provider(config);
    let chosen = provider.unwrap_or_else(|| inferred_adapter(model));
    let source = if provider.is_some() {
        RouteSource::Config
    } else {
        RouteSource::Inferred
    };

    // The OpenAI family keeps genai's pick (gpt-5* is the Responses API);
    // anything else that differs from genai's inference is forced with the
    // namespace genai understands.
    let genai_pick = genai_adapter(model);
    if same_provider(chosen, genai_pick) {
        AiRoute {
            adapter: genai_pick,
            source,
            endpoint,
            typed_endpoint,
            model: model.to_string(),
        }
    } else {
        let qualified = format!("{}::{model}", chosen.as_lower_str());
        AiRoute {
            adapter: genai_adapter(&qualified),
            source,
            endpoint,
            typed_endpoint,
            model: qualified,
        }
    }
}

/// What [`switch_provider`] changed besides `ai.provider`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProviderSwitch {
    /// The ChatGPT subscription was ended: it is OpenAI-only.
    pub signed_out: bool,
    /// The model as it was, when its `provider::` prefix had to go.
    pub previous_model: Option<String>,
}

/// `\ai provider`: set `ai.provider` (`None` is `auto`) in `config`.
///
/// A model's `provider::` prefix wins over `ai.provider`, so a switch to a
/// provider also rewrites a prefixed model that goes through another adapter
/// (the other OpenAI one included): the first prefix is dropped, and the name
/// saved as a pick from `chosen`'s models would be ([`model_to_save`]) — bare
/// when that resolves under `chosen`, else behind `chosen`'s own prefix
/// (`openai::zai::glm` must not become a Z.AI request). Kept as written: a
/// prefix that already goes to `chosen`, one genai gives no meaning to (such a
/// request must not leave for a remote provider unasked), a bare name, any
/// model under `auto` or a subscription, and a model no prefix can move
/// (`genai_N`). This is the one place a provider choice changes a model: the
/// model list is always the request route's ([`resolve`]).
pub fn switch_provider(config: &mut AiConfig, chosen: Option<AdapterKind>) -> ProviderSwitch {
    // Choosing the provider already configured is no switch: the model stays
    // as it is (a prefix the picker saved under it keeps its adapter and key).
    let unchanged = chosen.is_some() && configured_provider(config) == chosen;
    config.provider = chosen.map_or("auto", |a| a.as_lower_str()).to_string();
    let mut switch = ProviderSwitch::default();
    // Under `auto` the model says which provider the subscription would serve.
    let effective = chosen.unwrap_or_else(|| inferred_adapter(&config.model));
    if config.auth_method == AiAuthMethod::ChatgptSubscription
        && !same_provider(effective, AdapterKind::OpenAI)
    {
        config.auth_method = AiAuthMethod::ApiKey;
        switch.signed_out = true;
    }
    if let Some(chosen) = chosen
        && !unchanged
        && let Some(model) = model_under(config, chosen)
    {
        switch.previous_model = Some(std::mem::replace(&mut config.model, model));
    }
    switch
}

/// The replacement for the model of `config` after a switch to `chosen`, if its
/// prefix sends requests elsewhere. See [`switch_provider`].
fn model_under(config: &AiConfig, chosen: AdapterKind) -> Option<String> {
    if config.auth_method == AiAuthMethod::ChatgptSubscription {
        return None;
    }
    let (namespace, name) = config.model.split_once("::")?;
    if name.is_empty() || !namespace_is_known(namespace) || genai_adapter(&config.model) == chosen {
        return None;
    }
    let listed = AiRoute::for_listing(chosen, config.endpoint.as_deref());
    model_to_save(config, &listed, name, false)
}

/// The model string to save when the user picks `id` from the models listed
/// for `listed` (the request route, [`resolve`], or the one the setup wizard is
/// about to save). Free text typed by the user never goes through this.
///
/// `id` is kept as it is when it already goes to the listed provider: a bare id
/// that resolves back to it under `config`, or a `provider::` id whose key is
/// exactly the listed adapter's — a listing cannot name another adapter, not
/// even the OpenAI sibling, which is another API and possibly another key
/// record. Otherwise it is prefixed with the listing namespace —
/// genai splits at the first `::` only, so `openai::zai::glm` is the OpenAI
/// adapter with the model `zai::glm`. A listing cannot send the next request
/// elsewhere. `None` when no prefix routes to the listed adapter: the id must
/// not be offered.
///
/// On the default endpoint the OpenAI family counts as one provider for a bare
/// id (genai sends `gpt-5*` to the Responses API), unless `other_key` says the
/// two adapters would send different keys
/// ([`crate::key_storage::KeyFlow::sibling_uses_another_key`]): the pick must keep the
/// key the list was fetched with. With a custom endpoint the adapter must
/// always be exactly the listed one: [`crate::key_storage::find_key`] reads no
/// sibling's key there, and a gateway may speak only one of the two APIs. So
/// must it when the listed adapter is a configured `openai_resp`, which is an
/// explicit choice of API.
pub fn model_to_save(
    config: &AiConfig,
    listed: &AiRoute,
    id: &str,
    other_key: bool,
) -> Option<String> {
    let namespace = listed.listing_namespace();
    // A namespace that is an alias (`zai_coding::`, `genai_1::`) is part of
    // where the id was listed: anything else would lose it.
    let alias = namespace != listed.adapter.as_lower_str();
    // `endpoint` is what turns the sibling key fallback off in `find_key`.
    let custom_endpoint = clean_endpoint(config.endpoint.as_deref()).is_some();
    let chose_responses = listed.adapter == AdapterKind::OpenAIResp
        && configured_provider(config) == Some(AdapterKind::OpenAIResp);
    let same_route = |adapter: AdapterKind| {
        if custom_endpoint || other_key || chose_responses {
            adapter == listed.adapter
        } else {
            same_provider(adapter, listed.adapter)
        }
    };
    let as_listed = match namespace_of(id) {
        Some(ns) if alias => ns == namespace,
        Some(ns) => AdapterKind::from_lower_str(ns) == Some(listed.adapter),
        None => {
            let route = resolve(&AiConfig {
                model: id.to_string(),
                ..config.clone()
            });
            route.source != RouteSource::Subscription && !alias && same_route(route.adapter)
        }
    };
    if as_listed {
        return Some(id.to_string());
    }
    let prefixed = format!("{namespace}::{id}");
    (genai_adapter(&prefixed) == listed.adapter).then_some(prefixed)
}

/// The model `\ai setup` preselects (and keeps on Esc) when going from the
/// `saved` configuration to `candidate`, whose provider `listed` lists.
///
/// The current model is kept exactly as written when its name belongs to that
/// provider, or when `saved` already sends it there (same provider and
/// endpoint): rewriting a working `gpt-5*` into `openai::gpt-5*` would move it
/// to another API. Only a replacement, the provider's default, is a new choice
/// and is saved the way a pick from the list is ([`model_to_save`]).
pub fn setup_default_model(
    saved: &AiConfig,
    candidate: &AiConfig,
    listed: &AiRoute,
    other_key: bool,
) -> String {
    let current = saved.model.as_str();
    let route = resolve(saved);
    let already_there = route.source != RouteSource::Subscription
        && route.endpoint == listed.endpoint
        && same_provider(route.adapter, listed.adapter);
    if already_there || same_provider(inferred_adapter(current), listed.adapter) {
        return current.to_string();
    }
    let model = default_model_for(listed.adapter).unwrap_or(current);
    if model.contains("::") {
        return model.to_string();
    }
    model_to_save(candidate, listed, model, other_key).unwrap_or_else(|| model.to_string())
}

/// The note `\ai provider` prints when [`switch_provider`] replaced `previous`
/// with `model`.
pub fn switched_model_note(previous: &str, model: &str, chosen: AdapterKind) -> String {
    format!(
        "Note: model \"{previous}\" is now \"{model}\" under {}; run \\ai model to pick one.",
        chosen.as_lower_str()
    )
}

/// The note `\ai provider` prints after switching to `chosen` with the model
/// left as it was, given the route the saved configuration now resolves to.
/// `None` when nothing is surprising. Pure, so the wording is tested.
pub fn provider_note(route: &AiRoute, chosen: AdapterKind, model: &str) -> Option<String> {
    if route.source == RouteSource::Subscription {
        return Some(format!(
            "Note: signed in with a ChatGPT subscription — requests go to the Codex backend ({}), whatever the provider. Run \\ai logout to use API keys.",
            route.adapter.as_str()
        ));
    }
    // An unknown prefix first, whichever way it got there: it decides where
    // the request goes, not the provider the user just chose.
    if let Some(warning) = route.routing_warning() {
        return Some(format!("Note: {warning}. \\ai model <name> replaces it."));
    }
    match route.source {
        RouteSource::Subscription => None,
        RouteSource::Namespace if !same_provider(route.adapter, chosen) => Some(format!(
            "Note: model \"{model}\" names its own provider — requests go to {}, not {}. \\ai model <name> replaces it.",
            route.adapter.as_str(),
            chosen.as_str()
        )),
        RouteSource::Namespace => None,
        // A bare name keeps genai's pick between the OpenAI APIs.
        RouteSource::Config | RouteSource::Inferred
            if chosen == AdapterKind::OpenAIResp && route.adapter == AdapterKind::OpenAI =>
        {
            Some(format!(
                "Note: model \"{model}\" goes to {}, not {}. \\ai model openai_resp::{model} moves it.",
                route.adapter.as_str(),
                chosen.as_str()
            ))
        }
        RouteSource::Config | RouteSource::Inferred => {
            let inferred = inferred_adapter(model);
            if same_provider(inferred, chosen) {
                None
            } else {
                Some(format!(
                    "Note: model \"{model}\" looks like a {} model — requests will be forced to {}. Run \\ai model to pick another.",
                    inferred.as_str(),
                    chosen.as_str()
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_endpoint_keeps_what_is_shown_in_sync() {
        let mut route =
            AiRoute::for_listing(AdapterKind::OpenAI, Some("https://gw.example.com/v1"));
        route.set_endpoint(Some("https:///SECRET/v1"));
        assert_eq!(route.shown_endpoint().as_deref(), Some(INVALID_ENDPOINT));
        assert!(!format!("{route:?}").to_lowercase().contains("secret"));
        route.set_endpoint(None);
        assert_eq!((route.endpoint(), route.shown_endpoint()), (None, None));
    }
    use rstest::rstest;

    fn config(provider: &str, model: &str) -> AiConfig {
        AiConfig {
            enabled: true,
            provider: provider.to_string(),
            model: model.to_string(),
            ..AiConfig::default()
        }
    }

    fn with_endpoint(mut config: AiConfig, endpoint: &str) -> AiConfig {
        config.endpoint = Some(endpoint.to_string());
        config
    }

    fn subscription(model: &str) -> AiConfig {
        AiConfig {
            auth_method: AiAuthMethod::ChatgptSubscription,
            ..config("auto", model)
        }
    }

    /// What genai resolves for the route: adapter, endpoint and key. The
    /// route is handed over as an explicit `ModelIden`, as a request does.
    async fn genai_target(route: &AiRoute, key: Option<&str>) -> genai::ServiceTarget {
        use genai::ModelIden;
        use genai::resolver::{AuthData, AuthResolver, Endpoint, ServiceTargetResolver};
        dbcrust_core::tls::install_default_crypto_provider();
        let key = key.map(str::to_string);
        let mut builder =
            genai::Client::builder().with_auth_resolver(AuthResolver::from_resolver_fn(
                move |_: ModelIden| -> Result<Option<AuthData>, genai::resolver::Error> {
                    Ok(key.clone().map(AuthData::from_single))
                },
            ));
        if let Some(endpoint) = route.endpoint.clone() {
            builder = builder.with_service_target_resolver(ServiceTargetResolver::from_resolver_fn(
                move |mut target: genai::ServiceTarget| -> Result<genai::ServiceTarget, genai::resolver::Error> {
                    target.endpoint = Endpoint::from_owned(endpoint.clone());
                    Ok(target)
                },
            ));
        }
        builder
            .build()
            .unwrap()
            .resolve_service_target(ModelIden::new(route.adapter, route.model.clone()))
            .await
            .unwrap()
    }

    const CODEX: &str = CHATGPT_CODEX_BASE;
    const OPENAI_HOST: &str = "https://api.openai.com/v1/";

    #[rstest]
    // inference from the bare name
    #[case(
        "auto",
        "claude-sonnet-4-6",
        AdapterKind::Anthropic,
        RouteSource::Inferred,
        "claude-sonnet-4-6"
    )]
    #[case("auto", "gpt-4o", AdapterKind::OpenAI, RouteSource::Inferred, "gpt-4o")]
    #[case(
        "auto",
        "some-custom-model",
        AdapterKind::Ollama,
        RouteSource::Inferred,
        "some-custom-model"
    )]
    // `ai:openai` configured, a gpt-5* model: genai's Responses pick is kept
    #[case(
        "openai",
        "gpt-5.1",
        AdapterKind::OpenAIResp,
        RouteSource::Config,
        "gpt-5.1"
    )]
    #[case(
        "openai_resp",
        "gpt-4o",
        AdapterKind::OpenAI,
        RouteSource::Config,
        "gpt-4o"
    )]
    // codex-mini-latest is an OpenAI (chat) model for genai: derive, don't guess
    #[case(
        "openai",
        "codex-mini-latest",
        AdapterKind::OpenAI,
        RouteSource::Config,
        "codex-mini-latest"
    )]
    #[case(
        "auto",
        "codex-mini-latest",
        AdapterKind::OpenAI,
        RouteSource::Inferred,
        "codex-mini-latest"
    )]
    // a provider that disagrees with the name is forced with its namespace
    #[case(
        "groq",
        "llama-3.3-70b-versatile",
        AdapterKind::Groq,
        RouteSource::Config,
        "groq::llama-3.3-70b-versatile"
    )]
    #[case(
        "anthropic",
        "claude-sonnet-4-6",
        AdapterKind::Anthropic,
        RouteSource::Config,
        "claude-sonnet-4-6"
    )]
    #[case(
        "openai",
        "some-model",
        AdapterKind::OpenAI,
        RouteSource::Config,
        "openai::some-model"
    )]
    // a namespaced model wins over the provider, even a conflicting one
    #[case(
        "openai",
        "anthropic::claude-sonnet-4-6",
        AdapterKind::Anthropic,
        RouteSource::Namespace,
        "anthropic::claude-sonnet-4-6"
    )]
    #[case(
        "auto",
        "groq::llama-3.3-70b-versatile",
        AdapterKind::Groq,
        RouteSource::Namespace,
        "groq::llama-3.3-70b-versatile"
    )]
    #[case(
        "auto",
        "together::meta-llama/Llama-3.3-70B-Instruct-Turbo",
        AdapterKind::Together,
        RouteSource::Namespace,
        "together::meta-llama/Llama-3.3-70B-Instruct-Turbo"
    )]
    // genai's endpoint alias namespace keeps its raw string
    #[case(
        "auto",
        "zai_coding::glm-4.6",
        AdapterKind::Zai,
        RouteSource::Namespace,
        "zai_coding::glm-4.6"
    )]
    // an unknown namespace keeps today's wire route (genai's whole-string
    // inference: Ollama here), with any provider
    #[case(
        "auto",
        "typo::gpt-5.1",
        AdapterKind::Ollama,
        RouteSource::Namespace,
        "typo::gpt-5.1"
    )]
    #[case(
        "openai",
        "typo::gpt-5.1",
        AdapterKind::Ollama,
        RouteSource::Namespace,
        "typo::gpt-5.1"
    )]
    // Gemini: a bare gemini-4* is Gemini for auto/gemini, Interactions for gemini_ix
    #[case(
        "auto",
        "gemini-4-flash",
        AdapterKind::Gemini,
        RouteSource::Inferred,
        "gemini::gemini-4-flash"
    )]
    #[case(
        "gemini",
        "gemini-4-flash",
        AdapterKind::Gemini,
        RouteSource::Config,
        "gemini::gemini-4-flash"
    )]
    #[case(
        "auto",
        "gemini-2.5-pro",
        AdapterKind::Gemini,
        RouteSource::Inferred,
        "gemini-2.5-pro"
    )]
    #[case(
        "gemini_ix",
        "gemini-4-flash",
        AdapterKind::GeminiIx,
        RouteSource::Config,
        "gemini-4-flash"
    )]
    #[case(
        "gemini_ix",
        "gemini-2.5-pro",
        AdapterKind::GeminiIx,
        RouteSource::Config,
        "gemini_ix::gemini-2.5-pro"
    )]
    #[case(
        "auto",
        "gemini_ix::gemini-4-flash",
        AdapterKind::GeminiIx,
        RouteSource::Namespace,
        "gemini_ix::gemini-4-flash"
    )]
    #[case(
        "auto",
        "gemini::gemini-4-flash",
        AdapterKind::Gemini,
        RouteSource::Namespace,
        "gemini::gemini-4-flash"
    )]
    // an invalid provider falls back to inference
    #[case(
        "not-a-provider",
        "gpt-4o",
        AdapterKind::OpenAI,
        RouteSource::Inferred,
        "gpt-4o"
    )]
    #[case(
        "",
        "claude-sonnet-4-6",
        AdapterKind::Anthropic,
        RouteSource::Inferred,
        "claude-sonnet-4-6"
    )]
    #[tokio::test]
    async fn resolve_table(
        #[case] provider: &str,
        #[case] model: &str,
        #[case] adapter: AdapterKind,
        #[case] source: RouteSource,
        #[case] sent_model: &str,
    ) {
        let route = resolve(&config(provider, model));
        assert_eq!(route.adapter, adapter, "{provider} / {model}");
        assert_eq!(route.source, source, "{provider} / {model}");
        assert_eq!(route.model, sent_model, "{provider} / {model}");
        assert_eq!(route.endpoint, None);

        // genai agrees: the explicit ModelIden resolves to the same adapter,
        // the adapter's own default endpoint and the injected key.
        let target = genai_target(&route, Some("fixture-key")).await;
        assert_eq!(target.model.adapter_kind, adapter);
        assert_eq!(target.auth.single_key_value().unwrap(), "fixture-key");
        let default = genai_target(&AiRoute::for_listing(adapter, None), None).await;
        assert_eq!(target.endpoint.base_url(), default.endpoint.base_url());
    }

    #[tokio::test]
    async fn zai_coding_route_keeps_the_raw_model_for_genai() {
        // The service target still carries Z.AI's default endpoint: genai
        // swaps in the coding plan's when it builds the request URL, from the
        // `zai_coding::` namespace. So the route must keep the raw string.
        let route = resolve(&config("auto", "zai_coding::glm-4.6"));
        let target = genai_target(&route, Some("k")).await;
        assert_eq!(target.model.adapter_kind, AdapterKind::Zai);
        assert_eq!(target.endpoint.base_url(), "https://api.z.ai/api/paas/v4/");
        assert_eq!(route.model, "zai_coding::glm-4.6");
    }

    #[tokio::test]
    async fn gpt5_with_provider_openai_is_responses_not_chat() {
        // the bug: preflight asked for `ai:openai_resp` while the key lives
        // under `ai:openai`
        let route = resolve(&config("openai", "gpt-5.1"));
        assert_eq!(route.adapter, AdapterKind::OpenAIResp);
        let target = genai_target(&route, None).await;
        assert_eq!(target.model.adapter_kind, AdapterKind::OpenAIResp);
        assert_eq!(target.endpoint.base_url(), OPENAI_HOST);
    }

    #[rstest]
    #[case("auto", "gpt-4o")]
    #[case("anthropic", "claude-sonnet-4-6")]
    #[case("groq", "groq::llama-3.3-70b-versatile")]
    #[case("openai", "typo::gpt-5.1")]
    #[tokio::test]
    async fn subscription_beats_everything(#[case] provider: &str, #[case] model: &str) {
        let cfg = AiConfig {
            auth_method: AiAuthMethod::ChatgptSubscription,
            ..with_endpoint(config(provider, model), "http://gateway.invalid/v1/")
        };
        let route = resolve(&cfg);
        assert_eq!(route.adapter, AdapterKind::OpenAIResp);
        assert_eq!(route.source, RouteSource::Subscription);
        assert_eq!(route.endpoint.as_deref(), Some(CODEX));
        assert_eq!(route.model, model);
        let target = genai_target(&route, Some("token")).await;
        assert_eq!(target.model.adapter_kind, AdapterKind::OpenAIResp);
        assert_eq!(target.endpoint.base_url(), CODEX);
    }

    #[test]
    fn custom_endpoint_is_trimmed_and_blank_means_default() {
        let route = resolve(&with_endpoint(config("auto", "gpt-4o"), "  http://gw/v1/ "));
        assert_eq!(route.endpoint.as_deref(), Some("http://gw/v1/"));
        let route = resolve(&with_endpoint(config("auto", "gpt-4o"), "   "));
        assert_eq!(route.endpoint, None);
    }

    #[tokio::test]
    async fn custom_endpoint_overrides_the_target_endpoint() {
        let route = resolve(&with_endpoint(
            config("openai", "gpt-5.1"),
            "http://gw.invalid/v1/",
        ));
        let target = genai_target(&route, None).await;
        assert_eq!(target.model.adapter_kind, AdapterKind::OpenAIResp);
        assert_eq!(target.endpoint.base_url(), "http://gw.invalid/v1/");
    }

    #[test]
    fn unknown_namespace_is_detected_only_when_genai_does_not_know_it() {
        // unknown: genai infers from the whole string — Ollama for the first
        // two, OpenAI for `gpt-typo::x`
        for (provider, model, adapter) in [
            ("auto", "typo::gpt-5.1", AdapterKind::Ollama),
            ("openai", "typo::gpt-5.1", AdapterKind::Ollama),
            ("auto", "gpt-typo::x", AdapterKind::OpenAI),
            // `provider = "genai_1"` qualifies as `custom::…`, unknown to genai
            ("genai_1", "gemma", AdapterKind::Ollama),
        ] {
            let route = resolve(&config(provider, model));
            assert!(route.has_unknown_namespace(), "{provider} / {model}");
            assert_eq!(route.adapter, adapter, "{provider} / {model}");
            // an unknown prefix is no namespace to keep when listing
            assert_eq!(
                route.listing_namespace(),
                adapter.as_lower_str(),
                "{provider} / {model}"
            );
        }
        for model in [
            "ollama::llama3.1",
            "groq::x",
            "zai_coding::glm-4.6",
            "baidu-coding-openai::x",
            "genai_1::x",
            "gemini_ix::gemini-4-flash",
        ] {
            let route = resolve(&config("auto", model));
            assert!(!route.has_unknown_namespace(), "{model}");
            assert_eq!(route.routing_warning(), None, "{model}");
        }
        assert!(!resolve(&config("auto", "llama3.1")).has_unknown_namespace());
    }

    #[test]
    fn the_unknown_namespace_warning_names_the_real_destination() {
        let warning = |provider: &str, model: &str| {
            resolve(&config(provider, model)).routing_warning().unwrap()
        };
        let text = warning("auto", "typo::gpt-5.1");
        assert!(
            text.contains("\"typo::\" is not a known provider prefix"),
            "{text}"
        );
        assert!(text.contains("Ollama (local)"), "{text}");
        // not Ollama: the whole string says OpenAI, and the note must not claim local
        let text = warning("auto", "gpt-typo::x");
        assert!(text.contains("picks OpenAI from the whole"), "{text}");
        assert!(!text.contains("local"), "{text}");
        let text = warning("genai_1", "gemma");
        assert!(text.contains("go to Ollama (local)"), "{text}");
        assert!(text.contains("genai_N::"), "{text}");
        assert!(!text.contains("custom::"), "{text}");
    }

    #[test]
    fn custom_genai_provider_behaves_as_before() {
        // `genai_N` as the provider qualifies as `custom::…` (its lowercase
        // key), which genai does not know — that is today's wire route and it
        // must not change in this fix.
        let route = resolve(&config("genai_1", "gemma"));
        assert_eq!(route.model, "custom::gemma");
        assert_eq!(route.adapter, AdapterKind::Ollama);
        // the namespace form is routed by genai to the Custom adapter
        let route = resolve(&config("auto", "genai_1::gemma"));
        assert_eq!(route.adapter, AdapterKind::Custom(1));
        assert_eq!(route.model, "genai_1::gemma");
    }

    #[test]
    fn default_models_infer_their_provider_back() {
        for adapter in [
            AdapterKind::Anthropic,
            AdapterKind::Gemini,
            AdapterKind::DeepSeek,
        ] {
            let model = crate::default_model_for(adapter).unwrap();
            assert_eq!(inferred_adapter(model), adapter, "default for {adapter}");
        }
        let model = crate::default_model_for(AdapterKind::OpenAI).unwrap();
        assert!(same_provider(inferred_adapter(model), AdapterKind::OpenAI));
        assert!(!same_provider(
            inferred_adapter("gpt-4o"),
            AdapterKind::Anthropic
        ));
        assert_eq!(inferred_adapter("groq::x"), AdapterKind::Groq);
    }

    // --- picks: what gets saved must route where it was listed ---

    #[rstest]
    // groq / together / zai_coding picks under auto keep their namespace
    #[case(
        "auto",
        "groq::llama-3.3-70b-versatile",
        "llama-3.1-8b-instant",
        "groq::llama-3.1-8b-instant"
    )]
    #[case(
        "auto",
        "together::meta-llama/Llama-3.3-70B-Instruct-Turbo",
        "meta-llama/Llama-3.2-3B",
        "together::meta-llama/Llama-3.2-3B"
    )]
    #[case("auto", "zai_coding::glm-4.6", "glm-4.5", "zai_coding::glm-4.5")]
    #[case(
        "auto",
        "gemini_ix::gemini-4-flash",
        "gemini-4-pro",
        "gemini_ix::gemini-4-pro"
    )]
    // the same provider under an explicit `ai.provider` stays bare
    #[case(
        "groq",
        "llama-3.3-70b-versatile",
        "llama-3.1-8b-instant",
        "llama-3.1-8b-instant"
    )]
    #[case("gemini_ix", "gemini-4-flash", "gemini-4-pro", "gemini-4-pro")]
    // OpenAI: gpt-5* resolves to the Responses adapter, the same family
    #[case("openai", "gpt-5.1", "gpt-5-mini", "gpt-5-mini")]
    #[case("auto", "gpt-4o", "gpt-5", "gpt-5")]
    // a listed id naming the listed provider is untouched
    #[case("auto", "groq::x", "groq::y", "groq::y")]
    // …one naming another provider cannot move the next request there
    #[case(
        "auto",
        "groq::x",
        "anthropic::claude-sonnet-4-6",
        "groq::anthropic::claude-sonnet-4-6"
    )]
    fn model_to_save_round_trips(
        #[case] provider: &str,
        #[case] current: &str,
        #[case] picked: &str,
        #[case] saved: &str,
    ) {
        let cfg = config(provider, current);
        let listed = resolve(&cfg);
        let result = model_to_save(&cfg, &listed, picked, false).unwrap();
        assert_eq!(result, saved);
        // and what is saved resolves back to the provider it was listed for
        let back = resolve(&AiConfig {
            model: result,
            ..cfg
        });
        assert!(
            same_provider(back.adapter, listed.adapter),
            "{picked}: {} != {}",
            back.adapter,
            listed.adapter
        );
    }

    #[rstest]
    // an unknown prefix is no namespace: the pick is saved without it
    #[case("auto", "typo::x", "llama3.1", "llama3.1")]
    // …and under another provider it is prefixed with where it was listed
    #[case("openai", "typo::x", "llama3.1", "ollama::llama3.1")]
    #[case("genai_1", "gemma", "llama3.1", "llama3.1")]
    // genai's own namespaces (adapter keys and aliases) are kept
    #[case("auto", "genai_1::g", "llama3.1", "genai_1::llama3.1")]
    #[case("auto", "zai_coding::g", "llama3.1", "zai_coding::llama3.1")]
    #[case(
        "auto",
        "baidu-coding-openai::g",
        "ernie",
        "baidu-coding-openai::ernie"
    )]
    fn model_to_save_handles_unknown_and_alias_prefixes(
        #[case] provider: &str,
        #[case] current: &str,
        #[case] picked: &str,
        #[case] saved: &str,
    ) {
        let cfg = config(provider, current);
        let listed = resolve(&cfg);
        assert_eq!(
            model_to_save(&cfg, &listed, picked, false).as_deref(),
            Some(saved)
        );
        // what is saved goes where the list came from
        let back = resolve(&AiConfig {
            model: saved.to_string(),
            ..cfg
        });
        assert_eq!(back.adapter, listed.adapter, "{current} -> {saved}");
    }

    #[rstest]
    // the other OpenAI adapter is somewhere else on a gateway: keep the listed one
    #[case("openai", "gpt-4o", "gpt-5-mini", "openai::gpt-5-mini")]
    #[case("auto", "gpt-4o", "gpt-5", "openai::gpt-5")]
    #[case("openai", "gpt-5.1", "gpt-4o", "openai_resp::gpt-4o")]
    #[case("auto", "openai::gpt-5.1", "gpt-5-mini", "openai::gpt-5-mini")]
    // the exact same adapter stays bare
    #[case("openai", "gpt-4o", "gpt-4o-mini", "gpt-4o-mini")]
    #[case("openai", "gpt-5.1", "gpt-5-mini", "gpt-5-mini")]
    #[case(
        "groq",
        "llama-3.3-70b-versatile",
        "llama-3.1-8b-instant",
        "llama-3.1-8b-instant"
    )]
    fn model_to_save_keeps_the_exact_adapter_on_a_custom_endpoint(
        #[case] provider: &str,
        #[case] current: &str,
        #[case] picked: &str,
        #[case] saved: &str,
    ) {
        let cfg = with_endpoint(config(provider, current), "http://gw.invalid/v1/");
        let listed = resolve(&cfg);
        let result = model_to_save(&cfg, &listed, picked, false).unwrap();
        assert_eq!(result, saved);
        let back = resolve(&AiConfig {
            model: result,
            ..cfg
        });
        assert_eq!(back.adapter, listed.adapter, "{current} -> {saved}");
    }

    #[test]
    fn model_to_save_never_trusts_a_subscription_route() {
        let cfg = subscription("gpt-5.5");
        let listed = AiRoute::for_listing(AdapterKind::Anthropic, None);
        assert_eq!(
            model_to_save(&cfg, &listed, "claude-sonnet-4-6", false).as_deref(),
            Some("anthropic::claude-sonnet-4-6")
        );
    }

    /// Ids with `::` come from the listing endpoint, which a gateway controls.
    #[rstest]
    // a gateway cannot move the next request to another provider's host
    #[case("openai", "gpt-4o", "zai::glm-4.6", "openai::zai::glm-4.6")]
    #[case(
        "openai",
        "gpt-4o",
        "zai_coding::glm-4.6",
        "openai::zai_coding::glm-4.6"
    )]
    // the other OpenAI adapter is somewhere else on a gateway
    #[case("openai", "gpt-4o", "openai_resp::x", "openai::openai_resp::x")]
    // an unknown prefix is part of the model name, not a route
    #[case("openai", "gpt-4o", "typo::x", "openai::typo::x")]
    #[case("openai", "gpt-4o", "gpt-5::x", "openai::gpt-5::x")]
    // the listed provider's own key is kept as returned
    #[case("openai", "gpt-4o", "openai::gpt-4o", "openai::gpt-4o")]
    // an alias listing keeps its alias
    #[case("auto", "genai_1::g", "zai::glm", "genai_1::zai::glm")]
    #[case("auto", "genai_1::g", "genai_1::m", "genai_1::m")]
    fn a_namespaced_listed_id_stays_on_the_listed_adapter(
        #[case] provider: &str,
        #[case] current: &str,
        #[case] listed_id: &str,
        #[case] saved: &str,
    ) {
        let cfg = with_endpoint(config(provider, current), "http://gw.invalid/v1/");
        let listed = resolve(&cfg);
        let result = model_to_save(&cfg, &listed, listed_id, false);
        assert_eq!(result.as_deref(), Some(saved));
        let back = resolve(&AiConfig {
            model: saved.to_string(),
            ..cfg
        });
        assert_eq!(back.adapter, listed.adapter, "{listed_id} -> {saved}");
    }

    #[test]
    fn an_id_no_prefix_can_route_is_not_offered() {
        // `custom` is not a namespace genai reads (it wants `genai_N`)
        let listed = AiRoute::for_listing(AdapterKind::Custom(1), None);
        let cfg = config("auto", "llama3.1");
        assert_eq!(model_to_save(&cfg, &listed, "zai::glm", false), None);
        assert_eq!(model_to_save(&cfg, &listed, "some-model", false), None);
    }

    /// On the default endpoint too, a listed id cannot name a sibling adapter:
    /// that is another API and possibly another key record.
    #[rstest]
    #[case("openai", "gpt-4o", "openai_resp::x", "openai::openai_resp::x")]
    #[case("openai", "gpt-5.1", "openai::x", "openai_resp::openai::x")]
    #[case("gemini", "gemini-2.5-pro", "gemini_ix::x", "gemini::gemini_ix::x")]
    // the listed adapter's own prefix is kept
    #[case("openai", "gpt-4o", "openai::x", "openai::x")]
    #[case("openai", "gpt-5.1", "openai_resp::x", "openai_resp::x")]
    fn a_namespaced_listed_id_needs_the_exact_adapter_on_the_default_endpoint(
        #[case] provider: &str,
        #[case] current: &str,
        #[case] listed_id: &str,
        #[case] saved: &str,
    ) {
        let cfg = config(provider, current);
        let listed = resolve(&cfg);
        assert_eq!(
            model_to_save(&cfg, &listed, listed_id, false).as_deref(),
            Some(saved)
        );
        let back = resolve(&AiConfig {
            model: saved.to_string(),
            ..cfg
        });
        assert_eq!(back.adapter, listed.adapter, "{listed_id} -> {saved}");
    }

    const GATEWAY: &str = "http://gw.invalid/v1/";

    /// What `\ai setup` builds after the provider and endpoint prompts.
    fn setup_choice(
        saved: &AiConfig,
        adapter: AdapterKind,
        endpoint: Option<&str>,
    ) -> (AiConfig, AiRoute) {
        let candidate = AiConfig {
            provider: adapter.as_lower_str().to_string(),
            endpoint: endpoint.map(str::to_string),
            ..saved.clone()
        };
        (candidate, AiRoute::for_listing(adapter, endpoint))
    }

    /// Re-running setup and pressing Esc keeps a working model as written,
    /// on the same API.
    #[rstest]
    #[case("openai", "gpt-5.1", AdapterKind::OpenAI, Some(GATEWAY))]
    #[case("auto", "gpt-5-mini", AdapterKind::OpenAI, Some(GATEWAY))]
    #[case("openai", "gpt-4o", AdapterKind::OpenAI, Some(GATEWAY))]
    #[case("openai", "openai::gpt-5.1", AdapterKind::OpenAI, Some(GATEWAY))]
    // names that do not say which provider serves them
    #[case("openai", "llama3.1", AdapterKind::OpenAI, Some(GATEWAY))]
    #[case("groq", "llama-3.3-70b-versatile", AdapterKind::Groq, None)]
    #[case("auto", "claude-sonnet-4-6", AdapterKind::Anthropic, None)]
    fn setup_keeps_the_current_model_and_its_route(
        #[case] provider: &str,
        #[case] current: &str,
        #[case] adapter: AdapterKind,
        #[case] endpoint: Option<&str>,
    ) {
        let mut saved = config(provider, current);
        saved.endpoint = endpoint.map(str::to_string);
        let (candidate, listed) = setup_choice(&saved, adapter, endpoint);
        let kept = setup_default_model(&saved, &candidate, &listed, false);
        assert_eq!(kept, current);
        let next = resolve(&AiConfig {
            model: kept,
            ..candidate
        });
        assert_eq!(next.adapter, resolve(&saved).adapter);
    }

    #[test]
    fn setup_keeps_a_name_of_the_provider_when_the_endpoint_changes() {
        let saved = config("openai", "gpt-5-mini");
        let (candidate, listed) = setup_choice(&saved, AdapterKind::OpenAI, Some(GATEWAY));
        assert_eq!(
            setup_default_model(&saved, &candidate, &listed, false),
            "gpt-5-mini"
        );
    }

    /// A replacement is a new choice: it routes where the list and the
    /// just-stored key are, and is listed once.
    #[rstest]
    #[case(
        AdapterKind::OpenAI,
        "claude-sonnet-4-6",
        Some(GATEWAY),
        "openai::gpt-5.1"
    )]
    #[case(AdapterKind::OpenAI, "claude-sonnet-4-6", None, "gpt-5.1")]
    #[case(AdapterKind::Anthropic, "gpt-4o", Some(GATEWAY), "claude-sonnet-4-6")]
    // a model forced onto another endpoint is not carried over
    #[case(AdapterKind::OpenAI, "llama3.1", Some(GATEWAY), "openai::gpt-5.1")]
    fn the_setup_replacement_stays_on_the_listed_adapter(
        #[case] adapter: AdapterKind,
        #[case] current: &str,
        #[case] endpoint: Option<&str>,
        #[case] default: &str,
    ) {
        use crate::model_listing::build_model_options;
        let saved = config("auto", current);
        let (candidate, listed) = setup_choice(&saved, adapter, endpoint);
        let suggested = setup_default_model(&saved, &candidate, &listed, false);
        assert_eq!(suggested, default);
        let back = resolve(&AiConfig {
            model: suggested.clone(),
            ..candidate.clone()
        });
        assert!(same_provider(back.adapter, adapter));
        if endpoint.is_some() {
            assert_eq!(back.adapter, adapter);
        }

        let bare = default.rsplit("::").next().unwrap();
        let live = vec![model_to_save(&candidate, &listed, bare, false).unwrap()];
        let (options, _) = build_model_options(Ok(live), &[], &suggested);
        let matching: Vec<&String> = options.iter().filter(|o| o.ends_with(bare)).collect();
        assert_eq!(matching, [&suggested], "{options:?}");
    }

    #[test]
    fn only_genais_own_namespaces_are_known() {
        for key in AdapterKind::all().iter().map(|a| a.as_lower_str()) {
            assert!(namespace_is_known(key), "{key}");
        }
        assert!(namespace_is_known("genai_1"));
        // the aliases, and what genai maps them to
        for (alias, adapter) in [
            ("zai_coding", AdapterKind::Zai),
            ("baidu-coding-openai", AdapterKind::Baidu),
            ("baidu-coding-anthropic", AdapterKind::Baidu),
        ] {
            assert!(namespace_is_known(alias), "{alias}");
            assert_eq!(genai_adapter(&format!("{alias}::x")), adapter, "{alias}");
        }
        assert_eq!(GENAI_ALIAS_NAMESPACES.len(), 3);
        // model-like prefixes are not namespaces, although genai's pick for
        // `gpt-5::x` differs from its pick for `gpt-5`
        assert_ne!(genai_adapter("gpt-5::x"), genai_adapter("gpt-5"));
        for ns in [
            "gpt-5",
            "gpt-5.1",
            "gpt-4o-pro",
            "claude",
            "gemini-4",
            "gemini_interactions",
            "custom",
            "typo",
            "",
        ] {
            assert!(!namespace_is_known(ns), "{ns}");
        }
        let route = resolve(&config("auto", "gpt-5::x"));
        assert!(route.has_unknown_namespace());
        assert!(route.routing_warning().is_some());
        assert_eq!(route.listing_namespace(), route.adapter.as_lower_str());
    }

    #[rstest]
    #[case("http://gw", "http://gw/")]
    #[case("http://gw:8080", "http://gw:8080/")]
    #[case("https://gw/v1", "https://gw/v1/")]
    #[case("https://gw/v1/", "https://gw/v1/")]
    #[case("https://u:p@gw/v1?k=v#f", "https://u:p@gw/v1/?k=v")]
    #[case("http:gw", "http://gw/")]
    // unusable ones are kept as configured, to be refused
    #[case("gw/v1", "gw/v1")]
    #[case("localhost:11434", "localhost:11434")]
    fn the_route_endpoint_is_a_normalized_base(#[case] configured: &str, #[case] kept: &str) {
        let route = resolve(&with_endpoint(config("auto", "gpt-4o"), configured));
        assert_eq!(route.endpoint.as_deref(), Some(kept));
        let usable = kept.starts_with("http://") || kept.starts_with("https://");
        assert_eq!(route.genai_endpoint().is_ok(), usable, "{configured}");
    }

    /// Requests use the normalized URL; what is printed or judged does not.
    /// Normalizing `https:///SECRET/v1` turns the path segment into the host.
    #[test]
    fn what_is_shown_comes_from_the_endpoint_as_typed() {
        let cfg = with_endpoint(config("openai", "gpt-4o"), " https:///fixturesecret/v1 ");
        for route in [
            resolve(&cfg),
            AiRoute::for_listing(AdapterKind::OpenAI, cfg.endpoint.as_deref()),
        ] {
            assert_eq!(route.endpoint.as_deref(), Some("https://fixturesecret/v1/"));
            assert_eq!(
                route.shown_endpoint().as_deref(),
                Some("<invalid endpoint>")
            );
            let warning = crate::key_storage::custom_endpoint_warning(&route).unwrap();
            for text in [format!("{route:?}"), warning] {
                assert!(!text.contains("fixturesecret"), "{text}");
            }
            let err = genai::Error::Internal("boom at fixturesecret".into());
            let shown = crate::AiError::from_provider(&err, &route);
            for text in [shown.to_string(), format!("{shown:?}")] {
                assert!(!text.contains("fixturesecret"), "{text}");
                assert!(text.contains("Details are hidden"), "{text}");
            }
        }
    }

    // --- `\ai provider`, then `\ai model` ---

    /// A prefix that would keep requests elsewhere goes with the switch, and
    /// the model list (the request route) is then the chosen provider's.
    #[rstest]
    #[case("anthropic", "openai::gpt-4o", None, "gpt-4o")]
    #[case("anthropic", "openai::gpt-4o", Some(GATEWAY), "gpt-4o")]
    #[case("openai", "anthropic::claude-sonnet-4-6", None, "claude-sonnet-4-6")]
    #[case("groq", "openai::gpt-4o", None, "gpt-4o")]
    #[case("gemini", "gemini_ix::gemini-4-flash", None, "gemini-4-flash")]
    #[case("openai_resp", "openai::gpt-5.1", Some(GATEWAY), "gpt-5.1")]
    #[case("openai_resp", "openai::gpt-5.1", None, "gpt-5.1")]
    #[case("openai", "openai_resp::gpt-4o", Some(GATEWAY), "gpt-4o")]
    // on the default endpoint `openai` leaves the API to the model name
    #[case("openai", "openai_resp::gpt-5.1", None, "gpt-5.1")]
    // …where a bare name would not resolve under the choice, it is prefixed
    #[case("openai_resp", "openai::gpt-4o", None, "openai_resp::gpt-4o")]
    #[case("openai_resp", "openai::gpt-4o", Some(GATEWAY), "openai_resp::gpt-4o")]
    #[case("openai", "openai_resp::gpt-5.1", Some(GATEWAY), "openai::gpt-5.1")]
    // only the first prefix goes, and the rest of the name cannot route
    #[case("anthropic", "openai::zai::glm-4.6", None, "anthropic::zai::glm-4.6")]
    #[case("anthropic", "openai::typo::x", None, "anthropic::typo::x")]
    // an alias belongs to its adapter, and goes when that is not the choice
    #[case("openai", "zai_coding::glm-4.6", None, "glm-4.6")]
    fn a_provider_switch_rewrites_a_prefix_for_another_adapter(
        #[case] provider: &str,
        #[case] current: &str,
        #[case] endpoint: Option<&str>,
        #[case] model: &str,
    ) {
        let adapter = AdapterKind::from_lower_str(provider).unwrap();
        let mut cfg = config("auto", current);
        cfg.endpoint = endpoint.map(str::to_string);
        let switch = switch_provider(&mut cfg, Some(adapter));
        assert_eq!(switch.previous_model.as_deref(), Some(current));
        assert_eq!(cfg.provider, provider);
        assert_eq!(cfg.model, model);

        let listed = resolve(&cfg);
        if endpoint.is_some() || adapter == AdapterKind::OpenAIResp {
            assert_eq!(listed.adapter, adapter);
        } else {
            assert!(same_provider(listed.adapter, adapter), "{}", listed.adapter);
        }
        // switching again changes nothing more
        let before = cfg.model.clone();
        if listed.adapter == adapter {
            assert_eq!(
                switch_provider(&mut cfg, Some(adapter)),
                ProviderSwitch::default()
            );
            assert_eq!(cfg.model, before);
        }
    }

    #[rstest]
    // the prefix already goes to the choice
    #[case("openai", "openai::x")]
    #[case("openai_resp", "openai_resp::gpt-4o")]
    #[case("zai", "zai_coding::glm-4.6")]
    #[case("baidu", "baidu-coding-openai::x")]
    // no prefix to remove
    #[case("anthropic", "gpt-4o")]
    #[case("openai_resp", "gpt-4o")]
    // not a provider prefix: a local request stays local
    #[case("openai", "typo::gpt-5.1")]
    // nothing is chosen
    #[case("auto", "groq::x")]
    fn a_provider_switch_otherwise_keeps_the_model(#[case] provider: &str, #[case] model: &str) {
        let mut cfg = config("auto", model);
        let chosen = AdapterKind::from_lower_str(provider);
        assert_eq!(switch_provider(&mut cfg, chosen), ProviderSwitch::default());
        assert_eq!(cfg.provider, provider);
        assert_eq!(cfg.model, model);
    }

    #[test]
    fn a_provider_switch_and_the_subscription() {
        // staying in the OpenAI family keeps the sign-in and the model
        let mut cfg = subscription("openai_resp::gpt-5.5");
        let switch = switch_provider(&mut cfg, Some(AdapterKind::OpenAI));
        assert_eq!(switch, ProviderSwitch::default());
        assert_eq!(cfg.model, "openai_resp::gpt-5.5");
        assert_eq!(resolve(&cfg).source, RouteSource::Subscription);
        // leaving it ends the sign-in, and the prefix goes too
        let mut cfg = subscription("openai::gpt-5.5");
        let switch = switch_provider(&mut cfg, Some(AdapterKind::Anthropic));
        assert!(switch.signed_out);
        assert_eq!(cfg.auth_method, AiAuthMethod::ApiKey);
        assert_eq!(cfg.model, "gpt-5.5");
        assert_eq!(resolve(&cfg).adapter, AdapterKind::Anthropic);
    }

    /// Re-selecting the configured provider keeps a prefix the picker saved
    /// under it: a Responses-only gateway stays on Responses, with its key.
    #[rstest]
    #[case("openai", "openai_resp::gpt-4o")]
    #[case("openai_resp", "openai::gpt-4o")]
    #[case("anthropic", "openai::gpt-4o")]
    fn re_selecting_the_configured_provider_keeps_the_model(
        #[case] provider: &str,
        #[case] model: &str,
    ) {
        for endpoint in [None, Some(GATEWAY)] {
            let mut cfg = config(provider, model);
            cfg.endpoint = endpoint.map(str::to_string);
            let before = resolve(&cfg).adapter;
            let switch = switch_provider(&mut cfg, AdapterKind::from_lower_str(provider));
            assert_eq!(switch, ProviderSwitch::default());
            assert_eq!(cfg.model, model);
            assert_eq!(resolve(&cfg).adapter, before);
        }
    }

    /// The gateway cases: switch, list, pick.
    #[rstest]
    #[case("anthropic", "openai::gpt-4o", "claude-haiku-4-5", "claude-haiku-4-5")]
    #[case("openai_resp", "openai::gpt-5.1", "gpt-4o", "openai_resp::gpt-4o")]
    #[case("openai_resp", "openai::gpt-5.1", "gpt-5-mini", "gpt-5-mini")]
    fn a_pick_after_a_switch_stays_on_the_chosen_adapter(
        #[case] provider: &str,
        #[case] current: &str,
        #[case] picked: &str,
        #[case] saved: &str,
    ) {
        let adapter = AdapterKind::from_lower_str(provider).unwrap();
        for endpoint in [None, Some(GATEWAY)] {
            let mut cfg = config("openai", current);
            cfg.endpoint = endpoint.map(str::to_string);
            switch_provider(&mut cfg, Some(adapter));
            let listed = resolve(&cfg);
            assert_eq!(listed.adapter, adapter);
            let result = model_to_save(&cfg, &listed, picked, false).unwrap();
            assert_eq!(result, saved);
            let next = resolve(&AiConfig {
                model: result,
                ..cfg
            });
            assert_eq!(next.adapter, adapter);
        }
    }

    // --- the `\ai provider` note ---

    #[test]
    fn provider_note_wording() {
        let note = |provider: &str, model: &str, chosen: AdapterKind, sub: bool| {
            let cfg = if sub {
                subscription(model)
            } else {
                config(provider, model)
            };
            provider_note(&resolve(&cfg), chosen, model)
        };

        // nothing surprising
        assert_eq!(note("openai", "gpt-5.1", AdapterKind::OpenAI, false), None);
        assert_eq!(note("groq", "groq::x", AdapterKind::Groq, false), None);

        // a model that looks like another provider is forced
        let text = note("groq", "claude-sonnet-4-6", AdapterKind::Groq, false).unwrap();
        assert!(text.contains("looks like a Anthropic model"), "{text}");
        assert!(text.contains("forced to Groq"), "{text}");

        // a namespace that names another known provider wins
        let text = note(
            "openai",
            "anthropic::claude-sonnet-4-6",
            AdapterKind::OpenAI,
            false,
        )
        .unwrap();
        assert!(text.contains("names its own provider"), "{text}");
        assert!(text.contains("go to Anthropic, not OpenAI"), "{text}");

        // an unknown namespace does not name a provider: genai picks from the
        // whole string (Ollama here)
        let text = note("openai", "typo::gpt-5.1", AdapterKind::OpenAI, false).unwrap();
        assert!(!text.contains("names its own provider"), "{text}");
        assert!(text.contains("\"typo::\""), "{text}");
        assert!(text.contains("not a known provider"), "{text}");
        assert!(text.contains("Ollama (local)"), "{text}");
        // …and OpenAI for `gpt-typo::x`, which is not local
        let text = note("openai", "gpt-typo::x", AdapterKind::OpenAI, false).unwrap();
        assert!(text.contains("picks OpenAI"), "{text}");
        assert!(!text.contains("local"), "{text}");

        // `genai_1` is not forced to Custom: the request goes to Ollama
        let text = note("genai_1", "gemma", AdapterKind::Custom(1), false).unwrap();
        assert!(!text.contains("forced to"), "{text}");
        assert!(text.contains("go to Ollama (local)"), "{text}");

        // under subscription the provider is irrelevant, and the note says so
        let text = note(
            "anthropic",
            "claude-sonnet-4-6",
            AdapterKind::Anthropic,
            true,
        )
        .unwrap();
        assert!(text.contains("ChatGPT subscription"), "{text}");
        assert!(text.contains("Codex backend"), "{text}");
        assert!(!text.contains("forced to"), "{text}");

        // `openai_resp` over a bare Chat Completions name does not move it
        let text = note("openai_resp", "gpt-4o", AdapterKind::OpenAIResp, false).unwrap();
        assert!(text.contains("goes to OpenAI, not OpenAIResp"), "{text}");
        assert!(text.contains("\\ai model openai_resp::gpt-4o"), "{text}");

        assert_eq!(
            switched_model_note("openai::gpt-4o", "gpt-4o", AdapterKind::Anthropic),
            "Note: model \"openai::gpt-4o\" is now \"gpt-4o\" under anthropic; run \\ai model to pick one."
        );
    }

    // --- endpoint exposure ---

    #[rstest]
    #[case("https://gw.example.com/v1/", "https://gw.example.com")]
    #[case("  http://127.0.0.1:8080/v1/ ", "http://127.0.0.1:8080")]
    #[case(
        "https://user:s3cret@gw.example.com:8443/v1/?token=abc#frag",
        "https://gw.example.com:8443"
    )]
    #[case("https://gw.example.com/path?api_key=abc", "https://gw.example.com")]
    #[case("http://[::1]:11434/", "http://[::1]:11434")]
    #[case("not a url s3cret", "<invalid endpoint>")]
    // a scheme other than http(s) may carry a secret as its "host"
    #[case("hf://s3cret/model", "<invalid endpoint>")]
    #[case("ftp://gw.example.com/x", "<invalid endpoint>")]
    #[case("file:///tmp/s3cret", "<invalid endpoint>")]
    #[case("s3cret-token", "<invalid endpoint>")]
    // the URL parser would take the first path segment for the host
    #[case("https:///s3cret1234567890/v1", "<invalid endpoint>")]
    #[case("https:/s3cret1234567890/v1", "<invalid endpoint>")]
    #[case("https:s3cret1234567890/v1", "<invalid endpoint>")]
    #[case("https://\\s3cret1234567890/v1", "<invalid endpoint>")]
    #[case("https://\t/s3cret1234567890/v1", "<invalid endpoint>")]
    #[case("HTTP://gw.example.com/s3cret", "http://gw.example.com")]
    fn display_endpoint_shows_scheme_host_and_port_only(
        #[case] endpoint: &str,
        #[case] shown: &str,
    ) {
        let text = display_endpoint(endpoint);
        assert_eq!(text, shown);
        assert!(!text.contains("s3cret") && !text.contains("abc"), "{text}");
    }

    #[test]
    fn route_debug_never_prints_the_raw_endpoint() {
        let route = resolve(&with_endpoint(
            config("openai", "gpt-4o"),
            "https://user:s3cret@gw.example.com/v1/?token=abc",
        ));
        let debug = format!("{route:?}");
        assert!(debug.contains("gw.example.com"), "{debug}");
        assert!(
            !debug.contains("s3cret") && !debug.contains("token"),
            "{debug}"
        );
        let route = AiRoute::for_listing(AdapterKind::Groq, None);
        assert!(format!("{route:?}").contains("endpoint: None"));
    }

    #[test]
    fn the_routes_that_ignore_the_override_are_flagged() {
        let endpoint = "http://gw/v1/";
        let ignored = |model: &str, endpoint: Option<&str>| {
            resolve(&with_endpoint(
                config("auto", model),
                endpoint.unwrap_or(""),
            ))
            .endpoint_is_ignored()
        };
        // Z.AI always, Baidu except the Anthropic-protocol coding namespace
        for model in [
            "glm-4.6",
            "zai_coding::glm-4.6",
            "baidu::ernie-4.5-8k",
            "baidu-coding-openai::x",
        ] {
            assert!(ignored(model, Some(endpoint)), "{model}");
            // no override, nothing to ignore
            assert!(!ignored(model, None), "{model}");
        }
        for model in [
            "baidu-coding-anthropic::x",
            "gpt-4o",
            "claude-sonnet-4-6",
            "llama3.1",
        ] {
            assert!(!ignored(model, Some(endpoint)), "{model}");
        }
        // listing: only Z.AI would send anything (Baidu's list is static)
        assert!(
            AiRoute::for_listing(AdapterKind::Zai, Some(endpoint)).listing_endpoint_is_ignored()
        );
        for adapter in [AdapterKind::Baidu, AdapterKind::OpenAI, AdapterKind::Groq] {
            assert!(!AiRoute::for_listing(adapter, Some(endpoint)).listing_endpoint_is_ignored());
        }
        assert!(!AiRoute::for_listing(AdapterKind::Zai, None).listing_endpoint_is_ignored());
    }

    #[test]
    fn local_is_not_claimed_for_ollama_on_a_custom_endpoint() {
        let text = resolve(&config("auto", "typo::gpt-5.1"))
            .routing_warning()
            .unwrap();
        assert!(text.contains("Ollama (local)"), "{text}");
        let route = resolve(&with_endpoint(
            config("auto", "typo::gpt-5.1"),
            "http://gw/v1/",
        ));
        let text = route.routing_warning().unwrap();
        assert!(text.contains("Ollama"), "{text}");
        assert!(!text.contains("local"), "{text}");
        let route = resolve(&with_endpoint(config("genai_1", "gemma"), "http://gw/v1/"));
        assert!(!route.routing_warning().unwrap().contains("local"));
    }

    #[rstest]
    // plain
    #[case("https://api.openai.com/v1", true)]
    #[case("https://openrouter.ai/api/v1", true)]
    #[case("http://litellm.internal:4000/v1/", true)]
    #[case("http://localhost:11434/v1/", true)]
    #[case("http://127.0.0.1:8080", true)]
    #[case("http://[::1]:11434/v1/", true)]
    #[case(
        "https://res.openai.azure.com/openai/deployments/my-gpt4o-prod?api-version=2024-02-01",
        true
    )]
    #[case("https://res.openai.azure.com/openai/v1?api-version=preview", true)]
    #[case("https://res.openai.azure.com/openai/v1?api-version=latest", true)]
    #[case("https://res.openai.azure.com/openai/v1?api-version=v1", true)]
    #[case("https://gw.example.com/v1?api-version=2024-05-01-preview", true)]
    #[case("https://gw.example.com/v1?api-version=2025-01-01-preview.2", true)]
    // anything else could be a token under that name
    #[case("https://gw.example.com/v1?api-version=x", false)]
    #[case("https://gw.example.com/v1?api-version=q7Rk2mZp9Xw4Ln8Bv3Tc", false)]
    #[case("https://gw.example.com/v1?api-version=q7Rk-mZ-p9", false)]
    #[case("https://gw.example.com/v1?api-version=2024-2-1", false)]
    #[case("https://gw.example.com/v1?api-version=2024-02-01-q7Rk2mZp", false)]
    #[case("https://gw.example.com/v1?api-version=2024-02-01.q7Rk", false)]
    #[case("https://gw.example.com/v1?api-version=2024-02-01-preview.", false)]
    #[case("https://gw.example.com/v1?api-version=2024-02-01-preview.q7", false)]
    #[case("https://gw.example.com/v1?api-version=2024-02-01-preview.123", false)]
    #[case(
        "https://res.services.ai.azure.com/api/projects/my-project/openai/v1/",
        true
    )]
    #[case(
        "https://us-central1-aiplatform.googleapis.com/v1/projects/my-proj/locations/us-central1/publishers/google",
        true
    )]
    #[case("https://GW.Example.com:8443/v1", true)]
    // credentials in the authority, query or fragment
    #[case("https://user:pw@gw.example.com/v1", false)]
    #[case("https://token@gw.example.com/v1", false)]
    #[case("https://gw.example.com/v1?key=abc", false)]
    #[case("https://gw.example.com/v1?api-version=x&key=y", false)]
    #[case("https://gw.example.com/v1?api-version=", false)]
    #[case("https://gw.example.com/v1?api-version=a%2Fb", false)]
    #[case(
        "https://gw.example.com/v1?api-version=1234567890123456789012345678901234",
        false
    )]
    #[case("https://gw.example.com/v1?", false)]
    #[case("https://gw.example.com/v1#frag", false)]
    // credential-looking path segments
    #[case("https://gw.example.com/sk-abc/v1", false)]
    #[case("https://gw.example.com/SK_abc/v1", false)]
    #[case("https://gw.example.com/AIzaSyAbc/v1", false)]
    #[case("https://gw.example.com/K8x93hQ2pLmZ4vR7tY/v1", false)]
    #[case("https://gw.example.com/my-project-123456/v1", false)]
    #[case("https://gw.example.com/ab%2Fcd/v1", false)]
    #[case("https://gw.example.com/a%41b/v1", false)]
    #[case("https://gw.example.com/it's/v1", false)]
    #[case("https://gw.example.com/a,b/v1", false)]
    #[case("https://gw.example.com/a@b/v1", false)]
    // length alone, letters only included: 15 characters are plain, 16 are not
    #[case("https://gw.example.com/abcdefghijklmno/v1", true)]
    #[case("https://gw.example.com/abcdefghijklmnop/v1", false)]
    #[case(
        "https://gw.example.com/QwHzKvBnMrTpLsDgJxCyAeIoUqWhZkVbNmRtPlSd/v1",
        false
    )]
    // the price of that rule: long readable names get the summary too
    #[case("https://gw.example.com/openai-compatible/v1", false)]
    #[case(
        "https://res.openai.azure.com/openai/deployments/company-chat-production?api-version=2024-02-01",
        false
    )]
    #[case(
        "https://us-central1-aiplatform.googleapis.com/v1/projects/my-company-project/locations/us-central1/publishers/google",
        false
    )]
    // judged as typed, not as the parser normalises it
    #[case("https://gw/LONGTOKEN123456789/../v1", false)]
    #[case("https://gw/LONGTOKEN123456789/./v1", false)]
    #[case("https://gw/v1/..", false)]
    #[case("https://gw/%2e%2E/v1", false)]
    #[case("https://gw/%2e/v1", false)]
    #[case("https://@gw.example.com/v1", false)]
    #[case("https://:@gw.example.com/v1", false)]
    #[case("https://gw.example.com\\LONGTOKEN123456789/v1", false)]
    #[case("https://gw.example.com/v1\\x", false)]
    #[case("http:gw.example.com/LONGTOKEN123456789", false)]
    #[case("http:gw.example.com/LONGTOKEN123456789/https://public", false)]
    #[case("https:/gw.example.com/LONGTOKEN123456789://a/v1", false)]
    #[case("https:///gw.example.com/v1", false)]
    #[case("HTTPS://GW.example.com:8443/v1/", true)]
    #[case("https://gw.example.com/a/../v1", false)]
    #[case("https://gw.example.com//v1", true)]
    // not an http(s) URL with a host
    #[case("GW.Example.com:8443/SECRET/v1", false)]
    #[case("Localhost:8443/x", false)]
    #[case("ftp://gw.example.com/v1", false)]
    #[case("file:///tmp/x", false)]
    #[case("gw.example.com", false)]
    #[case("http://", false)]
    #[case("http://gw:notaport/v1", false)]
    #[case("not a url", false)]
    // control characters and whitespace are dropped by the URL parser
    #[case("https://gw.example.com/SEC\tRET/v1", false)]
    #[case("https://gw.example.com/\nv1", false)]
    #[case("https://gw.example.com/v1\u{7}", false)]
    #[case(" https://gw.example.com/v1", false)]
    #[case("", false)]
    fn endpoint_is_plain_table(#[case] endpoint: &str, #[case] plain: bool) {
        assert_eq!(endpoint_is_plain(endpoint), plain, "{endpoint:?}");
    }
}
