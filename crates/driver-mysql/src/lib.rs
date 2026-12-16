//! MySQL implementation of the database abstraction layer
use async_trait::async_trait;
use dbcrust_core::complex_display::{
    ArrayDisplayAdapter, ComplexDataDisplay, ComplexDataType, ComplexDisplayConfig,
    ComplexTypeDetector, GenericComplexTypeDetector,
};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, DatabaseType, DisplayRows, MetadataProvider,
    ServerInfo, StructuredQueryResult, connection_read_only, connection_timeout_secs,
    escape_sql_string,
};
use dbcrust_core::geojson_display::GeoJsonDisplayAdapter;
use dbcrust_core::json_display::JsonDisplayAdapter;
use dbcrust_core::model::{ColumnInfo, ForeignKeyInfo, IndexInfo, TableDetails};
use dbcrust_core::options::is_dbcrust_internal_connection_option;
use dbcrust_core::password_sanitizer::sanitize_connection_url;
use dbcrust_core::performance_analyzer::PerformanceAnalyzer;
use dbcrust_core::regex_operators::{RegexTarget, translate_regex_operators};
use sqlx::mysql::types::MySqlTime;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions, MySqlRow};
use sqlx::types::Decimal;
use sqlx::{Column, Row};
use tracing::debug;

/// MySQL's sqlx errors as a [`DatabaseError`] (`SQLx error: …`, secrets redacted).
fn db_err(error: sqlx::Error) -> DatabaseError {
    DatabaseError::driver(DatabaseType::MySQL, error)
}

/// MySQL error 3024 (`ER_QUERY_TIMEOUT`, `max_execution_time`) and MariaDB's
/// 1969 (`ER_STATEMENT_TIMEOUT`, `max_statement_time`): the server stopped the
/// statement at its time limit.
const SERVER_TIMEOUT_CODES: [u16; 2] = [3024, 1969];

/// The server's error number: the real one from MySQL's error packet, else a
/// numeric `code()` (what a driver that has no packet reports).
fn server_error_number(db: &dyn sqlx::error::DatabaseError) -> Option<u16> {
    db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
        .map(|mysql| mysql.number())
        .or_else(|| db.code().and_then(|code| code.parse().ok()))
}

/// A statement error: the server's time limit firing is a timeout, anything
/// else the engine's own error. (The error *number* identifies it: the
/// SQLSTATE of 3024 is the generic `HY000`.)
fn statement_err(error: sqlx::Error) -> DatabaseError {
    if let sqlx::Error::Database(db) = &error
        && server_error_number(db.as_ref()).is_some_and(|n| SERVER_TIMEOUT_CODES.contains(&n))
    {
        return DatabaseError::Timeout(format!(
            "query timed out after {}s and was stopped by the server",
            dbcrust_core::database::query_timeout().map_or(0, |limit| limit.as_secs())
        ));
    }
    db_err(error)
}

/// MySQL error 1295 (`ER_UNSUPPORTED_PS`): the statement cannot go through the
/// prepared-statement protocol (`BEGIN`, `LOCK TABLES`, `KILL`, …). It is
/// refused before anything runs, so the same text can be sent as a plain query.
fn is_unsupported_in_prepared_protocol(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(db) if server_error_number(db.as_ref()) == Some(1295)
    )
}

/// `fetch_all` over the prepared protocol, and over the text protocol for a
/// statement the prepared one refuses.
async fn fetch_all_any_protocol(pool: &MySqlPool, sql: &str) -> Result<Vec<MySqlRow>, sqlx::Error> {
    match sqlx::query(sql).fetch_all(pool).await {
        Err(error) if is_unsupported_in_prepared_protocol(&error) => {
            sqlx::raw_sql(sql).fetch_all(pool).await
        }
        other => other,
    }
}

/// Which server-side statement time limit this server has, learned the first
/// time one is set.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ServerLimit {
    Unknown,
    /// MySQL: `max_execution_time` in milliseconds, SELECT only
    MySql,
    /// MariaDB: `max_statement_time` in seconds
    MariaDb,
    /// Neither accepted the setting: the client limit is the limit
    None,
}

/// The one connection of a session, as the pool sees it: how many have been
/// opened (a new one means the old one is gone and with it the session's
/// transaction, variables and temporary tables) and the server's id of the
/// current one (what `KILL QUERY` needs).
#[derive(Default)]
struct SessionState {
    generation: std::sync::atomic::AtomicU64,
    connection_id: std::sync::atomic::AtomicU64,
}

/// Armed while a statement runs: dropped before it finished, the future was
/// cancelled (client timeout, Ctrl-C) with the statement still running on the
/// server. It then asks the server, from a second connection, to stop that
/// statement, so the session's next statement does not queue behind it.
struct StatementGuard {
    options: Option<sqlx::mysql::MySqlConnectOptions>,
    state: std::sync::Arc<SessionState>,
}

impl StatementGuard {
    fn finish(mut self) {
        self.options = None;
    }
}

impl Drop for StatementGuard {
    fn drop(&mut self) {
        let Some(options) = self.options.take() else {
            return;
        };
        let id = self
            .state
            .connection_id
            .load(std::sync::atomic::Ordering::Relaxed);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if id == 0 {
            return;
        }
        handle.spawn(async move {
            use sqlx::{ConnectOptions, Connection, Executor};
            let kill = async {
                let mut side = options.connect().await?;
                side.execute(&*format!("KILL QUERY {id}")).await?;
                side.close().await
            };
            if let Err(error) = kill.await {
                debug!("[MySqlClient] KILL QUERY {id} failed: {error}");
            }
        });
    }
}

/// A statement the server's time limit applies to on every flavour: a
/// `SELECT` (MySQL's `max_execution_time` covers nothing else).
fn is_server_limited_statement(sql: &str) -> bool {
    dbcrust_core::sql_buffer::words_outside_quotes_and_comments(sql)
        .first()
        .is_some_and(|word| word == "select" || word == "with")
}

/// What the user is told when the session's connection had to be replaced
/// with a transaction open.
const LOST_TRANSACTION: &str = "the connection was replaced (a statement was interrupted or the server closed it), so the open transaction was rolled back and session settings were lost; the statement was not run. Start again with BEGIN";

/// MySQL metadata provider implementation
pub struct MySqlMetadataProvider {
    pool: MySqlPool,
}

impl MySqlMetadataProvider {
    pub fn new(pool: MySqlPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl MetadataProvider for MySqlMetadataProvider {
    async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
        debug!("[MySqlMetadataProvider::get_schemas] Starting query");

        // MySQL schemas are essentially databases
        let rows = sqlx::query(
            r#"
            SELECT SCHEMA_NAME
            FROM INFORMATION_SCHEMA.SCHEMATA
            WHERE SCHEMA_NAME NOT IN ('information_schema', 'performance_schema', 'mysql', 'sys')
            ORDER BY SCHEMA_NAME
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let schemas: Vec<String> = rows
            .iter()
            .map(|row| {
                // Try different approaches to get the schema name
                if let Ok(name) = row.try_get::<String, _>("SCHEMA_NAME") {
                    name
                } else if let Ok(name) = row.try_get::<String, _>(0) {
                    name
                } else {
                    // Fallback: convert bytes to string if needed
                    row.try_get::<Vec<u8>, _>(0)
                        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                        .unwrap_or_else(|_| "unknown".to_string())
                }
            })
            .collect();

        debug!(
            "[MySqlMetadataProvider::get_schemas] Found {} schemas",
            schemas.len()
        );
        Ok(schemas)
    }

    async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        debug!(
            "[MySqlMetadataProvider::get_tables] Starting query for schema: {:?}",
            schema
        );

        let query = if let Some(schema_name) = schema {
            let schema_name = escape_sql_string(schema_name);
            format!(
                r#"
                SELECT TABLE_NAME
                FROM INFORMATION_SCHEMA.TABLES
                WHERE TABLE_SCHEMA = '{schema_name}'
                  AND TABLE_TYPE IN ('BASE TABLE', 'VIEW')
                ORDER BY TABLE_NAME
                "#
            )
        } else {
            r#"
            SELECT TABLE_NAME
            FROM INFORMATION_SCHEMA.TABLES
            WHERE TABLE_SCHEMA = DATABASE()
              AND TABLE_TYPE IN ('BASE TABLE', 'VIEW')
            ORDER BY TABLE_NAME
            "#
            .to_string()
        };

        let rows = sqlx::query(&query)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let tables: Vec<String> = rows
            .iter()
            .map(|row| {
                // Try different approaches to get the table name
                if let Ok(name) = row.try_get::<String, _>("TABLE_NAME") {
                    name
                } else if let Ok(name) = row.try_get::<String, _>(0) {
                    name
                } else {
                    // Fallback: convert bytes to string if needed
                    row.try_get::<Vec<u8>, _>(0)
                        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                        .unwrap_or_else(|_| "unknown".to_string())
                }
            })
            .collect();

        debug!(
            "[MySqlMetadataProvider::get_tables] Found {} tables",
            tables.len()
        );
        Ok(tables)
    }

    async fn get_columns(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<Vec<String>, DatabaseError> {
        debug!(
            "[MySqlMetadataProvider::get_columns] Starting query for table: '{}', schema: {:?}",
            table, schema
        );

        let table = escape_sql_string(table);
        let query = if let Some(schema_name) = schema {
            let schema_name = escape_sql_string(schema_name);
            format!(
                r#"
                SELECT COLUMN_NAME
                FROM INFORMATION_SCHEMA.COLUMNS
                WHERE TABLE_SCHEMA = '{schema_name}'
                  AND TABLE_NAME = '{table}'
                ORDER BY ORDINAL_POSITION
                "#
            )
        } else {
            format!(
                r#"
                SELECT COLUMN_NAME
                FROM INFORMATION_SCHEMA.COLUMNS
                WHERE TABLE_SCHEMA = DATABASE()
                  AND TABLE_NAME = '{table}'
                ORDER BY ORDINAL_POSITION
                "#
            )
        };

        let rows = sqlx::query(&query)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let columns: Vec<String> = rows
            .iter()
            .map(|row| {
                // Try different approaches to get the column name
                if let Ok(name) = row.try_get::<String, _>("COLUMN_NAME") {
                    name
                } else if let Ok(name) = row.try_get::<String, _>(0) {
                    name
                } else {
                    // Fallback: convert bytes to string if needed
                    row.try_get::<Vec<u8>, _>(0)
                        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                        .unwrap_or_else(|_| "unknown".to_string())
                }
            })
            .collect();

        debug!(
            "[MySqlMetadataProvider::get_columns] Found {} columns",
            columns.len()
        );
        Ok(columns)
    }

    async fn get_functions(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        debug!("[MySqlMetadataProvider::get_functions] Starting query");

        // MySQL built-in functions and user-defined functions
        let query = if let Some(schema_name) = schema {
            let schema_name = escape_sql_string(schema_name);
            format!(
                r#"
                SELECT ROUTINE_NAME as function_name
                FROM INFORMATION_SCHEMA.ROUTINES
                WHERE ROUTINE_SCHEMA = '{schema_name}'
                  AND ROUTINE_TYPE = 'FUNCTION'
                ORDER BY ROUTINE_NAME
                "#
            )
        } else {
            // Return common MySQL built-in functions when no specific schema is requested
            let builtin_functions = vec![
                "ABS".to_string(),
                "AVG".to_string(),
                "CEIL".to_string(),
                "COALESCE".to_string(),
                "CONCAT".to_string(),
                "COUNT".to_string(),
                "CURDATE".to_string(),
                "CURTIME".to_string(),
                "DATE".to_string(),
                "DATE_ADD".to_string(),
                "DATE_FORMAT".to_string(),
                "DATE_SUB".to_string(),
                "FLOOR".to_string(),
                "GROUP_CONCAT".to_string(),
                "IF".to_string(),
                "IFNULL".to_string(),
                "JSON_EXTRACT".to_string(),
                "JSON_OBJECT".to_string(),
                "JSON_VALID".to_string(),
                "LEFT".to_string(),
                "LENGTH".to_string(),
                "LOWER".to_string(),
                "LTRIM".to_string(),
                "MAX".to_string(),
                "MIN".to_string(),
                "NOW".to_string(),
                "NULLIF".to_string(),
                "RAND".to_string(),
                "REPLACE".to_string(),
                "RIGHT".to_string(),
                "ROUND".to_string(),
                "RTRIM".to_string(),
                "STR_TO_DATE".to_string(),
                "SUBSTR".to_string(),
                "SUBSTRING".to_string(),
                "SUM".to_string(),
                "TIME".to_string(),
                "TRIM".to_string(),
                "UPPER".to_string(),
                "UUID".to_string(),
                "VERSION".to_string(),
                "YEAR".to_string(),
            ];
            debug!(
                "[MySqlMetadataProvider::get_functions] Found {} built-in functions",
                builtin_functions.len()
            );
            return Ok(builtin_functions);
        };

        let rows = sqlx::query(&query)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let functions: Vec<String> = rows
            .iter()
            .filter_map(|row| mysql_text(row, "function_name"))
            .collect();

        debug!(
            "[MySqlMetadataProvider::get_functions] Found {} functions",
            functions.len()
        );
        Ok(functions)
    }

    async fn get_table_details(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<TableDetails, DatabaseError> {
        debug!(
            "[MySqlMetadataProvider::get_table_details] Getting details for table: {}",
            table
        );

        // Escaped copies for interpolation into the '…' literal positions of
        // the metadata queries below (names with quotes broke the statements)
        let original_table = table.to_string();
        let table = escape_sql_string(table);
        let schema_name = schema.map(escape_sql_string).unwrap_or_default();

        // First check if the table exists
        let table_exists_query = if schema.is_some() {
            format!(
                r#"
                SELECT TABLE_NAME
                FROM INFORMATION_SCHEMA.TABLES
                WHERE TABLE_SCHEMA = '{schema_name}' AND TABLE_NAME = '{table}'
                "#
            )
        } else {
            format!(
                r#"
                SELECT TABLE_NAME
                FROM INFORMATION_SCHEMA.TABLES
                WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}'
                "#
            )
        };

        let table_exists = sqlx::query(&table_exists_query)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;

        if table_exists.is_none() {
            return Err(DatabaseError::QueryError(format!(
                "Table '{table}' does not exist"
            )));
        }

        // Get column information
        let columns_query = if schema.is_some() {
            format!(
                r#"
                SELECT
                    COLUMN_NAME,
                    COLUMN_TYPE,
                    IS_NULLABLE,
                    COLUMN_DEFAULT,
                    COLLATION_NAME
                FROM INFORMATION_SCHEMA.COLUMNS
                WHERE TABLE_SCHEMA = '{schema_name}' AND TABLE_NAME = '{table}'
                ORDER BY ORDINAL_POSITION
                "#
            )
        } else {
            format!(
                r#"
                SELECT
                    COLUMN_NAME,
                    COLUMN_TYPE,
                    IS_NULLABLE,
                    COLUMN_DEFAULT,
                    COLLATION_NAME
                FROM INFORMATION_SCHEMA.COLUMNS
                WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}'
                ORDER BY ORDINAL_POSITION
                "#
            )
        };

        let column_rows = sqlx::query(&columns_query)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let mut columns = Vec::new();
        for row in column_rows {
            // Helper function to safely get string values
            let get_string_value =
                |row: &sqlx::mysql::MySqlRow, column: &str, index: usize| -> String {
                    if let Ok(val) = row.try_get::<String, _>(column) {
                        val
                    } else if let Ok(val) = row.try_get::<String, _>(index) {
                        val
                    } else if let Ok(val) = row.try_get::<Vec<u8>, _>(index) {
                        String::from_utf8_lossy(&val).to_string()
                    } else {
                        "unknown".to_string()
                    }
                };

            let get_optional_string =
                |row: &sqlx::mysql::MySqlRow, column: &str, index: usize| -> Option<String> {
                    if let Ok(val) = row.try_get::<Option<String>, _>(column) {
                        val
                    } else if let Ok(val) = row.try_get::<Option<String>, _>(index) {
                        val
                    } else if let Ok(val) = row.try_get::<Option<Vec<u8>>, _>(index) {
                        val.map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                    } else {
                        None
                    }
                };

            let column = ColumnInfo {
                name: get_string_value(&row, "COLUMN_NAME", 0),
                data_type: get_string_value(&row, "COLUMN_TYPE", 1),
                nullable: {
                    let nullable_str = get_string_value(&row, "IS_NULLABLE", 2);
                    nullable_str.to_uppercase() == "YES"
                },
                default_value: get_optional_string(&row, "COLUMN_DEFAULT", 3),
                collation: get_optional_string(&row, "COLLATION_NAME", 4).unwrap_or_default(),
                enum_values: None, // MySQL enum handling could be added later if needed
            };
            columns.push(column);
        }

        // Get index information
        let indexes_query = if schema.is_some() {
            format!(
                r#"
                SELECT
                    INDEX_NAME as name,
                    GROUP_CONCAT(COLUMN_NAME ORDER BY SEQ_IN_INDEX) as columns,
                    NON_UNIQUE = 0 as is_unique,
                    INDEX_NAME = 'PRIMARY' as is_primary,
                    INDEX_TYPE
                FROM INFORMATION_SCHEMA.STATISTICS
                WHERE TABLE_SCHEMA = '{schema_name}' AND TABLE_NAME = '{table}'
                GROUP BY INDEX_NAME, INDEX_TYPE, NON_UNIQUE
                ORDER BY INDEX_NAME
                "#
            )
        } else {
            format!(
                r#"
                SELECT
                    INDEX_NAME as name,
                    GROUP_CONCAT(COLUMN_NAME ORDER BY SEQ_IN_INDEX) as columns,
                    NON_UNIQUE = 0 as is_unique,
                    INDEX_NAME = 'PRIMARY' as is_primary,
                    INDEX_TYPE
                FROM INFORMATION_SCHEMA.STATISTICS
                WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}'
                GROUP BY INDEX_NAME, INDEX_TYPE, NON_UNIQUE
                ORDER BY INDEX_NAME
                "#
            )
        };

        let index_rows = sqlx::query(&indexes_query)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let mut indexes = Vec::new();
        for row in index_rows {
            // Helper function to safely get values
            let get_string_value = |row: &sqlx::mysql::MySqlRow, column: &str| -> String {
                if let Ok(val) = row.try_get::<String, _>(column) {
                    val
                } else if let Ok(bytes) = row.try_get::<Vec<u8>, _>(column) {
                    String::from_utf8_lossy(&bytes).to_string()
                } else {
                    "unknown".to_string()
                }
            };

            let get_bool_value = |row: &sqlx::mysql::MySqlRow, column: &str| -> bool {
                if let Ok(val) = row.try_get::<bool, _>(column) {
                    val
                } else if let Ok(val) = row.try_get::<i8, _>(column) {
                    val != 0
                } else if let Ok(val) = row.try_get::<u8, _>(column) {
                    val != 0
                } else {
                    false
                }
            };

            let index_name = get_string_value(&row, "name");
            let columns_str = get_string_value(&row, "columns");
            let is_unique = get_bool_value(&row, "is_unique");
            let is_primary = get_bool_value(&row, "is_primary");
            let index_type = get_string_value(&row, "INDEX_TYPE");

            let index_info = IndexInfo {
                name: index_name.clone(),
                definition: format!("({columns_str})"),
                index_type: index_type.to_lowercase(),
                is_primary,
                is_unique,
                predicate: None, // MySQL doesn't have partial indexes like PostgreSQL
                constraint_def: None,
            };
            indexes.push(index_info);
        }

        // Get foreign key information
        let fk_query = if schema.is_some() {
            format!(
                r#"
                SELECT
                    CONSTRAINT_NAME as name,
                    COLUMN_NAME as from_column,
                    REFERENCED_TABLE_NAME as to_table,
                    REFERENCED_COLUMN_NAME as to_column
                FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE
                WHERE TABLE_SCHEMA = '{schema_name}'
                  AND TABLE_NAME = '{table}'
                  AND REFERENCED_TABLE_NAME IS NOT NULL
                ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION
                "#
            )
        } else {
            format!(
                r#"
                SELECT
                    CONSTRAINT_NAME as name,
                    COLUMN_NAME as from_column,
                    REFERENCED_TABLE_NAME as to_table,
                    REFERENCED_COLUMN_NAME as to_column
                FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE
                WHERE TABLE_SCHEMA = DATABASE()
                  AND TABLE_NAME = '{table}'
                  AND REFERENCED_TABLE_NAME IS NOT NULL
                ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION
                "#
            )
        };

        let fk_rows = sqlx::query(&fk_query)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let mut foreign_keys = Vec::new();
        for row in fk_rows {
            // Helper function to safely get values
            let get_string_value = |row: &sqlx::mysql::MySqlRow, column: &str| -> String {
                if let Ok(val) = row.try_get::<String, _>(column) {
                    val
                } else if let Ok(bytes) = row.try_get::<Vec<u8>, _>(column) {
                    String::from_utf8_lossy(&bytes).to_string()
                } else {
                    "unknown".to_string()
                }
            };

            let constraint_name = get_string_value(&row, "name");
            let from_column = get_string_value(&row, "from_column");
            let to_table = get_string_value(&row, "to_table");
            let to_column = get_string_value(&row, "to_column");

            let fk_info = ForeignKeyInfo {
                name: constraint_name,
                definition: format!(
                    "FOREIGN KEY ({from_column}) REFERENCES {to_table}({to_column})"
                ),
            };
            foreign_keys.push(fk_info);
        }

        let table_details = TableDetails {
            schema: schema.unwrap_or("default").to_string(),
            name: original_table.clone(),
            full_name: if let Some(s) = schema {
                format!("{s}.{original_table}")
            } else {
                original_table.clone()
            },
            columns,
            indexes,
            check_constraints: Vec::new(), // MySQL check constraints are available in newer versions
            foreign_keys,
            referenced_by: Vec::new(), // Would need complex query to find referencing tables
            nested_field_details: std::collections::HashMap::new(),
        };

        debug!("[MySqlMetadataProvider::get_table_details] Table details retrieved successfully");
        Ok(table_details)
    }

    fn supports_explain(&self) -> bool {
        true // MySQL supports EXPLAIN
    }

    fn default_schema(&self) -> Option<String> {
        None // MySQL doesn't have a fixed default schema like SQLite's "main"
    }
}

/// MySQL database client implementation
pub struct MySqlClient {
    pool: MySqlPool,
    connection_info: ConnectionInfo,
    current_database: String,
    metadata_provider: MySqlMetadataProvider,
    /// How to open another connection to the same server (for `KILL QUERY`)
    connect_options: sqlx::mysql::MySqlConnectOptions,
    session: std::sync::Arc<SessionState>,
    /// The generation of the connection the last statement ran on
    seen_generation: std::sync::atomic::AtomicU64,
    /// A `BEGIN`/`START TRANSACTION` was sent and no `COMMIT`/`ROLLBACK` since
    in_transaction: std::sync::atomic::AtomicBool,
    server_limit: std::sync::Mutex<ServerLimit>,
    /// The limit the session currently carries, in seconds (0 = none)
    session_limit_secs: std::sync::atomic::AtomicU64,
    /// The database `USE` last selected, which a replacement connection re-selects
    selected_database: std::sync::Arc<std::sync::Mutex<String>>,
}

impl MySqlClient {
    pub async fn new(connection_info: ConnectionInfo) -> Result<Self, DatabaseError> {
        debug!("[MySqlClient::new] Creating MySQL client");

        // Build connection URL
        let original_host = connection_info.host.as_deref().unwrap_or("localhost");

        // Resolve *.localhost to 127.0.0.1 for connection
        let connection_host =
            if original_host == "localhost" || original_host.ends_with(".localhost") {
                "127.0.0.1"
            } else {
                original_host
            };

        let port = connection_info.port.unwrap_or(3306);
        let username = connection_info.username.as_deref().unwrap_or("root");
        let database = connection_info
            .database
            .clone()
            .unwrap_or_else(|| "mysql".to_string());

        let mut database_url = if let Some(password) = &connection_info.password {
            format!("mysql://{username}:{password}@{connection_host}:{port}/{database}")
        } else {
            format!("mysql://{username}@{connection_host}:{port}/{database}")
        };

        // Add query parameters and preserve original hostname if resolved
        let mut additional_params = Vec::new();

        // If we resolved a *.localhost domain, preserve the original hostname
        // for potential proxy routing via connection attributes
        if original_host != connection_host
            && original_host.ends_with(".localhost")
            && original_host != "localhost"
        {
            use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
            let encoded_host = utf8_percent_encode(original_host, NON_ALPHANUMERIC);
            additional_params.push(format!("original_host={encoded_host}"));
        }

        if !connection_info.options.is_empty() {
            let params: Vec<String> = connection_info
                .options
                .iter()
                .filter(|(k, _)| !is_dbcrust_internal_connection_option(k))
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            additional_params.extend(params);
        }

        if !additional_params.is_empty() {
            database_url.push('?');
            database_url.push_str(&additional_params.join("&"));
        }

        debug!(
            "[MySqlClient::new] Connecting to: {}",
            sanitize_connection_url(&database_url)
        );

        // The pool is the session: ONE connection, never retired. A
        // transaction, `SET @x`, a temporary table or `USE` lives on a
        // connection, so every statement and every metadata query runs on the
        // same one (callers queue). A replacement is detected through
        // `SessionState::generation`.
        let session = std::sync::Arc::new(SessionState::default());
        let selected_database = std::sync::Arc::new(std::sync::Mutex::new(database.clone()));
        let mut pool_options = MySqlPoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(3600))
            .idle_timeout(None)
            .max_lifetime(None);

        // Per-connection setup, on EVERY connection the pool opens (the first
        // and any replacement): optimizations, hardening (credential broker /
        // --read-only), the broker's time limit, the database `USE` selected
        let read_only = connection_read_only(&connection_info.options);
        let timeout_secs = connection_timeout_secs(&connection_info.options);
        {
            let session = session.clone();
            let selected = selected_database.clone();
            let initial_database = database.clone();
            pool_options = pool_options.after_connect(move |conn, _meta| {
                let session = session.clone();
                let selected = selected.clone();
                let initial_database = initial_database.clone();
                Box::pin(async move {
                    use sqlx::Executor;
                    conn.execute("SET SESSION sql_mode = 'TRADITIONAL'").await?;
                    // The query cache may be disabled or gone: best effort
                    let _ = conn.execute("SET SESSION query_cache_type = ON").await;
                    if read_only {
                        conn.execute("SET SESSION TRANSACTION READ ONLY").await?;
                    }
                    if let Some(secs) = timeout_secs {
                        // MySQL: milliseconds, SELECT only; MariaDB: seconds
                        // under another name. Each is best effort.
                        let _ = conn
                            .execute(&*format!(
                                "SET SESSION max_execution_time = {}",
                                secs * 1000
                            ))
                            .await;
                        let _ = conn
                            .execute(&*format!("SET SESSION max_statement_time = {secs}"))
                            .await;
                    }
                    let wanted = selected
                        .lock()
                        .map(|name| name.clone())
                        .unwrap_or_else(|_| initial_database.clone());
                    if wanted != initial_database {
                        conn.execute(&*format!("USE `{}`", wanted.replace('`', "``")))
                            .await?;
                    }
                    let id: (u64,) = sqlx::query_as("SELECT CONNECTION_ID()")
                        .fetch_one(&mut *conn)
                        .await?;
                    session
                        .connection_id
                        .store(id.0, std::sync::atomic::Ordering::Relaxed);
                    session
                        .generation
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(())
                })
            });
        }
        let connect_options = {
            use std::str::FromStr;
            sqlx::mysql::MySqlConnectOptions::from_str(&database_url)
                .map_err(|e| DatabaseError::ConnectionError(e.to_string()))?
        };
        let pool = pool_options
            .connect_with(connect_options.clone())
            .await
            .map_err(|e| DatabaseError::ConnectionError(e.to_string()))?;

        let metadata_provider = MySqlMetadataProvider::new(pool.clone());

        let seen_generation = std::sync::atomic::AtomicU64::new(
            session
                .generation
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        Ok(Self {
            pool,
            connection_info,
            current_database: database,
            metadata_provider,
            connect_options,
            session,
            seen_generation,
            in_transaction: std::sync::atomic::AtomicBool::new(false),
            server_limit: std::sync::Mutex::new(ServerLimit::Unknown),
            session_limit_secs: std::sync::atomic::AtomicU64::new(0),
            selected_database,
        })
    }

    /// Refuse the statement when the session's connection was replaced under an
    /// open transaction: running it would silently autocommit.
    fn check_session_continuity(&self) -> Result<(), DatabaseError> {
        use std::sync::atomic::Ordering::Relaxed;
        let now = self.session.generation.load(Relaxed);
        let before = self.seen_generation.swap(now, Relaxed);
        if now != before && self.in_transaction.swap(false, Relaxed) {
            return Err(DatabaseError::QueryError(LOST_TRANSACTION.to_string()));
        }
        Ok(())
    }

    /// Set the server-side time limit for the SELECT about to run to the
    /// process-wide query timeout (`--timeout`), once per change. The server
    /// then stops the statement itself (error 3024/1969, a timeout) instead of
    /// the client giving up on one that keeps running. A server that accepts
    /// neither variable keeps the client-side limit only, silently. A
    /// broker-set limit (per-connection hardening) is left alone.
    async fn arm_server_limit(&self, sql: &str) {
        use std::sync::atomic::Ordering::Relaxed;
        if connection_timeout_secs(&self.connection_info.options).is_some()
            || !is_server_limited_statement(sql)
        {
            return;
        }
        let wanted = dbcrust_core::database::query_timeout().map_or(0, |limit| limit.as_secs());
        let Ok(mut flavour) = self.server_limit.lock().map(|guard| *guard) else {
            return;
        };
        if flavour == ServerLimit::None
            || self.session_limit_secs.load(Relaxed) == wanted
            || (wanted == 0 && flavour == ServerLimit::Unknown)
        {
            return;
        }
        let try_set = |variable: &'static str, value: u64| {
            let statement = format!("SET SESSION {variable} = {value}");
            let pool = self.pool.clone();
            async move { sqlx::raw_sql(&statement).execute(&pool).await.is_ok() }
        };
        if matches!(flavour, ServerLimit::Unknown | ServerLimit::MySql)
            && try_set("max_execution_time", wanted.saturating_mul(1000)).await
        {
            flavour = ServerLimit::MySql;
        } else if matches!(flavour, ServerLimit::Unknown | ServerLimit::MariaDb)
            && try_set("max_statement_time", wanted).await
        {
            flavour = ServerLimit::MariaDb;
        } else {
            flavour = ServerLimit::None;
        }
        if let Ok(mut guard) = self.server_limit.lock() {
            *guard = flavour;
        }
        if flavour != ServerLimit::None {
            self.session_limit_secs.store(wanted, Relaxed);
        }
    }

    /// Format JSON EXPLAIN output into a readable format
    async fn format_json_explain_output(
        &self,
        rows: Vec<MySqlRow>,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        use serde_json::Value;

        debug!("[MySqlClient::format_json_explain_output] Formatting JSON EXPLAIN output");

        let mut results = Vec::new();
        results.push(vec!["MySQL Query Plan".to_string()]);
        results.push(vec!["".to_string()]);

        for row in rows {
            // Get the JSON string from the first column
            let json_str = if let Ok(val) = row.try_get::<String, _>(0) {
                val
            } else if let Ok(bytes) = row.try_get::<Vec<u8>, _>(0) {
                String::from_utf8_lossy(&bytes).to_string()
            } else {
                continue;
            };

            // Parse JSON
            match serde_json::from_str::<Value>(&json_str) {
                Ok(json) => {
                    // Use performance analyzer to get metrics
                    let performance_metrics = PerformanceAnalyzer::analyze_mysql_plan(&json);

                    // Add performance summary header
                    let performance_summary =
                        PerformanceAnalyzer::format_metrics_with_colors(&performance_metrics);
                    for line in performance_summary {
                        results.push(vec![line]);
                    }

                    results.push(vec!["".to_string()]);
                    results.push(vec![
                        "💡 Use \\ecopy to copy the raw JSON plan to clipboard".to_string(),
                    ]);
                    results.push(vec!["".to_string()]);
                    results.push(vec!["Detailed Plan Steps:".to_string()]);
                    results.push(vec!["".to_string()]);

                    // Add the detailed recursive formatting
                    self.format_explain_json_recursive(&json, &mut results, 0);
                }
                Err(e) => {
                    debug!(
                        "[MySqlClient::format_json_explain_output] JSON parse error: {}",
                        e
                    );
                    results.push(vec![format!("JSON Parse Error: {}", e)]);
                    results.push(vec![json_str]);
                }
            }
        }

        if results.len() <= 2 {
            results.push(vec!["No query plan information available".to_string()]);
        }

        Ok(results)
    }

    /// Recursively format JSON EXPLAIN plan
    fn format_explain_json_recursive(
        &self,
        json: &serde_json::Value,
        results: &mut Vec<Vec<String>>,
        indent: usize,
    ) {
        use serde_json::Value;

        let indent_str = "  ".repeat(indent);

        match json {
            Value::Object(obj) => {
                // Handle query_block or cost_info specially
                if let Some(query_block) = obj.get("query_block") {
                    results.push(vec![format!("{}Query Block:", indent_str)]);
                    if let Some(select_id) = query_block.get("select_id") {
                        results.push(vec![format!("{}  Select ID: {}", indent_str, select_id)]);
                    }
                    if let Some(cost_info) = query_block.get("cost_info") {
                        self.format_cost_info(cost_info, results, indent + 1);
                    }
                    if let Some(table) = query_block.get("table") {
                        self.format_table_info(table, results, indent + 1);
                    }
                    if let Some(nested_loop) = query_block.get("nested_loop") {
                        results.push(vec![format!("{}  Nested Loop:", indent_str)]);
                        self.format_explain_json_recursive(nested_loop, results, indent + 2);
                    }
                } else if let Some(table_name) = obj.get("table_name") {
                    results.push(vec![format!("{}Table: {}", indent_str, table_name)]);
                    if let Some(access_type) = obj.get("access_type") {
                        results.push(vec![format!(
                            "{}  Access Type: {}",
                            indent_str, access_type
                        )]);
                    }
                    if let Some(key) = obj.get("key") {
                        results.push(vec![format!("{}  Key: {}", indent_str, key)]);
                    }
                    if let Some(rows_examined) = obj.get("rows_examined_per_scan") {
                        results.push(vec![format!(
                            "{}  Rows Examined: {}",
                            indent_str, rows_examined
                        )]);
                    }
                    if let Some(cost_info) = obj.get("cost_info") {
                        self.format_cost_info(cost_info, results, indent + 1);
                    }
                } else {
                    // Generic object formatting
                    for (key, value) in obj {
                        match value {
                            Value::Object(_) | Value::Array(_) => {
                                results.push(vec![format!("{}{}:", indent_str, key)]);
                                self.format_explain_json_recursive(value, results, indent + 1);
                            }
                            _ => {
                                results.push(vec![format!("{}{}: {}", indent_str, key, value)]);
                            }
                        }
                    }
                }
            }
            Value::Array(arr) => {
                for (i, item) in arr.iter().enumerate() {
                    results.push(vec![format!("{}[{}]:", indent_str, i)]);
                    self.format_explain_json_recursive(item, results, indent + 1);
                }
            }
            _ => {
                results.push(vec![format!("{}{}", indent_str, json)]);
            }
        }
    }

    /// Format cost information
    fn format_cost_info(
        &self,
        cost_info: &serde_json::Value,
        results: &mut Vec<Vec<String>>,
        indent: usize,
    ) {
        let indent_str = "  ".repeat(indent);

        if let Some(obj) = cost_info.as_object() {
            results.push(vec![format!("{}Cost Info:", indent_str)]);
            if let Some(read_cost) = obj.get("read_cost") {
                results.push(vec![format!("{}  Read Cost: {}", indent_str, read_cost)]);
            }
            if let Some(eval_cost) = obj.get("eval_cost") {
                results.push(vec![format!("{}  Eval Cost: {}", indent_str, eval_cost)]);
            }
            if let Some(prefix_cost) = obj.get("prefix_cost") {
                results.push(vec![format!(
                    "{}  Prefix Cost: {}",
                    indent_str, prefix_cost
                )]);
            }
            if let Some(data_read_per_join) = obj.get("data_read_per_join") {
                results.push(vec![format!(
                    "{}  Data Read Per Join: {}",
                    indent_str, data_read_per_join
                )]);
            }
        }
    }

    /// Format table information
    fn format_table_info(
        &self,
        table: &serde_json::Value,
        results: &mut Vec<Vec<String>>,
        indent: usize,
    ) {
        let indent_str = "  ".repeat(indent);

        if let Some(obj) = table.as_object() {
            if let Some(table_name) = obj.get("table_name") {
                results.push(vec![format!("{}Table: {}", indent_str, table_name)]);
            }
            if let Some(access_type) = obj.get("access_type") {
                results.push(vec![format!(
                    "{}  Access Type: {}",
                    indent_str, access_type
                )]);
            }
            if let Some(key) = obj.get("key") {
                results.push(vec![format!("{}  Index: {}", indent_str, key)]);
            }
            if let Some(key_length) = obj.get("key_length") {
                results.push(vec![format!("{}  Key Length: {}", indent_str, key_length)]);
            }
            if let Some(rows_examined) = obj.get("rows_examined_per_scan") {
                results.push(vec![format!(
                    "{}  Rows Examined per Scan: {}",
                    indent_str, rows_examined
                )]);
            }
            if let Some(rows_produced) = obj.get("rows_produced_per_join") {
                results.push(vec![format!(
                    "{}  Rows Produced per Join: {}",
                    indent_str, rows_produced
                )]);
            }
            if let Some(filtered) = obj.get("filtered") {
                results.push(vec![format!("{}  Filtered: {}%", indent_str, filtered)]);
            }
            if let Some(cost_info) = obj.get("cost_info") {
                self.format_cost_info(cost_info, results, indent + 1);
            }
            if let Some(used_columns) = obj.get("used_columns") {
                if let Some(arr) = used_columns.as_array() {
                    let columns: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(|s| s.to_string())
                        .collect();
                    if !columns.is_empty() {
                        results.push(vec![format!(
                            "{}  Used Columns: {}",
                            indent_str,
                            columns.join(", ")
                        )]);
                    }
                }
            }
        }
    }

    /// Shared row building for `execute_query`/`execute_query_structured`:
    /// a data cell is `None` exactly when the database value is SQL NULL.
    /// The columns `sql` would return, from the prepared statement alone (it
    /// is not run). Empty when it has none, when the server refuses to
    /// prepare it (DDL) or cannot say.
    async fn described_columns(&self, sql: &str) -> Vec<String> {
        use sqlx::Executor;
        if !dbcrust_core::sql_buffer::statement_may_return_rows(sql) {
            return Vec::new();
        }
        match (&self.pool).describe(sql).await {
            Ok(description) => description
                .columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect(),
            Err(error) => {
                debug!("[MySqlClient] describe failed, no columns for the empty result: {error}");
                Vec::new()
            }
        }
    }

    async fn execute_query_structured_impl(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        Ok(self.execute_query_cells(sql).await?.0)
    }

    /// The rows, and the cells (data row, column, text) whose display text is
    /// a decoration of a value (JSON, an array, GeoJSON): the text is that
    /// value as the server sent it.
    async fn execute_query_cells(
        &self,
        sql: &str,
    ) -> Result<(StructuredQueryResult, Vec<(usize, usize, String)>), DatabaseError> {
        debug!("[MySqlClient::execute_query] Executing query");

        let sql = translate_regex_operators(sql, RegexTarget::MySql)?;
        self.check_session_continuity()?;
        self.arm_server_limit(&sql).await;
        // Cancelled mid-statement (the client's own timeout, Ctrl-C): the guard
        // asks the server to stop it
        let guard = StatementGuard {
            options: Some(self.connect_options.clone()),
            state: self.session.clone(),
        };
        let fetched = fetch_all_any_protocol(&self.pool, &sql).await;
        guard.finish();
        let rows = fetched.map_err(statement_err)?;
        if let Some(open) = dbcrust_core::sql_buffer::transaction_effect(&sql) {
            self.in_transaction
                .store(open, std::sync::atomic::Ordering::Relaxed);
        }

        if rows.is_empty() {
            // No row: the columns of a SELECT still exist, a statement without
            // a result set (DDL, INSERT) has none
            let empty = StructuredQueryResult {
                columns: self.described_columns(&sql).await,
                rows: Vec::new(),
            };
            return Ok((empty, Vec::new()));
        }

        // Get column names from the first row
        let first_row = &rows[0];
        let columns: Vec<String> = (0..first_row.len())
            .map(|i| first_row.column(i).name().to_string())
            .collect();

        // Convert rows to strings with complex display formatting, keeping
        // SQL NULL distinct from "" (NULL-ness is decided from the raw
        // value, never from the formatted/transformed string)
        let mut structured_rows = Vec::with_capacity(rows.len());
        let mut machine_cells = Vec::new();
        for (row_index, row) in rows.into_iter().enumerate() {
            let mut structured_row = Vec::with_capacity(row.len());
            for i in 0..row.len() {
                if mysql_value_is_null(&row, i) {
                    structured_row.push(None);
                } else {
                    let column_name = row.column(i).name();
                    let (display, machine) =
                        format_mysql_value_with_complex_display(&row, i, column_name)?;
                    if let Some(machine) = machine {
                        machine_cells.push((row_index, i, machine));
                    }
                    structured_row.push(Some(display));
                }
            }
            structured_rows.push(structured_row);
        }

        debug!(
            "[MySqlClient::execute_query] Query completed with {} rows",
            structured_rows.len()
        );
        Ok((
            StructuredQueryResult {
                columns,
                rows: structured_rows,
            },
            machine_cells,
        ))
    }
}

#[async_trait]
impl DatabaseClient for MySqlClient {
    fn timeout_grace(&self, sql: &str) -> std::time::Duration {
        // A SELECT carries the server's own time limit (see `arm_server_limit`):
        // give the server's answer a moment to arrive before giving up. Anything
        // else has no server limit, so the limit asked for is the limit.
        let server_limited = is_server_limited_statement(sql)
            && self
                .server_limit
                .lock()
                .is_ok_and(|flavour| *flavour != ServerLimit::None);
        if server_limited {
            dbcrust_core::database::DEFAULT_TIMEOUT_GRACE
        } else {
            std::time::Duration::ZERO
        }
    }

    fn null_display(&self) -> &'static str {
        // SQL NULL has always rendered as "" in tables and CSV
        ""
    }

    async fn execute_query_display(&self, sql: &str) -> Result<DisplayRows, DatabaseError> {
        let (result, machine_cells) = self.execute_query_cells(sql).await?;
        Ok(result
            .into_sql_display_keeping_columns(self.null_display())
            .with_machine_cells(machine_cells))
    }

    async fn execute_query_structured(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        self.execute_query_structured_impl(sql).await
    }

    async fn test_query(&self, sql: &str) -> Result<(), DatabaseError> {
        debug!("[MySqlClient::test_query] Testing query for validation");
        let sql = translate_regex_operators(sql, RegexTarget::MySql)?;
        // For MySQL, we can use EXPLAIN to validate query syntax without executing it
        let explain_sql = format!("EXPLAIN {sql}");

        match sqlx::query(&explain_sql).fetch_all(&self.pool).await {
            Ok(_) => Ok(()),
            Err(e) => Err(DatabaseError::QueryError(format!(
                "Query validation failed: {e}"
            ))),
        }
    }

    async fn explain_query(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[MySqlClient::explain_query] Executing EXPLAIN for query");

        let sql = translate_regex_operators(sql, RegexTarget::MySql)?;
        // Try EXPLAIN FORMAT=JSON first for better structured output
        let json_explain_sql = format!("EXPLAIN FORMAT=JSON {sql}");
        let json_result = sqlx::query(&json_explain_sql).fetch_all(&self.pool).await;

        match json_result {
            Ok(rows) if !rows.is_empty() => {
                debug!("[MySqlClient::explain_query] Using JSON format");
                return self.format_json_explain_output(rows).await;
            }
            Err(e) => {
                debug!(
                    "[MySqlClient::explain_query] JSON format failed: {}, falling back to standard",
                    e
                );
            }
            _ => {
                debug!(
                    "[MySqlClient::explain_query] JSON format returned empty, falling back to standard"
                );
            }
        }

        // Fallback to standard EXPLAIN format
        debug!("[MySqlClient::explain_query] Using standard EXPLAIN format");
        let explain_sql = format!("EXPLAIN {sql}");
        self.execute_query(&explain_sql).await
    }

    async fn explain_query_raw(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[MySqlClient::explain_query_raw] Executing raw EXPLAIN for query");

        let sql = translate_regex_operators(sql, RegexTarget::MySql)?;
        // Try EXPLAIN FORMAT=JSON first for raw structured output
        let json_explain_sql = format!("EXPLAIN FORMAT=JSON {sql}");
        let json_result = self.execute_query(&json_explain_sql).await;

        if json_result.is_ok() {
            debug!("[MySqlClient::explain_query_raw] Using JSON format");
            return json_result;
        }

        // Fallback to standard EXPLAIN format if JSON fails
        debug!("[MySqlClient::explain_query_raw] JSON format failed, falling back to standard");
        let explain_sql = format!("EXPLAIN {sql}");
        self.execute_query(&explain_sql).await
    }

    async fn list_databases(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[MySqlClient::list_databases] Listing databases with enhanced information");

        // Try enhanced query first with character set and collation info
        let enhanced_query = r#"
            SELECT
                SCHEMA_NAME as 'Database',
                DEFAULT_CHARACTER_SET_NAME as 'Charset',
                DEFAULT_COLLATION_NAME as 'Collation'
            FROM INFORMATION_SCHEMA.SCHEMATA
            ORDER BY SCHEMA_NAME
        "#;

        let enhanced_result = sqlx::query(enhanced_query).fetch_all(&self.pool).await;

        match enhanced_result {
            Ok(rows) => {
                debug!(
                    "[MySqlClient::list_databases] Using enhanced format with charset/collation"
                );
                let mut results = Vec::new();

                // Add header row for enhanced format
                results.push(vec![
                    "Database".to_string(),
                    "Charset".to_string(),
                    "Collation".to_string(),
                ]);

                // Add data rows with enhanced information
                for row in rows {
                    let get_string_value = |row: &sqlx::mysql::MySqlRow, index: usize| -> String {
                        if let Ok(val) = row.try_get::<String, _>(index) {
                            val
                        } else if let Ok(bytes) = row.try_get::<Vec<u8>, _>(index) {
                            String::from_utf8_lossy(&bytes).to_string()
                        } else {
                            "unknown".to_string()
                        }
                    };

                    let db_name = get_string_value(&row, 0);
                    let charset = get_string_value(&row, 1);
                    let collation = get_string_value(&row, 2);

                    results.push(vec![db_name, charset, collation]);
                }

                debug!(
                    "[MySqlClient::list_databases] Found {} databases with enhanced info",
                    results.len() - 1
                );
                return Ok(results);
            }
            Err(e) => {
                debug!(
                    "[MySqlClient::list_databases] Enhanced query failed: {}, falling back to basic",
                    e
                );
            }
        }

        // Fallback to basic SHOW DATABASES
        debug!("[MySqlClient::list_databases] Using basic SHOW DATABASES format");
        let query = "SHOW DATABASES";
        let rows = sqlx::query(query)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let mut results = Vec::new();

        // Add header row
        results.push(vec!["Database".to_string()]);

        // Add data rows
        for row in rows {
            let db_name = if let Ok(name) = row.try_get::<String, _>(0) {
                name
            } else if let Ok(bytes) = row.try_get::<Vec<u8>, _>(0) {
                String::from_utf8_lossy(&bytes).to_string()
            } else {
                "unknown".to_string()
            };
            results.push(vec![db_name]);
        }

        debug!(
            "[MySqlClient::list_databases] Found {} databases",
            results.len() - 1
        );
        Ok(results)
    }

    async fn connect_to_database(&mut self, database: &str) -> Result<(), DatabaseError> {
        debug!(
            "[MySqlClient::connect_to_database] Connecting to database: {}",
            database
        );

        // Execute USE statement to change database
        let use_query = format!("USE `{database}`");
        sqlx::raw_sql(&use_query)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;

        self.current_database = database.to_string();
        // a replacement connection selects it again
        if let Ok(mut selected) = self.selected_database.lock() {
            *selected = database.to_string();
        }

        Ok(())
    }

    fn get_current_database(&self) -> String {
        self.current_database.clone()
    }

    fn get_connection_info(&self) -> &ConnectionInfo {
        &self.connection_info
    }

    fn get_metadata_provider(&self) -> &dyn MetadataProvider {
        &self.metadata_provider
    }

    async fn is_connected(&self) -> bool {
        // Try a simple query to check if connection is still alive
        (sqlx::query("SELECT 1").fetch_one(&self.pool).await).is_ok()
    }

    async fn close(&mut self) -> Result<(), DatabaseError> {
        debug!("[MySqlClient::close] Closing MySQL connection");
        self.pool.close().await;
        Ok(())
    }

    async fn get_server_info(&self) -> Result<ServerInfo, DatabaseError> {
        debug!("[MySqlClient::get_server_info] Fetching server version information");

        // Query MySQL version
        let version_query = "SELECT VERSION()";
        let version_row = sqlx::query(version_query)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to get MySQL version: {e}")))?;

        let version_string = mysql_text(&version_row, 0).ok_or_else(|| {
            DatabaseError::QueryError("Failed to read the MySQL version string".to_string())
        })?;
        debug!(
            "[MySqlClient::get_server_info] Raw version string: {}",
            version_string
        );

        // Create ServerInfo for MySQL
        let mut server_info = ServerInfo::mysql(version_string);

        // Add any additional MySQL-specific information
        server_info.additional_info.insert(
            "current_database".to_string(),
            self.current_database.clone(),
        );

        // Try to get additional server information (non-critical, don't fail if these queries fail)
        if let Ok(uptime_row) = sqlx::query("SHOW GLOBAL STATUS LIKE 'Uptime'")
            .fetch_one(&self.pool)
            .await
        {
            if let Some(uptime_seconds) = mysql_text(&uptime_row, "Value") {
                if let Ok(uptime) = uptime_seconds.parse::<u64>() {
                    let uptime_days = (uptime / 86400) as i32;
                    server_info
                        .additional_info
                        .insert("uptime_days".to_string(), uptime_days.to_string());
                }
            }
        }

        if let Ok(max_conn_row) = sqlx::query("SHOW VARIABLES LIKE 'max_connections'")
            .fetch_one(&self.pool)
            .await
        {
            if let Some(max_connections) = mysql_text(&max_conn_row, "Value") {
                server_info
                    .additional_info
                    .insert("max_connections".to_string(), max_connections);
            }
        }

        // Check if this MySQL version supports roles (MySQL 8.0+)
        if let Some(major_version) = server_info.version_major {
            if major_version >= 8 {
                server_info.supports_roles = true;
                server_info
                    .additional_info
                    .insert("role_support".to_string(), "true".to_string());
            }
        }

        debug!("[MySqlClient::get_server_info] Server info retrieved successfully");
        Ok(server_info)
    }
}

/// A MySQL value as `(display text, machine text)`: the display text is the
/// value with complex display applied (JSON, arrays and GeoJSON are
/// decorated); the machine text is the value as the server sent it, given
/// only when the display text is a decoration of it.
fn format_mysql_value_with_complex_display(
    row: &MySqlRow,
    column_index: usize,
    column_name: &str,
) -> Result<(String, Option<String>), DatabaseError> {
    use sqlx::TypeInfo;
    let raw_value = format_mysql_value(row, column_index)?;
    let display = decorate_mysql_value(&raw_value, column_name);
    // A JSON column's text is the server's normalised form (`{"a": 1}`):
    // the machine text is its compact form. Any other value that was
    // decorated (a string that looks like JSON) is given exactly as stored.
    let is_json_column = row.column(column_index).type_info().name() == "JSON";
    let machine = if is_json_column {
        compact_json(&raw_value)
    } else {
        raw_value
    };
    Ok((display.clone(), (display != machine).then_some(machine)))
}

/// `text` as compact JSON (keys in their order), or `text` itself when it does
/// not parse.
fn compact_json(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .map(|value| value.to_string())
        .unwrap_or_else(|_| text.to_string())
}

/// `raw_value` with complex display applied (unchanged when it is not a
/// complex value).
fn decorate_mysql_value(raw_value: &str, column_name: &str) -> String {
    // Check if this value should use complex display
    if GenericComplexTypeDetector::should_use_complex_display(column_name, raw_value) {
        if let Some(detected_type) = GenericComplexTypeDetector::detect_type(raw_value) {
            return format_complex_value(raw_value, detected_type);
        }
    }

    // Check for MySQL-specific data types
    if is_mysql_json_column(column_name) || is_potential_json(raw_value) {
        if let Ok(adapter) = JsonDisplayAdapter::new(raw_value.to_string()) {
            let config = ComplexDisplayConfig::default();
            return adapter.format(&config);
        }
    }

    // Check for spatial/geometry data that might be GeoJSON
    if is_mysql_spatial_column(column_name) {
        // Try to convert spatial data to GeoJSON using MySQL's ST_AsGeoJSON
        // For now, we'll just detect if the raw value looks like GeoJSON
        if raw_value.contains("coordinates") && raw_value.contains("type") {
            if let Ok(adapter) = GeoJsonDisplayAdapter::new(raw_value.to_string()) {
                let config = ComplexDisplayConfig::default();
                return adapter.format(&config);
            }
        }
    }

    raw_value.to_string()
}

/// Check if a column name indicates it's a JSON column
fn is_mysql_json_column(column_name: &str) -> bool {
    let name_lower = column_name.to_lowercase();
    name_lower.contains("json") || name_lower.ends_with("_data") || name_lower.ends_with("_config")
}

/// Check if a column name indicates it's a spatial/geometry column
fn is_mysql_spatial_column(column_name: &str) -> bool {
    let name_lower = column_name.to_lowercase();
    name_lower.contains("geo")
        || name_lower.contains("point")
        || name_lower.contains("polygon")
        || name_lower.contains("location")
        || name_lower.contains("coords")
        || name_lower.contains("geometry")
}

/// Check if a value looks like JSON
fn is_potential_json(value: &str) -> bool {
    let trimmed = value.trim();
    (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
}

/// Format a value using the appropriate complex display adapter
fn format_complex_value(value: &str, data_type: ComplexDataType) -> String {
    let config = ComplexDisplayConfig::default();

    match data_type {
        ComplexDataType::Json => {
            if let Ok(adapter) = JsonDisplayAdapter::new(value.to_string()) {
                adapter.format(&config)
            } else {
                value.to_string()
            }
        }
        ComplexDataType::GeoJson => {
            if let Ok(adapter) = GeoJsonDisplayAdapter::new(value.to_string()) {
                adapter.format(&config)
            } else {
                value.to_string()
            }
        }
        ComplexDataType::Array | ComplexDataType::Vector => {
            if let Ok(adapter) = ArrayDisplayAdapter::from_json_string(value) {
                adapter.format(&config)
            } else {
                value.to_string()
            }
        }
        _ => value.to_string(), // Fallback for unsupported types
    }
}

/// Whether the raw database value at `column_index` is SQL NULL.
///
/// Mirrors the NULL check inside [`format_mysql_value`] (which renders NULL
/// as the legacy `""` sentinel, untouched by the complex-display wrapper) so
/// callers can decide NULL-ness from the raw value before any formatting.
fn mysql_value_is_null(row: &MySqlRow, column_index: usize) -> bool {
    use sqlx::ValueRef;
    use sqlx::{Column, TypeInfo};

    let is_null = row
        .try_get_raw(column_index)
        .map(|value_ref| value_ref.is_null())
        .unwrap_or(false);
    // sqlx reports the zero date (`0000-00-00`) as NULL too. It is a value:
    // only a cell with no bytes at all is SQL NULL.
    is_null
        && !(matches!(
            row.column(column_index).type_info().name(),
            "DATE" | "DATETIME" | "TIMESTAMP"
        ) && row.try_get_unchecked::<Vec<u8>, _>(column_index).is_ok())
}

/// MySQL sets BINARY_FLAG for real binary data (charset 63) and for text in a `_bin`
/// collation (MySQL 8 stores schema/table names as utf8mb3_bin); sqlx 0.8 drops the
/// collation id, so valid UTF-8 without control characters (other than \t \n \r) is
/// shown as text and anything else stays `\x<hex>`.
fn render_mysql_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text)
            if !text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r')) =>
        {
            text.to_string()
        }
        _ => format!("\\x{}", hex::encode(bytes)),
    }
}

/// Read a text cell that may arrive BINARY-flagged (`_bin` collations): `String` first,
/// then raw bytes decoded lossily. `None` for NULL or an unreadable cell.
fn mysql_text<I: sqlx::ColumnIndex<MySqlRow> + Copy>(row: &MySqlRow, index: I) -> Option<String> {
    if let Ok(value) = row.try_get::<Option<String>, _>(index) {
        return value;
    }
    row.try_get::<Option<Vec<u8>>, _>(index)
        .ok()
        .flatten()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// Format a MySQL value to string representation
fn format_mysql_value(row: &MySqlRow, column_index: usize) -> Result<String, DatabaseError> {
    use sqlx::TypeInfo;

    let column = row.column(column_index);
    let type_info = column.type_info();

    // First, check whether the value is NULL
    if mysql_value_is_null(row, column_index) {
        return Ok("".to_string());
    }

    // DATE, DATETIME and TIMESTAMP are printed from the bytes the server sent:
    // chrono cannot hold what MySQL stores (0000-00-00, 2024-05-00), and a
    // value it cannot hold must not fail the whole query or turn into NULL.
    if matches!(type_info.name(), "DATE" | "DATETIME" | "TIMESTAMP") {
        if let Ok(bytes) = row.try_get_unchecked::<Vec<u8>, _>(column_index) {
            if let Some(text) = format_mysql_temporal(type_info.name() == "DATE", &bytes) {
                return Ok(text);
            }
        }
    }

    // Try different types in order of likelihood for MySQL

    // Try as signed integers
    if let Ok(val) = row.try_get::<i64, _>(column_index) {
        return Ok(val.to_string());
    }

    if let Ok(val) = row.try_get::<i32, _>(column_index) {
        return Ok(val.to_string());
    }

    if let Ok(val) = row.try_get::<i16, _>(column_index) {
        return Ok(val.to_string());
    }

    if let Ok(val) = row.try_get::<i8, _>(column_index) {
        return Ok(val.to_string());
    }

    // Try as unsigned integers
    if let Ok(val) = row.try_get::<u64, _>(column_index) {
        return Ok(val.to_string());
    }

    if let Ok(val) = row.try_get::<u32, _>(column_index) {
        return Ok(val.to_string());
    }

    if let Ok(val) = row.try_get::<u16, _>(column_index) {
        return Ok(val.to_string());
    }

    if let Ok(val) = row.try_get::<u8, _>(column_index) {
        return Ok(val.to_string());
    }

    // Try as floating point
    if let Ok(val) = row.try_get::<f64, _>(column_index) {
        return Ok(val.to_string());
    }

    if let Ok(val) = row.try_get::<f32, _>(column_index) {
        return Ok(val.to_string());
    }

    // Try as decimal (for DECIMAL/NUMERIC types)
    if let Ok(val) = row.try_get::<Decimal, _>(column_index) {
        return Ok(val.to_string());
    }

    // Try as string/text
    if let Ok(val) = row.try_get::<String, _>(column_index) {
        return Ok(val);
    }

    // Try as boolean
    if let Ok(val) = row.try_get::<bool, _>(column_index) {
        return Ok(if val {
            "1".to_string()
        } else {
            "0".to_string()
        });
    }

    // Try chrono types for dates/times first
    if let Ok(val) = row.try_get::<chrono::NaiveDateTime, _>(column_index) {
        return Ok(val.format("%Y-%m-%d %H:%M:%S").to_string());
    }

    if let Ok(val) = row.try_get::<chrono::DateTime<chrono::Utc>, _>(column_index) {
        return Ok(val.format("%Y-%m-%d %H:%M:%S").to_string());
    }

    if let Ok(val) = row.try_get::<chrono::DateTime<chrono::Local>, _>(column_index) {
        return Ok(val.format("%Y-%m-%d %H:%M:%S").to_string());
    }

    if let Ok(val) = row.try_get::<chrono::NaiveDate, _>(column_index) {
        return Ok(val.format("%Y-%m-%d").to_string());
    }

    // TIME is an interval in MySQL (-838:59:59 to 838:59:59, with fractional
    // seconds), not a time of day: `NaiveTime` cannot hold most of that range.
    if let Ok(val) = row.try_get::<MySqlTime, _>(column_index) {
        return Ok(format_mysql_time(
            val.sign().is_negative(),
            val.hours(),
            val.minutes(),
            val.seconds(),
            val.microseconds(),
        ));
    }

    // Binary-flagged columns: real binary data or `_bin` text (date/time and numeric
    // columns never get here: sqlx does not accept them as bytes).
    if let Ok(bytes) = row.try_get::<Vec<u8>, _>(column_index) {
        return Ok(render_mysql_bytes(&bytes));
    }

    // If all else fails, try to convert via the type system
    match type_info.name() {
        "DECIMAL" | "NUMERIC" => {
            // MySQL DECIMAL types - try as string representation
            if let Ok(val) = row.try_get_unchecked::<String, _>(column_index) {
                Ok(val)
            } else {
                Err(DatabaseError::QueryError(format!(
                    "Unable to format DECIMAL value at column {column_index}"
                )))
            }
        }
        "JSON" => {
            // ColumnType::Json is accepted by neither String nor Vec<u8>: bypass the check.
            if let Ok(val) = row.try_get_unchecked::<String, _>(column_index) {
                Ok(val)
            } else if let Ok(bytes) = row.try_get_unchecked::<Vec<u8>, _>(column_index) {
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            } else {
                Err(DatabaseError::QueryError(format!(
                    "Unable to format JSON value at column {column_index}"
                )))
            }
        }
        // Servers usually send SET as MYSQL_TYPE_STRING (handled above); this covers 0xf8.
        "SET" => match row.try_get_unchecked::<Vec<u8>, _>(column_index) {
            Ok(bytes) => Ok(render_mysql_bytes(&bytes)),
            Err(_) => Err(DatabaseError::QueryError(format!(
                "Unable to format SET value at column {column_index}"
            ))),
        },
        "GEOMETRY" => match row.try_get_unchecked::<Vec<u8>, _>(column_index) {
            Ok(bytes) => Ok(format!("\\x{}", hex::encode(bytes))),
            Err(_) => Err(DatabaseError::QueryError(format!(
                "Unable to format GEOMETRY value at column {column_index}"
            ))),
        },
        _ => {
            // A cell must not become descriptive text that looks like data:
            // fail the query and say which column. What reaches here is what
            // sqlx cannot decode at all (for example a zero date such as
            // 0000-00-00); selecting it as text still works.
            Err(DatabaseError::QueryError(format!(
                "Unable to decode a {} value at column {column_index}; \
                 select it as text (CAST(<column> AS CHAR))",
                type_info.name()
            )))
        }
    }
}

/// A DATE, DATETIME or TIMESTAMP value the way MySQL prints it, from the
/// bytes of the binary protocol (a length byte of 0, 4, 7 or 11, then
/// nothing for the zero date, else year, month and day, then the time of day,
/// then the microseconds), or the text of the text protocol. Zero and partial dates
/// (`0000-00-00`, `2024-05-00`) are printed as stored, and a fraction is
/// shown when there is one, without trailing zeros (the column's declared
/// precision is not known here). `None` for bytes that are neither.
fn format_mysql_temporal(date_only: bool, bytes: &[u8]) -> Option<String> {
    // Binary protocol: the first byte is the length of what follows.
    let binary = match bytes.split_first() {
        Some((&length, rest))
            if matches!(length, 0 | 4 | 7 | 11) && usize::from(length) == rest.len() =>
        {
            Some(rest)
        }
        _ => None,
    };
    let bytes = binary.unwrap_or(bytes);
    let (year, month, day, hour, minute, second, micros) = match bytes.len() {
        _ if binary.is_some() && bytes.is_empty() => (0, 0, 0, 0, 0, 0, 0),
        4 | 7 | 11 if binary.is_some() => {
            let year = u16::from_le_bytes([bytes[0], bytes[1]]);
            let (hour, minute, second) = match bytes.len() {
                4 => (0, 0, 0),
                _ => (bytes[4], bytes[5], bytes[6]),
            };
            let micros = match bytes.len() {
                11 => u32::from_le_bytes([bytes[7], bytes[8], bytes[9], bytes[10]]),
                _ => 0,
            };
            (year, bytes[2], bytes[3], hour, minute, second, micros)
        }
        _ => {
            // Text protocol: already what MySQL prints.
            let text = std::str::from_utf8(bytes).ok()?;
            return text
                .starts_with(|c: char| c.is_ascii_digit())
                .then(|| text.to_string());
        }
    };
    let mut text = format!("{year:04}-{month:02}-{day:02}");
    if !date_only {
        text.push_str(&format!(" {hour:02}:{minute:02}:{second:02}"));
        if micros != 0 {
            text.push_str(format!(".{micros:06}").trim_end_matches('0'));
        }
    }
    Some(text)
}

/// A `TIME` value the way MySQL prints it: `[-]HH:MM:SS[.ffffff]`, hours
/// padded to two digits (three for 100-838), fraction without trailing zeros.
fn format_mysql_time(
    negative: bool,
    hours: u32,
    minutes: u8,
    seconds: u8,
    microseconds: u32,
) -> String {
    let mut text = format!(
        "{}{hours:02}:{minutes:02}:{seconds:02}",
        if negative { "-" } else { "" }
    );
    if microseconds != 0 {
        text.push_str(format!(".{microseconds:06}").trim_end_matches('0'));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use sqlx::{MySql, Type};

    /// JSON that the display decorates keeps its whole, compact text for
    /// json/csv/Python; a string stays exactly as stored.
    #[test]
    fn decorated_json_has_a_compact_machine_text() {
        let raw = r#"{"a": 1, "b": [1, 2, {"c": null}]}"#;
        assert_ne!(decorate_mysql_value(raw, "payload_json"), raw);
        assert_eq!(compact_json(raw), r#"{"a":1,"b":[1,2,{"c":null}]}"#);
        // not JSON: untouched
        assert_eq!(compact_json("[not json"), "[not json");
    }

    #[rstest]
    #[case(true, &[0], "0000-00-00")]
    #[case(false, &[0], "0000-00-00 00:00:00")]
    #[case(true, &[4, 0xe8, 0x07, 5, 0], "2024-05-00")]
    #[case(true, &[4, 0xe8, 0x07, 0, 0], "2024-00-00")]
    #[case(true, &[4, 0xe8, 0x07, 2, 29], "2024-02-29")]
    #[case(false, &[4, 0xe8, 0x07, 5, 6], "2024-05-06 00:00:00")]
    #[case(false, &[7, 0xe8, 0x07, 5, 6, 7, 8, 9], "2024-05-06 07:08:09")]
    #[case(false, &[11, 0xe8, 0x07, 5, 0, 10, 11, 12, 0x20, 0xa1, 0x07, 0], "2024-05-00 10:11:12.5")]
    #[case(false, &[11, 0xe8, 0x07, 1, 2, 3, 4, 5, 0x40, 0xe2, 0x01, 0], "2024-01-02 03:04:05.123456")]
    #[case(false, &[11, 0xe8, 0x07, 5, 6, 7, 8, 9, 1, 0, 0, 0], "2024-05-06 07:08:09.000001")]
    #[case(false, b"2024-05-00 01:02:03.250", "2024-05-00 01:02:03.250")]
    #[case(true, b"0000-00-00", "0000-00-00")]
    fn dates_are_printed_from_the_raw_value(
        #[case] date_only: bool,
        #[case] bytes: &[u8],
        #[case] expected: &str,
    ) {
        assert_eq!(
            format_mysql_temporal(date_only, bytes).as_deref(),
            Some(expected)
        );
    }

    #[test]
    fn unknown_date_bytes_are_not_guessed() {
        assert_eq!(format_mysql_temporal(true, &[1, 2, 3]), None);
        assert_eq!(format_mysql_temporal(false, &[0xff; 9]), None);
    }

    #[rstest]
    #[case(false, 0, 0, 0, 0, "00:00:00")]
    #[case(false, 12, 5, 9, 0, "12:05:09")]
    #[case(false, 838, 59, 59, 0, "838:59:59")]
    #[case(true, 838, 59, 59, 0, "-838:59:59")]
    #[case(true, 1, 2, 3, 0, "-01:02:03")]
    #[case(false, 1, 2, 3, 500_000, "01:02:03.5")]
    #[case(false, 1, 2, 3, 123_456, "01:02:03.123456")]
    #[case(true, 0, 0, 0, 1, "-00:00:00.000001")]
    fn time_is_printed_like_mysql(
        #[case] negative: bool,
        #[case] hours: u32,
        #[case] minutes: u8,
        #[case] seconds: u8,
        #[case] micros: u32,
        #[case] expected: &str,
    ) {
        assert_eq!(
            format_mysql_time(negative, hours, minutes, seconds, micros),
            expected
        );
    }

    #[rstest]
    #[case(b"edge_sys".as_slice(), "edge_sys")]
    #[case("café 🦀".as_bytes(), "café 🦀")]
    #[case(b"select 1\n\tfrom t\r\n".as_slice(), "select 1\n\tfrom t\r\n")]
    #[case(b"2024-01-02 03:04:05".as_slice(), "2024-01-02 03:04:05")]
    #[case(b"".as_slice(), "")]
    #[case([0xff, 0xfe].as_slice(), "\\xfffe")]
    #[case(b"abc\0\0".as_slice(), "\\x6162630000")]
    #[case(b"\x1b[31m".as_slice(), "\\x1b5b33316d")]
    #[case("\u{85}".as_bytes(), "\\xc285")]
    #[case(b"a\x7f".as_slice(), "\\x617f")]
    #[case(
        [0x55, 0x0e, 0x84, 0x00, 0xe2, 0x9b, 0x41, 0xd4, 0xa7, 0x16, 0x44, 0x66, 0x55, 0x44, 0x00, 0x00].as_slice(),
        "\\x550e8400e29b41d4a716446655440000"
    )]
    fn render_mysql_bytes_cases(#[case] input: &[u8], #[case] expected: &str) {
        assert_eq!(render_mysql_bytes(input), expected);
    }

    /// Canary: sqlx refuses a BINARY-flagged string-family column as `String` and accepts
    /// it as `Vec<u8>` (checked on the BINARY-flagged BLOB type info, the only one the
    /// public API can build). If an sqlx upgrade changes this, revisit `format_mysql_value`.
    #[test]
    fn sqlx_binary_flagged_blob_is_bytes_not_string() {
        let ti = <Vec<u8> as Type<MySql>>::type_info();
        assert!(!<String as Type<MySql>>::compatible(&ti));
        assert!(<Vec<u8> as Type<MySql>>::compatible(&ti));
    }

    /// `DatabaseError::SqlxError` used to render `SQLx error: <redacted text>`;
    /// the boxed `Driver` variant must keep that text byte for byte.
    #[test]
    fn driver_error_text_matches_the_old_sqlx_variant() {
        let error = db_err(sqlx::Error::Configuration(
            "bad url postgres://app:hunter2@db.internal/prod".into(),
        ));
        assert_eq!(
            error.to_string(),
            "SQLx error: error with configuration: bad url postgres://app:[REDACTED]@db.internal/prod"
        );
        assert!(std::error::Error::source(&error).is_some());
    }

    // Note: These tests require a running MySQL instance with test data
    // They will be skipped if MySQL is not available

    #[tokio::test]
    async fn test_mysql_client_creation_mock() {
        // Mock test without requiring actual MySQL connection
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::MySQL,
            host: Some("localhost".to_string()),
            port: Some(3306),
            username: Some("testuser".to_string()),
            password: Some("testpass".to_string()),
            database: Some("testdb".to_string()),
            ..Default::default()
        };

        // This test validates the connection info parsing without actual connection
        assert_eq!(connection_info.database_type, DatabaseType::MySQL);
        assert_eq!(connection_info.host.as_deref(), Some("localhost"));
        assert_eq!(connection_info.port, Some(3306));
        assert_eq!(connection_info.username.as_deref(), Some("testuser"));
        assert_eq!(connection_info.database.as_deref(), Some("testdb"));
    }

    #[tokio::test]
    async fn test_mysql_metadata_provider_builtin_functions() {
        // This test can run without MySQL connection as it tests the built-in functions list
        let builtin_functions = vec![
            "COUNT",
            "SUM",
            "AVG",
            "MAX",
            "MIN",
            "CONCAT",
            "NOW",
            "DATE",
            "JSON_EXTRACT",
        ];

        // Simulate what the provider would return for built-in functions
        for func in builtin_functions {
            assert!(!func.is_empty());
            assert!(func.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        }
    }

    // ---- live server (MYSQL_URL) ------------------------------------------
    //
    // `MYSQL_URL=mysql://root@127.0.0.1:3306/test cargo test -p
    // dbcrust-driver-mysql`; skipped when unset. The tests create and drop
    // their own `dbcrust_live_*` tables.

    async fn live_client() -> Option<MySqlClient> {
        let url = std::env::var("MYSQL_URL").ok()?;
        let info = ConnectionInfo::parse_url(&url).expect("MYSQL_URL parses");
        Some(MySqlClient::new(info).await.expect("MYSQL_URL connects"))
    }

    /// Values of the first column of `sql`, `None` for SQL NULL.
    async fn live_column(client: &MySqlClient, sql: &str) -> Vec<Option<String>> {
        client
            .execute_query_structured(sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .rows
            .into_iter()
            .map(|mut row| row.remove(0))
            .collect()
    }

    fn some(values: &[&str]) -> Vec<Option<String>> {
        values.iter().map(|v| Some(v.to_string())).collect()
    }

    #[test]
    fn only_a_select_carries_the_server_time_limit() {
        for (sql, expected) in [
            ("SELECT 1", true),
            ("  -- c\n with x as (select 1) select * from x", true),
            ("INSERT INTO t VALUES (1)", false),
            ("BEGIN", false),
            ("SHOW TABLES", false),
            ("", false),
        ] {
            assert_eq!(is_server_limited_statement(sql), expected, "{sql}");
        }
    }

    async fn live_scalar(client: &MySqlClient, sql: &str) -> String {
        client
            .execute_query(sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))[1][0]
            .clone()
    }

    /// One session is one connection: a transaction spans statements
    /// (`BEGIN` goes through the text protocol, the prepared one refuses it),
    /// and temporary tables, `@variables` and `LAST_INSERT_ID()` stay.
    #[tokio::test]
    async fn live_a_transaction_and_session_state_span_statements() {
        let Some(client) = live_client().await else {
            eprintln!("skipping: MYSQL_URL is not set");
            return;
        };
        for sql in [
            "DROP TABLE IF EXISTS v1b_tx",
            "CREATE TABLE v1b_tx (id INT AUTO_INCREMENT PRIMARY KEY, v INT) ENGINE=InnoDB",
        ] {
            client.execute_query(sql).await.unwrap();
        }

        client.execute_query("BEGIN").await.unwrap();
        client
            .execute_query("INSERT INTO v1b_tx (v) VALUES (1)")
            .await
            .unwrap();
        assert_eq!(
            live_scalar(&client, "SELECT count(*) FROM v1b_tx").await,
            "1"
        );
        // metadata while the transaction is open neither waits nor fails
        let tables = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.get_metadata_provider().get_tables(None),
        )
        .await
        .expect("metadata must not wait on the transaction")
        .unwrap();
        assert!(tables.iter().any(|t| t == "v1b_tx"), "{tables:?}");
        client.execute_query("ROLLBACK").await.unwrap();
        assert_eq!(
            live_scalar(&client, "SELECT count(*) FROM v1b_tx").await,
            "0"
        );

        client.execute_query("START TRANSACTION").await.unwrap();
        client
            .execute_query("INSERT INTO v1b_tx (v) VALUES (2)")
            .await
            .unwrap();
        client.execute_query("COMMIT").await.unwrap();
        assert_eq!(
            live_scalar(&client, "SELECT count(*) FROM v1b_tx").await,
            "1"
        );

        client.execute_query("SET @v1b_var = 41").await.unwrap();
        assert_eq!(live_scalar(&client, "SELECT @v1b_var + 1").await, "42");
        client
            .execute_query("CREATE TEMPORARY TABLE v1b_tmp (a INT)")
            .await
            .unwrap();
        client
            .execute_query("INSERT INTO v1b_tmp VALUES (7)")
            .await
            .unwrap();
        assert_eq!(live_scalar(&client, "SELECT a FROM v1b_tmp").await, "7");
        client
            .execute_query("INSERT INTO v1b_tx (v) VALUES (3)")
            .await
            .unwrap();
        // ids 1 and 2 were taken by the rolled-back and committed rows
        assert_eq!(live_scalar(&client, "SELECT LAST_INSERT_ID()").await, "3");

        client
            .execute_query("DROP TEMPORARY TABLE v1b_tmp")
            .await
            .unwrap();
        client.execute_query("DROP TABLE v1b_tx").await.unwrap();
    }

    /// A SELECT past `--timeout` inside a transaction is stopped by the server
    /// (a timeout error), the session answers the next statement at once and
    /// the transaction is still open.
    #[tokio::test]
    async fn live_a_timeout_inside_a_transaction_keeps_the_session() {
        let Some(client) = live_client().await else {
            eprintln!("skipping: MYSQL_URL is not set");
            return;
        };
        client
            .execute_query("DROP TABLE IF EXISTS v1b_to")
            .await
            .unwrap();
        client
            .execute_query("CREATE TABLE v1b_to (id INT) ENGINE=InnoDB")
            .await
            .unwrap();
        client.execute_query("BEGIN").await.unwrap();
        client
            .execute_query("INSERT INTO v1b_to VALUES (1)")
            .await
            .unwrap();

        dbcrust_core::database::set_query_timeout_seconds(1);
        let started = std::time::Instant::now();
        let slow = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            client.execute_query("SELECT SLEEP(8) FROM v1b_to"),
        )
        .await;
        dbcrust_core::database::set_query_timeout_seconds(30);
        // SLEEP() reports an interrupted sleep as 1, not an error, on MySQL: the
        // server stopped it at its limit well before 8 s either way
        assert!(
            started.elapsed() < std::time::Duration::from_secs(6),
            "{:?}",
            started.elapsed()
        );
        if let Ok(Err(error)) = &slow {
            assert!(matches!(error, DatabaseError::Timeout(_)), "{error:?}");
        }

        assert_eq!(
            live_scalar(&client, "SELECT count(*) FROM v1b_to").await,
            "1"
        );
        client.execute_query("ROLLBACK").await.unwrap();
        assert_eq!(
            live_scalar(&client, "SELECT count(*) FROM v1b_to").await,
            "0"
        );
        client.execute_query("DROP TABLE v1b_to").await.unwrap();
    }

    /// A write cancelled by the client's own limit (no server limit covers it)
    /// is killed on the server and the session is usable straight away.
    #[tokio::test]
    async fn live_a_cancelled_statement_is_killed_and_the_session_continues() {
        let Some(client) = live_client().await else {
            eprintln!("skipping: MYSQL_URL is not set");
            return;
        };
        let started = std::time::Instant::now();
        // not a SELECT: the server's limit does not cover it, the future is dropped
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.execute_query("DO SLEEP(30)"),
        )
        .await;
        assert!(cancelled.is_err(), "the statement was still running");
        assert_eq!(live_scalar(&client, "SELECT 5").await, "5");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn live_zero_and_partial_dates_print_the_way_mysql_prints_them() {
        let Some(client) = live_client().await else {
            eprintln!("skipping: MYSQL_URL is not set");
            return;
        };
        // Zero and partial dates can only be stored with the zero-date modes
        // off, in a session of their own.
        let setup = [
            "DROP TABLE IF EXISTS dbcrust_live_dates",
            "CREATE TABLE dbcrust_live_dates (id INT, d DATE, dt DATETIME, dt6 DATETIME(6), \
             ts TIMESTAMP NULL, ts6 TIMESTAMP(6) NULL)",
        ];
        let pool = client.pool.clone();
        for statement in setup {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let mut connection = pool.acquire().await.unwrap();
        sqlx::query("SET SESSION sql_mode = ''")
            .execute(&mut *connection)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO dbcrust_live_dates VALUES \
             (1, '2024-00-00', '2024-05-00 00:00:00', '2024-05-00 10:11:12.5', '2024-01-02 03:04:05', '2024-01-02 03:04:05.123456'), \
             (2, '2024-05-00', '0000-00-00 00:00:00', '0000-00-00 00:00:00.000000', '0000-00-00 00:00:00', '0000-00-00 00:00:00.000000'), \
             (3, '0000-00-00', '2024-05-06 07:08:09', '2024-05-06 07:08:09.000001', NULL, NULL), \
             (4, '2024-02-29', NULL, NULL, NULL, NULL)",
        )
        .execute(&mut *connection)
        .await
        .unwrap();
        drop(connection);

        let d = live_column(&client, "SELECT d FROM dbcrust_live_dates ORDER BY id").await;
        assert_eq!(
            d,
            vec![
                Some("2024-00-00".into()),
                Some("2024-05-00".into()),
                Some("0000-00-00".into()),
                Some("2024-02-29".into())
            ]
        );
        let dt = live_column(&client, "SELECT dt FROM dbcrust_live_dates ORDER BY id").await;
        assert_eq!(
            dt,
            vec![
                Some("2024-05-00 00:00:00".into()),
                Some("0000-00-00 00:00:00".into()),
                Some("2024-05-06 07:08:09".into()),
                None
            ]
        );
        let dt6 = live_column(&client, "SELECT dt6 FROM dbcrust_live_dates ORDER BY id").await;
        assert_eq!(
            dt6,
            vec![
                Some("2024-05-00 10:11:12.5".into()),
                Some("0000-00-00 00:00:00".into()),
                Some("2024-05-06 07:08:09.000001".into()),
                None
            ]
        );
        let ts = live_column(&client, "SELECT ts FROM dbcrust_live_dates ORDER BY id").await;
        assert_eq!(
            ts,
            vec![
                Some("2024-01-02 03:04:05".into()),
                Some("0000-00-00 00:00:00".into()),
                None,
                None
            ]
        );
        let ts6 = live_column(&client, "SELECT ts6 FROM dbcrust_live_dates ORDER BY id").await;
        assert_eq!(
            ts6,
            vec![
                Some("2024-01-02 03:04:05.123456".into()),
                Some("0000-00-00 00:00:00".into()),
                None,
                None
            ]
        );

        // One partial date in a wide row must not fail the whole query.
        let all = client
            .execute_query_structured("SELECT * FROM dbcrust_live_dates ORDER BY id")
            .await
            .expect("a partial date does not fail the query");
        assert_eq!(all.rows.len(), 4);

        sqlx::query("DROP TABLE dbcrust_live_dates")
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn live_time_covers_the_whole_mysql_range() {
        let Some(client) = live_client().await else {
            return;
        };
        assert_eq!(
            live_column(
                &client,
                "SELECT CAST('838:59:59' AS TIME) UNION ALL SELECT CAST('-838:59:59' AS TIME) \
                 UNION ALL SELECT CAST('01:02:03.5' AS TIME(1)) UNION ALL SELECT CAST('12:00:00' AS TIME)"
            )
            .await,
            some(&["838:59:59", "-838:59:59", "01:02:03.5", "12:00:00"])
        );
    }

    /// A fake server error with a MySQL error number.
    #[derive(Debug)]
    struct ServerError(&'static str);

    impl std::fmt::Display for ServerError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Query execution was interrupted")
        }
    }

    impl std::error::Error for ServerError {}

    impl sqlx::error::DatabaseError for ServerError {
        fn message(&self) -> &str {
            "Query execution was interrupted, maximum statement execution time exceeded"
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(self.0.into())
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    /// The server stopping a statement at its own limit (3024, MariaDB 1969)
    /// is a timeout (exit 124); other server errors are not.
    #[rstest]
    #[case::mysql("3024", true)]
    #[case::mariadb("1969", true)]
    #[case::syntax("1064", false)]
    fn the_servers_time_limit_is_a_timeout(#[case] code: &'static str, #[case] timeout: bool) {
        let error = statement_err(sqlx::Error::Database(Box::new(ServerError(code))));
        assert_eq!(
            matches!(error, DatabaseError::Timeout(_)),
            timeout,
            "{error:?}"
        );
    }
}
