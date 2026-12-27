//! SQL input buffer analysis.
//!
//! Two consumers share the same lexer:
//! - [`is_buffer_complete`] tells the REPL's validator whether Enter should
//!   submit the buffer or insert a newline (unterminated strings /
//!   dollar-quotes / block comments keep the buffer open);
//! - [`split_statements`] splits a buffer into individual statements on
//!   top-level semicolons so multi-statement input (pasted scripts, `\i`
//!   files) executes statement-by-statement instead of failing in the
//!   driver's prepared-statement path.
//!
//! The lexer understands single-quoted strings (with `''` escapes; and, for
//! PostgreSQL `E'…'` escape strings, backslash escapes), quoted
//! identifiers (with `""` escapes), MySQL/ClickHouse backtick identifiers,
//! `--` line comments, nested `/* */` block comments, and PostgreSQL
//! dollar-quoted blocks (`$tag$ … $tag$`).
//!
//! [`split_statement_spans`] exposes the same split as byte ranges so editors
//! (the desktop GUI) can map a caret position to the statement under it.

use sqlparser::ast::{Query, SetExpr, Statement, Visit, Visitor};
use sqlparser::dialect::{
    ClickHouseDialect, Dialect, GenericDialect, MySqlDialect, OracleDialect, PostgreSqlDialect,
    SQLiteDialect,
};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Token;
use std::ops::ControlFlow;

#[derive(Debug, Clone, PartialEq)]
enum LexState {
    Normal,
    SingleQuote,
    /// A PostgreSQL escape string, `E'…'`: a backslash escapes the next
    /// character (so `\'` does not close it).
    EscapeQuote,
    DoubleQuote,
    Backtick,
    LineComment,
    BlockComment(u32),
    DollarQuote(String),
}

/// Whether the `'` at byte `quote` opens an `E'…'` escape string: preceded
/// by `e`/`E` that starts a token (not the end of an identifier like `somE`).
fn opens_escape_string(input: &str, quote: usize) -> bool {
    let mut before = input[..quote].chars().rev();
    matches!(before.next(), Some('e' | 'E'))
        && !before
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// What the lexer reports besides the final state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanEvent {
    /// A top-level `;`.
    Semicolon,
    /// A character read in plain SQL (outside strings, quoted identifiers,
    /// comments and dollar-quoted bodies). A quote or comment opener counts:
    /// the line it is on is not blank.
    Code(char),
    /// A line ends outside any string or block comment (the `\n` that closes
    /// a `--` comment included).
    Newline,
    /// A MySQL/MariaDB executable comment opens: `/*!…*/`, `/*M!…*/`.
    ExecutableComment,
    /// A character read while inside something other than plain SQL, and
    /// what it is inside of (a closing quote counts as inside).
    Inside(Region),
}

/// What a byte of SQL text belongs to ([`byte_regions`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    /// Plain SQL (an opening quote or comment marker included).
    Code,
    /// A `'…'` string.
    String,
    /// A PostgreSQL `E'…'` string (a backslash escapes).
    EscapeString,
    /// A `"…"` identifier.
    DoubleQuoted,
    /// A backtick identifier.
    Backtick,
    /// A `--` or `/* */` comment.
    Comment,
    /// The body of a `$$…$$` or `$tag$…$tag$` string.
    DollarBody,
}

impl LexState {
    fn region(&self) -> Region {
        match self {
            LexState::Normal => Region::Code,
            LexState::SingleQuote => Region::String,
            LexState::EscapeQuote => Region::EscapeString,
            LexState::DoubleQuote => Region::DoubleQuoted,
            LexState::Backtick => Region::Backtick,
            LexState::LineComment | LexState::BlockComment(_) => Region::Comment,
            LexState::DollarQuote(_) => Region::DollarBody,
        }
    }
}

/// The [`Region`] of every byte of `input` (one entry per byte), from the
/// same state machine that splits statements.
pub fn byte_regions(input: &str) -> Vec<Region> {
    let mut regions = vec![Region::Code; input.len()];
    let mut set = vec![false; input.len()];
    scan_events(input, |at, event| {
        let region = match event {
            ScanEvent::Inside(region) => region,
            ScanEvent::Code(_) | ScanEvent::Newline | ScanEvent::Semicolon => Region::Code,
            ScanEvent::ExecutableComment => return,
        };
        if let Some(c) = input[at..].chars().next() {
            for i in at..at + c.len_utf8() {
                regions[i] = region;
                set[i] = true;
            }
        }
    });
    // A byte the lexer read ahead (the second quote of `''`, the escaped
    // character after a backslash) belongs with the byte before it.
    for i in 1..regions.len() {
        if !set[i] && regions[i - 1] != Region::Code {
            regions[i] = regions[i - 1];
        }
    }
    regions
}

/// Scan `input`, invoking `on_statement_sep` with the byte index of every
/// top-level `;`. Returns the lexer state at end of input.
fn scan(input: &str, mut on_statement_sep: impl FnMut(usize)) -> LexState {
    scan_events(input, |at, event| {
        if event == ScanEvent::Semicolon {
            on_statement_sep(at);
        }
    })
}

/// [`scan`] with every [`ScanEvent`] and the byte index it happened at.
fn scan_events(input: &str, mut on: impl FnMut(usize, ScanEvent)) -> LexState {
    let mut state = LexState::Normal;
    let mut chars = input.char_indices().peekable();

    while let Some((i, c)) = chars.next() {
        if state == LexState::Normal {
            match c {
                '\n' => on(i, ScanEvent::Newline),
                ';' => on(i, ScanEvent::Semicolon),
                _ => on(i, ScanEvent::Code(c)),
            }
        } else {
            on(i, ScanEvent::Inside(state.region()));
        }
        match &state {
            LexState::Normal => match c {
                '\'' => {
                    state = if opens_escape_string(input, i) {
                        LexState::EscapeQuote
                    } else {
                        LexState::SingleQuote
                    }
                }
                '"' => state = LexState::DoubleQuote,
                '`' => state = LexState::Backtick,
                '-' if matches!(chars.peek(), Some((_, '-'))) => {
                    chars.next();
                    state = LexState::LineComment;
                }
                '/' if matches!(chars.peek(), Some((_, '*'))) => {
                    chars.next();
                    let mut look = chars.clone();
                    if matches!(
                        (look.next(), look.next()),
                        (Some((_, '!')), _) | (Some((_, 'M')), Some((_, '!')))
                    ) {
                        on(i, ScanEvent::ExecutableComment);
                    }
                    state = LexState::BlockComment(1);
                }
                '$' => {
                    // Dollar quote opener: $tag$ where tag is empty or
                    // [A-Za-z_][A-Za-z0-9_]*. Anything else ($1 params,
                    // bare $) is left alone.
                    let look = chars.clone();
                    let mut tag = String::new();
                    let mut opened = false;
                    for (_, lc) in look {
                        if lc == '$' {
                            opened = true;
                            break;
                        }
                        let valid = if tag.is_empty() {
                            lc.is_ascii_alphabetic() || lc == '_'
                        } else {
                            lc.is_ascii_alphanumeric() || lc == '_'
                        };
                        if !valid {
                            break;
                        }
                        tag.push(lc);
                    }
                    if opened {
                        // Consume the tag and the closing '$' of the opener
                        for _ in 0..=tag.chars().count() {
                            if let Some((at, _)) = chars.next() {
                                on(at, ScanEvent::Inside(Region::DollarBody));
                            }
                        }
                        state = LexState::DollarQuote(tag);
                    }
                }
                _ => {}
            },
            LexState::SingleQuote => {
                if c == '\'' {
                    if matches!(chars.peek(), Some((_, '\''))) {
                        chars.next(); // '' escape — stay in the string
                    } else {
                        state = LexState::Normal;
                    }
                }
            }
            LexState::EscapeQuote => match c {
                '\\' => {
                    chars.next(); // the escaped character, a quote included
                }
                '\'' => {
                    if matches!(chars.peek(), Some((_, '\''))) {
                        chars.next(); // '' escape — stay in the string
                    } else {
                        state = LexState::Normal;
                    }
                }
                _ => {}
            },
            LexState::DoubleQuote => {
                if c == '"' {
                    if matches!(chars.peek(), Some((_, '"'))) {
                        chars.next(); // "" escape — stay in the identifier
                    } else {
                        state = LexState::Normal;
                    }
                }
            }
            LexState::Backtick => {
                if c == '`' {
                    if matches!(chars.peek(), Some((_, '`'))) {
                        chars.next(); // `` escape — stay in the identifier
                    } else {
                        state = LexState::Normal;
                    }
                }
            }
            LexState::LineComment => {
                if c == '\n' {
                    on(i, ScanEvent::Newline);
                    state = LexState::Normal;
                }
            }
            LexState::BlockComment(depth) => {
                let depth = *depth;
                if c == '*' && matches!(chars.peek(), Some((_, '/'))) {
                    chars.next();
                    state = if depth <= 1 {
                        LexState::Normal
                    } else {
                        LexState::BlockComment(depth - 1)
                    };
                } else if c == '/' && matches!(chars.peek(), Some((_, '*'))) {
                    chars.next();
                    state = LexState::BlockComment(depth + 1);
                }
            }
            LexState::DollarQuote(tag) => {
                if c == '$' {
                    let closer_matches = {
                        let mut look = chars.clone();
                        let tag_matches = tag
                            .chars()
                            .all(|tc| matches!(look.next(), Some((_, lc)) if lc == tc));
                        tag_matches && matches!(look.next(), Some((_, '$')))
                    };
                    if closer_matches {
                        for _ in 0..=tag.chars().count() {
                            chars.next();
                        }
                        state = LexState::Normal;
                    }
                }
            }
        }
    }

    state
}

/// Whether the buffer is safe to submit: backslash commands, AI input, and
/// empty lines always are; SQL is complete unless a string, identifier,
/// dollar-quote, or block comment is left open.
pub fn is_buffer_complete(buffer: &str) -> bool {
    let trimmed = buffer.trim();
    if trimmed.is_empty() || trimmed.starts_with('\\') || trimmed.starts_with("??") {
        return true;
    }
    matches!(
        scan(buffer, |_| {}),
        // A line comment is terminated by end-of-input just as well as by \n
        LexState::Normal | LexState::LineComment
    )
}

/// True if `segment` contains anything besides whitespace and comments.
///
/// `executable_comments`: whether a MySQL/MariaDB executable comment
/// (`/*!50000 START TRANSACTION */`, `/*M! … */`) counts as content. On MySQL
/// the server runs its body, so a segment holding only one is a statement
/// (dropping it would silently lose a `START TRANSACTION` or a `SET`); on
/// every other engine it is an ordinary comment and a segment of only that is
/// skipped as before. The splitter cannot see the engine, so each caller says.
fn has_sql_content(segment: &str, executable_comments: bool) -> bool {
    let mut content = false;
    let mut state = LexState::Normal;
    let mut chars = segment.chars().peekable();
    while let Some(c) = chars.next() {
        match &state {
            LexState::Normal => match c {
                '-' if matches!(chars.peek(), Some('-')) => {
                    chars.next();
                    state = LexState::LineComment;
                }
                '/' if matches!(chars.peek(), Some('*')) => {
                    chars.next();
                    if executable_comments {
                        let mut ahead = chars.clone();
                        let first = ahead.next();
                        if first == Some('!') || (first == Some('M') && ahead.next() == Some('!')) {
                            content = true;
                            break;
                        }
                    }
                    state = LexState::BlockComment(1);
                }
                c if c.is_whitespace() => {}
                _ => {
                    content = true;
                    break;
                }
            },
            LexState::LineComment => {
                if c == '\n' {
                    state = LexState::Normal;
                }
            }
            LexState::BlockComment(depth) => {
                let depth = *depth;
                if c == '*' && matches!(chars.peek(), Some('/')) {
                    chars.next();
                    state = if depth <= 1 {
                        LexState::Normal
                    } else {
                        LexState::BlockComment(depth - 1)
                    };
                } else if c == '/' && matches!(chars.peek(), Some('*')) {
                    chars.next();
                    state = LexState::BlockComment(depth + 1);
                }
            }
            // Strings only appear after real content set `content = true`
            _ => break,
        }
    }
    content
}

/// Split a buffer into statements on top-level semicolons. Trailing
/// semicolons are dropped; whitespace/comment-only segments are skipped.
/// A buffer with no top-level `;` comes back as a single statement.
pub fn split_statements(buffer: &str) -> Vec<String> {
    split_statements_for(buffer, true)
}

/// [`split_statements`] for an engine that does (`true`) or does not
/// (`false`) run MySQL executable comments; see [`runs_executable_comments`].
pub fn split_statements_for(buffer: &str, executable_comments: bool) -> Vec<String> {
    split_statement_spans_for(buffer, executable_comments)
        .into_iter()
        .map(|span| buffer[span].to_string())
        .collect()
}

/// Whether the engine runs `/*!…*/` and `/*M!…*/` comments as SQL: MySQL and
/// MariaDB do (one `DatabaseType`), nothing else does. An unknown engine
/// (`None`) is treated as MySQL, the safe side: a comment-only statement sent
/// to another engine is a harmless no-op, a dropped `START TRANSACTION` is not.
pub fn runs_executable_comments(database_type: Option<&crate::database::DatabaseType>) -> bool {
    matches!(
        database_type,
        None | Some(crate::database::DatabaseType::MySQL)
    )
}

/// The statements of a script for a SQL engine: Oracle has its own ends
/// ([`crate::oracle_script`]), every other one splits on top-level `;`.
pub fn split_script_for(
    buffer: &str,
    database_type: Option<&crate::database::DatabaseType>,
) -> Vec<String> {
    if database_type == Some(&crate::database::DatabaseType::Oracle) {
        return crate::oracle_script::split_script(buffer);
    }
    split_statements_for(buffer, runs_executable_comments(database_type))
}

/// Byte ranges of the statements [`split_statements`] would return, in
/// order. Each range is trimmed of surrounding whitespace and excludes the
/// terminating `;`, so `&buffer[range]` equals the matching
/// `split_statements` entry.
pub fn split_statement_spans(buffer: &str) -> Vec<std::ops::Range<usize>> {
    split_statement_spans_for(buffer, true)
}

/// [`split_statement_spans`] for an engine that does or does not run MySQL
/// executable comments ([`runs_executable_comments`]).
pub fn split_statement_spans_for(
    buffer: &str,
    executable_comments: bool,
) -> Vec<std::ops::Range<usize>> {
    fn trimmed(buffer: &str, start: usize, end: usize) -> std::ops::Range<usize> {
        let segment = &buffer[start..end];
        let leading = segment.len() - segment.trim_start().len();
        let trailing = segment.len() - segment.trim_end().len();
        (start + leading)..(end - trailing)
    }

    let mut spans = Vec::new();
    let mut start = 0usize;

    scan(buffer, |sep_idx| {
        if has_sql_content(&buffer[start..sep_idx], executable_comments) {
            spans.push(trimmed(buffer, start, sep_idx));
        }
        start = sep_idx + 1; // ';' is one byte
    });

    if has_sql_content(&buffer[start..], executable_comments) {
        spans.push(trimmed(buffer, start, buffer.len()));
    }

    spans
}

// ---------------------------------------------------------------------------
// Smart splitting (desktop app)
// ---------------------------------------------------------------------------

/// The SQL grammar a buffer is parsed with when deciding whether a blank line
/// separates two statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SqlDialect {
    #[default]
    Generic,
    PostgreSql,
    MySql,
    Sqlite,
    ClickHouse,
    /// PL/SQL blocks and `q'…'` strings: split by [`crate::oracle_script`].
    Oracle,
}

impl SqlDialect {
    /// The SQL grammar to read statements of `db_type` with. Engines without a
    /// dedicated grammar (files via DataFusion, Elasticsearch SQL, White
    /// Dragon) use the generic one.
    pub fn of(db_type: Option<&crate::database::DatabaseType>) -> Self {
        use crate::database::DatabaseType;
        match db_type {
            Some(DatabaseType::PostgreSQL | DatabaseType::Redshift | DatabaseType::DuckDB) => {
                SqlDialect::PostgreSql
            }
            Some(DatabaseType::MySQL) => SqlDialect::MySql,
            Some(DatabaseType::SQLite | DatabaseType::LibSql) => SqlDialect::Sqlite,
            Some(DatabaseType::ClickHouse) => SqlDialect::ClickHouse,
            Some(DatabaseType::Oracle) => SqlDialect::Oracle,
            _ => SqlDialect::Generic,
        }
    }
}

/// How [`split_statement_spans_with`] finds statement boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SplitMode {
    /// Top-level `;` only (what the CLI does).
    Semicolons,
    /// `;`, plus blank lines between plain `SELECT`-like queries that cannot
    /// be read as one statement (see [`split_statement_spans_with`]).
    Smart(SqlDialect),
}

/// What ends a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// A top-level `;`.
    Explicit,
    /// A blank line, inferred by [`SplitMode::Smart`].
    Inferred,
}

/// One statement of a buffer, as the desktop app sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementSpan {
    /// What to execute: the statement with its leading comments, without
    /// surrounding whitespace, a trailing `;`, or a comment that trails the
    /// previous statement on its line.
    pub range: std::ops::Range<usize>,
    /// How the statement ends; `None` at the end of the text.
    pub after: Option<Boundary>,
    /// Byte index of the `;` that ends it, for [`Boundary::Explicit`].
    pub terminator: Option<usize>,
}

/// Regions longer than this are never parsed to look for blank-line
/// boundaries: they stay whole, like in the CLI.
const SMART_REGION_LIMIT: usize = 256 * 1024;

/// The statements of `buffer` as byte ranges, in order.
///
/// [`SplitMode::Semicolons`] splits on top-level `;` like
/// [`split_statement_spans`], except that a comment trailing the previous
/// statement's `;` on the same line stays out of the next statement.
///
/// [`SplitMode::Smart`] also looks inside each region between two `;` that
/// holds a blank line (a line of whitespace only, outside strings, comments and
/// parentheses):
/// 1. the region parses as exactly one statement: it stays whole;
/// 2. else it is cut at every such blank line, but only if there are at least
///    two non-comment pieces and each one parses, alone, as exactly one plain
///    read query (a query whose every nested query is a plain read: no
///    `INTO`, no `FOR UPDATE/SHARE`, no data-modifying CTE);
/// 3. otherwise it stays whole.
///
/// A region holding a MySQL executable comment (`/*! … */`, `/*M! … */`) is
/// never cut. Comment-only pieces join the query that follows them (a
/// trailing one stays outside every range). PostgreSQL's bare `TABLE t` is not
/// understood by the parser's statement entry point, so a region holding one
/// stays whole.
pub fn split_statement_spans_with(buffer: &str, mode: SplitMode) -> Vec<StatementSpan> {
    split_statement_spans_calls(buffer, mode, &|_| false)
}

/// [`split_statement_spans_with`] where a blank-line-separated piece may also
/// be a saved-query call: `is_call` is asked for the text of each piece
/// (which is not SQL, so the parser would refuse it).
pub fn split_statement_spans_calls(
    buffer: &str,
    mode: SplitMode,
    is_call: &dyn Fn(&str) -> bool,
) -> Vec<StatementSpan> {
    // Oracle statements have their own ends; no blank-line inference there
    if mode == SplitMode::Smart(SqlDialect::Oracle) {
        return crate::oracle_script::statements(buffer)
            .into_iter()
            .map(|statement| StatementSpan {
                range: statement.range,
                after: statement.terminator.map(|_| Boundary::Explicit),
                terminator: statement.terminator,
            })
            .collect();
    }
    // Regions between top-level `;`
    let mut regions: Vec<(usize, usize, Option<usize>)> = Vec::new();
    let mut start = 0usize;
    scan(buffer, |sep| {
        regions.push((start, sep, Some(sep)));
        start = sep + 1;
    });
    regions.push((start, buffer.len(), None));

    // The splitter has the dialect only in smart mode; a plain-semicolon split
    // and the generic grammar do not know the engine, so they keep an
    // executable comment (see `has_sql_content`).
    let executable_comments = match mode {
        SplitMode::Semicolons => true,
        SplitMode::Smart(dialect) => matches!(dialect, SqlDialect::MySql | SqlDialect::Generic),
    };
    let mut spans = Vec::new();
    for (n, (region_start, end, terminator)) in regions.into_iter().enumerate() {
        let start = if n == 0 {
            region_start
        } else {
            skip_trailing_comment(buffer, region_start, end)
        };
        if !has_sql_content(&buffer[start..end], executable_comments) {
            continue;
        }
        let range = trim_range(buffer, start, end);
        let pieces = match mode {
            SplitMode::Semicolons => None,
            SplitMode::Smart(dialect) => infer_pieces(buffer, &range, dialect, is_call),
        }
        .unwrap_or_else(|| vec![range]);
        let last = pieces.len() - 1;
        for (k, piece) in pieces.into_iter().enumerate() {
            let closes_region = k == last;
            spans.push(StatementSpan {
                range: piece,
                after: if !closes_region {
                    Some(Boundary::Inferred)
                } else {
                    terminator.map(|_| Boundary::Explicit)
                },
                terminator: if closes_region { terminator } else { None },
            });
        }
    }
    spans
}

fn trim_range(buffer: &str, start: usize, end: usize) -> std::ops::Range<usize> {
    let segment = &buffer[start..end];
    let leading = segment.len() - segment.trim_start().len();
    let trailing = segment.len() - segment.trim_end().len();
    (start + leading)..(end - trailing)
}

/// Where a statement really starts in `buffer[start..end]`, the text after a
/// `;`: past a comment that is the last thing on the `;` line (it trails the
/// previous statement), or `start` when there is none.
fn skip_trailing_comment(buffer: &str, start: usize, end: usize) -> usize {
    let mut pos = start;
    loop {
        let rest = &buffer[pos..end];
        let at = pos + rest.len() - rest.trim_start_matches([' ', '\t', '\r']).len();
        let rest = &buffer[at..end];
        if rest.is_empty() || rest.starts_with('\n') {
            return at;
        }
        if rest.starts_with("--") {
            return rest.find('\n').map_or(end, |eol| at + eol);
        }
        let executable = rest.starts_with("/*!") || rest.starts_with("/*M!");
        // A comment that nests (PostgreSQL nests `/* /* */ */`, and the
        // lexer follows), is not closed, or is executable is not understood
        // well enough to take apart, and stays with the statement
        match simple_block_comment_len(rest) {
            Some(len) if !executable && !rest[..len].contains('\n') => pos = at + len,
            _ => return start,
        }
    }
}

/// Length of the block comment `text` starts with, scanned the way a nesting
/// lexer reads it, when it is closed and nothing nests inside it. `None` for
/// anything else, including an opener that overlaps a closer (`/*/*/` opens
/// twice, whatever the first `*/` suggests).
fn simple_block_comment_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if !text.starts_with("/*") {
        return None;
    }
    let mut i = 2;
    while i + 1 < bytes.len() {
        match (bytes[i], bytes[i + 1]) {
            (b'/', b'*') => return None,
            (b'*', b'/') => return Some(i + 2),
            _ => i += 1,
        }
    }
    None
}

/// What the lexer found in a region.
#[derive(Default)]
struct RegionFacts {
    /// Blank lines outside strings, comments and parentheses (region-relative).
    blank_lines: Vec<std::ops::Range<usize>>,
    /// A MySQL executable comment is present.
    executable_comment: bool,
}

#[cfg(test)]
thread_local! {
    /// How many times this thread's lexer has read a region for blank lines.
    static REGION_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn region_facts(text: &str) -> RegionFacts {
    #[cfg(test)]
    REGION_SCANS.with(|n| n.set(n.get() + 1));
    let mut facts = RegionFacts::default();
    let mut depth = 0usize;
    let mut line_start = 0usize;
    let mut line_blank = true;
    scan_events(text, |at, event| match event {
        ScanEvent::Code(c) => {
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            line_blank &= c.is_whitespace();
        }
        ScanEvent::Newline => {
            if line_blank && depth == 0 {
                facts.blank_lines.push(line_start..at);
            }
            line_start = at + 1;
            line_blank = true;
        }
        ScanEvent::ExecutableComment => facts.executable_comment = true,
        ScanEvent::Semicolon | ScanEvent::Inside(_) => {}
    });
    facts
}

/// Whether `text` ends inside a `--` comment (anything appended on the same
/// line, a `;` included, would be part of it).
pub fn ends_in_line_comment(text: &str) -> bool {
    scan(text, |_| {}) == LexState::LineComment
}

/// How [`without_comments`] reads comments, which differ by engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommentStyle {
    /// `#` starts a comment (MySQL, ClickHouse).
    pub hash: bool,
    /// `--` is a comment only when followed by a blank or the end (MySQL).
    pub dash_needs_blank: bool,
}

/// `text` with its comments (`--`, `#` where the engine has it, `/* */`)
/// taken out, each replaced by a space and the line breaks it held; strings,
/// quoted names and dollar-quoted bodies are kept as they are. A comment is
/// recognised more narrowly than any engine would: `None` ("cannot tell")
/// when anything could make an engine read the text differently than this
/// does — a backslash, an executable comment (`/*!`, `/*M!`), a block comment
/// holding `/*`, an unterminated string or comment. One pass, nothing
/// quadratic.
pub fn without_comments(text: &str, style: CommentStyle) -> Option<String> {
    if text.contains('\\') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut copied = 0; // text[copied..i] is pending copy
    let flush = |out: &mut String, copied: &mut usize, to: usize| {
        out.push_str(&text[*copied..to]);
        *copied = to;
    };
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'\'' | b'"' | b'`') => {
                i += 1;
                loop {
                    let at = text[i..].find(quote as char)? + i;
                    i = at + 1;
                    if bytes.get(i) == Some(&quote) {
                        i += 1; // doubled: still inside
                    } else {
                        break;
                    }
                }
            }
            b'$' => {
                // `$tag$ … $tag$` (an empty tag or [A-Za-z_][A-Za-z0-9_]*)
                let tag_len = bytes[i + 1..]
                    .iter()
                    .enumerate()
                    .take_while(|(k, b)| {
                        if *k == 0 {
                            b.is_ascii_alphabetic() || **b == b'_'
                        } else {
                            b.is_ascii_alphanumeric() || **b == b'_'
                        }
                    })
                    .count();
                if bytes.get(i + 1 + tag_len) == Some(&b'$') {
                    let opener = &text[i..i + tag_len + 2];
                    let body = i + tag_len + 2;
                    i = text[body..].find(opener)? + body + opener.len();
                } else {
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-')
                && (!style.dash_needs_blank
                    || text[i + 2..].chars().next().is_none_or(char::is_whitespace)) =>
            {
                flush(&mut out, &mut copied, i);
                let end = text[i..].find('\n').map_or(text.len(), |n| i + n);
                out.push(' ');
                i = end;
                copied = end;
            }
            b'#' if style.hash => {
                flush(&mut out, &mut copied, i);
                let end = text[i..].find('\n').map_or(text.len(), |n| i + n);
                out.push(' ');
                i = end;
                copied = end;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                if matches!(bytes.get(i + 2), Some(b'!')) || text[i + 2..].starts_with("M!") {
                    return None;
                }
                let body = i + 2;
                let end = text[body..].find("*/")? + body;
                if text[body..end].contains("/*") {
                    return None;
                }
                flush(&mut out, &mut copied, i);
                out.push(' ');
                out.extend(text[i..end + 2].chars().filter(|c| *c == '\n'));
                i = end + 2;
                copied = i;
            }
            _ => i += 1,
        }
    }
    flush(&mut out, &mut copied, text.len());
    Some(out)
}

/// Whether the lexer ends `text` in plain code: no string, quoted name,
/// comment or dollar-quoted body is left open, so whatever is appended after
/// it is read as SQL again.
pub fn ends_in_code(text: &str) -> bool {
    scan(text, |_| {}) == LexState::Normal
}

/// First ASCII SQL keyword of `sql`, skipping leading whitespace and `--` /
/// `/* */` comments.
///
/// Fails closed (`None`) on anything that engines could read differently:
/// unterminated block comments, nested `/*` inside a block comment,
/// MySQL/MariaDB executable comments (`/*!...*/`, `/*M!...*/`), or a leading
/// UTF-8 BOM.
pub fn leading_keyword(sql: &str) -> Option<&str> {
    leading_keyword_inner(sql, false)
}

/// Like [`leading_keyword`], but also skips leading `(` so parenthesized
/// queries such as `(SELECT 1)` or `(/* c */ SELECT 1)` report `SELECT`.
pub fn leading_statement_keyword(sql: &str) -> Option<&str> {
    leading_keyword_inner(sql, true)
}

/// [`leading_keyword`] for SQLite's own grammar, where block comments do not
/// nest and `/*!` is a plain comment: `/* a/*.sql */ BEGIN` is `BEGIN` there,
/// so an engine that tracks transactions must not answer "unknown".
/// Only for text that SQLite itself will run.
pub fn leading_keyword_sqlite(sql: &str) -> Option<&str> {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map_or("", |(_, tail)| tail);
        } else {
            break;
        }
    }
    word_at_start(rest)
}

fn leading_keyword_inner(sql: &str, skip_open_parens: bool) -> Option<&str> {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if skip_open_parens && let Some(after) = rest.strip_prefix('(') {
            rest = after;
        } else if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map_or("", |(_, tail)| tail);
        } else if rest.starts_with("/*") {
            if rest.starts_with("/*!") || rest.starts_with("/*M!") {
                return None;
            }
            let len = simple_block_comment_len(rest)?;
            rest = &rest[len..];
        } else {
            break;
        }
    }
    word_at_start(rest)
}

fn word_at_start(rest: &str) -> Option<&str> {
    let first = rest.as_bytes().first()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
        .count();
    Some(&rest[..len])
}

/// Whether `text` has a blank line outside strings, comments and parentheses
/// between two pieces of SQL.
pub fn has_blank_line_separator(text: &str) -> bool {
    !region_facts(text.trim()).blank_lines.is_empty()
}

fn dialect_of(dialect: SqlDialect) -> Box<dyn Dialect> {
    match dialect {
        SqlDialect::Generic => Box::new(GenericDialect {}),
        SqlDialect::PostgreSql => Box::new(PostgreSqlDialect {}),
        SqlDialect::MySql => Box::new(MySqlDialect {}),
        SqlDialect::Sqlite => Box::new(SQLiteDialect {}),
        SqlDialect::ClickHouse => Box::new(ClickHouseDialect {}),
        SqlDialect::Oracle => Box::new(OracleDialect {}),
    }
}

/// `sql` as exactly one statement: one statement parses and the parser then
/// reaches the end of the text (it would otherwise stop at, say, an `END`).
fn parse_single(sql: &str, dialect: SqlDialect) -> Option<Statement> {
    let dialect = dialect_of(dialect);
    let mut parser = Parser::new(dialect.as_ref()).try_with_sql(sql).ok()?;
    let statement = parser.parse_statement().ok()?;
    (parser.peek_token().token == Token::EOF).then_some(statement)
}

/// `sql` parses as exactly one statement in `dialect`.
pub fn parses_as_single_statement(sql: &str, dialect: SqlDialect) -> bool {
    parse_single(sql, dialect).is_some()
}

/// A statement that only reads: a query whose every nested query is a plain
/// `SELECT`/`VALUES`/`TABLE` (or a set operation of those), with no `INTO`
/// and no locking clause, and no data-modifying CTE.
struct ReadOnlyCheck {
    plain: bool,
}

impl ReadOnlyCheck {
    fn set_expr(expr: &SetExpr) -> bool {
        match expr {
            SetExpr::Select(select) => select.into.is_none(),
            // A nested query is visited on its own
            SetExpr::Query(_) | SetExpr::Values(_) | SetExpr::Table(_) => true,
            SetExpr::SetOperation { left, right, .. } => {
                Self::set_expr(left) && Self::set_expr(right)
            }
            SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_) => {
                false
            }
        }
    }
}

impl Visitor for ReadOnlyCheck {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if !query.locks.is_empty() || !Self::set_expr(&query.body) {
            self.plain = false;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        if !matches!(statement, Statement::Query(_)) {
            self.plain = false;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

fn is_plain_read_query(statement: &Statement) -> bool {
    let mut check = ReadOnlyCheck { plain: true };
    let _ = statement.visit(&mut check);
    check.plain
}

/// What a region holding blank lines is, once some of its paragraphs are calls
/// to saved queries (see [`judge_paragraphs`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParagraphVerdict {
    /// No paragraph is entirely calls (or the region is too large, has no blank
    /// line or holds an executable comment): nothing to decide here.
    NoCalls,
    /// Every other paragraph is a complete read query or a call: these are
    /// the statements, each a call or a read.
    Split(Vec<std::ops::Range<usize>>),
    /// Another paragraph is not a complete statement (`select a,` … `from t`):
    /// the whole region is one SQL statement.
    OneStatement,
    /// Another paragraph is a complete statement that is not a read
    /// (`delete from users`): it may not run next to a call.
    Refused,
}

/// The paragraphs of `text` (cut at blank lines) as non-empty ranges, with a
/// comment-only paragraph joined to the one after it (one that ends the text
/// is dropped).
fn paragraphs(text: &str, facts: &RegionFacts) -> Vec<std::ops::Range<usize>> {
    let mut cuts = Vec::new();
    let mut pos = 0usize;
    for blank in &facts.blank_lines {
        cuts.push(pos..blank.start);
        pos = blank.end;
    }
    cuts.push(pos..text.len());

    let mut out = Vec::new();
    let mut comments_from: Option<usize> = None;
    for cut in cuts {
        let piece = trim_range(text, cut.start, cut.end);
        if piece.is_empty() {
            continue;
        }
        // Only reached for text without an executable comment (the caller
        // returns early on one), so the flag cannot matter.
        if !has_sql_content(&text[piece.clone()], false) {
            comments_from.get_or_insert(piece.start);
            continue;
        }
        let from = comments_from.take().unwrap_or(piece.start);
        out.push(from..piece.end);
    }
    out
}

/// The blank-line paragraphs of `range` (a region of `buffer`) judged when at
/// least one of them is entirely calls (`is_call`). Only then: without a call
/// the answer is [`ParagraphVerdict::NoCalls`] and the region is left to the
/// ordinary rules of [`split_statement_spans_with`].
///
/// With a call among them, a paragraph that is neither a call nor SQL on its
/// own decides: complete reads and calls split into statements; a complete
/// statement that is not a read refuses; an incomplete one (`select a,`) keeps
/// the region as one SQL statement, in which a line like `count_people` is
/// whatever SQL makes of it.
pub fn judge_paragraphs(
    buffer: &str,
    range: &std::ops::Range<usize>,
    dialect: SqlDialect,
    is_call: &dyn Fn(&str) -> bool,
) -> ParagraphVerdict {
    if range.len() > SMART_REGION_LIMIT {
        return ParagraphVerdict::NoCalls;
    }
    let text = &buffer[range.clone()];
    judge_with(text, range.start, &region_facts(text), dialect, is_call)
}

/// [`judge_paragraphs`] over the text and the facts the caller already has,
/// so that a region is read by the lexer once.
fn judge_with(
    text: &str,
    start: usize,
    facts: &RegionFacts,
    dialect: SqlDialect,
    is_call: &dyn Fn(&str) -> bool,
) -> ParagraphVerdict {
    if facts.blank_lines.is_empty() || facts.executable_comment {
        return ParagraphVerdict::NoCalls;
    }
    let paragraphs = paragraphs(text, facts);
    // A paragraph that goes on with a statement (`order by id`) is not a call
    // when text came before it, whatever saved queries are named.
    let calls: Vec<bool> = paragraphs
        .iter()
        .enumerate()
        .map(|(at, p)| {
            let piece = &text[p.clone()];
            !(at > 0 && crate::named_query::continues_sql(piece)) && is_call(piece)
        })
        .collect();
    if !calls.iter().any(|c| *c) {
        return ParagraphVerdict::NoCalls;
    }
    let mut incomplete = false;
    for (p, call) in paragraphs.iter().zip(&calls) {
        if *call {
            continue;
        }
        match parse_single(&text[p.clone()], dialect) {
            Some(statement) if is_plain_read_query(&statement) => {}
            Some(_) => return ParagraphVerdict::Refused,
            None => incomplete = true,
        }
    }
    if incomplete || paragraphs.len() < 2 {
        return ParagraphVerdict::OneStatement;
    }
    ParagraphVerdict::Split(
        paragraphs
            .into_iter()
            .map(|p| (start + p.start)..(start + p.end))
            .collect(),
    )
}

/// The pieces `range` (a region of `buffer` holding a blank line) is cut
/// into, or `None` when it stays whole. See [`split_statement_spans_with`].
/// The region is lexed once, whether or not saved queries exist.
fn infer_pieces(
    buffer: &str,
    range: &std::ops::Range<usize>,
    dialect: SqlDialect,
    is_call: &dyn Fn(&str) -> bool,
) -> Option<Vec<std::ops::Range<usize>>> {
    if range.len() > SMART_REGION_LIMIT {
        return None;
    }
    let text = &buffer[range.clone()];
    let facts = region_facts(text);
    if facts.blank_lines.is_empty() || facts.executable_comment {
        return None;
    }
    match judge_with(text, range.start, &facts, dialect, is_call) {
        ParagraphVerdict::Split(pieces) => return Some(pieces),
        ParagraphVerdict::OneStatement | ParagraphVerdict::Refused => return None,
        ParagraphVerdict::NoCalls => {}
    }
    if parse_single(text, dialect).is_some() {
        return None;
    }
    let mut pieces = Vec::new();
    for piece in paragraphs(text, &facts) {
        let statement = parse_single(&text[piece.clone()], dialect)?;
        if !is_plain_read_query(&statement) {
            return None;
        }
        pieces.push((range.start + piece.start)..(range.start + piece.end));
    }
    (pieces.len() >= 2).then_some(pieces)
}

/// The lower-case words of a statement, skipping quoted text (`'…'`, `"…"`,
/// `` `…` ``) and comments (`-- …`, `/* … */`).
pub fn words_outside_quotes_and_comments(query: &str) -> Vec<String> {
    words_with_depth(query)
        .into_iter()
        .map(|(word, _)| word)
        .collect()
}

/// The lower-case words at the statement's own level (parenthesis depth 0),
/// outside quotes and comments: what a CTE body or a subquery says is not
/// part of it.
pub fn top_level_words(query: &str) -> Vec<String> {
    words_with_depth(query)
        .into_iter()
        .filter(|(_, depth)| *depth == 0)
        .map(|(word, _)| word)
        .collect()
}

/// [`words_outside_quotes_and_comments`] with each word's parenthesis depth
/// (0 = the statement's own level).
fn words_with_depth(query: &str) -> Vec<(String, usize)> {
    let chars: Vec<char> = query.chars().collect();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut depth = 0usize;
    let mut i = 0;
    let flush = |word: &mut String, words: &mut Vec<(String, usize)>, depth: usize| {
        if !word.is_empty() {
            words.push((std::mem::take(word).to_lowercase(), depth));
        }
    };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '-' && next == Some('-') {
            flush(&mut word, &mut words, depth);
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            flush(&mut word, &mut words, depth);
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if matches!(c, '\'' | '"' | '`') {
            flush(&mut word, &mut words, depth);
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    // a doubled quote is an escaped quote
                    if chars.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
        } else if c.is_alphanumeric() || c == '_' {
            word.push(c);
            i += 1;
        } else {
            flush(&mut word, &mut words, depth);
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }
    }
    flush(&mut word, &mut words, depth);
    words
}

/// Can `sql` answer with a result set? True for the statements that read or
/// describe (`SELECT`, `WITH`, `VALUES`, `TABLE`, `SHOW`, `EXPLAIN`,
/// `DESCRIBE`, `PRAGMA`, `FROM …` and a `CALL`), and for anything with a
/// `RETURNING` clause. DDL and plain `INSERT`/`UPDATE`/`DELETE` have none.
/// A word-level guess for deciding whether an empty answer is "a result set
/// with no row" or "nothing to show"; never used to decide what may run.
pub fn statement_may_return_rows(sql: &str) -> bool {
    let words = words_with_depth(sql);
    let Some((first, _)) = words.first() else {
        return false;
    };
    // `WITH … <statement>`: what the statement after the CTEs is decides. A
    // write there (`WITH c AS (…) INSERT …`) has no result set unless it
    // says RETURNING itself, at its own level
    if first == "with"
        && let Some(main) = words.iter().skip(1).find_map(|(word, depth)| {
            (*depth == 0
                && matches!(
                    word.as_str(),
                    "select"
                        | "insert"
                        | "update"
                        | "delete"
                        | "merge"
                        | "replace"
                        | "values"
                        | "table"
                ))
            .then_some(word.as_str())
        })
        && matches!(main, "insert" | "update" | "delete" | "merge" | "replace")
    {
        return words
            .iter()
            .any(|(word, depth)| *depth == 0 && word == "returning");
    }
    matches!(
        first.as_str(),
        "select"
            | "with"
            | "values"
            | "table"
            | "show"
            | "explain"
            | "describe"
            | "desc"
            | "pragma"
            | "from"
            | "call"
            | "summarize"
            // the MongoDB shell: db.<collection>.find(…) / aggregate(…) / stats()
            | "db"
    ) || words.iter().any(|(word, _)| word == "returning")
}

/// What a statement does to the session's open transaction, judged by its
/// words: `Some(true)` starts one (`BEGIN`, `START TRANSACTION`,
/// `SAVEPOINT`), `Some(false)` ends it (`COMMIT`, `END`, a plain `ROLLBACK`),
/// `None` leaves it alone (`ROLLBACK TO`, `RELEASE`, everything else). Only
/// used to say "an open transaction may have been lost" after a statement
/// was interrupted; never to decide what may run.
pub fn transaction_effect(sql: &str) -> Option<bool> {
    let words = words_outside_quotes_and_comments(sql);
    match words.first()?.as_str() {
        "begin" | "savepoint" => Some(true),
        "start" => (words.get(1).map(String::as_str) == Some("transaction")).then_some(true),
        "commit" | "end" => Some(false),
        "rollback" => (!words
            .iter()
            .skip(1)
            .any(|word| word == "to" || word == "savepoint"))
        .then_some(false),
        _ => None,
    }
}

#[cfg(test)]
mod transaction_effect_tests {
    use super::transaction_effect;

    #[rstest::rstest]
    #[case("BEGIN", Some(true))]
    #[case("begin immediate transaction", Some(true))]
    #[case("-- go\nSTART TRANSACTION READ ONLY", Some(true))]
    #[case("SAVEPOINT sp1", Some(true))]
    #[case("COMMIT", Some(false))]
    #[case("end transaction", Some(false))]
    #[case("ROLLBACK", Some(false))]
    #[case("ROLLBACK TO SAVEPOINT sp1", None)]
    #[case("ROLLBACK TO sp1", None)]
    #[case("RELEASE sp1", None)]
    #[case("START SLAVE", None)]
    #[case("SELECT 'commit'", None)]
    #[case("", None)]
    fn what_a_statement_does_to_the_transaction(#[case] sql: &str, #[case] expected: Option<bool>) {
        assert_eq!(transaction_effect(sql), expected, "{sql}");
    }
}

#[cfg(test)]
mod may_return_rows_tests {
    use super::statement_may_return_rows;

    #[rstest::rstest]
    #[case("SELECT 1", true)]
    #[case("  -- c\n select * from t", true)]
    #[case("WITH x AS (SELECT 1) SELECT * FROM x", true)]
    #[case("SHOW TABLES", true)]
    #[case("PRAGMA table_info(t)", true)]
    #[case("db.users.find({})", true)]
    #[case("INSERT INTO t VALUES (1) RETURNING id", true)]
    // a WITH that ends in a write has no result set unless it returns rows
    #[case("WITH c(x) AS (SELECT 1) INSERT INTO t SELECT x FROM c", false)]
    #[case(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3) INSERT INTO t SELECT x FROM c",
        false
    )]
    #[case(
        "with c as (select 1) update t set a = 1 where a in (select * from c)",
        false
    )]
    #[case(
        "WITH c AS (SELECT 1) DELETE FROM t WHERE a IN (SELECT * FROM c)",
        false
    )]
    #[case(
        "WITH c(x) AS (SELECT 1) INSERT INTO t SELECT x FROM c RETURNING x",
        true
    )]
    #[case("WITH c AS (SELECT 1) UPDATE t SET a = 1 RETURNING a", true)]
    #[case(
        "WITH d AS (DELETE FROM t RETURNING a) INSERT INTO u SELECT a FROM d",
        false
    )]
    #[case("WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d", true)]
    #[case("WITH a AS (SELECT 1), b AS (SELECT 2) SELECT * FROM a, b", true)]
    #[case("/* c */ WITH c AS (SELECT ')') INSERT INTO t SELECT * FROM c", false)]
    #[case("CREATE TABLE t (a int)", false)]
    #[case("INSERT INTO t VALUES (1)", false)]
    #[case("UPDATE t SET a = 1", false)]
    #[case("DROP TABLE t", false)]
    // text in quotes or comments is not a keyword
    #[case("INSERT INTO t VALUES ('returning')", false)]
    #[case("/* select */ DELETE FROM t", false)]
    #[case("", false)]
    fn the_statement_kind(#[case] sql: &str, #[case] expected: bool) {
        assert_eq!(statement_may_return_rows(sql), expected, "{sql:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ordinary SQL (no saved query at all) is lexed once per region, not
    /// once to look for calls and again to look for blank lines.
    #[test]
    fn a_region_is_lexed_once_whatever_is_asked() {
        let sql = "select 1\n\nselect 2";
        for is_call in [(&(|_: &str| false)) as &dyn Fn(&str) -> bool, &|p: &str| {
            p.trim() == "count_people"
        }] {
            let before = REGION_SCANS.with(|n| n.get());
            let spans =
                split_statement_spans_calls(sql, SplitMode::Smart(SqlDialect::PostgreSql), is_call);
            assert_eq!(spans.len(), 2);
            assert_eq!(REGION_SCANS.with(|n| n.get()) - before, 1);
        }
        let sql = "select 1\n\nselect 2\n\nselect 3";
        let before = REGION_SCANS.with(|n| n.get());
        split_statement_spans_calls(sql, SplitMode::Smart(SqlDialect::PostgreSql), &|_| false);
        assert_eq!(REGION_SCANS.with(|n| n.get()) - before, 1);
    }

    #[rstest::rstest]
    #[case("/*!50000 START TRANSACTION */", true, 1)]
    #[case(
        "/*!50000 START TRANSACTION */;INSERT INTO t VALUES (1);ROLLBACK",
        true,
        3
    )]
    #[case("/*M! SET sql_mode = '' */; SELECT 1", true, 2)]
    #[case("-- note\n/*!40101 SET NAMES utf8 */", true, 1)]
    #[case("/* ordinary */; SELECT 1", true, 1)]
    // an engine that does not run executable comments keeps skipping them
    #[case("/*!50000 START TRANSACTION */", false, 0)]
    #[case(
        "/*!50000 START TRANSACTION */;INSERT INTO t VALUES (1);ROLLBACK",
        false,
        2
    )]
    #[case("/*M! SET sql_mode = '' */; SELECT 1", false, 1)]
    fn an_executable_comment_alone_is_a_statement_where_the_engine_runs_it(
        #[case] script: &str,
        #[case] executable: bool,
        #[case] count: usize,
    ) {
        assert_eq!(split_statements_for(script, executable).len(), count);
        // the default (engine unknown) is the MySQL reading
        if executable {
            assert_eq!(split_statements(script).len(), count);
        }
    }

    #[test]
    fn the_engine_decides_whether_an_executable_comment_is_content() {
        use crate::database::DatabaseType;
        assert!(runs_executable_comments(None));
        assert!(runs_executable_comments(Some(&DatabaseType::MySQL)));
        for other in [
            DatabaseType::PostgreSQL,
            DatabaseType::SQLite,
            DatabaseType::ClickHouse,
            DatabaseType::Redshift,
            DatabaseType::LibSql,
            DatabaseType::SqlServer,
        ] {
            assert!(!runs_executable_comments(Some(&other)), "{other:?}");
        }
    }

    #[test]
    fn the_smart_splitter_keeps_an_executable_comment_for_mysql_only() {
        let sql = "/*!50000 START TRANSACTION */;\nINSERT INTO t VALUES (1)";
        let count = |dialect| split_statement_spans_with(sql, SplitMode::Smart(dialect)).len();
        assert_eq!(count(SqlDialect::MySql), 2);
        assert_eq!(count(SqlDialect::PostgreSql), 1);
        assert_eq!(count(SqlDialect::Sqlite), 1);
    }

    #[test]
    fn complete_simple_statements() {
        assert!(is_buffer_complete("SELECT 1"));
        assert!(is_buffer_complete("SELECT 1;"));
        assert!(is_buffer_complete("SELECT 'it''s fine'"));
        assert!(is_buffer_complete("SELECT \"col\"\"name\" FROM t"));
        assert!(is_buffer_complete("SELECT 1 -- trailing comment"));
        assert!(is_buffer_complete("SELECT 1 /* done */"));
        assert!(is_buffer_complete("SELECT $$body$$"));
        assert!(is_buffer_complete("SELECT $1, $2")); // params, not dollar quotes
    }

    #[test]
    fn backslash_and_ai_input_always_complete() {
        assert!(is_buffer_complete("\\dt"));
        assert!(is_buffer_complete("?? show me all users"));
        assert!(is_buffer_complete(""));
        assert!(is_buffer_complete("   "));
    }

    #[test]
    fn incomplete_constructs_keep_buffer_open() {
        assert!(!is_buffer_complete("SELECT 'unterminated"));
        assert!(!is_buffer_complete("SELECT \"unterminated"));
        assert!(!is_buffer_complete("SELECT 1 /* open comment"));
        assert!(!is_buffer_complete(
            "SELECT 1 /* outer /* nested */ still open"
        ));
        assert!(!is_buffer_complete("CREATE FUNCTION f() AS $body$ BEGIN"));
        assert!(!is_buffer_complete("SELECT $tag$text"));
    }

    #[test]
    fn split_basic() {
        assert_eq!(
            split_statements("SELECT 1; SELECT 2;"),
            vec!["SELECT 1", "SELECT 2"]
        );
        assert_eq!(split_statements("SELECT 1"), vec!["SELECT 1"]);
        assert_eq!(
            split_statements("SELECT 1;\nINSERT INTO t VALUES (2)"),
            vec!["SELECT 1", "INSERT INTO t VALUES (2)"]
        );
    }

    #[test]
    fn split_respects_strings_comments_and_dollar_quotes() {
        assert_eq!(
            split_statements("SELECT 'a;b'; SELECT 2"),
            vec!["SELECT 'a;b'", "SELECT 2"]
        );
        assert_eq!(
            split_statements("SELECT 1 -- comment; not a separator\n; SELECT 2"),
            vec!["SELECT 1 -- comment; not a separator", "SELECT 2"]
        );
        assert_eq!(
            split_statements(
                "CREATE FUNCTION f() RETURNS void AS $$ BEGIN PERFORM 1; END $$ LANGUAGE plpgsql; SELECT 2"
            ),
            vec![
                "CREATE FUNCTION f() RETURNS void AS $$ BEGIN PERFORM 1; END $$ LANGUAGE plpgsql",
                "SELECT 2"
            ]
        );
        assert_eq!(
            split_statements("SELECT \"weird;name\" FROM t; SELECT 2"),
            vec!["SELECT \"weird;name\" FROM t", "SELECT 2"]
        );
    }

    #[test]
    fn split_drops_empty_and_comment_only_segments() {
        assert_eq!(split_statements("SELECT 1;;;"), vec!["SELECT 1"]);
        assert_eq!(
            split_statements("SELECT 1; -- just a comment\n; SELECT 2"),
            vec!["SELECT 1", "SELECT 2"]
        );
        assert!(split_statements("/* only a comment */").is_empty());
        assert!(split_statements("   ").is_empty());
    }

    #[test]
    fn split_respects_backtick_identifiers() {
        assert_eq!(
            split_statements("SELECT `a;b` FROM t; SELECT `x``;y`"),
            vec!["SELECT `a;b` FROM t", "SELECT `x``;y`"]
        );
        assert!(!is_buffer_complete("SELECT `unterminated"));
    }

    #[test]
    fn spans_index_into_the_buffer() {
        let buffer = "  SELECT 1;\n\n-- note\nSELECT 'é;';  \n";
        let spans = split_statement_spans(buffer);
        assert_eq!(spans.len(), 2);
        assert_eq!(&buffer[spans[0].clone()], "SELECT 1");
        assert_eq!(&buffer[spans[1].clone()], "-- note\nSELECT 'é;'");
        let texts: Vec<_> = spans.iter().map(|s| &buffer[s.clone()]).collect();
        assert_eq!(texts, split_statements(buffer));
    }

    /// The statements `buffer` splits into, by text.
    fn spans(buffer: &str) -> Vec<&str> {
        split_statement_spans(buffer)
            .into_iter()
            .map(|span| &buffer[span])
            .collect()
    }

    #[rstest::rstest]
    // In E'…' a backslash escapes the next character: `\'` does not close it
    #[case(r"SELECT E'a\';-- b'; SELECT 2", &[r"SELECT E'a\';-- b'", "SELECT 2"])]
    #[case(r"SELECT e'a\';-- b'; SELECT 2", &[r"SELECT e'a\';-- b'", "SELECT 2"])]
    // …an escaped backslash does not escape the quote after it
    #[case(r"SELECT E'a\\'; SELECT 2", &[r"SELECT E'a\\'", "SELECT 2"])]
    // `''` still doubles inside it
    #[case("SELECT E'it''s;'; SELECT 2", &["SELECT E'it''s;'", "SELECT 2"])]
    #[case(r"SELECT (E'x\n;'), 1; SELECT 2", &[r"SELECT (E'x\n;'), 1", "SELECT 2"])]
    // Ordinary strings take no backslash escapes: the quote after `\` closes
    #[case(r"SELECT 'a\'; SELECT 2", &[r"SELECT 'a\'", "SELECT 2"])]
    // The `E` must start a token, not end an identifier
    #[case(r"SELECT somE'a\'; SELECT 2", &[r"SELECT somE'a\'", "SELECT 2"])]
    #[case(r"SELECT a_E'a\'; SELECT 2", &[r"SELECT a_E'a\'", "SELECT 2"])]
    #[case(r"SELECT 1E'a\'; SELECT 2", &[r"SELECT 1E'a\'", "SELECT 2"])]
    fn escape_strings_are_split_like_postgresql_reads_them(
        #[case] buffer: &str,
        #[case] expected: &[&str],
    ) {
        assert_eq!(spans(buffer), expected);
    }

    #[test]
    fn an_escape_string_left_open_keeps_the_buffer_open() {
        assert!(!is_buffer_complete(r"SELECT E'a\'"));
        assert!(is_buffer_complete(r"SELECT E'a\''"));
        assert!(is_buffer_complete(r"SELECT 'a\'"));
    }

    // ----- Saved-query calls as pieces -----

    fn is_a_call(piece: &str) -> bool {
        crate::named_query::parse_call_block(piece, &|name| {
            matches!(name, "table_size" | "count_people")
        })
        .is_some()
    }

    fn with_calls(buffer: &str, mode: SplitMode) -> Vec<&str> {
        split_statement_spans_calls(buffer, mode, &is_a_call)
            .into_iter()
            .map(|span| &buffer[span.range])
            .collect()
    }

    #[rstest::rstest]
    #[case("select 1\n\ntable_size users", vec!["select 1", "table_size users"])]
    #[case("table_size users\n\nselect 2", vec!["table_size users", "select 2"])]
    #[case("select 1\n\ntable_size users\n\nselect 2", vec!["select 1", "table_size users", "select 2"])]
    #[case("count_people\n\ntable_size users", vec!["count_people", "table_size users"])]
    #[case(
        "-- how big\ntable_size users\n\nselect 2",
        vec!["-- how big\ntable_size users", "select 2"]
    )]
    fn a_call_is_a_piece_between_blank_lines(#[case] buffer: &str, #[case] want: Vec<&str>) {
        assert_eq!(
            with_calls(buffer, SplitMode::Smart(SqlDialect::Generic)),
            want
        );
    }

    /// A saved query named like a clause does not turn the rest of a statement
    /// into a piece of its own; alone in its region it is still a piece.
    #[test]
    fn a_clause_after_other_text_is_never_a_call_piece() {
        let is_call = |piece: &str| {
            crate::named_query::parse_call_block(piece, &|n| {
                matches!(n, "order" | "where" | "count_people")
            })
            .is_some()
        };
        let pieces = |buffer: &str| {
            split_statement_spans_calls(buffer, SplitMode::Smart(SqlDialect::Generic), &is_call)
                .len()
        };
        assert_eq!(pieces("select * from people\n\norder by id"), 1);
        assert_eq!(pieces("select * from people\n\n-- by id\nORDER by id"), 1);
        assert_eq!(pieces("delete from t\n\nwhere id = 1"), 1);
        assert_eq!(pieces("count_people\n\nwhere id = 1"), 1);
        assert_eq!(pieces("order 1 2\n\nselect 2"), 2);
        assert_eq!(pieces("select 1\n\ncount_people"), 2);
    }

    #[test]
    fn calls_change_nothing_without_a_call_check_or_in_semicolon_mode() {
        let buffer = "select 1\n\ntable_size users";
        assert_eq!(smart(buffer, SqlDialect::Generic), vec![buffer]);
        assert_eq!(with_calls(buffer, SplitMode::Semicolons), vec![buffer]);
    }

    #[test]
    fn an_unfinished_query_beside_a_call_stays_whole() {
        let buffer = "select a\nfrom\n\ntable_size users";
        assert_eq!(
            with_calls(buffer, SplitMode::Smart(SqlDialect::Generic)),
            vec![buffer]
        );
    }

    #[test]
    fn a_valid_statement_with_a_blank_line_stays_whole_even_with_a_call_name() {
        // `count_people` is a saved name, but here it is a column: the region
        // parses as one statement.
        let buffer = "select a,\n\ncount_people\nfrom t";
        assert_eq!(
            with_calls(buffer, SplitMode::Smart(SqlDialect::Generic)),
            vec![buffer]
        );
    }

    fn verdict(buffer: &str) -> ParagraphVerdict {
        verdict_in(buffer, SqlDialect::Generic)
    }

    fn verdict_in(buffer: &str, dialect: SqlDialect) -> ParagraphVerdict {
        judge_paragraphs(buffer, &(0..buffer.len()), dialect, &is_a_call)
    }

    /// `select 1` / blank / `count_people` also parses as ONE statement
    /// (`count_people` is an alias), which is why the old check kept it whole.
    #[test]
    fn a_call_after_a_blank_line_is_a_statement_beside_a_complete_read() {
        for buffer in [
            "select 1\n\ncount_people",
            "select 1\n\ncount_people\n\nselect 2",
            "count_people\n\nselect * from t",
        ] {
            assert!(
                matches!(verdict(buffer), ParagraphVerdict::Split(_)),
                "{buffer:?}"
            );
        }
        assert!(parses_as_single_statement(
            "select 1\n\ncount_people",
            SqlDialect::Generic
        ));
        assert_eq!(
            with_calls(
                "select 1\n\ncount_people",
                SplitMode::Smart(SqlDialect::Generic)
            ),
            vec!["select 1", "count_people"]
        );
    }

    #[test]
    fn a_call_after_a_blank_line_beside_a_write_is_refused_and_not_split() {
        for buffer in [
            "delete from users\n\ncount_people",
            "count_people\n\ndelete from users",
            "select 1\n\ncount_people\n\ninsert into t values (1)",
            "begin\n\ncount_people",
        ] {
            assert_eq!(verdict(buffer), ParagraphVerdict::Refused, "{buffer:?}");
            assert_eq!(
                with_calls(buffer, SplitMode::Smart(SqlDialect::Generic)),
                vec![buffer],
                "{buffer:?}"
            );
        }
    }

    #[test]
    fn a_call_between_the_halves_of_a_statement_is_one_statement() {
        // (`select a,` and `from t` are each complete statements to the
        // generic dialect, so the engines' own dialects are used.)
        for dialect in [
            SqlDialect::PostgreSql,
            SqlDialect::Sqlite,
            SqlDialect::MySql,
        ] {
            for buffer in [
                "select a,\n\ncount_people\n\nfrom t",
                "select a\nfrom\n\ncount_people",
            ] {
                assert_eq!(
                    verdict_in(buffer, dialect),
                    ParagraphVerdict::OneStatement,
                    "{buffer:?} {dialect:?}"
                );
                assert_eq!(with_calls(buffer, SplitMode::Smart(dialect)), vec![buffer]);
            }
        }
    }

    #[test]
    fn without_a_call_paragraph_the_verdict_leaves_everything_alone() {
        for buffer in [
            "select 1\n\nselect 2",
            "delete from users\n\nselect 2",
            "select a,\n\ncount_people\nfrom t",
            "select 1",
        ] {
            assert_eq!(verdict(buffer), ParagraphVerdict::NoCalls, "{buffer:?}");
        }
    }

    // ----- Smart splitting -----

    /// The statements `buffer` splits into under `Smart(dialect)`.
    fn smart(buffer: &str, dialect: SqlDialect) -> Vec<&str> {
        split_statement_spans_with(buffer, SplitMode::Smart(dialect))
            .into_iter()
            .map(|span| &buffer[span.range])
            .collect()
    }

    #[rstest::rstest]
    #[case("EXPLAIN (FORMAT JSON)\n\nDELETE FROM users;", SqlDialect::PostgreSql)]
    #[case("VACUUM FULL\n\nANALYZE users;", SqlDialect::PostgreSql)]
    #[case(
        "CREATE TRIGGER cleanup AFTER INSERT ON events FOR EACH ROW\n\nDELETE FROM expired_sessions;",
        SqlDialect::MySql
    )]
    #[case(
        "CREATE TABLE archive (id INT)\n\nSELECT id FROM orders;",
        SqlDialect::MySql
    )]
    #[case("DELETE FROM users\n\nWHERE id = 5", SqlDialect::PostgreSql)]
    #[case("UPDATE t SET a = 1\n\nWHERE id = 2", SqlDialect::Generic)]
    #[case("INSERT INTO t (a)\n\nSELECT 1", SqlDialect::PostgreSql)]
    #[case("WITH x AS (SELECT 1)\n\nSELECT * FROM x", SqlDialect::PostgreSql)]
    #[case("SELECT 1\n\nUNION ALL\n\nSELECT 2", SqlDialect::PostgreSql)]
    #[case("SELECT a\n\nFROM t", SqlDialect::Sqlite)]
    #[case(
        "WITH d AS (DELETE FROM t RETURNING *)\n\nSELECT 1\n\nSELECT 2",
        SqlDialect::PostgreSql
    )]
    #[case("SELECT * INTO new_t FROM t\n\nSELECT 1", SqlDialect::PostgreSql)]
    #[case("SELECT * FROM t FOR UPDATE\n\nSELECT 1", SqlDialect::PostgreSql)]
    #[case("SELECT * FROM t FOR SHARE\n\nSELECT 1", SqlDialect::PostgreSql)]
    #[case(
        "SELECT * FROM (SELECT * FROM users FOR UPDATE) AS locked\n\nSELECT 2",
        SqlDialect::PostgreSql
    )]
    #[case(
        "SELECT * FROM t WHERE id IN (SELECT id FROM u FOR UPDATE)\n\nSELECT 2",
        SqlDialect::PostgreSql
    )]
    #[case("SELECT * FROM t INTO OUTFILE '/tmp/x'\n\nSELECT 2", SqlDialect::MySql)]
    #[case("INSERT INTO t FORMAT CSV\n\n1,2\n3,4", SqlDialect::ClickHouse)]
    #[case("SET x = 1\n\nSELECT 1", SqlDialect::PostgreSql)]
    #[case("SELECT 1\n\n/*! UNION ALL */ SELECT 2", SqlDialect::MySql)]
    #[case("SELECT 1 /*! INTO OUTFILE '/tmp/x' */\n\nSELECT 2", SqlDialect::MySql)]
    #[case("SELECT 1\n\n/*M! UNION ALL */ SELECT 2", SqlDialect::MySql)]
    #[case("SELECT 1\n\n/*!50100 UNION ALL */ SELECT 2", SqlDialect::MySql)]
    // The parser stops at END: not one complete statement
    #[case("SELECT 1 LIMIT 1 END\n\nSELECT 2", SqlDialect::Generic)]
    // Blank lines inside parentheses, strings and comments are not boundaries
    #[case("SELECT (1 +\n\n2)", SqlDialect::Generic)]
    #[case("SELECT 'a\n\nb'", SqlDialect::Generic)]
    #[case("SELECT 1 /* a\n\nb */", SqlDialect::Generic)]
    // A single query next to comments only
    #[case("SELECT 1\n\n-- done", SqlDialect::Generic)]
    #[case("-- note\n\nSELECT 1", SqlDialect::Generic)]
    // An incomplete second query keeps the region whole
    #[case("SELECT 1\n\nSELECT * FROM", SqlDialect::PostgreSql)]
    #[case("SELECT 1\n\nSEL", SqlDialect::PostgreSql)]
    // PostgreSQL's bare `TABLE t` is not read by the statement parser
    #[case("TABLE t\n\nSELECT 1", SqlDialect::PostgreSql)]
    // Not a plain query
    #[case("SELECT 1\n\nEXPLAIN SELECT 2", SqlDialect::PostgreSql)]
    #[case("SELECT 1\n\nDELETE FROM t", SqlDialect::PostgreSql)]
    fn blank_lines_do_not_split_what_is_not_plain_queries(
        #[case] buffer: &str,
        #[case] dialect: SqlDialect,
    ) {
        let whole = buffer.trim_end_matches(';');
        assert_eq!(smart(buffer, dialect), vec![whole], "{buffer:?}");
    }

    #[rstest::rstest]
    #[case(
        "select * from orders where status = 'open'\n\nselect count(*) from customers",
        &["select * from orders where status = 'open'", "select count(*) from customers"]
    )]
    #[case(
        "select * from orders where status = 'open'\r\n\r\nselect count(*) from customers",
        &["select * from orders where status = 'open'", "select count(*) from customers"]
    )]
    // Blank lines may hold spaces and tabs
    #[case("SELECT 1\n \t \nSELECT 2", &["SELECT 1", "SELECT 2"])]
    #[case("SELECT 1\r\n  \r\nSELECT 2", &["SELECT 1", "SELECT 2"])]
    #[case("SELECT 1;\n\nSELECT 2\n\nSELECT 3", &["SELECT 1", "SELECT 2", "SELECT 3"])]
    #[case(
        "SELECT 1\n\n-- the second\nSELECT 2",
        &["SELECT 1", "-- the second\nSELECT 2"]
    )]
    #[case(
        "SELECT 1\n\n-- the second\n\nSELECT 2",
        &["SELECT 1", "-- the second\n\nSELECT 2"]
    )]
    #[case("SELECT 'é;ü'\n\nSELECT 'ß'", &["SELECT 'é;ü'", "SELECT 'ß'"])]
    #[case("SELECT 1\n\n\n\nSELECT 2", &["SELECT 1", "SELECT 2"])]
    #[case("SELECT 1 -- one\n\nSELECT 2 -- two", &["SELECT 1 -- one", "SELECT 2 -- two"])]
    #[case("(SELECT 1)\n\nVALUES (2)", &["(SELECT 1)", "VALUES (2)"])]
    #[case(
        "SELECT 1\n\nWITH x AS (SELECT 2) SELECT * FROM x",
        &["SELECT 1", "WITH x AS (SELECT 2) SELECT * FROM x"]
    )]
    #[case("SELECT 1\n\nSELECT 2 UNION SELECT 3", &["SELECT 1", "SELECT 2 UNION SELECT 3"])]
    fn blank_lines_split_plain_queries(#[case] buffer: &str, #[case] expected: &[&str]) {
        assert_eq!(
            smart(buffer, SqlDialect::PostgreSql),
            expected,
            "{buffer:?}"
        );
    }

    #[test]
    fn semicolons_mode_never_splits_on_blank_lines() {
        let buffer = "select 1\n\nselect 2";
        let spans = split_statement_spans_with(buffer, SplitMode::Semicolons);
        assert_eq!(spans.len(), 1);
        assert_eq!(&buffer[spans[0].range.clone()], buffer);
    }

    #[test]
    fn the_cli_splitter_is_unchanged_by_blank_lines() {
        let buffer = "select 1\n\nselect 2; select 3";
        assert_eq!(
            split_statements(buffer),
            vec!["select 1\n\nselect 2", "select 3"]
        );
    }

    #[test]
    fn boundaries_say_how_a_statement_ends() {
        let buffer = "SELECT 1;\n\nSELECT 2\n\nSELECT 3";
        let spans = split_statement_spans_with(buffer, SplitMode::Smart(SqlDialect::Generic));
        let after: Vec<_> = spans.iter().map(|s| s.after).collect();
        assert_eq!(
            after,
            vec![Some(Boundary::Explicit), Some(Boundary::Inferred), None]
        );
        assert_eq!(spans[0].terminator, Some(8));
        assert_eq!(spans[1].terminator, None);
    }

    #[test]
    fn a_comment_after_the_semicolon_stays_with_its_statement() {
        let buffer = "SELECT 1; -- first\n\n-- second\nSELECT 2;";
        for mode in [SplitMode::Semicolons, SplitMode::Smart(SqlDialect::Generic)] {
            let spans = split_statement_spans_with(buffer, mode);
            let texts: Vec<_> = spans.iter().map(|s| &buffer[s.range.clone()]).collect();
            assert_eq!(texts, vec!["SELECT 1", "-- second\nSELECT 2"], "{mode:?}");
        }
        // …but a comment that leads the next statement on the same line is its own
        let buffer = "SELECT 1; /* a */ SELECT 2";
        let spans = split_statement_spans_with(buffer, SplitMode::Semicolons);
        assert_eq!(&buffer[spans[1].range.clone()], "/* a */ SELECT 2");
        let buffer = "SELECT 1; /* a */\nSELECT 2";
        let spans = split_statement_spans_with(buffer, SplitMode::Semicolons);
        assert_eq!(&buffer[spans[1].range.clone()], "SELECT 2");
    }

    #[test]
    fn a_nested_comment_after_a_semicolon_is_never_taken_apart() {
        // The first `*/` closes the inner comment only: `-- */ EXPLAIN` is
        // still inside the outer one, so `DELETE` is not a statement of its own
        // `/*/*/` opens twice: its `*/` overlaps the second opener
        for (buffer, second) in [
            (
                "SELECT 1; /* outer /* inner */ -- */ EXPLAIN\nDELETE FROM users;",
                "/* outer /* inner */ -- */ EXPLAIN\nDELETE FROM users",
            ),
            (
                "SELECT 1; /*/*/ -- */ */ EXPLAIN\nDELETE FROM users;",
                "/*/*/ -- */ */ EXPLAIN\nDELETE FROM users",
            ),
        ] {
            for mode in [
                SplitMode::Semicolons,
                SplitMode::Smart(SqlDialect::PostgreSql),
            ] {
                let spans = split_statement_spans_with(buffer, mode);
                let texts: Vec<_> = spans.iter().map(|s| &buffer[s.range.clone()]).collect();
                assert_eq!(texts, vec!["SELECT 1", second], "{mode:?}");
            }
        }
        // Executable, or nested at a deeper level: also left with the statement
        for buffer in [
            "SELECT 1; /*! DELETE */\nSELECT 2",
            "SELECT 1; /* a /* b */ c */\nSELECT 2",
        ] {
            let spans = split_statement_spans_with(buffer, SplitMode::Semicolons);
            assert!(
                buffer[spans[1].range.clone()].starts_with("/*"),
                "{buffer:?}"
            );
        }
        // A plain one-line block comment still trails its statement
        let buffer = "SELECT 1; /* done */\nSELECT 2";
        let spans = split_statement_spans_with(buffer, SplitMode::Semicolons);
        assert_eq!(&buffer[spans[1].range.clone()], "SELECT 2");
    }

    #[rstest::rstest]
    #[case("/* done */ x", Some(10))]
    #[case("/**/", Some(4))]
    #[case("/* a /* b */ c */", None)]
    #[case("/*/*/ -- */ */", None)]
    #[case("/* never closed", None)]
    #[case("/*/", None)]
    #[case("-- not a block", None)]
    fn only_simple_block_comments_are_measured(#[case] text: &str, #[case] len: Option<usize>) {
        assert_eq!(simple_block_comment_len(text), len, "{text:?}");
    }

    #[test]
    fn dialect_decides_what_parses() {
        // `LIMIT 1, 2` is MySQL only
        let buffer = "SELECT a FROM t LIMIT 1, 2\n\nSELECT 2";
        assert_eq!(smart(buffer, SqlDialect::MySql).len(), 2);
        // A statement the dialect cannot read stays whole, never half-split
        let buffer = "SELECT a FROM t FOR UPDATE\n\nSELECT 2";
        assert_eq!(smart(buffer, SqlDialect::MySql).len(), 1);
    }

    #[rstest::rstest]
    #[case("SELECT 1\n\nSELECT 2", true)]
    #[case("SELECT 1\r\n\r\nSELECT 2", true)]
    #[case("SELECT 1\nSELECT 2", false)]
    #[case("SELECT '1\n\n2'", false)]
    #[case("SELECT (1\n\n)", false)]
    #[case("SELECT 1 /*\n\n*/", false)]
    #[case("SELECT 1 -- x\n\nSELECT 2", true)]
    fn blank_line_separators(#[case] text: &str, #[case] expected: bool) {
        assert_eq!(has_blank_line_separator(text), expected, "{text:?}");
    }

    #[test]
    fn single_statement_parse_needs_the_end_of_the_text() {
        assert!(parses_as_single_statement(
            "SELECT a\n\nFROM t",
            SqlDialect::Generic
        ));
        assert!(!parses_as_single_statement(
            "SELECT 1\n\nSELECT 2",
            SqlDialect::Generic
        ));
        assert!(!parses_as_single_statement(
            "SELECT 1 LIMIT 1 END",
            SqlDialect::Generic
        ));
    }

    #[rstest::rstest]
    #[case("SELECT 1", Some("SELECT"), Some("SELECT"))]
    #[case("  -- comment\n  select 1", Some("select"), Some("select"))]
    #[case("/* block */ INSERT INTO t VALUES (1)", Some("INSERT"), Some("INSERT"))]
    #[case(
        "/* a */ -- b\n WITH c AS (SELECT 1) SELECT * FROM c",
        Some("WITH"),
        Some("WITH")
    )]
    #[case(
        "WITH del AS (DELETE FROM t RETURNING *) SELECT * FROM del",
        Some("WITH"),
        Some("WITH")
    )]
    #[case("(SELECT 1)", None, Some("SELECT"))]
    #[case("  ( /* c */ select 1) union (select 2)", None, Some("select"))]
    #[case("((WITH t AS (SELECT 1) SELECT * FROM t))", None, Some("WITH"))]
    // Fail closed on nested comments, executable comments, unterminated comments, and BOM.
    #[case("/* a /* b */ SELECT */ DELETE FROM t", None, None)]
    #[case("/* a /* b */ DELETE FROM t -- */ SELECT 1", None, None)]
    #[case("/*/*/ SELECT 1", None, None)]
    #[case("/*!50000 SELECT */ DELETE FROM t", None, None)]
    #[case("/*M! EXPLAIN */ DELETE FROM t", None, None)]
    #[case("/* unterminated SELECT 1", None, None)]
    #[case("\u{feff}SELECT 1", None, None)]
    #[case("\u{feff}(SELECT 1)", None, None)]
    #[case("-- only a comment", None, None)]
    #[case("", None, None)]
    // Word boundary: `select_all` is one identifier, not `select`.
    #[case("select_all FROM t", Some("select_all"), Some("select_all"))]
    fn leading_keyword_and_statement_keyword(
        #[case] sql: &str,
        #[case] expected_plain: Option<&str>,
        #[case] expected_statement: Option<&str>,
    ) {
        assert_eq!(leading_keyword(sql), expected_plain, "plain: {sql:?}");
        assert_eq!(
            leading_statement_keyword(sql),
            expected_statement,
            "statement: {sql:?}"
        );
    }
}
