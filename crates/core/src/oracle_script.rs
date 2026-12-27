//! Oracle SQL and PL/SQL text: the lexer and the statement splitter.
//!
//! The generic splitter ([`crate::sql_buffer`]) is wrong for Oracle, and the
//! read-only guard ([`crate::safety`]) must read a statement the way the server
//! does, so both use this lexer:
//!
//! - `q'[it's; fine]'` and `nq'…'` are one string with a chosen delimiter;
//! - block comments do **not** nest, there is no backslash escape, no `$$`
//!   quoting and no backtick;
//! - a statement ends at `;` or at a line that holds only `/`. PL/SQL (`BEGIN`,
//!   `DECLARE`, `<<label>>`, `CREATE … PROCEDURE|FUNCTION|PACKAGE|TRIGGER|TYPE`,
//!   `WITH FUNCTION|PROCEDURE`) holds `;` of its own and ends only at such a
//!   line or at the end of the text. The `;` is not part of an SQL statement;
//!   the one after PL/SQL's `END` is.

use std::ops::Range;

/// What a [`Token`] is. Whitespace is not a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// A keyword or unquoted name.
    Word,
    /// A number literal, with its `f`/`d` suffix.
    Number,
    /// A `"…"` identifier.
    Quoted,
    /// A `'…'`, `n'…'`, `q'…'` or `nq'…'` string.
    Text,
    /// A `--` or `/* */` comment (hints included).
    Comment,
    /// Any other single character.
    Punct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'a> {
    pub kind: TokenKind,
    pub text: &'a str,
    /// Byte offset of `text` in the input.
    pub start: usize,
}

impl Token<'_> {
    pub fn end(&self) -> usize {
        self.start + self.text.len()
    }

    /// Whether this is the unquoted word `word` (any case).
    pub fn is_word(&self, word: &str) -> bool {
        self.kind == TokenKind::Word && self.text.eq_ignore_ascii_case(word)
    }

    pub fn is_punct(&self, punct: char) -> bool {
        self.kind == TokenKind::Punct && self.text.starts_with(punct)
    }

    /// The name this token spells: an unquoted word, or what is between the
    /// quotes of a quoted identifier.
    pub fn name(&self) -> Option<&str> {
        match self.kind {
            TokenKind::Word => Some(self.text),
            TokenKind::Quoted => Some(self.text.trim_matches('"')),
            _ => None,
        }
    }
}

/// The tokens of `sql`, and what was left open if the text ends inside a
/// string, a quoted identifier or a block comment. The open part is the last
/// token.
pub fn lex(sql: &str) -> (Vec<Token<'_>>, Option<&'static str>) {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut open = None;
    let mut i = 0;
    while i < sql.len() {
        let Some(c) = sql[i..].chars().next() else {
            break;
        };
        if c.is_whitespace() {
            i += c.len_utf8();
            continue;
        }
        let next = bytes.get(i + 1).copied();
        let (kind, end) = if c == '-' && next == Some(b'-') {
            // Only `\n` ends it, as on the server: ending at a lone `\r` would
            // let a quote or `/*` after it hide the lines that follow
            let end = sql[i..].find('\n').map_or(sql.len(), |n| i + n);
            (TokenKind::Comment, end)
        } else if c == '/' && next == Some(b'*') {
            match sql[i + 2..].find("*/") {
                Some(n) => (TokenKind::Comment, i + 2 + n + 2),
                None => {
                    open = Some("comment");
                    (TokenKind::Comment, sql.len())
                }
            }
        } else if let Some(string) = string_at(sql, i) {
            match string {
                Some(end) => (TokenKind::Text, end),
                None => {
                    open = Some("string");
                    (TokenKind::Text, sql.len())
                }
            }
        } else if c == '"' {
            match sql[i + 1..].find('"') {
                Some(n) => (TokenKind::Quoted, i + 1 + n + 1),
                None => {
                    open = Some("quoted identifier");
                    (TokenKind::Quoted, sql.len())
                }
            }
        } else if c.is_ascii_digit() || (c == '.' && next.is_some_and(|b| b.is_ascii_digit())) {
            (TokenKind::Number, number_end(bytes, i))
        } else if c.is_alphabetic() || c == '_' {
            let end = sql[i..]
                .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '#')))
                .map_or(sql.len(), |n| i + n);
            (TokenKind::Word, end)
        } else {
            (TokenKind::Punct, i + c.len_utf8())
        };
        tokens.push(Token {
            kind,
            text: &sql[i..end],
            start: i,
        });
        i = end;
        if starts_a_source_body(&tokens) {
            // Java or JavaScript: its quotes and comments are not SQL's, so it
            // is one piece up to the `/` line that ends it
            let end = slash_line(sql, i);
            let body = sql[i..end].trim_start();
            if !body.is_empty() {
                tokens.push(Token {
                    kind: TokenKind::Text,
                    text: body.trim_end(),
                    start: end - body.len(),
                });
            }
            i = end;
        }
    }
    (tokens, open)
}

/// Whether the last token is the `AS` of `CREATE … JAVA SOURCE` or
/// `CREATE … MLE MODULE`, after which the source text of the module starts.
fn starts_a_source_body(tokens: &[Token<'_>]) -> bool {
    if !tokens.last().is_some_and(|token| token.is_word("as")) {
        return false;
    }
    let Some(create) = tokens.iter().rposition(|token| token.is_word("create")) else {
        return false;
    };
    let mut depth = 0i32;
    for token in &tokens[create..] {
        if token.is_punct('(') {
            depth += 1;
        } else if token.is_punct(')') {
            depth -= 1;
        } else if token.is_punct(';') || token.is_word("using") {
            // another statement, or a body taken from a file or a query
            return false;
        }
    }
    let mut words = tokens[create + 1..]
        .iter()
        .filter(|token| token.kind != TokenKind::Comment)
        .skip_while(|token| is_create_modifier(token));
    depth == 0
        && match words.next() {
            Some(token) if token.is_word("java") => {
                words.next().is_some_and(|next| next.is_word("source"))
            }
            Some(token) if token.is_word("mle") => {
                words.next().is_some_and(|next| next.is_word("module"))
            }
            _ => false,
        }
}

/// The byte where the first line after `from` that holds only `/` has it, or
/// the end of the text.
fn slash_line(sql: &str, from: usize) -> usize {
    sql[from..]
        .match_indices('/')
        .map(|(at, _)| from + at)
        .find(|&at| alone_on_its_line(sql, at))
        .unwrap_or(sql.len())
}

/// A string literal starting at `i`: `Some(Some(end))`, `Some(None)` when it is
/// not closed, `None` when no string starts there.
fn string_at(sql: &str, i: usize) -> Option<Option<usize>> {
    let rest = &sql.as_bytes()[i..];
    let national = usize::from(matches!(rest.first(), Some(b'n' | b'N')));
    let quoting = usize::from(matches!(rest.get(national), Some(b'q' | b'Q')));
    let quote = national + quoting;
    if rest.get(quote) != Some(&b'\'') {
        return None;
    }
    let body = i + quote + 1;
    if quoting == 1 {
        // q'<delimiter>…<closing delimiter>'
        let Some(delimiter) = sql[body..].chars().next().filter(|c| !c.is_whitespace()) else {
            return Some(None);
        };
        let closing = match delimiter {
            '[' => ']',
            '{' => '}',
            '<' => '>',
            '(' => ')',
            other => other,
        };
        let text = body + delimiter.len_utf8();
        let end = format!("{closing}'");
        return Some(sql[text..].find(&end).map(|n| text + n + end.len()));
    }
    // `''` is a quote inside the string
    let mut at = body;
    loop {
        let Some(n) = sql[at..].find('\'') else {
            return Some(None);
        };
        at += n + 1;
        if sql.as_bytes().get(at) == Some(&b'\'') {
            at += 1;
        } else {
            return Some(Some(at));
        }
    }
}

/// Digits, a fraction, an exponent and the `f`/`d` of a binary float.
fn number_end(bytes: &[u8], mut i: usize) -> usize {
    let digits = |bytes: &[u8], mut i: usize| {
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        i
    };
    i = digits(bytes, i);
    if bytes.get(i) == Some(&b'.') {
        i = digits(bytes, i + 1);
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(i + 1), Some(b'+' | b'-')));
        if bytes.get(i + 1 + sign).is_some_and(u8::is_ascii_digit) {
            i = digits(bytes, i + 1 + sign);
        }
    }
    if matches!(bytes.get(i), Some(b'f' | b'F' | b'd' | b'D')) {
        i += 1;
    }
    i
}

/// Whether the statement that starts with these tokens is PL/SQL (comments are
/// skipped): it holds `;` of its own.
pub fn is_plsql(tokens: &[Token<'_>]) -> bool {
    let mut words = tokens.iter().filter(|t| t.kind != TokenKind::Comment);
    let Some(first) = words.next() else {
        return false;
    };
    if first.is_word("begin") || first.is_word("declare") {
        return true;
    }
    if first.is_punct('<') {
        return words.next().is_some_and(|t| t.is_punct('<'));
    }
    let unit = |token: &Token<'_>| {
        ["procedure", "function", "package", "trigger", "type"]
            .iter()
            .any(|word| token.is_word(word))
    };
    if first.is_word("with") {
        return words
            .next()
            .is_some_and(|t| t.is_word("function") || t.is_word("procedure"));
    }
    if !first.is_word("create") {
        return false;
    }
    match words.find(|token| !is_create_modifier(token)) {
        // Java and JavaScript (23ai) bodies are full of `;`
        Some(token) if token.is_word("java") => true,
        Some(token) if token.is_word("mle") => words.next().is_some_and(|t| t.is_word("module")),
        Some(token) => unit(token),
        None => false,
    }
}

/// What may stand between `CREATE` and the kind of thing it creates.
fn is_create_modifier(token: &Token<'_>) -> bool {
    [
        "or",
        "replace",
        "editionable",
        "noneditionable",
        // `CREATE OR REPLACE AND COMPILE NOFORCE JAVA SOURCE …`
        "and",
        "resolve",
        "compile",
        "force",
        "noforce",
    ]
    .iter()
    .any(|word| token.is_word(word))
}

/// The `;` that ends a `WITH FUNCTION … SELECT …;` query: the unit is read to
/// its `/` line like PL/SQL, but it is an SQL statement and the server refuses
/// the `;`.
fn query_terminator(tokens: &[Token<'_>]) -> Option<usize> {
    let mut words = tokens.iter().filter(|t| t.kind != TokenKind::Comment);
    if !words.next().is_some_and(|t| t.is_word("with")) || !is_plsql(tokens) {
        return None;
    }
    words
        .next_back()
        .filter(|t| t.is_punct(';'))
        .map(|t| t.start)
}

/// Whether the `/` at byte `at` is alone on its line.
fn alone_on_its_line(sql: &str, at: usize) -> bool {
    // a `\r\n` line keeps its `\r`, which `trim` removes
    let before = sql[..at].rsplit('\n').next().unwrap_or_default();
    let after = sql[at + 1..].split('\n').next().unwrap_or_default();
    before.trim().is_empty() && after.trim().is_empty()
}

/// One statement of a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// What to send: with its leading comments, without surrounding blanks and
    /// without the `;` or `/` that ends it.
    pub range: Range<usize>,
    /// Byte offset of that `;` or `/`; `None` at the end of the text.
    pub terminator: Option<usize>,
}

/// The statements of `sql`. Pieces with nothing but comments are dropped; text
/// that ends inside a string or a comment belongs to the last statement.
pub fn statements(sql: &str) -> Vec<Statement> {
    let (tokens, _) = lex(sql);
    let mut found = Vec::new();
    // Byte and token index where the current statement starts
    let (mut start, mut first) = (0, 0);
    let mut push = |from: usize, to: usize, code: bool, terminator: Option<usize>| {
        if !code {
            return;
        }
        let piece = &sql[from..to];
        let lead = piece.len() - piece.trim_start().len();
        found.push(Statement {
            range: from + lead..from + piece.trim_end().len(),
            terminator,
        });
    };
    let has_code = |tokens: &[Token<'_>]| tokens.iter().any(|t| t.kind != TokenKind::Comment);
    for (n, token) in tokens.iter().enumerate() {
        let slash = token.is_punct('/') && alone_on_its_line(sql, token.start);
        let semicolon = token.is_punct(';') && !is_plsql(&tokens[first..n]);
        if slash || semicolon {
            let end = query_terminator(&tokens[first..n]).unwrap_or(token.start);
            push(start, end, has_code(&tokens[first..n]), Some(token.start));
            (start, first) = (token.end(), n + 1);
        }
    }
    let end = query_terminator(&tokens[first..]).unwrap_or(sql.len());
    push(start, end, has_code(&tokens[first..]), None);
    found
}

/// [`statements`] as text.
pub fn split_script(sql: &str) -> Vec<String> {
    statements(sql)
        .into_iter()
        .map(|statement| sql[statement.range].to_string())
        .collect()
}

/// `sql` with each comment replaced by a space and the line breaks it held;
/// `None` ("cannot tell") when the text ends inside a string, a name or a
/// comment, or a `--` comment holds a break an editor shows as a new line
/// although Oracle does not end the comment there.
pub fn without_comments(sql: &str) -> Option<String> {
    let (tokens, open) = lex(sql);
    if open.is_some() {
        return None;
    }
    let mut out = String::with_capacity(sql.len());
    let mut copied = 0;
    for token in tokens.iter().filter(|t| t.kind == TokenKind::Comment) {
        if token.text.starts_with("--") {
            let mut comment = token.text;
            // the `\r` of a `\r\n` is the end of the line, not a break in it
            if sql[token.end()..].starts_with('\n') {
                comment = comment.strip_suffix('\r').unwrap_or(comment);
            }
            if comment.contains(['\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}']) {
                return None;
            }
        }
        out.push_str(&sql[copied..token.start]);
        out.push(' ');
        out.extend(token.text.chars().filter(|c| *c == '\n'));
        copied = token.end();
    }
    out.push_str(&sql[copied..]);
    Some(out)
}

/// Whether the REPL can submit `buffer`: no string or comment is left open, and
/// PL/SQL has had its closing `/` line.
pub fn is_buffer_complete(buffer: &str) -> bool {
    let trimmed = buffer.trim();
    if trimmed.is_empty() || trimmed.starts_with('\\') || trimmed.starts_with("??") {
        return true;
    }
    if lex(buffer).1.is_some() {
        return false;
    }
    !statements(buffer).last().is_some_and(|last| {
        last.terminator.is_none() && is_plsql(&lex(&buffer[last.range.clone()]).0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module's source has its own quotes and comments.
    #[test]
    fn a_source_body_ends_at_its_slash_line_only() {
        for unit in [
            "CREATE JAVA SOURCE NAMED \"Demo\" AS public class Demo {\n  // don't split here\n  int n;\n}",
            "CREATE OR REPLACE MLE MODULE m LANGUAGE JAVASCRIPT AS\n// it's here\nexport const a = '/';\n",
            "create and compile java source named d as\n/* open ' */ class D {}",
        ] {
            let script = format!("{unit}\n/\nSELECT 1 FROM dual;\n");
            assert_eq!(
                split_script(&script),
                [unit.trim_end(), "SELECT 1 FROM dual"],
                "{unit}"
            );
        }
        // a body taken from a query is SQL
        assert_eq!(
            split_script(
                "CREATE JAVA CLASS USING BLOB (select b as x from t);\n/\nselect 2 from dual"
            )
            .len(),
            2
        );
    }
    use rstest::rstest;

    #[rstest]
    #[case("SELECT 1 FROM dual", &["SELECT 1 FROM dual"])]
    #[case("SELECT 1 FROM dual;", &["SELECT 1 FROM dual"])]
    #[case("SELECT 1 FROM dual; SELECT 2 FROM dual;", &["SELECT 1 FROM dual", "SELECT 2 FROM dual"])]
    #[case("SELECT 1 FROM dual\n/\nSELECT 2 FROM dual", &["SELECT 1 FROM dual", "SELECT 2 FROM dual"])]
    #[case("SELECT 1 FROM dual;\n/", &["SELECT 1 FROM dual"])]
    #[case("SELECT 4 / 2 FROM dual", &["SELECT 4 / 2 FROM dual"])]
    // strings, identifiers and comments hide `;`
    #[case("SELECT 'a;b' FROM dual", &["SELECT 'a;b' FROM dual"])]
    #[case("SELECT 'it''s;' FROM dual", &["SELECT 'it''s;' FROM dual"])]
    #[case("SELECT q'[it's; fine]' FROM dual", &["SELECT q'[it's; fine]' FROM dual"])]
    #[case("SELECT Q'{a';}' x, nq'<b';>', q'!c';!' FROM dual", &["SELECT Q'{a';}' x, nq'<b';>', q'!c';!' FROM dual"])]
    #[case("SELECT N'a;' FROM dual", &["SELECT N'a;' FROM dual"])]
    #[case("SELECT \"a;b\" FROM t", &["SELECT \"a;b\" FROM t"])]
    #[case("SELECT 1 -- a; b\nFROM dual", &["SELECT 1 -- a; b\nFROM dual"])]
    #[case("SELECT /* ; */ 1 FROM dual", &["SELECT /* ; */ 1 FROM dual"])]
    // block comments do not nest: the second statement is real
    #[case("SELECT 1 /* /* */; DELETE FROM t", &["SELECT 1 /* /* */", "DELETE FROM t"])]
    // no backslash escape
    #[case("SELECT '\\'; DELETE FROM t", &["SELECT '\\'", "DELETE FROM t"])]
    // `/` inside a string or comment is no terminator
    #[case("SELECT '\n/\n' FROM dual", &["SELECT '\n/\n' FROM dual"])]
    #[case("SELECT /*\n/\n*/ 1 FROM dual", &["SELECT /*\n/\n*/ 1 FROM dual"])]
    // only comments: nothing to run
    #[case("-- nothing", &[])]
    #[case("SELECT 1 FROM dual; -- done", &["SELECT 1 FROM dual"])]
    #[case(";;\n/\n", &[])]
    fn sql_statements(#[case] script: &str, #[case] expected: &[&str]) {
        assert_eq!(split_script(script), expected);
    }

    #[rstest]
    #[case("BEGIN p(1); q; END;")]
    #[case("DECLARE x NUMBER; BEGIN x := 1; END;")]
    #[case("<<main>> BEGIN NULL; END;")]
    #[case("-- note\nbegin null; end;")]
    #[case("CREATE PROCEDURE p IS BEGIN NULL; END;")]
    #[case("create or replace editionable package body p as x number; end;")]
    #[case("CREATE OR REPLACE TRIGGER t BEFORE INSERT ON x BEGIN NULL; END;")]
    #[case("CREATE TYPE ty AS OBJECT (a NUMBER);")]
    #[case("WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; SELECT f FROM dual")]
    fn plsql_holds_its_semicolons(#[case] block: &str) {
        assert_eq!(split_script(block), [block]);
        // and ends at a `/` line
        let script = format!("{block}\n/\nSELECT 1 FROM dual;");
        assert_eq!(split_script(&script), [block, "SELECT 1 FROM dual"]);
    }

    #[test]
    fn a_line_comment_ends_at_a_newline_only() {
        let (tokens, open) = lex("SELECT 1 -- a\r/*\nFROM dual");
        assert_eq!(open, None);
        let words: Vec<_> = tokens
            .iter()
            .filter(|t| t.kind != TokenKind::Comment)
            .map(|t| t.text)
            .collect();
        assert_eq!(words, ["SELECT", "1", "FROM", "dual"]);
        // nor does a lone `\r` put a `/` on a line of its own
        assert_eq!(split_script("SELECT 4\r/\r2 FROM dual").len(), 1);
        assert_eq!(split_script("SELECT 1\r\n/\r\nSELECT 2").len(), 2);
    }

    #[rstest]
    #[case("CREATE JAVA SOURCE NAMED \"A\" AS public class A { int f() { return 1; } }")]
    #[case("CREATE OR REPLACE AND COMPILE NOFORCE JAVA SOURCE NAMED \"A\" AS class A { int x; }")]
    #[case("CREATE OR REPLACE MLE MODULE m LANGUAGE JAVASCRIPT AS let a = 1; export { a };")]
    fn java_and_javascript_sources_hold_their_semicolons(#[case] unit: &str) {
        let script = format!("{unit}\n/\nSELECT 1 FROM dual");
        assert_eq!(split_script(&script), [unit, "SELECT 1 FROM dual"]);
    }

    #[test]
    fn a_with_function_query_loses_its_final_semicolon() {
        let query = "WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; SELECT f FROM dual";
        for script in [
            format!("{query};"),
            format!("{query};\n/\n"),
            format!("{query}; -- done\n/"),
        ] {
            assert_eq!(split_script(&script), [query], "{script:?}");
        }
    }

    #[rstest]
    #[case("CREATE TABLE t (a NUMBER); CREATE VIEW v AS SELECT a FROM t", 2)]
    #[case("CREATE OR REPLACE VIEW v AS SELECT 1 a FROM dual; SELECT a FROM v", 2)]
    #[case(
        "WITH a AS (SELECT 1 x FROM dual) SELECT x FROM a; SELECT 2 FROM dual",
        2
    )]
    #[case("COMMIT; ROLLBACK", 2)]
    fn ordinary_ddl_is_not_plsql(#[case] script: &str, #[case] count: usize) {
        assert_eq!(split_script(script).len(), count);
    }

    #[rstest]
    #[case("SELECT 1", true)]
    #[case("SELECT 'open", false)]
    #[case("SELECT q'[it's", false)]
    #[case("SELECT /* open", false)]
    #[case("SELECT \"open", false)]
    #[case("BEGIN", false)]
    #[case("BEGIN NULL; END;", false)]
    #[case("BEGIN NULL; END;\n/", true)]
    #[case("SELECT 1 FROM dual; BEGIN", false)]
    #[case("\\dt", true)]
    #[case("", true)]
    fn when_the_repl_may_submit(#[case] buffer: &str, #[case] complete: bool) {
        assert_eq!(is_buffer_complete(buffer), complete, "{buffer:?}");
    }

    #[test]
    fn statements_name_their_terminators() {
        let script = "SELECT 1; SELECT 2\n/\n";
        let found = statements(script);
        assert_eq!(found[0].terminator, Some(8));
        assert_eq!(&script[found[1].range.clone()], "SELECT 2");
        assert_eq!(found[1].terminator, Some(19));
    }

    #[test]
    fn comments_are_removed_and_their_lines_kept() {
        assert_eq!(
            without_comments("SELECT 1 -- a\n/* b\nc */ FROM q'[--]'").as_deref(),
            Some("SELECT 1  \n \n FROM q'[--]'")
        );
        assert_eq!(without_comments("SELECT /* open"), None);
    }

    #[test]
    fn a_number_ends_before_a_name() {
        let kinds: Vec<_> = lex("1for .5e2 3fx").0.iter().map(|t| t.text).collect();
        assert_eq!(kinds, ["1f", "or", ".5e2", "3f", "x"]);
    }

    #[rstest]
    #[case::unix("SELECT 1 -- a\nFROM dual", Some("SELECT 1  \nFROM dual"))]
    #[case::windows("SELECT 1 -- a\r\nFROM dual", Some("SELECT 1  \nFROM dual"))]
    #[case::lone_return("DELETE FROM t -- a\r\rcount_people", None)]
    #[case::separator("DELETE FROM t -- a\u{2028}count_people", None)]
    fn comments_an_editor_reads_otherwise_are_not_removed(
        #[case] sql: &str,
        #[case] stripped: Option<&str>,
    ) {
        assert_eq!(without_comments(sql).as_deref(), stripped);
    }
}
