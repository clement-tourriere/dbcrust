//! SQLite implementation of the database abstraction layer
use async_trait::async_trait;
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, DatabaseType, DisplayRows, MetadataProvider,
    ServerInfo, StructuredQueryResult, connection_read_only, connection_timeout_secs,
    is_hardened_connection, quote_sql_ident,
};
use dbcrust_core::model::{ColumnInfo, ForeignKeyInfo, IndexInfo, ReferencedByInfo, TableDetails};
use dbcrust_core::password_sanitizer::redact_url;
use dbcrust_core::performance_analyzer::PerformanceAnalyzer;
use dbcrust_core::regex_operators::{RegexTarget, translate_regex_operators};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions, SqliteRow};
use sqlx::{Column, Row};
use std::str::FromStr;
use tracing::debug;

/// SQLite's sqlx errors as a [`DatabaseError`] (`SQLx error: …`, secrets redacted).
fn db_err(error: sqlx::Error) -> DatabaseError {
    DatabaseError::driver(DatabaseType::SQLite, error)
}

/// The pool settings: **one connection**, the session. Everything a user
/// sends in a session (an open transaction, `PRAGMA`s, `ATTACH`, temporary
/// tables, `last_insert_rowid()`) lives on a SQLite connection, so every
/// statement — and every metadata query, which then sees the session's own
/// uncommitted state — runs on that one connection; a second one would not
/// share the transaction and would wait on its locks. Callers queue on the
/// pool. That connection is never retired (sqlx closes an idle one past
/// `idle_timeout` and one older than `max_lifetime`: the session state, an
/// open transaction, and an in-memory database would be gone without a word).
fn pool_options() -> SqlitePoolOptions {
    SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        // a statement may legitimately run for minutes; a metadata query
        // queued behind it waits rather than failing
        .acquire_timeout(std::time::Duration::from_secs(3600))
        .idle_timeout(None)
        .max_lifetime(None)
}

/// The note added to a timeout when the session had an open transaction:
/// SQLite rolls back the whole transaction when an interrupted statement was
/// a write inside it.
const TRANSACTION_NOTE: &str = "; the open transaction may have been rolled back by SQLite \
(check with a new BEGIN or by reading the data back before relying on a COMMIT)";

/// Why the progress handler stopped a statement (so the error can say so).
const STOP_NONE: u8 = 0;
const STOP_TIMEOUT: u8 = 1;
const STOP_CTRL_C: u8 = 2;
const STOP_ABANDONED: u8 = 3;

/// What the user is told when SQLite rolled the open transaction back under an
/// interrupted statement (an interrupted write rolls back the whole
/// transaction, and the session then goes on in autocommit).
pub(crate) const LOST_TRANSACTION: &str = "the open transaction was rolled back (SQLite rolls the whole transaction back when a write inside it is interrupted), so the statement was not run: it would have been committed on its own. Start again with BEGIN";

/// When the statement being timed started, shared with the progress handler
/// of every connection. Zero means "no statement is being timed". The same
/// handler watches the caller's interrupt flag (Ctrl-C) and `abort`: a
/// statement whose future was dropped (the app's own backstop) keeps running
/// on the connection's worker thread, so the guard sets `abort` and the
/// handler stops that statement at its next tick, with or without a time
/// limit. The pool's release hook clears `abort` once the abandoned statement
/// ended (it queues behind it on the worker) and before anyone else can take
/// the connection.
#[derive(Clone)]
struct StatementClock {
    epoch: std::time::Instant,
    started: std::sync::Arc<std::sync::atomic::AtomicU64>,
    abort: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The interrupt flag of the thread that armed the statement (the
    /// handler runs on the connection's worker thread, which has its own)
    interrupt:
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>>>,
    /// Why the handler stopped the statement, until someone reads it
    stopped: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// A statement was interrupted: when the connection is released, look at
    /// whether the open transaction survived
    check_transaction: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl StatementClock {
    fn new() -> Self {
        Self {
            epoch: std::time::Instant::now(),
            started: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            abort: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            interrupt: std::sync::Arc::new(std::sync::Mutex::new(None)),
            stopped: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(STOP_NONE)),
            check_transaction: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn now_ms(&self) -> u64 {
        // +1: zero is the "not armed" value
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX - 1) + 1
    }

    /// Start timing a statement; the clock stops when the guard is dropped.
    /// A guard dropped without [`ArmedClock::finish`] means the statement's
    /// future was cancelled: the statement is interrupted and the connection
    /// is cleared of the interrupt once the statement is gone.
    fn arm(&self) -> ArmedClock<'_> {
        self.stopped
            .store(STOP_NONE, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut slot) = self.interrupt.lock() {
            *slot = Some(dbcrust_core::database::interrupt_flag());
        }
        self.started
            .store(self.now_ms(), std::sync::atomic::Ordering::Relaxed);
        ArmedClock {
            clock: self,
            finished: false,
        }
    }

    /// Milliseconds since the armed start, `None` when nothing is timed.
    fn elapsed_ms(&self) -> Option<u64> {
        match self.started.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            start => Some(self.now_ms().saturating_sub(start)),
        }
    }

    fn stop(&self, why: u8) -> bool {
        self.stopped
            .store(why, std::sync::atomic::Ordering::Relaxed);
        self.check_transaction
            .store(true, std::sync::atomic::Ordering::Relaxed);
        false
    }

    /// Should the running statement stop now? (`false` keeps it running: the
    /// progress handler's convention.)
    fn keep_running(&self, limit_ms: Option<u64>) -> bool {
        if self.abort.load(std::sync::atomic::Ordering::Relaxed) {
            return self.stop(STOP_ABANDONED);
        }
        let Some(elapsed) = self.elapsed_ms() else {
            return true;
        };
        let interrupted = self.interrupt.lock().ok().is_some_and(|slot| {
            slot.as_ref()
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        });
        if interrupted {
            return self.stop(STOP_CTRL_C);
        }
        if limit_ms.is_some_and(|limit| elapsed >= limit) {
            return self.stop(STOP_TIMEOUT);
        }
        true
    }

    /// Why the last statement was stopped, once.
    fn take_stop(&self) -> u8 {
        self.stopped
            .swap(STOP_NONE, std::sync::atomic::Ordering::Relaxed)
    }
}

struct ArmedClock<'a> {
    clock: &'a StatementClock,
    finished: bool,
}

impl ArmedClock<'_> {
    /// The statement ended (with rows or an error): nothing to interrupt.
    fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for ArmedClock<'_> {
    fn drop(&mut self) {
        self.clock
            .started
            .store(0, std::sync::atomic::Ordering::Relaxed);
        if self.finished {
            return;
        }
        // Cancelled mid-statement. The statement is still running on the
        // connection's worker thread: tell it to stop. The connection returns
        // to the pool only after the worker finished the statement, and the
        // pool's release hook clears the flag and looks at the transaction.
        self.clock
            .abort
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.clock
            .check_transaction
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The statement deadline in milliseconds: the broker's per-connection limit,
/// else the process-wide query timeout; `None` means no deadline.
fn statement_limit_ms(broker_limit_ms: Option<u64>) -> Option<u64> {
    broker_limit_ms.or_else(|| {
        dbcrust_core::database::query_timeout()
            .map(|limit| u64::try_from(limit.as_millis()).unwrap_or(u64::MAX))
    })
}

/// SQLITE_INTERRUPT (code 9): what a statement stopped by the progress
/// handler (or `sqlite3_interrupt`) fails with.
fn is_interrupt(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(db) if db.code().as_deref() == Some("9")
    )
}

/// A statement error: an interrupt is the query timeout firing or Ctrl-C (the
/// progress handler says which), anything else is the engine's own error.
fn statement_err(error: sqlx::Error, broker_limit_ms: Option<u64>, why: u8) -> DatabaseError {
    if is_interrupt(&error) {
        if why == STOP_CTRL_C {
            return DatabaseError::QueryError("Query cancelled".to_string());
        }
        let secs = statement_limit_ms(broker_limit_ms).map_or(0, |ms| ms.div_ceil(1000));
        return DatabaseError::Timeout(format!(
            "query timed out after {secs}s and was interrupted"
        ));
    }
    db_err(error)
}

/// SQLite metadata provider implementation
pub struct SqliteMetadataProvider {
    pool: SqlitePool,
}

impl SqliteMetadataProvider {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Foreign keys of other tables in `schema` that point at `table`.
    /// Best effort: an error yields an empty list.
    async fn referenced_by(&self, schema: &str, table: &str) -> Vec<ReferencedByInfo> {
        let schema_q = quote_sql_ident(schema);
        let query = format!(
            "SELECT m.name AS source, p.\"from\" AS from_col, p.\"to\" AS to_col \
             FROM {schema_q}.sqlite_master m \
             JOIN pragma_foreign_key_list(m.name, ?) p \
             WHERE m.type = 'table' AND p.\"table\" = ? \
             ORDER BY m.name, p.id, p.seq"
        );
        let rows = match sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
            .bind(schema)
            .bind(table)
            .fetch_all(&self.pool)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                debug!("[SqliteMetadataProvider::referenced_by] {e}");
                return Vec::new();
            }
        };
        rows.into_iter()
            .map(|row| {
                let source: String = row.get("source");
                let from_col: String = row.get("from_col");
                let to_col: Option<String> = row.try_get("to_col").unwrap_or(None);
                let to_col = to_col.unwrap_or_default();
                ReferencedByInfo {
                    schema: schema.to_string(),
                    constraint_name: format!("fk_{source}_{from_col}"),
                    definition: format!("FOREIGN KEY ({from_col}) REFERENCES {table}({to_col})"),
                    table: source,
                }
            })
            .collect()
    }
}

#[async_trait]
impl MetadataProvider for SqliteMetadataProvider {
    async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
        debug!("[SqliteMetadataProvider::get_schemas] Starting query");

        // SQLite doesn't have traditional schemas like PostgreSQL, but it supports attached databases
        // We'll list the main database and any attached databases
        let rows = sqlx::query(
            r#"
            PRAGMA database_list
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let schemas: Vec<String> = rows
            .iter()
            .map(|row| row.get::<String, _>("name"))
            .collect();

        debug!(
            "[SqliteMetadataProvider::get_schemas] Found {} schemas",
            schemas.len()
        );
        Ok(schemas)
    }

    async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        debug!(
            "[SqliteMetadataProvider::get_tables] Starting query for schema: {:?}",
            schema
        );

        let schema_name = quote_sql_ident(schema.unwrap_or("main"));

        // Query sqlite_master for tables and views
        let query = format!(
            r#"
            SELECT name as table_name
            FROM {schema_name}.sqlite_master
            WHERE type IN ('table', 'view')
              AND name NOT LIKE 'sqlite_%'
            ORDER BY name
            "#
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let tables: Vec<String> = rows
            .iter()
            .map(|row| row.get::<String, _>("table_name"))
            .collect();

        debug!(
            "[SqliteMetadataProvider::get_tables] Found {} tables",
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
            "[SqliteMetadataProvider::get_columns] Starting query for table: '{}', schema: {:?}",
            table, schema
        );

        let schema_name = quote_sql_ident(schema.unwrap_or("main"));
        let table = quote_sql_ident(table);

        // Use PRAGMA table_info to get column information
        let query = format!("PRAGMA {schema_name}.table_info({table})");

        let rows = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let columns: Vec<String> = rows
            .iter()
            .map(|row| row.get::<String, _>("name"))
            .collect();

        debug!(
            "[SqliteMetadataProvider::get_columns] Found {} columns",
            columns.len()
        );
        Ok(columns)
    }

    async fn get_functions(&self, _schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        debug!("[SqliteMetadataProvider::get_functions] Starting query");

        // SQLite has built-in functions but no user-defined function discovery like PostgreSQL
        // Return a list of common SQLite built-in functions
        let functions = vec![
            "abs".to_string(),
            "avg".to_string(),
            "coalesce".to_string(),
            "count".to_string(),
            "date".to_string(),
            "datetime".to_string(),
            "group_concat".to_string(),
            "ifnull".to_string(),
            "instr".to_string(),
            "json_extract".to_string(),
            "json_valid".to_string(),
            "length".to_string(),
            "lower".to_string(),
            "ltrim".to_string(),
            "max".to_string(),
            "min".to_string(),
            "nullif".to_string(),
            "printf".to_string(),
            "random".to_string(),
            "replace".to_string(),
            "round".to_string(),
            "rtrim".to_string(),
            "strftime".to_string(),
            "substr".to_string(),
            "sum".to_string(),
            "time".to_string(),
            "trim".to_string(),
            "typeof".to_string(),
            "upper".to_string(),
        ];

        debug!(
            "[SqliteMetadataProvider::get_functions] Found {} functions",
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
            "[SqliteMetadataProvider::get_table_details] Getting details for table: {}",
            table
        );

        let schema_name = schema.unwrap_or("main");
        // Quoted copies for identifier positions in the queries below —
        // unquoted interpolation broke on names with quotes/spaces
        let schema_q = quote_sql_ident(schema_name);
        let table_q = quote_sql_ident(table);

        // First check if the table exists
        let table_exists_query = format!(
            "SELECT name FROM {schema_q}.sqlite_master WHERE type IN ('table', 'view') AND name=?"
        );
        let table_exists = sqlx::query(sqlx::AssertSqlSafe(table_exists_query.as_str()))
            .bind(table)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;

        if table_exists.is_none() {
            return Err(DatabaseError::QueryError(format!(
                "Table '{table}' does not exist"
            )));
        }

        // Get basic table info using PRAGMA table_info
        let query = format!("PRAGMA {schema_q}.table_info({table_q})");
        let rows = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let mut columns = Vec::new();
        // (position in the primary key, column name) — `pk` is 0 for
        // columns outside the key
        let mut primary_key: Vec<(i64, String)> = Vec::new();
        for row in rows {
            let pk_position = row.try_get::<i64, _>("pk").unwrap_or(0);
            if pk_position > 0 {
                primary_key.push((pk_position, row.get::<String, _>("name")));
            }
            let column = ColumnInfo {
                name: row.get::<String, _>("name"),
                data_type: row.get::<String, _>("type"),
                nullable: row.get::<i32, _>("notnull") == 0,
                default_value: row
                    .try_get::<Option<String>, _>("dflt_value")
                    .unwrap_or(None),
                collation: String::new(), // SQLite doesn't expose collation info easily
                enum_values: None,        // SQLite doesn't have native enum support
            };
            columns.push(column);
        }

        // Get index information
        let index_query = format!("PRAGMA {schema_q}.index_list({table_q})");
        let index_rows = sqlx::query(sqlx::AssertSqlSafe(index_query.as_str()))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        primary_key.sort();
        let primary_key: Vec<String> = primary_key.into_iter().map(|(_, name)| name).collect();
        // A single INTEGER PRIMARY KEY is an alias of the rowid: never NULL
        // (PRAGMA reports notnull = 0 for it), and it has no index of its own
        if let [only] = primary_key.as_slice()
            && let Some(column) = columns.iter_mut().find(|c| &c.name == only)
            && column.data_type.eq_ignore_ascii_case("integer")
        {
            column.nullable = false;
        }

        let mut indexes = Vec::new();
        let mut primary_key_indexed = false;
        for index_row in index_rows {
            let index_name: String = index_row.get("name");
            let is_unique: bool = index_row.get("unique");
            // origin: "pk" (primary key), "u" (UNIQUE constraint), "c" (CREATE INDEX)
            let origin = index_row.try_get::<String, _>("origin").unwrap_or_default();
            let is_primary = origin == "pk";
            primary_key_indexed |= is_primary;

            // Get index details
            let index_name_q = quote_sql_ident(&index_name);
            let detail_query = format!("PRAGMA {schema_q}.index_info({index_name_q})");
            let detail_rows = sqlx::query(sqlx::AssertSqlSafe(detail_query.as_str()))
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;

            let mut columns_in_index = Vec::new();
            for detail_row in detail_rows {
                // NULL for an expression
                columns_in_index.push(
                    detail_row
                        .try_get::<Option<String>, _>("name")
                        .unwrap_or(None),
                );
            }
            let partial = index_row.try_get::<bool, _>("partial").unwrap_or(false);
            let stored_sql: Option<String> = if origin == "c" {
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT sql FROM {schema_q}.sqlite_master WHERE type = 'index' AND name = ?"
                )))
                .bind(&index_name)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?
                .flatten()
            } else {
                None
            };

            let index_info = IndexInfo {
                name: index_name.clone(),
                definition: dbcrust_core::ddl::sqlite_index_definition(
                    &columns_in_index,
                    partial,
                    stored_sql.as_deref(),
                ),
                index_type: "btree".to_string(), // SQLite primarily uses B-tree indexes
                is_primary,
                is_unique,
                predicate: None, // part of `definition` for a partial index
                constraint_def: None,
            };
            indexes.push(index_info);
        }

        if !primary_key.is_empty() && !primary_key_indexed {
            indexes.insert(
                0,
                IndexInfo {
                    name: format!("{table}_pkey"),
                    definition: format!("({})", primary_key.join(", ")),
                    index_type: "rowid".to_string(),
                    is_primary: true,
                    is_unique: true,
                    predicate: None,
                    constraint_def: Some(format!("PRIMARY KEY ({})", primary_key.join(", "))),
                },
            );
        }

        // Get foreign key information
        let fk_query = format!("PRAGMA {schema_q}.foreign_key_list({table_q})");
        let fk_rows = sqlx::query(sqlx::AssertSqlSafe(fk_query.as_str()))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let mut foreign_keys = Vec::new();
        for fk_row in fk_rows {
            let from_col: String = fk_row.get("from");
            let to_table: String = fk_row.get("table");
            let to_col: String = fk_row.get("to");

            let fk_info = ForeignKeyInfo {
                name: format!("fk_{table}_{from_col}"),
                definition: format!("FOREIGN KEY ({from_col}) REFERENCES {to_table}({to_col})"),
            };
            foreign_keys.push(fk_info);
        }

        let table_details = TableDetails {
            schema: schema_name.to_string(),
            name: table.to_string(),
            full_name: format!("{schema_name}.{table}"),
            columns,
            indexes,
            check_constraints: Vec::new(), // SQLite check constraints are harder to query
            foreign_keys,
            referenced_by: self.referenced_by(schema_name, table).await,
            nested_field_details: std::collections::HashMap::new(),
        };

        debug!("[SqliteMetadataProvider::get_table_details] Table details retrieved successfully");
        Ok(table_details)
    }

    fn supports_explain(&self) -> bool {
        true // SQLite supports EXPLAIN QUERY PLAN
    }

    fn default_schema(&self) -> Option<String> {
        Some("main".to_string())
    }
}

/// Wait for the connection's handle (queued behind a statement abandoned by a
/// cancelled caller), then clear the abort flag that was stopping it: also
/// when the handle cannot be had.
async fn clear_abort_after_lock<H, E>(
    lock: impl std::future::Future<Output = Result<H, E>>,
    abort: &std::sync::atomic::AtomicBool,
) -> Result<H, E> {
    let handle = lock.await;
    abort.store(false, std::sync::atomic::Ordering::Relaxed);
    handle
}

/// SQLite database client implementation
pub struct SqliteClient {
    pool: SqlitePool,
    connection_info: ConnectionInfo,
    current_database: String,
    metadata_provider: SqliteMetadataProvider,
    /// Start of the statement being timed (see `StatementClock`)
    clock: StatementClock,
    /// A `BEGIN`/`SAVEPOINT` was sent and no `COMMIT`/`ROLLBACK` since: only
    /// used to word the timeout error
    in_transaction: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// An interrupted write rolled the open transaction back: the next user
    /// statement is refused once
    lost_transaction: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SqliteClient {
    pub async fn new(connection_info: ConnectionInfo) -> Result<Self, DatabaseError> {
        let read_only = connection_read_only(&connection_info.options);
        Self::open(connection_info, read_only).await
    }

    /// [`Self::new`] with the read-only decision made by the caller.
    async fn open(
        connection_info: ConnectionInfo,
        mut read_only: bool,
    ) -> Result<Self, DatabaseError> {
        debug!("[SqliteClient::new] Creating SQLite client");

        // SQLite's own `?mode=`: `ro` opens the file read-only, `rw` is what
        // we do anyway; `rwc`, `memory` and anything else would silently do
        // something else than asked, so they are refused
        if let Some(mode) = connection_info.options.get("mode") {
            match mode.to_ascii_lowercase().as_str() {
                "ro" => read_only = true,
                "rw" => {}
                other => {
                    return Err(DatabaseError::ConnectionError(format!(
                        "unsupported SQLite mode '{other}': use mode=ro (open read-only) or mode=rw"
                    )));
                }
            }
        }

        // Get the database file path
        let file_path = connection_info.file_path.as_ref().ok_or_else(|| {
            DatabaseError::ConnectionError(
                "No file path provided for SQLite connection".to_string(),
            )
        })?;

        // `sqlite://:memory:` / `sqlite:///:memory:` name SQLite's in-memory
        // database, not a file called ":memory:" in the working directory
        let in_memory = file_path == ":memory:";

        // Ensure the file path is properly formatted for SQLite URL
        let database_url = if in_memory {
            "sqlite::memory:".to_string()
        } else if file_path.starts_with("sqlite://") {
            file_path.clone()
        } else {
            // Resolve the path properly

            if file_path.starts_with('/') {
                // An absolute path is absolute: a missing file is an error
                // that names it, never a file of the same name below the
                // current directory
                format!("sqlite://{file_path}")
            } else {
                // Relative path or Windows path
                let current_dir = std::env::current_dir().map_err(|e| {
                    DatabaseError::ConnectionError(format!("Could not get current directory: {e}"))
                })?;
                let full_path = current_dir.join(file_path);
                format!("sqlite://{}", full_path.to_string_lossy())
            }
        };

        // A file that is not there is said so (sqlx only reports "unable to
        // open database file")
        if !in_memory && !file_path.starts_with("sqlite://") {
            let path = database_url
                .strip_prefix("sqlite://")
                .unwrap_or(&database_url);
            if !std::path::Path::new(path).exists() {
                return Err(DatabaseError::ConnectionError(format!(
                    "File not found: {path}"
                )));
            }
        }

        debug!(
            "[SqliteClient::new] Connecting to: {}",
            redact_url(&database_url)
        );

        // with_regexp registers a REGEXP function on every connection, which
        // powers the translated `~` / `~*` regex operators
        let mut connect_options = SqliteConnectOptions::from_str(&database_url)
            .map_err(|e| DatabaseError::ConnectionError(e.to_string()))?
            .with_regexp()
            // No cached prepared statements: sqlx keeps the column list it
            // saw when it prepared a text, so after `ALTER TABLE … ADD
            // COLUMN` the same `SELECT *` read past it and panicked its worker
            // thread, and a shadowing temp table or an ATTACH went unseen
            .statement_cache_capacity(0);

        // --read-only hardening at connect-options level: the pragma applies
        // to EVERY pooled connection (a post-connect PRAGMA would reach one)
        if read_only {
            connect_options = connect_options.pragma("query_only", "ON");
        }
        // The file itself is opened read-only too (SQLITE_OPEN_READONLY): the
        // engine refuses writes even if `query_only` were somehow cleared
        // (`PRAGMA query_only(0)` does that). Credential-broker connections
        // always; others when the file exists (a missing file is not created
        // read-only, and an in-memory database has no file)
        if read_only
            && (is_hardened_connection(&connection_info.options)
                || (!in_memory && connect_options.get_filename().exists()))
        {
            connect_options = connect_options.read_only(true);
        }

        // Configure connection pool with SQLite-specific optimizations
        let mut pool_options = pool_options();

        // Statement deadline: SQLite has no server-side timeout, so a
        // progress handler interrupts the statement once the time since it
        // was armed exceeds the limit. The limit is the broker's per-connection
        // one when it set one, else the process-wide query timeout
        // (`--timeout`, `query_timeout_seconds`), read at every tick so a
        // change applies to connections that are already open. The clock is
        // armed by `StatementClock::arm` just before a user statement runs (a
        // connection opened a moment ago must not inherit the start of an older
        // statement) and disarmed after it (metadata queries are never timed).
        let broker_limit_ms =
            connection_timeout_secs(&connection_info.options).map(|secs| secs.saturating_mul(1000));
        let clock = StatementClock::new();
        {
            let clock = clock.clone();
            pool_options = pool_options.after_connect(move |conn, _meta| {
                let clock = clock.clone();
                Box::pin(async move {
                    conn.lock_handle()
                        .await?
                        .set_progress_handler(1000, move || {
                            clock.keep_running(statement_limit_ms(broker_limit_ms))
                        });
                    Ok(())
                })
            });
        }

        // When the connection comes back from a statement (after it ended, and
        // before anyone else can take it): the abort aimed at that statement
        // is spent, and if the statement was interrupted while a transaction
        // was open, SQLite may have rolled the transaction back — then the
        // session is in autocommit and the next statement would commit on its
        // own.
        let in_transaction = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lost_transaction = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let clock = clock.clone();
            let in_transaction = in_transaction.clone();
            let lost_transaction = lost_transaction.clone();
            pool_options = pool_options.after_release(move |conn, _meta| {
                let clock = clock.clone();
                let in_transaction = in_transaction.clone();
                let lost_transaction = lost_transaction.clone();
                Box::pin(async move {
                    // The pool calls this as soon as the caller lets go of
                    // the connection, which for a cancelled future is while
                    // the abandoned statement may still be running on the
                    // worker. Taking the handle queues behind that statement,
                    // so `abort` stays set (and keeps stopping it) until it
                    // is really over; clearing it first let a statement that
                    // had no deadline run on for ever.
                    let abandoned = clock.abort.load(std::sync::atomic::Ordering::Relaxed);
                    let interrupted = clock
                        .check_transaction
                        .swap(false, std::sync::atomic::Ordering::Relaxed);
                    if abandoned || interrupted {
                        // cleared whether or not the handle comes: a
                        // connection whose worker is gone has no statement
                        // left to stop, and a flag left set would abort the
                        // next statement on a fresh connection
                        let mut handle =
                            clear_abort_after_lock(conn.lock_handle(), &clock.abort).await?;
                        if interrupted && in_transaction.load(std::sync::atomic::Ordering::Relaxed)
                        {
                            // SAFETY: the handle is the live connection, locked
                            let autocommit = unsafe {
                                libsqlite3_sys::sqlite3_get_autocommit(
                                    handle.as_raw_handle().as_ptr(),
                                )
                            };
                            if autocommit != 0 {
                                in_transaction.store(false, std::sync::atomic::Ordering::Relaxed);
                                lost_transaction.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                    Ok(true)
                })
            });
        }

        let pool = pool_options
            .connect_with(connect_options)
            .await
            .map_err(|e| DatabaseError::ConnectionError(e.to_string()))?;

        // Apply SQLite-specific optimizations — skipped in read-only mode,
        // where the journal-mode conversion (a write) would fail under
        // query_only
        if !read_only && !in_memory {
            Self::apply_sqlite_optimizations(&pool).await?;
        }

        let metadata_provider = SqliteMetadataProvider::new(pool.clone());

        // Extract database name from file path for display purposes
        let current_database = if in_memory {
            "memory".to_string()
        } else {
            std::path::Path::new(file_path)
                .file_stem()
                .and_then(|os_str| os_str.to_str())
                .unwrap_or("main")
                .to_string()
        };

        Ok(Self {
            pool,
            connection_info,
            current_database,
            metadata_provider,
            clock,
            in_transaction,
            lost_transaction,
        })
    }

    /// Apply SQLite-specific performance optimizations
    async fn apply_sqlite_optimizations(pool: &SqlitePool) -> Result<(), DatabaseError> {
        debug!("[SqliteClient] Applying SQLite optimizations");

        // The journal mode is the file's own: opening a database must not
        // convert it (WAL adds -wal/-shm files and cannot be undone on a
        // read-only medium), so it is never set here.
        // `synchronous = NORMAL` is safe against corruption only with a WAL
        // journal (a power cut may lose the last commits, never the file); in
        // a rollback-journal database it weakens durability, so it is set
        // only when the file already is in WAL mode
        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
        if journal_mode.eq_ignore_ascii_case("wal") {
            sqlx::query("PRAGMA synchronous = NORMAL")
                .execute(pool)
                .await
                .map_err(db_err)?;
        }

        // Enable foreign key constraints
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(pool)
            .await
            .map_err(db_err)?;

        // Use memory for temporary storage
        sqlx::query("PRAGMA temp_store = MEMORY")
            .execute(pool)
            .await
            .map_err(db_err)?;

        // Set memory map size for better I/O performance
        sqlx::query("PRAGMA mmap_size = 268435456") // 256MB
            .execute(pool)
            .await
            .map_err(db_err)?;

        // Set cache size (number of pages to keep in memory)
        sqlx::query("PRAGMA cache_size = 10000") // ~40MB with 4KB pages
            .execute(pool)
            .await
            .map_err(db_err)?;

        debug!("[SqliteClient] SQLite optimizations applied successfully");
        Ok(())
    }

    /// Format SQLite EXPLAIN QUERY PLAN output for better readability
    async fn format_explain_output(
        &self,
        raw_results: Vec<Vec<String>>,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[SqliteClient::format_explain_output] Formatting EXPLAIN QUERY PLAN output");

        if raw_results.is_empty() {
            return Ok(vec![vec!["No query plan available".to_string()]]);
        }

        let mut formatted_results = Vec::new();
        formatted_results.push(vec!["SQLite Query Plan".to_string()]);
        formatted_results.push(vec!["".to_string()]);

        // Skip header row if present
        let data_rows = if raw_results.len() > 1
            && raw_results[0].iter().any(|col| {
                col.to_lowercase().contains("id") || col.to_lowercase().contains("detail")
            }) {
            &raw_results[1..]
        } else {
            &raw_results[..]
        };

        if data_rows.is_empty() {
            formatted_results.push(vec!["No execution plan steps found".to_string()]);
            return Ok(formatted_results);
        }

        // Use performance analyzer to get metrics
        let performance_metrics = PerformanceAnalyzer::analyze_sqlite_plan(data_rows);

        // Add performance summary header
        let performance_summary =
            PerformanceAnalyzer::format_metrics_with_colors(&performance_metrics);
        for line in performance_summary {
            formatted_results.push(vec![line]);
        }

        formatted_results.push(vec!["".to_string()]);
        formatted_results.push(vec!["Detailed Plan Steps:".to_string()]);
        formatted_results.push(vec!["".to_string()]);

        // Parse and format each row with enhanced performance information
        for (step_num, row) in data_rows.iter().enumerate() {
            if row.len() >= 4 {
                let _id = &row[0];
                let parent = &row[1];
                let _notused = &row[2];
                let detail = &row[3];

                // Determine indentation based on parent relationships
                let indent = self.calculate_indent(parent, data_rows);
                let indent_str = "  ".repeat(indent);

                // Format the step with better structure
                formatted_results.push(vec![format!(
                    "{}Step {}: {}",
                    indent_str,
                    step_num + 1,
                    detail
                )]);

                // Add analysis of the operation with performance insights
                self.analyze_operation_detail(detail, &mut formatted_results, indent + 1);
            } else if row.len() == 1 {
                // Single column output (simplified format)
                formatted_results.push(vec![format!("  {}", row[0])]);
            }
        }

        // Add legacy summary information for backward compatibility
        formatted_results.push(vec!["".to_string()]);
        formatted_results.push(vec!["Query Plan Summary:".to_string()]);
        formatted_results.push(vec![format!("  Total Steps: {}", data_rows.len())]);

        // Count different operation types via the shared classifier
        let mut scan_count = 0;
        let mut index_count = 0;
        let mut join_count = 0;

        for row in data_rows {
            if row.len() >= 4 {
                let node = dbcrust_core::explain_plan::classify_sqlite_detail(&row[3]);
                match node.kind {
                    dbcrust_core::explain_plan::NodeKind::Scan
                        if node.severity >= dbcrust_core::explain_plan::Severity::Warning =>
                    {
                        scan_count += 1;
                    }
                    dbcrust_core::explain_plan::NodeKind::IndexScan => {
                        index_count += 1;
                    }
                    dbcrust_core::explain_plan::NodeKind::Join => {
                        join_count += 1;
                    }
                    _ => {}
                }
            }
        }

        if scan_count > 0 {
            formatted_results.push(vec![format!("  Table Scans: {}", scan_count)]);
        }
        if index_count > 0 {
            formatted_results.push(vec![format!("  Index Operations: {}", index_count)]);
        }
        if join_count > 0 {
            formatted_results.push(vec![format!("  Join Operations: {}", join_count)]);
        }

        Ok(formatted_results)
    }

    /// Calculate indentation level based on parent-child relationships
    fn calculate_indent(&self, parent: &str, all_rows: &[Vec<String>]) -> usize {
        // Simple indentation based on parent ID
        if parent == "0" || parent.is_empty() {
            0
        } else {
            // Find parent's indentation and add 1
            for row in all_rows {
                if row.len() >= 4 && row[0] == *parent {
                    return self.calculate_indent(&row[1], all_rows) + 1;
                }
            }
            1 // Default to 1 level if parent not found
        }
    }

    /// Analyze operation detail via the shared SQLite plan classifier
    fn analyze_operation_detail(
        &self,
        detail: &str,
        results: &mut Vec<Vec<String>>,
        indent: usize,
    ) {
        let indent_str = "  ".repeat(indent);
        let node = dbcrust_core::explain_plan::classify_sqlite_detail(detail);
        results.push(vec![format!("{}→ {}", indent_str, node.label())]);
        for warning in &node.warnings {
            results.push(vec![format!("{}⚠ {}", indent_str, warning)]);
        }
        for rec in &node.recommendations {
            results.push(vec![format!("{}→ {}", indent_str, rec)]);
        }
    }

    /// Shared row building for `execute_query`/`execute_query_structured`:
    /// a data cell is `None` exactly when the database value is SQL NULL.
    /// The columns `sql` would return, from the prepared statement alone (it
    /// is not run). Empty when it has none or the engine cannot say.
    async fn described_columns(&self, sql: &str) -> Vec<String> {
        use sqlx::{Executor, Statement};
        if !dbcrust_core::sql_buffer::statement_may_return_rows(sql) {
            return Vec::new();
        }
        match (&self.pool)
            .prepare(sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(sql)))
            .await
        {
            Ok(statement) => statement
                .columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect(),
            Err(error) => {
                debug!("[SqliteClient] describe failed, no columns for the empty result: {error}");
                Vec::new()
            }
        }
    }

    async fn execute_query_structured_impl(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        debug!("[SqliteClient::execute_query] Executing query");

        let sql = translate_regex_operators(sql, RegexTarget::Sqlite)?;
        let broker_limit_ms =
            connection_timeout_secs(&self.connection_info.options).map(|s| s.saturating_mul(1000));
        // The connection first (a cancelled statement ahead of this one has
        // ended and been looked at by the time it is released), then the
        // refusal, then the clock: waiting for the connection is not part of
        // this statement's time.
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(|e| DatabaseError::ConnectionError(e.to_string()))?;
        if self
            .lost_transaction
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return Err(DatabaseError::QueryError(LOST_TRANSACTION.to_string()));
        }
        let armed = self.clock.arm();
        let fetched = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .fetch_all(&mut *connection)
            .await;
        armed.finish();
        let stopped = self.clock.take_stop();
        drop(connection);
        let rows = match fetched {
            Ok(rows) => {
                if let Some(open) = dbcrust_core::sql_buffer::transaction_effect(&sql) {
                    self.in_transaction
                        .store(open, std::sync::atomic::Ordering::Relaxed);
                }
                rows
            }
            Err(error) => {
                return Err(match statement_err(error, broker_limit_ms, stopped) {
                    DatabaseError::Timeout(message)
                        if self
                            .in_transaction
                            .load(std::sync::atomic::Ordering::Relaxed) =>
                    {
                        DatabaseError::Timeout(format!("{message}{TRANSACTION_NOTE}"))
                    }
                    other => other,
                });
            }
        };

        if rows.is_empty() {
            // No row: the columns of a SELECT still exist, a statement without
            // a result set (DDL, INSERT) has none
            return Ok(StructuredQueryResult {
                columns: self.described_columns(&sql).await,
                rows: Vec::new(),
            });
        }

        // Get column names from the first row
        let first_row = &rows[0];
        let columns: Vec<String> = (0..first_row.len())
            .map(|i| first_row.column(i).name().to_string())
            .collect();

        // Convert rows to strings, keeping SQL NULL distinct from ""
        let mut structured_rows = Vec::with_capacity(rows.len());
        for row in rows {
            let mut structured_row = Vec::with_capacity(row.len());
            for i in 0..row.len() {
                if sqlite_value_is_null(&row, i) {
                    structured_row.push(None);
                } else {
                    structured_row.push(Some(format_sqlite_value(&row, i)?));
                }
            }
            structured_rows.push(structured_row);
        }

        debug!(
            "[SqliteClient::execute_query] Query completed with {} rows",
            structured_rows.len()
        );
        Ok(StructuredQueryResult {
            columns,
            rows: structured_rows,
        })
    }
}

#[async_trait]
impl DatabaseClient for SqliteClient {
    fn null_display(&self) -> &'static str {
        // SQL NULL has always rendered as "" in tables and CSV
        ""
    }

    async fn execute_query_display(&self, sql: &str) -> Result<DisplayRows, DatabaseError> {
        Ok(self
            .execute_query_structured_impl(sql)
            .await?
            .into_sql_display_keeping_columns(self.null_display()))
    }

    async fn execute_query_structured(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        self.execute_query_structured_impl(sql).await
    }

    async fn test_query(&self, sql: &str) -> Result<(), DatabaseError> {
        debug!("[SqliteClient::test_query] Testing query for validation");
        let sql = translate_regex_operators(sql, RegexTarget::Sqlite)?;
        // For SQLite, we can use EXPLAIN QUERY PLAN to validate query syntax without executing it
        let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");

        match sqlx::query(sqlx::AssertSqlSafe(explain_sql.as_str()))
            .fetch_all(&self.pool)
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(DatabaseError::QueryError(format!(
                "Query validation failed: {e}"
            ))),
        }
    }

    async fn explain_query(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[SqliteClient::explain_query] Executing EXPLAIN QUERY PLAN for query");

        let sql = translate_regex_operators(sql, RegexTarget::Sqlite)?;
        let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
        let raw_results = self.execute_query(&explain_sql).await?;

        // Format the output for better readability
        self.format_explain_output(raw_results).await
    }

    async fn explain_query_raw(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[SqliteClient::explain_query_raw] Executing raw EXPLAIN QUERY PLAN for query");

        let sql = translate_regex_operators(sql, RegexTarget::Sqlite)?;
        let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
        self.execute_query(&explain_sql).await
    }

    async fn list_databases(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!(
            "[SqliteClient::list_databases] Listing attached databases with enhanced information"
        );

        let query = "PRAGMA database_list";
        let rows = sqlx::query(query)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let mut results = Vec::new();

        // Add header row with enhanced information
        results.push(vec![
            "Seq".to_string(),
            "Name".to_string(),
            "File".to_string(),
            "Status".to_string(),
        ]);

        // Add data rows with enhanced information
        for row in rows {
            let seq = row.get::<i32, _>(0).to_string();
            let name = row.get::<String, _>(1);
            let file = row.get::<String, _>(2);

            // Determine status based on file path and name
            let status = if name == "main" {
                "Primary"
            } else if name == "temp" {
                "Temporary"
            } else if file.is_empty() || file.is_empty() {
                "In-Memory"
            } else {
                "Attached"
            };

            // Format file path for better display
            let formatted_file = if file.is_empty() || file.is_empty() {
                if name == "temp" {
                    "(temporary)".to_string()
                } else {
                    "(in-memory)".to_string()
                }
            } else {
                // Show relative path if it's in current directory, otherwise show full path
                if file.starts_with("./") || !file.contains('/') {
                    file
                } else {
                    // Show just the filename and parent directory for long paths
                    let path = std::path::Path::new(&file);
                    if let (Some(filename), Some(parent)) = (path.file_name(), path.parent()) {
                        if let (Some(filename_str), Some(parent_str)) =
                            (filename.to_str(), parent.to_str())
                        {
                            format!(
                                ".../{}/{}",
                                parent_str.split('/').next_back().unwrap_or(""),
                                filename_str
                            )
                        } else {
                            file
                        }
                    } else {
                        file
                    }
                }
            };

            results.push(vec![seq, name, formatted_file, status.to_string()]);
        }

        // Add summary information if there are multiple databases
        if results.len() > 2 {
            // More than header + main database
            results.push(vec![
                "".to_string(),
                "".to_string(),
                "".to_string(),
                "".to_string(),
            ]);
            results.push(vec![
                "".to_string(),
                "Summary:".to_string(),
                format!("{} database(s) attached", results.len() - 3),
                "".to_string(),
            ]);
        }

        debug!(
            "[SqliteClient::list_databases] Found {} databases",
            results.len() - 1
        );
        Ok(results)
    }

    async fn connect_to_database(&mut self, database: &str) -> Result<(), DatabaseError> {
        debug!(
            "[SqliteClient::connect_to_database] Connecting to database: {}",
            database
        );

        // A SQLite connection is one file. Naming the active database (its
        // file name without extension, or SQLite's own name `main`) is a
        // no-op; any other name used to rename the prompt and keep querying
        // the same file, so it is refused. Nothing is created or attached.
        if database == self.current_database || database == "main" {
            return Ok(());
        }
        Err(DatabaseError::FeatureNotSupported {
            database_type: DatabaseType::SQLite,
            feature: format!(
                "switching to '{database}': a SQLite connection is a single file ('{}'). \
                 Open the other file with `dbcrust <path>`, or switch with \\s <session>",
                self.current_database
            ),
        })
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
        debug!("[SqliteClient::close] Closing SQLite connection");
        self.pool.close().await;
        Ok(())
    }

    async fn get_server_info(&self) -> Result<ServerInfo, DatabaseError> {
        debug!("[SqliteClient::get_server_info] Fetching server version information");

        // Query SQLite version
        let version_query = "SELECT sqlite_version()";
        let version_row = sqlx::query(version_query)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to get SQLite version: {e}")))?;

        let version_string: String = version_row.get(0);
        debug!(
            "[SqliteClient::get_server_info] Raw version string: {}",
            version_string
        );

        // Create ServerInfo for SQLite
        let mut server_info = ServerInfo::sqlite(version_string);

        // Add any additional SQLite-specific information
        server_info.additional_info.insert(
            "database_file".to_string(),
            self.connection_info
                .file_path
                .clone()
                .unwrap_or_else(|| "memory".to_string()),
        );

        // Try to get additional SQLite-specific information (non-critical, don't fail if these queries fail)
        if let Ok(pragma_row) = sqlx::query("PRAGMA page_size").fetch_one(&self.pool).await {
            if let Ok(page_size) = pragma_row.try_get::<i32, _>(0) {
                server_info
                    .additional_info
                    .insert("page_size".to_string(), page_size.to_string());
            }
        }

        if let Ok(pragma_row) = sqlx::query("PRAGMA page_count").fetch_one(&self.pool).await {
            if let Ok(page_count) = pragma_row.try_get::<i32, _>(0) {
                server_info
                    .additional_info
                    .insert("page_count".to_string(), page_count.to_string());

                // Calculate database size in bytes
                if let Some(page_size_str) = server_info.additional_info.get("page_size") {
                    if let Ok(page_size) = page_size_str.parse::<i32>() {
                        let db_size_bytes = page_count * page_size;
                        let db_size_mb = (db_size_bytes as f64) / (1024.0 * 1024.0);
                        server_info
                            .additional_info
                            .insert("database_size_mb".to_string(), format!("{db_size_mb:.2}"));
                    }
                }
            }
        }

        if let Ok(pragma_row) = sqlx::query("PRAGMA journal_mode")
            .fetch_one(&self.pool)
            .await
        {
            if let Ok(journal_mode) = pragma_row.try_get::<String, _>(0) {
                server_info
                    .additional_info
                    .insert("journal_mode".to_string(), journal_mode);
            }
        }

        debug!("[SqliteClient::get_server_info] Server info retrieved successfully");
        Ok(server_info)
    }
}

/// Whether the raw database value at `column_index` is SQL NULL.
///
/// Mirrors the NULL check inside [`format_sqlite_value`] (which renders NULL
/// as the legacy `""` sentinel) so callers can decide NULL-ness from the raw
/// value before any formatting.
fn sqlite_value_is_null(row: &SqliteRow, column_index: usize) -> bool {
    use sqlx::ValueRef;

    row.try_get_raw(column_index)
        .map(|value_ref| value_ref.is_null())
        .unwrap_or(false)
}

/// Format a SQLite value to string representation
fn format_sqlite_value(row: &SqliteRow, column_index: usize) -> Result<String, DatabaseError> {
    use sqlx::TypeInfo;
    use sqlx::ValueRef;

    let column = row.column(column_index);
    let type_info = column.type_info();

    // SQLite has dynamic typing, so we need to try different approaches
    // First, try to get the raw value to check if it's NULL
    if let Ok(value_ref) = row.try_get_raw(column_index) {
        if value_ref.is_null() {
            return Ok("".to_string());
        }
    }

    // Try different types in order of likelihood
    // Try as integer first (most common for COUNT(*))
    if let Ok(val) = row.try_get::<i64, _>(column_index) {
        return Ok(val.to_string());
    }

    // Try as i32
    if let Ok(val) = row.try_get::<i32, _>(column_index) {
        return Ok(val.to_string());
    }

    // Try as f64
    if let Ok(val) = row.try_get::<f64, _>(column_index) {
        return Ok(val.to_string());
    }

    // Try as f32
    if let Ok(val) = row.try_get::<f32, _>(column_index) {
        return Ok(val.to_string());
    }

    // Try as string
    if let Ok(val) = row.try_get::<String, _>(column_index) {
        return Ok(val);
    }

    // Try as Vec<u8> for BLOB
    if let Ok(val) = row.try_get::<Vec<u8>, _>(column_index) {
        return Ok(format!("\\x{}", hex::encode(val)));
    }

    // If all else fails, try to convert via the type system
    match type_info.name() {
        "INTEGER" => {
            // Last resort for INTEGER types
            if let Ok(val) = row.try_get::<i64, _>(column_index) {
                Ok(val.to_string())
            } else {
                Err(DatabaseError::QueryError(format!(
                    "Unable to format INTEGER value at column {column_index}"
                )))
            }
        }
        "DECIMAL" | "NUMERIC" => {
            // SQLite DECIMAL/NUMERIC types - try as string first (preserves precision)
            if let Ok(val) = row.try_get::<String, _>(column_index) {
                Ok(val)
            } else if let Ok(val) = row.try_get::<f64, _>(column_index) {
                Ok(val.to_string())
            } else {
                Err(DatabaseError::QueryError(format!(
                    "Unable to format DECIMAL/NUMERIC value at column {column_index}"
                )))
            }
        }
        _ => {
            // Every storage class (integer, real, text, blob) decodes above,
            // so this is not expected to be reached. If it ever is, a cell
            // must not become descriptive text that looks like data: fail the
            // query and say which column.
            Err(DatabaseError::QueryError(format!(
                "Unable to decode a {} value at column {column_index}; \
                 select it as text (CAST(<column> AS TEXT)) or as hex (hex(<column>))",
                type_info.name()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The release hook clears the abort flag whether or not the connection's
    /// handle can still be locked (a dead worker returns an error): a flag
    /// left set would abort the first statement of the next connection.
    #[tokio::test]
    async fn the_abort_flag_is_cleared_when_the_handle_cannot_be_locked() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let flag = AtomicBool::new(true);
        let failed = clear_abort_after_lock(async { Err::<(), _>("worker gone") }, &flag).await;
        assert_eq!(failed, Err("worker gone"));
        assert!(
            !flag.load(Ordering::Relaxed),
            "left set after a failed lock"
        );

        flag.store(true, Ordering::Relaxed);
        let locked = clear_abort_after_lock(async { Ok::<_, &str>(7) }, &flag).await;
        assert_eq!(locked, Ok(7));
        assert!(!flag.load(Ordering::Relaxed));

        // the flag stays set while the lock is still waiting behind the
        // abandoned statement
        flag.store(true, Ordering::Relaxed);
        let seen = std::cell::Cell::new(false);
        let _ = clear_abort_after_lock(
            async {
                seen.set(flag.load(Ordering::Relaxed));
                Ok::<_, &str>(())
            },
            &flag,
        )
        .await;
        assert!(seen.get(), "cleared before the lock was had");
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

    /// A fresh, empty database file in its own temp directory.
    fn temp_database(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "dbcrust_sqlite_switch_{}_{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{name}.db"));
        std::fs::write(&file, b"").unwrap();
        (dir, file)
    }

    async fn client_for(file: &std::path::Path) -> SqliteClient {
        SqliteClient::new(ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some(file.to_string_lossy().to_string()),
            ..Default::default()
        })
        .await
        .unwrap()
    }

    /// Opening a file does not convert it: a rollback-journal database stays
    /// one (no `-wal`/`-shm` files, `journal_mode` unchanged).
    #[tokio::test]
    async fn opening_a_file_keeps_its_journal_mode() {
        let (dir, file) = temp_database("journal");
        // an empty file is a valid empty database in rollback-journal mode
        let client = client_for(&file).await;
        let rows = client.execute_query("PRAGMA journal_mode").await.unwrap();
        assert_eq!(rows[1][0], "delete");
        drop(client);
        assert!(!dir.join("journal.db-wal").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `synchronous = NORMAL` only for a file that already is in WAL mode: a
    /// rollback-journal database keeps SQLite's default (FULL).
    #[tokio::test]
    async fn synchronous_normal_only_for_a_wal_file() {
        let (dir, file) = temp_database("sync");
        let client = client_for(&file).await;
        let rows = client.execute_query("PRAGMA synchronous").await.unwrap();
        assert_eq!(rows[1][0], "2", "rollback journal: FULL");
        drop(client);

        {
            // make the file a WAL database, as another tool would have
            let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", file.display()))
                .await
                .unwrap();
            sqlx::query("PRAGMA journal_mode = WAL")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
        let client = client_for(&file).await;
        let rows = client.execute_query("PRAGMA synchronous").await.unwrap();
        assert_eq!(rows[1][0], "1", "WAL: NORMAL");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `?mode=ro` opens the file read-only (a write is refused by the engine,
    /// also after `PRAGMA query_only(0)`), `rw` is the default, anything else
    /// is a clear error instead of being ignored.
    #[tokio::test]
    async fn the_sqlite_mode_option_is_honoured() {
        let (dir, file) = temp_database("mode");
        let writer = client_for(&file).await;
        writer
            .execute_query("CREATE TABLE t(x INTEGER)")
            .await
            .unwrap();
        writer
            .execute_query("INSERT INTO t VALUES (1)")
            .await
            .unwrap();
        drop(writer);

        let with_mode = |mode: &str| {
            let mut info = ConnectionInfo {
                database_type: DatabaseType::SQLite,
                file_path: Some(file.to_string_lossy().to_string()),
                ..Default::default()
            };
            info.options.insert("mode".to_string(), mode.to_string());
            SqliteClient::new(info)
        };

        let read_only = with_mode("ro").await.unwrap();
        let rows = read_only.execute_query("SELECT x FROM t").await.unwrap();
        assert_eq!(rows[1][0], "1");
        assert!(
            read_only
                .execute_query("INSERT INTO t VALUES (2)")
                .await
                .is_err()
        );
        let _ = read_only.execute_query("PRAGMA query_only = 0").await;
        assert!(
            read_only
                .execute_query("INSERT INTO t VALUES (2)")
                .await
                .is_err()
        );
        assert!(read_only.execute_query("DROP TABLE t").await.is_err());
        drop(read_only);

        let writable = with_mode("RW").await.unwrap();
        writable
            .execute_query("INSERT INTO t VALUES (3)")
            .await
            .unwrap();
        drop(writable);

        for mode in ["rwc", "memory", "wal"] {
            let error = with_mode(mode).await.err().unwrap().to_string();
            assert!(error.contains(&format!("'{mode}'")), "{error}");
            assert!(error.contains("mode=ro"), "{error}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An absolute path is absolute: a missing file is an error, even when a
    /// file of the same name exists below the current directory.
    #[tokio::test]
    async fn a_missing_absolute_path_is_not_retried_relative_to_the_current_directory() {
        let (dir, file) = temp_database("absolute");
        let name = format!("dbcrust_missing_abs_{}.db", std::process::id());
        let cwd_copy = std::env::current_dir().unwrap().join(&name);
        std::fs::copy(&file, &cwd_copy).unwrap();
        let result = SqliteClient::new(ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some(format!("/{name}")),
            ..Default::default()
        })
        .await;
        let _ = std::fs::remove_file(&cwd_copy);
        assert!(result.is_err(), "opened a file it should not have found");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round 4, item 1: the same statement text must mean what it says now,
    /// after DDL, a shadowing temporary table or an ATTACH.
    #[tokio::test]
    async fn the_same_text_after_ddl_a_temp_table_or_an_attach_means_what_it_says_now() {
        let (dir, file) = temp_database("same_text");
        let (dir_b, file_b) = temp_database("same_text_b");
        let mut client = client_for(&file).await;
        for sql in ["CREATE TABLE t (a INTEGER)", "INSERT INTO t VALUES (1)"] {
            client.execute_query(sql).await.unwrap();
        }
        let select = "SELECT * FROM t";
        for _ in 0..2 {
            assert_eq!(client.execute_query(select).await.unwrap()[0], ["a"]);
        }
        client
            .execute_query("ALTER TABLE t ADD COLUMN b INTEGER DEFAULT 7")
            .await
            .unwrap();
        let rows = client.execute_query(select).await.unwrap();
        assert_eq!(rows[0], ["a", "b"], "the new column is seen");
        assert_eq!(rows[1], ["1", "7"]);

        // a temporary table shadows the main one
        client
            .execute_query("CREATE TEMP TABLE t AS SELECT 'temp' AS c")
            .await
            .unwrap();
        let rows = client.execute_query(select).await.unwrap();
        assert_eq!(rows[0], ["c"], "the temp table is read now");
        client.execute_query("DROP TABLE temp.t").await.unwrap();
        assert_eq!(client.execute_query(select).await.unwrap()[0], ["a", "b"]);

        // ATTACH another file that has its own `t`; `x.t` is addressed by name
        let attached = {
            let mut other = client_for(&file_b).await;
            other
                .execute_query("CREATE TABLE t AS SELECT 'other' AS o")
                .await
                .unwrap();
            let _ = other.close().await;
            file_b.to_string_lossy().replace('\'', "''")
        };
        client
            .execute_query(&format!("ATTACH '{attached}' AS x"))
            .await
            .unwrap();
        let qualified = "SELECT * FROM x.t";
        for _ in 0..2 {
            assert_eq!(client.execute_query(qualified).await.unwrap()[1], ["other"]);
        }
        client.execute_query("DETACH x").await.unwrap();
        assert!(client.execute_query(qualified).await.is_err());
        assert_eq!(client.execute_query(select).await.unwrap()[0], ["a", "b"]);
        let _ = client.close().await;
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    /// Round 4, item 14 (second barrier): under `--read-only` the file is
    /// opened read-only, so even `PRAGMA query_only(0)` (which the textual
    /// guard also refuses) leaves the file unwritable.
    #[tokio::test]
    async fn a_read_only_session_cannot_write_the_file_even_with_query_only_cleared() {
        let (dir, file) = temp_database("ro_file");
        {
            let writer = client_for(&file).await;
            writer
                .execute_query("CREATE TABLE t (a INTEGER)")
                .await
                .unwrap();
            writer
                .execute_query("INSERT INTO t VALUES (1)")
                .await
                .unwrap();
        }
        let info = ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some(file.to_string_lossy().to_string()),
            ..Default::default()
        };
        let client = SqliteClient::open(info, true).await.unwrap();
        assert_eq!(
            client.execute_query("SELECT a FROM t").await.unwrap()[1],
            ["1"]
        );
        // what the guard would refuse, sent straight to the driver
        let _ = client.execute_query("PRAGMA query_only(0)").await;
        let error = client
            .execute_query("INSERT INTO t VALUES (2)")
            .await
            .expect_err("the file is read-only");
        assert!(
            error.to_string().to_lowercase().contains("readonly")
                || error.to_string().to_lowercase().contains("read-only"),
            "{error}"
        );
        let _ = client.execute_query("PRAGMA user_version(7)").await;
        drop(client);
        let reader = client_for(&file).await;
        assert_eq!(
            reader.execute_query("SELECT a FROM t").await.unwrap()[1],
            ["1"]
        );
        assert_eq!(
            reader.execute_query("PRAGMA user_version").await.unwrap()[1],
            ["0"],
            "the file was not written"
        );
        // a missing file is not created by a read-only open, and an in-memory
        // database is still one
        let memory = ConnectionInfo::parse_url("sqlite://:memory:").unwrap();
        assert!(SqliteClient::open(memory, true).await.is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn switching_to_another_database_is_refused_and_changes_nothing() {
        let (dir_a, file_a) = temp_database("alpha");
        let (dir_b, file_b) = temp_database("beta");
        let mut client = client_for(&file_a).await;
        client
            .execute_query("CREATE TABLE only_in_alpha (id INTEGER)")
            .await
            .unwrap();
        client_for(&file_b)
            .await
            .execute_query("CREATE TABLE only_in_beta (id INTEGER)")
            .await
            .unwrap();

        // Active name (and SQLite's own name for it): a no-op that succeeds
        client.connect_to_database("alpha").await.unwrap();
        client.connect_to_database("main").await.unwrap();

        // Anything else: an error, not a renamed prompt
        for target in ["beta", "gamma", "beta.db"] {
            let error = client
                .connect_to_database(target)
                .await
                .expect_err("a second database is not reachable from one SQLite connection");
            let text = error.to_string();
            assert!(matches!(error, DatabaseError::FeatureNotSupported { .. }));
            assert!(text.contains(&format!("switching to '{target}'")), "{text}");
            assert!(text.contains("dbcrust <path>"), "{text}");
            assert_eq!(client.get_current_database(), "alpha");
        }

        // Still reading A, never B, and no file appeared for the refused names
        let tables = client
            .execute_query("SELECT name FROM sqlite_master WHERE type = 'table'")
            .await
            .unwrap();
        let names: Vec<&str> = tables.iter().skip(1).map(|row| row[0].as_str()).collect();
        assert_eq!(names, ["only_in_alpha"]);
        let mut files: Vec<_> = std::fs::read_dir(&dir_a)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .filter(|name| !name.contains("-wal") && !name.contains("-shm"))
            .collect();
        files.sort();
        assert_eq!(files, ["alpha.db"]);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    /// Declared types are only affinity hints in SQLite: whatever a column is
    /// called, every stored value must come back as itself, never as a
    /// "conversion not implemented" placeholder.
    #[tokio::test]
    async fn every_storage_class_decodes_whatever_the_declared_type() {
        let (dir, file) = temp_database("types");
        let client = client_for(&file).await;
        client
            .execute_query(
                "CREATE TABLE t (i INTEGER, r REAL, s TEXT, b BLOB, bo BOOLEAN, d DATE, \
                 dt DATETIME, ts TIMESTAMP, dec DECIMAL(10,2), num NUMERIC, j JSON, \
                 u UNSIGNED BIG INT, n VARCHAR(20), anything MYTYPE, bare)",
            )
            .await
            .unwrap();
        client
            .execute_query(
                "INSERT INTO t VALUES (9223372036854775807, 1.5, 'é text', x'00ff10', 1, \
                 '2024-01-15', '2024-01-15 10:30:00', '2024-01-15T10:30:00Z', 12.34, '7', \
                 '{\"a\":1}', 18446744073709551615, 'v', 'custom', 'free')",
            )
            .await
            .unwrap();
        client
            .execute_query(
                "INSERT INTO t VALUES (NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, \
                 NULL, NULL, NULL, NULL, NULL, NULL)",
            )
            .await
            .unwrap();
        // typed ints stored in text-declared columns and the reverse
        client
            .execute_query(
                "INSERT INTO t (i, s, b, dt, anything) VALUES ('seven', 42, 'text', 20240115, x'')",
            )
            .await
            .unwrap();

        let rows = client
            .execute_query("SELECT * FROM t ORDER BY rowid")
            .await
            .unwrap();
        let all: Vec<&String> = rows.iter().flatten().collect();
        assert!(
            all.iter().all(|cell| !cell.contains("not implemented")),
            "{rows:?}"
        );
        assert_eq!(
            rows[1],
            [
                "9223372036854775807",
                "1.5",
                "é text",
                "\\x00ff10",
                "1",
                "2024-01-15",
                "2024-01-15 10:30:00",
                "2024-01-15T10:30:00Z",
                "12.34",
                "7",
                "{\"a\":1}",
                // 2^64-1 does not fit INTEGER: SQLite keeps it as a REAL
                "18446744073709552000",
                "v",
                "custom",
                "free",
            ]
        );
        assert!(rows[2].iter().all(String::is_empty), "NULLs are empty");
        assert_eq!(rows[3][0], "seven");
        assert_eq!(rows[3][2], "42");
        assert_eq!(rows[3][6], "20240115");

        // expressions have no declared type at all
        let rows = client
            .execute_query(
                "SELECT 1 + 1, 'a' || 'b', 2.5 * 2, x'0a', NULL, typeof(1.0), date('2024-01-15')",
            )
            .await
            .unwrap();
        assert_eq!(rows[1], ["2", "ab", "5", "\\x0a", "", "real", "2024-01-15"]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn test_sqlite_client_creation() {
        // Use the test database we created earlier
        let test_db_path = std::env::current_dir()
            .unwrap()
            .join("test_data")
            .join("test_sample.db");

        // Skip test if the test database doesn't exist
        if !test_db_path.exists() {
            println!("Test database not found at {test_db_path:?}, skipping test");
            return;
        }

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some(test_db_path.to_string_lossy().to_string()),
            ..Default::default()
        };

        match SqliteClient::new(connection_info).await {
            Ok(client) => {
                assert_eq!(client.get_current_database(), "test_sample");
                assert!(client.is_connected().await);

                // Test a simple query
                let results = client
                    .execute_query("SELECT COUNT(*) FROM users")
                    .await
                    .unwrap();
                assert!(!results.is_empty());
                assert_eq!(results[0][0], "COUNT(*)"); // Header
                assert_eq!(results[1][0], "5"); // 5 users in test data
            }
            Err(e) => {
                panic!("Failed to create SQLite client: {e:?}");
            }
        }
    }

    #[tokio::test]
    async fn test_sqlite_metadata_provider() {
        // Use the test database we created earlier
        let test_db_path = std::env::current_dir()
            .unwrap()
            .join("test_data")
            .join("test_sample.db");

        // Skip test if the test database doesn't exist
        if !test_db_path.exists() {
            println!("Test database not found at {test_db_path:?}, skipping test");
            return;
        }

        let pool = SqlitePoolOptions::new()
            .connect(&format!("sqlite://{}", test_db_path.to_string_lossy()))
            .await
            .unwrap();

        let provider = SqliteMetadataProvider::new(pool);

        // Test get_schemas
        let schemas = provider.get_schemas().await.unwrap();
        assert!(schemas.contains(&"main".to_string()));

        // Test get_tables (should include our test tables)
        let tables = provider.get_tables(Some("main")).await.unwrap();
        assert!(tables.contains(&"users".to_string()));
        assert!(tables.contains(&"posts".to_string()));
        assert!(tables.contains(&"categories".to_string()));

        // Test get_columns
        let columns = provider.get_columns("users", Some("main")).await.unwrap();
        assert!(columns.contains(&"id".to_string()));
        assert!(columns.contains(&"username".to_string()));
        assert!(columns.contains(&"email".to_string()));

        // Test get_functions
        let functions = provider.get_functions(None).await.unwrap();
        assert!(functions.contains(&"count".to_string()));
        assert!(functions.contains(&"max".to_string()));
        assert!(functions.contains(&"json_extract".to_string()));
    }

    #[tokio::test]
    async fn test_sqlite_table_details_report_primary_keys_and_references() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for statement in [
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT UNIQUE)",
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id))",
            "CREATE TABLE order_items (order_id INTEGER, product_id INTEGER, PRIMARY KEY (order_id, product_id))",
            "CREATE INDEX customers_email_lower ON customers (email)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let provider = SqliteMetadataProvider::new(pool);

        // Rowid alias: no index of its own, synthesized as the primary key
        let customers = provider
            .get_table_details("customers", Some("main"))
            .await
            .unwrap();
        let pk = customers.indexes.iter().find(|i| i.is_primary).unwrap();
        assert_eq!(pk.definition, "(id)");
        assert!(!customers.columns[0].nullable, "rowid alias is never NULL");
        // UNIQUE constraint and a plain index are not primary
        assert_eq!(customers.indexes.iter().filter(|i| i.is_primary).count(), 1);
        assert_eq!(customers.referenced_by.len(), 1);
        assert_eq!(customers.referenced_by[0].table, "orders");
        assert!(
            customers.referenced_by[0]
                .definition
                .contains("customers(id)")
        );

        // Composite key: SQLite's own autoindex has origin "pk"
        let items = provider
            .get_table_details("order_items", Some("main"))
            .await
            .unwrap();
        let pk = items.indexes.iter().find(|i| i.is_primary).unwrap();
        assert_eq!(pk.definition, "(order_id, product_id)");
        assert_eq!(items.indexes.iter().filter(|i| i.is_primary).count(), 1);
    }

    /// The generated DDL recreates the table in SQLite, with a partial and an
    /// expression index and with names that are SQLite keywords.
    #[tokio::test]
    async fn generated_ddl_runs_again_and_keeps_partial_and_expression_indexes() {
        let connect = || async {
            SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap()
        };
        let pool = connect().await;
        let partial = "CREATE UNIQUE INDEX one_active ON t (email) WHERE active = 1";
        let expression = "CREATE INDEX by_lower ON t (lower(email), active)";
        for statement in [
            r#"CREATE TABLE t (email TEXT, active INTEGER, "returning" TEXT, "escape" TEXT,
               "transaction" TEXT, "notnull" TEXT, "isnull" TEXT, "commit" TEXT, "collate" TEXT,
               "add" TEXT, "autoincrement" TEXT, "deferrable" TEXT, "nothing" TEXT, "if" TEXT)"#,
            partial,
            expression,
            "CREATE INDEX plain ON t (active)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let details = SqliteMetadataProvider::new(pool)
            .get_table_details("t", Some("main"))
            .await
            .unwrap();
        let definition = |name: &str| {
            let index = details.indexes.iter().find(|i| i.name == name).unwrap();
            index.definition.clone()
        };
        assert_eq!(definition("one_active"), partial);
        assert_eq!(definition("by_lower"), expression);
        assert_eq!(definition("plain"), "(active)");

        let ddl = dbcrust_core::ddl::format_table_ddl(&details, &DatabaseType::SQLite);
        let copy = connect().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(ddl.as_str()))
            .execute(&copy)
            .await
            .expect(&ddl);
        let stored: Vec<String> = sqlx::query_scalar(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name <> 'plain' ORDER BY name",
        )
        .fetch_all(&copy)
        .await
        .unwrap();
        assert_eq!(stored, [expression, partial]);
    }

    #[tokio::test]
    async fn test_sqlite_table_details_support_views() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE source (id INTEGER, label TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE VIEW source_view AS SELECT id, label FROM source")
            .execute(&pool)
            .await
            .unwrap();

        let provider = SqliteMetadataProvider::new(pool);
        let details = provider
            .get_table_details("source_view", Some("main"))
            .await
            .unwrap();

        assert_eq!(details.name, "source_view");
        assert_eq!(details.columns.len(), 2);
        assert_eq!(details.columns[0].name, "id");
    }

    #[tokio::test]
    async fn test_sqlite_query_execution() {
        // Use the test database we created earlier
        let test_db_path = std::env::current_dir()
            .unwrap()
            .join("test_data")
            .join("test_sample.db");

        // Skip test if the test database doesn't exist
        if !test_db_path.exists() {
            println!("Test database not found at {test_db_path:?}, skipping test");
            return;
        }

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some(test_db_path.to_string_lossy().to_string()),
            ..Default::default()
        };

        let client = SqliteClient::new(connection_info).await.unwrap();

        // Test SELECT query with existing data
        let results = client
            .execute_query("SELECT username, email FROM users ORDER BY id LIMIT 2")
            .await
            .unwrap();

        assert_eq!(results.len(), 3); // Header + 2 data rows
        assert_eq!(results[0], vec!["username", "email"]); // Header
        assert_eq!(results[1][0], "alice"); // First user
        assert_eq!(results[1][1], "alice@example.com");
        assert_eq!(results[2][0], "bob"); // Second user
        assert_eq!(results[2][1], "bob@example.com");

        // Test JOIN query
        let join_results = client
            .execute_query(
                "SELECT u.username, COUNT(p.id) as post_count
             FROM users u
             LEFT JOIN posts p ON u.id = p.user_id
             GROUP BY u.id, u.username
             ORDER BY u.username",
            )
            .await
            .unwrap();

        assert!(!join_results.is_empty());
        assert_eq!(join_results[0], vec!["username", "post_count"]); // Header

        // Test EXPLAIN query
        let explain_results = client
            .explain_query("SELECT * FROM users WHERE username = 'alice'")
            .await
            .unwrap();
        assert!(!explain_results.is_empty());
        // Check if the enhanced formatting is working (should start with "SQLite Query Plan")
        assert!(
            explain_results[0]
                .iter()
                .any(|col| col.contains("SQLite Query Plan"))
        );
    }

    #[tokio::test]
    async fn test_regex_operators_end_to_end() {
        // Fresh database file; an empty file is a valid empty SQLite database
        let db_path =
            std::env::temp_dir().join(format!("dbcrust_regex_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        std::fs::File::create(&db_path).unwrap();

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some(db_path.to_string_lossy().to_string()),
            ..Default::default()
        };

        let client = SqliteClient::new(connection_info).await.unwrap();
        client
            .execute_query("CREATE TABLE secrets (line TEXT)")
            .await
            .unwrap();
        client
            .execute_query(
                "INSERT INTO secrets VALUES ('key=AKIAIOSFODNN7EXAMPLE'), ('hello world'), ('GHP token')",
            )
            .await
            .unwrap();

        // ~ is translated to REGEXP, answered by the regexp function sqlx registers
        let rows = client
            .execute_query("SELECT line FROM secrets WHERE line ~ 'AKIA[0-9A-Z]{16}'")
            .await
            .unwrap();
        assert_eq!(rows.len(), 2); // header + 1 match
        assert!(rows[1][0].contains("AKIA"));

        // ~* forces case-insensitive matching via an inline (?i)
        let rows = client
            .execute_query("SELECT line FROM secrets WHERE line ~* 'ghp'")
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][0], "GHP token");

        // !~ negates the match
        let rows = client
            .execute_query("SELECT count(*) AS c FROM secrets WHERE line !~ 'AKIA'")
            .await
            .unwrap();
        assert_eq!(rows[1][0], "2");

        std::fs::remove_file(&db_path).ok();
    }

    #[tokio::test]
    async fn test_structured_query_distinguishes_null_from_empty_string() {
        // Fresh database file; an empty file is a valid empty SQLite database
        let db_path =
            std::env::temp_dir().join(format!("dbcrust_null_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        std::fs::File::create(&db_path).unwrap();

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some(db_path.to_string_lossy().to_string()),
            ..Default::default()
        };

        let client = SqliteClient::new(connection_info).await.unwrap();
        let sql = "SELECT NULL AS a, '' AS b, 'NULL' AS c";

        // Structured result: SQL NULL is None; an empty string and the
        // literal text "NULL" stay Some
        let structured = client.execute_query_structured(sql).await.unwrap();
        assert_eq!(structured.columns, vec!["a", "b", "c"]);
        assert_eq!(
            structured.rows,
            vec![vec![None, Some(String::new()), Some("NULL".to_string())]]
        );

        // Legacy display rows: NULL keeps rendering as the historical ""
        let display = client.execute_query(sql).await.unwrap();
        assert_eq!(display, vec![vec!["a", "b", "c"], vec!["", "", "NULL"]]);

        std::fs::remove_file(&db_path).ok();
    }

    /// `--timeout` (the process-wide query timeout) interrupts a CPU-bound
    /// statement on a normal connection and reports it as a timeout; the
    /// connection stays usable afterwards.
    #[tokio::test]
    async fn test_query_timeout_interrupts_a_cpu_bound_statement() {
        let _timeout = TIMEOUT_TESTS.lock().await;
        let connection_info = ConnectionInfo::parse_url("sqlite://:memory:").unwrap();
        let client = SqliteClient::new(connection_info).await.unwrap();

        dbcrust_core::database::set_query_timeout_seconds(1);
        let started = std::time::Instant::now();
        let result = client
            .execute_query(
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
                 SELECT count(*) FROM r WHERE n < 0",
            )
            .await;
        dbcrust_core::database::set_query_timeout_seconds(30);

        let error = result.unwrap_err();
        assert!(matches!(error, DatabaseError::Timeout(_)), "{error:?}");
        assert!(error.to_string().contains("timed out after 1s"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
        // the same connection runs the next statement
        let rows = client.execute_query("SELECT 7 AS n").await.unwrap();
        assert_eq!(rows, vec![vec!["n"], vec!["7"]]);
    }

    /// Tests that change the process-wide query timeout take turns.
    static TIMEOUT_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A statement whose future is dropped (Ctrl-C, the app's backstop) is
    /// stopped on the worker thread, with or without a time limit: the next
    /// statement starts at once instead of waiting for it to end by itself.
    #[tokio::test]
    async fn test_a_cancelled_statement_is_stopped_and_the_next_one_starts_at_once() {
        let _timeout = TIMEOUT_TESTS.lock().await;
        for limit_secs in [0, 600] {
            cancelled_statement_stops_under(limit_secs).await;
        }
    }

    async fn cancelled_statement_stops_under(limit_secs: u64) {
        let connection_info = ConnectionInfo::parse_url("sqlite://:memory:").unwrap();
        let client = SqliteClient::new(connection_info).await.unwrap();
        dbcrust_core::database::set_query_timeout_seconds(limit_secs);

        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            client.execute_query(
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
                 SELECT count(*) FROM r WHERE n < 0",
            ),
        )
        .await;
        assert!(cancelled.is_err(), "the statement was still running");

        let started = std::time::Instant::now();
        let next = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            client.execute_query("SELECT 7 AS n"),
        )
        .await;
        dbcrust_core::database::set_query_timeout_seconds(30);
        let rows = next
            .expect("the next statement must not wait for the cancelled one")
            .unwrap();
        assert_eq!(rows, vec![vec!["n"], vec!["7"]]);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        // the flag is cleared again: a long statement afterwards runs to its end
        let again = client
            .execute_query(
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 300000) \
                 SELECT count(*) FROM r",
            )
            .await
            .unwrap();
        assert_eq!(again, vec![vec!["count(*)"], vec!["300000"]]);
    }

    /// A statement long after the last timed one began still gets its whole
    /// limit: the clock is armed per statement, never carried over.
    #[tokio::test]
    async fn test_a_statement_after_a_pause_gets_its_own_statement_clock() {
        let _timeout = TIMEOUT_TESTS.lock().await;
        let path =
            std::env::temp_dir().join(format!("dbcrust_sqlite_clock_{}.db", std::process::id()));
        std::fs::File::create(&path).unwrap();
        let connection_info =
            ConnectionInfo::parse_url(&format!("sqlite://{}", path.display())).unwrap();
        let client = SqliteClient::new(connection_info).await.unwrap();
        // one statement, so the clock has been armed and disarmed once
        client.execute_query("SELECT 1").await.unwrap();

        dbcrust_core::database::set_query_timeout_seconds(1);
        tokio::time::sleep(std::time::Duration::from_millis(2300)).await;
        let result = client
            .execute_query(
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 50000) \
                 SELECT count(*) FROM r",
            )
            .await;
        dbcrust_core::database::set_query_timeout_seconds(30);
        let _ = std::fs::remove_file(&path);
        assert_eq!(result.unwrap(), vec![vec!["count(*)"], vec!["50000"]]);
    }

    /// The session is one connection that is never retired: an in-memory
    /// database dies with it and an open transaction or temp table with it.
    #[test]
    fn test_the_session_is_one_connection_that_is_never_retired() {
        let options = pool_options();
        assert_eq!(options.get_max_connections(), 1);
        assert_eq!(options.get_idle_timeout(), None);
        assert_eq!(options.get_max_lifetime(), None);
    }

    /// A new empty database file of this test run (removed by the caller).
    fn temp_db(name: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("dbcrust_sqlite_{}_{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::File::create(&path).unwrap();
        path
    }

    /// A client over a file or memory database.
    async fn session_client(file: Option<&std::path::Path>) -> SqliteClient {
        let url = match file {
            Some(path) => format!("sqlite://{}", path.display()),
            None => "sqlite://:memory:".to_string(),
        };
        SqliteClient::new(ConnectionInfo::parse_url(&url).unwrap())
            .await
            .unwrap()
    }

    async fn count(client: &SqliteClient, sql: &str) -> String {
        client.execute_query(sql).await.unwrap()[1][0].clone()
    }

    /// `BEGIN … ROLLBACK` takes the rows back and `BEGIN … COMMIT` keeps them,
    /// on a file and in memory: every statement of the session runs on the
    /// same connection.
    #[tokio::test]
    async fn test_a_transaction_spans_statements() {
        let path = temp_db("tx");
        for file in [Some(path.as_path()), None] {
            let client = session_client(file).await;
            client
                .execute_query("CREATE TABLE t (id INTEGER)")
                .await
                .unwrap();

            client.execute_query("BEGIN").await.unwrap();
            client
                .execute_query("INSERT INTO t VALUES (1)")
                .await
                .unwrap();
            assert_eq!(count(&client, "SELECT count(*) FROM t").await, "1");
            client.execute_query("ROLLBACK").await.unwrap();
            assert_eq!(
                count(&client, "SELECT count(*) FROM t").await,
                "0",
                "{file:?}"
            );

            client.execute_query("BEGIN").await.unwrap();
            client
                .execute_query("INSERT INTO t VALUES (2)")
                .await
                .unwrap();
            client.execute_query("COMMIT").await.unwrap();
            assert_eq!(
                count(&client, "SELECT count(*) FROM t").await,
                "1",
                "{file:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Temporary tables, `last_insert_rowid()` and a `PRAGMA` are per
    /// connection: the next statement of the session sees them.
    #[tokio::test]
    async fn test_session_state_survives_between_statements() {
        let client = session_client(None).await;
        client
            .execute_query("CREATE TEMP TABLE scratch (v TEXT)")
            .await
            .unwrap();
        client
            .execute_query("INSERT INTO scratch VALUES ('x')")
            .await
            .unwrap();
        assert_eq!(count(&client, "SELECT v FROM scratch").await, "x");

        client
            .execute_query("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
            .await
            .unwrap();
        client
            .execute_query("INSERT INTO t (v) VALUES ('a'), ('b')")
            .await
            .unwrap();
        assert_eq!(count(&client, "SELECT last_insert_rowid()").await, "2");

        client
            .execute_query("PRAGMA foreign_keys = ON")
            .await
            .unwrap();
        assert_eq!(count(&client, "PRAGMA foreign_keys").await, "1");
    }

    /// Metadata (completion, `\dt`, `\d`) while a transaction is open does not
    /// wait on a lock or fail, and sees the transaction's own tables, in
    /// memory and in a file.
    #[tokio::test]
    async fn test_metadata_while_a_transaction_is_open() {
        let path = temp_db("meta");
        for file in [Some(path.as_path()), None] {
            let client = session_client(file).await;
            client.execute_query("BEGIN").await.unwrap();
            client
                .execute_query("CREATE TABLE inside_tx (id INTEGER)")
                .await
                .unwrap();
            client
                .execute_query("INSERT INTO inside_tx VALUES (1)")
                .await
                .unwrap();

            let metadata = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let tables = client
                    .get_metadata_provider()
                    .get_tables(None)
                    .await
                    .unwrap();
                let details = client
                    .get_metadata_provider()
                    .get_table_details("inside_tx", None)
                    .await;
                (tables, details)
            })
            .await
            .expect("metadata must not wait on the transaction");
            assert!(
                metadata.0.iter().any(|t| t == "inside_tx"),
                "{:?}",
                metadata.0
            );
            assert!(metadata.1.is_ok());
            client.execute_query("ROLLBACK").await.unwrap();
        }
        let _ = std::fs::remove_file(&path);
    }

    /// A statement interrupted by the timeout inside a transaction says that
    /// the transaction may be gone; the session stays usable.
    #[tokio::test]
    async fn test_a_timeout_inside_a_transaction_names_the_transaction() {
        let _timeout = TIMEOUT_TESTS.lock().await;
        let client = session_client(None).await;
        client
            .execute_query("CREATE TABLE t (id INTEGER)")
            .await
            .unwrap();
        client.execute_query("BEGIN").await.unwrap();

        dbcrust_core::database::set_query_timeout_seconds(1);
        let result = client
            .execute_query(
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
                 INSERT INTO t SELECT n FROM r WHERE n < 0 OR n > 0",
            )
            .await;
        dbcrust_core::database::set_query_timeout_seconds(30);
        let error = result.unwrap_err();
        assert!(matches!(error, DatabaseError::Timeout(_)), "{error:?}");
        assert!(error.to_string().contains("open transaction"), "{error}");

        // SQLite rolled the transaction back under the interrupted write: the
        // next statement is refused once (see the tests below), then the
        // connection answers and the table (created before BEGIN) is there
        let refused = client.execute_query("SELECT count(*) FROM t").await;
        assert!(refused.is_err());
        assert_eq!(count(&client, "SELECT count(*) FROM t").await, "0");
    }

    const LONG_WRITE: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
                 INSERT INTO t SELECT n FROM r WHERE n < 0 OR n > 0";
    const LONG_SELECT: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
                 SELECT count(*) FROM r WHERE n < 0";

    fn is_lost_transaction(error: &DatabaseError) -> bool {
        error.to_string().contains("statement was not run")
    }

    async fn ids_of(client: &SqliteClient) -> String {
        let rows = client
            .execute_query("SELECT id FROM t ORDER BY id")
            .await
            .unwrap();
        rows.iter()
            .skip(1)
            .map(|row| row[0].clone())
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Round 4, item 2: an interrupted write rolls the WHOLE transaction back
    /// and the session goes on in autocommit; the next write would be
    /// permanent. Whether the time limit or a dropped future stopped it, the
    /// next user statement is refused once, and then things are normal.
    #[tokio::test]
    async fn test_an_interrupted_write_that_rolled_the_transaction_back_refuses_the_next_statement()
    {
        let _timeout = TIMEOUT_TESTS.lock().await;
        for how in ["timeout", "dropped"] {
            let client = session_client(None).await;
            client
                .execute_query("CREATE TABLE t (id INTEGER)")
                .await
                .unwrap();
            client.execute_query("BEGIN").await.unwrap();
            client
                .execute_query("INSERT INTO t VALUES (1)")
                .await
                .unwrap();
            if how == "timeout" {
                dbcrust_core::database::set_query_timeout_seconds(1);
                let result = client.execute_query(LONG_WRITE).await;
                dbcrust_core::database::set_query_timeout_seconds(30);
                assert!(
                    matches!(result, Err(DatabaseError::Timeout(_))),
                    "{result:?}"
                );
            } else {
                dbcrust_core::database::set_query_timeout_seconds(0);
                let cancelled = tokio::time::timeout(
                    std::time::Duration::from_millis(300),
                    client.execute_query(LONG_WRITE),
                )
                .await;
                dbcrust_core::database::set_query_timeout_seconds(30);
                assert!(cancelled.is_err(), "[{how}] still running");
            }
            let error = client
                .execute_query("INSERT INTO t VALUES (2)")
                .await
                .expect_err("the INSERT would have been committed on its own");
            assert!(is_lost_transaction(&error), "[{how}] {error}");
            assert_eq!(ids_of(&client).await, "", "[{how}] nothing was committed");
            // once, then normal
            client
                .execute_query("INSERT INTO t VALUES (3)")
                .await
                .unwrap();
            assert_eq!(ids_of(&client).await, "3", "[{how}]");
        }
    }

    /// An interrupted statement that does NOT roll the transaction back (a
    /// SELECT) leaves it open, and nothing is refused.
    #[tokio::test]
    async fn test_an_interrupted_read_keeps_the_transaction_and_refuses_nothing() {
        let _timeout = TIMEOUT_TESTS.lock().await;
        let client = session_client(None).await;
        client
            .execute_query("CREATE TABLE t (id INTEGER)")
            .await
            .unwrap();
        client.execute_query("BEGIN").await.unwrap();
        client
            .execute_query("INSERT INTO t VALUES (1)")
            .await
            .unwrap();
        dbcrust_core::database::set_query_timeout_seconds(1);
        let result = client.execute_query(LONG_SELECT).await;
        dbcrust_core::database::set_query_timeout_seconds(30);
        assert!(
            matches!(result, Err(DatabaseError::Timeout(_))),
            "{result:?}"
        );
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            client.execute_query(LONG_SELECT),
        )
        .await;
        assert!(cancelled.is_err());
        client
            .execute_query("INSERT INTO t VALUES (2)")
            .await
            .unwrap();
        client.execute_query("ROLLBACK").await.unwrap();
        assert_eq!(ids_of(&client).await, "", "the ROLLBACK undid both");
    }

    /// Round 4, item 9: Ctrl-C (the interrupt flag) stops a running statement
    /// at the next tick of the progress handler, at once, with its own
    /// message; the session goes on.
    #[tokio::test]
    async fn test_ctrl_c_stops_the_running_statement() {
        let _timeout = TIMEOUT_TESTS.lock().await;
        let client = session_client(None).await;
        dbcrust_core::database::set_query_timeout_seconds(0);
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        dbcrust_core::database::set_thread_interrupt_flag(Some(flag.clone()));
        let trigger = {
            let flag = flag.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let started = std::time::Instant::now();
        let result = client.execute_query(LONG_SELECT).await;
        let took = started.elapsed();
        trigger.join().unwrap();
        flag.store(false, std::sync::atomic::Ordering::SeqCst);
        dbcrust_core::database::set_thread_interrupt_flag(None);
        dbcrust_core::database::set_query_timeout_seconds(30);
        let error = result.expect_err("the statement was stopped");
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert!(!matches!(error, DatabaseError::Timeout(_)), "{error:?}");
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
        assert_eq!(count(&client, "SELECT 5").await, "5");
    }

    /// Round 4, item 9: a statement started at the same instant as the cancel
    /// of the previous one must not be interrupted by it.
    #[tokio::test]
    async fn test_a_statement_right_after_a_cancel_is_not_interrupted() {
        let _timeout = TIMEOUT_TESTS.lock().await;
        let client = session_client(None).await;
        dbcrust_core::database::set_query_timeout_seconds(0);
        for round in 0..40 {
            let cancelled = tokio::time::timeout(
                std::time::Duration::from_millis(15 + (round % 5) * 7),
                client.execute_query(LONG_SELECT),
            )
            .await;
            assert!(cancelled.is_err(), "round {round}");
            // immediately, no pause
            let rows = client
                .execute_query(
                    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 20000) \
                     SELECT count(*) FROM r",
                )
                .await
                .unwrap_or_else(|e| panic!("round {round}: {e}"));
            assert_eq!(rows[1], ["20000"], "round {round}");
        }
        dbcrust_core::database::set_query_timeout_seconds(30);
    }

    /// `--read-only` (`query_only`) still applies on the one connection.
    #[tokio::test]
    async fn test_read_only_session_still_refuses_writes() {
        let path = temp_db("ro");
        {
            let writer = session_client(Some(&path)).await;
            writer
                .execute_query("CREATE TABLE t (id INTEGER)")
                .await
                .unwrap();
        }
        let mut info = ConnectionInfo::parse_url(&format!("sqlite://{}", path.display())).unwrap();
        info.options.insert(
            dbcrust_core::options::OPT_HARDEN_READ_ONLY.to_string(),
            "1".to_string(),
        );
        let client = SqliteClient::new(info).await.unwrap();
        assert_eq!(count(&client, "SELECT count(*) FROM t").await, "0");
        assert!(
            client
                .execute_query("INSERT INTO t VALUES (1)")
                .await
                .is_err()
        );
        assert_eq!(count(&client, "SELECT count(*) FROM t").await, "0");
    }

    /// `sqlite://:memory:` is SQLite's in-memory database: data written by one
    /// statement is visible to the next (whichever pooled connection runs it)
    /// and no file named ":memory:" appears in the working directory.
    #[tokio::test]
    async fn test_memory_url_opens_an_in_memory_database() {
        for url in ["sqlite://:memory:", "sqlite:///:memory:"] {
            check_memory_url(url).await;
        }
    }

    async fn check_memory_url(url: &str) {
        let connection_info = ConnectionInfo::parse_url(url).unwrap();
        let client = SqliteClient::new(connection_info).await.unwrap();
        client
            .execute_query("CREATE TABLE t (id INTEGER, name TEXT)")
            .await
            .unwrap();
        client
            .execute_query("INSERT INTO t VALUES (1, 'a'), (2, NULL)")
            .await
            .unwrap();
        let rows = client
            .execute_query("SELECT count(*) AS n FROM t")
            .await
            .unwrap();
        assert_eq!(rows, vec![vec!["n"], vec!["2"]]);
        assert!(!std::path::Path::new(":memory:").exists());
    }

    /// A SELECT with no row still has its columns (they travel beside the empty
    /// rows, the table shows nothing); a statement without a result set has
    /// none.
    #[tokio::test]
    async fn test_an_empty_select_keeps_its_columns() {
        let client = SqliteClient::new(ConnectionInfo::parse_url("sqlite://:memory:").unwrap())
            .await
            .unwrap();
        let create = client
            .execute_query_display("CREATE TABLE t (id INTEGER, name TEXT)")
            .await
            .unwrap();
        assert!(create.rows.is_empty() && create.empty_columns.is_empty());
        let insert = client
            .execute_query_display("INSERT INTO t VALUES (1, 'a')")
            .await
            .unwrap();
        assert!(insert.rows.is_empty() && insert.empty_columns.is_empty());

        let empty = client
            .execute_query_display("SELECT id, name AS label FROM t WHERE id > 100")
            .await
            .unwrap();
        assert!(empty.rows.is_empty(), "the table has nothing to show");
        assert_eq!(empty.empty_columns, ["id", "label"]);

        let structured = client
            .execute_query_structured("SELECT * FROM t WHERE 0")
            .await
            .unwrap();
        assert_eq!(structured.columns, ["id", "name"]);
        assert!(structured.rows.is_empty());

        // with rows there is a header row and nothing in empty_columns
        let rows = client
            .execute_query_display("SELECT id FROM t")
            .await
            .unwrap();
        assert_eq!(rows.rows, vec![vec!["id"], vec!["1"]]);
        assert!(rows.empty_columns.is_empty());
    }

    /// The display result says which cells are NULL and `execute_query` is the
    /// same rows: tables and CSV keep the historical "" for NULL.
    #[tokio::test]
    async fn test_display_result_carries_the_null_mask() {
        let db_path =
            std::env::temp_dir().join(format!("dbcrust_mask_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        std::fs::File::create(&db_path).unwrap();
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some(db_path.to_string_lossy().to_string()),
            ..Default::default()
        };
        let client = SqliteClient::new(connection_info).await.unwrap();
        let sql = "SELECT NULL AS a, '' AS b, 'NULL' AS c UNION ALL SELECT 1, NULL, '\\N'";

        let display = client.execute_query_display(sql).await.unwrap();
        assert_eq!(client.execute_query(sql).await.unwrap(), display.rows);
        assert_eq!(
            display.rows,
            vec![
                vec!["a", "b", "c"],
                vec!["", "", "NULL"],
                vec!["1", "", "\\N"],
            ]
        );
        let null_cells: Vec<(usize, usize)> = (0..2)
            .flat_map(|r| (0..3).map(move |c| (r, c)))
            .filter(|&(r, c)| display.nulls.is_null(r, c))
            .collect();
        assert_eq!(null_cells, vec![(0, 0), (1, 1)]);

        // An empty result keeps its historical shape: no header at all
        let empty = client
            .execute_query_display("SELECT 1 WHERE 0")
            .await
            .unwrap();
        assert!(empty.rows.is_empty());

        std::fs::remove_file(&db_path).ok();
    }

    /// Real SQLite 3.36+ `EXPLAIN QUERY PLAN` omits `TABLE` (`SCAN users`) and
    /// emits `USE TEMP B-TREE FOR ORDER BY` (not `USING TEMPORARY B-TREE`).
    /// Both the CLI performance analyzer (`PerformanceAnalyzer::analyze_sqlite_plan`
    /// and `SqliteClient::explain_query`) and the shared `PlanModel` (used by
    /// the desktop app) must classify those real plans consistently.
    #[tokio::test]
    async fn test_real_sqlite_explain_query_plan_classification() {
        use dbcrust_core::explain_plan::{NodeKind, PlanModel, Severity};
        use dbcrust_core::performance_analyzer::PerformanceLevel;

        let client = SqliteClient::new(ConnectionInfo::parse_url("sqlite://:memory:").unwrap())
            .await
            .unwrap();
        client
            .execute_query("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT)")
            .await
            .unwrap();
        client
            .execute_query(
                "CREATE TABLE indexed_users (id INTEGER PRIMARY KEY, name TEXT, email TEXT)",
            )
            .await
            .unwrap();
        client
            .execute_query("CREATE INDEX idx_indexed_users_email ON indexed_users(email)")
            .await
            .unwrap();

        // 1. Unindexed scan + ORDER BY -> real SQLite emits `SCAN users` and
        //    `USE TEMP B-TREE FOR ORDER BY`
        let scan_sql = "SELECT name FROM users WHERE email = 'a@example.com' ORDER BY name";
        let raw_scan = client.explain_query_raw(scan_sql).await.unwrap();
        let details: Vec<&str> = raw_scan
            .iter()
            .skip(1)
            .filter_map(|r| r.get(3).map(String::as_str))
            .collect();
        assert!(
            details.iter().any(|d| d.starts_with("SCAN users")),
            "expected modern SQLite 'SCAN users' wording, got: {details:?}"
        );
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("USE TEMP B-TREE FOR ORDER BY")),
            "expected modern SQLite 'USE TEMP B-TREE FOR ORDER BY', got: {details:?}"
        );

        let cli_metrics = PerformanceAnalyzer::analyze_sqlite_plan(&raw_scan);
        assert!(
            cli_metrics
                .iter()
                .any(|m| m.operation_type == "Full table scan"
                    && m.table_name.as_deref() == Some("users")
                    && m.performance_level == PerformanceLevel::Critical
                    && !m.warnings.is_empty()),
            "CLI analyzer missed modern SQLite full scan: {cli_metrics:?}"
        );
        assert!(
            cli_metrics
                .iter()
                .any(|m| m.operation_type == "Temporary B-tree"
                    && m.performance_level == PerformanceLevel::Warning
                    && !m.warnings.is_empty()),
            "CLI analyzer missed modern SQLite temp B-tree: {cli_metrics:?}"
        );

        let model = PlanModel::from_rows(&DatabaseType::SQLite, &raw_scan);
        let tree = model.tree().expect("sqlite plan tree");
        assert_eq!(model.summary.full_scans, 1);
        assert_eq!(model.summary.warning_count, 2);
        assert!(tree.nodes.iter().any(|n| n.kind == NodeKind::Scan
            && n.relation.as_deref() == Some("users")
            && n.severity == Severity::Warning));
        assert!(
            tree.nodes
                .iter()
                .any(|n| n.kind == NodeKind::Sort && n.severity == Severity::Warning)
        );

        let formatted = client.explain_query(scan_sql).await.unwrap();
        let formatted_text: String = formatted
            .iter()
            .map(|r| r.join(" "))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            formatted_text.contains("Full table scan"),
            "{formatted_text}"
        );
        assert!(
            formatted_text.contains("Table Scans: 1"),
            "{formatted_text}"
        );

        // 2. Indexed covering lookup -> Excellent / Good, 0 warnings, 0 full scans
        let idx_sql = "SELECT email FROM indexed_users WHERE email = 'a@example.com'";
        let raw_idx = client.explain_query_raw(idx_sql).await.unwrap();
        let cli_idx = PerformanceAnalyzer::analyze_sqlite_plan(&raw_idx);
        assert_eq!(cli_idx.len(), 1, "{cli_idx:?}");
        assert_eq!(cli_idx[0].performance_level, PerformanceLevel::Excellent);
        assert_eq!(
            cli_idx[0].index_name.as_deref(),
            Some("idx_indexed_users_email")
        );
        assert!(cli_idx[0].warnings.is_empty());

        let idx_model = PlanModel::from_rows(&DatabaseType::SQLite, &raw_idx);
        assert_eq!(idx_model.summary.full_scans, 0);
        assert_eq!(idx_model.summary.warning_count, 0);
        let idx_node = &idx_model.tree().expect("tree").nodes[0];
        assert_eq!(idx_node.kind, NodeKind::IndexScan);
        assert_eq!(idx_node.severity, Severity::Good);
    }
}
