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

/// SQL words that can begin a line that continues a statement. A paragraph
/// that starts with one never calls a saved query when other text came before
/// it in the region (`select * from people` / blank / `order by id` is one
/// statement, even with a saved query named `order`); alone in its region the
/// name still calls it. Compared ASCII case-insensitively.
pub const CONTINUATION_WORDS: &[&str] = &[
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "ORDER",
    "GROUP",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "FOR",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "MINUS",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "NATURAL",
    "OUTER",
    "LATERAL",
    "STRAIGHT_JOIN",
    "ON",
    "USING",
    "WINDOW",
    "QUALIFY",
    "RETURNING",
    "OUTPUT",
    "OPTION",
    "SET",
    "VALUES",
    "FROM",
    "INTO",
    "AS",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "CASE",
    "IN",
    "IS",
    "LIKE",
    "ILIKE",
    "BETWEEN",
    "BY",
    "ASC",
    "DESC",
    "DISTINCT",
    "OVER",
    "WITHIN",
    "PARTITION",
    "SETTINGS",
    "FORMAT",
    "SAMPLE",
    "TABLESAMPLE",
    "PREWHERE",
    "FINAL",
    "GLOBAL",
    "ARRAY",
    "ANTI",
    "SEMI",
    "ASOF",
    "COLLATE",
    "ESCAPE",
    "CONFLICT",
    "NOTHING",
];

/// Whether `paragraph` (comments before it ignored) starts with one of
/// [`CONTINUATION_WORDS`]: where other text of the region came first, it is
/// the rest of that statement, never a call.
pub fn continues_sql(paragraph: &str) -> bool {
    let mut rest = paragraph;
    loop {
        rest = rest.trim_start();
        if rest.starts_with("--") {
            rest = rest.find('\n').map_or("", |n| &rest[n..]);
        } else if rest.starts_with("/*") {
            rest = rest.find("*/").map_or("", |n| &rest[n + 2..]);
        } else {
            break;
        }
    }
    let word = rest.split(char::is_whitespace).next().unwrap_or("");
    let word = word.strip_suffix(';').unwrap_or(word);
    CONTINUATION_WORDS
        .iter()
        .any(|w| w.eq_ignore_ascii_case(word))
}

/// Whether typing `name` alone calls exactly that saved query: reading it as
/// a call gives back `name` and no arguments. A name with a space (`Active
/// users`), a reserved word, one starting a comment or a quote, or ending in
/// `;` is not callable: it can only be inserted as its SQL.
///
/// The statement splitter must also see the name as one whole statement that
/// leaves no string, comment or dollar-quoted body open (`aaa;bbb`, `a'b`,
/// `a--b`, `a/*b`, `a$$b` are not callable, nor is a name with a backslash):
/// a name that the splitter cuts or that swallows the lines after it could
/// never be one line of a block of calls.
pub fn is_callable_name(name: &str) -> bool {
    use crate::sql_buffer::{SplitMode, ends_in_code, split_statement_spans_with};
    !name.is_empty()
        && !name.starts_with("--")
        && !name.starts_with("/*")
        && !name.starts_with(['"', '\''])
        && !name.contains('\\')
        && matches!(parse_call(name), Some((n, args)) if n == name && args.is_empty())
        && ends_in_code(name)
        && matches!(
            split_statement_spans_with(name, SplitMode::Semicolons).as_slice(),
            [span] if span.range == (0..name.len())
        )
}

/// Whether `word` is one of [`RESERVED_FIRST_WORDS`].
pub fn is_reserved(word: &str) -> bool {
    RESERVED_FIRST_WORDS
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case(word))
}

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

thread_local! {
    static TEMPLATES_LEXED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times this thread has lexed a saved query for its parameters
/// (every [`Signature::of`], [`parameters`] and [`expand`] does). For tests
/// that a view does not lex on every frame.
#[doc(hidden)]
pub fn templates_lexed() -> u64 {
    TEMPLATES_LEXED.with(std::cell::Cell::get)
}

/// The parameters of `template`, left to right, in one pass. A `$` in a
/// comment or a dollar-quoted body is text.
fn params(template: &str) -> Vec<Param> {
    TEMPLATES_LEXED.with(|n| n.set(n.get() + 1));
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
                // Read by arithmetic, saturating: a number of any length costs
                // its digits and nothing more (no string, no table, no loop
                // over its value). `$0` is text; a position nobody can fill
                // (`$99999999999999999999999`) asks for that many arguments
                // like any other and is refused as missing.
                let n = rest[..digits].iter().fold(0usize, |n, d| {
                    n.saturating_mul(10).saturating_add(usize::from(d - b'0'))
                });
                (digits, (n > 0).then_some(Kind::Positional(n)))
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
/// Blank lines and `--` comment lines are skipped, except that a line that
/// goes on with a statement after a blank line ends it (`None`).
pub fn parse_call_block<'a>(
    text: &'a str,
    known: &dyn Fn(&str) -> bool,
) -> Option<Vec<(&'a str, Vec<String>)>> {
    let mut calls = Vec::new();
    let mut blank = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            blank = true;
            continue;
        }
        if line.starts_with("--") {
            continue;
        }
        // After a call and a blank line, `order by id` goes on with a
        // statement: it is not a second call (see [`CONTINUATION_WORDS`]).
        if blank && !calls.is_empty() && continues_sql(line) {
            return None;
        }
        blank = false;
        let (name, args) = parse_call(line)?;
        if !known(name) {
            return None;
        }
        calls.push((name, args));
    }
    (!calls.is_empty()).then_some(calls)
}

/// The sentence both front ends give when [`glued_call`] (or the app's
/// splitting of a call into a statement of its own) refuses `name`.
pub fn glued_call_message(name: &str) -> String {
    format!(
        "{name} is a saved query: its call must be a statement of its own. Put ; between it and the rest. If {name} was meant as a column or an alias in this SQL, only remove the blank line before it."
    )
}

/// The one fail-closed check made over the exact text about to be sent to
/// the engine, for every way of sending it (run, run all, a selection,
/// explain, a rerun, the interactive CLI).
///
/// A saved query is called by a paragraph of its own: the name alone, after a
/// blank line. An engine that is sent that text as one statement does not see
/// two statements, it sees `delete from people returning id count_people`, a
/// `DELETE` with an alias. So: `text` is refused, with the name of the call
/// paragraph, when it falls in blank-line paragraphs of which one is entirely
/// calls (`known` names) and the whole is not a read-only statement for
/// `db_type` ([`crate::safety::check_read_only`]). That is all it asks; how
/// the front end would have split a read is a convenience and never what
/// stands between a write and the engine.
///
/// Comments of every kind and the final `;` are not text for this purpose.
/// Where comments cannot be told from text (see
/// [`crate::sql_buffer::without_comments`]) the raw text is judged instead,
/// and a paragraph that begins with a known name is a call. A false refusal
/// (a real alias after a blank line) is accepted: the message says how to
/// fix it. One text with no known name in it is never refused, and the cost
/// is linear in the text, with no size limit.
///
/// A text that is only calls is not asked here: it is expanded, not sent.
pub fn glued_call(
    text: &str,
    db_type: &crate::database::DatabaseType,
    known: &dyn Fn(&str) -> bool,
) -> Option<String> {
    use crate::database::DatabaseType as Db;
    use crate::sql_buffer::{CommentStyle, without_comments};
    let sql_family = !matches!(
        db_type,
        Db::MongoDB
            | Db::Elasticsearch
            | Db::WhiteDragon
            | Db::Redis
            | Db::InfluxDB
            | Db::S3
            | Db::DynamoDB
            | Db::CloudWatchLogs
    );
    let style = CommentStyle {
        hash: matches!(db_type, Db::MySQL | Db::ClickHouse),
        dash_needs_blank: matches!(db_type, Db::MySQL),
    };
    let stripped = match db_type {
        // `q'…'` strings and comments that do not nest
        Db::Oracle => crate::oracle_script::without_comments(text),
        _ if sql_family => without_comments(text, style),
        _ => Some(text.to_string()),
    };
    // `certain`: the comments are gone and a call is a paragraph that is one.
    let certain = stripped.is_some();
    let body = stripped.as_deref().unwrap_or(text);
    let body = body.trim_end();
    let body = body.strip_suffix(';').unwrap_or(body).trim();

    // Paragraphs: the text between lines that hold nothing but whitespace. A
    // line ends at any of the breaks an engine or an editor may take for one
    // (`\r` alone, `\r\n`, form feed, NEL, U+2028…): reading more breaks than
    // the engine does only cuts more paragraphs, which only refuses more.
    let breaks = |c: char| {
        matches!(
            c,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    };
    let mut paragraphs: Vec<&str> = Vec::new();
    let (mut from, mut at) = (0usize, 0usize);
    loop {
        let end = body[at..].find(breaks).map_or(body.len(), |n| at + n);
        let mut next = end;
        if let Some(c) = body[end..].chars().next() {
            next += c.len_utf8();
            if c == '\r' && body[next..].starts_with('\n') {
                next += 1;
            }
        }
        if body[at..end].trim().is_empty() {
            paragraphs.push(body[from..at].trim());
            from = next;
        }
        if end >= body.len() {
            break;
        }
        at = next;
    }
    paragraphs.push(body[from..].trim());
    paragraphs.retain(|p| !p.is_empty());
    if paragraphs.len() < 2 {
        return None;
    }

    let call_name = |at: usize, paragraph: &str| -> Option<String> {
        // Text came before: a paragraph that goes on with a statement is
        // that statement, not a call.
        if at > 0 && continues_sql(paragraph) {
            return None;
        }
        if certain {
            parse_call_block(paragraph, known).map(|calls| calls[0].0.to_string())
        } else {
            let first = paragraph.split_whitespace().next()?;
            let first = first.split(';').next().unwrap_or(first);
            known(first).then(|| first.to_string())
        }
    };
    let names: Vec<Option<String>> = paragraphs
        .iter()
        .enumerate()
        .map(|(at, p)| call_name(at, p))
        .collect();
    let first_call = match names.iter().flatten().next() {
        Some(name) => name.clone(),
        None if certain => return None,
        // Comments that cannot be told from text: a call may stand at the
        // start of any line, or right after a `*/` on it.
        None => uncertain_call(body, known, breaks)?,
    };
    if names.iter().all(Option::is_some) {
        return None;
    }
    crate::safety::check_read_only(body, db_type)
        .is_err()
        .then_some(first_call)
}

/// A known name that starts the first line of `body`, or a line after its
/// first blank one, or follows a `*/` on such a line: where the text has a
/// comment that cannot be read, any of those may be a call whatever the
/// comment is. A continuation word after a blank line is the statement's own.
fn uncertain_call(
    body: &str,
    known: &dyn Fn(&str) -> bool,
    breaks: impl Fn(char) -> bool,
) -> Option<String> {
    let mut blank_seen = false;
    for (n, line) in body.split(breaks).enumerate() {
        if line.trim().is_empty() {
            blank_seen = true;
            continue;
        }
        if n > 0 && !blank_seen {
            continue;
        }
        let starts = std::iter::once(0).chain(line.match_indices("*/").map(|(i, _)| i + 2));
        for start in starts {
            let rest = line[start..].trim_start();
            let word = rest.split_whitespace().next().unwrap_or("");
            let word = word.split(';').next().unwrap_or(word);
            if !word.is_empty() && known(word) && !(blank_seen && continues_sql(word)) {
                return Some(word.to_string());
            }
        }
    }
    None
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
    #[case("aaa;bbb", false)]
    #[case(";", false)]
    #[case("a'b", false)]
    #[case("a\"b", false)]
    #[case("a`b", false)]
    #[case("a--b", false)]
    #[case("a/*b", false)]
    #[case("a$$b", false)]
    #[case("a$t$b", false)]
    #[case("a\\b", false)]
    #[case("a\nb", false)]
    #[case("a\rb;", false)]
    #[case("a#b", true)]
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

    /// v0.40.0 filled any `$N`; only what is shown is bounded.
    #[test]
    fn placeholders_above_99_are_filled_and_only_the_hint_is_bounded() {
        let template = "select $1, $99, $100, $250";
        let signature = Signature::of(template);
        assert_eq!(signature.positional, 250);
        let hint = signature.hint();
        assert!(hint.len() < 80, "{hint}");
        assert!(hint.ends_with('…'), "{hint}");
        let many: Vec<String> = (1..=250).map(|n| n.to_string()).collect();
        assert_eq!(expand(template, &many).unwrap(), "select 1, 99, 100, 250");
        assert_eq!(expand("select $100", &many[..100]).unwrap(), "select 100");
    }

    /// A position that is not filled behaves like a missing `$5`: an error,
    /// never SQL with the `$N` left in it.
    #[test]
    fn an_unfilled_position_is_a_missing_argument_however_large() {
        let few = vec!["x".to_string(); 99];
        assert_eq!(
            expand("select $1, $100", &few),
            Err(CallError::Missing {
                needed: 100,
                given: 99
            })
        );
        let digits = "9".repeat(2_000_000);
        let template = format!("select ${digits}");
        assert_eq!(Signature::of(&template).positional, usize::MAX);
        assert!(matches!(
            expand(&template, &few),
            Err(CallError::Missing { given: 99, .. })
        ));
        assert_eq!(
            Signature::of(&template).hint().len(),
            "<$1> <$2> <$3> <$4> <$5> <$6> <$7> <$8> …".len()
        );
        // `$0` and a run of zeros are text.
        assert_eq!(Signature::of("select $0, $0000").positional, 0);
        assert_eq!(expand("select $0", &[]).unwrap(), "select $0");
    }

    #[test]
    fn parameters_are_what_a_call_would_fill() {
        assert_eq!(
            parameters("select $2, $1, $10 from t where x = $1"),
            vec!["$1", "$2", "$10"]
        );
        assert_eq!(parameters("select $*, $@"), vec!["$*", "$@"]);
        // Text, not parameters: a comment, a dollar-quoted body, `$0`.
        assert_eq!(
            parameters("select $1 -- $2\n, $$ $3 $$, $0, '$4'"),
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

    // -- glued_call: the one write check over the text about to be sent ------

    fn glued(text: &str, db: &crate::database::DatabaseType) -> Option<String> {
        glued_call(text, db, &|name| name == "count_people" || name == "aaa")
    }

    fn engines() -> Vec<crate::database::DatabaseType> {
        use crate::database::DatabaseType as Db;
        vec![
            Db::PostgreSQL,
            Db::SQLite,
            Db::MySQL,
            Db::ClickHouse,
            Db::SqlServer,
            Db::Redshift,
            Db::LibSql,
            Db::DuckDB,
            Db::Oracle,
        ]
    }

    /// Everything Astra found, and the same with other spellings. Each is a
    /// write with a call paragraph after a blank line: one statement for the
    /// engine (`returning id count_people`), refused for every engine.
    #[rstest]
    #[case("delete from people returning id\n\ncount_people")]
    #[case("delete from people returning id\n\n/* note */\n\ncount_people")]
    #[case("delete from people returning id\n\n/*! note */\n\ncount_people")]
    #[case("delete from people returning id\n\n/*M! note */\n\ncount_people")]
    #[case("delete from people returning id\n\ncount_people; -- note")]
    #[case("delete from people returning id\n\ncount_people;")]
    #[case("-- a\ndelete from people returning id -- b\n\n-- c\ncount_people -- d")]
    #[case("delete from people returning id\r\n\r\ncount_people")]
    #[case("delete from people returning id\r\rcount_people")]
    #[case("delete from people returning id\r \rcount_people")]
    #[case("delete from people returning id\u{b}\u{b}count_people")]
    #[case("delete from people returning id\u{c}\u{c}count_people")]
    #[case("delete from people returning id\u{85}\u{85}count_people")]
    #[case("delete from people returning id\u{2028}\u{2028}count_people")]
    #[case("explain analyze delete from people returning id\n\ncount_people")]
    #[case("select 1 /*!50000 , 2 */ from t; delete from people\n\ncount_people")]
    #[case("delete from people where a = '-- '\n\ncount_people")]
    #[case("delete from people where a = '\n\ncount_people\n\n'")]
    #[case("do $$ begin delete from people; end $$\n\ncount_people")]
    #[case("delete from people returning id\n\ncount_people 5")]
    #[case("delete from people returning id\n\ncount_people -- why\n\ncount_people")]
    #[case("delete from people where a = 1 /*\n\n*/ returning id\n\ncount_people")]
    #[case("delete from people returning id\n\r\ncount_people")]
    #[case("delete from people returning id\n\t \ncount_people")]
    #[case("delete from people returning id\n\u{a0}\ncount_people")]
    #[case("delete from people returning id\n\u{2003}\n\n\ncount_people")]
    #[case("DELETE FROM people RETURNING id\n\ncount_people")]
    #[case("count_people\n\ndelete from people")]
    #[case("update people set a = 1\n\ncount_people")]
    #[case("insert into t values (1)\n\ncount_people")]
    #[case("with d as (delete from people returning id) select * from d\n\ncount_people")]
    #[case("create table t2 as select 1\n\ncount_people")]
    #[case("drop table people\n\ncount_people\n\naaa")]
    #[case("delete from people\n\n/* a /* nested */ */\n\ncount_people")]
    #[case("delete from people\n\n/* open\n\ncount_people")]
    #[case("delete from people where a = 'x\n\ncount_people")]
    #[case("delete from people -- it's\n\ncount_people")]
    #[case("delete from people where a = '\\'\n\ncount_people")]
    #[case("delete from people /* \n\n */\n\ncount_people")]
    fn a_write_next_to_a_call_paragraph_is_refused(#[case] text: &str) {
        for db in engines() {
            assert!(glued(text, &db).is_some(), "{db:?}: {text:?}");
        }
    }

    /// Every write, separated from a call paragraph in every way tried, with
    /// the call and the whole text decorated every way tried, on every SQL
    /// engine: always refused.
    #[test]
    fn no_spelling_of_a_write_next_to_a_call_gets_through() {
        let writes = [
            "delete from people returning id",
            "DELETE FROM people RETURNING id",
            "update people set a = 1",
            "insert into people values (1)",
            "drop table people",
            "truncate people",
            "create table x as select 1",
            "with d as (delete from people returning id) select * from d",
            "delete from people where name = 'it''s -- not a comment'",
            "delete from people where a = $$ ; -- $$",
        ];
        let separators = [
            "\n\n",
            "\r\n\r\n",
            "\n \n",
            "\n\t\n",
            "\r\r",
            "\n\n\n",
            "\n/* c */\n\n",
            "\n\n-- c\n",
            "\n\u{a0}\n",
            " \n\n ",
            "\n\u{3000}\n",
            "\n\u{2029}",
            // a comment that cannot be read, directly above the call
            "\n\n/*! note */\n",
            "\n\n/* count remaining in C:\\tmp */\n",
            // …and on the same line before it
            "\n\n/*! note */ ",
            "\n\n/* count remaining in C:\\tmp */ ",
            "\n\n/* a\n b C:\\ */ ",
        ];
        let calls = [
            "count_people",
            "count_people;",
            "count_people -- note",
            "/* n */ count_people",
            "count_people /* n */",
            "count_people 1 'a b'",
            "count_people\n\naaa",
            "aaa\n-- between\ncount_people",
            // …and after it
            "count_people /*! note */",
            "count_people /* count remaining in C:\\tmp */",
        ];
        let heads = ["", "-- lead\n", "/* lead */ ", "\n\n  "];
        let tails = ["", ";", "; -- note", " -- note", "\n", "\n\n"];
        for db in engines() {
            for write in writes {
                for separator in separators {
                    for call in calls {
                        for head in heads {
                            for tail in tails {
                                let text = format!("{head}{write}{separator}{call}{tail}");
                                assert!(glued(&text, &db).is_some(), "{db:?}: {text:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_write_followed_by_a_huge_blank_line_is_still_refused() {
        // 262,144 spaces: past the size the paragraph judging used to read.
        for n in [0, 262_143, 262_144, 262_145, 4_000_000] {
            let text = format!(
                "delete from people returning id\n{}\ncount_people",
                " ".repeat(n)
            );
            assert_eq!(
                glued(&text, &crate::database::DatabaseType::PostgreSQL).as_deref(),
                Some("count_people"),
                "{n} spaces"
            );
        }
    }

    /// `#` is a comment for MySQL and ClickHouse only, and `--` needs a blank
    /// after it in MySQL.
    #[test]
    fn comments_are_read_the_way_of_the_engine() {
        use crate::database::DatabaseType as Db;
        let hash = "delete from people # note\n\ncount_people";
        let hash_para = "delete from people\n\n# note\n\ncount_people";
        for db in [Db::MySQL, Db::ClickHouse, Db::PostgreSQL, Db::SQLite] {
            assert!(glued(hash, &db).is_some(), "{db:?}");
            assert!(glued(hash_para, &db).is_some(), "{db:?}");
        }
        // The read next to a call still passes where the comment is real.
        assert_eq!(glued("select 1 # note\n\ncount_people", &Db::MySQL), None);
        assert_eq!(
            glued("select 1 -- note\n\ncount_people", &Db::PostgreSQL),
            None
        );
        // MySQL: `--x` is not a comment, so the write behind it is read.
        assert!(
            glued(
                "select 1 --x\n delete from people\n\ncount_people",
                &Db::MySQL
            )
            .is_some()
        );
    }

    /// What is allowed: a read next to a call, one paragraph, only calls, no
    /// known name, a name the check does not know.
    #[rstest]
    #[case("select 1\n\ncount_people")]
    #[case("select 1 -- note\n\n-- more\ncount_people;")]
    #[case("count_people")]
    #[case("delete from people")]
    #[case("delete from people\n\nreturning id")]
    #[case("count_people\n\naaa")]
    #[case("count_people\n\n-- note\n\naaa; -- last")]
    #[case("delete from people returning id\n\nother_name")]
    #[case("")]
    #[case("   \n\n  ")]
    fn reads_single_paragraphs_and_calls_alone_are_not_refused(#[case] text: &str) {
        for db in engines() {
            assert_eq!(glued(text, &db), None, "{db:?}: {text:?}");
        }
    }

    #[test]
    fn nothing_is_asked_when_no_saved_query_is_known() {
        let none = |_: &str| false;
        let text = "delete from people returning id\n\ncount_people";
        assert_eq!(
            glued_call(text, &crate::database::DatabaseType::PostgreSQL, &none),
            None
        );
    }

    #[test]
    fn the_engines_without_sql_are_judged_by_their_own_classifier() {
        use crate::database::DatabaseType as Db;
        assert!(glued("set k v\n\ncount_people", &Db::Redis).is_some());
        assert_eq!(glued("get k\n\ncount_people", &Db::Redis), None);
    }

    /// Where the comments cannot be told from text, the raw text is judged and
    /// a paragraph starting with a known name is a call.
    #[test]
    fn when_comments_cannot_be_read_the_raw_text_is_judged() {
        let db = crate::database::DatabaseType::PostgreSQL;
        assert!(
            glued(
                "delete from people where a = 'x\\'\n\ncount_people -- why",
                &db
            )
            .is_some()
        );
        assert!(glued("delete from people /* unterminated\n\ncount_people", &db).is_some());
    }

    /// Comments that cannot be read (`/*!`, a backslash) are judged as raw
    /// text: a call at the start of ANY line after the first blank one, or
    /// right after a `*/`, is a call.
    #[rstest]
    #[case("delete from people returning id\n\n/*! note */\ncount_people")]
    #[case("delete from people returning id\n\n/* count remaining in C:\\tmp */\ncount_people")]
    #[case("delete from people returning id\n\n/*! note */ count_people")]
    #[case("delete from people returning id\n\n/* count remaining in C:\\tmp */ count_people")]
    #[case("delete from people returning id\n\n/* a */ /*! b */ count_people")]
    #[case("delete from people returning id\n\n/*! note */\ncount_people /*! after */")]
    #[case("delete from people returning id\n\nselect 1\n/*! n */\ncount_people")]
    fn an_unreadable_comment_next_to_a_call_does_not_hide_it(#[case] text: &str) {
        for db in engines() {
            assert_eq!(glued(text, &db).as_deref(), Some("count_people"), "{db:?}");
        }
    }

    #[test]
    fn an_unreadable_comment_changes_nothing_for_a_read_or_a_text_of_calls() {
        let db = crate::database::DatabaseType::PostgreSQL;
        for text in [
            "select 1\n\n/*! note */\ncount_people",
            "count_people 'C:\\tmp'\n\ncount_people 'x'",
            "delete from people\n\n/*! note */\nwhere id = 1",
        ] {
            assert_eq!(glued(text, &db), None, "{text:?}");
        }
    }

    fn glued_with(text: &str, names: &[&str]) -> Option<String> {
        glued_call(text, &crate::database::DatabaseType::PostgreSQL, &|n| {
            names.contains(&n)
        })
    }

    /// A saved query named like a clause is a call only at the start of its
    /// region; after other text it is the rest of the statement.
    #[rstest]
    #[case("order", "select * from people\n\norder by id")]
    #[case("order", "select * from people\n\n-- sorted\norder by id")]
    #[case("where", "delete from t\n\nwhere id = 1")]
    #[case("limit", "select * from t\n\nlimit 5")]
    #[case("group", "select a, count(*) from t\n\ngroup by a")]
    #[case("returning", "delete from t where a = 1\n\nreturning id")]
    #[case("on", "select * from a join b\n\non a.id = b.id")]
    #[case("settings", "select 1 from t\n\nsettings max_threads = 1")]
    fn a_clause_after_other_text_is_never_a_call(#[case] name: &str, #[case] text: &str) {
        assert_eq!(glued_with(text, &[name]), None, "{text:?}");
        // uppercase too
        assert_eq!(
            glued_with(&text.to_uppercase(), &[&name.to_uppercase()]),
            None
        );
        // the clause first in its region is a call, as in v0.40.0
        assert!(parse_call_block(&format!("{name} 1 2"), &|n| n == name).is_some());
        // and a call of another name next to the write is still refused
        let write = format!("delete from t\n\n{name} 1\n\ncount_people");
        assert_eq!(
            glued_with(&write, &[name, "count_people"]).as_deref(),
            Some("count_people")
        );
    }

    #[test]
    fn after_a_call_a_clause_is_not_a_second_call() {
        let known = |n: &str| n == "order" || n == "count_people";
        assert!(parse_call_block("order 1 2", &known).is_some());
        assert!(parse_call_block("count_people\n\norder 1 2", &known).is_none());
        assert!(parse_call_block("count_people\norder 1 2", &known).is_some());
    }

    #[test]
    fn continues_sql_reads_the_first_word_after_comments() {
        for yes in [
            "order by id",
            "ORDER BY id",
            "-- x\norder by id",
            "/* x */ where a",
            "limit;",
            "\n  and a = 1",
        ] {
            assert!(continues_sql(yes), "{yes:?}");
        }
        for no in [
            "count_people",
            "orders",
            "ordering 1",
            "",
            "-- only",
            "select 1",
        ] {
            assert!(!continues_sql(no), "{no:?}");
        }
        for word in CONTINUATION_WORDS {
            assert!(continues_sql(&format!("{word} x")), "{word}");
        }
    }
}
