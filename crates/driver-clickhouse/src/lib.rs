//! ClickHouse implementation of the database abstraction layer
use async_trait::async_trait;
use clickhouse::{Client, Compression, Row};
use dbcrust_core::complex_display::{
    ArrayDisplayAdapter, ComplexDataDisplay, ComplexDataType, ComplexDisplayConfig,
    ComplexTypeDetector, GenericComplexTypeDetector,
};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, DisplayRows, MetadataProvider, ServerInfo,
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

/// ClickHouse's error code for a syntax error: the only failure of a
/// `FORMAT`-suffixed statement that justifies trying it once more as DDL/DML.
const SYNTAX_ERROR_CODE: &str = "62";

/// Whether `sql` may be sent with `FORMAT TabSeparatedWithNamesAndTypes` appended: not
/// an `INSERT`, whose tail is the data to insert.
fn takes_format_clause(sql: &str) -> bool {
    dbcrust_core::sql_buffer::words_outside_quotes_and_comments(sql)
        .first()
        .is_none_or(|word| word != "insert")
}

/// A token of a ClickHouse statement as far as the `FORMAT` clause needs it:
/// words (lowercased), single characters, and "something quoted" (a string or
/// a quoted identifier, never a keyword).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Quoted,
    Symbol(char),
}

fn tokens(sql: &str) -> Vec<Token> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c == '#' || (c == '-' && next == Some('-')) {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '\'' || c == '"' || c == '`' {
            i += 1;
            while i < chars.len() && chars[i] != c {
                // a backslash escapes the next character in a string
                i += if chars[i] == '\\' && c != '`' { 2 } else { 1 };
            }
            i += 1;
            out.push(Token::Quoted);
        } else if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Token::Word(
                chars[start..i].iter().collect::<String>().to_lowercase(),
            ));
        } else {
            out.push(Token::Symbol(c));
            i += 1;
        }
    }
    out
}

/// Words after which a following `format` is a name, not a clause (`ORDER BY
/// format DESC`, `WHERE format = …`, `ADD COLUMN format String`, `SELECT
/// format FROM t`).
const NAME_FOLLOWS: [&str; 41] = [
    "by", "where", "prewhere", "having", "column", "as", "and", "or", "not", "select", "distinct",
    "on", "from", "join", "set", "add", "drop", "modify", "rename", "comment", "exists", "using",
    "then", "else", "when", "case", "in", "like", "ilike", "between", "is", "limit", "offset",
    "with", "table", "to", "update", "into", "values", "interval", "sample",
];

/// Whether the statement names its own output format (`SELECT … FORMAT JSON`,
/// `SHOW TABLES FORMAT CSV`, also followed by `SETTINGS …`): the clause
/// `FORMAT <name>` at the tail of the statement, where the `format` is not
/// being used as a name (`ORDER BY format DESC`, `WHERE format = format`,
/// `ADD COLUMN format String`, `format(…)`, an alias). An `INSERT … FORMAT`
/// is data, not a result format.
fn has_own_format_clause(sql: &str) -> bool {
    let tokens = tokens(sql);
    if tokens
        .first()
        .is_none_or(|first| matches!(first, Token::Word(word) if word == "insert"))
    {
        return false;
    }
    tokens.iter().enumerate().any(|(at, token)| {
        if !matches!(token, Token::Word(word) if word == "format") || at == 0 {
            return false;
        }
        // what comes before ends a query body: a word that is not a keyword
        // asking for a name, a literal, a closing bracket
        let after_a_body = match &tokens[at - 1] {
            Token::Word(word) => !NAME_FOLLOWS.contains(&word.as_str()),
            Token::Quoted => true,
            Token::Symbol(c) => matches!(c, ')' | ']'),
        };
        // `<name>` and then the end, `;`, or `SETTINGS …`
        let named_then_end = matches!(tokens.get(at + 1), Some(Token::Word(_)))
            && match tokens.get(at + 2) {
                None => true,
                Some(Token::Symbol(';')) => true,
                Some(Token::Word(word)) => word == "settings",
                _ => false,
            };
        after_a_body && named_then_end
    })
}

/// The refusal for a statement with its own `FORMAT`: dbcrust formats the
/// result itself (table, expanded, json, jsonl, csv); a server-side format
/// would reach the client as text no output format could be built from, and
/// the statement used to be reported as an empty result.
const OWN_FORMAT_REFUSED: &str = "the statement has its own FORMAT clause; dbcrust formats results itself: remove `FORMAT <name>` and choose the output with -o/--format (table, expanded, json, jsonl, csv)";

/// A column type whose values the server writes in their own text form
/// (`[1,2]`, `('a',1)`, `{'k':'v'}`): quoted strings with `\'` and `\\`
/// escapes that TabSeparated does not escape a second time.
fn is_composite_type(type_name: &str) -> bool {
    ["Array(", "Tuple(", "Map(", "Nested("]
        .iter()
        .any(|prefix| type_name.starts_with(prefix))
}

/// `result_rows` of an `X-ClickHouse-Summary` header (a JSON object whose
/// values are strings): the number of data rows, without WITH TOTALS or
/// extremes sections.
fn summary_result_rows(summary: &str) -> Option<usize> {
    let after = summary.split("\"result_rows\":").nth(1)?;
    let digits: String = after
        .trim_start()
        .trim_start_matches('"')
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// The exception a server writes at the end of a response whose status line
/// already said 200: `\r\n__exception__\r\n<tag>\r\n<message>\r\n<len> <tag>\r\n__exception__\r\n`,
/// where `<tag>` is the `X-ClickHouse-Exception-Tag` header. Only a body that
/// really ends with the closing marker counts, so data that happens to
/// contain the word is never taken for an error.
fn streamed_exception(body: &str, tag: &str) -> Option<String> {
    let opening = format!("\r\n__exception__\r\n{tag}\r\n");
    let closing = format!(" {tag}\r\n__exception__\r\n");
    let start = body.rfind(&opening)?;
    if !body.ends_with(&closing) {
        return None;
    }
    let inner = &body[start + opening.len()..body.len() - closing.len()];
    // `<message>\r\n<len>`
    let message = inner
        .rsplit_once("\r\n")
        .map_or(inner, |(message, _len)| message);
    Some(message.trim_end().to_string())
}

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

        // The database the table is read from: the one asked for, else the
        // connection's current one (never a hard-coded `default`)
        let current_database = match schema {
            Some(schema) => schema.to_string(),
            None => self
                .client
                .query("SELECT currentDatabase()")
                .fetch_one::<String>()
                .await
                .unwrap_or_default(),
        };
        let schema_name = current_database.as_str();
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
            full_name: if schema_name.is_empty() {
                table.to_string()
            } else {
                format!("{schema_name}.{table}")
            },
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
    /// The server refused the process-wide `max_execution_time` we send
    /// (read-only users, a lower per-user cap): stop sending it for the rest
    /// of the session and let the client-side limit apply.
    server_limit_refused: std::sync::atomic::AtomicBool,
}

/// `READONLY` / `SETTING_CONSTRAINT_VIOLATION`: the server rejects a request
/// that sets `max_execution_time`. Raised before anything runs, so resending
/// without the setting is safe.
const SETTING_REFUSED_CODES: [&str; 2] = ["164", "452"];

/// `TIMEOUT_EXCEEDED`
const TIMEOUT_EXCEEDED_CODE: &str = "159";

/// The code of a server message that starts `Code: N. DB::Exception: …`
/// (what an exception written into an already-started response looks like).
fn message_exception_code(message: &str) -> Option<&str> {
    let rest = message.trim_start().strip_prefix("Code: ")?;
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    (end > 0).then(|| &rest[..end])
}

/// A failed request: the error, and the server's exception code when it sent one.
struct HttpFailure {
    error: DatabaseError,
    code: Option<String>,
}

impl HttpFailure {
    fn plain(error: DatabaseError) -> Self {
        Self { error, code: None }
    }

    fn server(message: String, code: Option<String>) -> Self {
        let error = if code.as_deref() == Some(TIMEOUT_EXCEEDED_CODE) {
            DatabaseError::Timeout(message)
        } else {
            DatabaseError::QueryError(message)
        };
        Self { error, code }
    }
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

        // The crate decodes LZ4 only, but ClickHouse 26.x answers with ZSTD by
        // default: "decompression error: incorrect magic number" on the first
        // query. Ask for plain responses.
        let mut client = Client::default()
            .with_url(database_url)
            .with_database(&database)
            .with_compression(Compression::None);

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
            server_limit_refused: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Whether this request carries the process-wide `max_execution_time`
    /// (not a broker's own limit, which is part of the connection).
    fn sends_global_limit(&self) -> bool {
        connection_timeout_secs(&self.connection_info.options).is_none()
            && !self
                .server_limit_refused
                .load(std::sync::atomic::Ordering::Relaxed)
            && dbcrust_core::database::query_timeout().is_some()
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
        // The broker's per-connection limit, else the process-wide query
        // timeout (`--timeout`): the server stops the statement itself, so a
        // timed-out query does not keep running after dbcrust gave up on it
        let limit_secs = connection_timeout_secs(options).or_else(|| {
            self.sends_global_limit().then(|| {
                dbcrust_core::database::query_timeout().map_or(1, |limit| limit.as_secs().max(1))
            })
        });
        if let Some(secs) = limit_secs {
            request = request.query(&[("max_execution_time", secs.to_string())]);
        }
        if connection_read_only(options) {
            request = request.query(&[("readonly", "1")]);
        }

        request
    }

    /// Execute HTTP query via ClickHouse HTTP interface. A server that
    /// refuses the process-wide `max_execution_time` (a read-only user, a
    /// per-user cap lower than ours) gets the statement once more without it,
    /// and is not offered it again in this session; the client-side limit
    /// still applies.
    async fn execute_http_user_query(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        let sent_global_limit = self.sends_global_limit();
        match self.execute_http_user_query_once(sql).await {
            Err(failure)
                if sent_global_limit
                    && failure
                        .code
                        .as_deref()
                        .is_some_and(|code| SETTING_REFUSED_CODES.contains(&code)) =>
            {
                self.server_limit_refused
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.execute_http_user_query_once(sql)
                    .await
                    .map_err(|failure| failure.error)
            }
            other => other.map_err(|failure| failure.error),
        }
    }

    async fn execute_http_user_query_once(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, HttpFailure> {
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
                .map_err(|e| HttpFailure::plain(DatabaseError::ConnectionError(e.to_string())))?
        } else {
            reqwest::Client::new()
        };

        if has_own_format_clause(sql) {
            return Err(HttpFailure::plain(DatabaseError::QueryError(
                OWN_FORMAT_REFUSED.to_string(),
            )));
        }

        // Try with TabSeparatedWithNamesAndTypes first (for SELECT queries): the
        // types say which values are composites (see `is_composite_type`). An INSERT
        // never returns rows and its tail is data (`VALUES (…)`): a FORMAT
        // appended there is parsed as that data and the insert fails.
        let formatted_sql = if takes_format_clause(sql) {
            format!(
                "{} FORMAT TabSeparatedWithNamesAndTypes",
                sql.trim_end_matches(';')
            )
        } else {
            sql.trim_end_matches(';').to_string()
        };

        // `wait_end_of_query` makes the server finish the query before it
        // sends the first byte: a failure is then a real HTTP error instead
        // of an exception written into a response that already said 200, and
        // `X-ClickHouse-Summary` carries the final `result_rows`, the one
        // reliable way to tell data rows from WITH TOTALS / extremes sections.
        let mut request = client.post(&url).query(&[("wait_end_of_query", "1")]);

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
            .map_err(|e| {
                HttpFailure::plain(DatabaseError::QueryError(format!(
                    "HTTP request failed: {e}"
                )))
            })?;

        let status = response.status();
        let exception_code = response
            .headers()
            .get("X-ClickHouse-Exception-Code")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let exception_tag = response
            .headers()
            .get("X-ClickHouse-Exception-Tag")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let result_rows = response
            .headers()
            .get("X-ClickHouse-Summary")
            .and_then(|value| value.to_str().ok())
            .and_then(summary_result_rows);

        if status.is_success() {
            // Parse TabSeparatedWithNamesAndTypes response
            let text_response = response.text().await.map_err(|e| {
                HttpFailure::plain(DatabaseError::QueryError(format!(
                    "Failed to read response: {e}"
                )))
            })?;

            // An exception the server wrote after the rows had started.
            if let Some(tag) = &exception_tag {
                if let Some(message) = streamed_exception(&text_response, tag) {
                    // The server's own code, as in the header of an early failure:
                    // a timeout that struck after rows had started is still one
                    let code = message_exception_code(&message).map(str::to_string);
                    return Err(HttpFailure::server(
                        format!("ClickHouse HTTP error: {message}"),
                        code,
                    ));
                }
            }

            // A statement that produced no output at all (not even a header)
            // is a command, not a result set: it has no result to print.
            if text_response.is_empty() {
                return Ok(StructuredQueryResult::default());
            }

            Self::parse_tab_separated(&text_response, result_rows).map_err(HttpFailure::plain)
        } else if exception_code
            .as_deref()
            .is_some_and(|code| code != SYNTAX_ERROR_CODE)
        {
            // A real failure of a statement that parsed (timeout, missing
            // table, throwIf, ...): report it, never run the statement again.
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            let message = format!("ClickHouse HTTP error: {}", error_text.trim_end());
            // 159 = TIMEOUT_EXCEEDED: `max_execution_time` stopped it
            Err(HttpFailure::server(message, exception_code))
        } else {
            // A syntax error: the statement may be DDL/DML, which cannot carry
            // a FORMAT clause. Try without FORMAT.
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
            let response = request.body(sql.to_string()).send().await.map_err(|e| {
                HttpFailure::plain(DatabaseError::QueryError(format!(
                    "HTTP request failed: {e}"
                )))
            })?;

            if response.status().is_success() {
                // DDL/DML query succeeded: no result set
                Ok(StructuredQueryResult::default())
            } else {
                let code = response
                    .headers()
                    .get("X-ClickHouse-Exception-Code")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                let error_text = response
                    .text()
                    .await
                    .unwrap_or_else(|_| "Unknown error".to_string());
                Err(HttpFailure::server(
                    format!("ClickHouse HTTP error: {error_text}"),
                    code,
                ))
            }
        }
    }

    /// Parse a non-empty `TabSeparatedWithNamesAndTypes` response body into
    /// structured rows.
    ///
    /// The first physical record names the columns, the second gives their
    /// types, every other one is a data row; a header with no data rows is an
    /// empty result, not a row.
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
    fn parse_tab_separated(
        text_response: &str,
        result_rows: Option<usize>,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        let mut records = text_response.lines();
        let header = records.next().unwrap_or_default();
        let types = records.next().unwrap_or_default();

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

        // A composite value (Array, Tuple, Map) is written by the server in its
        // own text form, `['a\'x','b,c']`, whose escapes belong to that form
        // (they are what the server reads back), not to TabSeparated: it is
        // kept exactly as sent. Everything else is decoded once.
        let composite: Vec<bool> = types.split('\t').map(is_composite_type).collect();
        if composite.len() != columns.len() {
            return Err(DatabaseError::QueryError(format!(
                "ClickHouse returned {} column types for {} columns",
                composite.len(),
                columns.len()
            )));
        }

        // WITH TOTALS and `extremes` append sections after the data, each
        // introduced by a blank record. With the server's own count of data
        // rows the sections are known exactly (`totals`: blank + 1 record,
        // `extremes`: blank + 2, both: both); without it a blank record can
        // only be told from an empty value when the result has two or more
        // columns.
        let records: Vec<&str> = records.collect();
        let mut sections: Vec<&str> = Vec::new();
        let data_records: &[&str] = match result_rows {
            Some(count) if count <= records.len() => {
                let (data, rest) = records.split_at(count);
                if !matches!(rest.len(), 0 | 2 | 3 | 5)
                    || rest.first().is_some_and(|r| !r.is_empty())
                {
                    return Err(DatabaseError::QueryError(format!(
                        "ClickHouse returned {} records after the {count} data rows; expected a \
                         WITH TOTALS and/or extremes section",
                        rest.len()
                    )));
                }
                sections.extend(rest.iter().enumerate().filter_map(|(index, record)| {
                    // The separators sit at 0 and, with both sections, at 2.
                    let separator = index == 0 || (rest.len() == 5 && index == 2);
                    (!separator).then_some(*record)
                }));
                data
            }
            Some(count) => {
                return Err(DatabaseError::QueryError(format!(
                    "ClickHouse reported {count} result rows but sent only {} records",
                    records.len()
                )));
            }
            None => &records,
        };

        let mut rows: Vec<Vec<Option<String>>> = Vec::new();
        let all_records = data_records.iter().copied().chain(sections.iter().copied());
        for (index, record) in all_records.enumerate() {
            let row_number = index + 1;
            if result_rows.is_none() && columns.len() > 1 && record.is_empty() {
                // Section separator (a one-field record cannot be a row).
                continue;
            }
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
                    if composite[column] {
                        return Ok(Some(field.to_string()));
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
        self.display(result).rows
    }

    /// [`Self::display_rows`] with the mask of NULL cells.
    fn display(&self, result: StructuredQueryResult) -> DisplayRows {
        let StructuredQueryResult { columns, rows } = result;
        // the value as the server sent it, for the cells decorated for display
        let mut machine_cells = Vec::new();
        let rows = rows
            .into_iter()
            .enumerate()
            .map(|(row_index, row)| {
                row.into_iter()
                    .enumerate()
                    .map(|(index, cell)| {
                        cell.map(|value| match columns.get(index) {
                            Some(column) => {
                                let shown = self.format_value_with_complex_display(&value, column);
                                if shown != value {
                                    machine_cells.push((row_index, index, value));
                                }
                                shown
                            }
                            None => value,
                        })
                    })
                    .collect()
            })
            .collect();
        // no columns and no rows is a command (DDL, INSERT): nothing to print,
        // not a header row of zero columns (an empty line in a table)
        StructuredQueryResult { columns, rows }
            .into_sql_display(CLICKHOUSE_NULL_DISPLAY)
            .with_machine_cells(machine_cells)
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
    fn null_display(&self) -> &'static str {
        CLICKHOUSE_NULL_DISPLAY
    }

    async fn execute_query_display(&self, sql: &str) -> Result<DisplayRows, DatabaseError> {
        // NULL cells render as the raw `\N` escape in tables and CSV, and the
        // mask says which cells they were.
        Ok(self.display(self.execute_raw_query(sql).await?))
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

    /// `parse_tab_separated` for a payload written as names plus data: every
    /// column is given the type `String`.
    fn parse_names_only(
        payload: &str,
        rows: Option<usize>,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        let (header, rest) = payload.split_once('\n').unwrap_or((payload, ""));
        let types = vec!["String"; header.split('\t').count()].join("\t");
        ClickHouseClient::parse_tab_separated(&format!("{header}\n{types}\n{rest}"), rows)
    }

    /// A composite value keeps the server's own text form, escapes included
    /// (`['a\'x','b,c']` is what the server reads back); a plain string is
    /// still decoded once. The backslash used to be lost.
    #[test]
    fn composite_values_keep_their_own_escapes() {
        let payload = "id\ta\tt\ts\tm\n\
                       UInt8\tArray(String)\tTuple(String, Int32)\tString\tMap(String, String)\n\
                       1\t['a\\'x','b,c']\t('p\\'q',3)\ta\\\\b\t{'k\\\\':'v\\''}\n";
        let result = ClickHouseClient::parse_tab_separated(payload, None).unwrap();
        assert_eq!(
            result.rows,
            vec![cells(&[
                Some("1"),
                Some("['a\\'x','b,c']"),
                Some("('p\\'q',3)"),
                Some("a\\b"),
                Some("{'k\\\\':'v\\''}"),
            ])]
        );
    }

    #[test]
    fn a_response_without_a_types_line_is_malformed() {
        assert!(ClickHouseClient::parse_tab_separated("a\tb\n", None).is_err());
        assert!(ClickHouseClient::parse_tab_separated("a\tb\nUInt8\n", None).is_err());
    }

    fn parse(payload: &str) -> StructuredQueryResult {
        parse_names_only(payload, None).expect("well-formed payload")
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
        let error = parse_names_only("a\nsecret\\xFF\n", None).expect_err("invalid utf-8");
        let message = error.to_string();
        assert!(message.contains("row 1"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    #[rstest]
    #[case::short_row("a\tb\n1\n", 1, 1, 2)]
    #[case::long_row("a\tb\n1\t2\n1\t2\t3\n", 2, 3, 2)]
    fn wrong_width_is_an_error_naming_row_and_counts(
        #[case] payload: &str,
        #[case] row: usize,
        #[case] got: usize,
        #[case] expected: usize,
    ) {
        let error = parse_names_only(payload, None)
            .expect_err("bad width")
            .to_string();
        assert!(
            error.contains(&format!("row {row} has {got} fields, expected {expected}")),
            "{error}"
        );
    }

    #[test]
    fn blank_data_record_in_a_wide_counted_result_is_an_error() {
        let error = parse_names_only("a\tb\n\n", Some(1))
            .expect_err("a counted data row of one empty field")
            .to_string();
        assert!(error.contains("row 1 has 1 fields, expected 2"), "{error}");
    }

    #[test]
    fn width_errors_never_include_cell_contents() {
        let error = parse_names_only("a\tb\nhunter2\n", None)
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
            server_limit_refused: std::sync::atomic::AtomicBool::new(false),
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

    fn parse_counted(payload: &str, rows: usize) -> Vec<Vec<Option<String>>> {
        parse_names_only(payload, Some(rows))
            .expect("well-formed payload")
            .rows
    }

    #[test]
    fn counted_single_column_keeps_empty_values_and_drops_only_separators() {
        // Three empty strings, no sections.
        assert_eq!(parse_counted("e\n\n\n\n", 3), vec![cells(&[Some("")]); 3]);
        // Two rows, then WITH TOTALS: blank separator + the (empty) totals row.
        assert_eq!(
            parse_counted("k\n0\n1\n\n\n", 2),
            vec![cells(&[Some("0")]), cells(&[Some("1")]), cells(&[Some("")])]
        );
        // Extremes only, then both.
        assert_eq!(
            parse_counted("n\n0\n1\n\n0\n1\n", 2),
            vec![
                cells(&[Some("0")]),
                cells(&[Some("1")]),
                cells(&[Some("0")]),
                cells(&[Some("1")])
            ]
        );
        assert_eq!(parse_counted("n\n0\n1\n\n9\n\n0\n1\n", 2).len(), 5);
    }

    #[test]
    fn uncounted_multi_column_skips_the_section_separator() {
        let rows = parse("a\tb\n1\t2\n\n3\t4\n").rows;
        assert_eq!(
            rows,
            vec![
                cells(&[Some("1"), Some("2")]),
                cells(&[Some("3"), Some("4")])
            ]
        );
    }

    #[test]
    fn counted_result_with_unexplained_records_is_an_error() {
        assert!(parse_names_only("a\n1\n2\n3\n", Some(1)).is_err());
        assert!(parse_names_only("a\n1\n", Some(4)).is_err());
    }

    #[rstest]
    #[case(r#"{"read_rows":"4","result_rows":"2","result_bytes":"9"}"#, Some(2))]
    #[case(r#"{"result_rows":"0"}"#, Some(0))]
    #[case(r#"{"read_rows":"4"}"#, None)]
    #[case("not json", None)]
    fn summary_header_gives_the_data_row_count(
        #[case] summary: &str,
        #[case] expected: Option<usize>,
    ) {
        assert_eq!(summary_result_rows(summary), expected);
    }

    #[test]
    fn exception_written_after_the_rows_is_extracted_by_its_tag() {
        let body = "x\n0\n0\n\r\n__exception__\r\nabcd\r\nCode: 395. DB::Exception: boom (X)\r\n31 abcd\r\n__exception__\r\n";
        assert_eq!(
            streamed_exception(body, "abcd").as_deref(),
            Some("Code: 395. DB::Exception: boom (X)")
        );
        // The same word inside data, a different tag, or no closing marker.
        assert_eq!(streamed_exception("x\n__exception__\n", "abcd"), None);
        assert_eq!(streamed_exception(body, "zzzz"), None);
        assert_eq!(
            streamed_exception("x\n\r\n__exception__\r\nabcd\r\nmsg\r\n", "abcd"),
            None
        );
    }

    // ---- live server (CLICKHOUSE_URL) -------------------------------------
    //
    // `CLICKHOUSE_URL=clickhouse://default@127.0.0.1:8123 cargo test -p
    // dbcrust-driver-clickhouse`; skipped when unset.

    async fn live_client(read_only: bool) -> Option<ClickHouseClient> {
        let url = std::env::var("CLICKHOUSE_URL").ok()?;
        let mut info = ConnectionInfo::parse_url(&url).expect("CLICKHOUSE_URL parses");
        if read_only {
            info.options.insert(
                dbcrust_core::options::OPT_HARDEN_READ_ONLY.to_string(),
                "1".to_string(),
            );
        }
        Some(
            ClickHouseClient::new(info)
                .await
                .expect("CLICKHOUSE_URL connects"),
        )
    }

    async fn live_rows(client: &ClickHouseClient, sql: &str) -> Vec<Vec<Option<String>>> {
        client
            .execute_query_structured(sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .rows
    }

    #[tokio::test]
    async fn live_connects_with_any_server_compression_default() {
        for read_only in [false, true] {
            let Some(client) = live_client(read_only).await else {
                eprintln!("skipping: CLICKHOUSE_URL is not set");
                return;
            };
            assert_eq!(
                live_rows(&client, "SELECT 1 AS one").await,
                vec![cells(&[Some("1")])]
            );
        }
    }

    #[tokio::test]
    async fn live_read_only_connection_refuses_writes() {
        let Some(client) = live_client(true).await else {
            return;
        };
        let error = client
            .execute_query_structured("CREATE TABLE dbcrust_ro_probe (a UInt8) ENGINE = Memory")
            .await
            .expect_err("readonly=1 must refuse DDL");
        assert!(error.to_string().contains("readonly"), "{error}");
    }

    #[tokio::test]
    async fn live_totals_and_extremes_with_several_columns() {
        let Some(client) = live_client(false).await else {
            return;
        };
        let rows = live_rows(
            &client,
            "SELECT toString(number % 2) AS k, count() AS c FROM numbers(4) \
             GROUP BY k WITH TOTALS ORDER BY k",
        )
        .await;
        assert_eq!(
            rows,
            vec![
                cells(&[Some("0"), Some("2")]),
                cells(&[Some("1"), Some("2")]),
                cells(&[Some(""), Some("4")]),
            ]
        );

        let rows = live_rows(
            &client,
            "SELECT number AS n, toString(number) AS s FROM numbers(3) SETTINGS extremes = 1",
        )
        .await;
        assert_eq!(
            rows,
            vec![
                cells(&[Some("0"), Some("0")]),
                cells(&[Some("1"), Some("1")]),
                cells(&[Some("2"), Some("2")]),
                cells(&[Some("0"), Some("0")]),
                cells(&[Some("2"), Some("2")]),
            ]
        );
    }

    #[tokio::test]
    async fn live_single_column_empty_strings_are_rows_and_totals_are_not_confused() {
        let Some(client) = live_client(false).await else {
            return;
        };
        // Three real empty strings.
        assert_eq!(
            live_rows(&client, "SELECT '' AS e FROM numbers(3)").await,
            vec![cells(&[Some("")]); 3]
        );
        // Two groups plus the totals row (an empty key): not four rows with a
        // stray separator row among them.
        assert_eq!(
            live_rows(
                &client,
                "SELECT toString(number % 2) AS k FROM numbers(4) GROUP BY k WITH TOTALS ORDER BY k"
            )
            .await,
            vec![cells(&[Some("0")]), cells(&[Some("1")]), cells(&[Some("")]),]
        );
        // Empty strings inside the data are data.
        assert_eq!(
            live_rows(
                &client,
                "SELECT if(number = 1, 'x', '') AS v FROM numbers(3) ORDER BY number"
            )
            .await,
            vec![cells(&[Some("")]), cells(&[Some("x")]), cells(&[Some("")])]
        );
    }

    #[tokio::test]
    async fn live_exception_after_rows_started_is_reported_as_the_exception() {
        let Some(client) = live_client(false).await else {
            return;
        };
        for sql in [
            "SELECT throwIf(number = 5) FROM numbers(10) SETTINGS max_block_size = 2",
            "SELECT number, throwIf(number = 150000) AS x FROM numbers(300000) SETTINGS max_block_size = 1000",
            "SELECT toString(number) FROM numbers(10) WHERE throwIf(number = 7) = 0 SETTINGS max_block_size = 2",
        ] {
            let error = client
                .execute_query_structured(sql)
                .await
                .expect_err("the server fails mid-stream");
            let text = error.to_string();
            assert!(
                text.contains("FUNCTION_THROW_IF_VALUE_IS_NON_ZERO"),
                "{sql}: {text}"
            );
            assert!(!text.contains("malformed"), "{sql}: {text}");
        }
    }

    // -- a fake HTTP endpoint: the requests it saw, and a canned answer --------

    type Reply = (u16, Vec<(&'static str, &'static str)>, String);

    /// Serve `answer(request_head)` for every request; returns the port and
    /// the request heads seen so far.
    async fn fake_clickhouse(
        answer: impl Fn(&str) -> Reply + Send + Sync + 'static,
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let n = stream.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break buffer.len();
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                    if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at;
                    }
                };
                let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
                // drain the body announced by content-length
                let length = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                let mut have = buffer.len().saturating_sub(head_end + 4);
                while have < length {
                    let n = stream.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    have += n;
                    buffer.extend_from_slice(&chunk[..n]);
                }
                let body_start = (head_end + 4).min(buffer.len());
                let request_body = String::from_utf8_lossy(&buffer[body_start..]).to_string();
                recorded
                    .lock()
                    .unwrap()
                    .push(format!("{head}\r\n\r\n{request_body}"));
                let (status, headers, body) = answer(&head);
                let mut response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (name, value) in headers {
                    response.push_str(&format!("{name}: {value}\r\n"));
                }
                response.push_str("\r\n");
                response.push_str(&body);
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (port, seen)
    }

    fn client_on(port: u16) -> ClickHouseClient {
        let mut client = test_client_with_auth(None, None);
        client.connection_info.port = Some(port);
        client.connection_info.host = Some("127.0.0.1".to_string());
        client
    }

    /// A read-only user (code 164) or a lower per-user cap (code 452) refuses
    /// the process-wide `max_execution_time`: the statement runs once more
    /// without it and the setting is not offered again in the session.
    #[rstest::rstest]
    #[case::read_only("164")]
    #[case::constraint("452")]
    #[tokio::test]
    async fn a_refused_server_limit_is_dropped_and_the_statement_runs(#[case] code: &'static str) {
        let (port, seen) = fake_clickhouse(move |head| {
            if head.contains("max_execution_time") {
                (
                    500,
                    vec![("X-ClickHouse-Exception-Code", code)],
                    "Code: 164. DB::Exception: Cannot modify 'max_execution_time' setting"
                        .to_string(),
                )
            } else {
                (
                    200,
                    vec![("X-ClickHouse-Summary", "{\"result_rows\":\"1\"}")],
                    "n\nUInt8\n1\n".to_string(),
                )
            }
        })
        .await;
        let client = client_on(port);
        let result = client
            .execute_query_structured("SELECT 1 AS n")
            .await
            .unwrap();
        assert_eq!(result.rows, vec![cells(&[Some("1")])]);
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "sent once with, once without"
        );
        assert!(
            seen.lock().unwrap()[1].contains("FORMAT TabSeparatedWithNamesAndTypes"),
            "the types of the columns are asked for: {:?}",
            seen.lock().unwrap()[1]
        );
        // and not again: one request, without the setting
        client
            .execute_query_structured("SELECT 1 AS n")
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(!seen[2].contains("max_execution_time"), "{}", seen[2]);
    }

    /// A broker's own limit is part of the connection: its refusal is an
    /// error, never silently dropped.
    #[tokio::test]
    async fn a_brokers_own_server_limit_is_not_retried_away() {
        let (port, seen) = fake_clickhouse(|_| {
            (
                500,
                vec![("X-ClickHouse-Exception-Code", "164")],
                "Code: 164. DB::Exception: readonly".to_string(),
            )
        })
        .await;
        let mut client = client_on(port);
        client.connection_info.options.insert(
            dbcrust_core::options::OPT_HARDEN_TIMEOUT_SECS.to_string(),
            "5".to_string(),
        );
        let error = client
            .execute_query_structured("SELECT 1")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Code: 164"), "{error}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// `TIMEOUT_EXCEEDED` written into a response that had already started
    /// (rows were streaming) is a timeout too, not a plain query error.
    #[tokio::test]
    async fn a_timeout_after_rows_started_is_a_timeout() {
        let body = "n\r\n1\r\n__exception__\r\nTAG\r\nCode: 159. DB::Exception: Timeout exceeded: elapsed 2000 ms\r\n60 TAG\r\n__exception__\r\n";
        let (port, _) = fake_clickhouse(move |_| {
            (
                200,
                vec![("X-ClickHouse-Exception-Tag", "TAG")],
                body.to_string(),
            )
        })
        .await;
        let error = client_on(port)
            .execute_query_structured("SELECT slow")
            .await
            .unwrap_err();
        assert!(matches!(error, DatabaseError::Timeout(_)), "{error:?}");
    }

    #[test]
    fn a_statement_with_its_own_format_is_recognised() {
        for (sql, expected) in [
            ("SELECT * FROM t FORMAT JSON", true),
            ("select 1 format JSONEachRow;", true),
            ("SELECT 1 FORMAT CSV SETTINGS max_threads = 1", true),
            ("SHOW TABLES FORMAT TSV", true),
            ("SELECT format('{}', a) FROM t", false),
            ("SELECT 'x FORMAT JSON'", false),
            ("SELECT 1 -- FORMAT JSON", false),
            ("SELECT a AS format FROM t", false),
            ("SELECT a FROM t ORDER BY format DESC", false),
            ("SELECT a FROM t ORDER BY format ASC LIMIT 3", false),
            ("SELECT * FROM t WHERE format = format", false),
            ("SELECT * FROM t WHERE a = 1 AND format = 'x'", false),
            ("ALTER TABLE t ADD COLUMN format String", false),
            (
                "ALTER TABLE t ADD COLUMN IF NOT EXISTS format String",
                false,
            ),
            (
                "CREATE TABLE t (a UInt8, format String) ENGINE = Memory",
                false,
            ),
            (
                "SELECT t.format, u.format FROM t JOIN u ON t.format = u.format",
                false,
            ),
            ("SELECT format FROM t", false),
            ("SELECT a, format FROM t", false),
            ("SELECT * FROM format", false),
            ("SELECT sum(format) FROM t GROUP BY format", false),
            ("SELECT `format` FROM t", false),
            (
                "SELECT x FROM t ORDER BY format SETTINGS max_threads = 1",
                false,
            ),
            ("SELECT * FROM t WHERE a = 1 FORMAT JSON", true),
            ("SELECT * FROM t ORDER BY a DESC FORMAT TSV", true),
            ("SELECT (1) FORMAT JSON;", true),
            ("SELECT 'a' FORMAT Vertical", true),
            ("DESCRIBE TABLE t FORMAT JSON", true),
            ("INSERT INTO t FORMAT JSONEachRow {\"a\":1}", false),
            ("SELECT 1", false),
        ] {
            assert_eq!(has_own_format_clause(sql), expected, "{sql}");
        }
    }

    /// The statement used to run, return nothing the client could use and be
    /// reported as an empty result; it is refused before any request.
    #[tokio::test]
    async fn a_statement_with_its_own_format_is_refused_with_the_way_out() {
        let (port, seen) = fake_clickhouse(|_| (200, vec![], String::new())).await;
        let error = client_on(port)
            .execute_query_structured("SELECT 1 AS a FORMAT JSON")
            .await
            .unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("own FORMAT") && text.contains("-o/--format"),
            "{text}"
        );
        assert!(seen.lock().unwrap().is_empty(), "no request was sent");
    }

    /// An INSERT carries no FORMAT clause (its `VALUES` tail is data: appending
    /// one made the server fail to parse it); a SELECT does.
    #[test]
    fn only_a_statement_that_can_return_rows_gets_a_format_clause() {
        for (sql, expected) in [
            ("SELECT 1", true),
            ("  -- c\n WITH x AS (SELECT 1) SELECT * FROM x", true),
            ("CREATE TABLE t (a UInt8) ENGINE = Memory", true),
            ("INSERT INTO t VALUES (1, ['a'])", false),
            ("  insert into t select 1;", false),
            ("/* c */ INSERT INTO t FORMAT JSONEachRow {\"a\":1}", false),
        ] {
            assert_eq!(takes_format_clause(sql), expected, "{sql}");
        }
    }

    /// A statement with no output (DDL, INSERT) has no result set at all.
    #[tokio::test]
    async fn a_statement_without_output_has_no_result_set() {
        let (port, _) = fake_clickhouse(|_| (200, vec![], String::new())).await;
        let result = client_on(port)
            .execute_query_structured("CREATE TABLE t (a UInt8) ENGINE = Memory")
            .await
            .unwrap();
        assert!(
            result.columns.is_empty() && result.rows.is_empty(),
            "{result:?}"
        );
        // and the table has nothing to print (no empty header line either)
        let display = client_on(port)
            .execute_query_display("CREATE TABLE t (a UInt8) ENGINE = Memory")
            .await
            .unwrap();
        assert!(display.rows.is_empty(), "{:?}", display.rows);
    }

    /// An array that the display decorates keeps the text the server sent for
    /// json/csv/Python; a plain value has none.
    #[tokio::test]
    async fn decorated_cells_keep_the_servers_text() {
        let (port, _) = fake_clickhouse(|_| (200, vec![], String::new())).await;
        let client = client_on(port);
        let structured = StructuredQueryResult {
            columns: vec!["id".to_string(), "tags".to_string(), "name".to_string()],
            rows: vec![vec![
                Some("1".to_string()),
                Some("[1,2,3]".to_string()),
                Some("a".to_string()),
            ]],
        };
        let display = client.display(structured);
        assert_ne!(display.rows[1][1], "[1,2,3]", "tables show the decoration");
        assert_eq!(display.nulls.machine(0, 1), Some("[1,2,3]"));
        assert_eq!(display.nulls.machine(0, 0), None);
        assert_eq!(display.nulls.machine(0, 2), None);
    }

    #[test]
    fn the_exception_code_of_a_server_message() {
        assert_eq!(
            message_exception_code("Code: 159. DB::Exception: x"),
            Some("159")
        );
        assert_eq!(
            message_exception_code("  Code: 62. DB::Exception"),
            Some("62")
        );
        assert_eq!(message_exception_code("boom"), None);
        assert_eq!(message_exception_code("Code: . x"), None);
    }
}
