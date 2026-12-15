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
pub mod drivers; // Driver registry: engine -> client factory, compiled-in connectors
#[cfg(feature = "explain-tui")]
pub mod explain_tui;
pub mod highlighter;
pub mod history_manager; // Per-session command history management
pub mod log_filter; // `tracing` filter strings (genai always off)
pub mod logging;
pub mod named_queries;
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
    explain_plan, format, geojson_display, json_display, model, mongodb_command, mongodb_sql,
    options, output_format, password_sanitizer, performance_analyzer, redis_command,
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
    auto_commit: bool,
    // Reserved for future use: connection timeout configuration
    #[allow(dead_code)]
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
            "json" => matches!(self.database_type.as_str(), "PostgreSQL" | "MySQL"),
            "schemas" => matches!(self.database_type.as_str(), "PostgreSQL" | "MySQL"),
            "stored_procedures" => matches!(self.database_type.as_str(), "PostgreSQL" | "MySQL"),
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
    data: Vec<String>,
    column_names: Vec<String>,
}

/// Result set with multiple rows
#[cfg(feature = "python")]
#[pyclass]
pub struct PyResultSet {
    rows: Vec<PyRow>,
    column_names: Vec<String>,
    row_count: usize,
}

/// Cursor for multi-query execution
#[cfg(feature = "python")]
#[pyclass]
pub struct PyCursor {
    connection: Arc<TokioMutex<Database>>,
    rt: Arc<Runtime>,
    results: Vec<CursorSet>,
    current_result_index: usize,
    current_row_index: usize,
}

/// One statement's response as the cursor keeps it: its own header and its
/// own data rows, so `nextset` can switch both together.
#[cfg(feature = "python")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CursorSet {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

#[cfg(feature = "python")]
impl CursorSet {
    /// Split a display result (header row first, then data rows) into its
    /// two parts. An empty response is a set with no columns and no rows.
    fn from_display(display: Vec<Vec<String>>) -> Self {
        let mut records = display.into_iter();
        let columns = records.next().unwrap_or_default();
        Self {
            columns,
            rows: records.collect(),
        }
    }
}

/// The statements of a script, split the way the CLI splits its own: SQL on
/// top-level semicolons (quotes and comments respected), the line-oriented
/// languages by their own splitters, and engines whose query language is not
/// SQL as one statement.
#[cfg(feature = "python")]
fn split_cursor_script(
    info: Option<&crate::database::ConnectionInfo>,
    script: &str,
) -> Vec<String> {
    use crate::database::{DatabaseType, InfluxLanguage};
    let Some(info) = info else {
        return crate::sql_buffer::split_statements(script);
    };
    match info.database_type {
        DatabaseType::Redis => crate::redis_command::split_script(script),
        DatabaseType::S3 => crate::s3_command::split_script(script),
        DatabaseType::DynamoDB => crate::dynamodb_command::split_script(script),
        DatabaseType::CloudWatchLogs => crate::cloudwatch_command::split_script(script),
        DatabaseType::MongoDB | DatabaseType::Elasticsearch | DatabaseType::WhiteDragon => {
            vec![script.to_string()]
        }
        DatabaseType::InfluxDB
            if InfluxLanguage::from_options(&info.options) == InfluxLanguage::Flux =>
        {
            vec![script.to_string()]
        }
        _ => crate::sql_buffer::split_statements(script),
    }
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
    m.add_function(wrap_pyfunction!(ai_config_status, &m)?)?;
    m.add_function(wrap_pyfunction!(run_ai_investigation, &m)?)?;

    // Add custom exceptions to the module
    m.add("DbcrustError", _py.get_type::<DbcrustError>())?;
    m.add(
        "DbcrustConnectionError",
        _py.get_type::<DbcrustConnectionError>(),
    )?;
    m.add("DbcrustCommandError", _py.get_type::<DbcrustCommandError>())?;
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
            .map_err(|e| {
                DbcrustCommandError::new_err(format!(
                    "Query execution failed: {}",
                    crate::password_sanitizer::redact_error(&e)
                ))
            })?;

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

        let db_instance = rt_arc
            .block_on(async {
                Database::from_url(
                    connection_url,
                    None, // Use default limit
                    None, // Use default expanded display
                )
                .await
            })
            .map_err(|e| {
                DbcrustConnectionError::new_err(format!(
                    "Failed to connect to database: {}",
                    crate::password_sanitizer::redact_error(&e)
                ))
            })?;

        // Detect database type from URL
        let database_type = if connection_url.starts_with("postgres://")
            || connection_url.starts_with("postgresql://")
        {
            Some(crate::database::DatabaseType::PostgreSQL)
        } else if connection_url.starts_with("mysql://") {
            Some(crate::database::DatabaseType::MySQL)
        } else if connection_url.starts_with("sqlite://") {
            Some(crate::database::DatabaseType::SQLite)
        } else {
            None
        };

        Ok(PyConnection {
            inner: Arc::new(TokioMutex::new(db_instance)),
            rt: rt_clone,
            // Never keep (or hand back to Python) a URL's password
            connection_url: crate::password_sanitizer::redact_url(connection_url),
            database_type,
            auto_commit: auto_commit.unwrap_or(true),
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
            results: Vec::new(),
            current_result_index: 0,
            current_row_index: 0,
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
            database_type: server_info.server_type,
            supports_transactions: server_info.supports_transactions,
            supports_roles: server_info.supports_roles,
            version_major: server_info.version_major.map(|v| v as u32),
            version_minor: server_info.version_minor.map(|v| v as u32),
        })
    }

    /// Execute a single query immediately (convenience method)
    pub fn execute_immediate(&self, query: &str) -> PyResult<PyResultSet> {
        let results = self
            .rt
            .block_on(async {
                let mut db = self.inner.lock().await;
                db.execute_query(query).await
            })
            .map_err(|e| {
                DbcrustCommandError::new_err(format!(
                    "Query execution failed: {}",
                    crate::password_sanitizer::redact_error(&e)
                ))
            })?;

        // Extract column names and data rows
        if results.is_empty() {
            return Ok(PyResultSet {
                row_count: 0,
                column_names: vec![],
                rows: vec![],
            });
        }

        // First row contains column names
        let column_names = results[0].clone();

        // Convert data rows to PyRow objects (skip header row)
        let rows: Vec<PyRow> = if results.len() > 1 {
            results[1..]
                .iter()
                .map(|row_data| PyRow {
                    data: row_data.clone(),
                    column_names: column_names.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };

        Ok(PyResultSet {
            row_count: rows.len(),
            column_names,
            rows,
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
            Some(db_type) => format!("{:?}", db_type),
            None => "Unknown".to_string(),
        }
    }

    /// Get auto-commit setting
    #[getter]
    pub fn auto_commit(&self) -> bool {
        self.auto_commit
    }

    /// Set auto-commit setting
    #[setter]
    pub fn set_auto_commit(&mut self, auto_commit: bool) {
        self.auto_commit = auto_commit;
    }
}

/// Cursor state that does not cross into Python.
#[cfg(feature = "python")]
impl PyCursor {
    /// The set `fetch*`, `description` and `rowcount` read, if any.
    fn current_set(&self) -> Option<&CursorSet> {
        self.results.get(self.current_result_index)
    }

    /// Replace the cursor's results and rewind it.
    fn install(&mut self, sets: Vec<CursorSet>) {
        self.results = sets;
        self.current_result_index = 0;
        self.current_row_index = 0;
    }

    /// Run one statement and keep its response as a set.
    fn run_statement(&self, statement: &str, context: &str) -> PyResult<CursorSet> {
        let display = self
            .rt
            .block_on(async {
                let mut db = self.connection.lock().await;
                db.execute_query(statement).await
            })
            .map_err(|e| {
                DbcrustCommandError::new_err(format!(
                    "{context}: {}",
                    crate::password_sanitizer::redact_error(&e)
                ))
            })?;
        Ok(CursorSet::from_display(display))
    }
}

/// Implementation for PyCursor - Multi-query execution and result navigation
#[cfg(feature = "python")]
#[pymethods]
impl PyCursor {
    /// Execute a single SQL statement; returns its number of data rows
    pub fn execute(&mut self, query: &str) -> PyResult<usize> {
        let set = self.run_statement(query, "Query execution failed")?;
        let rows = set.rows.len();
        self.install(vec![set]);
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
            sets.push(self.run_statement(statement, "Script execution failed")?);
        }

        let total_rows = sets.iter().map(|set| set.rows.len()).sum();
        self.install(sets);
        Ok(total_rows)
    }

    /// Fetch the next row from current result set
    pub fn fetchone(&mut self) -> PyResult<Option<PyRow>> {
        let row_index = self.current_row_index;
        let Some(set) = self.current_set() else {
            return Ok(None);
        };
        let Some(data) = set.rows.get(row_index) else {
            return Ok(None);
        };
        let row = PyRow {
            data: data.clone(),
            column_names: set.columns.clone(),
        };
        self.current_row_index += 1;
        Ok(Some(row))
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
        let row_index = self.current_row_index;
        let Some(set) = self.current_set() else {
            return Ok(Vec::new());
        };
        let rows: Vec<PyRow> = set
            .rows
            .iter()
            .skip(row_index)
            .map(|data| PyRow {
                data: data.clone(),
                column_names: set.columns.clone(),
            })
            .collect();
        self.current_row_index = set.rows.len();
        Ok(rows)
    }

    /// Move to the next result set (for multi-statement queries), even if
    /// rows of the current one were not read. Returns False, changing
    /// nothing, when there is no further set.
    pub fn nextset(&mut self) -> PyResult<bool> {
        if self.current_result_index + 1 < self.results.len() {
            self.current_result_index += 1;
            self.current_row_index = 0;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Get the number of rows in current result set
    #[getter]
    pub fn rowcount(&self) -> usize {
        self.current_set().map_or(0, |set| set.rows.len())
    }

    /// Get column names of the current result set
    #[getter]
    pub fn description(&self) -> Vec<String> {
        self.current_set()
            .map(|set| set.columns.clone())
            .unwrap_or_default()
    }

    /// Close the cursor (cleanup)
    pub fn close(&mut self) -> PyResult<()> {
        self.install(Vec::new());
        Ok(())
    }
}

/// Implementation for PyRow - Individual row data
#[cfg(feature = "python")]
#[pymethods]
impl PyRow {
    /// Get data by column index
    pub fn __getitem__(&self, index: usize) -> PyResult<&str> {
        self.data.get(index).map(|s| s.as_str()).ok_or_else(|| {
            pyo3::exceptions::PyIndexError::new_err(format!("Index {} out of range", index))
        })
    }

    /// Get data by column name (if column names are available)
    pub fn get(&self, column_name: &str) -> PyResult<Option<&str>> {
        if let Some(pos) = self
            .column_names
            .iter()
            .position(|name| name == column_name)
        {
            Ok(self.data.get(pos).map(|s| s.as_str()))
        } else {
            Ok(None)
        }
    }

    /// Get all data as a list
    pub fn values(&self) -> Vec<&str> {
        self.data.iter().map(|s| s.as_str()).collect()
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
    use rstest::rstest;

    fn display(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| row.iter().map(|cell| cell.to_string()).collect())
            .collect()
    }

    fn set(columns: &[&str], rows: &[&[&str]]) -> CursorSet {
        CursorSet {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: display(rows),
        }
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

    fn texts(rows: &[PyRow]) -> Vec<Vec<String>> {
        rows.iter().map(|row| row.data.clone()).collect()
    }

    #[rstest]
    #[case::empty_response(vec![], set(&[], &[]))]
    #[case::header_only(display(&[&["a", "b"]]), set(&["a", "b"], &[]))]
    #[case::rows(display(&[&["a"], &["1"], &["2"]]), set(&["a"], &[&["1"], &["2"]]))]
    fn from_display_splits_header_from_rows(
        #[case] input: Vec<Vec<String>>,
        #[case] expected: CursorSet,
    ) {
        assert_eq!(CursorSet::from_display(input), expected);
    }

    #[rstest]
    #[case::quoted_semicolon("SELECT 'a;b' AS a; SELECT 2", &["SELECT 'a;b' AS a", "SELECT 2"])]
    #[case::comments("SELECT 1 -- ; not a split\n; /* ; */ SELECT 2", &["SELECT 1 -- ; not a split", "/* ; */ SELECT 2"])]
    #[case::trailing_and_blank(" ;; SELECT 1 ;; ", &["SELECT 1"])]
    #[case::empty("  ", &[])]
    fn sql_script_is_split_on_top_level_semicolons(
        #[case] script: &str,
        #[case] expected: &[&str],
    ) {
        assert_eq!(split_cursor_script(None, script), expected);
    }

    #[test]
    fn non_sql_engines_keep_their_own_boundaries() {
        use crate::database::{ConnectionInfo, DatabaseType};
        let mut info = ConnectionInfo::default();
        info.database_type = DatabaseType::MongoDB;
        let script = "db.a.find({\"x\": 1}); db.b.find()";
        assert_eq!(split_cursor_script(Some(&info), script), vec![script]);
        info.database_type = DatabaseType::Redis;
        assert_eq!(
            split_cursor_script(Some(&info), "GET a;b\nGET c"),
            vec!["GET a;b", "GET c"]
        );
    }

    #[test]
    fn nextset_switches_columns_for_every_accessor() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor.install(vec![
            set(&["a"], &[&["1"], &["2"]]),
            set(&["b", "c"], &[&["3", "4"], &["5", "6"]]),
        ]);
        assert_eq!(cursor.description(), vec!["a"]);
        assert_eq!(cursor.rowcount(), 2);

        let first = cursor.fetchone().unwrap().unwrap();
        assert_eq!(first.columns(), vec!["a"]);
        assert_eq!(first.get("a").unwrap(), Some("1"));
        // Unread row 2 of the first set does not stop the advance
        assert!(cursor.nextset().unwrap());
        assert_eq!(cursor.description(), vec!["b", "c"]);
        assert_eq!(cursor.rowcount(), 2);
        // The row fetched earlier still reports the columns it was read with
        assert_eq!(first.columns(), vec!["a"]);

        assert!(cursor.fetchmany(Some(0)).unwrap().is_empty());
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(row.columns(), vec!["b", "c"]);
        assert_eq!(row.get("b").unwrap(), Some("3"));
        assert_eq!(row.get("a").unwrap(), None);
        assert_eq!(row.__getitem__(1).unwrap(), "4");
        // rowcount does not depend on how much was fetched
        assert_eq!(cursor.rowcount(), 2);

        let rest = cursor.fetchmany(Some(1)).unwrap();
        assert_eq!(texts(&rest), display(&[&["5", "6"]]));
        assert!(cursor.fetchall().unwrap().is_empty());
        assert!(cursor.fetchone().unwrap().is_none());

        // At the end: false, and nothing changes
        assert!(!cursor.nextset().unwrap());
        assert!(!cursor.nextset().unwrap());
        assert_eq!(cursor.description(), vec!["b", "c"]);
        assert_eq!(cursor.rowcount(), 2);
        assert!(cursor.fetchone().unwrap().is_none());
    }

    #[test]
    fn fetchall_and_fetchmany_default_use_the_current_set() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor.install(vec![
            set(&["a"], &[&["1"], &["2"], &["3"]]),
            set(&["b"], &[]),
        ]);
        assert_eq!(texts(&cursor.fetchmany(None).unwrap()), display(&[&["1"]]));
        let rest = cursor.fetchall().unwrap();
        assert_eq!(texts(&rest), display(&[&["2"], &["3"]]));
        assert!(rest.iter().all(|row| row.columns() == vec!["a"]));
        // A header-only set keeps its columns and has no rows
        assert!(cursor.nextset().unwrap());
        assert_eq!(cursor.description(), vec!["b"]);
        assert_eq!(cursor.rowcount(), 0);
        assert!(cursor.fetchall().unwrap().is_empty());
    }

    #[test]
    fn sqlite_script_keeps_one_set_per_statement() {
        let (_dir, mut cursor) = sqlite_cursor();
        let total = cursor
            .executescript("SELECT 1 AS a UNION ALL SELECT 2; SELECT 3 AS b, 4 AS c;")
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(cursor.results.len(), 2);
        assert_eq!(cursor.description(), vec!["a"]);
        let first = cursor.fetchone().unwrap().unwrap();
        assert_eq!(first.get("a").unwrap(), Some("1"));
        assert!(cursor.nextset().unwrap());
        assert_eq!(cursor.description(), vec!["b", "c"]);
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(row.get("c").unwrap(), Some("4"));
        assert_eq!(first.get("a").unwrap(), Some("1"));
        assert!(!cursor.nextset().unwrap());
    }

    #[test]
    fn quoted_semicolon_does_not_create_a_phantom_set() {
        let (_dir, mut cursor) = sqlite_cursor();
        assert_eq!(cursor.executescript("SELECT 'a;b' AS a").unwrap(), 1);
        assert_eq!(cursor.results.len(), 1);
        let row = cursor.fetchone().unwrap().unwrap();
        assert_eq!(row.values(), vec!["a;b"]);
    }

    #[test]
    fn execute_after_script_replaces_everything_and_rewinds() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor
            .executescript("SELECT 1 AS a; SELECT 2 AS b")
            .unwrap();
        assert!(cursor.nextset().unwrap());
        assert_eq!(cursor.execute("SELECT 7 AS z").unwrap(), 1);
        assert_eq!(cursor.results.len(), 1);
        assert_eq!(cursor.description(), vec!["z"]);
        assert!(!cursor.nextset().unwrap());
        assert_eq!(cursor.fetchone().unwrap().unwrap().values(), vec!["7"]);
    }

    #[test]
    fn empty_script_clears_results_and_close_empties_the_cursor() {
        let (_dir, mut cursor) = sqlite_cursor();
        cursor.execute("SELECT 1 AS a").unwrap();
        assert_eq!(cursor.executescript("  ;  ").unwrap(), 0);
        assert!(cursor.results.is_empty());
        assert!(cursor.description().is_empty());
        assert_eq!(cursor.rowcount(), 0);
        assert!(cursor.fetchone().unwrap().is_none());
        assert!(!cursor.nextset().unwrap());

        cursor.execute("SELECT 1 AS a").unwrap();
        cursor.close().unwrap();
        assert!(cursor.results.is_empty());
        assert_eq!(
            (cursor.current_result_index, cursor.current_row_index),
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
        assert_eq!(cursor.current_row_index, 1);
        assert_eq!(cursor.fetchone().unwrap().unwrap().values(), vec!["2"]);
    }
}
