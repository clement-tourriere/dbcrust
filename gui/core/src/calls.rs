//! What a statement of the editor runs when it is a call of a saved query:
//! `name arg1 "arg 2"`, written as in the command line. Pure text (the
//! reading and filling in is `dbcrust_core::named_query`, shared with the
//! command line); the app runs the SQL this returns through its normal
//! path, so the read-only guard, the history and the results see the SQL
//! that runs, never the call.

use crate::statements::{SplitConfig, SplitMode, StatementIndex, strip_leading_comments};
use crate::store::SavedQuery;
use dbcrust_core::named_query::{self, Signature};
use dbcrust_core::sql_buffer::parses_as_single_statement;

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

/// What `text` (one statement as the editor splits them) runs.
pub fn expand_statement(
    text: &str,
    config: SplitConfig,
    callable: &[SavedQuery],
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
    // A region the splitter would have cut at a blank line had its pieces
    // been SQL: a call on a paragraph of its own inside text that does not
    // parse as one statement.
    if let (SplitMode::Smart(dialect), false) = (config.mode, config.unsplit) {
        if !parses_as_single_statement(body, dialect) {
            let mut after_blank = true;
            for line in body.lines() {
                let line = line.trim();
                if line.is_empty() {
                    after_blank = true;
                    continue;
                }
                if after_blank && first_call(line, callable).is_some() {
                    let (name, _) = named_query::parse_call(line).unwrap_or(("", vec![]));
                    return Err(Refused::NotAlone { name: name.into() });
                }
                after_blank = false;
            }
        }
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
        expand_statement(text, SMART, &library())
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
    fn a_call_after_a_blank_line_in_text_that_is_not_one_statement_is_refused() {
        assert_eq!(
            expand("update people set a = 1\n\ncount_people"),
            Err(Refused::NotAlone {
                name: "count_people".into()
            })
        );
        // The same text in `;`-only mode is one statement the database judges.
        assert_eq!(
            expand_statement(
                "update people set a = 1\n\ncount_people",
                SplitConfig::SEMICOLONS,
                &library()
            ),
            Ok(Expanded::Sql)
        );
    }

    #[test]
    fn a_column_named_like_a_saved_query_is_not_a_call() {
        assert_eq!(
            expand("select a,\n\ncount_people\nfrom t"),
            Ok(Expanded::Sql)
        );
    }
}
