//! Text that came from genai or reqwest (an error message, the body of a failed
//! response), cleaned before it is shown, sent to the stream consumer or put in
//! a `Debug` dump.
//!
//! Such text can carry the URL a request went to — reqwest prints it in full,
//! genai prints an endpoint it cannot parse, and a gateway may echo it in its
//! error body — and a configured `ai.endpoint` may hold credentials in its
//! userinfo, path, query or fragment. [`redact_provider_text`] removes them in
//! two linear passes, then [`cap`] bounds the length:
//!
//! 1. **The endpoint's own secrets** (`secret_needles`): the userinfo, the
//!    query values, the fragment and the path segments that look like
//!    credentials, each in its serialized, percent-decoded and re-encoded form,
//!    are replaced wherever they occur — also outside any URL (a gateway saying
//!    `Cannot POST /SECRET/v1/…`) and also when a quote in the endpoint cut a
//!    URL short.
//! 2. **Every `scheme://` token** is reduced to scheme, host and port with
//!    [`display_endpoint`], whatever follows.
//!
//! JSON escapes that only hide a URL (`\/` as PHP writes it, `\u0026` as Go
//! writes `&`) are undone first, in the text and in the endpoint, so the
//! scanner sees what a client sent. Every step is a single scan: the cost is
//! linear in the text, whatever it contains.
//!
//! What is **not** covered: a secret that a provider echoes and that is not
//! part of the configured endpoint (that is the generic
//! [`redact_text`](dbcrust_core::password_sanitizer::redact_text), which runs
//! next), a query value or userinfo shorter than [`MIN_SECRET`] characters
//! outside a URL, and a path segment that looks like an ordinary word.
//!
//! Library users of `dbcrust-ai` who install their own `tracing` subscriber
//! should switch the `genai` target off (`genai=off`): genai logs the raw error
//! — with the full URL, response bodies and stream frames — at ERROR and WARN
//! before this module ever sees it. The `dbcrust` binary does that.

use crate::route::{INVALID_ENDPOINT, display_endpoint};
use std::borrow::Cow;

const REDACTED: &str = "<redacted>";
/// Stands in for [`REDACTED`] while URLs are reduced: unlike `<`, it does not
/// end a URL, so a secret found inside a URL cannot split it.
const SENTINEL: char = '\u{1}';
/// Longest text kept, in bytes (the bound is on a char boundary).
const MAX_LEN: usize = 16 * 1024;
const TRUNCATED: &str = " … [truncated]";
/// An endpoint that does not parse as a URL is replaced as a whole only when it
/// is at least this long, so a short one (`a`) cannot match ordinary words.
const MIN_WHOLE_ENDPOINT: usize = 8;
/// Shortest userinfo, query value or fragment hunted down outside a URL.
pub(crate) const MIN_SECRET: usize = 6;
/// A path segment is taken for a credential when it has at least this many
/// characters and a digit or an upper-case letter: `v1`, `openai`, `chat`,
/// `completions`, `v1beta` are API words, `K8x93hQ2pLm` or `PROJECT-KEY` are not.
pub(crate) const MIN_PATH_SECRET: usize = 8;
/// Bound on the work spent on the endpoint's needles.
const MAX_NEEDLES: usize = 96;

/// `text` with the secrets of `endpoint` (the configured override, as typed)
/// removed and every URL reduced to scheme, host and port: see the module
/// documentation.
pub fn redact_provider_text(text: &str, endpoint: Option<&str>) -> String {
    let endpoint = endpoint
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(undo_json_escapes);
    let mut text = Cow::Owned(undo_json_escapes(text).replace(SENTINEL, ""));
    if let Some(endpoint) = &endpoint {
        text = replace_unparsable_endpoint(text, endpoint);
        for needle in secret_needles(endpoint) {
            if text.contains(&needle) {
                text = Cow::Owned(text.replace(&needle, SENTINEL.encode_utf8(&mut [0; 4])));
            }
        }
    }
    reduce_urls(&text).replace(SENTINEL, REDACTED)
}

/// `text` cut to [`MAX_LEN`] bytes on a char boundary, with a marker. Meant for
/// text that is already redacted: cutting first could split a secret in two.
pub(crate) fn cap(mut text: String) -> String {
    if text.len() > MAX_LEN {
        let mut cut = MAX_LEN;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str(TRUNCATED);
    }
    text
}

// -- JSON escapes ----------------------------------------------------------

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

/// `s` as it is written inside a JSON or Debug string (`"` and `\` escaped).
fn json_escaped(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

// -- the endpoint -----------------------------------------------------------

/// An endpoint that is not a URL is printed verbatim by genai ("Cannot parse
/// url: …"): replace it as a whole, as typed and as a JSON string would show
/// it. Not done for a short one, which would match ordinary words.
fn replace_unparsable_endpoint<'a>(text: Cow<'a, str>, endpoint: &str) -> Cow<'a, str> {
    if endpoint.len() < MIN_WHOLE_ENDPOINT || display_endpoint(endpoint) != INVALID_ENDPOINT {
        return text;
    }
    let text = text.replace(endpoint, INVALID_ENDPOINT);
    let escaped = json_escaped(endpoint);
    Cow::Owned(if escaped == endpoint {
        text
    } else {
        text.replace(&escaped, INVALID_ENDPOINT)
    })
}

/// The strings that identify the secrets of a configured URL endpoint: its
/// userinfo, query values, fragment and credential-looking path segments (see
/// [`MIN_PATH_SECRET`]), each as serialized, percent-decoded, re-encoded in
/// both hex cases (and with `+` for a space) and JSON-escaped. Longest first, so a needle never splits a
/// longer one. Empty when the endpoint does not parse.
fn secret_needles(endpoint: &str) -> Vec<String> {
    let Ok(url) = url::Url::parse(endpoint) else {
        return Vec::new();
    };
    let long_enough = |s: &str| s.len() >= MIN_SECRET;
    let mut found: Vec<(String, bool)> = Vec::new(); // (serialized, `+` is a space)
    let mut add = |value: &str, plus: bool, keep: &dyn Fn(&str) -> bool| {
        if keep(&percent_decode(value, plus)) {
            found.push((value.to_string(), plus));
        }
    };
    add(url.username(), false, &long_enough);
    add(url.password().unwrap_or(""), false, &long_enough);
    add(url.fragment().unwrap_or(""), false, &long_enough);
    for pair in url.query().unwrap_or("").split('&') {
        // `?SECRET` has no `=`: the whole piece is the value
        add(
            pair.split_once('=').map_or(pair, |(_, v)| v),
            true,
            &long_enough,
        );
    }
    for segment in url.path_segments().into_iter().flatten() {
        add(segment, false, &looks_like_credential);
    }

    let mut needles: Vec<String> = Vec::new();
    for (value, plus) in found {
        let decoded = percent_decode(&value, plus);
        for form in [
            percent_encode(&decoded, true),
            percent_encode(&decoded, false),
            decoded,
            value,
        ] {
            needles.push(form.replace("%20", "+"));
            needles.push(json_escaped(&form));
            needles.push(form);
        }
    }
    needles.retain(|n| !n.is_empty());
    needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    needles.dedup();
    needles.truncate(MAX_NEEDLES);
    needles
}

fn looks_like_credential(segment: &str) -> bool {
    segment.len() >= MIN_PATH_SECRET
        && segment
            .chars()
            .any(|c| c.is_ascii_digit() || c.is_uppercase())
}

fn percent_decode(s: &str, plus_is_space: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match bytes[i] {
            b'%' => match (
                bytes.get(i + 1).and_then(|&b| hex(b)),
                bytes.get(i + 2).and_then(|&b| hex(b)),
            ) {
                (Some(hi), Some(lo)) => {
                    out.push((hi * 16 + lo) as u8);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' if plus_is_space => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encodes everything but ASCII letters, digits and `-._~`.
fn percent_encode(s: &str, upper: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else if upper {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push_str(&format!("%{b:02x}"));
        }
    }
    out
}

// -- URLs -------------------------------------------------------------------

/// `text` with every `scheme://…` token reduced to scheme, host and port.
///
/// A token ends at whitespace, `"`, `<` or `>`; an unterminated `'`, backtick
/// or `\` inside it does not end it (a path can hold them), so a trailing one
/// is given back with the other trailing punctuation instead, as is a closing
/// bracket that has no opening one in the token. In reqwest's `url (…)` the URL
/// ends at the closing parenthesis. A token that does not parse is replaced
/// whole.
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
        out.push_str(&display_endpoint(&text[start..end]));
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

/// Where the URL of the token that starts at `start` (its `://` ends at
/// `body`) ends, trailing punctuation excluded.
fn url_end(text: &str, start: usize, body: usize) -> usize {
    let run = text[body..]
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>'))
        .map_or(text.len(), |i| body + i);
    if text[..start].ends_with("url (")
        && let Some(close) = text[body..run].rfind(')')
    {
        return body + close;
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
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '`' | '\\' => true,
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

    /// One case per reviewer finding. `FIXTURE…` must never survive.
    #[rstest]
    // -- URLs: userinfo, query key, path secret, fragment, percent-encoding --
    #[case(
        "error sending request for url (https://user:FIXTUREPW@gw.example.com:8443/v1/chat?key=FIXTUREKEY#FIXTUREFRAG)",
        None,
        "error sending request for url (https://gw.example.com:8443)"
    )]
    #[case(
        "HTTP 404 at https://gw.example.com/FIXTUREPATH/v1/chat/completions",
        None,
        "HTTP 404 at https://gw.example.com"
    )]
    #[case(
        "bad https://us%65r:FIXTURE%50W@gw%2Eexample.com/%46IXTURE?k=%41",
        None,
        "bad https://gw.example.com"
    )]
    #[case("HTTPS://GW.Example.com/FIXTUREPATH", None, "https://gw.example.com")]
    #[case(
        "from http://a:FIXTUREPW@one/x?key=FIXTUREKEY to https://two:9/y, then http://[::1]:11434/FIXTUREPATH.",
        None,
        "from http://one to https://two:9, then http://[::1]:11434."
    )]
    // -- quotes, parentheses, brackets, JSON, Debug escapes ------------------
    #[case(
        r#"{"error":{"message":"no route for 'http://gw/FIXTUREPATH?key=FIXTUREKEY' (model gpt-4o)"}}"#,
        None,
        r#"{"error":{"message":"no route for 'http://gw' (model gpt-4o)"}}"#
    )]
    #[case(
        r#"Body: "see <http://gw/FIXTUREPATH> and [https://gw2/FIXTUREPATH?key=FIXTUREKEY]""#,
        None,
        r#"Body: "see <http://gw> and [https://gw2]""#
    )]
    #[case(
        r#"Err(\"http://gw/FIXTUREPATH?key=FIXTUREKEY\")"#,
        None,
        r#"Err(\"http://gw\")"#
    )]
    // reqwest: the URL ends at the closing parenthesis, even with one inside
    #[case(
        "error sending request for url (http://gw/a)b/FIXTUREPATH?k=FIXTUREKEY): connection refused",
        None,
        "error sending request for url (http://gw): connection refused"
    )]
    // -- JSON escapes: Go (`&` as \u0026), PHP (`/` as \/), twice-escaped ----
    #[case(
        r#"{"error":"no route http://gw/p?a=1\u0026key=FIXTUREKEY done"}"#,
        None,
        r#"{"error":"no route http://gw done"}"#
    )]
    #[case(
        r#"{"error":"http:\u002f\u002Fgw\u002FFIXTUREPATH\u003fkey\u003DFIXTUREKEY\u0023FIXTUREFRAG ok"}"#,
        None,
        r#"{"error":"http://gw ok"}"#
    )]
    #[case(
        r#"{"error":"Not Found http:\/\/gw\/FIXTUREPATH\/v1\/chat"}"#,
        None,
        r#"{"error":"Not Found http://gw"}"#
    )]
    #[case(
        r#"{"message":"{\"url\":\"http:\\/\\/gw\\/FIXTUREPATH?a=1\\u0026key=FIXTUREKEY\"}"}"#,
        None,
        r#"{"message":"{\"url\":\"http://gw\"}"}"#
    )]
    // an escape that is not harmless stays
    #[case(r#"line\nbreak \u00e9 \x"#, None, r#"line\nbreak \u00e9 \x"#)]
    // -- ' ` \ inside a path or query -----------------------------------------
    #[case(
        "see http://gw/it's/FIXTUREPATH?k=FIXTUREKEY end",
        None,
        "see http://gw end"
    )]
    #[case(
        "see http://gw/a`b/FIXTUREPATH?k=FIXTUREKEY end",
        None,
        "see http://gw end"
    )]
    #[case(
        r"see http://gw/a\b/FIXTUREPATH?k=FIXTUREKEY end",
        None,
        "see http://gw end"
    )]
    #[case(
        "see 'http://gw/FIXTUREPATH' and `http://gw2/FIXTUREPATH`.",
        None,
        "see 'http://gw' and `http://gw2`."
    )]
    // -- the configured endpoint, as the server normalises it -----------------
    #[case(
        "Cannot POST http://gw.example.com/FIXTUREPATH/v1/chat/completions",
        Some("HTTP://GW.Example.com/a/../FIXTUREPATH/./v1?key=FIXTUREKEY"),
        "Cannot POST http://gw.example.com"
    )]
    #[case(
        "Cannot POST http://gw.example.com/./FIXTUREPATH",
        Some("http://gw.example.com/FIXTUREPATH/"),
        "Cannot POST http://gw.example.com"
    )]
    // -- the endpoint's secrets without their URL ------------------------------
    #[case(
        "Cannot POST /FIXTUREPATH/v1/chat/completions",
        Some("http://gw/FIXTUREPATH/v1/"),
        "Cannot POST /<redacted>/v1/chat/completions"
    )]
    #[case(
        "invalid key FIXTUREKEY for user FIXTUREUSER",
        Some("http://FIXTUREUSER:FIXTUREPW@gw/v1?key=FIXTUREKEY"),
        "invalid key <redacted> for user <redacted>"
    )]
    #[case(
        "fragment FIXTUREFRAG, pw FIXTUREPW",
        Some("http://u:FIXTUREPW@gw/#FIXTUREFRAG"),
        "fragment <redacted>, pw <redacted>"
    )]
    // percent-encoded in the endpoint, decoded or re-encoded in the text
    #[case(
        "a ab/cd1234 b ab%2Fcd1234 c ab%2fcd1234",
        Some("https://gw/ab%2Fcd1234/v1"),
        "a <redacted> b <redacted> c <redacted>"
    )]
    #[case(
        "token FIXTURE KEY&X and FIXTURE%20KEY%26X and FIXTURE+KEY%26X",
        Some("https://gw/v1?k=FIXTURE%20KEY%26X"),
        "token <redacted> and <redacted> and <redacted>"
    )]
    // generic API words in the path stay
    #[case(
        "POST /v1/chat/completions on /openai/v1beta/models",
        Some("https://gw/openai/v1beta/models/chat/completions/v1/?x=1"),
        "POST /v1/chat/completions on /openai/v1beta/models"
    )]
    // a quote in the endpoint, echoed escaped in a JSON body
    #[case(
        r#"{"error":"bad endpoint http://gw/p\"q?key=FIXTUREKEY"}"#,
        Some("http://gw/p\"q?key=FIXTUREKEY"),
        r#"{"error":"bad endpoint http://gw\"q?key=<redacted>"}"#
    )]
    #[case(
        r#"{"error":"bad http://gw/AB\"CD123456/v1"}"#,
        Some("http://gw/AB\"CD123456/v1"),
        r#"{"error":"bad http://gw"}"#
    )]
    #[case(
        r#"{"error":"bad endpoint not a \"url\" FIXTUREKEY"}"#,
        Some("not a \"url\" FIXTUREKEY"),
        r#"{"error":"bad endpoint <invalid endpoint>"}"#
    )]
    // -- an endpoint that is not a URL -----------------------------------------
    #[case(
        "Cannot parse url: not a url FIXTUREKEY. Cause:\nrelative URL without a base",
        Some("not a url FIXTUREKEY"),
        "Cannot parse url: <invalid endpoint>. Cause:\nrelative URL without a base"
    )]
    #[case(
        "failed for gw.example.com/FIXTUREPATH?key=FIXTUREKEY (status 502)",
        Some("gw.example.com/FIXTUREPATH?key=FIXTUREKEY"),
        "failed for <invalid endpoint> (status 502)"
    )]
    #[case(
        "Cannot parse url: http://[::1 key=FIXTUREKEY. Cause:\ninvalid IPv6 address",
        Some("http://[::1 key=FIXTUREKEY"),
        "Cannot parse url: <invalid endpoint>. Cause:\ninvalid IPv6 address"
    )]
    // a short endpoint cannot match ordinary words
    #[case(
        "the database is a good word",
        Some("a"),
        "the database is a good word"
    )]
    #[case(
        "go to localhost now",
        Some("localhost"),
        "go to <invalid endpoint> now"
    )]
    #[case("go to local now", Some("local"), "go to local now")]
    // with what genai appends, and padding around the setting
    #[case(
        "bad: https://gw/v1?key=FIXTUREKEY/chat/completions",
        Some("  https://gw/v1?key=FIXTUREKEY\t"),
        "bad: https://gw"
    )]
    // -- IPv6 authority ------------------------------------------------------------
    #[case("end http://[::1]", None, "end http://[::1]")]
    #[case(
        "end (http://[::1]/x) and [http://[::1]]",
        None,
        "end (http://[::1]) and [http://[::1]]"
    )]
    #[case(
        "connect http://[2001:db8::1]:8080/FIXTUREPATH failed",
        None,
        "connect http://[2001:db8::1]:8080 failed"
    )]
    #[case("see http://[::1]:11434.", None, "see http://[::1]:11434.")]
    #[case("(https://gw/wiki/Foo_(bar))", None, "(https://gw)")]
    // -- unchanged text -----------------------------------------------------------------
    #[case(
        "HTTP 429 Too Many Requests: slow down (gpt-4o)",
        None,
        "HTTP 429 Too Many Requests: slow down (gpt-4o)"
    )]
    #[case(
        "HTTP 429 slow down",
        Some("https://gw/FIXTUREPATH"),
        "HTTP 429 slow down"
    )]
    #[case(
        "a :// b, 1://x, ://y, http:// alone",
        None,
        "a :// b, 1://x, ://y, http:// alone"
    )]
    #[case("", Some("https://gw/FIXTUREPATH"), "")]
    #[case(
        "naïve → https://gw/é?k=FIXTUREKEY — ok",
        None,
        "naïve → https://gw — ok"
    )]
    fn provider_text_keeps_only_what_is_safe(
        #[case] text: &str,
        #[case] endpoint: Option<&str>,
        #[case] expected: &str,
    ) {
        let cleaned = redact_provider_text(text, endpoint);
        assert_eq!(cleaned, expected);
        assert!(!cleaned.contains("FIXTURE"), "{cleaned}");
        // a second pass changes nothing
        assert_eq!(redact_provider_text(&cleaned, endpoint), cleaned);
    }

    #[rstest]
    #[case("v1", false)]
    #[case("openai", false)]
    #[case("completions", false)]
    #[case("v1beta", false)]
    #[case("chat-completions", false)]
    #[case("abc1234", false)] // too short
    #[case("abc12345", true)]
    #[case("FIXTUREPATH", true)]
    #[case("Mixedcase", true)]
    fn path_segments_are_credentials_by_shape(#[case] segment: &str, #[case] secret: bool) {
        assert_eq!(looks_like_credential(segment), secret);
    }

    #[test]
    fn needles_cover_each_form_and_skip_api_words() {
        let needles = secret_needles("https://gw/openai/v1/FIXTUREPATH?key=a%2Fb%2Fc%2Fd#frag");
        for expected in ["FIXTUREPATH", "a%2Fb%2Fc%2Fd", "a/b/c/d", "a%2fb%2fc%2fd"] {
            assert!(
                needles.iter().any(|n| n == expected),
                "{expected}: {needles:?}"
            );
        }
        for generic in ["openai", "v1", "frag", "key"] {
            assert!(
                !needles.iter().any(|n| n == generic),
                "{generic}: {needles:?}"
            );
        }
        assert!(secret_needles("not a url").is_empty());
    }

    #[test]
    fn the_stand_in_character_in_the_text_cannot_fake_a_redaction() {
        let text = "a\u{1}b http://gw/\u{1}x";
        assert_eq!(
            redact_provider_text(text, Some("http://gw/FIXTUREPATH")),
            "ab http://gw"
        );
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
    fn the_cap_cuts_on_a_char_boundary_after_redaction() {
        let short = "x".repeat(MAX_LEN);
        assert_eq!(cap(short.clone()), short);
        // 'é' is two bytes: an odd limit would fall inside one
        let long = "é".repeat(MAX_LEN);
        let capped = cap(long);
        assert!(
            capped.ends_with(TRUNCATED),
            "{}",
            &capped[capped.len() - 20..]
        );
        assert!(capped.len() <= MAX_LEN + TRUNCATED.len());
        assert!(capped.starts_with("éé"));
    }

    /// Run `f` on a worker thread and give it a generous bound: a
    /// super-linear scan on the inputs below takes minutes, a linear one a few
    /// milliseconds, so the bound only has to tell those apart.
    fn within_bound<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(60))
            .expect("redaction is not linear in the length of the text")
    }

    #[test]
    fn the_cost_is_linear_whatever_the_text_holds() {
        const ENDPOINT: &str = "https://u:FIXTUREPW@gw.example.com/FIXTUREPATH/v1/?key=FIXTUREKEY";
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
            ("escapes", r"\/\u0026 ".repeat(100_000)),
            ("the endpoint", format!("{ENDPOINT} ").repeat(15_000)),
            ("needles", "FIXTUREKEY FIXTUREPATH ".repeat(50_000)),
            (
                "unparsable endpoint",
                "not a url FIXTUREKEY ".repeat(50_000),
            ),
        ];
        for (name, text) in shapes {
            let endpoint = if name == "unparsable endpoint" {
                "not a url FIXTUREKEY"
            } else {
                ENDPOINT
            };
            let cleaned = within_bound(move || redact_provider_text(&text, Some(endpoint)));
            assert!(!cleaned.contains("FIXTURE"), "{name}");
        }
    }
}
