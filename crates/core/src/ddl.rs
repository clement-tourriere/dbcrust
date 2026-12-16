//! Table listing and `CREATE TABLE` DDL rendering, shared by the `\ddl`
//! command, the AI assistant's schema context, and the desktop app.
//!
//! Neither needs the AI stack, so they live here: a build without the `ai`
//! feature still has `\ddl`.

use crate::database::DatabaseType;
use crate::ident::{is_default_schema, quote_identifier};
use crate::model::{IndexInfo, TableDetails};
use async_trait::async_trait;

/// The two catalog lookups [`collect_table_names`] needs; implemented by the
/// session type (`Database`) and by the AI assistant's session trait adapter.
///
/// `?Send` like the AI session: callers await these while holding the
/// session's `std::sync::Mutex` guard, so the futures never cross threads.
#[async_trait(?Send)]
pub trait TableCatalog {
    /// Schema names.
    async fn catalog_schemas(&mut self) -> Result<Vec<String>, Box<dyn std::error::Error>>;

    /// Table and view names, optionally restricted to one schema.
    async fn catalog_tables(
        &mut self,
        schema_filter: Option<&str>,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>>;
}

/// Collect the table list for AI context and `\ddl`. PostgreSQL with non-public schemas gets
/// schema-qualified names (`schema.table`); public tables and every other backend
/// stay unqualified — and the per-schema round-trips are skipped entirely when
/// there is nothing to disambiguate. Shared by the `??` schema context, the
/// `???` seed, and the `\ddl` command so all describe non-public tables correctly.
pub async fn collect_table_names(
    db: &mut dyn TableCatalog,
    db_type: &DatabaseType,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    if !matches!(db_type, DatabaseType::PostgreSQL) {
        return db.catalog_tables(None).await;
    }

    let schemas = db.catalog_schemas().await.unwrap_or_default();
    if !schemas.iter().any(|s| s != "public") {
        // Only the default schema — bare names, a single round-trip.
        return db.catalog_tables(None).await;
    }

    let mut entries = Vec::new();
    for schema in &schemas {
        let tables = db.catalog_tables(Some(schema)).await.unwrap_or_default();
        for table in tables {
            if schema == "public" {
                entries.push(table);
            } else {
                entries.push(format!("{schema}.{table}"));
            }
        }
    }
    Ok(entries)
}

/// Options controlling [`format_table_ddl_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DdlOptions {
    /// Append `-- Referenced by: ...` lines when incoming foreign keys exist.
    pub include_referenced_by: bool,
    /// Terminate the output with a trailing newline.
    pub trailing_newline: bool,
}

/// The text between the first `(` at or after `from` and its matching `)`,
/// plus the byte index just past the `)`.
pub fn balanced_group(text: &str, from: usize) -> Option<(String, usize)> {
    let open = text.get(from..)?.find('(')? + from;
    let mut depth = 0usize;
    let mut in_quote: Option<char> = None;
    for (offset, c) in text[open..].char_indices() {
        match (in_quote, c) {
            (Some(quote), c) if c == quote => in_quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'' | '`') => in_quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let end = open + offset;
                    return Some((text[open + 1..end].to_string(), end + 1));
                }
            }
            _ => {}
        }
    }
    None
}

/// Split on commas outside parentheses and quotes; identifiers lose their
/// surrounding quotes.
pub fn split_top_level(list: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_quote: Option<char> = None;
    let mut current = String::new();
    for c in list.chars() {
        match (in_quote, c) {
            (Some(quote), c) if c == quote => {
                in_quote = None;
                current.push(c);
            }
            (Some(_), _) => current.push(c),
            (None, '"' | '\'' | '`') => {
                in_quote = Some(c);
                current.push(c);
            }
            (None, '(') => {
                depth += 1;
                current.push(c);
            }
            (None, ')') => {
                depth = depth.saturating_sub(1);
                current.push(c);
            }
            (None, ',') if depth == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(c),
        }
    }
    parts.push(current);
    parts
        .into_iter()
        .map(|part| unquote_identifier(part.trim()))
        .filter(|part| !part.is_empty())
        .collect()
}

fn unquote_identifier(text: &str) -> String {
    for quote in ['"', '`'] {
        if let Some(inner) = text
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner.replace(&format!("{quote}{quote}"), &quote.to_string());
        }
    }
    text.to_string()
}

/// The definition of a SQLite index: its column list, or the `CREATE INDEX`
/// text as SQLite stored it when a column list would say something else (a
/// partial index, or one on an expression, whose columns have no name).
pub fn sqlite_index_definition(
    columns: &[Option<String>],
    partial: bool,
    stored_sql: Option<&str>,
) -> String {
    let stored_sql = stored_sql.map(str::trim).filter(|sql| !sql.is_empty());
    match stored_sql {
        Some(sql) if partial || columns.iter().any(Option::is_none) => sql.to_string(),
        _ => {
            let names: Vec<&str> = columns.iter().flatten().map(String::as_str).collect();
            format!("({})", names.join(", "))
        }
    }
}

/// Column names of an index, from its `definition` (a full `CREATE INDEX`
/// statement on PostgreSQL, `(a, b)` elsewhere). Expressions stay verbatim.
pub fn index_columns(index: &IndexInfo) -> Vec<String> {
    let definition = index.definition.as_str();
    let lower = definition.to_ascii_lowercase();
    let from = lower
        .find(" using ")
        .map(|at| at + " using ".len())
        .unwrap_or(0);
    balanced_group(definition, from)
        .map(|(list, _)| split_top_level(&list))
        .unwrap_or_default()
}

/// Reconstruct readable `CREATE TABLE` DDL (columns, primary key, unique,
/// foreign keys, check constraints) followed by `CREATE INDEX` statements,
/// fallback index comments when an engine reports an unparseable definition,
/// and optionally `-- Referenced by:` lines.
pub fn format_table_ddl_with_options(
    details: &TableDetails,
    db_type: &DatabaseType,
    options: DdlOptions,
) -> String {
    let table = quote_identifier(db_type, &details.name);
    let reference = if !details.schema.is_empty() && !is_default_schema(db_type, &details.schema) {
        format!("{}.{table}", quote_identifier(db_type, &details.schema))
    } else {
        table
    };

    // (line, trailing comment)
    let mut lines: Vec<(String, Option<String>)> = Vec::new();
    for column in &details.columns {
        let mut line = format!(
            "{} {}",
            quote_identifier(db_type, &column.name),
            column.data_type
        );
        if !column.nullable {
            line.push_str(" NOT NULL");
        }
        if let Some(default) = column.default_value.as_deref().filter(|d| !d.is_empty()) {
            line.push_str(&format!(" DEFAULT {default}"));
        }
        let note = column
            .enum_values
            .as_ref()
            .filter(|values| !values.is_empty())
            .map(|values| format!("enum: {}", values.join(", ")));
        lines.push((line, note));
    }

    let quoted_list = |columns: &[String]| {
        columns
            .iter()
            .map(|column| quote_identifier(db_type, column))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut trailing_indexes: Vec<String> = Vec::new();
    let mut fallback_comments: Vec<String> = Vec::new();
    for index in &details.indexes {
        let columns = index_columns(index);
        if index.is_primary {
            if !columns.is_empty() {
                lines.push((format!("PRIMARY KEY ({})", quoted_list(&columns)), None));
            } else if !index.definition.trim().is_empty() {
                fallback_comments.push(format!("-- PK: {}", index.definition.trim()));
            }
        } else if index.name.starts_with("sqlite_autoindex_") {
            if !columns.is_empty() {
                lines.push((format!("UNIQUE ({})", quoted_list(&columns)), None));
            } else if !index.definition.trim().is_empty() {
                fallback_comments.push(format!(
                    "-- UNIQUE: {} ({})",
                    index.name,
                    index.definition.trim()
                ));
            }
        } else if index
            .definition
            .trim_start()
            .to_ascii_uppercase()
            .starts_with("CREATE ")
        {
            trailing_indexes.push(format!(
                "{};",
                index.definition.trim().trim_end_matches(';')
            ));
        } else if !columns.is_empty() {
            let col_list = columns
                .iter()
                .map(|col| {
                    if details.columns.iter().any(|c| c.name == *col) {
                        quote_identifier(db_type, col)
                    } else {
                        col.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let mut statement = format!(
                "CREATE {}INDEX {} ON {reference} ({col_list})",
                if index.is_unique { "UNIQUE " } else { "" },
                quote_identifier(db_type, &index.name),
            );
            if let Some(predicate) = index.predicate.as_deref().filter(|p| !p.is_empty()) {
                statement.push_str(&format!(" WHERE {predicate}"));
            }
            statement.push(';');
            trailing_indexes.push(statement);
        } else if !index.definition.trim().is_empty() {
            let label = if index.is_unique { "UNIQUE" } else { "INDEX" };
            fallback_comments.push(format!(
                "-- {label}: {} ({})",
                index.name,
                index.definition.trim()
            ));
        }
    }

    for fk in &details.foreign_keys {
        let definition = fk.definition.trim();
        let line = if fk.name.is_empty() {
            definition.to_string()
        } else {
            format!(
                "CONSTRAINT {} {definition}",
                quote_identifier(db_type, &fk.name)
            )
        };
        lines.push((line, None));
    }
    for check in &details.check_constraints {
        let definition = check.definition.trim();
        let body = if definition.to_ascii_uppercase().starts_with("CHECK") {
            definition.to_string()
        } else {
            format!("CHECK ({definition})")
        };
        let line = if check.name.is_empty() {
            body
        } else {
            format!(
                "CONSTRAINT {} {body}",
                quote_identifier(db_type, &check.name)
            )
        };
        lines.push((line, None));
    }

    let last = lines.len().saturating_sub(1);
    let body = lines
        .iter()
        .enumerate()
        .map(|(index, (line, note))| {
            let comma = if index == last { "" } else { "," };
            let note = note
                .as_ref()
                .map(|note| format!(" -- {note}"))
                .unwrap_or_default();
            format!("    {line}{comma}{note}")
        })
        .collect::<Vec<_>>()
        .join("\n");

    let mut ddl = format!("CREATE TABLE {reference} (\n{body}\n);");
    for statement in trailing_indexes {
        ddl.push_str("\n\n");
        ddl.push_str(&statement);
    }
    for comment in fallback_comments {
        ddl.push('\n');
        ddl.push_str(&comment);
    }
    if options.include_referenced_by {
        for ref_by in &details.referenced_by {
            ddl.push_str(&format!("\n-- Referenced by: {}", ref_by.definition));
        }
    }
    if options.trailing_newline {
        ddl.push('\n');
    }
    ddl
}

/// `CREATE TABLE` DDL for `\ddl` and the AI assistant's schema context:
/// includes `-- Referenced by:` annotations and a trailing newline.
pub fn format_table_ddl(details: &TableDetails, db_type: &DatabaseType) -> String {
    format_table_ddl_with_options(
        details,
        db_type,
        DdlOptions {
            include_referenced_by: true,
            trailing_newline: true,
        },
    )
}

/// `CREATE TABLE` DDL summary for the desktop app's inspector and copy action:
/// omits `-- Referenced by:` (shown in its own inspector tab) and has no
/// trailing newline.
pub fn format_table_ddl_summary(details: &TableDetails, db_type: &DatabaseType) -> String {
    format_table_ddl_with_options(
        details,
        db_type,
        DdlOptions {
            include_referenced_by: false,
            trailing_newline: false,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ColumnInfo, TableDetails};

    /// The catalog futures never suspend, so polling once is enough: no
    /// executor dev-dependency for this crate.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(output) => output,
            std::task::Poll::Pending => panic!("the test catalog never suspends"),
        }
    }

    #[derive(Default)]
    struct Catalog {
        schemas: Vec<&'static str>,
        calls: Vec<Option<String>>,
    }

    #[async_trait(?Send)]
    impl TableCatalog for Catalog {
        async fn catalog_schemas(&mut self) -> Result<Vec<String>, Box<dyn std::error::Error>> {
            Ok(self.schemas.iter().map(|s| s.to_string()).collect())
        }

        async fn catalog_tables(
            &mut self,
            schema_filter: Option<&str>,
        ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
            self.calls.push(schema_filter.map(str::to_string));
            Ok(match schema_filter {
                Some("audit") => vec!["log".to_string()],
                _ => vec!["users".to_string()],
            })
        }
    }

    #[test]
    fn public_only_postgres_takes_one_round_trip() {
        let mut catalog = Catalog {
            schemas: vec!["public"],
            ..Default::default()
        };
        let tables =
            block_on(collect_table_names(&mut catalog, &DatabaseType::PostgreSQL)).unwrap();
        assert_eq!(tables, ["users"]);
        assert_eq!(catalog.calls, [None]);
    }

    #[test]
    fn non_public_schemas_are_qualified() {
        let mut catalog = Catalog {
            schemas: vec!["public", "audit"],
            ..Default::default()
        };
        let tables =
            block_on(collect_table_names(&mut catalog, &DatabaseType::PostgreSQL)).unwrap();
        assert_eq!(tables, ["users", "audit.log"]);
    }

    #[test]
    fn other_engines_never_list_schemas() {
        let mut catalog = Catalog {
            schemas: vec!["main", "extra"],
            ..Default::default()
        };
        let tables = block_on(collect_table_names(&mut catalog, &DatabaseType::SQLite)).unwrap();
        assert_eq!(tables, ["users"]);
        assert_eq!(catalog.calls, [None]);
    }

    #[test]
    fn ddl_lists_columns_and_qualifies_non_public_schemas() {
        let details = TableDetails {
            name: "log".to_string(),
            schema: "audit".to_string(),
            full_name: "audit.log".to_string(),
            columns: vec![ColumnInfo {
                name: "id".to_string(),
                data_type: "integer".to_string(),
                collation: String::new(),
                nullable: false,
                default_value: None,
                enum_values: None,
            }],
            indexes: Vec::new(),
            check_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            referenced_by: Vec::new(),
            nested_field_details: Default::default(),
        };
        let ddl = format_table_ddl(&details, &DatabaseType::PostgreSQL);
        assert!(ddl.starts_with("CREATE TABLE audit.log (\n"), "{ddl}");
        assert!(ddl.contains("    id integer NOT NULL\n"), "{ddl}");
        assert!(ddl.ends_with(");\n"), "{ddl}");
    }

    #[test]
    fn ddl_quotes_identifiers_and_preserves_constraints_enums_indexes_and_references() {
        use crate::model::{CheckConstraintInfo, ForeignKeyInfo, IndexInfo, ReferencedByInfo};

        let details = TableDetails {
            name: "Order Items".to_string(),
            schema: "Sales".to_string(),
            full_name: "Sales.Order Items".to_string(),
            columns: vec![
                ColumnInfo {
                    name: "select".to_string(),
                    data_type: "integer".to_string(),
                    collation: String::new(),
                    nullable: false,
                    default_value: None,
                    enum_values: None,
                },
                ColumnInfo {
                    name: "Status".to_string(),
                    data_type: "order_status".to_string(),
                    collation: String::new(),
                    nullable: false,
                    default_value: Some("'pending'".to_string()),
                    enum_values: Some(vec!["pending".to_string(), "paid".to_string()]),
                },
            ],
            indexes: vec![
                IndexInfo {
                    name: "pk".to_string(),
                    index_type: "btree".to_string(),
                    is_primary: true,
                    is_unique: true,
                    predicate: None,
                    definition: "(\"select\")".to_string(),
                    constraint_def: None,
                },
                IndexInfo {
                    name: "Order Items idx".to_string(),
                    index_type: "btree".to_string(),
                    is_primary: false,
                    is_unique: false,
                    predicate: Some("Status IS NOT NULL".to_string()),
                    definition: "(\"Status\")".to_string(),
                    constraint_def: None,
                },
                IndexInfo {
                    name: "opaque_idx".to_string(),
                    index_type: "custom".to_string(),
                    is_primary: false,
                    is_unique: false,
                    predicate: None,
                    definition: "custom_opaque_def".to_string(),
                    constraint_def: None,
                },
            ],
            check_constraints: vec![CheckConstraintInfo {
                name: "Status Check".to_string(),
                definition: "\"Status\" <> ''".to_string(),
            }],
            foreign_keys: vec![ForeignKeyInfo {
                name: "fk_order".to_string(),
                definition: "FOREIGN KEY (\"select\") REFERENCES orders(id)".to_string(),
            }],
            referenced_by: vec![ReferencedByInfo {
                schema: "Sales".to_string(),
                table: "Shipments".to_string(),
                constraint_name: "fk_ship".to_string(),
                definition:
                    "FOREIGN KEY (item_id) REFERENCES \"Sales\".\"Order Items\"(\"select\")"
                        .to_string(),
            }],
            nested_field_details: Default::default(),
        };

        let cli_ddl = format_table_ddl(&details, &DatabaseType::PostgreSQL);
        assert!(
            cli_ddl.starts_with("CREATE TABLE \"Sales\".\"Order Items\" (\n"),
            "{cli_ddl}"
        );
        assert!(
            cli_ddl.contains("    \"select\" integer NOT NULL,"),
            "{cli_ddl}"
        );
        assert!(
            cli_ddl.contains(
                "    \"Status\" order_status NOT NULL DEFAULT 'pending', -- enum: pending, paid"
            ),
            "{cli_ddl}"
        );
        assert!(
            cli_ddl.contains("    PRIMARY KEY (\"select\"),"),
            "{cli_ddl}"
        );
        assert!(
            cli_ddl.contains(
                "    CONSTRAINT fk_order FOREIGN KEY (\"select\") REFERENCES orders(id),"
            ),
            "{cli_ddl}"
        );
        assert!(
            cli_ddl.contains("    CONSTRAINT \"Status Check\" CHECK (\"Status\" <> '')"),
            "{cli_ddl}"
        );
        assert!(
            cli_ddl.contains(
                "CREATE INDEX \"Order Items idx\" ON \"Sales\".\"Order Items\" (\"Status\") WHERE Status IS NOT NULL;"
            ),
            "{cli_ddl}"
        );
        assert!(
            cli_ddl.contains("-- INDEX: opaque_idx (custom_opaque_def)"),
            "{cli_ddl}"
        );
        assert!(
            cli_ddl.contains("-- Referenced by: FOREIGN KEY (item_id)"),
            "{cli_ddl}"
        );
        assert!(cli_ddl.ends_with('\n'), "{cli_ddl}");

        let gui_ddl = format_table_ddl_summary(&details, &DatabaseType::PostgreSQL);
        assert!(!gui_ddl.contains("-- Referenced by:"), "{gui_ddl}");
        assert!(!gui_ddl.ends_with('\n'), "{gui_ddl}");
    }
}
