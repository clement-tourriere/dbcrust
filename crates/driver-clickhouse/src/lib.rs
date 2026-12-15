//! ClickHouse implementation of the database abstraction layer
use async_trait::async_trait;
use clickhouse::{Client, Row};
use dbcrust_core::complex_display::{
    ArrayDisplayAdapter, ComplexDataDisplay, ComplexDataType, ComplexDisplayConfig,
    ComplexTypeDetector, GenericComplexTypeDetector,
};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, MetadataProvider, ServerInfo,
    StructuredQueryResult, connection_read_only, connection_timeout_secs, escape_sql_string,
    is_hardened_connection,
};
use dbcrust_core::geojson_display::GeoJsonDisplayAdapter;
use dbcrust_core::json_display::JsonDisplayAdapter;
use dbcrust_core::model::{
    CheckConstraintInfo, ColumnInfo, ForeignKeyInfo, IndexInfo, ReferencedByInfo, TableDetails,
};
use dbcrust_core::password_sanitizer::redact_url;
use dbcrust_core::regex_operators::{RegexTarget, translate_regex_operators};
use serde::Deserialize;
use tracing::debug;

/// Raw TabSeparated escape ClickHouse sends for SQL NULL: the two-character
/// field `\N`. dbcrust has always displayed it verbatim, so the legacy
/// display path renders structured `None` cells back to this exact text.
const CLICKHOUSE_NULL_DISPLAY: &str = "\\N";

/// Decode one TabSeparated field (one pass, left to right).
///
/// Handles ClickHouse's escapes `\\`, `\t`, `\n`, `\r`, `\0`, `\b`, `\f`, `\a`, `\v`,
/// `\'` and `\xHH` (a byte). An unknown escape, a `\x` without two hex digits
/// and a final lone backslash stay as written. Decoded text is never
/// decoded again, so `\\N` is a backslash and an `N`, not NULL. Returns
/// `None` when byte escapes assemble invalid UTF-8.
fn unescape_tab_separated(field: &str) -> Option<String> {
    if !field.contains('\\') {
        return Some(field.to_string());
    }
    let bytes = field.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte != b'\\' {
            out.push(byte);
            index += 1;
            continue;
        }
        let Some(&escaped) = bytes.get(index + 1) else {
            // Final backslash: keep it
            out.push(b'\\');
            break;
        };
        let decoded = match escaped {
            b'\\' => Some(b'\\'),
            b't' => Some(b'\t'),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b'0' => Some(0),
            b'b' => Some(0x08),
            b'f' => Some(0x0c),
            b'a' => Some(0x07),
            b'v' => Some(0x0b),
            b'\'' => Some(b'\''),
            _ => None,
        };
        if let Some(decoded) = decoded {
            out.push(decoded);
            index += 2;
        } else if escaped == b'x'
            && let Some(value) = bytes
                .get(index + 2..index + 4)
                .filter(|digits| digits.iter().all(u8::is_ascii_hexdigit))
                .and_then(|digits| std::str::from_utf8(digits).ok())
                .and_then(|digits| u8::from_str_radix(digits, 16).ok())
        {
            out.push(value);
            index += 4;
        } else {
            // Unknown escape: keep the backslash, let the next byte through
            out.push(b'\\');
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Whether a ClickHouse column type accepts NULLs.
///
/// Nullable may only appear at the top level or directly inside
/// LowCardinality — `LowCardinality(Nullable(String))` is the (only legal)
/// nullable dictionary-encoded form. Nullable inside Array/Map/Tuple makes
/// the *elements* nullable, not the column, so a plain substring check would
/// misreport those.
fn clickhouse_type_is_nullable(data_type: &str) -> bool {
    let type_name = data_type.trim_start();
    let type_name = type_name
        .strip_prefix("LowCardinality(")
        .map(str::trim_start)
        .unwrap_or(type_name);
    type_name.starts_with("Nullable(")
}

/// ClickHouse metadata provider implementation
pub struct ClickHouseMetadataProvider {
    client: Client,
}

impl ClickHouseMetadataProvider {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl MetadataProvider for ClickHouseMetadataProvider {
    async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
        debug!("[ClickHouseMetadataProvider::get_schemas] Starting query");

        // ClickHouse databases are similar to schemas
        let query = "SELECT name FROM system.databases WHERE name NOT IN ('system', 'INFORMATION_SCHEMA', 'information_schema') ORDER BY name";

        #[derive(Deserialize, Row)]
        struct DatabaseName {
            name: String,
        }

        let databases = self
            .client
            .query(query)
            .fetch_all::<DatabaseName>()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to get schemas: {e}")))?;

        let schemas: Vec<String> = databases.into_iter().map(|db| db.name).collect();

        debug!(
            "[ClickHouseMetadataProvider::get_schemas] Found {} schemas",
            schemas.len()
        );
        Ok(schemas)
    }

    async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        debug!(
            "[ClickHouseMetadataProvider::get_tables] Starting query for schema: {:?}",
            schema
        );

        let query = if let Some(schema_name) = schema {
            let schema_name = escape_sql_string(schema_name);
            format!("SELECT name FROM system.tables WHERE database = '{schema_name}' ORDER BY name")
        } else {
            "SELECT name FROM system.tables WHERE database = currentDatabase() ORDER BY name"
                .to_string()
        };

        #[derive(Deserialize, Row)]
        struct TableName {
            name: String,
        }

        let tables = self
            .client
            .query(&query)
            .fetch_all::<TableName>()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to get tables: {e}")))?;

        let table_names: Vec<String> = tables.into_iter().map(|table| table.name).collect();

        debug!(
            "[ClickHouseMetadataProvider::get_tables] Found {} tables",
            table_names.len()
        );
        Ok(table_names)
    }

    async fn get_columns(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<Vec<String>, DatabaseError> {
        debug!(
            "[ClickHouseMetadataProvider::get_columns] Getting columns for table: {} in schema: {:?}",
            table, schema
        );

        let table_lit = escape_sql_string(table);
        let query = if let Some(schema_name) = schema {
            let schema_name = escape_sql_string(schema_name);
            format!(
                "SELECT name FROM system.columns WHERE database = '{schema_name}' AND table = '{table_lit}' ORDER BY position"
            )
        } else {
            format!(
                "SELECT name FROM system.columns WHERE database = currentDatabase() AND table = '{table_lit}' ORDER BY position"
            )
        };

        #[derive(Deserialize, Row)]
        struct ColumnName {
            name: String,
        }

        let columns = self
            .client
            .query(&query)
            .fetch_all::<ColumnName>()
            .await
            .map_err(|e| {
                DatabaseError::QueryError(format!("Failed to get columns for table {table}: {e}"))
            })?;

        let column_names: Vec<String> = columns.into_iter().map(|col| col.name).collect();

        debug!(
            "[ClickHouseMetadataProvider::get_columns] Found {} columns for table {}",
            column_names.len(),
            table
        );
        Ok(column_names)
    }

    async fn get_functions(&self, _schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        debug!("[ClickHouseMetadataProvider::get_functions] Getting ClickHouse functions");

        // ClickHouse has many built-in functions
        let query = "SELECT name FROM system.functions WHERE origin = 'System' ORDER BY name";

        #[derive(Deserialize, Row)]
        struct FunctionName {
            name: String,
        }

        let functions = self
            .client
            .query(query)
            .fetch_all::<FunctionName>()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to get functions: {e}")))?;

        let function_names: Vec<String> = functions.into_iter().map(|func| func.name).collect();

        debug!(
            "[ClickHouseMetadataProvider::get_functions] Found {} functions",
            function_names.len()
        );
        Ok(function_names)
    }

    async fn get_table_details(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<TableDetails, DatabaseError> {
        debug!(
            "[ClickHouseMetadataProvider::get_table_details] Getting details for table: {} in schema: {:?}",
            table, schema
        );

        let schema_name = schema.unwrap_or("default");
        // Escaped copies for the '…' literal positions in the queries below
        let database_lit = escape_sql_string(schema_name);
        let table_lit = escape_sql_string(table);

        // Get column information
        let columns_query = if schema.is_some() {
            format!(
                "SELECT name, type, default_expression, is_in_primary_key FROM system.columns WHERE database = '{database_lit}' AND table = '{table_lit}' ORDER BY position"
            )
        } else {
            format!(
                "SELECT name, type, default_expression, is_in_primary_key FROM system.columns WHERE database = currentDatabase() AND table = '{table_lit}' ORDER BY position"
            )
        };

        #[derive(Deserialize, Row)]
        struct ColumnDetail {
            name: String,
            #[serde(rename = "type")]
            data_type: String,
            default_expression: String,
            #[allow(dead_code)] // May be used in future for primary key detection
            is_in_primary_key: u8,
        }

        let columns = self
            .client
            .query(&columns_query)
            .fetch_all::<ColumnDetail>()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to get column details: {e}")))?;

        let column_infos: Vec<ColumnInfo> = columns
            .into_iter()
            .map(|col| {
                let nullable = clickhouse_type_is_nullable(&col.data_type);
                ColumnInfo {
                    name: col.name,
                    data_type: col.data_type,
                    collation: String::new(), // ClickHouse doesn't use collations like other DBs
                    nullable,
                    default_value: if col.default_expression.is_empty() {
                        None
                    } else {
                        Some(col.default_expression)
                    },
                    enum_values: None, // ClickHouse enum handling could be added later if needed
                }
            })
            .collect();

        // ClickHouse doesn't have traditional indexes like other databases
        // Instead, it has primary keys, sorting keys, and data skipping indexes
        let indexes: Vec<IndexInfo> = Vec::new();

        // ClickHouse doesn't have traditional check constraints
        let check_constraints: Vec<CheckConstraintInfo> = Vec::new();

        // ClickHouse doesn't have traditional foreign keys
        let foreign_keys: Vec<ForeignKeyInfo> = Vec::new();
        let referenced_by: Vec<ReferencedByInfo> = Vec::new();

        Ok(TableDetails {
            name: table.to_string(),
            schema: schema_name.to_string(),
            full_name: format!("{schema_name}.{table}"),
            columns: column_infos,
            indexes,
            check_constraints,
            foreign_keys,
            referenced_by,
            nested_field_details: std::collections::HashMap::new(),
        })
    }

    fn supports_explain(&self) -> bool {
        true // ClickHouse supports EXPLAIN
    }

    fn default_schema(&self) -> Option<String> {
        Some("default".to_string()) // ClickHouse default database is "default"
    }
}

/// ClickHouse database client implementation
pub struct ClickHouseClient {
    client: Client,
    connection_info: ConnectionInfo,
    current_database: String,
    metadata_provider: ClickHouseMetadataProvider,
}

impl ClickHouseClient {
    fn connection_error_with_http_hint(
        port: u16,
        use_tls: bool,
        source_error: impl ToString,
    ) -> DatabaseError {
        let source_error = source_error.to_string();
        let lower_error = source_error.to_ascii_lowercase();
        let native_port_response =
            lower_error.contains("clickhouse-client") && lower_error.contains("must use port 8123");

        if matches!(port, 9000 | 9440) || native_port_response {
            let attempted_protocol = if use_tls { "HTTPS" } else { "HTTP" };
            let endpoint_note = match port {
                9000 => "Port 9000 is ClickHouse's native TCP port for clickhouse-client.",
                9440 => {
                    "Port 9440 is ClickHouse's native TLS port for clickhouse-client, not its HTTPS port."
                }
                _ => {
                    "The server responded like a native ClickHouse endpoint rather than an HTTP endpoint."
                }
            };

            return DatabaseError::ConnectionError(format!(
                "Failed to connect to ClickHouse over {attempted_protocol} on port {port}. {endpoint_note} DBCrust uses ClickHouse's HTTP(S) interface; use the HTTP port (usually 8123) or the HTTPS HTTP port (usually 8443 with ?ssl=true) instead. Original error: {source_error}"
            ));
        }

        DatabaseError::ConnectionError(format!("Failed to connect to ClickHouse: {source_error}"))
    }

    pub async fn new(connection_info: ConnectionInfo) -> Result<Self, DatabaseError> {
        debug!("[ClickHouseClient::new] Creating ClickHouse client");

        // Build connection URL with *.localhost resolution
        let original_host = connection_info.host.as_deref().unwrap_or("localhost");

        // Resolve *.localhost to 127.0.0.1 for connection, but preserve original
        let (connection_host, preserve_original_host) =
            if original_host == "localhost" || original_host.ends_with(".localhost") {
                (
                    "127.0.0.1",
                    if original_host != "localhost" {
                        Some(original_host)
                    } else {
                        None
                    },
                )
            } else {
                (original_host, None)
            };

        let port = connection_info.port.unwrap_or(8123);
        let database = connection_info
            .database
            .clone()
            .unwrap_or_else(|| "default".to_string());

        // Use HTTPS when TLS is enabled (e.g. ClickHouse HTTP TLS port 8443).
        // ClickHouse native TLS port 9440 is not an HTTP endpoint.
        let protocol = if connection_info.use_tls {
            "https"
        } else {
            "http"
        };

        // ClickHouse HTTP interface doesn't use database in URL path.
        // Database is specified via query parameter or USE statement.
        // Do not put credentials in the URL: the clickhouse crate ignores URL
        // userinfo and uses explicit X-ClickHouse-* auth headers instead.
        let database_url = format!("{protocol}://{connection_host}:{port}");

        debug!(
            "[ClickHouseClient::new] Connecting to: {} as user: {:?}, has password: {}",
            redact_url(&database_url),
            &connection_info.username,
            connection_info.password.is_some()
        );

        let mut client = Client::default()
            .with_url(database_url)
            .with_database(&database);

        if let Some(username) = &connection_info.username {
            client = client.with_user(username);
        }
        if let Some(password) = &connection_info.password {
            client = client.with_password(password);
        }
        // Server-enforced hardening on every request of this client
        if let Some(secs) = connection_timeout_secs(&connection_info.options) {
            client = client.with_setting("max_execution_time", secs.to_string());
        }
        if connection_read_only(&connection_info.options) {
            client = client.with_setting("readonly", "1");
        }

        // If we resolved a *.localhost domain, add the original hostname as a header
        // for proxy routing (but exclude plain "localhost")
        if let Some(original) = preserve_original_host {
            // Try to add a custom header for the original hostname
            // Note: The exact method depends on the ClickHouse client implementation
            // This preserves the original hostname for HTTP proxies that can route based on headers
            client = client.with_header("X-Original-Host", original);
        }

        // Test the connection with a simple ping query
        client
            .query("SELECT 1 as test")
            .fetch_one::<u8>()
            .await
            .map_err(|e| Self::connection_error_with_http_hint(port, connection_info.use_tls, e))?;

        let metadata_provider = ClickHouseMetadataProvider::new(client.clone());

        Ok(Self {
            client,
            connection_info,
            current_database: database,
            metadata_provider,
        })
    }

    fn add_clickhouse_auth_headers(
        &self,
        request: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        let mut request = request;

        if let Some(username) = &self.connection_info.username {
            request = request.header("X-ClickHouse-User", username.as_str());
        }
        if let Some(password) = &self.connection_info.password {
            request = request.header("X-ClickHouse-Key", password.as_str());
        }

        // Per-request server-side hardening (credential broker / --read-only)
        let options = &self.connection_info.options;
        if let Some(secs) = connection_timeout_secs(options) {
            request = request.query(&[("max_execution_time", secs.to_string())]);
        }
        if connection_read_only(options) {
            request = request.query(&[("readonly", "1")]);
        }

        request
    }

    /// Execute HTTP query via ClickHouse HTTP interface
    async fn execute_http_user_query(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        // Build HTTP URL
        let host = self.connection_info.host.as_deref().unwrap_or("localhost");
        let port = self.connection_info.port.unwrap_or(8123);
        let protocol = if self.connection_info.use_tls {
            "https"
        } else {
            "http"
        };
        let url = format!("{protocol}://{host}:{port}");

        debug!(
            "[ClickHouseClient::execute_http_user_query] Executing HTTP query: {}",
            sql
        );
        debug!(
            "[ClickHouseClient::execute_http_user_query] Target URL: {}",
            redact_url(&url)
        );
        debug!(
            "[ClickHouseClient::execute_http_user_query] Username: {:?}, Has password: {}",
            self.connection_info.username,
            self.connection_info.password.is_some()
        );

        // Create HTTP client. Broker connections never use proxy environment
        // variables: the record names the only endpoint the secret may reach.
        let client = if is_hardened_connection(&self.connection_info.options) {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .map_err(|e| DatabaseError::ConnectionError(e.to_string()))?
        } else {
            reqwest::Client::new()
        };

        // Try with TabSeparatedWithNames first (for SELECT queries)
        let formatted_sql = format!("{} FORMAT TabSeparatedWithNames", sql.trim_end_matches(';'));

        // Build request
        let mut request = client.post(&url);

        // Add ClickHouse authentication headers if needed.
        request = self.add_clickhouse_auth_headers(request);

        // Add database parameter
        if let Some(database) = &self.connection_info.database {
            request = request.query(&[("database", database)]);
        }

        // Execute request
        let response = request
            .body(formatted_sql.clone())
            .send()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("HTTP request failed: {e}")))?;

        if response.status().is_success() {
            // Parse TabSeparatedWithNames response
            let text_response = response
                .text()
                .await
                .map_err(|e| DatabaseError::QueryError(format!("Failed to read response: {e}")))?;

            // A statement that produced no output at all (not even a header)
            // is a command, not a result set.
            if text_response.is_empty() {
                return Ok(StructuredQueryResult::from_display_rows(vec![vec![
                    "(no results)".to_string(),
                ]]));
            }

            Self::parse_tab_separated_with_names(&text_response)
        } else {
            // Try without FORMAT (for non-SELECT queries like DDL/DML)
            debug!(
                "[ClickHouseClient::execute_http_user_query] Trying without FORMAT for DDL/DML query"
            );

            let mut request = client.post(&url);

            // Add ClickHouse authentication headers if needed.
            request = self.add_clickhouse_auth_headers(request);

            // Add database parameter
            if let Some(database) = &self.connection_info.database {
                request = request.query(&[("database", database)]);
            }

            // Execute without FORMAT
            let response = request
                .body(sql.to_string())
                .send()
                .await
                .map_err(|e| DatabaseError::QueryError(format!("HTTP request failed: {e}")))?;

            if response.status().is_success() {
                // DDL/DML query succeeded
                Ok(StructuredQueryResult::from_display_rows(vec![
                    vec!["Status".to_string()],
                    vec!["Query executed successfully".to_string()],
                ]))
            } else {
                let error_text = response
                    .text()
                    .await
                    .unwrap_or_else(|_| "Unknown error".to_string());
                Err(DatabaseError::QueryError(format!(
                    "ClickHouse HTTP error: {error_text}"
                )))
            }
        }
    }

    /// Parse a non-empty `TabSeparatedWithNames` response body into
    /// structured rows.
    ///
    /// The first physical record names the columns, every other one is a
    /// data row; a header with no data rows is an empty result, not a row.
    /// Records are split on real line ends (`\n` or `\r\n`, the last one
    /// optional) and fields on real tabs, with nothing trimmed or skipped: a
    /// blank record is one empty value, and a record whose width differs from
    /// the header's is an error (reported by row number and widths, never by
    /// content).
    ///
    /// TabSeparated escapes tabs, newlines and backslashes inside values, so
    /// a raw field is first compared whole against the NULL marker `\N` —
    /// only that exact field is SQL NULL — and every other field is then
    /// decoded once by [`unescape_tab_separated`]. Cells keep the decoded
    /// text unchanged; display heuristics are applied only to the legacy
    /// display rows (see `display_rows`).
    fn parse_tab_separated_with_names(
        text_response: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        let mut records = text_response.lines();
        let header = records.next().unwrap_or_default();

        let columns = header
            .split('\t')
            .enumerate()
            .map(|(index, field)| {
                unescape_tab_separated(field).ok_or_else(|| {
                    DatabaseError::QueryError(format!(
                        "ClickHouse returned a column name that is not valid UTF-8 (column {})",
                        index + 1
                    ))
                })
            })
            .collect::<Result<Vec<String>, _>>()?;

        let mut rows: Vec<Vec<Option<String>>> = Vec::new();
        for (index, record) in records.enumerate() {
            let row_number = index + 1;
            let fields: Vec<&str> = record.split('\t').collect();
            if fields.len() != columns.len() {
                return Err(DatabaseError::QueryError(format!(
                    "ClickHouse returned a malformed TabSeparated row: row {row_number} has {} \
                     fields, expected {}",
                    fields.len(),
                    columns.len()
                )));
            }

            let row = fields
                .into_iter()
                .enumerate()
                .map(|(column, field)| {
                    if field == CLICKHOUSE_NULL_DISPLAY {
                        return Ok(None);
                    }
                    unescape_tab_separated(field).map(Some).ok_or_else(|| {
                        DatabaseError::QueryError(format!(
                            "ClickHouse returned a value that is not valid UTF-8 \
                             (row {row_number}, column {})",
                            column + 1
                        ))
                    })
                })
                .collect::<Result<Vec<_>, DatabaseError>>()?;
            rows.push(row);
        }

        Ok(StructuredQueryResult { columns, rows })
    }

    /// Legacy display rows of a result: complex values (arrays, JSON, tuples)
    /// get the historical formatting, NULL renders as the raw `\N`.
    fn display_rows(&self, result: StructuredQueryResult) -> Vec<Vec<String>> {
        let StructuredQueryResult { columns, rows } = result;
        let rows = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .enumerate()
                    .map(|(index, cell)| {
                        cell.map(|value| match columns.get(index) {
                            Some(column) => self.format_value_with_complex_display(&value, column),
                            None => value,
                        })
                    })
                    .collect()
            })
            .collect();
        StructuredQueryResult { columns, rows }.into_display_rows(CLICKHOUSE_NULL_DISPLAY)
    }

    /// Execute a raw query and return structured results (per-cell NULLs).
    async fn execute_raw_query(&self, sql: &str) -> Result<StructuredQueryResult, DatabaseError> {
        debug!(
            "[ClickHouseClient::execute_raw_query] Executing query: {}",
            sql
        );

        let sql = translate_regex_operators(sql, RegexTarget::ClickHouse)?;
        // Use HTTP interface for all user queries to handle dynamic results
        self.execute_http_user_query(&sql).await
    }

    /// Format a single value using complex display adapters if applicable
    fn format_value_with_complex_display(&self, value: &str, column_name: &str) -> String {
        // Check if this value should use complex display
        if GenericComplexTypeDetector::should_use_complex_display(column_name, value) {
            if let Some(detected_type) = GenericComplexTypeDetector::detect_type(value) {
                return self.format_complex_value(value, detected_type);
            }
        }

        // Special ClickHouse type detection
        if self.is_clickhouse_array(value) || self.is_clickhouse_tuple(value) {
            return self.format_clickhouse_complex_type(value, column_name);
        }

        value.to_string()
    }

    /// Check if value looks like a ClickHouse array: [1,2,3]
    fn is_clickhouse_array(&self, value: &str) -> bool {
        value.starts_with('[') && value.ends_with(']') && !value.contains('"')
    }

    /// Check if value looks like a ClickHouse tuple: (1,'hello',true)
    fn is_clickhouse_tuple(&self, value: &str) -> bool {
        value.starts_with('(') && value.ends_with(')') && value.contains(',')
    }

    /// Format ClickHouse-specific complex types (arrays, tuples, maps)
    fn format_clickhouse_complex_type(&self, value: &str, _column_name: &str) -> String {
        if self.is_clickhouse_array(value) {
            // Convert ClickHouse array to our ArrayDisplayAdapter
            if let Ok(elements) = self.parse_clickhouse_array(value) {
                let adapter = ArrayDisplayAdapter::new(elements);
                let config = ComplexDisplayConfig::default();
                return adapter.format(&config);
            }
        } else if self.is_clickhouse_tuple(value) {
            // For tuples, create a structured display
            if let Ok(elements) = self.parse_clickhouse_tuple(value) {
                let adapter =
                    ArrayDisplayAdapter::new(elements).with_type_hint("Tuple".to_string());
                let config = ComplexDisplayConfig::default();
                return adapter.format(&config);
            }
        }

        value.to_string()
    }

    /// Parse ClickHouse array format: [1,2,3] or ['a','b','c']
    fn parse_clickhouse_array(&self, value: &str) -> Result<Vec<String>, String> {
        let inner = value.trim_start_matches('[').trim_end_matches(']');
        if inner.trim().is_empty() {
            return Ok(vec![]);
        }

        // Simple parsing - split by comma and clean up
        let elements: Vec<String> = inner
            .split(',')
            .map(|s| s.trim().trim_matches('\'').trim_matches('"').to_string())
            .collect();

        Ok(elements)
    }

    /// Parse ClickHouse tuple format: (1,'hello',true)
    fn parse_clickhouse_tuple(&self, value: &str) -> Result<Vec<String>, String> {
        let inner = value.trim_start_matches('(').trim_end_matches(')');
        if inner.trim().is_empty() {
            return Ok(vec![]);
        }

        // Simple parsing - split by comma and clean up
        let elements: Vec<String> = inner
            .split(',')
            .map(|s| s.trim().trim_matches('\'').trim_matches('"').to_string())
            .collect();

        Ok(elements)
    }

    /// Format a value using the appropriate complex display adapter
    fn format_complex_value(&self, value: &str, data_type: ComplexDataType) -> String {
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
}

#[async_trait]
impl DatabaseClient for ClickHouseClient {
    async fn execute_query(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        // NULL cells render as the raw `\N` escape, exactly as before the
        // structured conversion.
        Ok(self.display_rows(self.execute_raw_query(sql).await?))
    }

    async fn execute_query_structured(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        self.execute_raw_query(sql).await
    }

    async fn test_query(&self, sql: &str) -> Result<(), DatabaseError> {
        debug!("[ClickHouseClient::test_query] Testing query: {}", sql);

        let sql = translate_regex_operators(sql, RegexTarget::ClickHouse)?;
        // For ClickHouse, we can test by trying to explain the query
        let explain_query = format!("EXPLAIN {sql}");
        self.client
            .query(&explain_query)
            .fetch_one::<String>()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Query validation failed: {e}")))?;

        Ok(())
    }

    async fn explain_query(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!(
            "[ClickHouseClient::explain_query] Explaining query: {}",
            sql
        );

        let sql = translate_regex_operators(sql, RegexTarget::ClickHouse)?;
        let explain_sql = format!("EXPLAIN PLAN {sql}");
        Ok(self.display_rows(self.execute_raw_query(&explain_sql).await?))
    }

    async fn explain_query_raw(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!(
            "[ClickHouseClient::explain_query_raw] Raw explain for query: {}",
            sql
        );

        let sql = translate_regex_operators(sql, RegexTarget::ClickHouse)?;
        // ClickHouse EXPLAIN with more details
        let explain_sql = format!("EXPLAIN SYNTAX {sql}");
        Ok(self.display_rows(self.execute_raw_query(&explain_sql).await?))
    }

    async fn list_databases(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[ClickHouseClient::list_databases] Listing databases");

        let query = "SELECT name FROM system.databases ORDER BY name";
        Ok(self.display_rows(self.execute_raw_query(query).await?))
    }

    async fn connect_to_database(&mut self, database: &str) -> Result<(), DatabaseError> {
        debug!(
            "[ClickHouseClient::connect_to_database] Switching to database: {}",
            database
        );

        // ClickHouse doesn't have a USE statement like MySQL
        // Instead, we need to create a new client with the new database
        let mut new_connection_info = self.connection_info.clone();
        new_connection_info.database = Some(database.to_string());

        let new_client = Self::new(new_connection_info).await?;

        // Replace our client with the new one
        self.client = new_client.client;
        self.connection_info = new_client.connection_info;
        self.current_database = database.to_string();
        self.metadata_provider = new_client.metadata_provider;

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
        // Test connection with a simple query
        (self.client.query("SELECT 1").fetch_one::<u8>().await).is_ok()
    }

    async fn close(&mut self) -> Result<(), DatabaseError> {
        debug!("[ClickHouseClient::close] Closing ClickHouse connection");
        // ClickHouse client doesn't need explicit closing
        Ok(())
    }

    async fn get_server_info(&self) -> Result<ServerInfo, DatabaseError> {
        debug!("[ClickHouseClient::get_server_info] Getting server info");

        // Get ClickHouse version
        #[derive(Deserialize, Row)]
        struct VersionInfo {
            version: String,
        }

        let version_result = self
            .client
            .query("SELECT version() as version")
            .fetch_one::<VersionInfo>()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to get version: {e}")))?;

        let mut server_info = ServerInfo::new("ClickHouse".to_string(), version_result.version);
        server_info.parse_version_numbers();
        server_info.supports_transactions = false; // ClickHouse doesn't support traditional transactions
        server_info.supports_roles = true; // ClickHouse supports role-based access control

        Ok(server_info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbcrust_core::database::DatabaseType;
    use rstest::rstest;

    #[rstest]
    #[case("Nullable(String)", true)]
    #[case("LowCardinality(Nullable(String))", true)]
    #[case("String", false)]
    #[case("LowCardinality(String)", false)]
    #[case("Map(String, Nullable(String))", false)]
    #[case("Array(Nullable(Int64))", false)]
    fn nullable_detection_handles_wrapped_types(#[case] data_type: &str, #[case] expected: bool) {
        assert_eq!(clickhouse_type_is_nullable(data_type), expected);
    }

    fn parse(payload: &str) -> StructuredQueryResult {
        ClickHouseClient::parse_tab_separated_with_names(payload).expect("well-formed payload")
    }

    fn cells(values: &[Option<&str>]) -> Vec<Option<String>> {
        values.iter().map(|v| v.map(str::to_string)).collect()
    }

    #[rstest]
    #[case::header_only("id\tname\n", vec![vec!["id".to_string(), "name".to_string()]])]
    #[case::plain_row("id\tname\n1\talice\n", vec![
        vec!["id".to_string(), "name".to_string()],
        vec!["1".to_string(), "alice".to_string()],
    ])]
    #[case::null_escape_rendered_verbatim("id\tname\n1\t\\N\n", vec![
        vec!["id".to_string(), "name".to_string()],
        vec!["1".to_string(), "\\N".to_string()],
    ])]
    fn tab_separated_parsing_matches_legacy_display(
        #[case] payload: &str,
        #[case] expected: Vec<Vec<String>>,
    ) {
        let client = test_client_with_auth(None, None);

        let display = client.display_rows(parse(payload));

        assert_eq!(display, expected);
    }

    #[test]
    fn tab_separated_null_escape_becomes_none_cell() {
        // TabSeparatedWithNames data row whose fields are a literal string,
        // the raw NULL escape `\N`, and an empty string.
        let payload = "name\tnickname\tnote\nalice\t\\N\t\n";

        let structured = parse(payload);

        assert_eq!(structured.columns, vec!["name", "nickname", "note"]);
        assert_eq!(
            structured.rows,
            vec![vec![Some("alice".to_string()), None, Some(String::new())]]
        );

        // The legacy display path reproduces the raw text fields byte for
        // byte: NULL renders as `\N`, distinct from the empty string.
        assert_eq!(
            structured.into_display_rows(CLICKHOUSE_NULL_DISPLAY),
            vec![
                vec![
                    "name".to_string(),
                    "nickname".to_string(),
                    "note".to_string(),
                ],
                vec!["alice".to_string(), "\\N".to_string(), String::new()],
            ]
        );
    }

    #[test]
    fn header_only_result_has_zero_rows() {
        let structured = parse("id\tname\n");
        assert_eq!(structured.columns, vec!["id", "name"]);
        assert!(structured.rows.is_empty());
        // Without the final line end too
        assert!(parse("id\tname").rows.is_empty());
    }

    #[test]
    fn names_and_values_keep_their_whitespace() {
        let structured = parse(" id \t name\t z \n 1 \t\tx \n");
        assert_eq!(structured.columns, vec![" id ", " name", " z "]);
        assert_eq!(
            structured.rows,
            vec![cells(&[Some(" 1 "), Some(""), Some("x ")])]
        );
    }

    #[test]
    fn real_tabs_separate_empty_cells() {
        let structured = parse("a\tb\tc\n\t\t\n");
        assert_eq!(
            structured.rows,
            vec![cells(&[Some(""), Some(""), Some("")])]
        );
    }

    #[rstest]
    #[case::empty_line("a\n\n", &[""])]
    #[case::spaces_only("a\n   \n", &["   "])]
    #[case::consecutive_blank_lines("a\n\n\nx\n", &["", "", "x"])]
    #[case::missing_final_lf("a\n1\n2", &["1", "2"])]
    #[case::crlf("a\r\n1\r\n2\r\n", &["1", "2"])]
    fn single_column_records_are_never_skipped(#[case] payload: &str, #[case] expected: &[&str]) {
        let structured = parse(payload);
        let values: Vec<Option<&str>> = expected.iter().map(|v| Some(*v)).collect();
        assert_eq!(structured.columns, vec!["a"]);
        assert_eq!(
            structured.rows,
            values.iter().map(|v| cells(&[*v])).collect::<Vec<_>>()
        );
    }

    #[rstest]
    #[case::backslash("a\\\\b", "a\\b")]
    #[case::tab("a\\tb", "a\tb")]
    #[case::newline("a\\nb", "a\nb")]
    #[case::carriage_return("a\\rb", "a\rb")]
    #[case::nul("a\\0b", "a\0b")]
    #[case::control_letters("\\b\\f\\a\\v", "\u{8}\u{c}\u{7}\u{b}")]
    #[case::quote("it\\'s", "it's")]
    #[case::hex_ascii("\\x41\\x7a", "Az")]
    #[case::hex_utf8_bytes("\\xC3\\xA9", "é")]
    #[case::unicode_untouched("héllo ✓ 日本", "héllo ✓ 日本")]
    #[case::unknown_escape_kept("a\\qb", "a\\qb")]
    #[case::incomplete_hex_kept("\\x4", "\\x4")]
    #[case::non_hex_digits_kept("\\xZZ \\x+1", "\\xZZ \\x+1")]
    #[case::final_backslash_kept("abc\\", "abc\\")]
    #[case::literal_doubled_escape_stays_literal("\\\\t", "\\t")]
    #[case::literal_backslash_n("\\\\N", "\\N")]
    #[case::padded_marker_is_text(" \\N ", " \\N ")]
    fn escapes_are_decoded_once(#[case] raw: &str, #[case] expected: &str) {
        let structured = parse(&format!("v\n{raw}\n"));
        assert_eq!(structured.rows, vec![cells(&[Some(expected)])]);
    }

    #[test]
    fn raw_null_is_distinct_from_literal_and_empty() {
        let structured = parse("a\tb\tc\td\n\\N\t\\\\N\t\t \\N\n");
        assert_eq!(
            structured.rows,
            vec![cells(&[None, Some("\\N"), Some(""), Some(" \\N")])]
        );
    }

    #[test]
    fn escaped_separators_stay_inside_their_cell() {
        let structured = parse("a\tb\nx\\ty\tl1\\nl2\n");
        assert_eq!(
            structured.rows,
            vec![cells(&[Some("x\ty"), Some("l1\nl2")])]
        );
    }

    #[test]
    fn column_names_are_decoded() {
        let structured = parse("a\\tb\tc\\\\d\n1\t2\n");
        assert_eq!(structured.columns, vec!["a\tb", "c\\d"]);
    }

    #[test]
    fn invalid_utf8_from_byte_escapes_is_an_error_without_content() {
        let error = ClickHouseClient::parse_tab_separated_with_names("a\nsecret\\xFF\n")
            .expect_err("invalid utf-8");
        let message = error.to_string();
        assert!(message.contains("row 1"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    #[rstest]
    #[case::short_row("a\tb\n1\n", 1, 1, 2)]
    #[case::long_row("a\tb\n1\t2\n1\t2\t3\n", 2, 3, 2)]
    #[case::blank_record_in_wide_result("a\tb\n\n", 1, 1, 2)]
    fn wrong_width_is_an_error_naming_row_and_counts(
        #[case] payload: &str,
        #[case] row: usize,
        #[case] got: usize,
        #[case] expected: usize,
    ) {
        let error = ClickHouseClient::parse_tab_separated_with_names(payload)
            .expect_err("bad width")
            .to_string();
        assert!(
            error.contains(&format!("row {row} has {got} fields, expected {expected}")),
            "{error}"
        );
    }

    #[test]
    fn width_errors_never_include_cell_contents() {
        let error = ClickHouseClient::parse_tab_separated_with_names("a\tb\nhunter2\n")
            .expect_err("bad width")
            .to_string();
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[test]
    fn structured_result_keeps_array_looking_text_but_display_formats_it() {
        let client = test_client_with_auth(None, None);
        let structured = parse("a\n[1,2,3]\n");
        // The structured result (exports, JSON) is the decoded text itself
        assert_eq!(structured.rows, vec![cells(&[Some("[1,2,3]")])]);
        // The legacy display applies the historical complex formatting
        let display = client.display_rows(structured);
        assert_eq!(display[0], vec!["a".to_string()]);
        assert_ne!(display[1], vec!["[1,2,3]".to_string()]);
    }

    fn test_client_with_auth(username: Option<&str>, password: Option<&str>) -> ClickHouseClient {
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::ClickHouse,
            host: Some("localhost".to_string()),
            port: Some(8123),
            username: username.map(str::to_string),
            password: password.map(str::to_string),
            database: Some("default".to_string()),
            ..Default::default()
        };
        let client = Client::default().with_url("http://localhost:8123");

        ClickHouseClient {
            client: client.clone(),
            connection_info,
            current_database: "default".to_string(),
            metadata_provider: ClickHouseMetadataProvider::new(client),
        }
    }

    #[test]
    fn clickhouse_http_auth_uses_clickhouse_headers() {
        let clickhouse_client = test_client_with_auth(Some("alice"), Some("secret"));
        let reqwest_client = reqwest::Client::new();

        let request = clickhouse_client
            .add_clickhouse_auth_headers(reqwest_client.post("http://localhost:8123"))
            .build()
            .unwrap();

        assert_eq!(request.headers()["X-ClickHouse-User"], "alice");
        assert_eq!(request.headers()["X-ClickHouse-Key"], "secret");
        assert!(!request.headers().contains_key("Authorization"));
    }

    #[test]
    fn native_tls_port_error_explains_http_endpoint_requirement() {
        let error = ClickHouseClient::connection_error_with_http_hint(
            9440,
            true,
            "bad response: Port 9000 is for clickhouse-client program\nYou must use port 8123 for HTTP.",
        );

        match error {
            DatabaseError::ConnectionError(message) => {
                assert!(message.contains("Port 9440 is ClickHouse's native TLS port"));
                assert!(message.contains("HTTP(S) interface"));
                assert!(message.contains("8123"));
                assert!(message.contains("8443"));
            }
            other => panic!("expected connection error, got {other:?}"),
        }
    }

    #[test]
    fn ordinary_clickhouse_connection_error_is_preserved() {
        let error =
            ClickHouseClient::connection_error_with_http_hint(8123, false, "connection refused");

        match error {
            DatabaseError::ConnectionError(message) => {
                assert_eq!(
                    message,
                    "Failed to connect to ClickHouse: connection refused"
                );
            }
            other => panic!("expected connection error, got {other:?}"),
        }
    }
}
