//! The HTTP client genai sends chat and model-listing requests with.
//!
//! Provider credentials travel in headers: `Authorization`, `x-api-key`,
//! `x-goog-api-key`, and the ChatGPT account headers. reqwest's default redirect
//! policy drops only `Authorization` (and cookies), and only when the host or
//! port changes, so the others would follow a redirect anywhere. Redirects are
//! therefore followed within one origin (scheme, host and port) only.

use reqwest_genai::redirect::Policy;

use crate::AiError;

/// reqwest's own default; a custom policy has to count for itself.
const MAX_REDIRECTS: usize = 10;

/// Which proxies the client uses. Only the tests change it: they cannot replace
/// the client, so they exercise the redirect policy requests really get.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) enum Proxies {
    /// The environment's and the system's, as genai's own client would.
    #[default]
    System,
    /// None at all.
    #[cfg(test)]
    Off,
    /// Every non-loopback request goes to this loopback port.
    #[cfg(test)]
    Loopback(u16),
}

fn same_origin_redirects() -> Policy {
    Policy::custom(|attempt| {
        let origin = attempt.previous().first().map(|url| url.origin());
        if origin != Some(attempt.url().origin()) {
            attempt.error("refused a redirect to another origin: it would carry the API key")
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    })
}

/// genai's default client settings plus the redirect policy.
pub(crate) fn client(proxies: Proxies) -> Result<reqwest_genai::Client, AiError> {
    // genai's reqwest ships without a bundled rustls provider
    dbcrust_core::tls::install_default_crypto_provider();

    let builder = genai::WebConfig::default()
        .apply_to_builder(reqwest_genai::Client::builder())
        .redirect(same_origin_redirects());
    let builder = match proxies {
        Proxies::System => builder,
        #[cfg(test)]
        Proxies::Off => builder.no_proxy(),
        #[cfg(test)]
        Proxies::Loopback(port) => builder.no_proxy().proxy(
            reqwest_genai::Proxy::all(format!("http://127.0.0.1:{port}"))
                .expect("loopback proxy URL")
                .no_proxy(reqwest_genai::NoProxy::from_string("127.0.0.1")),
        ),
    };
    builder
        .build()
        .map_err(|e| AiError::RequestFailed(format!("HTTP client error: {e}")))
}
