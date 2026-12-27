//! Engine-aware SQL identifier quoting, reserved words, and default schemas.
//!
//! Shared by the shared SQL completion engine (`completion`), the CLI
//! (`src/completion.rs`, `\ddl`), the AI schema context (`ddl`), and the
//! desktop app (`gui/core/src/schema.rs`) so both front ends produce the same
//! quoted identifiers for every engine.

use crate::database::DatabaseType;

/// SQL keywords that must be quoted when used as an identifier.
///
/// Covers standard SQL clauses, constraints, boolean literals, and search
/// keywords used across the supported engines.
pub const RESERVED_WORDS: &[&str] = &[
    "add",
    "all",
    "alter",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "authorization",
    "autoincrement",
    "begin",
    "between",
    "both",
    "by",
    "case",
    "cast",
    "check",
    "collate",
    "column",
    "commit",
    "constraint",
    "create",
    "cross",
    "current_date",
    "current_time",
    "current_timestamp",
    "default",
    "deferrable",
    "delete",
    "desc",
    "distinct",
    "do",
    "drop",
    "else",
    "end",
    "escape",
    "except",
    "exists",
    "false",
    "fetch",
    "for",
    "foreign",
    "from",
    "full",
    "grant",
    "group",
    "having",
    "if",
    "in",
    "index",
    "initially",
    "inner",
    "insert",
    "intersect",
    "into",
    "is",
    "isnull",
    "join",
    "key",
    "leading",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "match",
    "natural",
    "not",
    "nothing",
    "notnull",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "outer",
    "placing",
    "primary",
    "query",
    "raise",
    "references",
    "returning",
    "right",
    "rollback",
    "row",
    "rows",
    "select",
    "session_user",
    "set",
    "some",
    "table",
    "then",
    "to",
    "trailing",
    "transaction",
    "trigger",
    "true",
    "union",
    "unique",
    "update",
    "user",
    "using",
    "values",
    "variadic",
    "view",
    "when",
    "where",
    "window",
    "with",
];

/// Whether `identifier` is a reserved keyword (ASCII case-insensitive).
pub fn is_reserved_word(identifier: &str) -> bool {
    RESERVED_WORDS
        .iter()
        .any(|word| word.eq_ignore_ascii_case(identifier))
}

/// Whether `ch` may appear inside an unquoted identifier for `db_type`.
pub fn is_identifier_char(ch: char, db_type: &DatabaseType) -> bool {
    match db_type {
        DatabaseType::PostgreSQL | DatabaseType::MySQL => {
            ch.is_alphanumeric() || ch == '_' || ch == '$'
        }
        DatabaseType::SQLite
        | DatabaseType::LibSql
        | DatabaseType::ClickHouse
        | DatabaseType::MongoDB
        | DatabaseType::Parquet
        | DatabaseType::CSV
        | DatabaseType::JSON
        | DatabaseType::DuckDB => ch.is_alphanumeric() || ch == '_',
        DatabaseType::Elasticsearch | DatabaseType::WhiteDragon | DatabaseType::InfluxDB => {
            ch.is_alphanumeric() || ch == '_' || ch == '.'
        }
        DatabaseType::Redis => ch.is_alphanumeric() || matches!(ch, '_' | ':' | '.' | '-'),
        DatabaseType::SqlServer => ch.is_alphanumeric() || matches!(ch, '_' | '@' | '#' | '$'),
        DatabaseType::Redshift | DatabaseType::Oracle => {
            ch.is_alphanumeric() || matches!(ch, '_' | '$' | '#')
        }
        DatabaseType::S3 => ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-' | '/'),
        DatabaseType::DynamoDB => ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-'),
        DatabaseType::CloudWatchLogs => {
            ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-' | '/' | '@' | '#')
        }
    }
}

/// Opening and closing quote delimiters for `db_type`.
pub fn quote_delimiters(db_type: &DatabaseType) -> (char, char) {
    match db_type {
        DatabaseType::MySQL | DatabaseType::ClickHouse => ('`', '`'),
        // T-SQL bracket quoting works regardless of `SET QUOTED_IDENTIFIER`.
        DatabaseType::SqlServer => ('[', ']'),
        // Shell-word style quoting for object keys and log-group names.
        DatabaseType::S3 | DatabaseType::CloudWatchLogs => ('\'', '\''),
        DatabaseType::PostgreSQL
        | DatabaseType::SQLite
        | DatabaseType::LibSql
        | DatabaseType::MongoDB
        | DatabaseType::Elasticsearch
        | DatabaseType::WhiteDragon
        | DatabaseType::Redis
        | DatabaseType::Redshift
        | DatabaseType::InfluxDB
        | DatabaseType::DynamoDB
        | DatabaseType::Parquet
        | DatabaseType::CSV
        | DatabaseType::JSON
        | DatabaseType::DuckDB
        | DatabaseType::Oracle => ('"', '"'),
    }
}

/// Whether `ch` is safe inside an *unquoted* name written into a statement.
///
/// Narrower than [`is_identifier_char`], which says what a word under the
/// cursor may contain: in InfluxQL and the SQL engines `net.bytes` is two names
/// and `prod-orders` a subtraction, so a name that holds one is quoted.
fn is_bare_name_char(ch: char, db_type: &DatabaseType) -> bool {
    let extra = match db_type {
        DatabaseType::InfluxDB
        | DatabaseType::Elasticsearch
        | DatabaseType::WhiteDragon
        | DatabaseType::DynamoDB => ch == '_',
        _ => is_identifier_char(ch, db_type),
    };
    ch.is_ascii_alphanumeric() || (ch.is_ascii() && extra)
}

/// Whether the engine folds unquoted names to lower case, so that a name with
/// an upper-case letter only resolves when quoted. DataFusion (files) does.
fn folds_to_lower_case(db_type: &DatabaseType) -> bool {
    matches!(
        db_type,
        DatabaseType::PostgreSQL
            | DatabaseType::Redshift
            | DatabaseType::Parquet
            | DatabaseType::CSV
            | DatabaseType::JSON
    )
}

/// Words Oracle reserves beyond the common list above.
const ORACLE_RESERVED_WORDS: &[&str] = &[
    "access",
    "add",
    "audit",
    "char",
    "cluster",
    "comment",
    "compress",
    "connect",
    "date",
    "decimal",
    "exclusive",
    "file",
    "float",
    "identified",
    "immediate",
    "increment",
    "initial",
    "integer",
    "level",
    "lock",
    "long",
    "maxextents",
    "minus",
    "mlslabel",
    "mode",
    "modify",
    "noaudit",
    "nocompress",
    "nowait",
    "number",
    "of",
    "offline",
    "online",
    "option",
    "pctfree",
    "prior",
    "public",
    "raw",
    "rename",
    "resource",
    "revoke",
    "rowid",
    "rownum",
    "share",
    "size",
    "smallint",
    "start",
    "successful",
    "synonym",
    "sysdate",
    "uid",
    "validate",
    "varchar",
    "varchar2",
    "whenever",
];

/// Whether `identifier` must be quoted for `db_type`.
pub fn needs_quoting(identifier: &str, db_type: &DatabaseType) -> bool {
    let mut chars = identifier.chars();
    let Some(first) = chars.next() else {
        return true;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return true;
    }
    if !identifier.chars().all(|c| is_bare_name_char(c, db_type)) {
        return true;
    }
    if folds_to_lower_case(db_type) && identifier.bytes().any(|b| b.is_ascii_uppercase()) {
        return true;
    }
    // Oracle folds the other way, and a name cannot start with `_`
    if *db_type == DatabaseType::Oracle
        && (first == '_'
            || identifier.bytes().any(|b| b.is_ascii_lowercase())
            || ORACLE_RESERVED_WORDS
                .iter()
                .any(|word| word.eq_ignore_ascii_case(identifier)))
    {
        return true;
    }
    is_reserved_word(identifier)
}

/// Quote `identifier` for `db_type` only when needed, escaping any embedded
/// closing delimiter by doubling it.
pub fn quote_identifier(db_type: &DatabaseType, identifier: &str) -> String {
    if !needs_quoting(identifier, db_type) {
        return identifier.to_string();
    }
    let (open, close) = quote_delimiters(db_type);
    let escaped = identifier.replace(close, &format!("{close}{close}"));
    format!("{open}{escaped}{close}")
}

/// The schema objects live in when none is given.
pub fn is_default_schema(db_type: &DatabaseType, schema: &str) -> bool {
    match db_type {
        DatabaseType::PostgreSQL | DatabaseType::Redshift => schema == "public",
        DatabaseType::SQLite | DatabaseType::DuckDB | DatabaseType::LibSql => schema == "main",
        DatabaseType::SqlServer => schema == "dbo",
        DatabaseType::MongoDB | DatabaseType::Elasticsearch => true,
        // A measurement belongs to the connected database; `"db"."x"` would
        // name a retention policy in InfluxQL.
        DatabaseType::InfluxDB => true,
        _ => false,
    }
}

/// `schema.table` reference for generated SQL and completion. The schema is
/// omitted when it is the engine's default (`public`, `main`, `dbo`) or absent.
pub fn table_reference(db_type: &DatabaseType, entry: &crate::model::TableEntry) -> String {
    let table = quote_identifier(db_type, &entry.name);
    match entry.schema.as_deref() {
        Some(schema) if !is_default_schema(db_type, schema) => {
            format!("{}.{table}", quote_identifier(db_type, schema))
        }
        _ => table,
    }
}

/// Schemas Oracle maintains itself (lower case).
const ORACLE_SYSTEM_SCHEMAS: [&str; 17] = [
    "sys",
    "system",
    "xdb",
    "mdsys",
    "ctxsys",
    "outln",
    "dbsnmp",
    "wmsys",
    "ordsys",
    "orddata",
    "lbacsys",
    "dvsys",
    "olapsys",
    "gsmadmin_internal",
    "audsys",
    "appqossys",
    "ojvmsys",
];

/// Engine catalog/system objects, listed after user objects.
pub fn is_system_object(db_type: &DatabaseType, entry: &crate::model::TableEntry) -> bool {
    let name = entry.name.to_lowercase();
    let schema = entry.schema.as_deref().unwrap_or("").to_lowercase();
    match db_type {
        DatabaseType::PostgreSQL => {
            schema == "pg_catalog"
                || schema.starts_with("information_schema")
                || name.starts_with("pg_")
        }
        DatabaseType::Redshift => {
            schema == "pg_catalog"
                || schema == "pg_internal"
                || schema.starts_with("information_schema")
                || name.starts_with("pg_")
                || name.starts_with("stl_")
                || name.starts_with("stv_")
                || name.starts_with("svv_")
                || name.starts_with("svl_")
        }
        DatabaseType::MySQL => matches!(
            schema.as_str(),
            "information_schema" | "performance_schema" | "mysql" | "sys"
        ),
        DatabaseType::SQLite | DatabaseType::LibSql => name.starts_with("sqlite_"),
        DatabaseType::ClickHouse => schema == "system" || schema == "information_schema",
        DatabaseType::SqlServer => schema == "sys" || schema == "information_schema",
        DatabaseType::MongoDB => name.starts_with("system."),
        DatabaseType::Elasticsearch => name.starts_with('.'),
        DatabaseType::DuckDB => name.starts_with("duckdb_") || name.starts_with("sqlite_"),
        // The driver filters with ORACLE_MAINTAINED; this is for listings that
        // did not come with that answer
        DatabaseType::Oracle => {
            ORACLE_SYSTEM_SCHEMAS.contains(&schema.as_str())
                || schema.starts_with("apex_")
                || schema.starts_with("flows_")
                || name.starts_with("bin$")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn reserved_words_include_both_cli_and_gui_sets() {
        for word in [
            "select",
            "SELECT",
            "order",
            "user",
            "default",
            "check",
            "column",
            "constraint",
            "foreign",
            "index",
            "key",
            "to",
            "using",
            "alter",
            "between",
            "false",
            "intersect",
            "match",
            "query",
            "true",
            "view",
            "unique",
            "primary",
            "references",
        ] {
            assert!(is_reserved_word(word), "{word} should be reserved");
        }
        assert!(!is_reserved_word("users"));
        assert!(!is_reserved_word("order_items"));
    }

    #[test]
    fn redshift_and_postgres_quote_uppercase_identifiers() {
        for engine in [DatabaseType::PostgreSQL, DatabaseType::Redshift] {
            assert_eq!(quote_identifier(&engine, "orders"), "orders");
            assert_eq!(quote_identifier(&engine, "Orders"), "\"Orders\"");
            assert_eq!(quote_identifier(&engine, "orderItems"), "\"orderItems\"");
            assert_eq!(quote_identifier(&engine, "a\"b"), "\"a\"\"b\"");
        }
        // Redshift allows `#` and `$` inside lowercase unquoted identifiers.
        assert!(!needs_quoting("temp#1", &DatabaseType::Redshift));
        assert!(!needs_quoting("col$1", &DatabaseType::Redshift));
    }

    /// A dot or a dash in a *name* never reaches the statement bare where the
    /// engine would read a path or a subtraction.
    #[rstest]
    #[case(DatabaseType::InfluxDB, "net.bytes_recv", "\"net.bytes_recv\"")]
    #[case(DatabaseType::WhiteDragon, "cpu.usage", "\"cpu.usage\"")]
    #[case(DatabaseType::Elasticsearch, "logs.app", "\"logs.app\"")]
    #[case(DatabaseType::DynamoDB, "prod-orders", "\"prod-orders\"")]
    #[case(DatabaseType::DynamoDB, "prod.orders", "\"prod.orders\"")]
    // Not SQL: keys and log groups are plain words of a command
    #[case(DatabaseType::Redis, "user:1.a-b", "user:1.a-b")]
    #[case(DatabaseType::S3, "a/b-c.csv", "a/b-c.csv")]
    fn dotted_and_dashed_names(
        #[case] engine: DatabaseType,
        #[case] name: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(quote_identifier(&engine, name), expected);
    }

    #[test]
    fn sql_server_uses_brackets_and_doubles_closing_bracket() {
        let engine = DatabaseType::SqlServer;
        assert_eq!(quote_delimiters(&engine), ('[', ']'));
        assert_eq!(quote_identifier(&engine, "OrderItems"), "OrderItems");
        assert_eq!(quote_identifier(&engine, "Order Items"), "[Order Items]");
        assert_eq!(quote_identifier(&engine, "a]b"), "[a]]b]");
        assert_eq!(quote_identifier(&engine, "select"), "[select]");
        assert_eq!(quote_identifier(&engine, "user"), "[user]");
        assert!(is_identifier_char('@', &engine));
        assert!(is_identifier_char('#', &engine));
        assert!(is_identifier_char('$', &engine));
    }

    #[rstest]
    #[case(
        DatabaseType::PostgreSQL,
        "OrderItems",
        "\"OrderItems\"",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::Redshift,
        "OrderItems",
        "\"OrderItems\"",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::MySQL,
        "OrderItems",
        "OrderItems",
        "`order items`",
        "`a``b`"
    )]
    #[case(
        DatabaseType::ClickHouse,
        "OrderItems",
        "OrderItems",
        "`order items`",
        "`a``b`"
    )]
    #[case(
        DatabaseType::SQLite,
        "OrderItems",
        "OrderItems",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::LibSql,
        "OrderItems",
        "OrderItems",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::DuckDB,
        "OrderItems",
        "OrderItems",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::SqlServer,
        "OrderItems",
        "OrderItems",
        "[order items]",
        "[a]]b]"
    )]
    #[case(
        DatabaseType::MongoDB,
        "OrderItems",
        "OrderItems",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::Elasticsearch,
        "OrderItems",
        "OrderItems",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::WhiteDragon,
        "OrderItems",
        "OrderItems",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::Redis,
        "OrderItems",
        "OrderItems",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::InfluxDB,
        "OrderItems",
        "OrderItems",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::S3,
        "OrderItems",
        "OrderItems",
        "'order items'",
        "'a''b'"
    )]
    #[case(
        DatabaseType::DynamoDB,
        "OrderItems",
        "OrderItems",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::CloudWatchLogs,
        "OrderItems",
        "OrderItems",
        "'order items'",
        "'a''b'"
    )]
    #[case(
        DatabaseType::Parquet,
        "OrderItems",
        "\"OrderItems\"",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::CSV,
        "OrderItems",
        "\"OrderItems\"",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    #[case(
        DatabaseType::JSON,
        "OrderItems",
        "\"OrderItems\"",
        "\"order items\"",
        "\"a\"\"b\""
    )]
    fn quoting_across_every_engine(
        #[case] engine: DatabaseType,
        #[case] mixed_case: &str,
        #[case] expected_mixed: &str,
        #[case] expected_spaced: &str,
        #[case] expected_escaped: &str,
    ) {
        assert_eq!(quote_identifier(&engine, "orders"), "orders");
        assert_eq!(quote_identifier(&engine, mixed_case), expected_mixed);
        assert_eq!(quote_identifier(&engine, "order items"), expected_spaced);
        assert!(needs_quoting("select", &engine));
        assert!(needs_quoting("user", &engine));
        assert!(needs_quoting("", &engine));
        assert!(needs_quoting("123col", &engine));
        assert!(needs_quoting("café", &engine));

        let (_, close) = quote_delimiters(&engine);
        let embedded = format!("a{close}b");
        assert_eq!(quote_identifier(&engine, &embedded), expected_escaped);
    }

    #[test]
    fn exhaustive_engine_coverage_for_delimiters_and_default_schema() {
        let all_engines = [
            DatabaseType::PostgreSQL,
            DatabaseType::MySQL,
            DatabaseType::SQLite,
            DatabaseType::MongoDB,
            DatabaseType::ClickHouse,
            DatabaseType::Elasticsearch,
            DatabaseType::WhiteDragon,
            DatabaseType::Redis,
            DatabaseType::SqlServer,
            DatabaseType::Redshift,
            DatabaseType::LibSql,
            DatabaseType::InfluxDB,
            DatabaseType::S3,
            DatabaseType::DynamoDB,
            DatabaseType::CloudWatchLogs,
            DatabaseType::Parquet,
            DatabaseType::CSV,
            DatabaseType::JSON,
            DatabaseType::DuckDB,
            DatabaseType::Oracle,
        ];
        for engine in &all_engines {
            // Exhaustive match ensures a newly added DatabaseType fails to compile here
            // until its quoting behaviour is explicitly reviewed and tested.
            let expected_delimiters = match engine {
                DatabaseType::MySQL | DatabaseType::ClickHouse => ('`', '`'),
                DatabaseType::SqlServer => ('[', ']'),
                DatabaseType::S3 | DatabaseType::CloudWatchLogs => ('\'', '\''),
                DatabaseType::PostgreSQL
                | DatabaseType::SQLite
                | DatabaseType::MongoDB
                | DatabaseType::Elasticsearch
                | DatabaseType::WhiteDragon
                | DatabaseType::Redis
                | DatabaseType::Redshift
                | DatabaseType::LibSql
                | DatabaseType::InfluxDB
                | DatabaseType::DynamoDB
                | DatabaseType::Parquet
                | DatabaseType::CSV
                | DatabaseType::JSON
                | DatabaseType::DuckDB
                | DatabaseType::Oracle => ('"', '"'),
            };
            assert_eq!(quote_delimiters(engine), expected_delimiters);
            assert!(needs_quoting("select", engine));
            // Oracle folds unquoted names to upper case
            let plain = match engine {
                DatabaseType::Oracle => "PLAIN_NAME",
                _ => "plain_name",
            };
            assert!(!needs_quoting(plain, engine));
        }

        assert!(is_default_schema(&DatabaseType::PostgreSQL, "public"));
        assert!(!is_default_schema(&DatabaseType::PostgreSQL, "audit"));
        assert!(is_default_schema(&DatabaseType::Redshift, "public"));
        assert!(is_default_schema(&DatabaseType::SQLite, "main"));
        assert!(is_default_schema(&DatabaseType::LibSql, "main"));
        assert!(is_default_schema(&DatabaseType::DuckDB, "main"));
        assert!(is_default_schema(&DatabaseType::SqlServer, "dbo"));
        assert!(!is_default_schema(&DatabaseType::SqlServer, "Sales"));
        assert!(is_default_schema(&DatabaseType::MongoDB, "any"));
        assert!(is_default_schema(&DatabaseType::Elasticsearch, "any"));
        assert!(is_default_schema(&DatabaseType::InfluxDB, "any"));
        assert!(!is_default_schema(&DatabaseType::MySQL, "public"));
    }

    /// Catalogue names are upper case; anything else only resolves quoted.
    #[rstest]
    #[case("ORDERS", "ORDERS")]
    #[case("ORDER_ITEMS$1#", "ORDER_ITEMS$1#")]
    #[case("orders", "\"orders\"")]
    #[case("OrderItems", "\"OrderItems\"")]
    #[case("_HIDDEN", "\"_HIDDEN\"")]
    #[case("$X", "\"$X\"")]
    #[case("LEVEL", "\"LEVEL\"")]
    #[case("SIZE", "\"SIZE\"")]
    #[case("A\"B", "\"A\"\"B\"")]
    fn oracle_folds_to_upper_case(#[case] name: &str, #[case] expected: &str) {
        assert_eq!(quote_identifier(&DatabaseType::Oracle, name), expected);
    }

    #[test]
    fn dollar_sign_is_only_bare_where_engine_allows_it() {
        assert!(!needs_quoting("col$1", &DatabaseType::PostgreSQL));
        assert!(!needs_quoting("col$1", &DatabaseType::MySQL));
        assert!(!needs_quoting("col$1", &DatabaseType::SqlServer));
        assert!(!needs_quoting("col$1", &DatabaseType::Redshift));
        assert!(needs_quoting("col$1", &DatabaseType::SQLite));
        assert!(needs_quoting("col$1", &DatabaseType::LibSql));
        assert!(needs_quoting("col$1", &DatabaseType::ClickHouse));
    }
}
