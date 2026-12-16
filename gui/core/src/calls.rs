//! What a statement of the editor runs when it is a call of a saved query:
//! `name arg1 "arg 2"`, written as in the command line. Pure text (the
//! reading and filling in is `dbcrust_core::named_query`, shared with the
//! command line); the app runs the SQL this returns through its normal
//! path, so the read-only guard, the history and the results see the SQL
//! that runs, never the call.

use crate::statements::{
    SplitConfig, SplitMode, SqlDialect, StatementIndex, strip_leading_comments,
};
use crate::store::SavedQuery;
use dbcrust_core::database::DatabaseType;
use dbcrust_core::named_query::{self, Signature};
use dbcrust_core::sql_buffer::{ParagraphVerdict, judge_paragraphs};

/// What a statement stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expanded {
    /// Not a call: run the text as it is.
    Sql,
    /// One or more calls: the statements to run, in order, each with the
    /// saved query it came from.
    Calls(Vec<Step>),
}

/// One statement a call stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// The saved query it comes from.
    pub name: String,
    /// The SQL to run.
    pub sql: String,
}

/// A call that cannot run; nothing is sent to the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// A wrong number of arguments. `message` is `CallError::message`; `sql`
    /// the saved text.
    Arguments { message: String, sql: String },
    /// A call shares its statement with other text.
    NotAlone { name: String },
}

/// The first content line of `body` (not blank, not a `--` comment) as a
/// call of a query of `callable`.
fn first_call<'a>(body: &'a str, callable: &[SavedQuery]) -> Option<&'a str> {
    let line = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("--"))?;
    let (name, _) = named_query::parse_call(line)?;
    callable.iter().any(|q| q.name == name).then_some(name)
}

/// The name of the first call that starts a paragraph of `body`.
fn paragraph_call(body: &str, callable: &[SavedQuery]) -> Option<String> {
    let mut after_blank = true;
    // Text came before the line (a paragraph that goes on with it is not a call).
    let mut seen = false;
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() {
            after_blank = true;
            continue;
        }
        // A comment line between the blank line and the call does not hide it
        if line.starts_with("--") {
            continue;
        }
        if after_blank && !(seen && named_query::continues_sql(line)) {
            if let Some(name) = first_call(line, callable) {
                return Some(name.to_string());
            }
        }
        after_blank = false;
        seen = true;
    }
    None
}

/// What `text` (one statement as the editor splits them) runs, on an engine
/// of `db_type`. Whatever the splitting did or did not do, text that is not a
/// call goes through [`named_query::glued_call`] last: SQL holding a call
/// paragraph next to a write never comes back as [`Expanded::Sql`].
pub fn expand_statement(
    text: &str,
    config: SplitConfig,
    callable: &[SavedQuery],
    db_type: &DatabaseType,
) -> Result<Expanded, Refused> {
    let body = strip_leading_comments(text).trim();
    let known = |name: &str| callable.iter().any(|q| q.name == name);
    if let Some(calls) = named_query::parse_call_block(body, &known) {
        let mut steps = Vec::new();
        for (name, args) in calls {
            let Some(saved) = callable.iter().find(|q| q.name == name) else {
                continue;
            };
            let sql = named_query::expand(&saved.query, &args).map_err(|e| Refused::Arguments {
                message: e.message(name, &Signature::of(&saved.query)),
                sql: saved.query.clone(),
            })?;
            // The saved text may hold several statements; what it expands to
            // is never looked at for calls again (no recursion).
            steps.extend(
                StatementIndex::new(&sql, config)
                    .all(0..0)
                    .into_iter()
                    .map(|piece| Step {
                        name: name.to_string(),
                        sql: piece.sql,
                    }),
            );
        }
        return Ok(Expanded::Calls(steps));
    }
    if let Some(name) = first_call(body, callable) {
        return Err(Refused::NotAlone { name: name.into() });
    }
    // Paragraphs of text that is not a block of calls, one of them a call
    // (the splitter cuts these into statements before they get here; this is
    // the same judgement for the engines and modes that did not).
    if !config.unsplit {
        let dialect = match config.mode {
            SplitMode::Smart(dialect) => dialect,
            // No engine to ask: PostgreSQL's parser is the strictest, so a
            // paragraph it cannot read is left to the database to judge.
            SplitMode::Semicolons => SqlDialect::PostgreSql,
        };
        let is_call = |piece: &str| named_query::parse_call_block(piece, &known).is_some();
        match judge_paragraphs(body, &(0..body.len()), dialect, &is_call) {
            ParagraphVerdict::Split(_) | ParagraphVerdict::Refused => {
                let name = paragraph_call(body, callable)
                    .or_else(|| named_query::glued_call(text, db_type, &known))
                    .unwrap_or_default();
                return Err(Refused::NotAlone { name });
            }
            ParagraphVerdict::OneStatement | ParagraphVerdict::NoCalls => {}
        }
    }
    // The barrier: the text exactly as it will be sent, with no size limit
    // and no early exit above it (the judgement just made is a convenience).
    if let Some(name) = named_query::glued_call(text, db_type, &known) {
        return Err(Refused::NotAlone { name });
    }
    Ok(Expanded::Sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::statements::SqlDialect;
    use dbcrust_app::config::NamedQueryScope;

    fn saved(name: &str, query: &str) -> SavedQuery {
        SavedQuery {
            key: format!("global::{name}"),
            name: name.into(),
            query: query.into(),
            scope: NamedQueryScope::Global,
            description: None,
            created_at: None,
        }
    }

    fn library() -> Vec<SavedQuery> {
        vec![
            saved(
                "is_django_migration_applied",
                "select applied from django_migrations where app = '$1' and name like '$2%'",
            ),
            saved("count_people", "select count(*) from people"),
            saved("two_steps", "select 1; select 2"),
            saved("select", "select 'shadowed'"),
        ]
    }

    const SMART: SplitConfig = SplitConfig {
        mode: SplitMode::Smart(SqlDialect::Generic),
        unsplit: false,
    };

    fn expand(text: &str) -> Result<Expanded, Refused> {
        expand_statement(text, SMART, &library(), &DatabaseType::PostgreSQL)
    }

    fn calls(steps: &[(&str, &str)]) -> Result<Expanded, Refused> {
        Ok(Expanded::Calls(
            steps
                .iter()
                .map(|(name, sql)| Step {
                    name: name.to_string(),
                    sql: sql.to_string(),
                })
                .collect(),
        ))
    }

    #[test]
    fn plain_sql_is_not_a_call() {
        assert_eq!(expand("select * from people"), Ok(Expanded::Sql));
        assert_eq!(expand("unknown_name 1 2"), Ok(Expanded::Sql));
        assert_eq!(expand(""), Ok(Expanded::Sql));
    }

    #[test]
    fn a_reserved_word_is_sql_even_when_a_saved_query_has_its_name() {
        assert_eq!(expand("select 1"), Ok(Expanded::Sql));
        assert_eq!(expand("SELECT * from t"), Ok(Expanded::Sql));
    }

    #[test]
    fn a_call_is_filled_with_its_arguments() {
        assert_eq!(
            expand(r#"is_django_migration_applied "accounts_core" "001""#),
            calls(&[(
                "is_django_migration_applied",
                "select applied from django_migrations where app = 'accounts_core' and name like '001%'"
            )])
        );
        assert_eq!(
            expand("count_people;"),
            calls(&[("count_people", "select count(*) from people")])
        );
    }

    #[test]
    fn a_leading_comment_does_not_hide_a_call() {
        assert_eq!(
            expand("-- how many\ncount_people"),
            calls(&[("count_people", "select count(*) from people")])
        );
        assert_eq!(
            expand("/* c */ count_people"),
            calls(&[("count_people", "select count(*) from people")])
        );
    }

    #[test]
    fn several_call_lines_run_in_order() {
        assert_eq!(
            expand("count_people\ncount_people"),
            calls(&[
                ("count_people", "select count(*) from people"),
                ("count_people", "select count(*) from people")
            ])
        );
    }

    #[test]
    fn a_saved_query_of_two_statements_is_two_statements() {
        assert_eq!(
            expand("two_steps"),
            calls(&[("two_steps", "select 1"), ("two_steps", "select 2")])
        );
    }

    #[test]
    fn a_wrong_number_of_arguments_is_refused_with_the_saved_sql() {
        let Err(Refused::Arguments { message, sql }) =
            expand(r#"is_django_migration_applied "accounts_core""#)
        else {
            panic!("a refusal expected")
        };
        assert_eq!(
            message,
            "is_django_migration_applied needs 2 arguments, got 1. Usage: is_django_migration_applied <$1> <$2>"
        );
        assert!(sql.starts_with("select applied"));
        let Err(Refused::Arguments { message, .. }) = expand("count_people 3") else {
            panic!("a refusal expected")
        };
        assert_eq!(message, "count_people takes no arguments, got 1.");
    }

    #[test]
    fn a_call_followed_by_sql_is_refused() {
        assert_eq!(
            expand("count_people\nselect 2"),
            Err(Refused::NotAlone {
                name: "count_people".into()
            })
        );
    }

    #[test]
    fn a_call_after_a_blank_line_beside_a_write_is_refused_in_both_modes() {
        for text in [
            "update people set a = 1\n\ncount_people",
            "delete from people\n\ncount_people",
            "count_people\n\ndelete from people",
        ] {
            for config in [SMART, SplitConfig::SEMICOLONS] {
                assert_eq!(
                    expand_statement(text, config, &library(), &DatabaseType::PostgreSQL),
                    Err(Refused::NotAlone {
                        name: "count_people".into()
                    }),
                    "{text:?}"
                );
            }
        }
    }

    /// `select 1` / blank / `count_people` is valid SQL (an alias), so the
    /// old check let it through as one statement.
    #[test]
    fn a_call_after_a_blank_line_beside_a_read_is_not_one_statement() {
        let text = "select 1\n\ncount_people";
        assert!(dbcrust_core::sql_buffer::parses_as_single_statement(
            text,
            SqlDialect::Generic
        ));
        for config in [SMART, SplitConfig::SEMICOLONS] {
            assert_eq!(
                expand_statement(text, config, &library(), &DatabaseType::PostgreSQL),
                Err(Refused::NotAlone {
                    name: "count_people".into()
                })
            );
        }
    }

    #[test]
    fn a_call_between_the_halves_of_a_statement_is_part_of_it() {
        let postgres = SplitConfig {
            mode: SplitMode::Smart(SqlDialect::PostgreSql),
            unsplit: false,
        };
        for config in [postgres, SplitConfig::SEMICOLONS] {
            assert_eq!(
                expand_statement(
                    "select a,\n\ncount_people\n\nfrom t",
                    config,
                    &library(),
                    &DatabaseType::PostgreSQL
                ),
                Ok(Expanded::Sql)
            );
        }
    }

    #[test]
    fn a_column_named_like_a_saved_query_is_not_a_call() {
        assert_eq!(
            expand("select a,\n\ncount_people\nfrom t"),
            Ok(Expanded::Sql)
        );
    }

    /// Whatever the splitting did or did not do, text with a call paragraph
    /// next to a write never comes back as SQL to send.
    #[test]
    fn a_write_next_to_a_call_paragraph_is_never_sql_in_any_mode() {
        use crate::statements::SplitMode;
        let big = format!(
            "delete from people returning id\n{}\ncount_people",
            " ".repeat(262_144)
        );
        let texts = [
            "delete from people returning id\n\ncount_people",
            "delete from people returning id\n\n/* note */\n\ncount_people",
            "delete from people returning id\n\n/*! note */\n\ncount_people",
            "delete from people returning id\n\ncount_people; -- note",
            big.as_str(),
        ];
        let configs = [
            SMART,
            SplitConfig {
                mode: SplitMode::Semicolons,
                unsplit: false,
            },
            SplitConfig {
                mode: SplitMode::Smart(SqlDialect::Sqlite),
                unsplit: true,
            },
        ];
        for config in configs {
            for text in texts {
                for db in [
                    DatabaseType::PostgreSQL,
                    DatabaseType::SQLite,
                    DatabaseType::MySQL,
                ] {
                    assert_eq!(
                        expand_statement(text, config, &library(), &db),
                        Err(Refused::NotAlone {
                            name: "count_people".into()
                        }),
                        "{config:?} {db:?} {:?}",
                        &text[..40]
                    );
                }
            }
        }
    }

    /// v0.40.0 filled `$100`: any position the arguments cover.
    #[test]
    fn the_hundredth_argument_is_filled_and_a_missing_one_is_refused() {
        let wide = vec![saved("wide", "select $1, $100")];
        let hundred = (1..=100)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            expand_statement(
                &format!("wide {hundred}"),
                SMART,
                &wide,
                &DatabaseType::SQLite
            ),
            Ok(Expanded::Calls(vec![Step {
                name: "wide".into(),
                sql: "select 1, 100".into()
            }]))
        );
        let Err(Refused::Arguments { message, .. }) =
            expand_statement("wide 1 2 3", SMART, &wide, &DatabaseType::SQLite)
        else {
            panic!("refused")
        };
        assert!(message.contains("needs 100 arguments, got 3"), "{message}");
    }

    /// A saved query named like a clause is a call alone in its region, and
    /// the rest of the statement after other text, in every mode.
    #[test]
    fn a_saved_query_named_like_a_clause_is_not_a_call_after_other_text() {
        let clauses = vec![
            saved("order", "select '$1', '$2'"),
            saved("where", "select '$1'"),
            saved("count_people", "select count(*) from people"),
        ];
        let semicolons = SplitConfig {
            mode: SplitMode::Semicolons,
            unsplit: false,
        };
        for config in [SMART, semicolons] {
            for text in [
                "select * from people\n\norder by id",
                "select * from people\n\n-- sorted\nORDER by id",
                "delete from t\n\nwhere id = 1",
                "count_people\n\norder 1 2",
            ] {
                let got = expand_statement(text, config, &clauses, &DatabaseType::PostgreSQL);
                if text.starts_with("count_people") {
                    // a call then a clause: not two calls, and never sent as SQL
                    assert!(
                        got.is_err() || got == Ok(Expanded::Sql),
                        "{text:?}: {got:?}"
                    );
                    assert!(
                        !matches!(&got, Ok(Expanded::Calls(steps)) if steps.len() == 2),
                        "{text:?}"
                    );
                } else {
                    assert_eq!(got, Ok(Expanded::Sql), "{text:?}");
                }
            }
            // alone in its region it is still the call
            assert_eq!(
                expand_statement("order 1 2", config, &clauses, &DatabaseType::PostgreSQL),
                calls(&[("order", "select '1', '2'")])
            );
        }
    }
}
