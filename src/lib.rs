#![allow(unsafe_op_in_unsafe_fn)]
#![allow(non_local_definitions)]

pub mod broker; // Credential broker for AI agents (`dbcrust broker …`)
pub mod cli;
pub mod cli_core; // New unified CLI core
pub mod command_completion; // Trait-based command completion system
pub mod commands; // New type-safe enum-based command system
pub mod completion;
pub mod completion_provider; // Database-agnostic completion trait
pub mod config_editor; // `\config` menu, tunnel manager, $EDITOR (schema: `dbcrust_app`)
pub mod cursor_results; // Python cursor state + `executescript` splitting (pure, tested without Python)
pub mod drivers; // Driver registry: engine -> client factory, compiled-in connectors
#[cfg(feature = "explain-tui")]
pub mod explain_tui;
pub mod highlighter;
pub mod history_manager; // Per-session command history management
pub mod log_filter; // `tracing` filter strings (genai always off)
pub mod logging;
pub use dbcrust_core::named_query as named_queries;
pub mod pager;
pub mod prompt;
#[cfg(feature = "explain-tui")]
pub mod schema_tui;
pub mod script;
pub mod secrets_cli; // `dbcrust secrets status|audit|migrate|unlock|lock|delete`
pub mod shell_completion; // Custom shell completion with URL schemes
pub mod sql_buffer; // Multiline validation + statement splitting for the REPL
pub mod sql_context; // SQL context analysis for better autocompletion
pub mod sql_parser_mysql; // MySQL-specific SQL parser
pub mod sql_parser_postgresql; // PostgreSQL-specific SQL parser
pub mod sql_parser_sqlite; // SQLite-specific SQL parser
pub mod sql_parser_trait; // Database-specific SQL parser trait system
pub mod sql_validator; // Reedline validator (Enter submits or continues) for the REPL
pub mod terminal_ui; // `inquire`/ratatui front end of `Database` prompts and viewers
pub mod update; // Self-update (--update): release check + channel-aware upgrade
pub mod url_scheme; // URL scheme autocompletion support

// The application layer shared with the desktop app (configuration, credential
// lookups, SSH tunnels, `Database`) lives in `dbcrust-app`; re-exported under
// the historical paths so `crate::config::…`, `dbcrust::db::…` keep resolving.
pub use dbcrust_app::{config, db, features, myconf, pgpass, ssh_tunnel, vault_client};

// Modules that moved to `dbcrust-core` (the bottom layer of the crate split),
// re-exported under their historical paths so `crate::database::…`,
// `dbcrust::format::…` and friends keep resolving for the rest of this crate,
// the GUI and the PyO3 bindings.
pub use dbcrust_core::{
    ai_config, cloudwatch_command, complex_display, ddl, docker_target, dynamodb_command,
    explain_plan, format, geojson_display, ident, json_display, model, mongodb_command,
    mongodb_sql, options, output_format, password_sanitizer, performance_analyzer, redis_command,
    regex_operators, s3_command, safety, sql_parser, tls, vector_display,
};

// The AI assistant and Docker discovery/routing/relay moved to their own
// crates, each behind its cargo feature (`ai`, `docker`); same story.
#[cfg(feature = "ai")]
pub use dbcrust_ai as ai; // AI assistant (text-to-SQL, multi-provider); `ai_session_impl` implements its session trait
#[cfg(feature = "docker")]
pub use dbcrust_docker::{docker, docker_endpoint, docker_route, docker_tunnel};

/// `dbcrust_core::database`, plus the client factory: it names every driver,
/// so it lives in [`drivers`] and is re-exported here for existing paths.
pub mod database {
    pub use crate::drivers::create_database_client;
    pub use dbcrust_core::database::*;
}

// Note: main.rs functions are not directly accessible as modules in lib.rs
// We'll create PyO3 wrappers that call the main functionality directly

#[cfg(feature = "python")]
use crate::cursor_results::{CursorResults, CursorSet, split_cursor_script};
#[cfg(feature = "python")]
use pyo3::exceptions::PyRuntimeError;
#[cfg(feature = "python")]
use pyo3::prelude::*;
#[cfg(feature = "python")]
use pyo3::types::{PyDict, PyList};
#[cfg(feature = "python")]
use std::sync::Arc;
#[cfg(feature = "python")]
use tokio::runtime::Runtime;
#[cfg(feature = "python")]
use tokio::sync::Mutex as TokioMutex;

// Secret store, config-dir/test-mode logic and the read-only legacy credential
// readers live in the `dbcrust-secrets` crate; these keep every old path
// (`dbcrust::secrets::…`, `crate::dbcrust_pass::…`, …) resolving.
pub use config::Config;
pub use db::Database;
pub use dbcrust_secrets as secrets;
pub use dbcrust_secrets::legacy::{dbcrust_pass, password_encryption, vault_encryption};
#[cfg(test)]
mod test_isolation; // canaries for the dbcrust-secrets `test-mode` wiring
pub use logging::{debug, get_log_file_path_string};
pub use myconf::{get_mysql_config_path, lookup_mysql_password, save_mysql_config};
pub use pgpass::{get_pgpass_path, lookup_password};

#[cfg(feature = "python")]
#[pyclass]
pub struct PyDatabase {
    inner: Arc<TokioMutex<Database>>,
    rt: Arc<Runtime>,
}

#[cfg(feature = "python")]
#[pyclass]
pub struct PyConfig {
    inner: config::Config,
}

/// Enhanced database connection with context manager support
#[cfg(feature = "python")]
#[pyclass]
pub struct PyConnection {
    inner: Arc<TokioMutex<Database>>,
    rt: Arc<Runtime>,
    connection_url: String,
    database_type: Option<crate::database::DatabaseType>,
    /// Seconds each statement may run (`timeout=`); `None` keeps the
    /// process-wide default.
    timeout: Option<f64>,
}

/// Database server information
#[cfg(feature = "python")]
#[pyclass]
pub struct PyServerInfo {
    #[pyo3(get)]
    pub version: String,
    #[pyo3(get)]
    pub database_type: String,
    #[pyo3(get)]
    pub supports_transactions: bool,
    #[pyo3(get)]
    pub supports_roles: bool,
    version_major: Option<u32>,
    version_minor: Option<u32>,
}

/// Implementation for PyServerInfo - Database server metadata
#[cfg(feature = "python")]
#[pymethods]
impl PyServerInfo {
    /// Get major version number
    #[getter]
    pub fn version_major(&self) -> Option<u32> {
        self.version_major
    }

    /// Get minor version number
    #[getter]
    pub fn version_minor(&self) -> Option<u32> {
        self.version_minor
    }

    /// Check if server supports a specific feature
    pub fn supports(&self, feature: &str) -> bool {
        match feature.to_lowercase().as_str() {
            "transactions" => self.supports_transactions,
            "roles" => self.supports_roles,
            "json" => matches!(self.database_type.as_str(), "postgres" | "mysql"),
            "schemas" => matches!(self.database_type.as_str(), "postgres" | "mysql"),
            "stored_procedures" => matches!(self.database_type.as_str(), "postgres" | "mysql"),
            _ => false,
        }
    }

    /// Get a string representation
    pub fn __str__(&self) -> String {
        format!("{} {}", self.database_type, self.version)
    }

    /// Get detailed representation
    pub fn __repr__(&self) -> String {
        format!(
            "PyServerInfo(database_type='{}', version='{}', supports_transactions={}, supports_roles={})",
            self.database_type, self.version, self.supports_transactions, self.supports_roles
        )
    }
}

/// Structured row data
#[cfg(feature = "python")]
#[pyclass(skip_from_py_object)]
#[derive(Clone)]
pub struct PyRow {
    /// `None` is a SQL NULL (Python `None`); an empty string is a string.
    data: Vec<Option<String>>,
    column_names: Vec<String>,
}

/// Result set with multiple rows
#[cfg(feature = "python")]
#[pyclass]
pub struct PyResultSet {
    rows: Vec<PyRow>,
    column_names: Vec<String>,
    row_count: usize,
    /// A limit (`default_limit`, the engine's ceiling) cut the result
    truncated: bool,
}

/// Cursor for multi-query execution
#[cfg(feature = "python")]
#[pyclass]
pub struct PyCursor {
    connection: Arc<TokioMutex<Database>>,
    rt: Arc<Runtime>,
    results: CursorResults,
    /// The connection's `timeout=`, applied to every statement.
    timeout: Option<f64>,
}

/// A result a limit cut is never silent in Python: a `UserWarning` says so
/// (`result.truncated` / `cursor.truncated` tell it afterwards).
#[cfg(feature = "python")]
fn warn_if_truncated(truncated: bool) -> PyResult<()> {
    if !truncated {
        return Ok(());
    }
    Python::attach(|py| {
        PyErr::warn(
            py,
            &py.get_type::<pyo3::exceptions::PyUserWarning>(),
            c"dbcrust: the result was cut by a limit (default_limit or the engine's own row limit): it does not hold every row the query returned; raise or disable default_limit (0), or check `truncated`",
            1,
        )
    })
}

/// Puts the process-wide query timeout back when dropped, also when the
/// statement panics (the setting must never stay at one connection's value).
#[cfg(feature = "python")]
struct RestoreQueryTimeout(u64);

#[cfg(feature = "python")]
impl Drop for RestoreQueryTimeout {
    fn drop(&mut self) {
        crate::database::set_query_timeout_seconds(self.0);
    }
}

/// Run `f` with the query timeout set to `timeout` seconds (rounded up to a
/// whole second; 0 means none; a huge value is clamped to ten years), then put
/// the previous setting back, even if `f` panics. `None` leaves the setting
/// alone. The setting is process-wide, like `--timeout`: two connections
/// running statements at the same moment from different threads share it, so
/// give every connection of such a program the same `timeout=`.
#[cfg(feature = "python")]
fn with_query_timeout<T>(timeout: Option<f64>, f: impl FnOnce() -> T) -> T {
    let Some(seconds) = timeout else {
        return f();
    };
    let _restore =
        RestoreQueryTimeout(crate::database::query_timeout().map_or(0, |limit| limit.as_secs()));
    // `as` saturates: NaN is 0 (checked on entry), 1e20 is u64::MAX
    crate::database::set_query_timeout_seconds(seconds.ceil() as u64);
    f()
}

// Define custom Python exceptions
#[cfg(feature = "python")]
use pyo3::create_exception;

// Create exception hierarchy
#[cfg(feature = "python")]
create_exception!(
    _internal,
    DbcrustError,
    pyo3::exceptions::PyException,
    "Base exception for all DBCrust errors"
);
#[cfg(feature = "python")]
create_exception!(
    _internal,
    DbcrustConnectionError,
    DbcrustError,
    "Database connection error"
);
#[cfg(feature = "python")]
create_exception!(
    _internal,
    DbcrustCommandError,
    DbcrustError,
    "Command execution error"
);
#[cfg(feature = "python")]
create_exception!(
    _internal,
    DbcrustTimeoutError,
    DbcrustCommandError,
    "A statement ran past the query timeout"
);
#[cfg(feature = "python")]
create_exception!(
    _internal,
    DbcrustConfigError,
    DbcrustError,
    "Configuration error"
);
#[cfg(feature = "python")]
create_exception!(
    _internal,
    DbcrustArgumentError,
    DbcrustError,
    "Invalid argument error"
);

/// Convert CliError to appropriate Python exception
#[cfg(feature = "python")]
fn cli_error_to_pyerr(err: crate::cli_core::CliError) -> PyErr {
    use crate::cli_core::CliError;

    match err {
        CliError::ConnectionError(msg) => DbcrustConnectionError::new_err(msg),
        CliError::CommandError(msg) => DbcrustCommandError::new_err(msg),
        CliError::ConfigError(msg) => DbcrustConfigError::new_err(msg),
        CliError::ArgumentError(msg) => DbcrustArgumentError::new_err(msg),
    }
}

/// A Python module implemented in Rust.
#[cfg(feature = "python")]
#[pymodule]
pub fn _internal(_py: Python<'_>, m: Bound<'_, PyModule>) -> PyResult<()> {
    crate::tls::install_default_crypto_provider();

    // Legacy classes (keep for backward compatibility)
    m.add_class::<PyDatabase>()?;
    m.add_class::<PyConfig>()?;

    // New enhanced API classes
    m.add_class::<PyConnection>()?;
    m.add_class::<PyServerInfo>()?;
    m.add_class::<PyRow>()?;
    m.add_class::<PyResultSet>()?;
    m.add_class::<PyCursor>()?;

    // Functions
    m.add_function(wrap_pyfunction!(run_command, &m)?)?;
    m.add_function(wrap_pyfunction!(run_cli_loop, &m)?)?;
    m.add_function(wrap_pyfunction!(py_connect, &m)?)?;
    m.add_function(wrap_pyfunction!(redact_url, &m)?)?;
    m.add_function(wrap_pyfunction!(ai_config_status, &m)?)?;
    m.add_function(wrap_pyfunction!(run_ai_investigation, &m)?)?;

    // Add custom exceptions to the module
    m.add("DbcrustError", _py.get_type::<DbcrustError>())?;
    m.add(
        "DbcrustConnectionError",
        _py.get_type::<DbcrustConnectionError>(),
    )?;
    m.add("DbcrustCommandError", _py.get_type::<DbcrustCommandError>())?;
    m.add("DbcrustTimeoutError", _py.get_type::<DbcrustTimeoutError>())?;
    m.add("DbcrustConfigError", _py.get_type::<DbcrustConfigError>())?;
    m.add(
        "DbcrustArgumentError",
        _py.get_type::<DbcrustArgumentError>(),
    )?;

    Ok(())
}

#[cfg(feature = "python")]
#[pymethods]
impl PyDatabase {
    /// Create a new PostgreSQL database connection.
    #[new]
    pub fn new(host: &str, port: u16, user: &str, password: &str, dbname: &str) -> PyResult<Self> {
        let config_val = config::Config::load(); // Renamed to avoid conflict

        let rt = Runtime::new().map_err(|e| {
            PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!(
                "Failed to create Tokio runtime: {e}"
            ))
        })?;

        let rt_arc = Arc::new(rt);
        let rt_clone = rt_arc.clone();

        let db_instance = rt_arc
            .block_on(async {
                db::Database::new(
                    host,
                    port,
                    user,
                    password,
                    dbname,
                    Some(config_val.default_limit), // Use loaded config
                    Some(config_val.expanded_display_default), // Use loaded config
                    None,                           // No SSH tunnel from Python interface yet
                )
                .await
            })
            .map_err(|e| {
                DbcrustConnectionError::new_err(format!(
                    "Failed to connect to database: {}",
                    crate::password_sanitizer::redact_error(&e)
                ))
            })?;

        Ok(PyDatabase {
            inner: Arc::new(TokioMutex::new(db_instance)),
            rt: rt_clone,
        })
    }

    /// Execute a query and return the results.
    pub fn execute(&self, query: &str) -> PyResult<Py<PyAny>> {
        let results = self
            .rt
            .block_on(async {
                let mut db = self.inner.lock().await;
                db.execute_query(query).await
            })
            .map_err(|e| statement_error("Query execution failed", &*e))?;

        Python::attach(|py| Ok(results.into_pyobject(py)?.into_any().unbind()))
    }

    /// Get connection info as a string.
    pub fn connection_info(&self) -> PyResult<String> {
        Ok(self.rt.block_on(async {
            let db = self.inner.lock().await;
            format!(
                "Connected to {} on {}:{} as {}",
                db.get_current_db(),
                db.get_host(),
                db.get_port(),
                db.get_username()
            )
        }))
    }

    /// List all databases.
    pub fn list_databases(&self) -> PyResult<Py<PyAny>> {
        let results = self
            .rt
            .block_on(async {
                let mut db = self.inner.lock().await;
                db.list_databases().await
            })
            .map_err(|e| {
                DbcrustCommandError::new_err(format!(
                    "Failed to list databases: {}",
                    crate::password_sanitizer::redact_error(&e)
                ))
            })?;

        Python::attach(|py| Ok(results.into_pyobject(py)?.into_any().unbind()))
    }

    /// List all tables.
    pub fn list_tables(&self) -> PyResult<Py<PyAny>> {
        let results = self
            .rt
            .block_on(async {
                let mut db = self.inner.lock().await;
                db.list_tables().await
            })
            .map_err(|e| {
                DbcrustCommandError::new_err(format!(
                    "Failed to list tables: {}",
                    crate::password_sanitizer::redact_error(&e)
                ))
            })?;

        Python::attach(|py| Ok(results.into_pyobject(py)?.into_any().unbind()))
    }

    /// Describe a table.
    pub fn describe_table(&self, table_name: &str) -> PyResult<Py<PyAny>> {
        let table_details = self
            .rt
            .block_on(async {
                let mut db = self.inner.lock().await;
                db.get_table_details(table_name).await
            })
            .map_err(|e| {
                DbcrustCommandError::new_err(format!(
                    "Failed to describe table: {}",
                    crate::password_sanitizer::redact_error(&e)
                ))
            })?;

        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("name", &table_details.name)?;
            dict.set_item("schema", &table_details.schema)?;
            dict.set_item("full_name", &table_details.full_name)?;

            // Convert columns to list of dicts
            let columns_list = PyList::empty(py);
            for col in &table_details.columns {
                let col_dict = PyDict::new(py);
                col_dict.set_item("name", &col.name)?;
                col_dict.set_item("data_type", &col.data_type)?;
                col_dict.set_item("collation", &col.collation)?;
                col_dict.set_item("nullable", col.nullable)?;
                col_dict.set_item("default_value", &col.default_value)?;
                columns_list.append(col_dict)?;
            }
            dict.set_item("columns", columns_list)?;

            Ok(dict.into_any().unbind())
        })
    }
}

#[cfg(feature = "python")]
impl Default for PyConfig {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "python")]
#[pymethods]
impl PyConfig {
    #[new]
    pub fn new() -> Self {
        PyConfig {
            inner: config::Config::load(),
        }
    }

    /// Get the default query limit.
    pub fn get_default_limit(&self) -> usize {
        self.inner.default_limit
    }

    /// Set the default query limit.
    pub fn set_default_limit(&mut self, limit: usize) {
        self.inner.default_limit = limit;
    }

    /// Get expanded display default setting.
    pub fn get_expanded_display_default(&self) -> bool {
        self.inner.expanded_display_default
    }

    /// Set expanded display default setting.
    pub fn set_expanded_display_default(&mut self, expanded: bool) {
        self.inner.expanded_display_default = expanded;
    }

    /// Save the configuration (documented format, comments preserved).
    pub fn save(&self) -> PyResult<()> {
        self.inner.save_with_documentation().map_err(|e| {
            DbcrustConfigError::new_err(format!(
                "Failed to save config: {}",
                crate::password_sanitizer::redact_error(&e)
            ))
        })
    }
}

/// A failed statement as the Python exception for what it is: a statement that
/// ran past the query timeout is a [`DbcrustTimeoutError`] (a
/// `DbcrustCommandError` too), anything else a plain `DbcrustCommandError`.
#[cfg(feature = "python")]
fn statement_error(context: &str, error: &(dyn std::error::Error + 'static)) -> PyErr {
    let message = format!(
        "{context}: {}",
        crate::password_sanitizer::redact_error(&error)
    );
    match crate::database::classify_failure(error) {
        crate::database::FailureKind::Timeout => DbcrustTimeoutError::new_err(message),
        _ => DbcrustCommandError::new_err(message),
    }
}

/// The configured `query_timeout_seconds` (0 = none), the default for a
/// connection that was given no `timeout=`.
#[cfg(feature = "python")]
fn configured_timeout_seconds() -> f64 {
    config::Config::load().query_timeout_seconds as f64
}

/// The error for `auto_commit=False` (the message avoids the word the Python
/// wrapper uses to tell connection failures from argument errors).
#[cfg(feature = "python")]
fn auto_commit_refused() -> PyErr {
    DbcrustArgumentError::new_err(
        "auto_commit=False is not supported: DBCrust commits every statement as it runs. \
To group statements, send BEGIN and COMMIT (or ROLLBACK) as statements in the same \
session",
    )
}

/// Implementation for PyConnection - Enhanced database connection API
#[cfg(feature = "python")]
#[pymethods]
impl PyConnection {
    /// Create a new database connection from URL
    #[new]
    pub fn new(
        connection_url: &str,
        timeout: Option<f64>,
        auto_commit: Option<bool>,
    ) -> PyResult<Self> {
        let rt = Runtime::new().map_err(|e| {
            DbcrustError::new_err(format!(
                "Failed to create Tokio runtime: {}",
                crate::password_sanitizer::redact_error(&e)
            ))
        })?;

        let rt_arc = Arc::new(rt);
        let rt_clone = rt_arc.clone();

        // Autocommit is the only mode there is: every statement is committed as
        // it runs. Say so instead of pretending to honour `auto_commit=False`
        // (callers who ask for it expect to be able to roll back).
        if auto_commit == Some(false) {
            return Err(auto_commit_refused());
        }
        if let Some(seconds) = timeout
            && (!seconds.is_finite() || seconds < 0.0)
        {
            return Err(DbcrustArgumentError::new_err(format!(
                "timeout must be a number of seconds, 0 or more (got {seconds})"
            )));
        }

        // Without `timeout=`, the configured `query_timeout_seconds` (the CLI
        // reads it at startup; a library caller never went through that)
        let timeout = timeout.or_else(|| Some(configured_timeout_seconds()));

        let db_instance = rt_arc
            .block_on(async {
                // A library, not a terminal: the caller's SELECT returns every
                // row it selects (limit 0 = none) and nothing is printed
                Database::from_url_with_mode(
                    connection_url,
                    Some(0),
                    None, // Use default expanded display
                    crate::db::FrontendMode::Library,
                )
                .await
            })
            .map_err(|e| {
                DbcrustConnectionError::new_err(format!(
                    "Failed to connect to database: {}",
                    crate::password_sanitizer::redact_error(&e)
                ))
            })?;

        // The engine the connection is really talking to (a `session://`,
        // `docker://` or file URL says nothing about it)
        let database_type = Some(db_instance.get_database_type());

        Ok(PyConnection {
            inner: Arc::new(TokioMutex::new(db_instance)),
            rt: rt_clone,
            // Never keep (or hand back to Python) a URL's password
            connection_url: crate::password_sanitizer::redact_url(connection_url),
            database_type,
            timeout,
        })
    }

    /// Context manager entry - return a reference that Python can use
    pub fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// Context manager exit
    pub fn __exit__(
        &mut self,
        _exc_type: Option<Py<PyAny>>,
        _exc_value: Option<Py<PyAny>>,
        _traceback: Option<Py<PyAny>>,
    ) -> PyResult<bool> {
        // Connection cleanup if needed
        // Return false to let exceptions propagate
        Ok(false)
    }

    /// Create a cursor for executing queries
    pub fn cursor(&self) -> PyResult<PyCursor> {
        Ok(PyCursor {
            connection: self.inner.clone(),
            rt: self.rt.clone(),
            results: CursorResults::default(),
            timeout: self.timeout,
        })
    }

    /// Get database server information
    pub fn get_server_info(&self) -> PyResult<PyServerInfo> {
        // Get real server info from the database
        let inner = self.inner.clone();
        let rt = self.rt.clone();

        let server_info = rt
            .block_on(async move {
                let db = inner.lock().await;
                db.get_database_client()
                    .ok_or("No database client available")?
                    .get_server_info()
                    .await
                    .map_err(|e| {
                        format!(
                            "Failed to get server info: {}",
                            crate::password_sanitizer::redact_error(&e)
                        )
                    })
            })
            .map_err(|e: String| PyRuntimeError::new_err(e))?;

        Ok(PyServerInfo {
            version: server_info.server_version,
            // the same stable name as `Connection.database_type`
            database_type: self
                .database_type
                .as_ref()
                .map_or_else(|| "unknown".to_string(), |t| t.family_name().to_string()),
            supports_transactions: server_info.supports_transactions,
            supports_roles: server_info.supports_roles,
            version_major: server_info.version_major.map(|v| v as u32),
            version_minor: server_info.version_minor.map(|v| v as u32),
        })
    }

    /// Execute a single query immediately (convenience method)
    pub fn execute_immediate(&self, query: &str) -> PyResult<PyResultSet> {
        let results = with_query_timeout(self.timeout, || {
            self.rt.block_on(async {
                let mut db = self.inner.lock().await;
                db.execute_query_with_info_no_column_selection(query).await
            })
        })
        .map_err(|e| statement_error("Query execution failed", &*e))?;

        // One set: its header, and its rows with NULL cells as None
        let set = CursorSet::from_display(crate::database::DisplayRows {
            rows: results.data,
            nulls: results.nulls,
            empty_columns: results.empty_columns,
            cut: results.more_rows,
        });
        let truncated = set.truncated;
        let column_names = set.columns;
        let rows: Vec<PyRow> = set
            .rows
            .into_iter()
            .map(|data| PyRow {
                data,
                column_names: column_names.clone(),
            })
            .collect();

        warn_if_truncated(truncated)?;
        Ok(PyResultSet {
            row_count: rows.len(),
            column_names,
            rows,
            truncated,
        })
    }

    /// Get connection URL (read-only), with any password or secret query
    /// value replaced by `[REDACTED]`
    #[getter]
    pub fn connection_url(&self) -> &str {
        &self.connection_url
    }

    /// Get database type
    #[getter]
    pub fn database_type(&self) -> String {
        match &self.database_type {
            Some(db_type) => db_type.family_name().to_string(),
            None => "unknown".to_string(),
        }
    }

    /// Auto-commit: always `True` — every statement is committed as it runs
    #[getter]
    pub fn auto_commit(&self) -> bool {
        true
    }

    /// Setting auto-commit to `False` is refused: there is no transaction
    /// mode to switch to
    #[setter]
    pub fn set_auto_commit(&mut self, auto_commit: bool) -> PyResult<()> {
        if auto_commit {
            Ok(())
        } else {
            Err(auto_commit_refused())
        }
    }
}

/// Cursor state that does not cross into Python.
#[cfg(feature = "python")]
impl PyCursor {
    /// Run one statement and keep its response as a set.
    fn run_statement(&self, statement: &str, context: &str) -> PyResult<CursorSet> {
        let display = with_query_timeout(self.timeout, || {
            self.rt.block_on(async {
                let mut db = self.connection.lock().await;
                db.execute_query_with_info_no_column_selection(statement)
                    .await
            })
        })
        .map_err(|e| statement_error(context, &*e))?;
        Ok(CursorSet::from_display(crate::database::DisplayRows {
            rows: display.data,
            nulls: display.nulls,
            empty_columns: display.empty_columns,
            cut: display.more_rows,
        }))
    }
}

/// Implementation for PyCursor - Multi-query execution and result navigation
#[cfg(feature = "python")]
#[pymethods]
impl PyCursor {
    /// Execute a single SQL statement; returns its number of data rows
    pub fn execute(&mut self, query: &str) -> PyResult<usize> {
        let set = self.run_statement(query, "Query execution failed")?;
        warn_if_truncated(set.truncated)?;
        let rows = set.rows.len();
        self.results.install(vec![set]);
        Ok(rows)
    }

    /// Execute multiple SQL statements separated by semicolons; returns the
    /// total number of data rows. Each statement keeps its own result set,
    /// reachable with `nextset()`. On failure the previous results stay.
    pub fn executescript(&mut self, script: &str) -> PyResult<usize> {
        let statements = {
            let db = self.rt.block_on(self.connection.lock());
            split_cursor_script(db.get_connection_info(), script)
        };

        let mut sets = Vec::with_capacity(statements.len());
        for statement in &statements {
            let set = self.run_statement(statement, "Script execution failed")?;
            warn_if_truncated(set.truncated)?;
            sets.push(set);
        }

        let total_rows = sets.iter().map(|set| set.rows.len()).sum();
        self.results.install(sets);
        Ok(total_rows)
    }

    /// Fetch the next row from current result set
    pub fn fetchone(&mut self) -> PyResult<Option<PyRow>> {
        Ok(self
            .results
            .fetch_one()
            .map(|(data, column_names)| PyRow { data, column_names }))
    }

    /// Fetch multiple rows from current result set (one by default)
    pub fn fetchmany(&mut self, size: Option<usize>) -> PyResult<Vec<PyRow>> {
        let fetch_size = size.unwrap_or(1);
        let mut rows = Vec::new();

        for _ in 0..fetch_size {
            if let Some(row) = self.fetchone()? {
                rows.push(row);
            } else {
                break;
            }
        }

        Ok(rows)
    }

    /// Fetch all remaining rows from current result set
    pub fn fetchall(&mut self) -> PyResult<Vec<PyRow>> {
        Ok(self
            .results
            .fetch_rest()
            .into_iter()
            .map(|(data, column_names)| PyRow { data, column_names })
            .collect())
    }

    /// Move to the next result set (for multi-statement queries), even if
    /// rows of the current one were not read. Returns False, changing
    /// nothing, when there is no further set.
    pub fn nextset(&mut self) -> PyResult<bool> {
        Ok(self.results.next_set())
    }

    /// Get the number of rows in current result set
    #[getter]
    pub fn rowcount(&self) -> usize {
        self.results.row_count()
    }

    /// True when a limit (`default_limit`, or the engine's own ceiling) cut
    /// the current result set: the rows held are not all the query returned
    #[getter]
    pub fn truncated(&self) -> bool {
        self.results.truncated()
    }

    /// Get column names of the current result set
    #[getter]
    pub fn description(&self) -> Vec<String> {
        self.results.description()
    }

    /// Close the cursor (cleanup)
    pub fn close(&mut self) -> PyResult<()> {
        self.results.install(Vec::new());
        Ok(())
    }
}

/// Implementation for PyRow - Individual row data
#[cfg(feature = "python")]
#[pymethods]
impl PyRow {
    /// Get data by column index (`None` for a SQL NULL)
    pub fn __getitem__(&self, index: usize) -> PyResult<Option<&str>> {
        self.data.get(index).map(|s| s.as_deref()).ok_or_else(|| {
            pyo3::exceptions::PyIndexError::new_err(format!("Index {} out of range", index))
        })
    }

    /// Get data by column name: the value (`None` for a SQL NULL). A column
    /// the row does not have raises `KeyError`, unless a default is given
    /// (`row.get("x", None)`), which is returned instead — so a typo never
    /// reads as a NULL.
    #[pyo3(signature = (column_name, *default))]
    pub fn get(
        &self,
        py: Python<'_>,
        column_name: &str,
        default: &Bound<'_, pyo3::types::PyTuple>,
    ) -> PyResult<Py<PyAny>> {
        if default.len() > 1 {
            return Err(pyo3::exceptions::PyTypeError::new_err(format!(
                "get() takes at most 2 arguments ({} given)",
                default.len() + 1
            )));
        }
        match self
            .column_names
            .iter()
            .position(|name| name == column_name)
        {
            Some(pos) => {
                let value = self.data.get(pos).and_then(|s| s.as_deref());
                Ok(value.into_pyobject(py)?.into_any().unbind())
            }
            None if default.len() == 1 => Ok(default.get_item(0)?.unbind()),
            None => Err(pyo3::exceptions::PyKeyError::new_err(format!(
                "no column named {column_name:?} (columns: {})",
                self.column_names.join(", ")
            ))),
        }
    }

    /// Get all data as a list (`None` for a SQL NULL)
    pub fn values(&self) -> Vec<Option<&str>> {
        self.data.iter().map(|s| s.as_deref()).collect()
    }

    /// Get column names
    pub fn columns(&self) -> Vec<&str> {
        self.column_names.iter().map(|s| s.as_str()).collect()
    }

    /// Number of columns
    pub fn __len__(&self) -> usize {
        self.data.len()
    }
}

/// Implementation for PyResultSet - Collection of rows
#[cfg(feature = "python")]
#[pymethods]
impl PyResultSet {
    /// Get number of rows
    #[getter]
    pub fn rowcount(&self) -> usize {
        self.row_count
    }

    /// True when a limit (`default_limit`, or the engine's own ceiling) cut
    /// the result: the rows held are not all the query returned
    #[getter]
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Get column names
    #[getter]
    pub fn columns(&self) -> Vec<&str> {
        self.column_names.iter().map(|s| s.as_str()).collect()
    }

    /// Get all rows
    pub fn rows(&self) -> Vec<PyRow> {
        self.rows.clone()
    }

    /// Get row by index
    pub fn __getitem__(&self, index: usize) -> PyResult<PyRow> {
        self.rows.get(index).cloned().ok_or_else(|| {
            pyo3::exceptions::PyIndexError::new_err(format!("Index {} out of range", index))
        })
    }

    /// Number of rows
    pub fn __len__(&self) -> usize {
        self.rows.len()
    }
}

/// Connect function - creates a PyConnection from URL with optional parameters
#[cfg(feature = "python")]
#[pyfunction]
#[pyo3(signature = (connection_url, timeout=None, auto_commit=None))]
pub fn py_connect(
    connection_url: &str,
    timeout: Option<f64>,
    auto_commit: Option<bool>,
) -> PyResult<PyConnection> {
    PyConnection::new(connection_url, timeout, auto_commit)
}

/// A connection URL with every secret masked (`user:[REDACTED]@host`, a
/// token or password in the query as `[REDACTED]`): the one redaction the
/// native side and the Python wrappers share.
#[cfg(feature = "python")]
#[pyfunction]
pub fn redact_url(connection_url: &str) -> String {
    crate::password_sanitizer::redact_url(connection_url)
}

/// Return non-secret AI configuration diagnostics for Python/Django callers.
#[cfg(feature = "python")]
#[pyfunction]
pub fn ai_config_status(py: Python<'_>) -> PyResult<Py<PyAny>> {
    let config_dir = crate::config::Config::get_config_directory().map_err(|e| {
        DbcrustConfigError::new_err(format!(
            "Failed to resolve config directory: {}",
            crate::password_sanitizer::redact_error(&e)
        ))
    })?;
    let config_path = config_dir.join("config.toml");
    let mut config = crate::config::Config::load();
    apply_python_ai_autodiscovery(&mut config);

    let dict = PyDict::new(py);
    dict.set_item("config_dir", config_dir.display().to_string())?;
    dict.set_item("config_file", config_path.display().to_string())?;
    dict.set_item("config_file_exists", config_path.exists())?;
    dict.set_item(
        "dbcrust_config_dir_env",
        std::env::var("DBCRUST_CONFIG_DIR").unwrap_or_default(),
    )?;
    #[cfg(feature = "ai")]
    let codex_auth_file = crate::ai::chatgpt_auth::codex_auth_path()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    #[cfg(not(feature = "ai"))]
    let codex_auth_file = String::new();
    dict.set_item("codex_auth_file", codex_auth_file)?;
    // Without the `ai` feature the assistant cannot run whatever the config says
    dict.set_item("compiled", cfg!(feature = "ai"))?;
    dict.set_item("enabled", cfg!(feature = "ai") && config.ai.enabled)?;
    dict.set_item("provider", &config.ai.provider)?;
    dict.set_item("model", &config.ai.model)?;
    dict.set_item("auth_method", config.ai.auth_method.to_string())?;
    dict.set_item("streaming", config.ai.streaming)?;
    dict.set_item("execution_mode", config.ai.execution_mode.to_string())?;
    Ok(dict.into_any().unbind())
}

#[cfg(all(feature = "python", not(feature = "ai")))]
fn apply_python_ai_autodiscovery(_config: &mut crate::config::Config) {}

#[cfg(all(feature = "python", feature = "ai"))]
fn apply_python_ai_autodiscovery(config: &mut crate::config::Config) {
    if config.ai.enabled || crate::ai::chatgpt_auth::codex_auth_path().is_none() {
        return;
    }

    // A Django dashboard/management-command click is already an explicit AI
    // action. If the user has a Codex/ChatGPT login mounted in the container,
    // use it directly instead of requiring a dbcrust config volume.
    config.ai.enabled = true;
    config.ai.provider = "openai".to_string();
    config.ai.auth_method = crate::ai_config::AiAuthMethod::ChatgptSubscription;
    config.ai.model = "gpt-5-codex".to_string();
}

/// Run an AI investigation against a database, optionally seeded with extra
/// context (e.g. Django models + ORM code). Returns the final analysis text.
///
/// With `agentic=true` (default) this runs the same tool-using investigation loop
/// as the REPL's `???`: the model calls read-only tools, observes results, and
/// iterates until it produces a structured analysis. With `agentic=false` it does
/// a single-shot text-to-SQL generation with the extra context prepended. Reuses
/// the on-disk AI config when present; for Django/Python calls, a mounted Codex
/// login at `~/.codex/auth.json` is enough to use ChatGPT subscription auth.
///
/// The GIL is **released** for the whole (multi-second) investigation, so a
/// caller running this in a background thread (e.g. the Django dashboard) does
/// not freeze other Python threads. Progress is silent by default (programmatic
/// callers get a clean return value); set `progress_path` to tail the agent's
/// narration from a file, or `stdout_progress=True` to print it (the management
/// command does this).
#[cfg(feature = "python")]
#[pyfunction]
#[pyo3(signature = (connection_url, question, django_context, agentic=true, max_iterations=None, progress_path=None, stdout_progress=false))]
pub fn run_ai_investigation(
    py: Python<'_>,
    connection_url: String,
    question: String,
    django_context: String,
    agentic: bool,
    max_iterations: Option<usize>,
    progress_path: Option<String>,
    stdout_progress: bool,
) -> PyResult<String> {
    // Without the `ai` feature the name stays importable (python/dbcrust and
    // the Django toolkit import it) and answers with the usual message.
    #[cfg(not(feature = "ai"))]
    {
        let _ = (
            py,
            connection_url,
            question,
            django_context,
            agentic,
            max_iterations,
            progress_path,
            stdout_progress,
        );
        Err(DbcrustError::new_err(
            crate::features::FeatureNotCompiled::Ai.to_string(),
        ))
    }
    #[cfg(feature = "ai")]
    run_ai_investigation_impl(
        py,
        connection_url,
        question,
        django_context,
        agentic,
        max_iterations,
        progress_path,
        stdout_progress,
    )
}

#[cfg(all(feature = "python", feature = "ai"))]
#[allow(clippy::too_many_arguments)]
fn run_ai_investigation_impl(
    py: Python<'_>,
    connection_url: String,
    question: String,
    django_context: String,
    agentic: bool,
    max_iterations: Option<usize>,
    progress_path: Option<String>,
    stdout_progress: bool,
) -> PyResult<String> {
    // Release the GIL: the investigation is all Rust (genai HTTP + DB) and takes
    // many seconds; holding the GIL would block every other Python thread,
    // including the dashboard's polling requests. Errors are plain Strings here
    // (no PyErr without the GIL) and mapped back to a Python exception after.
    let result: Result<String, String> = py.detach(move || {
        let rt = Runtime::new().map_err(|e| format!("Failed to create Tokio runtime: {}", crate::password_sanitizer::redact_error(&e)))?;

        rt.block_on(async move {
            let mut config = crate::config::Config::load();
            apply_python_ai_autodiscovery(&mut config);
            if !config.ai.enabled {
                let config_path = crate::config::Config::get_config_file_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|_| "<unknown config path>".to_string());
                return Err(format!(
                    "AI assistant is disabled in {config_path}. If `dbcrust` shows AI enabled, the Django/Python process is using a different config directory (often a different HOME, Docker container, or service user). Set DBCRUST_CONFIG_DIR to the CLI config directory, or mount ~/.codex/auth.json into the Django user's home to use your ChatGPT subscription without a dbcrust config volume."
                ));
            }

            let extra = if django_context.trim().is_empty() {
                None
            } else {
                Some(django_context.as_str())
            };

            // Gui frontend mode: headless/background use — no interactive terminal
            // UI (column selection) and no stdout status banners that would leak
            // into Django logs.
            let mut database = crate::db::Database::from_url_with_mode(
                &connection_url,
                None,
                None,
                crate::db::FrontendMode::Gui,
            )
            .await
            .map_err(|e| format!("Failed to connect: {}", crate::password_sanitizer::redact_error(&e)))?;
            let db_type = database.get_database_type();

            let progress: Box<dyn crate::ai::agent::ProgressSink> = match &progress_path {
                Some(path) => Box::new(crate::ai::agent::FileProgress::new(path.clone())),
                None if stdout_progress => Box::new(crate::ai::agent::StdoutProgress),
                // Silent by default so programmatic callers don't emit traces.
                None => Box::new(crate::ai::agent::NoOpProgress),
            };

            if agentic {
                let seed = crate::ai::schema_context::build_agent_seed_context(&mut database).await;
                let system_prompt = crate::ai::prompt_templates::build_agentic_system_prompt(
                    &db_type, &seed, extra,
                );

                let db_arc = std::sync::Arc::new(std::sync::Mutex::new(database));
                let interrupt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let max_iters = max_iterations.unwrap_or(config.ai.agentic_max_iterations);
                let executor = crate::ai::agent::DbToolExecutor::new(
                    db_arc.clone(),
                    interrupt.clone(),
                    config.ai.agentic_max_rows_per_tool,
                );

                // No session here — the question is the lone user message.
                let messages = vec![(crate::ai::MessageRole::User, question.clone())];
                crate::ai::agent::run_agent(
                    &config.ai,
                    &system_prompt,
                    &messages,
                    max_iters,
                    &executor,
                    progress.as_ref(),
                    &interrupt,
                )
                .await
                .map_err(|e| format!("AI investigation failed: {}", crate::password_sanitizer::redact_error(&e)))
            } else {
                // Single-shot: build the full schema context and prepend the extra context.
                let (schema_ctx, _cacheable) = crate::ai::schema_context::build_schema_context(
                    &mut database,
                    &question,
                    config.ai.max_schema_tables,
                )
                .await;
                let combined = match extra {
                    Some(ctx) => format!("{ctx}\n\n{schema_ctx}"),
                    None => schema_ctx,
                };
                let system_prompt =
                    crate::ai::prompt_templates::build_system_prompt(&db_type, &combined);
                let messages = vec![(crate::ai::MessageRole::User, question.to_string())];
                let resp = crate::ai::generate(&config.ai, &system_prompt, &messages)
                    .await
                    .map_err(|e| format!("AI generation failed: {}", crate::password_sanitizer::redact_error(&e)))?;
                Ok(crate::ai::streaming::extract_sql(&resp.content))
            }
        })
    });

    result.map_err(DbcrustError::new_err)
}

/// Python function to run a command using the new unified CLI system
/// Returns the exit code (0 for success, non-zero for controlled exits)
#[cfg(feature = "python")]
#[pyfunction]
pub fn run_command(args: Vec<String>) -> PyResult<i32> {
    let rt = Runtime::new().map_err(|e| {
        DbcrustError::new_err(format!(
            "Failed to create Tokio runtime: {}",
            crate::password_sanitizer::redact_error(&e)
        ))
    })?;

    rt.block_on(run_main_cli_workflow(args))
}

/// Python function to run the interactive CLI loop
/// Returns the exit code (0 for success, non-zero for controlled exits)
#[cfg(feature = "python")]
#[pyfunction]
pub fn run_cli_loop(connection_url: Option<String>) -> PyResult<i32> {
    crate::tls::install_default_crypto_provider();
    let rt = Runtime::new().map_err(|e| {
        DbcrustError::new_err(format!(
            "Failed to create Tokio runtime: {}",
            crate::password_sanitizer::redact_error(&e)
        ))
    })?;

    rt.block_on(async {
        match connection_url {
            Some(url) => run_interactive_cli(&url).await.map(|_| 0),
            None => Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Connection URL is required for interactive mode",
            )) as Box<dyn std::error::Error>),
        }
    })
    .map_err(|e| {
        DbcrustArgumentError::new_err(format!(
            "Interactive CLI failed: {}",
            crate::password_sanitizer::redact_error(&e)
        ))
    })
}

/// Unified CLI workflow using CliCore - provides 100% feature parity with Rust CLI
#[cfg(feature = "python")]
async fn run_main_cli_workflow(args: Vec<String>) -> PyResult<i32> {
    use crate::cli::{Args, ParseExit};

    // Store the original args for shell completion generation
    let original_args = args.clone();

    // Parse arguments (argv-order aware for interleaved -c/-f sources)
    let args = match Args::parse_from_argv(args) {
        Ok(args) => args,
        // --help, --version, and shell-completion replies go to stdout
        Err(ParseExit::Output(text)) => {
            print!("{text}");
            return Ok(0);
        }
        Err(e @ ParseExit::Usage(_)) => {
            return Err(DbcrustArgumentError::new_err(format!(
                "Error parsing arguments: {}",
                crate::password_sanitizer::redact_error(&e)
            )));
        }
    };

    // Use CliCore for all functionality - this provides 100% feature parity
    match crate::cli_core::CliCore::run_with_args_and_original(args, Some(original_args)).await {
        Ok(exit_code) => Ok(exit_code),
        Err(e) => Err(cli_error_to_pyerr(e)),
    }
}

/// Interactive mode for Python (replicates main.rs interactive mode)
/// Run the interactive CLI with full connection URL handling
#[cfg(feature = "python")]
pub async fn run_interactive_cli(url: &str) -> Result<(), Box<dyn std::error::Error>> {
    use crate::cli::Args;
    use crate::cli_core::CliCore;

    // Create Args structure with the connection URL
    let args = Args {
        connection_url: Some(url.to_string()),
        command: Vec::new(),
        file: Vec::new(),
        ssh_tunnel: None,
        completions: None,
        update: false,
        format: None,
        read_only: None,
        timeout: None,
        max_rows: None,
        no_input: false,
        ordered_sources: Vec::new(),
        subcommand: None,
    };

    // Run the CLI with the constructed args
    CliCore::run_with_args(args).await.map(|_| ()).map_err(|e| {
        Box::new(std::io::Error::other(format!(
            "CLI execution failed: {}",
            crate::password_sanitizer::redact_error(&e)
        ))) as Box<dyn std::error::Error>
    })
}

#[cfg(all(test, feature = "python", feature = "sqlite"))]
mod cursor_tests {
    use super::*;

    /// `PyRow.get(column)` as Python sees it: the value, or `KeyError`.
    fn row_get(row: &PyRow, column: &str) -> PyResult<Option<String>> {
        Python::attach(|py| {
            let none = pyo3::types::PyTuple::empty(py);
            row.get(py, column, &none)?.extract::<Option<String>>(py)
        })
    }

    /// An unknown column raises `KeyError` instead of reading as NULL; an
    /// explicit default is returned for it, and a NULL column is still None.
    #[test]
    fn row_get_raises_key_error_for_an_unknown_column() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor.execute("SELECT NULL AS n, 7 AS seven").unwrap();
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(row_get(&row, "n").unwrap(), None);
        assert_eq!(row_get(&row, "seven").unwrap().as_deref(), Some("7"));
        let error = row_get(&row, "sevn").unwrap_err();
        Python::attach(|py| {
            assert!(error.is_instance_of::<pyo3::exceptions::PyKeyError>(py));
            // with a default
            let default = pyo3::types::PyTuple::new(py, ["fallback"]).unwrap();
            let value = row.get(py, "sevn", &default).unwrap();
            assert_eq!(value.extract::<String>(py).unwrap(), "fallback");
        });
    }

    /// A statement past the timeout raises `DbcrustTimeoutError`, which is a
    /// `DbcrustCommandError` too; any other failure is a plain
    /// `DbcrustCommandError`.
    #[test]
    fn a_timeout_is_its_own_exception_class() {
        let (_dir, connection) = connect_file("timeout_class.db", Some(1.0));
        let slow = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
                    SELECT count(*) FROM r WHERE n < 0";
        let error = connection.execute_immediate(slow).err().expect("timed out");
        Python::attach(|py| {
            assert!(error.is_instance_of::<DbcrustTimeoutError>(py), "{error}");
            assert!(error.is_instance_of::<DbcrustCommandError>(py), "{error}");
        });
        let mut cursor = connection.cursor().unwrap();
        let error = cursor.execute(slow).expect_err("timed out");
        Python::attach(|py| assert!(error.is_instance_of::<DbcrustTimeoutError>(py), "{error}"));
        let error = connection
            .execute_immediate("SELEC nonsense")
            .err()
            .expect("syntax error");
        Python::attach(|py| {
            assert!(error.is_instance_of::<DbcrustCommandError>(py));
            assert!(!error.is_instance_of::<DbcrustTimeoutError>(py));
        });
    }

    /// Without `timeout=` a connection uses the configured
    /// `query_timeout_seconds`; an explicit 0 means none; absurd values do
    /// not panic and the process-wide setting is restored afterwards.
    #[test]
    fn the_default_timeout_is_the_configured_one() {
        let default = config::Config::load().query_timeout_seconds as f64;
        let (_dir, connection) = connect_file("default_timeout.db", None);
        assert_eq!(connection.timeout, Some(default));
        let (_dir, connection) = connect_file("zero_timeout.db", Some(0.0));
        assert_eq!(connection.timeout, Some(0.0));

        for huge in [1e20, f64::MAX] {
            let (_dir, connection) = connect_file("huge_timeout.db", Some(huge));
            let rows = connection.execute_immediate("SELECT 1 AS one").unwrap();
            assert_eq!(rows.row_count, 1);
        }
        assert_eq!(
            crate::database::query_timeout().map(|d| d.as_secs()),
            Some(default as u64).filter(|seconds| *seconds > 0)
        );
    }

    /// The setting comes back even when the statement panics.
    #[test]
    fn the_timeout_is_restored_after_a_panic() {
        let before = crate::database::query_timeout();
        let unwound = std::panic::catch_unwind(|| {
            with_query_timeout(Some(3.0), || panic!("boom"));
        });
        assert!(unwound.is_err());
        assert_eq!(crate::database::query_timeout(), before);
    }
    /// A cursor over a real (empty) SQLite file; the file lives as long as the guard.
    fn sqlite_cursor() -> (tempfile::TempDir, PyCursor) {
        // The bindings build with `extension-module`, which has no
        // interpreter of its own; tests start the one they link against.
        Python::initialize();
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("cursor.db");
        std::fs::File::create(&path).expect("create database file");
        let url = format!("sqlite://{}", path.display());
        let connection = PyConnection::new(&url, None, None).expect("connect");
        (dir, connection.cursor().expect("cursor"))
    }

    /// A row read before `nextset` keeps the columns it was read with.
    #[test]
    fn rows_keep_the_columns_of_their_own_set() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor.results.install(vec![
            CursorSet {
                columns: vec!["a".into()],
                rows: vec![vec![Some("1".into())]],
                truncated: false,
            },
            CursorSet {
                columns: vec!["b".into(), "c".into()],
                rows: vec![vec![Some("3".into()), Some("4".into())]],
                truncated: false,
            },
        ]);
        let first = cursor.fetchone().unwrap().unwrap();
        assert!(cursor.nextset().unwrap());
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(first.columns(), vec!["a"]);
        assert_eq!(row.columns(), vec!["b", "c"]);
        assert_eq!(row_get(&row, "c").unwrap().as_deref(), Some("4"));
        // A column of the other set is not a NULL: it is an unknown column
        assert!(row_get(&row, "a").is_err());
        assert_eq!(row.__getitem__(1).unwrap(), Some("4"));
        assert_eq!(cursor.fetchmany(None).unwrap().len(), 0);
    }

    #[test]
    fn sqlite_script_keeps_one_set_per_statement() {
        let (_dir, mut cursor) = sqlite_cursor();
        let total = cursor
            .executescript("SELECT 1 AS a UNION ALL SELECT 2; SELECT 3 AS b, 4 AS c;")
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(cursor.results.set_count(), 2);
        assert_eq!(cursor.description(), vec!["a"]);
        let first = cursor.fetchone().unwrap().unwrap();
        assert_eq!(row_get(&first, "a").unwrap().as_deref(), Some("1"));
        assert!(cursor.nextset().unwrap());
        assert_eq!(cursor.description(), vec!["b", "c"]);
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(row_get(&row, "c").unwrap().as_deref(), Some("4"));
        assert_eq!(row_get(&first, "a").unwrap().as_deref(), Some("1"));
        assert!(!cursor.nextset().unwrap());
    }

    #[test]
    fn quoted_semicolon_does_not_create_a_phantom_set() {
        let (_dir, mut cursor) = sqlite_cursor();
        assert_eq!(cursor.executescript("SELECT 'a;b' AS a").unwrap(), 1);
        assert_eq!(cursor.results.set_count(), 1);
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(row.values(), vec![Some("a;b")]);
    }

    #[test]
    fn execute_after_script_replaces_everything_and_rewinds() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor
            .executescript("SELECT 1 AS a; SELECT 2 AS b")
            .unwrap();
        assert!(cursor.nextset().unwrap());
        assert_eq!(cursor.execute("SELECT 7 AS z").unwrap(), 1);
        assert_eq!(cursor.results.set_count(), 1);
        assert_eq!(cursor.description(), vec!["z"]);
        assert!(!cursor.nextset().unwrap());
        assert_eq!(
            cursor.fetchone().unwrap().unwrap().values(),
            vec![Some("7")]
        );
    }

    #[test]
    fn empty_script_clears_results_and_close_empties_the_cursor() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor.execute("SELECT 1 AS a").unwrap();
        assert_eq!(cursor.executescript("  ;  ").unwrap(), 0);
        assert!(cursor.results.set_count() == 0);
        assert!(cursor.description().is_empty());
        assert_eq!(cursor.rowcount(), 0);
        assert!(cursor.fetchone().unwrap().is_none());
        assert!(!cursor.nextset().unwrap());

        cursor.execute("SELECT 1 AS a").unwrap();
        cursor.close().unwrap();
        assert!(cursor.results.set_count() == 0);
        assert_eq!(
            (cursor.results.set_count(), cursor.results.position()),
            (0, 0)
        );
        assert!(cursor.description().is_empty());
    }

    #[test]
    fn failing_script_keeps_the_previous_results() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor.execute("SELECT 1 AS a UNION ALL SELECT 2").unwrap();
        cursor.fetchone().unwrap();
        assert!(
            cursor
                .executescript("SELECT 5 AS z; SELECT * FROM missing_table")
                .is_err()
        );
        assert_eq!(cursor.description(), vec!["a"]);
        assert_eq!(cursor.results.position(), 1);
        assert_eq!(
            cursor.fetchone().unwrap().unwrap().values(),
            vec![Some("2")]
        );
    }

    /// A SQL NULL is `None`; an empty string and the text NULL stay strings.
    #[test]
    fn sql_null_is_none_and_look_alikes_are_strings() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor
            .execute("SELECT NULL AS n, '' AS e, 'NULL' AS t, '\\N' AS s, 0 AS z")
            .unwrap();
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(
            row.values(),
            vec![None, Some(""), Some("NULL"), Some("\\N"), Some("0")]
        );
        assert_eq!(row.__getitem__(0).unwrap(), None);
        assert_eq!(row_get(&row, "n").unwrap().as_deref(), None);
        assert_eq!(row_get(&row, "e").unwrap().as_deref(), Some(""));
    }

    fn connect_file(name: &str, timeout: Option<f64>) -> (tempfile::TempDir, PyConnection) {
        Python::initialize();
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        std::fs::File::create(&path).expect("create database file");
        let url = format!("sqlite://{}", path.display());
        let connection = PyConnection::new(&url, timeout, None).expect("connect");
        (dir, connection)
    }

    /// `dbcrust.redact_url` is the native redaction: no password, no token.
    #[test]
    fn redact_url_masks_the_password_and_the_token() {
        let shown = redact_url(
            "postgres://app:hunter2hunter2@db.example.com/shop?authToken=tok-0987654321&sslmode=require",
        );
        assert!(!shown.contains("hunter2hunter2"), "{shown}");
        assert!(!shown.contains("tok-0987654321"), "{shown}");
        assert!(
            shown.contains("db.example.com") && shown.contains("sslmode=require"),
            "{shown}"
        );
    }

    /// A connection has no row limit of its own (limit 0): every row comes
    /// and nothing is `truncated`, on the result set and on the cursor.
    /// (What an engine's own ceiling cuts is flagged by the same attribute;
    /// `cursor_results` tests that part, since no SQLite ceiling is small.)
    #[test]
    fn a_connection_without_a_limit_returns_every_row_untruncated() {
        let (_dir, connection) = connect_file("all.db", None);
        connection
            .execute_immediate(
                "CREATE TABLE n AS WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL \
                 SELECT i + 1 FROM c WHERE i < 12000) SELECT i FROM c",
            )
            .unwrap();
        let all = connection.execute_immediate("SELECT i FROM n").unwrap();
        assert_eq!(all.rowcount(), 12_000);
        assert!(!all.truncated());
        let mut cursor = connection.cursor().unwrap();
        assert_eq!(cursor.execute("SELECT i FROM n").unwrap(), 12_000);
        assert!(!cursor.truncated());
        assert_eq!(cursor.fetchall().unwrap().len(), 12_000);
    }

    /// One connection is one session: `BEGIN … ROLLBACK` and `BEGIN … COMMIT`
    /// sent as statements really group them, and a temp table survives.
    #[test]
    fn a_connection_is_one_session_with_real_transactions() {
        let (_dir, connection) = connect_file("session.db", None);
        connection
            .execute_immediate("CREATE TABLE t (id INTEGER)")
            .unwrap();
        connection.execute_immediate("BEGIN").unwrap();
        connection
            .execute_immediate("INSERT INTO t VALUES (1)")
            .unwrap();
        connection.execute_immediate("ROLLBACK").unwrap();
        assert_eq!(
            connection
                .execute_immediate("SELECT count(*) AS n FROM t")
                .unwrap()
                .row_count,
            1
        );
        let mut cursor = connection.cursor().unwrap();
        cursor.execute("SELECT count(*) AS n FROM t").unwrap();
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(row_get(&row, "n").unwrap().as_deref(), Some("0"));

        connection.execute_immediate("BEGIN").unwrap();
        connection
            .execute_immediate("INSERT INTO t VALUES (2)")
            .unwrap();
        connection.execute_immediate("COMMIT").unwrap();
        cursor.execute("SELECT count(*) AS n FROM t").unwrap();
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(row_get(&row, "n").unwrap().as_deref(), Some("1"));
    }

    /// `auto_commit=False` is an error (constructor and setter), never a
    /// silently ignored setting; `True` (and nothing) is what there is.
    #[test]
    fn auto_commit_false_is_refused() {
        Python::initialize();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ac.db");
        std::fs::File::create(&path).unwrap();
        let url = format!("sqlite://{}", path.display());

        let refused = PyConnection::new(&url, None, Some(false))
            .err()
            .expect("refused");
        let message = refused.to_string();
        assert!(
            message.contains("auto_commit=False is not supported"),
            "{message}"
        );
        assert!(
            !message.to_lowercase().contains("connect"),
            "the Python wrapper files messages containing 'connect' under connection errors: {message}"
        );

        let mut connection = PyConnection::new(&url, None, Some(true)).unwrap();
        assert!(connection.auto_commit());
        assert!(connection.set_auto_commit(true).is_ok());
        assert!(connection.set_auto_commit(false).is_err());
        assert!(connection.auto_commit());
    }

    /// The Python API never adds a LIMIT: a SELECT returns all its rows (the
    /// CLI's automatic limit of 100 stays on the CLI).
    #[test]
    fn python_queries_have_no_automatic_limit() {
        let (_dir, connection) = connect_file("limit.db", None);
        connection
            .execute_immediate("CREATE TABLE nums (n INTEGER)")
            .unwrap();
        connection
            .execute_immediate(
                "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 250) \
                 INSERT INTO nums SELECT n FROM c",
            )
            .unwrap();
        let result = connection.execute_immediate("SELECT n FROM nums").unwrap();
        assert_eq!(result.row_count, 250);
        let mut cursor = connection.cursor().unwrap();
        assert_eq!(cursor.execute("SELECT n FROM nums").unwrap(), 250);
    }

    /// `timeout=` is a per-statement deadline: a CPU-bound statement stops
    /// with a timeout error, then the connection works again.
    #[test]
    fn timeout_applies_to_queries() {
        let (_dir, connection) = connect_file("timeout.db", Some(1.0));
        let started = std::time::Instant::now();
        let error = connection
            .execute_immediate(
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
                 SELECT count(*) FROM r WHERE n < 0",
            )
            .err()
            .expect("timed out");
        assert!(error.to_string().contains("timed out after 1s"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        // the same applies through a cursor, and the connection still works
        let mut cursor = connection.cursor().unwrap();
        assert_eq!(cursor.execute("SELECT 1 AS one").unwrap(), 1);
        // and the previous process-wide setting is back
        assert_eq!(
            crate::database::query_timeout(),
            Some(std::time::Duration::from_secs(30))
        );
    }

    #[test]
    fn a_negative_timeout_is_an_argument_error() {
        Python::initialize();
        let error = PyConnection::new("sqlite:///nowhere.db", Some(-1.0), None)
            .err()
            .expect("refused");
        assert!(error.to_string().contains("timeout must be"), "{error}");
    }

    /// `database_type` names the engine really connected to, not a guess from
    /// the URL prefix (which only knew three schemes).
    #[test]
    fn database_type_is_the_engine_in_use() {
        let (_dir, connection) = connect_file("type.db", None);
        assert_eq!(connection.database_type(), "sqlite");

        Python::initialize();
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("data.csv");
        std::fs::write(&csv, "a,b\n1,2\n").unwrap();
        let connection =
            PyConnection::new(&format!("csv://{}", csv.display()), None, None).unwrap();
        assert_eq!(connection.database_type(), "csv");

        let memory = PyConnection::new("sqlite://:memory:", None, None).unwrap();
        assert_eq!(memory.database_type(), "sqlite");
        let rows = memory.execute_immediate("SELECT 1 AS one").unwrap();
        assert_eq!(rows.row_count, 1);
    }

    #[test]
    fn execute_immediate_carries_nulls_too() {
        Python::initialize();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("immediate.db");
        std::fs::File::create(&path).unwrap();
        let connection =
            PyConnection::new(&format!("sqlite://{}", path.display()), None, None).unwrap();
        let result = connection
            .execute_immediate("SELECT NULL AS n, '' AS e")
            .unwrap();
        assert_eq!(result.rows[0].values(), vec![None, Some("")]);
    }
}
