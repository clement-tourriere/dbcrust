//! Saved ("named") queries: calling one by name with arguments.
//!
//! A *call* is a line of the form `name arg1 "arg 2"`. This module is the one
//! place that knows how to read a call and how to fill the saved SQL with its
//! arguments; the command line and the desktop app both use it. It is pure
//! text: it does not know which names exist (callers pass that in) and it
//! never touches a database.
//!
//! The saved SQL may hold `$1`, `$2`, … (positional), `$*` (every argument)
//! and `$@` (the arguments after the highest `$N`, each as a quoted string).
//! Where a parameter stands decides how its argument is written: bare in
//! plain SQL (as typed), and as a value, escaped for the quote around it,
//! inside `'…'`, `"…"` or backticks. A parameter in a comment or a
//! dollar-quoted body is text.

use crate::sql_buffer::{Region, byte_regions};
use std::borrow::Cow;
use std::ops::Range;

/// First words that are always SQL, never a call (compared ASCII
/// case-insensitively).
pub const RESERVED_FIRST_WORDS: &[&str] = &[
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "ALTER",
    "DROP",
    "EXPLAIN",
    "WITH",
    "SHOW",
    "SET",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "GRANT",
    "REVOKE",
    "TRUNCATE",
    "COPY",
    "VACUUM",
    "ANALYZE",
    "DO",
    "CALL",
    "EXECUTE",
    "PREPARE",
    "DEALLOCATE",
    "DECLARE",
    "FETCH",
    "CLOSE",
    "LISTEN",
    "NOTIFY",
    "UNLISTEN",
    "LOAD",
    "REINDEX",
    "CLUSTER",
    "COMMENT",
    "LOCK",
    "RESET",
    "DISCARD",
    "REFRESH",
    "IMPORT",
    "EXPORT",
    "MERGE",
    "REPLACE",
    "UPSERT",
    "DESCRIBE",
    "USE",
    "KILL",
    "PRAGMA",
    "ATTACH",
    "DETACH",
    "VALUES",
    "TABLE",
];

/// Whether typing `name` alone calls exactly that saved query: reading it as
/// a call gives back `name` and no arguments. A name with a space (`Active
/// users`), a reserved word, one starting a comment or a quote, or ending in
/// `;` is not callable: it can only be inserted as its SQL.
pub fn is_callable_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with("--")
        && !name.starts_with("/*")
        && !name.starts_with(['"', '\''])
        && matches!(parse_call(name), Some((n, args)) if n == name && args.is_empty())
}

/// Whether `word` is one of [`RESERVED_FIRST_WORDS`].
pub fn is_reserved(word: &str) -> bool {
    RESERVED_FIRST_WORDS
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case(word))
}

/// The highest `$N` that is a parameter; `$123456789` is text (a template
/// asking for that many arguments could never be called, and the hint and
/// the check would be built for each of them).
pub const MAX_POSITIONAL: usize = 99;

/// How many `<$N>` a hint spells out before `…`.
pub const HINT_PLACEHOLDERS: usize = 8;

/// `name arg…` on one line → (name, arguments as typed). `None` for a blank
/// line, a reserved first word, or text with a blank line inside (two
/// paragraphs are never one call). Does not know whether `name` exists.
pub fn parse_call(line: &str) -> Option<(&str, Vec<String>)> {
    let line = line.trim();
    if line.lines().any(|l| l.trim().is_empty()) {
        return None;
    }
    let end = line.find(char::is_whitespace).unwrap_or(line.len());
    let (mut name, rest) = line.split_at(end);
    if rest.is_empty() {
        // `name;`
        name = name.strip_suffix(';').unwrap_or(name);
    }
    if name.is_empty() || is_reserved(name) {
        return None;
    }
    Some((name, split_args(rest)))
}

/// The arguments of `text` as typed (quotes kept). Used by [`parse_call`] and
/// by `\n name args`.
pub fn split_args(text: &str) -> Vec<String> {
    let (text, spans) = tokens(text);
    spans.into_iter().map(|r| text[r].to_string()).collect()
}

/// The text the arguments are read from (trailing `;` and blanks dropped)
/// and the byte range of each argument in it.
fn tokens(text: &str) -> (&str, Vec<Range<usize>>) {
    let text = text.trim_end();
    let text = text.strip_suffix(';').unwrap_or(text).trim_end();
    let mut spans = Vec::new();
    let mut i = 0;
    while let Some(start) = next_non_blank(text, i) {
        if text[start..].starts_with("--") {
            break;
        }
        let end = quoted_end(text, start).unwrap_or_else(|| {
            text[start..]
                .find(char::is_whitespace)
                .map_or(text.len(), |n| start + n)
        });
        spans.push(start..end);
        i = end;
    }
    (text, spans)
}

fn next_non_blank(text: &str, from: usize) -> Option<usize> {
    text[from..]
        .char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(n, _)| from + n)
}

/// The end of the quoted argument that starts at `start`, if one does: it
/// opens with `"` or `'` and ends at the same quote followed by whitespace or
/// the end of the line; the quote doubled stands for itself inside.
fn quoted_end(text: &str, start: usize) -> Option<usize> {
    let quote = text[start..]
        .chars()
        .next()
        .filter(|c| matches!(c, '"' | '\''))?;
    let mut chars = text[start + 1..].char_indices().peekable();
    while let Some((n, c)) = chars.next() {
        if c != quote {
            continue;
        }
        let at = start + 1 + n;
        match chars.peek() {
            Some((_, next)) if *next == quote => {
                chars.next();
            }
            // `"a"b`: the quote is part of a longer word, not an argument.
            Some((_, next)) if !next.is_whitespace() => return None,
            _ => return Some(at + quote.len_utf8()),
        }
    }
    None
}

/// The argument's value: outer quotes removed and the doubled quote inside
/// undone, when `raw` is one fully quoted token; otherwise `raw` itself.
pub fn arg_value(raw: &str) -> Cow<'_, str> {
    let mut chars = raw.chars();
    let (Some(first), Some(last)) = (chars.next(), chars.next_back()) else {
        return Cow::Borrowed(raw);
    };
    if raw.len() < 2 || first != last || !matches!(first, '"' | '\'') {
        return Cow::Borrowed(raw);
    }
    let inner = &raw[1..raw.len() - 1];
    let doubled: String = [first, first].iter().collect();
    if inner.replace(&doubled, "").contains(first) {
        return Cow::Borrowed(raw);
    }
    Cow::Owned(inner.replace(&doubled, &first.to_string()))
}

/// Which argument the byte offset `at` of `line` is in: `None` inside the
/// name, `Some(0)` for the first argument (also right after the name's
/// space), and so on. Between two arguments it is the one being typed.
pub fn arg_index_at(line: &str, at: usize) -> Option<usize> {
    let at = at.min(line.len());
    let name_start = next_non_blank(line, 0).unwrap_or(line.len());
    let name_end = line[name_start..]
        .find(char::is_whitespace)
        .map_or(line.len(), |n| name_start + n);
    if at <= name_end {
        return None;
    }
    let (text, spans) = tokens(&line[name_end..]);
    let at = at - name_end;
    let _ = text;
    for (i, span) in spans.iter().enumerate() {
        if at <= span.end {
            return Some(i);
        }
    }
    Some(spans.len())
}

/// What a saved SQL text asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Signature {
    /// Highest `$N` in the template (0 = none).
    pub positional: usize,
    /// The template has `$*` or `$@`.
    pub rest: bool,
}

impl Signature {
    pub fn of(template: &str) -> Self {
        let mut signature = Signature::default();
        for param in params(template) {
            match param.kind {
                Kind::Positional(n) => signature.positional = signature.positional.max(n),
                Kind::All | Kind::Rest => signature.rest = true,
            }
        }
        signature
    }

    pub fn has_parameters(&self) -> bool {
        self.positional > 0 || self.rest
    }

    /// `<$1> <$2>`, `<$1> [more…]`, `[more…]` or empty: shown after the name.
    pub fn hint(&self) -> String {
        let mut parts: Vec<String> = (1..=self.positional.min(HINT_PLACEHOLDERS))
            .map(|n| format!("<${n}>"))
            .collect();
        if self.positional > HINT_PLACEHOLDERS {
            parts.push("…".to_string());
        }
        if self.rest {
            parts.push("[more…]".to_string());
        }
        parts.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallError {
    #[error("{given} arguments given, at least {needed} needed")]
    Missing { needed: usize, given: usize },
    #[error("{given} arguments given, at most {accepted} accepted")]
    Extra { accepted: usize, given: usize },
}

impl CallError {
    /// The one sentence both front ends print.
    pub fn message(&self, name: &str, signature: &Signature) -> String {
        let usage = match signature.hint() {
            hint if hint.is_empty() => String::new(),
            hint => format!(" Usage: {name} {hint}"),
        };
        let plural = |n: usize| if n == 1 { "argument" } else { "arguments" };
        match self {
            CallError::Missing { needed, given } => {
                format!(
                    "{name} needs {needed} {}, got {given}.{usage}",
                    plural(*needed)
                )
            }
            CallError::Extra { accepted: 0, given } => {
                format!("{name} takes no arguments, got {given}.")
            }
            CallError::Extra { accepted, given } => {
                format!(
                    "{name} takes {accepted} {}, got {given}.{usage}",
                    plural(*accepted)
                )
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Positional(usize),
    /// `$*`
    All,
    /// `$@`
    Rest,
}

struct Param {
    /// Byte range of the whole parameter (`$12`, `$*`).
    at: Range<usize>,
    kind: Kind,
    region: Region,
}

/// The parameters of `template`, left to right, in one pass. A `$` in a
/// comment or a dollar-quoted body is text.
fn params(template: &str) -> Vec<Param> {
    let regions = byte_regions(template);
    let bytes = template.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' || matches!(regions[i], Region::Comment | Region::DollarBody) {
            i += 1;
            continue;
        }
        let rest = &bytes[i + 1..];
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        let (len, kind) = match rest.first() {
            Some(b'*') => (1, Some(Kind::All)),
            Some(b'@') => (1, Some(Kind::Rest)),
            _ if digits > 0 => {
                let n = template[i + 1..i + 1 + digits].parse::<usize>().ok();
                (
                    digits,
                    n.filter(|n| (1..=MAX_POSITIONAL).contains(n))
                        .map(Kind::Positional),
                )
            }
            _ => (0, None),
        };
        match kind {
            Some(kind) => {
                found.push(Param {
                    at: i..i + 1 + len,
                    kind,
                    region: regions[i],
                });
                i += 1 + len;
            }
            None => i += 1,
        }
    }
    found
}

/// `value` written for the quote a parameter stands in.
fn escaped(value: &str, region: Region) -> String {
    match region {
        Region::String => value.replace('\'', "''"),
        Region::EscapeString => value.replace('\\', "\\\\").replace('\'', "''"),
        Region::DoubleQuoted => value.replace('"', "\"\""),
        Region::Backtick => value.replace('`', "``"),
        Region::Code | Region::Comment | Region::DollarBody => value.to_string(),
    }
}

/// The parameters `template` has, as written: `$1`, `$2`… in numeric order,
/// then `$*`, then `$@`; each once. The one reading of the text that
/// [`Signature`] and [`expand`] share, so what a list shows is what a call
/// fills.
pub fn parameters(template: &str) -> Vec<String> {
    let mut numbers = std::collections::BTreeSet::new();
    let (mut all, mut rest) = (false, false);
    for param in params(template) {
        match param.kind {
            Kind::Positional(n) => {
                numbers.insert(n);
            }
            Kind::All => all = true,
            Kind::Rest => rest = true,
        }
    }
    let mut out: Vec<String> = numbers.into_iter().map(|n| format!("${n}")).collect();
    if all {
        out.push("$*".into());
    }
    if rest {
        out.push("$@".into());
    }
    out
}

/// The saved SQL with `args` (as typed) filled in. Replaced text is never
/// read again.
pub fn expand(template: &str, args: &[String]) -> Result<String, CallError> {
    let signature = Signature::of(template);
    let given = args.len();
    if given < signature.positional {
        return Err(CallError::Missing {
            needed: signature.positional,
            given,
        });
    }
    if given > signature.positional && !signature.rest {
        return Err(CallError::Extra {
            accepted: signature.positional,
            given,
        });
    }
    let mut out = String::with_capacity(template.len());
    let mut from = 0;
    for param in params(template) {
        out.push_str(&template[from..param.at.start]);
        from = param.at.end;
        let quoted = param.region != Region::Code;
        match param.kind {
            Kind::Positional(n) => {
                let raw = &args[n - 1];
                if quoted {
                    out.push_str(&escaped(&arg_value(raw), param.region));
                } else {
                    out.push_str(raw);
                }
            }
            Kind::All if !quoted => out.push_str(&args.join(", ")),
            Kind::Rest if !quoted => {
                let after = signature.positional.min(given);
                let values: Vec<String> = args[after..]
                    .iter()
                    .map(|raw| format!("'{}'", arg_value(raw).replace('\'', "''")))
                    .collect();
                out.push_str(&values.join(", "));
            }
            Kind::All | Kind::Rest => {
                let values: Vec<String> = args
                    .iter()
                    .map(|raw| escaped(&arg_value(raw), param.region))
                    .collect();
                out.push_str(&values.join(", "));
            }
        }
    }
    out.push_str(&template[from..]);
    Ok(out)
}

/// Every content line of `text` is a call whose name `known` accepts: the
/// calls, in order. `None` if any content line is not (or there is none).
/// Blank lines and `--` comment lines are skipped.
pub fn parse_call_block<'a>(
    text: &'a str,
    known: &dyn Fn(&str) -> bool,
) -> Option<Vec<(&'a str, Vec<String>)>> {
    let mut calls = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("--") {
            continue;
        }
        let (name, args) = parse_call(line)?;
        if !known(name) {
            return None;
        }
        calls.push((name, args));
    }
    (!calls.is_empty()).then_some(calls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[rstest]
    #[case(r#"a "b c" 'd e'"#, &["a", r#""b c""#, "'d e'"])]
    #[case(r#""a ""b"" c""#, &[r#""a ""b"" c""#])]
    #[case("'it''s'", &["'it''s'"])]
    #[case("O'Brien", &["O'Brien"])]
    #[case("'abc def", &["'abc", "def"])]
    #[case(r#""a"b"#, &[r#""a"b"#])]
    #[case("a   b", &["a", "b"])]
    #[case("a\tb", &["a", "b"])]
    #[case("", &[])]
    #[case("   ", &[])]
    #[case("x -- note", &["x"])]
    #[case(r#""--" x"#, &[r#""--""#, "x"])]
    #[case("5;", &["5"])]
    #[case(r#""a;""#, &[r#""a;""#])]
    #[case(r#""a";"#, &[r#""a""#])]
    #[case(r#""" x"#, &[r#""""#, "x"])]
    fn split_args_reads_quoted_arguments(#[case] text: &str, #[case] want: &[&str]) {
        assert_eq!(split_args(text), args(want), "{text:?}");
    }

    #[test]
    fn parse_call_refuses_every_reserved_word() {
        for word in RESERVED_FIRST_WORDS {
            for variant in [
                word.to_string(),
                word.to_lowercase(),
                format!("{}{}", &word[..1], word[1..].to_lowercase()),
            ] {
                assert_eq!(parse_call(&format!("{variant} x")), None, "{variant}");
            }
        }
    }

    /// The words v0.40.0 refused as a command name, spelled out so a change
    /// to the constant cannot also change the expectation.
    #[test]
    fn the_reserved_words_are_the_ones_v0_40_0_had() {
        let literal = "SELECT INSERT UPDATE DELETE CREATE ALTER DROP EXPLAIN WITH SHOW SET BEGIN \
            COMMIT ROLLBACK GRANT REVOKE TRUNCATE COPY VACUUM ANALYZE DO CALL EXECUTE PREPARE \
            DEALLOCATE DECLARE FETCH CLOSE LISTEN NOTIFY UNLISTEN LOAD REINDEX CLUSTER COMMENT \
            LOCK RESET DISCARD REFRESH IMPORT EXPORT MERGE REPLACE UPSERT DESCRIBE USE KILL PRAGMA \
            ATTACH DETACH VALUES TABLE";
        let words: Vec<&str> = literal.split_whitespace().collect();
        assert_eq!(words.len(), 52);
        for word in &words {
            assert!(is_reserved(word), "{word}");
            assert!(is_reserved(&word.to_lowercase()), "{word}");
            assert_eq!(parse_call(&format!("{word} x")), None, "{word}");
            assert!(!is_callable_name(word), "{word}");
        }
        assert_eq!(RESERVED_FIRST_WORDS.len(), 52);
        for word in ["vacuum", "copy", "use", "table", "Do", "pragma"] {
            assert_eq!(parse_call(word), None, "{word}");
        }
    }

    #[rstest]
    #[case("count_people", true)]
    #[case("a-b", true)]
    #[case("Active users", false)]
    #[case("select", false)]
    #[case("vacuum", false)]
    #[case("", false)]
    #[case("--note", false)]
    #[case("/*x", false)]
    #[case("\"quoted", false)]
    #[case("name;", false)]
    fn is_callable_name_means_typing_it_calls_that_query(#[case] name: &str, #[case] want: bool) {
        assert_eq!(is_callable_name(name), want, "{name:?}");
    }

    #[rstest]
    #[case(r#""a"b "c""#, &[r#""a"b"#, r#""c""#])]
    #[case(r#""a" "b"c"#, &[r#""a""#, r#""b"c"#])]
    #[case(r#""x y"z w"#, &[r#""x"#, r#"y"z"#, "w"])]
    fn a_quote_followed_by_text_does_not_join_arguments(#[case] text: &str, #[case] want: &[&str]) {
        assert_eq!(split_args(text), args(want), "{text:?}");
    }

    #[test]
    fn a_huge_placeholder_is_text_and_the_hint_stays_short() {
        let template = "select $123456789, $99, $100";
        let signature = Signature::of(template);
        assert_eq!(signature.positional, 99);
        let hint = signature.hint();
        assert!(hint.len() < 80, "{hint}");
        assert!(hint.ends_with('…'), "{hint}");
        assert_eq!(Signature::of("select $123456789").positional, 0);
        let many = vec!["1".to_string(); 99];
        let sql = expand(template, &many).unwrap();
        assert_eq!(sql, "select $123456789, 1, $100");
    }

    #[test]
    fn parameters_are_what_a_call_would_fill() {
        assert_eq!(
            parameters("select $2, $1, $10 from t where x = $1"),
            vec!["$1", "$2", "$10"]
        );
        assert_eq!(parameters("select $*, $@"), vec!["$*", "$@"]);
        // Text, not parameters: a comment, a dollar-quoted body, a huge number.
        assert_eq!(
            parameters("select $1 -- $2\n, $$ $3 $$, $123456789, '$4'"),
            vec!["$1", "$4"]
        );
        assert!(parameters("select 1").is_empty());
    }

    #[test]
    fn two_paragraphs_are_not_one_call() {
        assert_eq!(parse_call("search x\n\nselect 2"), None);
        assert_eq!(parse_call("search x\n  \nmore"), None);
        assert_eq!(parse_call("search x\nmore").map(|c| c.0), Some("search"));
    }

    #[test]
    fn parse_call_reads_a_name_and_its_arguments() {
        assert_eq!(parse_call("name"), Some(("name", vec![])));
        assert_eq!(parse_call("name;"), Some(("name", vec![])));
        assert_eq!(parse_call("name 5;"), Some(("name", args(&["5"]))));
        assert_eq!(parse_call("  name  a "), Some(("name", args(&["a"]))));
        assert_eq!(
            parse_call(r#"is_applied "accounts_core" "001""#),
            Some(("is_applied", args(&[r#""accounts_core""#, r#""001""#])))
        );
        assert_eq!(parse_call(""), None);
        assert_eq!(parse_call("   "), None);
    }

    #[rstest]
    #[case(r#""a b""#, "a b")]
    #[case("'it''s'", "it's")]
    #[case(r#""a"#, r#""a"#)]
    #[case(r#"a"b""#, r#"a"b""#)]
    #[case(r#""a"b""#, r#""a"b""#)]
    #[case("plain", "plain")]
    #[case(r#""""#, "")]
    #[case(r#""a ""b"" c""#, r#"a "b" c"#)]
    #[case("\"", "\"")]
    fn arg_value_unquotes_one_whole_token(#[case] raw: &str, #[case] want: &str) {
        assert_eq!(arg_value(raw), want, "{raw:?}");
    }

    #[rstest]
    #[case("name", 2, None)]
    #[case("name", 4, None)]
    #[case("name ", 5, Some(0))]
    #[case("name arg", 5, Some(0))]
    #[case("name arg", 7, Some(0))]
    #[case("name arg", 8, Some(0))]
    #[case("name arg ", 9, Some(1))]
    #[case("name a  b", 7, Some(1))]
    #[case("name a b", 8, Some(1))]
    #[case(r#"name "a b" c"#, 9, Some(0))]
    #[case(r#"name "a b" c"#, 12, Some(1))]
    #[case(r#"name "a b" "#, 12, Some(1))]
    #[case("  name a", 1, None)]
    #[case("  name a", 8, Some(0))]
    fn arg_index_at_names_the_argument_under_the_caret(
        #[case] line: &str,
        #[case] at: usize,
        #[case] want: Option<usize>,
    ) {
        assert_eq!(arg_index_at(line, at), want, "{line:?} at {at}");
    }

    #[rstest]
    #[case("$1 $3", 3, false)]
    #[case("$10", 10, false)]
    #[case("$0", 0, false)]
    #[case("select 1 -- $1", 0, false)]
    #[case("select 1 /* $1 */", 0, false)]
    #[case("select $$ $1 $$", 0, false)]
    #[case("select $f$ $1 $f$", 0, false)]
    #[case("select '$1'", 1, false)]
    #[case("select \"$1\"", 1, false)]
    #[case("in ($*)", 0, true)]
    #[case("in ($@)", 0, true)]
    #[case("$1 $@", 1, true)]
    #[case("a$1abc", 1, false)]
    #[case("plain", 0, false)]
    fn signature_counts_parameters_the_lexer_says_are_code(
        #[case] template: &str,
        #[case] positional: usize,
        #[case] rest: bool,
    ) {
        assert_eq!(
            Signature::of(template),
            Signature { positional, rest },
            "{template:?}"
        );
    }

    #[test]
    fn hints_name_the_parameters() {
        assert_eq!(Signature::of("$1 $2").hint(), "<$1> <$2>");
        assert_eq!(Signature::of("$1 $@").hint(), "<$1> [more…]");
        assert_eq!(Signature::of("($*)").hint(), "[more…]");
        assert_eq!(Signature::of("select 1").hint(), "");
        assert!(!Signature::of("select 1").has_parameters());
        assert!(Signature::of("$*").has_parameters());
    }

    // Kept from the first implementation.
    #[rstest]
    #[case("SELECT * FROM users WHERE name = '$1' AND age = $2", &["John Doe", "30"], "SELECT * FROM users WHERE name = 'John Doe' AND age = 30")]
    #[case("SELECT * FROM users WHERE age IN ($*)", &["18", "21", "30"], "SELECT * FROM users WHERE age IN (18, 21, 30)")]
    #[case("SELECT * FROM users WHERE category IN ($@)", &["home user", "mobile user"], "SELECT * FROM users WHERE category IN ('home user', 'mobile user')")]
    #[case("SELECT * FROM users WHERE age = $1 AND category IN ($@)", &["30", "home user", "mobile user"], "SELECT * FROM users WHERE age = 30 AND category IN ('home user', 'mobile user')")]
    #[case("SELECT * FROM users", &[], "SELECT * FROM users")]
    #[case("SELECT * FROM $1", &["users"], "SELECT * FROM users")]
    #[case("SELECT * FROM users WHERE id IN ($*)", &["42"], "SELECT * FROM users WHERE id IN (42)")]
    #[case("SELECT * FROM users WHERE name IN ($@)", &["O'Brien"], "SELECT * FROM users WHERE name IN ('O''Brien')")]
    #[case("SELECT * FROM users WHERE id IN ($*)", &[], "SELECT * FROM users WHERE id IN ()")]
    #[case("SELECT $1 + $1", &["2"], "SELECT 2 + 2")]
    fn expand_keeps_the_documented_substitutions(
        #[case] template: &str,
        #[case] given: &[&str],
        #[case] want: &str,
    ) {
        assert_eq!(expand(template, &args(given)).as_deref(), Ok(want));
    }

    // The bugs the old regex substitution had.
    #[rstest]
    #[case("$1 $2", &["$2", "x"], "$2 x")]
    #[case("$1 $1", &["$1"], "$1 $1")]
    #[case("$1 and $2", &["$*", "$@"], "$* and $@")]
    #[case("'$1'", &["O'Brien"], "'O''Brien'")]
    #[case("'$1'", &[r#""accounts_core""#], "'accounts_core'")]
    #[case("'$1'", &["\"accounts_core\""], "'accounts_core'")]
    #[case("$@", &["'abc'"], "'abc'")]
    #[case("$1", &["5;"], "5;")]
    #[case("select pg_cancel_backend('$1')", &["123"], "select pg_cancel_backend('123')")]
    #[case("select pg_cancel_backend('$1')", &[r#""123""#], "select pg_cancel_backend('123')")]
    #[case("select pg_cancel_backend('$1')", &["'123'"], "select pg_cancel_backend('123')")]
    #[case("where name = $1", &["'John'"], "where name = 'John'")]
    #[case("where name = $1", &[r#""My Col""#], r#"where name = "My Col""#)]
    #[case("-- note with it's\nselect '$1'", &["a"], "-- note with it's\nselect 'a'")]
    #[case("select $$ $1 $$, $1", &["a"], "select $$ $1 $$, a")]
    #[case("select 1 -- $1\n, $1", &["a"], "select 1 -- $1\n, a")]
    #[case("$1$2", &["a", "b"], "ab")]
    #[case("select 'été', $1", &["é"], "select 'été', é")]
    fn expand_fixes_the_old_substitution(
        #[case] template: &str,
        #[case] given: &[&str],
        #[case] want: &str,
    ) {
        assert_eq!(expand(template, &args(given)).as_deref(), Ok(want));
    }

    #[rstest]
    // Plain SQL
    #[case("x $1", &["'a b'"], "x 'a b'")]
    #[case("x ($*)", &["1", "'a b'"], "x (1, 'a b')")]
    #[case("x ($@)", &["a", "b"], "x ('a', 'b')")]
    // Inside '…'
    #[case("x '$1'", &["a'b"], "x 'a''b'")]
    #[case("x '$*'", &["a", "'b'"], "x 'a, b'")]
    #[case("x '$@'", &["a", "b"], "x 'a, b'")]
    #[case(r"x E'$1'", &[r"a\b"], r"x E'a\\b'")]
    #[case(r"x '$1'", &[r"a\b"], r"x 'a\b'")]
    // Inside "…" and backticks
    #[case(r#"x "$1""#, &["a\"b"], r#"x "a""b""#)]
    #[case("x `$1`", &["a`b"], "x `a``b`")]
    #[case(r#"x "$*""#, &["a", "b"], r#"x "a, b""#)]
    fn expand_writes_a_parameter_for_the_quote_it_stands_in(
        #[case] template: &str,
        #[case] given: &[&str],
        #[case] want: &str,
    ) {
        assert_eq!(expand(template, &args(given)).as_deref(), Ok(want));
    }

    #[test]
    fn expand_counts_arguments() {
        assert_eq!(
            expand("$10 … $1", &args(&["x"])),
            Err(CallError::Missing {
                needed: 10,
                given: 1
            })
        );
        assert_eq!(
            expand("$3 … $@", &args(&["a", "b"])),
            Err(CallError::Missing {
                needed: 3,
                given: 2
            })
        );
        assert_eq!(
            expand("select 1", &args(&["a"])),
            Err(CallError::Extra {
                accepted: 0,
                given: 1
            })
        );
        assert_eq!(
            expand("select $1", &args(&["a", "b"])),
            Err(CallError::Extra {
                accepted: 1,
                given: 2
            })
        );
        assert_eq!(
            expand("select $1", &[]),
            Err(CallError::Missing {
                needed: 1,
                given: 0
            })
        );
        // `$*` and `$@` take any number, none included.
        assert_eq!(expand("in ($*)", &[]).as_deref(), Ok("in ()"));
        assert_eq!(expand("in ($@)", &[]).as_deref(), Ok("in ()"));
        // A parameter in a comment or a dollar body is no parameter.
        assert_eq!(
            expand("select 1 -- $1", &[]).as_deref(),
            Ok("select 1 -- $1")
        );
        assert_eq!(
            expand("select $$ $9 $$", &[]).as_deref(),
            Ok("select $$ $9 $$")
        );
        assert_eq!(expand("select $0", &[]).as_deref(), Ok("select $0"));
    }

    #[test]
    fn dollar_star_is_every_argument_and_dollar_at_the_rest() {
        let a = args(&["1", "2", "3"]);
        assert_eq!(expand("$1 ($*)", &a).as_deref(), Ok("1 (1, 2, 3)"));
        assert_eq!(expand("$1 ($@)", &a).as_deref(), Ok("1 ('2', '3')"));
        assert_eq!(expand("$2 ($@)", &a).as_deref(), Ok("2 ('3')"));
    }

    #[test]
    fn call_errors_read_the_same_everywhere() {
        let one = Signature::of("select pg_cancel_backend('$1')");
        let two = Signature::of("$1 $2");
        let none = Signature::of("select 1");
        assert_eq!(
            CallError::Missing {
                needed: 1,
                given: 0
            }
            .message("cancel_query", &one),
            "cancel_query needs 1 argument, got 0. Usage: cancel_query <$1>"
        );
        assert_eq!(
            CallError::Missing {
                needed: 2,
                given: 1
            }
            .message("is_django_migration_applied", &two),
            "is_django_migration_applied needs 2 arguments, got 1. Usage: is_django_migration_applied <$1> <$2>"
        );
        assert_eq!(
            CallError::Extra {
                accepted: 0,
                given: 1
            }
            .message("table_count", &none),
            "table_count takes no arguments, got 1."
        );
        assert_eq!(
            CallError::Extra {
                accepted: 2,
                given: 3
            }
            .message("is_django_migration_applied", &two),
            "is_django_migration_applied takes 2 arguments, got 3. Usage: is_django_migration_applied <$1> <$2>"
        );
    }

    #[test]
    fn a_block_is_calls_only() {
        let known = |name: &str| matches!(name, "a" | "b");
        let names = |text: &str| {
            parse_call_block(text, &known).map(|calls| {
                calls
                    .into_iter()
                    .map(|(n, _)| n.to_string())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(names("a 1\nb 2"), Some(vec!["a".into(), "b".into()]));
        assert_eq!(names("a 1\n\nb"), Some(vec!["a".into(), "b".into()]));
        assert_eq!(
            names("a 1\n-- then b\nb;"),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(names("-- only a comment"), None);
        assert_eq!(names("a 1\nselect 2"), None);
        assert_eq!(names("a 1\nunknown"), None);
        assert_eq!(names(""), None);
        let calls = parse_call_block("a \"x y\" 3", &known).unwrap();
        assert_eq!(calls[0].1, args(&[r#""x y""#, "3"]));
    }
}
