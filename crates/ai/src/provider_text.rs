//! How a failure reported by genai or reqwest is shown, sent to the stream
//! consumer or put in a `Debug` dump.
//!
//! Such text can carry the URL a request went to — reqwest prints it in full,
//! genai prints an endpoint it cannot parse, a gateway may echo it in its error
//! body — and a configured `ai.endpoint` may hold credentials in its userinfo,
//! query or path. Instead of hunting for those secrets in the text, the
//! endpoint is judged once ([`endpoint_is_plain`]) and the error is rendered
//! one of two ways:
//!
//! - **plain endpoint** (or none): the provider's own text, with every
//!   `scheme://` token reduced to scheme, host and port, then the generic
//!   redaction, then a 16 KiB cap. The status, the provider's message and the
//!   model name stay.
//! - **anything else**: no provider text at all, only a summary built from typed
//!   data (the error kind, the HTTP status, the adapter and the endpoint's
//!   scheme, host and port; not the model, which can equal a deployment id or
//!   come from the gateway's own listing).
//!
//! An endpoint genai ignores for the route ([`AiRoute::endpoint_is_ignored`])
//! is never contacted: its errors take the plain path.
//!
//! What is **not** covered: a secret a provider echoes that is not in
//! `ai.endpoint` (the generic redaction handles key-shaped text only; this
//! includes endpoints genai reads from `OMLX_ENDPOINT` or `GENAI_<N>_ENDPOINT`),
//! and a path segment of a plain endpoint (under 16 characters, see
//! [`endpoint_is_plain`]), which a provider message can repeat, even if it is
//! in fact a short token.
//!
//! Library users of `dbcrust-ai` who install their own `tracing` subscriber
//! should switch the `genai` target off (`genai=off`): genai logs the raw error
//! — URL, response bodies, stream frames — before this module sees it. The
//! `dbcrust` binary does that.

use crate::route::{AiRoute, display_endpoint, endpoint_is_plain, url_origin};
use std::borrow::Cow;

/// Longest text kept, in bytes (the bound is on a char boundary).
const MAX_LEN: usize = 16 * 1024;
const TRUNCATED: &str = " … [truncated]";

/// `err` as it may be shown: see the module documentation.
pub(crate) fn render(err: &genai::Error, route: &AiRoute) -> String {
    // judged as typed, not as the normalized URL the request went to
    match route.typed_endpoint.as_deref() {
        Some(endpoint) if !endpoint_is_plain(endpoint) && !route.endpoint_is_ignored() => {
            summary(err, route, endpoint)
        }
        _ => cap(dbcrust_core::password_sanitizer::redact_text(&reduce_urls(
            &undo_json_escapes(&err.to_string()),
        ))),
    }
}

// -- the summary ------------------------------------------------------------

#[derive(Clone, Copy)]
enum Kind {
    CannotConnect,
    Timeout,
    HttpStatus,
    InvalidResponse,
    InvalidEndpoint,
    /// A redirect `crate::http`'s policy refused (another origin, or too many).
    Redirect,
    Other,
}

fn summary(err: &genai::Error, route: &AiRoute, endpoint: &str) -> String {
    // The origin may be withheld although the request was sent (`http:gw` is
    // accepted): kind and status still come from the error.
    let shown = display_endpoint(endpoint);
    let (mut kind, status) = typed(err);
    if matches!(kind, Kind::Other) && status.is_none() && route.genai_endpoint().is_err() {
        kind = Kind::InvalidEndpoint;
    }
    let what = match kind {
        Kind::CannotConnect => "cannot connect",
        Kind::Timeout => "timed out",
        Kind::HttpStatus => "HTTP error",
        Kind::InvalidResponse => "invalid response",
        Kind::InvalidEndpoint => "invalid endpoint",
        Kind::Redirect => "redirect not followed",
        Kind::Other => "request failed",
    };
    let status = status.map(|code| format!(" {code}")).unwrap_or_default();
    format!(
        "{what}{status} ({} at {shown}). Details are hidden because ai.endpoint contains a \
         query, credentials or an unusual path. Keep the API key out of the URL (\\ai setup) \
         to see them.",
        route.adapter.as_str()
    )
}

/// The kind of a failure and its HTTP status, from its variants only, never
/// from its text. genai boxes what went wrong while streaming (its own
/// `HttpError`/`StreamResponseNotSse`, its `StreamTimeout`, a reqwest error)
/// inside `WebStream`, so the cause chain is walked for those.
fn typed(err: &genai::Error) -> (Kind, Option<u16>) {
    use genai::Error as E;
    let status = |s: reqwest_genai::StatusCode| Some(s.as_u16());
    match err {
        E::WebModelCall { webc_error, .. } | E::WebAdapterCall { webc_error, .. } => {
            (classify_webc(webc_error), err.status().and_then(status))
        }
        E::WebStream { error, .. } => {
            let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&**error);
            while let Some(c) = cause {
                if let Some(e) = c.downcast_ref::<E>() {
                    return typed(e);
                }
                if c.is::<genai::webc::StreamTimeout>() {
                    return (Kind::Timeout, None);
                }
                if c.is::<std::string::FromUtf8Error>() {
                    return (Kind::InvalidResponse, None);
                }
                if let Some(e) = c.downcast_ref::<reqwest_genai::Error>() {
                    return (classify_reqwest(e), e.status().and_then(status));
                }
                cause = c.source();
            }
            (Kind::Other, None)
        }
        E::HttpError { status: code, .. } => (Kind::HttpStatus, status(*code)),
        // a success status with a body that is not an event stream
        E::StreamResponseNotSse { status: code, .. } => (Kind::InvalidResponse, status(*code)),
        E::StreamParse { .. }
        | E::ChatResponse { .. }
        | E::ChatResponseGeneration { .. }
        | E::NoChatResponse { .. }
        | E::InvalidJsonResponseElement { .. }
        | E::JsonValueExt(_)
        | E::SerdeJson(_) => (Kind::InvalidResponse, None),
        _ => (Kind::Other, None),
    }
}

fn classify_webc(err: &genai::webc::Error) -> Kind {
    use genai::webc::Error as E;
    match err {
        E::ResponseFailedStatus { .. } => Kind::HttpStatus,
        E::ResponseFailedNotJson { .. }
        | E::ResponseFailedInvalidJson { .. }
        | E::JsonValueExt(_) => Kind::InvalidResponse,
        E::Reqwest(e) => classify_reqwest(e),
    }
}

fn classify_reqwest(err: &reqwest_genai::Error) -> Kind {
    if err.is_timeout() {
        Kind::Timeout
    } else if err.is_connect() {
        Kind::CannotConnect
    } else if err.is_builder() {
        Kind::InvalidEndpoint
    } else if err.is_redirect() {
        Kind::Redirect
    } else if err.status().is_some() {
        Kind::HttpStatus
    } else if err.is_decode() || err.is_body() {
        Kind::InvalidResponse
    } else {
        Kind::Other
    }
}

// -- plain text ---------------------------------------------------------------

/// `text` cut to [`MAX_LEN`] bytes, marker included, on a char boundary. Meant for
/// text that is already redacted: cutting first could split a secret in two.
fn cap(mut text: String) -> String {
    if text.len() > MAX_LEN {
        let mut cut = MAX_LEN - TRUNCATED.len();
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str(TRUNCATED);
    }
    text
}

/// `text` without the JSON escapes that only hide a URL: `\/`, and `\uXXXX`
/// for `& = / ? # % +` (any hex case). A run of backslashes before one of them
/// counts as one escape, so text that was escaped twice (a JSON string holding
/// JSON) is undone in the same scan. Anything else is left alone.
fn undo_json_escapes(text: &str) -> Cow<'_, str> {
    if !text.contains('\\') {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(off) = text[i..].find('\\') {
        let run = i + off;
        out.push_str(&text[i..run]);
        let mut j = run;
        while bytes.get(j) == Some(&b'\\') {
            j += 1;
        }
        let (decoded, len) = match bytes.get(j) {
            Some(b'/') => (Some('/'), 1),
            Some(b'u') => (unicode_escape(text.get(j + 1..j + 5)), 5),
            _ => (None, 0),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                i = j + len;
            }
            None => {
                out.push_str(&text[run..j]);
                i = j;
            }
        }
    }
    out.push_str(&text[i..]);
    Cow::Owned(out)
}

/// The character of a `\uXXXX` escape (`hex` is the XXXX) if it is one of
/// `& = / ? # % +`.
fn unicode_escape(hex: Option<&str>) -> Option<char> {
    let hex = hex.filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    match u32::from_str_radix(hex, 16).ok()? {
        0x26 => Some('&'),
        0x3d => Some('='),
        0x2f => Some('/'),
        0x3f => Some('?'),
        0x23 => Some('#'),
        0x25 => Some('%'),
        0x2b => Some('+'),
        _ => None,
    }
}

/// `text` with every `scheme://…` token reduced to scheme, host and port.
///
/// A token ends at whitespace, `"`, `<` or `>`; a `'`, backtick or `\` inside
/// it does not end it (a path can hold them). A URL that starts right after a
/// quote ends at the matching closing quote ([`closing_quote`]), punctuation
/// before it included. Otherwise trailing punctuation is given back to the
/// prose, as is a closing bracket that has no opening one in the token. In
/// reqwest's `url (…)` the URL ends at the closing parenthesis. A token that
/// does not parse is replaced whole. One scan: the cost is linear in the text.
fn reduce_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0; // `text[..pos]` is in `out`
    let mut from = 0; // where the next `://` is looked for
    while let Some(off) = text[from..].find("://") {
        let sep = from + off;
        let body = sep + "://".len();
        from = body;
        let Some(start) = scheme_start(text, pos, sep) else {
            continue;
        };
        let end = url_end(text, start, body);
        if end == body {
            continue; // "http://" alone: prose, not a URL
        }
        out.push_str(&text[pos..start]);
        out.push_str(&url_origin(&text[start..end]));
        pos = end;
        from = end;
    }
    out.push_str(&text[pos..]);
    out
}

/// Where the scheme of the `://` at `sep` starts: the run of scheme characters
/// before it (not before `floor`), from its first letter.
fn scheme_start(text: &str, floor: usize, sep: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut start = sep;
    while start > floor
        && (bytes[start - 1].is_ascii_alphanumeric() || b"+-.".contains(&bytes[start - 1]))
    {
        start -= 1;
    }
    while start < sep && !bytes[start].is_ascii_alphabetic() {
        start += 1;
    }
    (start < sep).then_some(start)
}

/// What prose puts after a URL, or after the quote that closes it.
const TRAILING: [char; 9] = ['.', ',', ';', ':', '!', '?', '\'', '`', '\\'];

/// Where the quote that opened before `start` closes the token that runs from
/// `body` to `run`, if it does. `"` ends the run itself. A `'` or backtick can
/// also be part of a path (`it's`), so it closes only when nothing but
/// punctuation and closing brackets follows it.
fn closing_quote(text: &str, start: usize, body: usize, run: usize) -> Option<usize> {
    let mut before = text[..start].chars().rev();
    let quote = before.next().filter(|c| matches!(c, '"' | '\'' | '`'))?;
    let close = if quote == '"' {
        text[run..].starts_with('"').then_some(run)?
    } else {
        let after_url = |c: char| TRAILING.contains(&c) || matches!(c, ')' | ']' | '}');
        let tail = body + text[body..run].trim_end_matches(after_url).len();
        tail + text[tail..run].rfind(quote)?
    };
    // an escaped quote (`\"…\"`, as `Debug` writes it) closes with backslashes
    Some(match before.next() {
        Some('\\') => body + text[body..close].trim_end_matches('\\').len(),
        _ => close,
    })
}

/// Where the URL of the token that starts at `start` (its `://` ends at
/// `body`) ends.
fn url_end(text: &str, start: usize, body: usize) -> usize {
    let run = text[body..]
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>'))
        .map_or(text.len(), |i| body + i);
    if text[..start].ends_with("url (")
        && let Some(close) = text[body..run].rfind(')')
    {
        return body + close;
    }
    if let Some(end) = closing_quote(text, start, body, run) {
        return end;
    }
    // trailing punctuation is not part of the URL; a closing bracket is, as
    // long as the token opened one (`http://[::1]`, `/wiki/Foo_(bar)`)
    let token = &text[start..run];
    let balance = |open: char, close: char| {
        let count = |c| token.chars().filter(|&x| x == c).count();
        count(close).saturating_sub(count(open))
    };
    let (mut parens, mut squares, mut braces) =
        (balance('(', ')'), balance('[', ']'), balance('{', '}'));
    let mut end = run;
    while end > body {
        let last = text[..end].chars().next_back().expect("end > body");
        let unmatched = |extra: &mut usize| {
            let spare = *extra > 0;
            *extra = extra.saturating_sub(1);
            spare
        };
        let trim = match last {
            c if TRAILING.contains(&c) => true,
            ')' => unmatched(&mut parens),
            ']' => unmatched(&mut squares),
            '}' => unmatched(&mut braces),
            _ => false,
        };
        if !trim {
            break;
        }
        end -= last.len_utf8();
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// Every URL in the text is reduced to scheme, host and port, whatever the
    /// writer did around it. `FIXTURE…` must never survive.
    #[rstest]
    #[case(
        "error sending request for url (https://user:FIXTUREPW@gw.example.com:8443/v1/chat?key=FIXTUREKEY#FIXTUREFRAG)",
        "error sending request for url (https://gw.example.com:8443)"
    )]
    #[case(
        "HTTP 404 at https://gw.example.com/FIXTUREPATH/v1/chat/completions",
        "HTTP 404 at https://gw.example.com"
    )]
    #[case(
        "bad https://us%65r:FIXTURE%50W@gw%2Eexample.com/%46IXTURE?k=%41",
        "bad https://gw.example.com"
    )]
    #[case("HTTPS://GW.Example.com/FIXTUREPATH", "https://gw.example.com")]
    #[case(
        "from http://a:FIXTUREPW@one/x?key=FIXTUREKEY to https://two:9/y, then http://[::1]:11434/FIXTUREPATH.",
        "from http://one to https://two:9, then http://[::1]:11434."
    )]
    // quotes, parentheses, brackets, JSON, Debug escapes
    #[case(
        r#"{"error":{"message":"no route for 'http://gw/FIXTUREPATH?key=FIXTUREKEY' (model gpt-4o)"}}"#,
        r#"{"error":{"message":"no route for 'http://gw' (model gpt-4o)"}}"#
    )]
    #[case(
        r#"Body: "see <http://gw/FIXTUREPATH> and [https://gw2/FIXTUREPATH?key=FIXTUREKEY]""#,
        r#"Body: "see <http://gw> and [https://gw2]""#
    )]
    #[case(
        r#"Err(\"http://gw/FIXTUREPATH?key=FIXTUREKEY\")"#,
        r#"Err(\"http://gw\")"#
    )]
    #[case(
        "error sending request for url (http://gw/a)b/FIXTUREPATH?k=FIXTUREKEY): connection refused",
        "error sending request for url (http://gw): connection refused"
    )]
    // JSON escapes: Go (`&` as \u0026), PHP (`/` as \/), twice-escaped
    #[case(
        r#"{"error":"no route http://gw/p?a=1\u0026key=FIXTUREKEY done"}"#,
        r#"{"error":"no route http://gw done"}"#
    )]
    #[case(
        r#"{"error":"http:\u002f\u002Fgw\u002FFIXTUREPATH\u003fkey\u003DFIXTUREKEY\u0023FIXTUREFRAG ok"}"#,
        r#"{"error":"http://gw ok"}"#
    )]
    #[case(
        r#"{"error":"Not Found http:\/\/gw\/FIXTUREPATH\/v1\/chat"}"#,
        r#"{"error":"Not Found http://gw"}"#
    )]
    #[case(
        r#"{"message":"{\"url\":\"http:\\/\\/gw\\/FIXTUREPATH?a=1\\u0026key=FIXTUREKEY\"}"}"#,
        r#"{"message":"{\"url\":\"http://gw\"}"}"#
    )]
    // ' ` \ inside a path or query
    #[case("see http://gw/it's/FIXTUREPATH?k=FIXTUREKEY end", "see http://gw end")]
    #[case("see http://gw/a`b/FIXTUREPATH?k=FIXTUREKEY end", "see http://gw end")]
    #[case(r"see http://gw/a\b/FIXTUREPATH?k=FIXTUREKEY end", "see http://gw end")]
    #[case(
        "see 'http://gw/FIXTUREPATH' and `http://gw2/FIXTUREPATH`.",
        "see 'http://gw' and `http://gw2`."
    )]
    // between quotes the closing quote ends the URL, so punctuation before it
    // belongs to the URL (a value made of punctuation) and goes with it
    #[case(r#"{"url":"http://gw/x?key=!?;:.,"}."#, r#"{"url":"http://gw"}."#)]
    #[case("see 'http://gw/x?key=!?;:.,', then", "see 'http://gw', then")]
    #[case("see `http://gw/x?key=;;;`.", "see `http://gw`.")]
    #[case("(see 'http://gw?key=)]}')", "(see 'http://gw')")]
    #[case("see 'http://gw?key=''';", "see 'http://gw';")]
    #[case(r#"Err(\"http://gw?key=!!!\")"#, r#"Err(\"http://gw\")"#)]
    #[case(r#"Err(\\\"http://gw?key=!!!\\\")"#, r#"Err(\\\"http://gw\\\")"#)]
    #[case("see 'http://gw/it's?key=;;;' end", "see 'http://gw' end")]
    // no closing quote: the prose rule applies
    #[case("see 'http://gw/x. Then", "see 'http://gw. Then")]
    // IPv6 authority and brackets
    #[case("end http://[::1]", "end http://[::1]")]
    #[case(
        "end (http://[::1]/x) and [http://[::1]]",
        "end (http://[::1]) and [http://[::1]]"
    )]
    #[case(
        "connect http://[2001:db8::1]:8080/FIXTUREPATH failed",
        "connect http://[2001:db8::1]:8080 failed"
    )]
    #[case("see http://[::1]:11434.", "see http://[::1]:11434.")]
    #[case("(https://gw/wiki/Foo_(bar))", "(https://gw)")]
    // an unparsable token is replaced whole
    #[case("see http://[::1 FIXTUREKEY", "see <invalid endpoint> FIXTUREKEY")]
    // another scheme in a provider's text stays readable
    #[case("model hf://org/FIXTUREPATH not found", "model hf://org not found")]
    // unchanged text
    #[case(
        "HTTP 429 Too Many Requests: slow down (gpt-4o)",
        "HTTP 429 Too Many Requests: slow down (gpt-4o)"
    )]
    #[case(
        "a :// b, 1://x, ://y, http:// alone",
        "a :// b, 1://x, ://y, http:// alone"
    )]
    #[case("", "")]
    #[case("naïve → https://gw/é?k=FIXTUREKEY — ok", "naïve → https://gw — ok")]
    #[case(r#"line\nbreak \u00e9 \x"#, r#"line\nbreak \u00e9 \x"#)]
    fn urls_in_text_are_reduced(#[case] text: &str, #[case] expected: &str) {
        let cleaned = reduce_urls(&undo_json_escapes(text));
        assert_eq!(cleaned, expected);
        // a second pass changes nothing
        assert_eq!(reduce_urls(&undo_json_escapes(&cleaned)), cleaned);
    }

    #[test]
    fn json_escapes_that_hide_a_url_are_undone() {
        assert_eq!(undo_json_escapes(r"a\/b"), "a/b");
        assert_eq!(undo_json_escapes(r"a\\/b"), "a/b");
        assert_eq!(
            undo_json_escapes(r"\u0026\u003D\u003d\u002F\u003f\u0023\u0025\u002B"),
            "&==/?#%+"
        );
        // not harmless, malformed or cut short
        for same in [
            r"\u0041", r"\u00", r"\u+026", r"\n", r"\", r"a\\b", r"\u00é9", r"\ué",
        ] {
            assert_eq!(undo_json_escapes(same), same);
        }
    }

    #[test]
    fn the_cap_cuts_on_a_char_boundary() {
        let short = "x".repeat(MAX_LEN);
        assert_eq!(cap(short.clone()), short);
        // 'é' is two bytes: an odd limit would fall inside one
        let capped = cap("é".repeat(MAX_LEN));
        assert!(
            capped.ends_with(TRUNCATED),
            "{}",
            &capped[capped.len() - 20..]
        );
        assert!(capped.len() <= MAX_LEN);
        assert!(capped.starts_with("éé"));
    }

    /// Large inputs of every shape that could make a scan super-linear. No
    /// clock is read: a quadratic scan would take minutes here, so a regression
    /// shows up as a test that does not finish.
    #[test]
    fn large_texts_of_every_shape_are_reduced() {
        let shapes: Vec<(&str, String)> = vec![
            (
                "many urls",
                "see http://a/x?k=FIXTUREKEY, then ".repeat(30_000),
            ),
            ("urls without separators", "http://a/x".repeat(100_000)),
            ("scheme-less separators", "1://x ://y a:// ".repeat(60_000)),
            (
                "one huge url",
                format!("http://a/{}", "p".repeat(1_000_000)),
            ),
            (
                "trailing punctuation",
                format!("http://a/x{}", ".".repeat(1_000_000)),
            ),
            ("backslashes", format!("{}/x u", "\\".repeat(1_000_000))),
            ("quoted urls", "'http://a/x?k=FIXTUREKEY;;'".repeat(30_000)),
            (
                "quotes after a url",
                format!("'http://a/x{}", "'.".repeat(500_000)),
            ),
            ("escapes", r"\/\u0026 ".repeat(100_000)),
        ];
        for (name, text) in shapes {
            let cleaned = reduce_urls(&undo_json_escapes(&text));
            assert!(!cleaned.contains("FIXTURE"), "{name}");
        }
    }

    fn route_to(endpoint: &str) -> AiRoute {
        AiRoute {
            adapter: genai::adapter::AdapterKind::OpenAI,
            source: crate::route::RouteSource::Config,
            endpoint: Some(endpoint.to_string()),
            typed_endpoint: Some(endpoint.to_string()),
            model: "gpt-4o".to_string(),
        }
    }

    fn model_iden() -> genai::ModelIden {
        genai::ModelIden::new(genai::adapter::AdapterKind::OpenAI, "gpt-4o")
    }

    /// The summary is built from the variant and the route only: nothing of the
    /// error's text (here a body that repeats the secrets) is in it.
    #[rstest]
    #[case(
        genai::Error::HttpError {
            status: reqwest_genai::StatusCode::BAD_GATEWAY,
            canonical_reason: "Bad Gateway".into(),
            body: "SECRETBODY".into(),
            headers: Default::default(),
        },
        "HTTP error 502 (OpenAI at https://gw.example.com:8443). Details are hidden"
    )]
    #[case(
        genai::Error::WebModelCall {
            model_iden: model_iden(),
            webc_error: genai::webc::Error::ResponseFailedStatus {
                status: reqwest_genai::StatusCode::TOO_MANY_REQUESTS,
                body: "SECRETBODY".into(),
                headers: Default::default(),
            },
        },
        "HTTP error 429 ("
    )]
    #[case(
        genai::Error::WebAdapterCall {
            adapter_kind: genai::adapter::AdapterKind::OpenAI,
            webc_error: genai::webc::Error::ResponseFailedNotJson {
                content_type: "text/html".into(),
                body: "SECRETBODY".into(),
            },
        },
        "invalid response ("
    )]
    #[case(
        genai::Error::StreamResponseNotSse {
            status: reqwest_genai::StatusCode::OK,
            content_type: "text/html".into(),
            body: "SECRETBODY".into(),
        },
        "invalid response 200 ("
    )]
    // what genai boxes inside WebStream
    #[case(
        genai::Error::WebStream {
            model_iden: model_iden(),
            cause: "SECRETBODY".into(),
            error: Box::new(genai::Error::HttpError {
                status: reqwest_genai::StatusCode::UNAUTHORIZED,
                canonical_reason: "Unauthorized".into(),
                body: "SECRETBODY".into(),
                headers: Default::default(),
            }),
        },
        "HTTP error 401 ("
    )]
    #[case(
        genai::Error::WebStream {
            model_iden: model_iden(),
            cause: "SECRETBODY".into(),
            error: Box::new(genai::Error::StreamResponseNotSse {
                status: reqwest_genai::StatusCode::OK,
                content_type: "text/html".into(),
                body: "SECRETBODY".into(),
            }),
        },
        "invalid response 200 ("
    )]
    #[case(
        genai::Error::WebStream {
            model_iden: model_iden(),
            cause: "SECRETBODY".into(),
            error: Box::new(genai::webc::StreamTimeout::Read),
        },
        "timed out ("
    )]
    #[case(
        genai::Error::WebStream {
            model_iden: model_iden(),
            cause: "SECRETBODY".into(),
            error: Box::new(genai::webc::StreamTimeout::Headers),
        },
        "timed out ("
    )]
    #[case(
        genai::Error::ChatResponse { model_iden: model_iden(), body: serde_json::json!("SECRETBODY") },
        "invalid response ("
    )]
    #[case(genai::Error::Internal("SECRETBODY".into()), "request failed (")]
    #[case(
        genai::Error::WebStream {
            model_iden: model_iden(),
            cause: "SECRETBODY".into(),
            error: "SECRETBODY".into(),
        },
        "request failed ("
    )]
    fn the_summary_is_built_from_typed_data(#[case] err: genai::Error, #[case] expected: &str) {
        let route = route_to("https://user:SECRETPW@gw.example.com:8443/SECRETPATH?key=SECRETKEY");
        let text = render(&err, &route);
        assert!(text.starts_with(expected), "{text}");
        assert!(
            text.contains("(OpenAI at https://gw.example.com:8443)"),
            "{text}"
        );
        // the model can equal a deployment id or come from the gateway's list
        assert!(
            !text.contains("gpt-4o") && !text.contains("model"),
            "{text}"
        );
        assert!(
            text.contains("Details are hidden because ai.endpoint contains"),
            "{text}"
        );
        assert!(!text.contains("SECRET"), "{text}");
    }

    #[test]
    fn an_endpoint_that_is_not_a_url_is_an_invalid_endpoint() {
        let err = genai::Error::Internal("Cannot parse url: not a url SECRETKEY".into());
        let text = render(&err, &route_to("not a url SECRETKEY"));
        assert!(
            text.starts_with("invalid endpoint (OpenAI at <invalid endpoint>)"),
            "{text}"
        );
        assert!(!text.contains("SECRET"), "{text}");
    }

    /// An endpoint requests accept but whose origin is not shown (it is not
    /// written as `scheme://host`) still reports what the typed error says.
    #[test]
    fn a_withheld_origin_keeps_the_kind_and_status() {
        let route = route_to("http:gw.example.com/SECRETPATH");
        assert!(route.genai_endpoint().is_ok());
        let err = genai::Error::HttpError {
            status: reqwest_genai::StatusCode::BAD_GATEWAY,
            canonical_reason: "Bad Gateway".into(),
            body: "SECRETBODY".into(),
            headers: Default::default(),
        };
        let text = render(&err, &route);
        assert!(
            text.starts_with("HTTP error 502 (OpenAI at <invalid endpoint>)"),
            "{text}"
        );
        assert!(!text.contains("SECRET"), "{text}");
        let text = render(&genai::Error::Internal("SECRETBODY".into()), &route);
        assert!(text.starts_with("request failed ("), "{text}");
    }

    #[test]
    fn a_plain_endpoint_or_none_keeps_the_provider_text() {
        let err = genai::Error::Internal("boom at https://gw.example.com/x?k=1 for gpt-4o".into());
        for endpoint in ["https://gw.example.com/v1", ""] {
            let mut route = route_to(endpoint);
            route.endpoint = (!endpoint.is_empty()).then(|| endpoint.to_string());
            route.typed_endpoint = route.endpoint.clone();
            assert_eq!(
                render(&err, &route),
                "Internal error: boom at https://gw.example.com for gpt-4o"
            );
        }
    }

    #[test]
    fn an_endpoint_genai_ignores_is_never_summarised() {
        // Z.AI's chat requests go to its own host: the configured endpoint was
        // never contacted, so the summary would name a host that was not
        let mut route = route_to("https://user:SECRETPW@gw.example.com/SECRETPATH");
        route.adapter = genai::adapter::AdapterKind::Zai;
        assert!(route.endpoint_is_ignored());
        let err = genai::Error::Internal("boom at https://api.z.ai/x".into());
        assert_eq!(
            render(&err, &route),
            "Internal error: boom at https://api.z.ai"
        );
    }
}
