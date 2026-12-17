//! Desktop-editor adapter over [`dbcrust_core::completion`].
//!
//! The pure SQL completion engine (tokenizer, clause/table/alias/CTE analysis,
//! candidate ranking and dialect tables) lives in `dbcrust_core::completion`
//! and is shared with the CLI. This module adds only what depends on the
//! desktop app's [`StatementIndex`], [`StatementSeparators`] preference, and
//! saved-query argument-hint detection (`call_before_caret`).

use crate::gui_state::StatementSeparators;
use crate::statements::{SplitConfig, StatementIndex, strip_leading_comments};
use dbcrust_core::database::DatabaseType;
use std::ops::Range;

pub use dbcrust_core::completion::*;

/// How completion splits the buffer of an engine: like running it (MongoDB
/// input is one unit).
pub fn completion_split(
    separators: StatementSeparators,
    db_type: Option<&DatabaseType>,
) -> SplitConfig {
    let unsplit = matches!(db_type, Some(DatabaseType::MongoDB));
    SplitConfig::new(separators, db_type, unsplit)
}

/// The byte range of the statement the caret edits. A caret right after a
/// `;` (or a blank line that ends a statement) starts a fresh, empty
/// statement at the caret: unlike when running, where whitespace after a
/// statement still belongs to it, completion must not offer the previous
/// query's tables and aliases to the next one.
pub fn statement_scope(text: &str, caret: usize, config: SplitConfig) -> Range<usize> {
    if config.unsplit {
        return 0..text.len();
    }
    scope_in(&StatementIndex::new(text, config), caret)
}

/// [`statement_scope`] in a document already split.
fn scope_in(index: &StatementIndex, caret: usize) -> Range<usize> {
    scope_from_spans(
        index.text(),
        index.statements(),
        index.config().unsplit,
        caret,
    )
}

/// [`analyze`] with the user's statement-separator preference.
pub fn analyze_with(
    text: &str,
    caret: usize,
    db_type: Option<&DatabaseType>,
    separators: StatementSeparators,
) -> Option<Plan> {
    let index = StatementIndex::new(text, completion_split(separators, db_type));
    analyze_indexed(&index, caret, db_type)
}

/// [`analyze_with`] over a document already split into statements (the
/// split must follow the engine: see [`completion_split`]).
pub fn analyze_indexed(
    index: &StatementIndex,
    caret: usize,
    db_type: Option<&DatabaseType>,
) -> Option<Plan> {
    analyze_spans(
        index.text(),
        index.statements(),
        index.config().unsplit,
        caret,
        db_type,
    )
}

/// A call being written: the saved query's name and the line it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallLine<'a> {
    pub name: &'a str,
    /// The caret's own line, as a byte range of the text (without the `\n`).
    pub line: Range<usize>,
}

/// The call the caret is writing the arguments of (`table_size |`), where
/// `known` says which names are saved queries: the place for its argument
/// hint instead of a list of SQL words.
///
/// Only the caret's own line counts: the call is on it, the caret is past
/// the name, and the call leads its statement, perhaps after other calls (a
/// block of one call per line). `cnt`, a blank line, then `sel|` is `sel`
/// being typed, not `cnt`'s argument.
pub fn call_before_caret<'a>(
    index: &'a StatementIndex,
    caret: usize,
    known: &dyn Fn(&str) -> bool,
) -> Option<CallLine<'a>> {
    use dbcrust_core::named_query::{is_reserved, parse_call};
    let text = index.text();
    let mut caret = caret.min(text.len());
    while !text.is_char_boundary(caret) {
        caret -= 1;
    }
    let scope = scope_in(index, caret);
    let from = scope.start.min(caret);
    let line_start = text[from..caret].rfind('\n').map_or(from, |n| from + n + 1);
    let lead = text[line_start..caret].trim_start();
    let name = &lead[..lead.find(char::is_whitespace)?];
    if name.is_empty() || name.starts_with("--") || is_reserved(name) || !known(name) {
        return None;
    }
    // What comes before on the way from the statement's start: comments, and
    // calls of the same block; a blank line or any SQL means this line is
    // inside SQL that merely starts with a word that is also a name.
    let prior = strip_leading_comments(&text[from..line_start]);
    for line in prior.lines().map(str::trim) {
        if line.is_empty() {
            return None;
        }
        if line.starts_with("--") {
            continue;
        }
        if !parse_call(line).is_some_and(|(n, _)| known(n)) {
            return None;
        }
    }
    let end = text[caret..].find('\n').map_or(text.len(), |n| caret + n);
    Some(CallLine {
        name,
        line: line_start..end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn call_line(marked: &str) -> Option<(String, String)> {
        let caret = marked.find('|').unwrap();
        let text = marked.replacen('|', "", 1);
        let index = StatementIndex::new(
            &text,
            SplitConfig::new(
                StatementSeparators::default(),
                Some(&DatabaseType::SQLite),
                false,
            ),
        );
        let known = |name: &str| matches!(name, "is_django_migration_applied" | "cnt" | "app");
        call_before_caret(&index, caret, &known)
            .map(|c| (c.name.to_string(), text[c.line].to_string()))
    }

    #[rstest]
    #[case("is_django_migration_applied |", Some(("is_django_migration_applied", "is_django_migration_applied ")))]
    #[case("is_django_migration_applied a|", Some(("is_django_migration_applied", "is_django_migration_applied a")))]
    #[case("is_django_migration_applied|", None)]
    #[case("is_dj|", None)]
    #[case("unknown_name |", None)]
    #[case("select 1; cnt |", Some(("cnt", "cnt ")))]
    #[case("-- note\ncnt |", Some(("cnt", "cnt ")))]
    #[case("cnt a\napp x |", Some(("app", "app x ")))]
    // The caret's own line only: a call above never speaks for the line below.
    #[case("cnt\n\nsel|", None)]
    #[case("cnt\nsel|", None)]
    #[case("cnt\n\n\nsel |", None)]
    #[case("select a,\n\ncnt |", None)]
    #[case("select\n  cnt |", None)]
    // A caret before the end of the line still has the whole line.
    #[case("app x |y z", Some(("app", "app x y z")))]
    fn the_caret_past_a_call_name_finds_its_saved_query(
        #[case] marked: &str,
        #[case] expected: Option<(&str, &str)>,
    ) {
        assert_eq!(
            call_line(marked),
            expected.map(|(a, b)| (a.to_string(), b.to_string())),
            "{marked}"
        );
    }

    #[rstest]
    #[case(StatementSeparators::SemicolonsOnly, Some(DatabaseType::PostgreSQL))]
    #[case(
        StatementSeparators::SemicolonsAndBlankLines,
        Some(DatabaseType::PostgreSQL)
    )]
    #[case(
        StatementSeparators::SemicolonsAndBlankLines,
        Some(DatabaseType::MongoDB)
    )]
    #[case(StatementSeparators::SemicolonsAndBlankLines, None)]
    fn an_index_built_once_analyses_like_the_text(
        #[case] separators: StatementSeparators,
        #[case] db_type: Option<DatabaseType>,
    ) {
        let text = "SELECT 1;\n\nSELECT * FROM orders o\nWHERE o.\n\n-- note\nselect c. from customers c; 'é'";
        let index = StatementIndex::new(text, completion_split(separators, db_type.as_ref()));
        for caret in 0..=text.len() + 1 {
            assert_eq!(
                analyze_indexed(&index, caret, db_type.as_ref()),
                analyze_with(text, caret, db_type.as_ref(), separators),
                "caret {caret}"
            );
        }
    }

    #[test]
    fn statement_scope_matches_gui_separators() {
        let text = "select * from orders o\n\nselect * from customers c where c.id = 1";
        let config = SplitConfig::new(
            StatementSeparators::SemicolonsAndBlankLines,
            Some(&DatabaseType::PostgreSQL),
            false,
        );
        assert_eq!(
            &text[statement_scope(text, text.len(), config)],
            "select * from customers c where c.id = 1"
        );
        assert_eq!(
            &text[statement_scope(text, 10, config)],
            "select * from orders o"
        );
        let blank = text.find("\n\n").unwrap() + 1;
        assert_eq!(&text[statement_scope(text, blank, config)], "");
    }
}
