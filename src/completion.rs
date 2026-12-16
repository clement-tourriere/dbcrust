//! Enhanced SQL autocompletion system
//! Complete rewrite with proper SQL parsing and context awareness

// Locks are held across awaits for database metadata operations
#![allow(clippy::await_holding_lock)]

use crate::command_completion::CommandCompletionManager;
use crate::commands::CommandShortcut;
use crate::completion_provider::TableInfo;
use crate::config::Config;
use crate::database::{DatabaseType, MetadataProvider};
use crate::db::Database;
use crate::sql_parser::{ExpectedElement, SqlClause, SqlContext};
use crate::sql_parser_trait::{
    CompletionHintCategory, EnhancedSqlContext, SqlParserEngine, SqlParserFactory,
};
use nu_ansi_term::{Color, Style};
use reedline::{Completer, Span, Suggestion};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strum::IntoEnumIterator;
use tracing::debug;

/// No-op completer when autocomplete is disabled
pub struct NoopCompleter {}

impl Completer for NoopCompleter {
    fn complete(&mut self, _line: &str, _pos: usize) -> Vec<Suggestion> {
        Vec::new()
    }
}

/// Enhanced SQL completer with proper parsing and context awareness
pub struct SqlCompleter {
    database: Arc<Mutex<Database>>,
    config: Arc<Mutex<Config>>,
    command_manager: CommandCompletionManager,
    /// Cache for schemas
    schema_cache: Option<Vec<String>>,
    /// Cache for tables by schema
    table_cache: HashMap<String, Vec<TableInfo>>,
    /// Cache for columns by table
    column_cache: HashMap<String, Vec<String>>,
    /// Last database name for cache invalidation
    last_db_name: Option<String>,
    /// Shared state to access full line buffer content
    full_line_buffer: Arc<Mutex<Option<String>>>,
    /// Lookups that failed or came back empty, left alone for a while
    backoff: LookupBackoff,
}

/// How long a lookup that timed out, failed or found nothing is not repeated.
const LOOKUP_BACKOFF: Duration = Duration::from_secs(30);

/// Lookups completion skips for a short time: a slow catalog is not asked
/// again on every keypress, and a typo'd table does not cost a round trip per
/// Tab. Never a permanent answer: the entry expires and the lookup is retried.
#[derive(Default)]
struct LookupBackoff {
    until: Mutex<HashMap<String, Instant>>,
}

impl LookupBackoff {
    fn is_skipped(&self, key: &str, now: Instant) -> bool {
        self.until
            .lock()
            .unwrap()
            .get(key)
            .is_some_and(|until| now < *until)
    }

    fn skip(&self, key: &str, now: Instant) {
        self.until
            .lock()
            .unwrap()
            .insert(key.to_string(), now + LOOKUP_BACKOFF);
    }

    fn clear(&self) {
        self.until.lock().unwrap().clear();
    }
}

/// The hint for the lookup that timed out last, printed by the REPL between
/// prompts (printing while the line editor owns the terminal would garble the
/// prompt).
static SLOW_CATALOG_HINT: Mutex<Option<String>> = Mutex::new(None);

/// The pending "autocomplete gave up on a slow catalog" hint, once.
pub fn take_slow_catalog_hint() -> Option<String> {
    SLOW_CATALOG_HINT.lock().unwrap().take()
}

fn note_slow_catalog(what: &str, limit: Duration) {
    *SLOW_CATALOG_HINT.lock().unwrap() = Some(format!(
        "Autocomplete gave up on {what} after {} s and skips it for {} s. If your catalog is \
         just slow, raise metadata_timeout_seconds (\\config set metadata_timeout_seconds 30; \
         applies to the next connection).",
        limit.as_secs_f64(),
        LOOKUP_BACKOFF.as_secs()
    ));
}

/// Command completion types for smart classification
#[derive(Debug, PartialEq)]
#[allow(clippy::enum_variant_names)]
enum CommandCompletionType {
    /// Simple argument completion (e.g., \vd, \s, \ss)
    ArgumentCompletion(String),
    /// SQL completion after command (e.g., \ef, \er, \ex)
    SqlCompletion(String, usize),
    /// Complex multi-part completion (e.g., \ns)
    ComplexCompletion(String),
    /// Performance-optimized direct completion (e.g., \d, \c, \n)
    DirectCompletion(String),
}

/// FROM clause completion states
#[derive(Debug, PartialEq)]
enum FromClauseState {
    /// Right after FROM keyword - expecting table name
    ExpectingTable,
    /// Partially typing a table name (e.g., "cat" → "categories")
    TypingTable,
    /// Complete table specified - expecting keywords (WHERE, JOIN, etc.)
    AfterTable,
    /// Partially typing a keyword after table (e.g., "wh" → "WHERE")
    TypingKeyword,
}

impl SqlCompleter {
    pub fn new(database: Arc<Mutex<Database>>, config: Arc<Mutex<Config>>) -> Self {
        let command_manager =
            CommandCompletionManager::new(Arc::clone(&database), Arc::clone(&config));

        Self {
            database,
            config,
            command_manager,
            schema_cache: None,
            table_cache: HashMap::new(),
            column_cache: HashMap::new(),
            last_db_name: None,
            full_line_buffer: Arc::new(Mutex::new(None)),
            backoff: LookupBackoff::default(),
        }
    }

    pub fn new_with_line_buffer(
        database: Arc<Mutex<Database>>,
        config: Arc<Mutex<Config>>,
        full_line_buffer: Arc<Mutex<Option<String>>>,
    ) -> Self {
        let command_manager =
            CommandCompletionManager::new(Arc::clone(&database), Arc::clone(&config));

        Self {
            database,
            config,
            command_manager,
            schema_cache: None,
            table_cache: HashMap::new(),
            column_cache: HashMap::new(),
            last_db_name: None,
            full_line_buffer,
            backoff: LookupBackoff::default(),
        }
    }

    /// Clear all caches
    pub fn clear_cache(&mut self) {
        self.schema_cache = None;
        self.table_cache.clear();
        self.column_cache.clear();
        self.backoff.clear();
    }

    /// Classify command completion type for smart handling
    fn classify_command(&self, line: &str) -> Option<CommandCompletionType> {
        tracing::debug!("classify_command: analyzing line '{}'", line);

        // Check for SQL-aware commands FIRST (highest priority)
        if line.starts_with("\\ef ") || line.starts_with("\\er ") || line.starts_with("\\ex ") {
            let cmd = &line[..3]; // \ef, \er, \ex
            let sql_start = 4; // After command and space
            tracing::debug!("classify_command: SQL completion for {}", cmd);
            return Some(CommandCompletionType::SqlCompletion(
                cmd.to_string(),
                sql_start,
            ));
        }

        // Check for complex commands
        if line.starts_with("\\ns ") {
            tracing::debug!("classify_command: Complex completion for \\ns");
            return Some(CommandCompletionType::ComplexCompletion("\\ns".to_string()));
        }

        // Check for performance-optimized direct completions
        if line.starts_with("\\d ")
            || line.starts_with("\\c ")
            || line.starts_with("\\n ")
            || line.starts_with("\\nd ")
        {
            let cmd = line.split_whitespace().next()?.to_string();
            tracing::debug!("classify_command: Direct completion for {}", cmd);
            return Some(CommandCompletionType::DirectCompletion(cmd));
        }

        // Check for simple argument completion commands using regex
        let regex = Regex::new(r"^\\([a-zA-Z]+)\s").unwrap();
        if let Some(captures) = regex.captures(line) {
            let command = format!("\\{}", captures.get(1)?.as_str());

            // Validate against CommandShortcut enum
            for shortcut in CommandShortcut::iter() {
                if shortcut.command() == command {
                    tracing::debug!("classify_command: Argument completion for {}", command);
                    return Some(CommandCompletionType::ArgumentCompletion(command));
                }
            }
        }

        tracing::debug!("classify_command: No classification found");
        None
    }

    /// Check if cache needs invalidation
    fn check_cache_validity(&mut self) {
        let (current_db, _has_connection) = {
            let db_guard = self.database.lock().unwrap();
            (
                db_guard.get_current_db(),
                db_guard.has_database_connection(),
            )
        };

        if self.last_db_name.as_ref() != Some(&current_db) {
            self.clear_cache();
            self.last_db_name = Some(current_db);
        }
    }

    /// The limit of one completion lookup, for the hint.
    fn lookup_limit(&self) -> Duration {
        self.database.lock().unwrap().completion_metadata_limit()
    }

    /// What a finished lookup means for the next ones: `Some(answer)` for a
    /// real, non-empty answer; `None` otherwise, with the lookup left alone for
    /// [`LOOKUP_BACKOFF`]. A timeout also queues the hint naming
    /// `metadata_timeout_seconds`. Nothing is ever remembered as a permanent
    /// empty answer.
    fn settle<T>(
        &self,
        key: &str,
        what: &str,
        now: Instant,
        result: Result<Vec<T>, Box<dyn std::error::Error>>,
    ) -> Option<Vec<T>> {
        match result {
            Ok(answer) if !answer.is_empty() => Some(answer),
            Ok(_) => {
                // Nothing there (a typo, a table not created yet): ask again
                // after a while, not on every Tab
                self.backoff.skip(key, now);
                None
            }
            Err(error) => {
                if dbcrust_app::metadata_timeout::is_timeout_error(&*error) {
                    note_slow_catalog(what, self.lookup_limit());
                }
                debug!("[SqlCompleter] {what} failed: {error}");
                self.backoff.skip(key, now);
                None
            }
        }
    }

    /// Run one completion lookup against the database, blocking the prompt for
    /// at most the metadata limit. `Err` also when there is no runtime or
    /// connection.
    fn blocking_lookup<T>(
        &self,
        fetch: impl for<'a> FnOnce(
            &'a mut Database,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, Box<dyn std::error::Error>>> + 'a>,
        >,
    ) -> Result<T, Box<dyn std::error::Error>> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err("no tokio runtime for the completion lookup".into());
        }
        let database = Arc::clone(&self.database);
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let mut guard = database.lock().unwrap();
                fetch(&mut guard).await
            })
        })
    }

    /// Get schemas (with caching)
    #[allow(dead_code)]
    fn get_schemas(&mut self) -> Vec<String> {
        self.get_schemas_at(Instant::now())
    }

    fn get_schemas_at(&mut self, now: Instant) -> Vec<String> {
        if let Some(ref schemas) = self.schema_cache {
            return schemas.clone();
        }
        if self.backoff.is_skipped("schemas", now) {
            return vec![];
        }
        let result = self.blocking_lookup(|db| Box::pin(db.get_schemas_for_completion()));
        match self.settle("schemas", "the schema lookup", now, result) {
            Some(schemas) => {
                self.schema_cache = Some(schemas.clone());
                schemas
            }
            None => vec![],
        }
    }

    /// Get tables for a schema (with caching)
    fn get_tables(&mut self, schema: Option<&str>) -> Vec<TableInfo> {
        self.get_tables_at(schema, Instant::now())
    }

    fn get_tables_at(&mut self, schema: Option<&str>, now: Instant) -> Vec<TableInfo> {
        let cache_key = schema.unwrap_or("").to_string();
        if let Some(tables) = self.table_cache.get(&cache_key) {
            return tables.clone();
        }
        let backoff_key = format!("tables:{cache_key}");
        if self.backoff.is_skipped(&backoff_key, now) {
            return vec![];
        }

        let schema_owned = schema.map(|s| s.to_string());
        let lookup_schema = schema_owned.clone();
        let result = self.blocking_lookup(|db| {
            Box::pin(async move {
                db.get_tables_and_views_for_completion(lookup_schema.as_deref())
                    .await
            })
        });
        match self.settle(&backoff_key, "the table lookup", now, result) {
            Some(names) => {
                let tables: Vec<TableInfo> = names
                    .into_iter()
                    .map(|name| TableInfo {
                        schema: schema_owned.clone(),
                        name,
                        table_type: crate::completion_provider::TableType::Table,
                    })
                    .collect();
                self.table_cache.insert(cache_key, tables.clone());
                tables
            }
            None => vec![],
        }
    }

    /// Get the database type from the connection info
    fn get_database_type(&self) -> DatabaseType {
        let db_guard = self.database.lock().unwrap();
        if let Some(connection_info) = db_guard.get_connection_info() {
            connection_info.database_type.clone()
        } else {
            // Default to PostgreSQL if we can't determine the type
            DatabaseType::PostgreSQL
        }
    }

    /// Analyze the current state in FROM clause for accurate completion
    fn analyze_from_clause_state(
        &self,
        _sql: &str,
        cursor_pos: usize,
        context: &SqlContext,
        current_word: &str,
    ) -> FromClauseState {
        // If no tables parsed yet, we're expecting/typing a table name
        if context.tables.is_empty() {
            if current_word.is_empty() {
                return FromClauseState::ExpectingTable;
            } else {
                return FromClauseState::TypingTable;
            }
        }

        // We have parsed tables - check if cursor is after a complete table reference
        for table_ref in &context.tables {
            let table_end_pos = table_ref.position + table_ref.table.len();

            // Add alias length if present
            let total_table_ref_end = if let Some(alias) = &table_ref.alias {
                // Account for "table alias" pattern (table + space + alias)
                table_end_pos + 1 + alias.len()
            } else {
                table_end_pos
            };

            // If cursor is after this table reference
            if cursor_pos > total_table_ref_end {
                // Check if we're typing a keyword
                if !current_word.is_empty() {
                    // Check if current word could be a SQL keyword
                    if self.could_be_sql_keyword(current_word) {
                        return FromClauseState::TypingKeyword;
                    }
                }
                return FromClauseState::AfterTable;
            }
        }

        // Fallback: if we have tables but cursor position analysis failed
        if current_word.is_empty() {
            FromClauseState::AfterTable
        } else if self.could_be_sql_keyword(current_word) {
            FromClauseState::TypingKeyword
        } else {
            FromClauseState::TypingTable
        }
    }

    /// Format a metadata table name for insertion into SQL.
    fn format_table_completion(name: &str, database_type: DatabaseType) -> String {
        if database_type == DatabaseType::Elasticsearch
            && crate::database::elasticsearch_index_needs_quoting(name)
        {
            return format!("\"{}\"", name.replace('"', "\"\""));
        }
        if database_type == DatabaseType::PostgreSQL {
            // Quote-aware split so packed names like `analytics."v1.events"`
            // round-trip instead of becoming a 3-part reference.
            let (schema, table) = crate::db::metadata_table_parts(name, &database_type);
            let quoted_table = crate::sql_parser_trait::parsing_utils::quote_identifier(
                &table,
                database_type.clone(),
            );
            return match schema {
                Some(schema) => format!(
                    "{}.{quoted_table}",
                    crate::sql_parser_trait::parsing_utils::quote_identifier(
                        &schema,
                        database_type
                    )
                ),
                None => quoted_table,
            };
        }
        crate::sql_parser_trait::parsing_utils::quote_identifier(name, database_type)
    }

    /// Format a column/field name for insertion into SQL.
    ///
    /// `dotted_is_nested_path` says whether a dot means path traversal
    /// (Elasticsearch/Mongo fields always; DataFusion struct access only when
    /// the head segment is itself a column). A flat DataFusion column whose
    /// name contains a literal dot must be quoted whole — `"price"."usd"`
    /// resolves as relation.column, `"price.usd"` as the column.
    fn format_column_completion(
        name: &str,
        database_type: DatabaseType,
        dotted_is_nested_path: bool,
    ) -> String {
        let split_dotted = match database_type {
            DatabaseType::MongoDB | DatabaseType::Elasticsearch => true,
            DatabaseType::Parquet | DatabaseType::CSV | DatabaseType::JSON => dotted_is_nested_path,
            // A DuckDB column called `a.b` is that name; struct fields are
            // reached by the user typing `col.field`
            _ => false,
        };
        if split_dotted && name.contains('.') {
            return name
                .split('.')
                .map(|part| {
                    crate::sql_parser_trait::parsing_utils::quote_identifier(
                        part,
                        database_type.clone(),
                    )
                })
                .collect::<Vec<_>>()
                .join(".");
        }
        crate::sql_parser_trait::parsing_utils::quote_identifier(name, database_type)
    }

    /// True when a dotted name is a nested/struct path — its head segment
    /// exists as a column of the same table (e.g. Parquet struct `data` with
    /// path `data.inner`), as opposed to a flat name containing a dot.
    fn dotted_head_is_known_column(name: &str, columns: &[String]) -> bool {
        match name.split_once('.') {
            Some((head, _)) => columns.iter().any(|column| column == head),
            None => false,
        }
    }

    /// Build table name suggestions filtered by substring match with backend quoting.
    fn build_table_suggestions(
        &mut self,
        lower_prefix: &str,
        word_start: usize,
        pos: usize,
    ) -> Vec<Suggestion> {
        let mut suggestions = Vec::new();
        let tables = self.get_tables(None);
        let database_type = self.get_database_type();

        for table in tables {
            if lower_prefix.is_empty() || table.name.to_lowercase().contains(lower_prefix) {
                let clean_name = if let Some(hint_pos) = table.name.find(" (use ") {
                    &table.name[..hint_pos]
                } else {
                    &table.name
                };

                let value = Self::format_table_completion(clean_name, database_type.clone());

                suggestions.push(Suggestion {
                    value,
                    description: Some("Table".to_string()),
                    span: Span {
                        start: word_start,
                        end: pos,
                    },
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Green)),
                    ..Default::default()
                });
            }
        }

        suggestions
    }

    /// Check if a partial word could be a SQL keyword
    fn could_be_sql_keyword(&self, word: &str) -> bool {
        let upper_word = word.to_uppercase();
        let sql_keywords = [
            "WHERE",
            "JOIN",
            "INNER",
            "LEFT",
            "RIGHT",
            "FULL",
            "OUTER",
            "CROSS",
            "ON",
            "USING",
            "GROUP",
            "ORDER",
            "HAVING",
            "LIMIT",
            "OFFSET",
            "UNION",
            "INTERSECT",
            "EXCEPT",
            "AND",
            "OR",
            "NOT",
        ];

        // Check if any SQL keyword starts with this word
        sql_keywords
            .iter()
            .any(|keyword| keyword.starts_with(&upper_word))
    }

    /// Get columns for a table (with caching)
    fn get_columns(&mut self, table: &str) -> Vec<String> {
        self.get_columns_at(table, Instant::now())
    }

    fn get_columns_at(&mut self, table: &str, now: Instant) -> Vec<String> {
        if let Some(columns) = self.column_cache.get(table) {
            return columns.clone();
        }
        let backoff_key = format!("columns:{table}");
        if self.backoff.is_skipped(&backoff_key, now) {
            return vec![];
        }
        if !self.database.lock().unwrap().has_database_connection() {
            return vec![];
        }

        let table_owned = table.to_string();
        let result = self.blocking_lookup(|db| {
            Box::pin(async move { db.get_columns_for_completion(&table_owned).await })
        });
        match self.settle(&backoff_key, "a column lookup", now, result) {
            Some(columns) => {
                self.column_cache.insert(table.to_string(), columns.clone());
                columns
            }
            None => vec![],
        }
    }

    fn get_search_qualifiers(&self) -> Vec<String> {
        let now = Instant::now();
        if self.backoff.is_skipped("qualifiers", now) {
            return Vec::new();
        }
        let result = self.blocking_lookup(|db| {
            Box::pin(async move {
                match db.completion_metadata_provider() {
                    Some(provider) => provider
                        .get_search_qualifiers()
                        .await
                        .map_err(|e| Box::new(e) as Box<dyn std::error::Error>),
                    None => Ok(Vec::new()),
                }
            })
        });
        self.settle("qualifiers", "the qualifier lookup", now, result)
            .unwrap_or_default()
    }

    fn complete_white_dragon_qualifier(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        let word_start = line[..pos]
            .rfind(char::is_whitespace)
            .map_or(0, |index| index + 1);
        let current = &line[word_start..pos];
        if current.contains(':') {
            return Vec::new();
        }
        let lower = current.to_ascii_lowercase();
        let fields = self.get_search_qualifiers();

        let mut suggestions = Vec::new();
        if line[..word_start].trim().is_empty() && !lower.is_empty() && "select".starts_with(&lower)
        {
            suggestions.push(Suggestion {
                value: "SELECT".to_string(),
                description: Some("White Dragon SQL query".to_string()),
                span: Span {
                    start: word_start,
                    end: pos,
                },
                append_whitespace: true,
                extra: None,
                style: Some(Style::new().fg(Color::Blue)),
                ..Default::default()
            });
        }
        suggestions.extend(
            fields
                .into_iter()
                .filter(|field| lower.is_empty() || field.to_ascii_lowercase().contains(&lower))
                .map(|field| Suggestion {
                    value: format!("{field}:"),
                    description: Some("White Dragon qualifier".to_string()),
                    span: Span {
                        start: word_start,
                        end: pos,
                    },
                    append_whitespace: false,
                    extra: None,
                    style: Some(Style::new().fg(Color::Cyan)),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        );
        suggestions.extend(
            ["AND", "OR", "NOT"]
                .into_iter()
                .filter(|operator| {
                    lower.is_empty() || operator.to_ascii_lowercase().starts_with(&lower)
                })
                .map(|operator| Suggestion {
                    value: operator.to_string(),
                    description: Some("White Dragon boolean operator".to_string()),
                    span: Span {
                        start: word_start,
                        end: pos,
                    },
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Blue)),
                    ..Default::default()
                }),
        );
        suggestions
    }

    /// Redis input is a command line: the first word is a command, the others
    /// are mostly key names (from the sampled key listing).
    fn complete_redis_command_line(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        let word_start = line[..pos]
            .rfind(char::is_whitespace)
            .map_or(0, |index| index + 1);
        let current = &line[word_start..pos];
        let span = Span {
            start: word_start,
            end: pos,
        };
        if line[..word_start].trim().is_empty() {
            let lower = current.to_ascii_lowercase();
            return crate::redis_command::COMMON_COMMANDS
                .iter()
                .filter(|command| command.to_ascii_lowercase().starts_with(&lower))
                .map(|command| Suggestion {
                    value: (*command).to_string(),
                    description: Some("Redis command".to_string()),
                    span,
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Blue)),
                    ..Default::default()
                })
                .collect();
        }
        // Keys are case-sensitive; a typed opening quote is not part of the key
        let prefix = current.trim_start_matches('"');
        self.get_tables(None)
            .into_iter()
            .filter(|table| table.name.starts_with(prefix))
            .take(50)
            .map(|table| Suggestion {
                value: crate::redis_command::quote_argument(&table.name),
                description: Some("Redis key".to_string()),
                span,
                append_whitespace: true,
                extra: None,
                style: Some(Style::new().fg(Color::Cyan)),
                ..Default::default()
            })
            .collect()
    }

    /// S3 input is a command line: the first word is a command, the others
    /// are mostly keys and prefixes (from the listing at the current prefix).
    fn complete_s3_command_line(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        let word_start = line[..pos]
            .rfind(char::is_whitespace)
            .map_or(0, |index| index + 1);
        let current = &line[word_start..pos];
        let span = Span {
            start: word_start,
            end: pos,
        };
        if line[..word_start].trim().is_empty() {
            let lower = current.to_ascii_lowercase();
            return crate::s3_command::verbs()
                .filter(|verb| verb.name().starts_with(&lower))
                .map(|verb| Suggestion {
                    value: verb.name().to_string(),
                    description: Some(verb.description().to_string()),
                    span,
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Blue)),
                    ..Default::default()
                })
                .collect();
        }
        // Keys are case-sensitive; a typed opening quote is not part of the key
        let prefix = current.trim_start_matches(['\'', '"']);
        self.get_tables(None)
            .into_iter()
            .filter(|table| table.name.starts_with(prefix))
            .take(50)
            .map(|table| {
                let is_prefix = table.name.ends_with('/');
                Suggestion {
                    value: crate::s3_command::quote_argument(&table.name),
                    description: Some(
                        if is_prefix { "S3 prefix" } else { "S3 object" }.to_string(),
                    ),
                    span,
                    // a prefix is usually continued, an object ends the word
                    append_whitespace: !is_prefix,
                    extra: None,
                    style: Some(Style::new().fg(Color::Cyan)),
                    ..Default::default()
                }
            })
            .collect()
    }

    /// DynamoDB input is a command line (`scan Orders --limit 5`) or a PartiQL
    /// `SELECT`. The first word completes to a command (or SELECT); after a
    /// command the words are table names, `--flags` and key attributes. `None`
    /// leaves a PartiQL statement to the SQL completion.
    fn complete_dynamodb_command_line(
        &mut self,
        line: &str,
        pos: usize,
    ) -> Option<Vec<Suggestion>> {
        let word_start = line[..pos]
            .rfind(char::is_whitespace)
            .map_or(0, |index| index + 1);
        let current = &line[word_start..pos];
        let span = Span {
            start: word_start,
            end: pos,
        };
        let first_word = line.split_whitespace().next().unwrap_or_default();
        let verb = first_word.parse::<crate::dynamodb_command::Verb>().ok();
        if line[..word_start].trim().is_empty() {
            let lower = current.to_ascii_lowercase();
            let mut suggestions: Vec<Suggestion> = crate::dynamodb_command::verbs()
                .filter(|verb| verb.name().starts_with(&lower))
                .map(|verb| Suggestion {
                    value: verb.name().to_string(),
                    description: Some(verb.description().to_string()),
                    span,
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Blue)),
                    ..Default::default()
                })
                .collect();
            if "select".starts_with(&lower) {
                suggestions.push(Suggestion {
                    value: "SELECT".to_string(),
                    description: Some("PartiQL read".to_string()),
                    span,
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Blue)),
                    ..Default::default()
                });
            }
            return Some(suggestions);
        }
        // Past the first word: only a command is completed here
        verb?;
        if current.starts_with('-') {
            return Some(
                ["--limit", "--index", "--desc"]
                    .iter()
                    .filter(|flag| flag.starts_with(current))
                    .map(|flag| Suggestion {
                        value: flag.to_string(),
                        description: None,
                        span,
                        append_whitespace: true,
                        extra: None,
                        style: Some(Style::new().fg(Color::Yellow)),
                        ..Default::default()
                    })
                    .collect(),
            );
        }
        let prefix = current.trim_start_matches(['\'', '"']);
        Some(
            self.get_tables(None)
                .into_iter()
                .filter(|table| table.name.starts_with(prefix))
                .take(50)
                .map(|table| Suggestion {
                    value: crate::s3_command::quote_argument(&table.name),
                    description: Some("DynamoDB table".to_string()),
                    span,
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Cyan)),
                    ..Default::default()
                })
                .collect(),
        )
    }

    /// CloudWatch Logs input is a command line (`tail /app --since 5m`) or a Logs
    /// Insights query, optionally prefixed by `since` / `between` / `--group`.
    /// The first word completes to a command, a prefix keyword or an Insights
    /// command; after a command the words are log groups and flags; inside a
    /// query the Insights words and `@fields` complete.
    fn complete_cloudwatch_command_line(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        let word_start = line[..pos]
            .rfind(|c: char| c.is_whitespace() || c == '|' || c == ',')
            .map_or(0, |index| index + 1);
        let current = &line[word_start..pos];
        let span = Span {
            start: word_start,
            end: pos,
        };
        let suggest = |value: &str, description: Option<&str>, color: Color| Suggestion {
            value: value.to_string(),
            description: description.map(str::to_string),
            span,
            append_whitespace: true,
            extra: None,
            style: Some(Style::new().fg(color)),
            ..Default::default()
        };
        let first_word = line.split_whitespace().next().unwrap_or_default();
        let verb = first_word.parse::<crate::cloudwatch_command::Verb>().ok();
        let lower = current.to_ascii_lowercase();
        if line[..word_start].trim().is_empty() {
            let mut suggestions: Vec<Suggestion> = crate::cloudwatch_command::verbs()
                .filter(|verb| verb.name().starts_with(&lower))
                .map(|verb| suggest(verb.name(), Some(verb.description()), Color::Blue))
                .collect();
            for word in ["since", "between", "--group"] {
                if word.starts_with(&lower) {
                    suggestions.push(suggest(word, Some("query window / groups"), Color::Yellow));
                }
            }
            suggestions.extend(
                crate::cloudwatch_command::INSIGHTS_COMMANDS
                    .iter()
                    .filter(|word| word.to_ascii_lowercase().starts_with(&lower))
                    .map(|word| suggest(word, Some("Logs Insights"), Color::Blue)),
            );
            return suggestions;
        }
        if let Some(verb) = verb {
            if verb == crate::cloudwatch_command::Verb::Help {
                return Vec::new();
            }
            if current.starts_with('-') {
                return ["--limit", "--since", "--filter"]
                    .iter()
                    .filter(|flag| flag.starts_with(current))
                    .map(|flag| suggest(flag, None, Color::Yellow))
                    .collect();
            }
            return self
                .get_tables(None)
                .into_iter()
                .filter(|table| table.name.starts_with(current))
                .take(50)
                .map(|table| suggest(&table.name, Some("log group"), Color::Cyan))
                .collect();
        }
        // inside a query
        if current.starts_with('@') {
            return [
                "@timestamp",
                "@message",
                "@logStream",
                "@log",
                "@ingestionTime",
            ]
            .iter()
            .filter(|field| field.starts_with(current))
            .map(|field| suggest(field, Some("field"), Color::Cyan))
            .collect();
        }
        if current.starts_with('-') {
            return ["--group"]
                .iter()
                .filter(|flag| flag.starts_with(current))
                .map(|flag| suggest(flag, None, Color::Yellow))
                .collect();
        }
        let mut words: Vec<&str> = crate::cloudwatch_command::INSIGHTS_COMMANDS.to_vec();
        words.extend(
            crate::database::DatabaseTypeExt::sql_functions(&DatabaseType::CloudWatchLogs)
                .iter()
                .copied(),
        );
        words.sort_unstable();
        words.dedup();
        words
            .into_iter()
            .filter(|word| !lower.is_empty() && word.to_ascii_lowercase().starts_with(&lower))
            .map(|word| suggest(word, Some("Logs Insights"), Color::Blue))
            .collect()
    }

    /// Delegate to the command manager's argument completion without
    /// re-entering complete_backslash_commands: classify_command would route
    /// a "\ns " line straight back into complete_ns_command — infinite mutual
    /// recursion and a stack-overflow abort on Tab.
    fn complete_command_arguments(&mut self, cmd: &str, line: &str, pos: usize) -> Vec<Suggestion> {
        let args_start = cmd.len() + 1; // After command and space
        if line.len() < args_start {
            return Vec::new();
        }
        let args = &line[args_start..];
        let args_pos = pos.saturating_sub(args_start);

        match tokio::runtime::Handle::try_current() {
            Ok(_) => tokio::task::block_in_place(|| {
                let handle = tokio::runtime::Handle::current();
                handle.block_on(async {
                    let mut suggestions = self
                        .command_manager
                        .get_argument_completions(cmd, args, args_pos)
                        .await;

                    // Adjust spans to account for command prefix
                    for suggestion in &mut suggestions {
                        suggestion.span.start += args_start;
                        suggestion.span.end += args_start;
                    }

                    suggestions
                })
            }),
            Err(_) => {
                debug!("No tokio runtime for command argument completion");
                Vec::new()
            }
        }
    }

    /// Complete \ns command with complex syntax: \ns query_name SQL_QUERY [--flags]
    fn complete_ns_command(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        debug!("Completing \\ns command: '{}', pos: {}", line, pos);

        // Parse the \ns command structure
        let content = &line[4..]; // Remove "\ns "
        let parts: Vec<&str> = content.split_whitespace().collect();

        if parts.is_empty() || (parts.len() == 1 && pos <= 4 + parts[0].len()) {
            // Completing query name (first argument)
            debug!("Completing query name for \\ns");
            return self.complete_command_arguments("\\ns", line, pos);
        }

        // Find the position ranges for different parts
        let query_name_end = if let Some(first_space) = content.find(' ') {
            4 + first_space // \ns + space + query_name + space
        } else {
            line.len()
        };

        // Check if we're completing flags (position after --)
        let mut flag_start_pos = None;
        let mut in_flags = false;

        // Look for flag patterns in the line
        for (i, part) in parts.iter().enumerate().skip(1) {
            // Skip query name
            if part.starts_with("--") {
                // Calculate the position of this flag in the original line
                let parts_before: String = parts[..i].join(" ");
                flag_start_pos = Some(4 + parts_before.len() + 1); // \ns + space + parts before + space

                // Check if cursor is in the flag area
                let flag_area_start = flag_start_pos.unwrap();
                if pos >= flag_area_start {
                    in_flags = true;
                    break;
                }
            }
        }

        if in_flags {
            // Completing flags - delegate to CommandCompletionManager
            debug!("Completing flags for \\ns command");
            return self.complete_command_arguments("\\ns", line, pos);
        }

        // We're in the SQL portion - extract it and use SQL completion
        let sql_start = query_name_end + 1; // After query name and space

        if pos <= sql_start {
            // Still in the transition area, no completion
            return Vec::new();
        }

        // Find where SQL ends (before flags, if any)
        let sql_end = if let Some(flag_pos) = flag_start_pos {
            // SQL ends before the first flag
            flag_pos - 1 // Before the space before the flag
        } else {
            // No flags, SQL goes to end of line
            line.len()
        };

        if pos > sql_end {
            // Past the SQL area, no completion
            return Vec::new();
        }

        // Extract SQL portion and delegate to SQL completion
        let sql_part = &line[sql_start..sql_end];
        let sql_pos = pos - sql_start;

        debug!(
            "\\ns SQL completion: SQL='{}', sql_pos={}",
            sql_part, sql_pos
        );

        // Use the existing SQL completion logic
        let sql_suggestions = self.complete_sql_query(sql_part, sql_pos, sql_start);
        debug!(
            "\\ns SQL completion returned {} suggestions",
            sql_suggestions.len()
        );

        sql_suggestions
    }

    /// Complete backslash commands using the new trait-based system
    fn complete_backslash_commands(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        tracing::debug!("complete_backslash_commands: line='{}', pos={}", line, pos);

        // Use smart command classification
        match self.classify_command(line) {
            Some(CommandCompletionType::SqlCompletion(_cmd, sql_start)) => {
                tracing::debug!("complete_backslash_commands: delegating to SQL completion");
                // Preserve existing SQL completion logic
                let sql_part = &line[sql_start..];
                let sql_pos = pos.saturating_sub(sql_start);
                self.complete_sql_query(sql_part, sql_pos, sql_start)
            }

            Some(CommandCompletionType::ComplexCompletion(cmd)) => {
                tracing::debug!(
                    "complete_backslash_commands: delegating to complex completion for {}",
                    cmd
                );
                // Preserve existing complex completion logic
                if cmd == "\\ns" {
                    self.complete_ns_command(line, pos)
                } else {
                    Vec::new()
                }
            }

            Some(CommandCompletionType::DirectCompletion(_)) => {
                tracing::debug!(
                    "complete_backslash_commands: using direct completion (handled elsewhere)"
                );
                // Let the existing hardcoded optimizations handle these
                // They're already handled in complete_internal before this function is called
                Vec::new()
            }

            Some(CommandCompletionType::ArgumentCompletion(cmd)) => {
                tracing::debug!(
                    "complete_backslash_commands: using argument completion for {}",
                    cmd
                );
                // New simplified argument completion for commands like \vd
                let args_start = cmd.len() + 1; // After command and space
                let args = &line[args_start..];
                let args_pos = pos.saturating_sub(args_start);

                match tokio::runtime::Handle::try_current() {
                    Ok(_) => tokio::task::block_in_place(|| {
                        let handle = tokio::runtime::Handle::current();
                        handle.block_on(async {
                            let mut suggestions = self
                                .command_manager
                                .get_argument_completions(&cmd, args, args_pos)
                                .await;

                            // Adjust spans to account for command prefix
                            for suggestion in &mut suggestions {
                                suggestion.span.start += args_start;
                                suggestion.span.end += args_start;
                            }

                            suggestions
                        })
                    }),
                    Err(_) => {
                        debug!("No tokio runtime for command argument completion");
                        Vec::new()
                    }
                }
            }

            None => {
                tracing::debug!("complete_backslash_commands: completing command names");
                // Complete command names
                let word_start = line.rfind(' ').map_or(0, |i| i + 1);
                let current_word = &line[word_start..pos];
                self.command_manager
                    .get_command_completions(current_word, word_start, pos)
            }
        }
    }

    /// Get enhanced SQL keywords based on context using database-specific parser
    fn get_enhanced_contextual_keywords(
        &self,
        context: &EnhancedSqlContext,
        parser: &dyn SqlParserEngine,
    ) -> Vec<&'static str> {
        // Use database-specific keywords based on the current clause, but prioritize basic SQL structure
        use crate::sql_parser_trait::KeywordCategory;

        match context.base_context.current_clause {
            SqlClause::Select => {
                // For SELECT, prioritize structural keywords, then add functions
                let mut keywords = vec![
                    "FROM", "WHERE", "GROUP", "ORDER", "LIMIT", "UNION", "DISTINCT", "*",
                ];
                let functions = parser.get_keywords_by_category(KeywordCategory::Functions);
                keywords.extend(functions);
                keywords
            }
            SqlClause::From => {
                // Only suggest keywords after a table has been specified
                vec![
                    "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "ORDER", "GROUP",
                ]
            }
            SqlClause::Where => {
                let mut keywords = vec![
                    "AND", "OR", "NOT", "IN", "EXISTS", "BETWEEN", "LIKE", "IS", "NULL", "ORDER",
                    "GROUP",
                ];
                let operators = parser.get_keywords_by_category(KeywordCategory::Operators);
                keywords.extend(operators);
                keywords
            }
            SqlClause::Join => vec!["ON", "USING", "WHERE", "GROUP", "ORDER", "LIMIT", "HAVING"],
            SqlClause::On => {
                let mut keywords = vec!["AND", "OR"];
                let operators = parser.get_keywords_by_category(KeywordCategory::Operators);
                keywords.extend(operators);
                keywords
            }
            SqlClause::OrderBy => vec!["ASC", "DESC", "LIMIT"],
            SqlClause::GroupBy => vec!["HAVING", "ORDER"],
            SqlClause::Having => {
                let mut keywords = vec!["AND", "OR", "ORDER"];
                let operators = parser.get_keywords_by_category(KeywordCategory::Operators);
                keywords.extend(operators);
                keywords
            }
            SqlClause::Update => vec!["SET"],
            SqlClause::UpdateSet => vec!["WHERE"],
            SqlClause::Insert => vec!["INTO", "VALUES"],
            SqlClause::Delete => vec!["FROM"],
            _ => {
                let mut keywords = vec![
                    "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP",
                ];
                let dml = parser.get_keywords_by_category(KeywordCategory::DML);
                keywords.extend(dml);
                keywords
            }
        }
    }

    /// Generate suggestions based on enhanced SQL context with database-specific parsing
    fn generate_enhanced_sql_suggestions(
        &mut self,
        context: &EnhancedSqlContext,
        parser: &dyn SqlParserEngine,
        current_word: &str,
        word_start: usize,
        pos: usize,
        sql: &str,
    ) -> Vec<Suggestion> {
        let mut suggestions = Vec::new();
        let lower_word = current_word.to_lowercase();
        // Constant for the whole pass; fetching it per suggestion would lock
        // the shared Database mutex once per emitted column.
        let database_type = self.get_database_type();

        // PRIORITY 1: Columns first in WHERE clause, then handle specific context logic
        let mut columns_added = false;

        // Add columns first if we're in WHERE clause
        if context.base_context.current_clause == SqlClause::Where {
            debug!("[SqlCompleter] WHERE clause: prioritizing columns over keywords");
            for table_ref in &context.base_context.tables {
                debug!(
                    "[SqlCompleter] Fetching columns for table: {}",
                    table_ref.table
                );
                let columns = self.get_columns(&table_ref.table);
                debug!(
                    "[SqlCompleter] Got {} columns from {}",
                    columns.len(),
                    table_ref.table
                );

                // If user typed table prefix (e.g., "users.") or nested fields (e.g., "data.", "data.exact_paths.")
                if current_word.contains('.') {
                    // Find the last dot to support multi-level nested fields
                    if let Some(last_dot_pos) = current_word.rfind('.') {
                        let parent_path = &current_word[..last_dot_pos];
                        let child_filter = &current_word[last_dot_pos + 1..];

                        // Check if parent_path is a column name (for nested field access at any level)
                        let is_nested_field_access = columns.iter().any(|c| c == parent_path);

                        if is_nested_field_access {
                            debug!(
                                "[SqlCompleter] Multi-level nested field completion in WHERE: {}.{}",
                                parent_path, child_filter
                            );

                            // Complete nested struct fields at any depth
                            let mut added_count = 0;
                            for column in &columns {
                                // Match columns that start with "parent_path." (nested fields)
                                if column.starts_with(&format!("{parent_path}.")) {
                                    // Extract the path after the parent
                                    let remaining_path = &column[parent_path.len() + 1..];

                                    // Only show DIRECT children (no additional dots)
                                    let field_name = if let Some(dot_pos) = remaining_path.find('.')
                                    {
                                        &remaining_path[..dot_pos]
                                    } else {
                                        remaining_path
                                    };

                                    // Build full path for this direct child
                                    let full_path = format!("{parent_path}.{field_name}");

                                    // Check if matches partial input and not already added (avoid duplicates)
                                    if field_name
                                        .to_lowercase()
                                        .contains(&child_filter.to_lowercase())
                                        && !suggestions
                                            .iter()
                                            .any(|s: &Suggestion| s.value == full_path)
                                    {
                                        suggestions.push(Suggestion {
                                            value: Self::format_column_completion(
                                                &full_path,
                                                database_type.clone(),
                                                true,
                                            ),
                                            description: Some(format!(
                                                "Nested field from {parent_path}"
                                            )),
                                            span: Span {
                                                start: word_start,
                                                end: pos,
                                            },
                                            append_whitespace: false,
                                            extra: None,
                                            style: Some(Style::new().fg(Color::Magenta)), // Different color for nested fields
                                            ..Default::default()
                                        });
                                        added_count += 1;
                                        columns_added = true;
                                    }
                                }
                            }
                            debug!(
                                "[SqlCompleter] Added {} nested field suggestions",
                                added_count
                            );
                        } else {
                            // Original table.column logic
                            let table_prefix = parent_path;
                            let column_prefix = child_filter;

                            debug!(
                                "[SqlCompleter] Table-qualified column completion: {}.{}",
                                table_prefix, column_prefix
                            );

                            // Check if this table matches
                            let matches = table_ref
                                .alias
                                .as_ref()
                                .map(|a| a == table_prefix)
                                .unwrap_or(false)
                                || table_ref.table == table_prefix;

                            debug!(
                                "[SqlCompleter] Table match for '{}': {}",
                                table_prefix, matches
                            );

                            if matches {
                                let mut added_count = 0;
                                for column in &columns {
                                    if column
                                        .to_lowercase()
                                        .contains(&column_prefix.to_lowercase())
                                    {
                                        suggestions.push(Suggestion {
                                            value: format!(
                                                "{table_prefix}.{}",
                                                Self::format_column_completion(
                                                    column,
                                                    database_type.clone(),
                                                    Self::dotted_head_is_known_column(
                                                        column, &columns
                                                    ),
                                                )
                                            ),
                                            description: Some(format!(
                                                "Column from {}",
                                                table_ref.table
                                            )),
                                            span: Span {
                                                start: word_start,
                                                end: pos,
                                            },
                                            append_whitespace: false,
                                            extra: None,
                                            style: Some(Style::new().fg(Color::Cyan)),
                                            ..Default::default()
                                        });
                                        added_count += 1;
                                        columns_added = true;
                                    }
                                }
                                debug!(
                                    "[SqlCompleter] Added {} qualified column suggestions",
                                    added_count
                                );
                            }
                        }
                    }
                } else {
                    // No table prefix, suggest all columns
                    debug!(
                        "[SqlCompleter] Unqualified column completion, filtering with: '{}'",
                        lower_word
                    );
                    let mut added_count = 0;

                    for column in &columns {
                        if lower_word.is_empty() || column.to_lowercase().contains(&lower_word) {
                            let desc = if let Some(alias) = &table_ref.alias {
                                format!("Column from {} ({})", alias, table_ref.table)
                            } else {
                                format!("Column from {}", table_ref.table)
                            };

                            debug!(
                                "[SqlCompleter] Adding column suggestion: {} -> {}",
                                column, desc
                            );
                            suggestions.push(Suggestion {
                                value: Self::format_column_completion(
                                    column,
                                    database_type.clone(),
                                    Self::dotted_head_is_known_column(column, &columns),
                                ),
                                description: Some(desc),
                                span: Span {
                                    start: word_start,
                                    end: pos,
                                },
                                append_whitespace: false,
                                extra: None,
                                style: Some(Style::new().fg(Color::Cyan)),
                                ..Default::default()
                            });
                            added_count += 1;
                            columns_added = true;
                        }
                    }
                    debug!(
                        "[SqlCompleter] Added {} unqualified column suggestions from {}",
                        added_count, table_ref.table
                    );
                }
            }
        }

        // PRIORITY 2: Context-specific logic - handle different SQL clauses
        match context.base_context.current_clause {
            SqlClause::From => {
                // Use the enhanced FROM clause state machine
                let state =
                    self.analyze_from_clause_state(sql, pos, &context.base_context, current_word);
                debug!("[SqlCompleter] FROM clause state: {:?}", state);

                match state {
                    FromClauseState::ExpectingTable | FromClauseState::TypingTable => {
                        // Only show tables, no keywords
                        debug!("[SqlCompleter] FROM clause: showing tables only");
                        suggestions.extend(self.build_table_suggestions(
                            &lower_word,
                            word_start,
                            pos,
                        ));
                    }
                    FromClauseState::AfterTable | FromClauseState::TypingKeyword => {
                        // After table name, show JOIN/WHERE keywords only
                        debug!("[SqlCompleter] FROM clause: showing keywords only");
                        let from_keywords = vec![
                            "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "ORDER", "GROUP",
                            "LIMIT",
                        ];
                        for keyword in from_keywords {
                            if keyword.to_lowercase().starts_with(&lower_word) {
                                suggestions.push(Suggestion {
                                    value: keyword.to_string(),
                                    description: Some("SQL Keyword".to_string()),
                                    span: Span {
                                        start: word_start,
                                        end: pos,
                                    },
                                    append_whitespace: true,
                                    extra: None,
                                    style: Some(Style::new().fg(Color::Blue)),
                                    ..Default::default()
                                });
                            }
                        }
                    }
                }
            }
            SqlClause::Where => {
                // Add WHERE keywords after columns (columns already added above)
                debug!("[SqlCompleter] WHERE clause: adding keywords after columns");
                let where_keywords = vec![
                    "AND", "OR", "NOT", "IN", "EXISTS", "BETWEEN", "LIKE", "IS", "NULL", "ORDER",
                    "GROUP",
                ];
                for keyword in where_keywords {
                    if keyword.to_lowercase().starts_with(&lower_word) {
                        suggestions.push(Suggestion {
                            value: keyword.to_string(),
                            description: Some("SQL Keyword".to_string()),
                            span: Span {
                                start: word_start,
                                end: pos,
                            },
                            append_whitespace: true,
                            extra: None,
                            style: Some(Style::new().fg(Color::Blue)),
                            ..Default::default()
                        });
                    }
                }
            }
            SqlClause::Select => {
                // PRIORITY 1: Add columns from future tables (forward-looking completion)

                let mut columns_added = false;
                let mut total_columns_found = 0;

                for (i, table_ref) in context.base_context.future_tables.iter().enumerate() {
                    debug!(
                        "[SqlCompleter] Processing future table {}: {} (alias: {:?})",
                        i, table_ref.table, table_ref.alias
                    );
                    let columns = self.get_columns(&table_ref.table);
                    debug!(
                        "[SqlCompleter] Got {} columns from future table {}",
                        columns.len(),
                        table_ref.table
                    );
                    total_columns_found += columns.len();

                    // Handle table-qualified columns (e.g., "users.") or nested fields (e.g., "data.", "data.exact_paths.")
                    if current_word.contains('.') {
                        // Find the last dot to support multi-level nested fields
                        if let Some(last_dot_pos) = current_word.rfind('.') {
                            let parent_path = &current_word[..last_dot_pos];
                            let child_filter = &current_word[last_dot_pos + 1..];

                            // Check if parent_path is a column name (for nested field access at any level)
                            let is_nested_field_access = columns.iter().any(|c| c == parent_path);

                            if is_nested_field_access {
                                debug!(
                                    "[SqlCompleter] Multi-level nested field completion in SELECT: {}.{}",
                                    parent_path, child_filter
                                );

                                // Complete nested struct fields at any depth
                                let mut added_count = 0;
                                for column in &columns {
                                    // Match columns that start with "parent_path." (nested fields)
                                    if column.starts_with(&format!("{parent_path}.")) {
                                        // Extract the path after the parent
                                        let remaining_path = &column[parent_path.len() + 1..];

                                        // Only show DIRECT children (no additional dots)
                                        let field_name =
                                            if let Some(dot_pos) = remaining_path.find('.') {
                                                &remaining_path[..dot_pos]
                                            } else {
                                                remaining_path
                                            };

                                        // Build full path for this direct child
                                        let full_path = format!("{parent_path}.{field_name}");

                                        // Check if matches partial input and not already added (avoid duplicates)
                                        if field_name
                                            .to_lowercase()
                                            .contains(&child_filter.to_lowercase())
                                            && !suggestions
                                                .iter()
                                                .any(|s: &Suggestion| s.value == full_path)
                                        {
                                            suggestions.push(Suggestion {
                                                value: Self::format_column_completion(
                                                    &full_path,
                                                    database_type.clone(),
                                                    true,
                                                ),
                                                description: Some(format!(
                                                    "Nested field from {parent_path}"
                                                )),
                                                span: Span {
                                                    start: word_start,
                                                    end: pos,
                                                },
                                                append_whitespace: false,
                                                extra: None,
                                                style: Some(Style::new().fg(Color::Magenta)),
                                                ..Default::default()
                                            });
                                            added_count += 1;
                                            columns_added = true;
                                        }
                                    }
                                }
                                debug!(
                                    "[SqlCompleter] Added {} nested field suggestions in SELECT",
                                    added_count
                                );
                            } else {
                                // Original table.column logic
                                let table_prefix = parent_path;
                                let column_prefix = child_filter;

                                debug!(
                                    "[SqlCompleter] Table-qualified column completion for future table: {}.{}",
                                    table_prefix, column_prefix
                                );

                                // Check if this table matches
                                let matches = table_ref
                                    .alias
                                    .as_ref()
                                    .map(|a| a == table_prefix)
                                    .unwrap_or(false)
                                    || table_ref.table == table_prefix;

                                debug!(
                                    "[SqlCompleter] Future table match for '{}': {}",
                                    table_prefix, matches
                                );

                                if matches {
                                    let mut added_count = 0;
                                    for column in &columns {
                                        if column
                                            .to_lowercase()
                                            .contains(&column_prefix.to_lowercase())
                                        {
                                            suggestions.push(Suggestion {
                                                value: format!(
                                                    "{table_prefix}.{}",
                                                    Self::format_column_completion(
                                                        column,
                                                        database_type.clone(),
                                                        Self::dotted_head_is_known_column(
                                                            column, &columns
                                                        ),
                                                    )
                                                ),
                                                description: Some(format!(
                                                    "Column from {} (forward-looking)",
                                                    table_ref.table
                                                )),
                                                span: Span {
                                                    start: word_start,
                                                    end: pos,
                                                },
                                                append_whitespace: false,
                                                extra: None,
                                                style: Some(Style::new().fg(Color::Cyan)),
                                                ..Default::default()
                                            });
                                            added_count += 1;
                                        }
                                    }
                                    debug!(
                                        "[SqlCompleter] Added {} qualified column suggestions from future table",
                                        added_count
                                    );
                                }
                            }
                        }
                    } else {
                        // Unqualified columns from future tables
                        debug!(
                            "[SqlCompleter] Unqualified column completion for future table, filtering with: '{}'",
                            lower_word
                        );
                        let mut added_count = 0;

                        for column in &columns {
                            if lower_word.is_empty() || column.to_lowercase().contains(&lower_word)
                            {
                                let desc = if let Some(alias) = &table_ref.alias {
                                    format!(
                                        "Column from {} ({}) - forward-looking",
                                        alias, table_ref.table
                                    )
                                } else {
                                    format!("Column from {} - forward-looking", table_ref.table)
                                };

                                debug!(
                                    "[SqlCompleter] ✅ Adding forward-looking column suggestion: {} -> {}",
                                    column, desc
                                );
                                suggestions.push(Suggestion {
                                    value: Self::format_column_completion(
                                        column,
                                        database_type.clone(),
                                        Self::dotted_head_is_known_column(column, &columns),
                                    ),
                                    description: Some(desc),
                                    span: Span {
                                        start: word_start,
                                        end: pos,
                                    },
                                    append_whitespace: false,
                                    extra: None,
                                    style: Some(Style::new().fg(Color::Cyan)),
                                    ..Default::default()
                                });
                                added_count += 1;
                                columns_added = true;
                            }
                        }
                        debug!(
                            "[SqlCompleter] Added {} unqualified column suggestions from future table {}",
                            added_count, table_ref.table
                        );
                    }
                }

                debug!("[SqlCompleter] Forward-looking completion summary:");
                debug!(
                    "[SqlCompleter] - Total columns found: {}",
                    total_columns_found
                );
                debug!(
                    "[SqlCompleter] - Columns added to suggestions: {}",
                    columns_added
                );
                debug!(
                    "[SqlCompleter] - Current suggestions count: {}",
                    suggestions.len()
                );

                // PRIORITY 2: Add structural keywords (but only if no columns were found)
                if !columns_added || total_columns_found == 0 {
                    debug!("[SqlCompleter] No columns added, adding SQL keywords as fallback");
                    let select_keywords = vec![
                        "FROM",
                        "WHERE",
                        "GROUP",
                        "ORDER",
                        "LIMIT",
                        "UNION",
                        "INTERSECT",
                        "EXCEPT",
                    ];
                    for keyword in select_keywords {
                        if keyword.to_lowercase().starts_with(&lower_word) {
                            debug!("[SqlCompleter] Adding SQL keyword fallback: {}", keyword);
                            suggestions.push(Suggestion {
                                value: keyword.to_string(),
                                description: Some("SQL Clause".to_string()),
                                span: Span {
                                    start: word_start,
                                    end: pos,
                                },
                                append_whitespace: true,
                                extra: None,
                                style: Some(Style::new().fg(Color::Blue)),
                                ..Default::default()
                            });
                        }
                    }
                } else {
                    debug!(
                        "[SqlCompleter] ✅ Columns were added, skipping SQL keywords to prioritize column completion"
                    );
                }
            }
            SqlClause::Join | SqlClause::On => {
                // In JOIN or ON clauses, add both join-specific keywords AND clause transition keywords
                debug!(
                    "[SqlCompleter] JOIN/ON clause: adding join keywords AND clause transition keywords"
                );
                let join_keywords = vec![
                    // Join-specific keywords
                    "ON",
                    "USING",
                    "AND",
                    "OR",
                    // Clause transition keywords (the missing piece!)
                    "WHERE",
                    "GROUP",
                    "ORDER",
                    "LIMIT",
                    "HAVING",
                    "UNION",
                    "INTERSECT",
                    "EXCEPT",
                ];

                for keyword in join_keywords {
                    if keyword.to_lowercase().starts_with(&lower_word) {
                        suggestions.push(Suggestion {
                            value: keyword.to_string(),
                            description: Some("SQL Keyword".to_string()),
                            span: Span {
                                start: word_start,
                                end: pos,
                            },
                            append_whitespace: true,
                            extra: None,
                            style: Some(Style::new().fg(Color::Blue)),
                            ..Default::default()
                        });
                    }
                }
            }
            SqlClause::Update | SqlClause::Delete => {
                // UPDATE and DELETE expect a table name right after the keyword
                debug!(
                    "[SqlCompleter] {:?} clause: showing tables",
                    context.base_context.current_clause
                );
                suggestions.extend(self.build_table_suggestions(&lower_word, word_start, pos));

                // Also add contextual keywords (SET for UPDATE, FROM for DELETE)
                let keywords = self.get_enhanced_contextual_keywords(context, parser);
                for keyword in keywords {
                    if keyword.to_lowercase().starts_with(&lower_word) && !keyword.is_empty() {
                        suggestions.push(Suggestion {
                            value: keyword.to_string(),
                            description: Some("SQL Keyword".to_string()),
                            span: Span {
                                start: word_start,
                                end: pos,
                            },
                            append_whitespace: true,
                            extra: None,
                            style: Some(Style::new().fg(Color::Blue)),
                            ..Default::default()
                        });
                    }
                }
            }
            _ => {
                // For other clauses, add contextual keywords
                let basic_keywords = self.get_enhanced_contextual_keywords(context, parser);
                for keyword in basic_keywords {
                    if keyword.to_lowercase().starts_with(&lower_word) && !keyword.is_empty() {
                        suggestions.push(Suggestion {
                            value: keyword.to_string(),
                            description: Some("SQL Keyword".to_string()),
                            span: Span {
                                start: word_start,
                                end: pos,
                            },
                            append_whitespace: true,
                            extra: None,
                            style: Some(Style::new().fg(Color::Blue)),
                            ..Default::default()
                        });
                    }
                }
            }
        }

        // Process each expected element type (using base context for compatibility)
        for expected in &context.base_context.expecting {
            match expected {
                ExpectedElement::Table => {
                    suggestions.extend(self.build_table_suggestions(&lower_word, word_start, pos));
                }
                ExpectedElement::Column => {
                    // Skip if we already added columns for WHERE clause
                    if context.base_context.current_clause == SqlClause::Where && columns_added {
                        debug!(
                            "[SqlCompleter] Skipping duplicate column processing for WHERE clause"
                        );
                        continue;
                    }

                    debug!("[SqlCompleter] Processing Column suggestions for non-WHERE clause");
                    // Get columns from tables in context
                    for table_ref in &context.base_context.tables {
                        debug!(
                            "[SqlCompleter] Fetching columns for table: {}",
                            table_ref.table
                        );
                        let columns = self.get_columns(&table_ref.table);
                        debug!(
                            "[SqlCompleter] Got {} columns from {}",
                            columns.len(),
                            table_ref.table
                        );

                        // If user typed table prefix (e.g., "users.") or nested fields (e.g., "data.", "data.exact_paths.")
                        if current_word.contains('.') {
                            // Find the last dot to support multi-level nested fields
                            if let Some(last_dot_pos) = current_word.rfind('.') {
                                let parent_path = &current_word[..last_dot_pos];
                                let child_filter = &current_word[last_dot_pos + 1..];

                                // Check if parent_path is a column name (for nested field access at any level)
                                let is_nested_field_access =
                                    columns.iter().any(|c| c == parent_path);

                                if is_nested_field_access {
                                    debug!(
                                        "[SqlCompleter] Multi-level nested field completion: {}.{}",
                                        parent_path, child_filter
                                    );

                                    // Complete nested struct fields at any depth
                                    let mut added_count = 0;
                                    for column in &columns {
                                        // Match columns that start with "parent_path." (nested fields)
                                        if column.starts_with(&format!("{parent_path}.")) {
                                            // Extract the path after the parent
                                            let remaining_path = &column[parent_path.len() + 1..];

                                            // Only show DIRECT children (no additional dots)
                                            let field_name =
                                                if let Some(dot_pos) = remaining_path.find('.') {
                                                    &remaining_path[..dot_pos]
                                                } else {
                                                    remaining_path
                                                };

                                            // Build full path for this direct child
                                            let full_path = format!("{parent_path}.{field_name}");

                                            // Check if matches partial input and not already added (avoid duplicates)
                                            if field_name
                                                .to_lowercase()
                                                .contains(&child_filter.to_lowercase())
                                                && !suggestions
                                                    .iter()
                                                    .any(|s: &Suggestion| s.value == full_path)
                                            {
                                                suggestions.push(Suggestion {
                                                    value: Self::format_column_completion(
                                                        &full_path,
                                                        database_type.clone(),
                                                        true,
                                                    ),
                                                    description: Some(format!(
                                                        "Nested field from {parent_path}"
                                                    )),
                                                    span: Span {
                                                        start: word_start,
                                                        end: pos,
                                                    },
                                                    append_whitespace: false,
                                                    extra: None,
                                                    style: Some(Style::new().fg(Color::Magenta)),
                                                    ..Default::default()
                                                });
                                                added_count += 1;
                                                columns_added = true;
                                            }
                                        }
                                    }
                                    debug!(
                                        "[SqlCompleter] Added {} nested field suggestions",
                                        added_count
                                    );
                                } else {
                                    // Original table.column logic
                                    let table_prefix = parent_path;
                                    let column_prefix = child_filter;

                                    debug!(
                                        "[SqlCompleter] Table-qualified column completion: {}.{}",
                                        table_prefix, column_prefix
                                    );

                                    // Check if this table matches
                                    let matches = table_ref
                                        .alias
                                        .as_ref()
                                        .map(|a| a == table_prefix)
                                        .unwrap_or(false)
                                        || table_ref.table == table_prefix;

                                    debug!(
                                        "[SqlCompleter] Table match for '{}': {}",
                                        table_prefix, matches
                                    );

                                    if matches {
                                        let mut added_count = 0;
                                        for column in &columns {
                                            if column
                                                .to_lowercase()
                                                .contains(&column_prefix.to_lowercase())
                                            {
                                                suggestions.push(Suggestion {
                                                    value: format!(
                                                        "{table_prefix}.{}",
                                                        Self::format_column_completion(
                                                            column,
                                                            database_type.clone(),
                                                            Self::dotted_head_is_known_column(
                                                                column, &columns
                                                            ),
                                                        )
                                                    ),
                                                    description: Some(format!(
                                                        "Column from {}",
                                                        table_ref.table
                                                    )),
                                                    span: Span {
                                                        start: word_start,
                                                        end: pos,
                                                    },
                                                    append_whitespace: false,
                                                    extra: None,
                                                    style: Some(Style::new().fg(Color::Cyan)),
                                                    ..Default::default()
                                                });
                                                added_count += 1;
                                            }
                                        }
                                        debug!(
                                            "[SqlCompleter] Added {} qualified column suggestions",
                                            added_count
                                        );
                                    }
                                }
                            }
                        } else {
                            // No table prefix, suggest all columns
                            debug!(
                                "[SqlCompleter] Unqualified column completion, filtering with: '{}'",
                                lower_word
                            );
                            let mut added_count = 0;
                            let mut filtered_count = 0;

                            if columns.is_empty() {
                                debug!(
                                    "[SqlCompleter] WARNING: No columns available for table '{}'",
                                    table_ref.table
                                );
                            }

                            for column in &columns {
                                if lower_word.is_empty()
                                    || column.to_lowercase().contains(&lower_word)
                                {
                                    let desc = if let Some(alias) = &table_ref.alias {
                                        format!("Column from {} ({})", alias, table_ref.table)
                                    } else {
                                        format!("Column from {}", table_ref.table)
                                    };

                                    debug!(
                                        "[SqlCompleter] Adding column suggestion: {} -> {}",
                                        column, desc
                                    );
                                    suggestions.push(Suggestion {
                                        value: Self::format_column_completion(
                                            column,
                                            database_type.clone(),
                                            Self::dotted_head_is_known_column(column, &columns),
                                        ),
                                        description: Some(desc),
                                        span: Span {
                                            start: word_start,
                                            end: pos,
                                        },
                                        append_whitespace: false,
                                        extra: None,
                                        style: Some(Style::new().fg(Color::Cyan)),
                                        ..Default::default()
                                    });
                                    added_count += 1;
                                } else {
                                    filtered_count += 1;
                                }
                            }
                            debug!(
                                "[SqlCompleter] Added {} unqualified column suggestions from {} (filtered out {})",
                                added_count, table_ref.table, filtered_count
                            );
                        }
                    }
                }
                ExpectedElement::Keyword(keywords) => {
                    for keyword in keywords {
                        if keyword.to_lowercase().starts_with(&lower_word) {
                            suggestions.push(Suggestion {
                                value: keyword.to_string(),
                                description: Some("SQL Keyword".to_string()),
                                span: Span {
                                    start: word_start,
                                    end: pos,
                                },
                                append_whitespace: true,
                                extra: None,
                                style: Some(Style::new().fg(Color::Blue)),
                                ..Default::default()
                            });
                        }
                    }
                }
                ExpectedElement::Function => {
                    // Use database-specific functions instead of hardcoded ones
                    let functions = parser.get_functions();
                    for func_name in functions {
                        if func_name.to_lowercase().contains(&lower_word) {
                            let requires_parens = parser.database_type()
                                != DatabaseType::PostgreSQL
                                || !matches!(
                                    func_name.to_uppercase().as_str(),
                                    "CURRENT_DATE" | "CURRENT_TIME" | "CURRENT_TIMESTAMP"
                                );
                            let display_name = if requires_parens && !func_name.ends_with('(') {
                                format!("{func_name}(")
                            } else {
                                func_name.to_string()
                            };

                            suggestions.push(Suggestion {
                                value: display_name,
                                description: Some(format!("{func_name} function")),
                                span: Span {
                                    start: word_start,
                                    end: pos,
                                },
                                append_whitespace: !requires_parens,
                                extra: None,
                                style: Some(Style::new().fg(Color::Magenta)),
                                ..Default::default()
                            });
                        }
                    }
                }
                _ => {} // Value, Operator, Identifier handled elsewhere
            }
        }

        // PRIORITY 3: Get database-specific completion hints (lower priority)
        let hints = parser.get_completion_hints(context);

        // Convert hints to suggestions
        for hint in hints {
            if hint.text.to_lowercase().contains(&lower_word) {
                // Skip if we already have this suggestion
                if suggestions.iter().any(|s| s.value == hint.text) {
                    continue;
                }

                let style = match hint.category {
                    CompletionHintCategory::Keyword => Some(Style::new().fg(Color::Blue)),
                    CompletionHintCategory::Function => Some(Style::new().fg(Color::Magenta)),
                    CompletionHintCategory::Operator => Some(Style::new().fg(Color::Yellow)),
                    CompletionHintCategory::DataType => Some(Style::new().fg(Color::Green)),
                    CompletionHintCategory::DatabaseSpecific => Some(Style::new().fg(Color::Cyan)),
                    _ => Some(Style::new().fg(Color::White)),
                };

                suggestions.push(Suggestion {
                    value: hint.text,
                    description: Some(hint.description),
                    span: Span {
                        start: word_start,
                        end: pos,
                    },
                    append_whitespace: !hint.requires_parentheses,
                    extra: None,
                    style,
                    ..Default::default()
                });
            }
        }

        // PRIORITY 4: Get database-specific context suggestions
        let context_suggestions = parser.get_context_suggestions(context, current_word);
        for suggestion_text in context_suggestions {
            if !suggestions.iter().any(|s| s.value == suggestion_text) {
                suggestions.push(Suggestion {
                    value: suggestion_text.clone(),
                    description: Some("Database-specific suggestion".to_string()),
                    span: Span {
                        start: word_start,
                        end: pos,
                    },
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Cyan)),
                    ..Default::default()
                });
            }
        }

        // Remove duplicates while preserving order
        let mut seen = HashSet::new();
        suggestions.retain(|s| seen.insert(s.value.clone()));

        suggestions
    }

    /// Complete SQL query - reuses the main SQL completion logic for SQL-based commands
    fn complete_sql_query(
        &mut self,
        sql_part: &str,
        sql_pos: usize,
        offset: usize,
    ) -> Vec<Suggestion> {
        debug!(
            "SQL completion for command: sql_part='{}', sql_pos={}, offset={}",
            sql_part, sql_pos, offset
        );

        // Reuse the same logic as the main complete method but adjust spans for the offset
        let full_line = sql_part.to_string();

        // Determine word boundaries for SQL completion
        let word_start = sql_part[..sql_pos]
            .rfind(|c: char| c.is_whitespace() || c == '(' || c == ',')
            .map_or(0, |idx| idx + 1);
        let current_word = &sql_part[word_start..sql_pos];

        // Get database type and create appropriate parser
        let database_type = self.get_database_type();
        let parser = SqlParserFactory::create_parser(database_type.clone());

        // Parse SQL context using database-specific parser
        let enhanced_context = parser.parse_at_cursor(&full_line, sql_pos);
        debug!("[SqlCompleter] SQL Command Context Analysis:");
        debug!("  Database type: {:?}", enhanced_context.database_type);
        debug!(
            "  Current clause: {:?}",
            enhanced_context.base_context.current_clause
        );
        debug!(
            "  Tables in context: {} tables",
            enhanced_context.base_context.tables.len()
        );
        for (i, table) in enhanced_context.base_context.tables.iter().enumerate() {
            debug!(
                "    Table {}: {} (alias: {:?}, schema: {:?})",
                i, table.table, table.alias, table.schema
            );
        }
        debug!("  Expecting: {:?}", enhanced_context.base_context.expecting);
        debug!("  Current word: '{}'", current_word);

        // Generate suggestions based on enhanced context
        let mut suggestions = self.generate_enhanced_sql_suggestions(
            &enhanced_context,
            parser.as_ref(),
            current_word,
            word_start,
            sql_pos,
            &full_line,
        );

        // Adjust the spans to account for the command prefix offset
        for suggestion in &mut suggestions {
            suggestion.span.start += offset;
            suggestion.span.end += offset;
        }

        debug!(
            "[SqlCompleter] SQL Command results: Generated {} suggestions",
            suggestions.len()
        );
        for (i, suggestion) in suggestions.iter().enumerate() {
            debug!(
                "  Suggestion {}: '{}' - {}",
                i,
                suggestion.value,
                suggestion
                    .description
                    .as_ref()
                    .unwrap_or(&"No description".to_string())
            );
        }

        suggestions
    }
}

impl Completer for SqlCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        // Check if we have access to full buffer via the shared state
        let full_line_option = {
            if let Ok(buffer_guard) = self.full_line_buffer.lock() {
                buffer_guard.clone()
            } else {
                None
            }
        };

        if let Some(full_line) = full_line_option {
            // Use full_line instead of the truncated line for parsing!
            return self.complete_with_full_line(&full_line, pos);
        }

        self.complete_internal(line, pos)
    }
}

impl SqlCompleter {
    /// Complete with full line buffer access (the breakthrough method!)
    fn complete_with_full_line(&mut self, full_line: &str, pos: usize) -> Vec<Suggestion> {
        debug!("🚀 USING FULL LINE FOR COMPLETION: '{}'", full_line);
        // Use the full line instead of truncated line - this is the key!
        self.complete_internal(full_line, pos)
    }

    /// Internal completion logic (refactored from the original complete method)
    fn complete_internal(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        // Check cache validity
        self.check_cache_validity();

        // Handle empty line
        if line.is_empty() && pos == 0 {
            return Vec::new();
        }

        // Simple direct pattern matching that WORKS
        if line.starts_with('\\') {
            // Direct pattern matching for common cases
            if line.starts_with("\\d ") && pos > 2 {
                // Complete table names directly
                let word_start = 3; // After "\d "
                let current_word = if pos > word_start {
                    &line[word_start..pos]
                } else {
                    ""
                };

                let tables = self.get_tables(None);
                let database_type = self.get_database_type();
                let mut suggestions = Vec::new();
                for table in tables {
                    if current_word.is_empty()
                        || table
                            .name
                            .to_lowercase()
                            .contains(&current_word.to_lowercase())
                    {
                        // For Elasticsearch, clean the table name and auto-quote if needed
                        let clean_name = if let Some(hint_pos) = table.name.find(" (use ") {
                            &table.name[..hint_pos]
                        } else {
                            &table.name
                        };

                        // Quote identifiers according to the active backend.
                        let value =
                            Self::format_table_completion(clean_name, database_type.clone());

                        suggestions.push(Suggestion {
                            value,
                            description: Some("Table".to_string()),
                            span: Span {
                                start: word_start,
                                end: pos,
                            },
                            append_whitespace: true,
                            extra: None,
                            style: Some(Style::new().fg(Color::Green)),
                            ..Default::default()
                        });
                    }
                }
                return suggestions;
            }

            if line.starts_with("\\c ") && pos > 2 {
                // Complete database names directly
                let word_start = 3; // After "\c "
                let current_word = if pos > word_start {
                    &line[word_start..pos]
                } else {
                    ""
                };

                // Get database names using the same pattern as get_tables
                let db_clone = Arc::clone(&self.database);
                let databases = match tokio::runtime::Handle::try_current() {
                    Ok(_) => tokio::task::block_in_place(|| {
                        let handle = tokio::runtime::Handle::current();
                        handle.block_on(async {
                            let mut db_guard = db_clone.lock().unwrap();
                            db_guard.list_databases().await.unwrap_or_default()
                        })
                    }),
                    Err(_) => {
                        vec![]
                    }
                };

                let mut suggestions = Vec::new();
                for db_row in databases {
                    if let Some(db_name) = db_row.first() {
                        if current_word.is_empty()
                            || db_name
                                .to_lowercase()
                                .contains(&current_word.to_lowercase())
                        {
                            suggestions.push(Suggestion {
                                value: db_name.clone(),
                                description: Some("Database".to_string()),
                                span: Span {
                                    start: word_start,
                                    end: pos,
                                },
                                append_whitespace: true,
                                extra: None,
                                style: Some(Style::new().fg(Color::Blue)),
                                ..Default::default()
                            });
                        }
                    }
                }
                return suggestions;
            }

            if line.starts_with("\\n ") && pos > 2 {
                // Complete named query names using scoped system
                let word_start = 3; // After "\n "
                let current_word = if pos > word_start {
                    &line[word_start..pos]
                } else {
                    ""
                };

                // Get current database context for scoped queries
                let (current_database_type, current_session_id) = {
                    let db = self.database.lock().unwrap();
                    let db_type = db
                        .get_connection_info()
                        .map(|info| info.database_type.clone());
                    let session_id = db.get_connection_info().map(|info| {
                        crate::history_manager::SessionId::from_connection_info(info).identifier
                    });
                    (db_type, session_id)
                };

                // Get scoped named queries from config
                let config = self.config.lock().unwrap();
                let available_queries = config.list_available_named_queries(
                    current_database_type.as_ref(),
                    current_session_id.as_deref(),
                );

                let mut suggestions = Vec::new();
                for (query_name, _query_sql, scope) in available_queries {
                    if current_word.is_empty()
                        || query_name
                            .to_lowercase()
                            .contains(&current_word.to_lowercase())
                    {
                        let scope_str = match scope {
                            crate::config::NamedQueryScope::Global => "[global]",
                            crate::config::NamedQueryScope::DatabaseType(ref db_type) => {
                                match db_type {
                                    crate::database::DatabaseType::PostgreSQL => "[postgres]",
                                    crate::database::DatabaseType::MySQL => "[mysql]",
                                    crate::database::DatabaseType::SQLite => "[sqlite]",
                                    crate::database::DatabaseType::ClickHouse => "[clickhouse]",
                                    crate::database::DatabaseType::MongoDB => "[mongodb]",
                                    crate::database::DatabaseType::Elasticsearch => {
                                        "[elasticsearch]"
                                    }
                                    crate::database::DatabaseType::Parquet => "[parquet]",
                                    crate::database::DatabaseType::CSV => "[csv]",
                                    crate::database::DatabaseType::JSON => "[json]",
                                    crate::database::DatabaseType::DuckDB => "[duckdb]",
                                    crate::database::DatabaseType::WhiteDragon => "[white-dragon]",
                                    crate::database::DatabaseType::Redis => "[redis]",
                                    crate::database::DatabaseType::SqlServer => "[mssql]",
                                    crate::database::DatabaseType::Redshift => "[redshift]",
                                    crate::database::DatabaseType::LibSql => "[libsql]",
                                    crate::database::DatabaseType::InfluxDB => "[influxdb]",
                                    crate::database::DatabaseType::S3 => "[s3]",
                                    crate::database::DatabaseType::DynamoDB => "[dynamodb]",
                                    crate::database::DatabaseType::CloudWatchLogs => "[cloudwatch]",
                                }
                            }
                            crate::config::NamedQueryScope::Session(_) => "[session]",
                        };

                        suggestions.push(Suggestion {
                            value: query_name.clone(),
                            description: Some(format!("Execute named query {scope_str}")),
                            span: Span {
                                start: word_start,
                                end: pos,
                            },
                            append_whitespace: true,
                            extra: None,
                            style: Some(Style::new().fg(Color::Magenta)),
                            ..Default::default()
                        });
                    }
                }
                return suggestions;
            }

            if line.starts_with("\\nd ") && pos > 3 {
                // Complete named query names for deletion using scoped system
                let word_start = 4; // After "\nd "
                let current_word = if pos > word_start {
                    &line[word_start..pos]
                } else {
                    ""
                };

                // Get current database context for scoped queries
                let (current_database_type, current_session_id) = {
                    let db = self.database.lock().unwrap();
                    let db_type = db
                        .get_connection_info()
                        .map(|info| info.database_type.clone());
                    let session_id = db.get_connection_info().map(|info| {
                        crate::history_manager::SessionId::from_connection_info(info).identifier
                    });
                    (db_type, session_id)
                };

                // Get scoped named queries from config
                let config = self.config.lock().unwrap();
                let available_queries = config.list_available_named_queries(
                    current_database_type.as_ref(),
                    current_session_id.as_deref(),
                );

                let mut suggestions = Vec::new();
                for (query_name, _query_sql, scope) in available_queries {
                    if current_word.is_empty()
                        || query_name
                            .to_lowercase()
                            .contains(&current_word.to_lowercase())
                    {
                        let scope_str = match scope {
                            crate::config::NamedQueryScope::Global => "[global]",
                            crate::config::NamedQueryScope::DatabaseType(ref db_type) => {
                                match db_type {
                                    crate::database::DatabaseType::PostgreSQL => "[postgres]",
                                    crate::database::DatabaseType::MySQL => "[mysql]",
                                    crate::database::DatabaseType::SQLite => "[sqlite]",
                                    crate::database::DatabaseType::ClickHouse => "[clickhouse]",
                                    crate::database::DatabaseType::MongoDB => "[mongodb]",
                                    crate::database::DatabaseType::Elasticsearch => {
                                        "[elasticsearch]"
                                    }
                                    crate::database::DatabaseType::Parquet => "[parquet]",
                                    crate::database::DatabaseType::CSV => "[csv]",
                                    crate::database::DatabaseType::JSON => "[json]",
                                    crate::database::DatabaseType::DuckDB => "[duckdb]",
                                    crate::database::DatabaseType::WhiteDragon => "[white-dragon]",
                                    crate::database::DatabaseType::Redis => "[redis]",
                                    crate::database::DatabaseType::SqlServer => "[mssql]",
                                    crate::database::DatabaseType::Redshift => "[redshift]",
                                    crate::database::DatabaseType::LibSql => "[libsql]",
                                    crate::database::DatabaseType::InfluxDB => "[influxdb]",
                                    crate::database::DatabaseType::S3 => "[s3]",
                                    crate::database::DatabaseType::DynamoDB => "[dynamodb]",
                                    crate::database::DatabaseType::CloudWatchLogs => "[cloudwatch]",
                                }
                            }
                            crate::config::NamedQueryScope::Session(_) => "[session]",
                        };

                        suggestions.push(Suggestion {
                            value: query_name.clone(),
                            description: Some(format!("Delete named query {scope_str}")),
                            span: Span {
                                start: word_start,
                                end: pos,
                            },
                            append_whitespace: true,
                            extra: None,
                            style: Some(Style::new().fg(Color::Red)),
                            ..Default::default()
                        });
                    }
                }
                return suggestions;
            }

            // Handle \ns command with complex syntax: \ns query_name SQL_QUERY [--flags]
            if line.starts_with("\\ns ") && pos > 4 {
                return self.complete_ns_command(line, pos);
            }

            // Handle SQL-based commands (\ef, \er, \ex) by redirecting to SQL completion
            if (line.starts_with("\\ex ") || line.starts_with("\\er ") || line.starts_with("\\ef "))
                && pos > 4
            {
                // Extract the SQL portion and treat it as a regular SQL query
                let sql_start = if line.starts_with("\\ex ") {
                    // For \ex, we need to be careful about the filename at the end
                    // For now, treat everything after \ex as SQL (we can improve this later)
                    4
                } else {
                    4 // \ef and \er both have 4 characters including space
                };

                let sql_part = &line[sql_start..];
                let sql_pos = pos - sql_start;

                // Use the existing SQL completion logic by creating a new line
                // that looks like a regular SQL query
                debug!(
                    "SQL-based command detected: '{}', SQL part: '{}', SQL pos: {}",
                    &line[..sql_start],
                    sql_part,
                    sql_pos
                );

                // Call the same logic that handles regular SQL queries (starting at line ~1081)
                // by temporarily treating this as a regular SQL line
                let sql_suggestions = self.complete_sql_query(sql_part, sql_pos, sql_start);
                return sql_suggestions;
            }

            // For other backslash commands or when typing the command itself
            return self.complete_backslash_commands(line, pos);
        }

        if self.get_database_type() == DatabaseType::Redis {
            return self.complete_redis_command_line(line, pos);
        }
        if self.get_database_type() == DatabaseType::S3 {
            return self.complete_s3_command_line(line, pos);
        }
        if self.get_database_type() == DatabaseType::CloudWatchLogs {
            return self.complete_cloudwatch_command_line(line, pos);
        }
        if self.get_database_type() == DatabaseType::DynamoDB {
            // A command line is completed here; a PartiQL SELECT falls through
            // to the SQL completion below
            if let Some(suggestions) = self.complete_dynamodb_command_line(line, pos) {
                return suggestions;
            }
        }

        let is_white_dragon = self.get_database_type() == DatabaseType::WhiteDragon;
        let trimmed_upper = line.trim_start().to_ascii_uppercase();
        if is_white_dragon
            && !trimmed_upper.starts_with("SELECT")
            && !line.trim_start().starts_with('{')
        {
            return self.complete_white_dragon_qualifier(line, pos);
        }

        // Fallback to existing SQL completion logic
        let full_line = line.to_string();

        // Check for SQL commands that need special completion
        if line.to_uppercase().starts_with("DROP ") && pos >= 5 {
            let word_start = 5; // After "DROP "
            let current_word = if pos > word_start {
                &line[word_start..pos]
            } else {
                ""
            };

            let drop_objects = vec![
                ("TABLE", "Drop a table"),
                ("DATABASE", "Drop a database"),
                ("INDEX", "Drop an index"),
                ("VIEW", "Drop a view"),
                ("SCHEMA", "Drop a schema"),
                ("FUNCTION", "Drop a function"),
                ("PROCEDURE", "Drop a procedure"),
                ("TRIGGER", "Drop a trigger"),
                ("SEQUENCE", "Drop a sequence"),
                ("TYPE", "Drop a type"),
                ("ROLE", "Drop a role"),
                ("USER", "Drop a user"),
            ];

            let mut suggestions = Vec::new();
            for (obj_type, desc) in drop_objects {
                if obj_type.starts_with(&current_word.to_uppercase()) {
                    suggestions.push(Suggestion {
                        value: obj_type.to_string(),
                        description: Some(desc.to_string()),
                        span: Span {
                            start: word_start,
                            end: pos,
                        },
                        append_whitespace: true,
                        extra: None,
                        style: Some(Style::new().fg(Color::Blue)),
                        ..Default::default()
                    });
                }
            }
            return suggestions;
        }

        if line.to_uppercase().starts_with("CREATE ") && pos >= 7 {
            let word_start = 7; // After "CREATE "
            let current_word = if pos > word_start {
                &line[word_start..pos]
            } else {
                ""
            };

            let create_objects = vec![
                ("TABLE", "Create a new table"),
                ("DATABASE", "Create a new database"),
                ("INDEX", "Create a new index"),
                ("VIEW", "Create a new view"),
                ("SCHEMA", "Create a new schema"),
                ("FUNCTION", "Create a new function"),
                ("PROCEDURE", "Create a new procedure"),
                ("TRIGGER", "Create a new trigger"),
                ("SEQUENCE", "Create a new sequence"),
                ("TYPE", "Create a new type"),
                ("ROLE", "Create a new role"),
                ("USER", "Create a new user"),
                ("OR REPLACE", "Create or replace object"),
            ];

            let mut suggestions = Vec::new();
            for (obj_type, desc) in create_objects {
                if obj_type.starts_with(&current_word.to_uppercase()) {
                    suggestions.push(Suggestion {
                        value: obj_type.to_string(),
                        description: Some(desc.to_string()),
                        span: Span {
                            start: word_start,
                            end: pos,
                        },
                        append_whitespace: true,
                        extra: None,
                        style: Some(Style::new().fg(Color::Blue)),
                        ..Default::default()
                    });
                }
            }
            return suggestions;
        }

        if line.to_uppercase().starts_with("ALTER ") && pos >= 6 {
            let word_start = 6; // After "ALTER "
            let current_word = if pos > word_start {
                &line[word_start..pos]
            } else {
                ""
            };

            let alter_objects = vec![
                ("TABLE", "Alter a table"),
                ("DATABASE", "Alter a database"),
                ("INDEX", "Alter an index"),
                ("VIEW", "Alter a view"),
                ("SCHEMA", "Alter a schema"),
                ("FUNCTION", "Alter a function"),
                ("PROCEDURE", "Alter a procedure"),
                ("SEQUENCE", "Alter a sequence"),
                ("TYPE", "Alter a type"),
                ("ROLE", "Alter a role"),
                ("USER", "Alter a user"),
                ("SYSTEM", "Alter system settings"),
            ];

            let mut suggestions = Vec::new();
            for (obj_type, desc) in alter_objects {
                if obj_type.starts_with(&current_word.to_uppercase()) {
                    suggestions.push(Suggestion {
                        value: obj_type.to_string(),
                        description: Some(desc.to_string()),
                        span: Span {
                            start: word_start,
                            end: pos,
                        },
                        append_whitespace: true,
                        extra: None,
                        style: Some(Style::new().fg(Color::Blue)),
                        ..Default::default()
                    });
                }
            }
            return suggestions;
        }

        // Determine word boundaries for SQL completion
        let word_start = line[..pos]
            .rfind(|c: char| c.is_whitespace() || c == '(' || c == ',')
            .map_or(0, |idx| idx + 1);
        let current_word = &line[word_start..pos];

        // Get database type and create appropriate parser
        let database_type = self.get_database_type();
        let parser = SqlParserFactory::create_parser(database_type.clone());

        // Parse SQL context using database-specific parser
        let enhanced_context = parser.parse_at_cursor(&full_line, pos);
        debug!("[SqlCompleter] Enhanced SQL Context Analysis:");
        debug!("  Database type: {:?}", enhanced_context.database_type);
        debug!(
            "  Current clause: {:?}",
            enhanced_context.base_context.current_clause
        );
        debug!(
            "  Tables in context: {} tables",
            enhanced_context.base_context.tables.len()
        );
        for (i, table) in enhanced_context.base_context.tables.iter().enumerate() {
            debug!(
                "    Table {}: {} (alias: {:?}, schema: {:?})",
                i, table.table, table.alias, table.schema
            );
        }
        debug!("  Expecting: {:?}", enhanced_context.base_context.expecting);
        debug!(
            "  Database-specific context: {:?}",
            enhanced_context.database_context
        );
        debug!("  Current word: '{}'", current_word);

        // Generate suggestions based on enhanced context
        let suggestions = self.generate_enhanced_sql_suggestions(
            &enhanced_context,
            parser.as_ref(),
            current_word,
            word_start,
            pos,
            &full_line,
        );

        debug!(
            "[SqlCompleter] Final results: Generated {} suggestions",
            suggestions.len()
        );
        for (i, suggestion) in suggestions.iter().enumerate() {
            debug!(
                "  Suggestion {}: '{}' - {}",
                i,
                suggestion.value,
                suggestion
                    .description
                    .as_ref()
                    .unwrap_or(&"No description".to_string())
            );
        }
        suggestions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use rstest::rstest;

    // -- slow or failing catalogs ------------------------------------------

    use dbcrust_app::metadata_timeout::testing::{FakeClient, FakeMeta};

    /// The pending hint is process-wide: the tests that stall a catalog or read
    /// the hint run one at a time.
    static HINT_LOCK: Mutex<()> = Mutex::new(());

    fn completer_over(meta: &FakeMeta) -> SqlCompleter {
        let mut database = Database::new_for_test();
        database.install_client_for_test(
            Box::new(FakeClient::new(meta.clone())),
            Duration::from_millis(60),
            Duration::from_secs(5),
        );
        SqlCompleter::new(
            Arc::new(Mutex::new(database)),
            Arc::new(Mutex::new(Config::default())),
        )
    }

    #[test]
    fn a_skipped_lookup_comes_back_after_the_backoff() {
        let backoff = LookupBackoff::default();
        let t0 = Instant::now();
        assert!(!backoff.is_skipped("columns:t", t0));
        backoff.skip("columns:t", t0);
        assert!(backoff.is_skipped("columns:t", t0 + Duration::from_secs(29)));
        assert!(!backoff.is_skipped("columns:t", t0 + LOOKUP_BACKOFF));
        assert!(!backoff.is_skipped("columns:other", t0), "per lookup");
        backoff.skip("columns:t", t0);
        backoff.clear();
        assert!(!backoff.is_skipped("columns:t", t0));
    }

    /// A stalled catalog costs one limit, then the lookup is skipped for 30 s
    /// (no request at all), one hint names the setting, and the lookup is asked
    /// again afterwards: the failure is never remembered as "no columns".
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_timed_out_lookup_is_skipped_for_a_while_and_hinted_once() {
        let _serial = HINT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let meta = FakeMeta::stalling(&["*"]);
        let mut completer = completer_over(&meta);
        let t0 = Instant::now();
        let _ = take_slow_catalog_hint(); // drop any stale hint

        assert!(completer.get_columns_at("orders", t0).is_empty());
        assert_eq!(meta.calls().len(), 1);
        let hint = take_slow_catalog_hint().expect("a hint after a timeout");
        assert!(hint.contains("metadata_timeout_seconds"), "{hint}");
        assert!(!hint.to_lowercase().contains("select"), "{hint}");

        // Typing on: no request, no second hint
        for second in [1, 5, 29] {
            let again = completer.get_columns_at("orders", t0 + Duration::from_secs(second));
            assert!(again.is_empty());
        }
        assert_eq!(meta.calls().len(), 1, "skipped while the backoff lasts");
        assert!(take_slow_catalog_hint().is_none());

        // After the backoff it asks again (and gives up again)
        assert!(
            completer
                .get_columns_at("orders", t0 + Duration::from_secs(31))
                .is_empty()
        );
        assert_eq!(meta.calls().len(), 2);
        let _ = take_slow_catalog_hint();

        // Tables and schemas have their own backoff
        assert!(completer.get_tables_at(None, t0).is_empty());
        assert!(completer.get_schemas_at(t0).is_empty());
        let calls = meta.calls().len();
        assert!(
            completer
                .get_tables_at(None, t0 + Duration::from_secs(2))
                .is_empty()
        );
        assert!(
            completer
                .get_schemas_at(t0 + Duration::from_secs(2))
                .is_empty()
        );
        assert_eq!(meta.calls().len(), calls);
        let _ = take_slow_catalog_hint();
    }

    /// An answer is cached; "no such table" is remembered only briefly, so a
    /// typo does not cost a round trip per Tab and a table created later is
    /// found again.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn answers_are_cached_and_nothing_is_cached_forever_as_empty() {
        let _serial = HINT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let meta = FakeMeta {
            empty: vec!["ghost"],
            ..FakeMeta::default()
        };
        let mut completer = completer_over(&meta);
        let t0 = Instant::now();

        assert_eq!(completer.get_columns_at("orders", t0), ["id"]);
        let hour = t0 + Duration::from_secs(3600);
        assert_eq!(completer.get_columns_at("orders", hour), ["id"]);
        assert_eq!(meta.calls().len(), 1, "a real answer is cached");

        assert!(completer.get_columns_at("ghost", t0).is_empty());
        assert!(
            completer
                .get_columns_at("ghost", t0 + Duration::from_secs(3))
                .is_empty()
        );
        assert_eq!(
            meta.calls().len(),
            2,
            "one round trip for the typo, not one per Tab"
        );
        assert!(
            completer
                .get_columns_at("ghost", t0 + Duration::from_secs(40))
                .is_empty()
        );
        assert_eq!(
            meta.calls().len(),
            3,
            "asked again once the backoff is over"
        );
        assert!(
            take_slow_catalog_hint().is_none(),
            "an empty answer is not a slowness"
        );
    }

    /// A provider error (not a timeout) is skipped briefly and says nothing.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failing_lookup_is_skipped_briefly_without_a_hint() {
        let _serial = HINT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let meta = FakeMeta {
            fail_with: Some("catalog exploded".into()),
            ..FakeMeta::default()
        };
        let mut completer = completer_over(&meta);
        let t0 = Instant::now();
        assert!(completer.get_tables_at(None, t0).is_empty());
        assert!(
            completer
                .get_tables_at(None, t0 + Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(meta.calls().len(), 1);
        assert!(take_slow_catalog_hint().is_none());
    }

    #[rstest]
    // Flat DataFusion column with a literal dot must be quoted whole:
    // "price"."usd" resolves as relation.column, "price.usd" as the column.
    #[case(DatabaseType::CSV, "price.usd", false, "\"price.usd\"")]
    #[case(DatabaseType::Parquet, "data.city", true, "data.city")]
    #[case(DatabaseType::Parquet, "data.select", true, "data.\"select\"")]
    #[case(
        DatabaseType::Elasticsearch,
        "message.keyword",
        false,
        "message.keyword"
    )]
    #[case(DatabaseType::MongoDB, "profile.desc", false, "profile.\"desc\"")]
    #[case(DatabaseType::PostgreSQL, "order", false, "\"order\"")]
    fn column_completion_quoting(
        #[case] database_type: DatabaseType,
        #[case] name: &str,
        #[case] nested_path: bool,
        #[case] expected: &str,
    ) {
        assert_eq!(
            SqlCompleter::format_column_completion(name, database_type, nested_path),
            expected
        );
    }

    #[rstest]
    #[case("analytics.orders", "analytics.orders")]
    #[case("analytics.\"v1.events\"", "analytics.\"v1.events\"")]
    #[case("\"v1.events\"", "\"v1.events\"")]
    #[case("orders", "orders")]
    #[case("OrderItems", "\"OrderItems\"")]
    fn postgres_table_completion_is_quote_aware(#[case] name: &str, #[case] expected: &str) {
        assert_eq!(
            SqlCompleter::format_table_completion(name, DatabaseType::PostgreSQL),
            expected
        );
    }

    #[test]
    fn dotted_head_detection_requires_matching_column() {
        let columns = vec!["data".to_string(), "data.inner".to_string()];
        assert!(SqlCompleter::dotted_head_is_known_column(
            "data.inner",
            &columns
        ));
        assert!(!SqlCompleter::dotted_head_is_known_column(
            "price.usd",
            &columns
        ));
        assert!(!SqlCompleter::dotted_head_is_known_column("data", &columns));
    }

    async fn create_test_database_and_config() -> (Arc<Mutex<Database>>, Arc<Mutex<Config>>) {
        let db = Database::new_for_test();
        let config = Config::default();
        (Arc::new(Mutex::new(db)), Arc::new(Mutex::new(config)))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn white_dragon_qualifier_completion_does_not_invent_schema_without_a_provider() {
        let mut database = Database::new_for_test();
        database.set_connection_info_override(crate::database::ConnectionInfo {
            database_type: DatabaseType::WhiteDragon,
            host: Some("localhost".to_string()),
            port: Some(7700),
            ..Default::default()
        });
        let config = Config::default();
        let mut completer =
            SqlCompleter::new(Arc::new(Mutex::new(database)), Arc::new(Mutex::new(config)));

        let suggestions = completer.complete("tit", 3);
        assert!(
            suggestions
                .iter()
                .all(|suggestion| suggestion.value != "title:")
        );

        let suggestions = completer.complete("SEL", 3);
        let select = suggestions
            .iter()
            .find(|suggestion| suggestion.value == "SELECT")
            .expect("partial SELECT should complete in qualifier-or-SQL mode");
        assert_eq!(select.span, Span { start: 0, end: 3 });
        assert!(select.append_whitespace);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn redis_completes_commands_not_sql_keywords() {
        let mut database = Database::new_for_test();
        database.set_connection_info_override(crate::database::ConnectionInfo {
            database_type: DatabaseType::Redis,
            host: Some("localhost".to_string()),
            ..Default::default()
        });
        let config = Config::default();
        let mut completer =
            SqlCompleter::new(Arc::new(Mutex::new(database)), Arc::new(Mutex::new(config)));

        let suggestions = completer.complete("hg", 2);
        let values: Vec<&str> = suggestions.iter().map(|s| s.value.as_str()).collect();
        assert!(
            values.contains(&"HGET") && values.contains(&"HGETALL"),
            "{values:?}"
        );
        assert!(
            values.iter().all(|value| value.starts_with("HG")),
            "{values:?}"
        );
        assert_eq!(suggestions[0].span, Span { start: 0, end: 2 });

        // No SQL keyword noise at the start of a command line
        let suggestions = completer.complete("SEL", 3);
        assert!(suggestions.iter().all(|s| s.value != "SELECT"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_basic_select_completion() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        let suggestions = completer.complete("SELECT ", 7);

        // Should suggest *, DISTINCT, columns if tables are known
        assert!(suggestions.iter().any(|s| s.value == "*"));
        assert!(suggestions.iter().any(|s| s.value == "DISTINCT"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_from_clause_completion() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        let suggestions = completer.complete("SELECT * FROM ", 14);

        // Should suggest tables and SQL keywords
        // In test mode, might not have real tables but structure should work
        // The completion system may return database-specific suggestions, so check for non-empty results
        assert!(
            !suggestions.is_empty(),
            "Should return some completion suggestions"
        );

        // Verify that suggestions have descriptions (indicating they're properly formed)
        assert!(
            suggestions.iter().all(|s| s.description.is_some()),
            "All suggestions should have descriptions"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_update_statement_completion() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // Test UPDATE: should suggest SET keyword (and tables if available)
        let suggestions = completer.complete("UPDATE ", 7);
        assert!(
            suggestions.iter().any(|s| s.value == "SET"),
            "UPDATE clause should suggest SET keyword, got: {:?}",
            suggestions.iter().map(|s| &s.value).collect::<Vec<_>>()
        );

        // Test SET clause
        let suggestions = completer.complete("UPDATE users SET ", 17);
        assert!(
            suggestions.iter().all(|s| s.description.is_some()),
            "All suggestions should have descriptions"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_delete_statement_completion() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // Test DELETE: should suggest FROM keyword (and tables if available)
        let suggestions = completer.complete("DELETE ", 7);
        assert!(
            suggestions.iter().any(|s| s.value == "FROM"),
            "DELETE clause should suggest FROM keyword, got: {:?}",
            suggestions.iter().map(|s| &s.value).collect::<Vec<_>>()
        );

        // Test DELETE FROM: should suggest tables (same as SELECT FROM)
        let suggestions = completer.complete("DELETE FROM ", 12);
        assert!(
            !suggestions.is_empty(),
            "DELETE FROM should return suggestions"
        );
        assert!(
            suggestions.iter().all(|s| s.description.is_some()),
            "All suggestions should have descriptions"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_backslash_command_completion() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // Test basic backslash completion
        let suggestions = completer.complete("\\", 1);

        // Should suggest backslash commands
        assert!(!suggestions.is_empty());
        assert!(suggestions.iter().any(|s| s.value == "\\h"));
        assert!(suggestions.iter().any(|s| s.value == "\\q"));

        // Test specific backslash command
        let suggestions = completer.complete("\\h", 2);
        assert!(suggestions.iter().any(|s| s.value == "\\h"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_forward_looking_completion_basic() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // Test case: cursor in SELECT, table appears later in FROM clause
        let suggestions = completer.complete("SELECT  FROM users", 7);

        // Should return suggestions (might include keywords and database-specific completions)
        assert!(
            !suggestions.is_empty(),
            "Should provide completion suggestions"
        );

        // All suggestions should have descriptions
        assert!(
            suggestions.iter().all(|s| s.description.is_some()),
            "All suggestions should have descriptions"
        );

        // Should include forward-looking column suggestions if database connection exists
        // (In test environment, columns might not be available, but structure should work)
        println!("Forward-looking suggestions for 'SELECT  FROM users':");
        for suggestion in &suggestions {
            println!(
                "  '{}' - {}",
                suggestion.value,
                suggestion
                    .description
                    .as_ref()
                    .unwrap_or(&"No description".to_string())
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_forward_looking_completion_with_joins() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // Test case: cursor in SELECT with multiple tables via JOIN
        let suggestions =
            completer.complete("SELECT  FROM users u JOIN orders o ON u.id = o.user_id", 7);

        assert!(
            !suggestions.is_empty(),
            "Should provide completion suggestions"
        );
        assert!(
            suggestions.iter().all(|s| s.description.is_some()),
            "All suggestions should have descriptions"
        );

        println!("Forward-looking suggestions for JOIN query:");
        for suggestion in &suggestions {
            println!(
                "  '{}' - {}",
                suggestion.value,
                suggestion
                    .description
                    .as_ref()
                    .unwrap_or(&"No description".to_string())
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_forward_looking_completion_qualified_columns() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // Test case: typing table-qualified column reference
        let suggestions = completer.complete("SELECT u. FROM users u", 9);

        // Note: This specific case might not return suggestions in test environment
        // due to table/column resolution limitations, so we test the structure
        println!(
            "Qualified completion suggestions count: {}",
            suggestions.len()
        );

        println!("Forward-looking qualified column suggestions:");
        for suggestion in &suggestions {
            println!(
                "  '{}' - {}",
                suggestion.value,
                suggestion
                    .description
                    .as_ref()
                    .unwrap_or(&"No description".to_string())
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_forward_looking_completion_mixed_context() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // Test case: some tables before cursor, some after
        let suggestions = completer.complete("UPDATE users SET name =  FROM orders", 24);

        // This is a malformed query, but completion should still work
        assert!(
            !suggestions.is_empty(),
            "Should provide completion suggestions"
        );

        println!("Mixed context suggestions:");
        for suggestion in &suggestions {
            println!(
                "  '{}' - {}",
                suggestion.value,
                suggestion
                    .description
                    .as_ref()
                    .unwrap_or(&"No description".to_string())
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_forward_looking_completion_no_future_tables() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // Test case: cursor after all tables (no future tables)
        let suggestions = completer.complete("SELECT * FROM users WHERE ", 26);

        // Should still provide completions (WHERE clause keywords, existing table columns)
        assert!(
            !suggestions.is_empty(),
            "Should provide completion suggestions"
        );

        println!("No future tables - WHERE clause suggestions:");
        for suggestion in &suggestions {
            println!(
                "  '{}' - {}",
                suggestion.value,
                suggestion
                    .description
                    .as_ref()
                    .unwrap_or(&"No description".to_string())
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_drop_completion_uses_prefix_matching() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // DROP object types should stay prefix-matched
        let suggestions = completer.complete("DROP TAB", 8);
        assert!(
            suggestions.iter().any(|s| s.value == "TABLE"),
            "DROP should suggest TABLE for prefix 'TAB'"
        );

        // "ABLE" is a substring of TABLE but not a prefix
        let suggestions = completer.complete("DROP ABLE", 9);
        assert!(
            !suggestions.iter().any(|s| s.value == "TABLE"),
            "DROP should NOT suggest TABLE for non-prefix 'ABLE'"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_create_completion_uses_prefix_matching() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // CREATE object types should stay prefix-matched
        let suggestions = completer.complete("CREATE VIE", 10);
        assert!(
            suggestions.iter().any(|s| s.value == "VIEW"),
            "CREATE should suggest VIEW for prefix 'VIE'"
        );

        let suggestions = completer.complete("CREATE IEW", 10);
        assert!(
            !suggestions.iter().any(|s| s.value == "VIEW"),
            "CREATE should NOT suggest VIEW for non-prefix 'IEW'"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_alter_completion_uses_prefix_matching() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        let suggestions = completer.complete("ALTER SEQ", 9);
        assert!(
            suggestions.iter().any(|s| s.value == "SEQUENCE"),
            "ALTER should suggest SEQUENCE for prefix 'SEQ'"
        );

        let suggestions = completer.complete("ALTER EQUEN", 11);
        assert!(
            !suggestions.iter().any(|s| s.value == "SEQUENCE"),
            "ALTER should NOT suggest SEQUENCE for non-prefix 'EQUEN'"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_backslash_command_completion_stays_prefix() {
        let (db, config) = create_test_database_and_config().await;
        let mut completer = SqlCompleter::new(db, config);

        // Backslash commands should be prefix-matched
        let suggestions = completer.complete("\\h", 2);
        assert!(suggestions.iter().any(|s| s.value == "\\h"));

        // "onfig" is a substring of "\config" but not a valid command prefix
        let suggestions = completer.complete("\\onfig", 6);
        assert!(
            !suggestions.iter().any(|s| s.value == "\\config"),
            "Backslash commands should use prefix matching"
        );
    }

    mod characterisation {
        use super::*;
        use crate::database::{
            ConnectionInfo, DatabaseClient, DatabaseError, ServerInfo, StructuredQueryResult,
        };
        use crate::model::TableDetails;
        use async_trait::async_trait;

        struct FixtureMeta {
            db_type: DatabaseType,
        }

        impl FixtureMeta {
            fn default_schema_name(&self) -> Option<&'static str> {
                match self.db_type {
                    DatabaseType::PostgreSQL | DatabaseType::Redshift => Some("public"),
                    DatabaseType::SQLite | DatabaseType::LibSql => Some("main"),
                    DatabaseType::SqlServer => Some("dbo"),
                    _ => None,
                }
            }
        }

        #[async_trait]
        impl MetadataProvider for FixtureMeta {
            async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
                Ok(match self.db_type {
                    DatabaseType::PostgreSQL | DatabaseType::Redshift => {
                        vec!["public".into(), "sales".into(), "analytics".into()]
                    }
                    DatabaseType::SqlServer => vec!["dbo".into(), "sales".into()],
                    DatabaseType::ClickHouse => vec!["default".into(), "analytics".into()],
                    DatabaseType::SQLite => vec!["main".into()],
                    DatabaseType::MySQL => vec!["shop".into()],
                    _ => vec![],
                })
            }

            async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
                let tables: Vec<(&str, Option<&str>)> = match self.db_type {
                    DatabaseType::PostgreSQL | DatabaseType::Redshift => vec![
                        ("orders", Some("public")),
                        ("customers", Some("public")),
                        ("order_items", Some("public")),
                        ("Orders", Some("public")),
                        ("sales.events", Some("sales")),
                        ("analytics.metrics", Some("analytics")),
                    ],
                    DatabaseType::SqlServer => vec![
                        ("orders", Some("dbo")),
                        ("customers", Some("dbo")),
                        ("order_items", Some("dbo")),
                        ("Order Items", Some("dbo")),
                        ("sales.events", Some("sales")),
                    ],
                    DatabaseType::ClickHouse => vec![
                        ("orders", Some("default")),
                        ("customers", Some("default")),
                        ("order_items", Some("default")),
                        ("analytics.metrics", Some("analytics")),
                    ],
                    DatabaseType::MySQL => vec![
                        ("orders", None),
                        ("customers", None),
                        ("order_items", None),
                        ("order items", None),
                    ],
                    DatabaseType::SQLite => vec![
                        ("orders", Some("main")),
                        ("customers", Some("main")),
                        ("order_items", Some("main")),
                        ("sqlite_sequence", Some("main")),
                    ],
                    _ => vec![("orders", None), ("customers", None)],
                };
                Ok(tables
                    .into_iter()
                    .filter(|(_, s)| match schema {
                        Some(want) => s.is_some_and(|have| have.eq_ignore_ascii_case(want)),
                        None => true,
                    })
                    .map(|(name, _)| {
                        if let Some(want) = schema {
                            name.strip_prefix(&format!("{want}."))
                                .unwrap_or(name)
                                .to_string()
                        } else {
                            name.to_string()
                        }
                    })
                    .collect())
            }

            async fn get_columns(
                &self,
                table: &str,
                schema: Option<&str>,
            ) -> Result<Vec<String>, DatabaseError> {
                let cols: &[&str] = match (schema, table) {
                    (Some("sales"), "events") | (None, "sales.events") => &["event_id", "payload"],
                    (Some("analytics"), "metrics") | (None, "analytics.metrics") => &["ts", "val"],
                    (_, "orders") => &["id", "customer_id", "status", "total"],
                    (_, "customers") => &["id", "name", "email"],
                    (_, "order_items") => &["id", "order_id", "price"],
                    (_, "Orders") => &["Id", "Label"],
                    (_, "order items") | (_, "Order Items") => &["item_id"],
                    (_, "events") if schema.is_none() => &["event_id", "payload"],
                    _ => &[],
                };
                Ok(cols.iter().map(|c| (*c).to_string()).collect())
            }

            async fn get_functions(
                &self,
                _schema: Option<&str>,
            ) -> Result<Vec<String>, DatabaseError> {
                Ok(vec![])
            }

            async fn get_table_details(
                &self,
                _table: &str,
                _schema: Option<&str>,
            ) -> Result<TableDetails, DatabaseError> {
                Err(DatabaseError::MetadataError("unused in fixture".into()))
            }

            fn supports_explain(&self) -> bool {
                false
            }

            fn default_schema(&self) -> Option<String> {
                self.default_schema_name().map(str::to_string)
            }
        }

        struct FixtureClient {
            meta: FixtureMeta,
            info: ConnectionInfo,
        }

        impl FixtureClient {
            fn new(db_type: DatabaseType) -> Self {
                Self {
                    meta: FixtureMeta {
                        db_type: db_type.clone(),
                    },
                    info: ConnectionInfo {
                        database_type: db_type,
                        ..ConnectionInfo::default()
                    },
                }
            }
        }

        #[async_trait]
        impl DatabaseClient for FixtureClient {
            async fn execute_query_structured(
                &self,
                _sql: &str,
            ) -> Result<StructuredQueryResult, DatabaseError> {
                Ok(StructuredQueryResult::from_display_rows(vec![]))
            }
            async fn test_query(&self, _sql: &str) -> Result<(), DatabaseError> {
                Ok(())
            }
            async fn explain_query(&self, _sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
                Ok(vec![])
            }
            async fn explain_query_raw(
                &self,
                _sql: &str,
            ) -> Result<Vec<Vec<String>>, DatabaseError> {
                Ok(vec![])
            }
            async fn list_databases(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
                Ok(vec![])
            }
            async fn connect_to_database(&mut self, _database: &str) -> Result<(), DatabaseError> {
                Ok(())
            }
            fn get_current_database(&self) -> String {
                "shop".into()
            }
            fn get_connection_info(&self) -> &ConnectionInfo {
                &self.info
            }
            fn get_metadata_provider(&self) -> &dyn MetadataProvider {
                &self.meta
            }
            async fn is_connected(&self) -> bool {
                true
            }
            async fn close(&mut self) -> Result<(), DatabaseError> {
                Ok(())
            }
            async fn get_server_info(&self) -> Result<ServerInfo, DatabaseError> {
                Err(DatabaseError::ConnectionError("fixture".into()))
            }
        }

        fn completer_for(db_type: DatabaseType) -> SqlCompleter {
            let mut db = Database::new_for_test();
            db.install_client_for_test(
                Box::new(FixtureClient::new(db_type)),
                Duration::from_secs(2),
                Duration::from_secs(5),
            );
            SqlCompleter::new(
                Arc::new(Mutex::new(db)),
                Arc::new(Mutex::new(Config::default())),
            )
        }

        fn at_caret(marked: &str) -> (String, usize) {
            let caret = marked.find('|').expect("caret marker |");
            (marked.replacen('|', "", 1), caret)
        }

        /// The 78-position caret matrix shared with `gui/core/src/completion.rs`.
        const MATRIX: &[(&str, DatabaseType, &str)] = &[
            // Group A: SELECT
            ("A01_select_empty", DatabaseType::PostgreSQL, "SELECT |"),
            (
                "A02_select_fwd_cols",
                DatabaseType::PostgreSQL,
                "SELECT | FROM orders",
            ),
            (
                "A03_select_fwd_partial",
                DatabaseType::PostgreSQL,
                "SELECT st| FROM orders",
            ),
            (
                "A04_select_fwd_alias",
                DatabaseType::PostgreSQL,
                "SELECT o.| FROM orders o",
            ),
            (
                "A05_select_fwd_join",
                DatabaseType::PostgreSQL,
                "SELECT | FROM orders o JOIN customers c ON o.customer_id = c.id",
            ),
            (
                "A06_select_schema_tbl_dot",
                DatabaseType::PostgreSQL,
                "SELECT sales.events.| FROM sales.events",
            ),
            (
                "A07_select_func_arg",
                DatabaseType::PostgreSQL,
                "SELECT count(| FROM orders",
            ),
            (
                "A08_select_comma_sqlite",
                DatabaseType::SQLite,
                "SELECT id, na| FROM customers",
            ),
            // Group B: FROM
            (
                "B09_from_empty",
                DatabaseType::PostgreSQL,
                "SELECT * FROM |",
            ),
            (
                "B10_from_partial",
                DatabaseType::PostgreSQL,
                "SELECT * FROM ord|",
            ),
            (
                "B11_from_after_table",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders |",
            ),
            (
                "B12_from_after_alias",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders o |",
            ),
            (
                "B13_from_comma",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders, |",
            ),
            (
                "B14_from_mysql_backticks",
                DatabaseType::MySQL,
                "SELECT * FROM |",
            ),
            // Group C: JOIN & ON
            (
                "C15_join_empty",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders JOIN |",
            ),
            (
                "C16_left_outer_join_partial",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders LEFT OUTER JOIN cust|",
            ),
            (
                "C17_join_after_alias",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders o JOIN customers c |",
            ),
            (
                "C18_on_empty",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders o JOIN customers c ON |",
            ),
            (
                "C19_on_alias_dot",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders o JOIN customers c ON o.customer_id = c.|",
            ),
            (
                "C20_on_and",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders o JOIN customers c ON o.id = c.id AND |",
            ),
            (
                "C21_on_mysql_alias_dot",
                DatabaseType::MySQL,
                "SELECT * FROM orders o INNER JOIN customers c ON o.|",
            ),
            // Group D: WHERE
            (
                "D22_where_empty",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders WHERE |",
            ),
            (
                "D23_where_partial",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders WHERE st|",
            ),
            (
                "D24_where_alias_dot",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders o WHERE o.|",
            ),
            (
                "D25_where_after_and",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders WHERE status = 'open' AND |",
            ),
            (
                "D26_where_mysql_op",
                DatabaseType::MySQL,
                "SELECT * FROM orders WHERE status REG|",
            ),
            (
                "D27_where_sqlite",
                DatabaseType::SQLite,
                "SELECT * FROM orders WHERE |",
            ),
            // Group E: GROUP BY & HAVING
            (
                "E28_group_by_empty",
                DatabaseType::PostgreSQL,
                "SELECT status, count(*) FROM orders GROUP BY |",
            ),
            (
                "E29_group_by_partial",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders GROUP BY st|",
            ),
            (
                "E30_having_empty",
                DatabaseType::PostgreSQL,
                "SELECT status FROM orders GROUP BY status HAVING |",
            ),
            (
                "E31_group_by_clickhouse",
                DatabaseType::ClickHouse,
                "SELECT status, count(*) FROM orders GROUP BY |",
            ),
            // Group F: ORDER BY
            (
                "F32_order_by_empty",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders ORDER BY |",
            ),
            (
                "F33_order_by_partial",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders ORDER BY tot|",
            ),
            (
                "F34_order_by_dir",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders ORDER BY total |",
            ),
            (
                "F35_order_by_sqlite",
                DatabaseType::SQLite,
                "SELECT * FROM orders ORDER BY |",
            ),
            // Group G: INSERT
            (
                "G36_insert_into_table",
                DatabaseType::PostgreSQL,
                "INSERT INTO |",
            ),
            (
                "G37_insert_cols_open",
                DatabaseType::PostgreSQL,
                "INSERT INTO orders (|",
            ),
            (
                "G38_insert_cols_comma",
                DatabaseType::PostgreSQL,
                "INSERT INTO orders (id, |",
            ),
            (
                "G39_insert_values_mysql",
                DatabaseType::MySQL,
                "INSERT INTO orders (id) VALUES (|",
            ),
            // Group H: UPDATE
            ("H40_update_table", DatabaseType::PostgreSQL, "UPDATE |"),
            (
                "H41_update_after_table",
                DatabaseType::PostgreSQL,
                "UPDATE orders |",
            ),
            (
                "H42_update_set_empty",
                DatabaseType::PostgreSQL,
                "UPDATE orders SET |",
            ),
            (
                "H43_update_where",
                DatabaseType::PostgreSQL,
                "UPDATE orders SET status = 'done' WHERE |",
            ),
            // Group I: DELETE
            ("I44_delete_empty", DatabaseType::PostgreSQL, "DELETE |"),
            ("I45_delete_from", DatabaseType::PostgreSQL, "DELETE FROM |"),
            (
                "I46_delete_where",
                DatabaseType::PostgreSQL,
                "DELETE FROM orders WHERE |",
            ),
            // Group J: CTE
            (
                "J47_cte_from",
                DatabaseType::PostgreSQL,
                "WITH active AS (SELECT * FROM orders) SELECT * FROM |",
            ),
            (
                "J48_cte_select",
                DatabaseType::PostgreSQL,
                "WITH active AS (SELECT * FROM orders) SELECT | FROM active",
            ),
            (
                "J49_cte_body_select",
                DatabaseType::PostgreSQL,
                "WITH recent AS (SELECT | FROM orders) SELECT * FROM recent",
            ),
            (
                "J50_cte_sqlite_prefix",
                DatabaseType::SQLite,
                "WITH recent AS (SELECT 1) SELECT * FROM rec|",
            ),
            // Group K: Subquery
            (
                "K51_subquery_from",
                DatabaseType::PostgreSQL,
                "SELECT * FROM (SELECT | FROM orders) sub",
            ),
            (
                "K52_subquery_in",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders WHERE customer_id IN (SELECT | FROM customers)",
            ),
            (
                "K53_subquery_alias_dot",
                DatabaseType::PostgreSQL,
                "SELECT * FROM (SELECT id FROM orders) sub WHERE sub.|",
            ),
            // Group L: Quoted names
            (
                "L54_quoted_pg_table",
                DatabaseType::PostgreSQL,
                "SELECT * FROM \"Ord|\"",
            ),
            (
                "L55_quoted_mysql_backtick",
                DatabaseType::MySQL,
                "SELECT * FROM `ord|",
            ),
            (
                "L56_quoted_mssql_bracket",
                DatabaseType::SqlServer,
                "SELECT * FROM [Ord|",
            ),
            (
                "L57_quoted_pg_alias_dot",
                DatabaseType::PostgreSQL,
                "SELECT \"o\".| FROM orders \"o\"",
            ),
            (
                "L58_quoted_pg_schema_dot",
                DatabaseType::PostgreSQL,
                "SELECT * FROM \"sales\".|",
            ),
            // Group M: Schema-qualified
            (
                "M59_schema_pg_dot",
                DatabaseType::PostgreSQL,
                "SELECT * FROM sales.|",
            ),
            (
                "M60_schema_pg_partial",
                DatabaseType::PostgreSQL,
                "SELECT * FROM sales.ev|",
            ),
            (
                "M61_schema_pg_select_cols",
                DatabaseType::PostgreSQL,
                "SELECT | FROM sales.events",
            ),
            (
                "M62_schema_mssql_dbo",
                DatabaseType::SqlServer,
                "SELECT * FROM dbo.|",
            ),
            (
                "M63_schema_redshift",
                DatabaseType::Redshift,
                "SELECT * FROM analytics.|",
            ),
            (
                "M64_schema_clickhouse",
                DatabaseType::ClickHouse,
                "SELECT * FROM analytics.|",
            ),
            // Group N: Multi-statement
            (
                "N65_multi_stmt_isolation",
                DatabaseType::PostgreSQL,
                "SELECT * FROM customers; SELECT | FROM orders",
            ),
            (
                "N66_multi_stmt_start",
                DatabaseType::PostgreSQL,
                "SELECT 1; |",
            ),
            (
                "N67_multi_stmt_from",
                DatabaseType::PostgreSQL,
                "SELECT * FROM customers; SELECT * FROM |",
            ),
            // Group O: Comments & literals
            (
                "O68_leading_line_comment",
                DatabaseType::PostgreSQL,
                "-- note\nSELECT * FROM |",
            ),
            (
                "O69_inline_block_comment",
                DatabaseType::PostgreSQL,
                "SELECT /* inline */ | FROM orders",
            ),
            (
                "O70_inside_line_comment",
                DatabaseType::PostgreSQL,
                "SELECT 1 -- inside comment|",
            ),
            (
                "O71_inside_block_comment",
                DatabaseType::PostgreSQL,
                "SELECT /* block| */ 1",
            ),
            (
                "O72_inside_string_literal",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders WHERE status = 'op|'",
            ),
            // Group P: Incomplete SQL & dialects
            (
                "P73_incomplete_stmt_start",
                DatabaseType::PostgreSQL,
                "sel|",
            ),
            (
                "P74_inside_number",
                DatabaseType::PostgreSQL,
                "SELECT * FROM orders WHERE a = 12|",
            ),
            (
                "P75_mssql_top",
                DatabaseType::SqlServer,
                "SELECT TOP 10 | FROM orders",
            ),
            (
                "P76_redshift_ilike",
                DatabaseType::Redshift,
                "SELECT * FROM orders WHERE status IL|",
            ),
            (
                "P77_clickhouse_from_partial",
                DatabaseType::ClickHouse,
                "SELECT * FROM ord|",
            ),
            ("P78_sqlite_pragma", DatabaseType::SQLite, "PRAG|"),
        ];

        #[tokio::test(flavor = "multi_thread")]
        async fn cli_characterisation_matrix_snapshot() {
            // Baseline snapshot of the legacy CLI completion engine across all
            // 78 caret positions (6 engines: PostgreSQL, MySQL, SQLite,
            // SQL Server, Redshift, ClickHouse). Each entry records
            // `(id, suggestion_count, top_suggestions_up_to_8)`.
            //
            // Disagreements with the GUI engine (`gui/core/src/completion.rs`):
            // - A01: CLI includes `*` and `DISTINCT`; GUI omits `*` in SELECT.
            // - A03: CLI substring-matches (`customer_id` before `status`); GUI ranks prefix `status` first.
            // - A04/C19/C21/D24: CLI inserts `alias.col` replacing from before alias; GUI inserts `col` after `.` (plus `*`).
            // - A05: CLI leaves ambiguous `id` unqualified; GUI qualifies ambiguous `o.id`/`c.id`.
            // - A06: CLI returns 0 for `sales.events.|`; GUI returns `*`, `event_id`, `payload`.
            // - B09/I45: CLI adds `LATERAL` in PG FROM; GUI returns tables only.
            // - B10/P77: CLI suggests keyword `ORDER` before table `orders`; GUI returns tables only.
            // - B13: CLI suggests keywords after `FROM orders, |`; GUI returns tables.
            // - C15: CLI puts keywords before tables in `JOIN |`; GUI returns tables only.
            // - C18/C20: CLI puts keywords before columns in `ON |`; GUI puts columns first.
            // - E28/E31/F32/F34/F35: CLI puts keywords before columns in GROUP BY / ORDER BY; GUI puts columns first.
            // - G36/G37/G38: CLI returns 0 tables/columns in INSERT INTO; GUI completes tables and target columns.
            // - H40: CLI suggests `SET` alongside tables after `UPDATE `; GUI suggests tables only.
            // - H41: CLI repeats tables after `UPDATE orders |`; GUI suggests `SET` and clause keywords.
            // - J47/J50: CLI fails to offer CTEs or tables after `WITH ... SELECT * FROM |`; GUI offers CTE first, then tables.
            // - L54/L55/L57/L58: CLI returns 0 for quoted tables/aliases/schemas; GUI unquotes and completes them.
            // - L56: CLI returns 0 for SQL Server `[Ord|`; GUI does not tokenize `[...]` as Quoted either (replaces only `Ord` after `[`, producing broken `[orders` / `[[Order Items]`).
            // - M59/M60/M62/M63/M64: CLI returns 0 for `dbo.|` and wrongly quotes `"analytics.metrics"` / `` `analytics.metrics` `` as one ident; GUI lists bare schema tables.
            // - N65/N66/N67: CLI leaks previous statement's tables/clauses across `;`; GUI scopes to the statement under the caret.
            // - P73: CLI uppercases `SELECT` for lowercase `sel|`; GUI matches typed case (`select`).
            const EXPECTED: &[(&str, usize, &[&str])] = &[
                (
                    "A01_select_empty",
                    80,
                    &[
                        "FROM",
                        "WHERE",
                        "GROUP",
                        "ORDER",
                        "LIMIT",
                        "UNION",
                        "INTERSECT",
                        "EXCEPT",
                    ],
                ),
                (
                    "A02_select_fwd_cols",
                    76,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "COUNT(",
                        "SUM(",
                        "AVG(",
                        "MAX(",
                    ],
                ),
                (
                    "A03_select_fwd_partial",
                    10,
                    &[
                        "customer_id",
                        "status",
                        "SUBSTR(",
                        "SUBSTRING(",
                        "GREATEST(",
                        "LEAST(",
                        "STRING_AGG(",
                        "UNNEST(",
                    ],
                ),
                (
                    "A04_select_fwd_alias",
                    4,
                    &["o.id", "o.customer_id", "o.status", "o.total"],
                ),
                (
                    "A05_select_fwd_join",
                    78,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "name",
                        "email",
                        "COUNT(",
                        "SUM(",
                    ],
                ),
                ("A06_select_schema_tbl_dot", 0, &[]),
                (
                    "A07_select_func_arg",
                    76,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "COUNT(",
                        "SUM(",
                        "AVG(",
                        "MAX(",
                    ],
                ),
                ("A08_select_comma_sqlite", 1, &["name"]),
                (
                    "B09_from_empty",
                    7,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                        "LATERAL",
                    ],
                ),
                (
                    "B10_from_partial",
                    4,
                    &["ORDER", "orders", "order_items", "\"Orders\""],
                ),
                (
                    "B11_from_after_table",
                    16,
                    &[
                        "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "ORDER", "GROUP",
                    ],
                ),
                (
                    "B12_from_after_alias",
                    16,
                    &[
                        "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "ORDER", "GROUP",
                    ],
                ),
                (
                    "B13_from_comma",
                    16,
                    &[
                        "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "ORDER", "GROUP",
                    ],
                ),
                (
                    "B14_from_mysql_backticks",
                    4,
                    &["orders", "customers", "order_items", "`order items`"],
                ),
                (
                    "C15_join_empty",
                    18,
                    &[
                        "ON", "USING", "AND", "OR", "WHERE", "GROUP", "ORDER", "LIMIT",
                    ],
                ),
                ("C16_left_outer_join_partial", 1, &["customers"]),
                (
                    "C17_join_after_alias",
                    18,
                    &[
                        "ON", "USING", "AND", "OR", "WHERE", "GROUP", "ORDER", "LIMIT",
                    ],
                ),
                (
                    "C18_on_empty",
                    18,
                    &[
                        "ON", "USING", "AND", "OR", "WHERE", "GROUP", "ORDER", "LIMIT",
                    ],
                ),
                ("C19_on_alias_dot", 3, &["c.id", "c.name", "c.email"]),
                (
                    "C20_on_and",
                    18,
                    &[
                        "ON", "USING", "AND", "OR", "WHERE", "GROUP", "ORDER", "LIMIT",
                    ],
                ),
                (
                    "C21_on_mysql_alias_dot",
                    4,
                    &["o.id", "o.customer_id", "o.status", "o.total"],
                ),
                (
                    "D22_where_empty",
                    55,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "AND",
                        "OR",
                        "NOT",
                        "IN",
                    ],
                ),
                ("D23_where_partial", 2, &["customer_id", "status"]),
                (
                    "D24_where_alias_dot",
                    4,
                    &["o.id", "o.customer_id", "o.status", "o.total"],
                ),
                (
                    "D25_where_after_and",
                    55,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "AND",
                        "OR",
                        "NOT",
                        "IN",
                    ],
                ),
                ("D26_where_mysql_op", 1, &["REGEXP"]),
                (
                    "D27_where_sqlite",
                    31,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "AND",
                        "OR",
                        "NOT",
                        "IN",
                    ],
                ),
                (
                    "E28_group_by_empty",
                    6,
                    &["HAVING", "ORDER", "id", "customer_id", "status", "total"],
                ),
                ("E29_group_by_partial", 2, &["customer_id", "status"]),
                (
                    "E30_having_empty",
                    21,
                    &[
                        "AND", "OR", "ORDER", "NOT", "IN", "EXISTS", "BETWEEN", "LIKE",
                    ],
                ),
                (
                    "E31_group_by_clickhouse",
                    6,
                    &["HAVING", "ORDER", "id", "customer_id", "status", "total"],
                ),
                (
                    "F32_order_by_empty",
                    8,
                    &[
                        "ASC",
                        "DESC",
                        "LIMIT",
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "PARTITION BY",
                    ],
                ),
                ("F33_order_by_partial", 1, &["total"]),
                (
                    "F34_order_by_dir",
                    8,
                    &[
                        "ASC",
                        "DESC",
                        "LIMIT",
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "PARTITION BY",
                    ],
                ),
                (
                    "F35_order_by_sqlite",
                    7,
                    &[
                        "ASC",
                        "DESC",
                        "LIMIT",
                        "id",
                        "customer_id",
                        "status",
                        "total",
                    ],
                ),
                (
                    "G36_insert_into_table",
                    9,
                    &[
                        "INTO", "VALUES", "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER",
                    ],
                ),
                (
                    "G37_insert_cols_open",
                    9,
                    &[
                        "INTO", "VALUES", "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER",
                    ],
                ),
                (
                    "G38_insert_cols_comma",
                    9,
                    &[
                        "INTO", "VALUES", "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER",
                    ],
                ),
                (
                    "G39_insert_values_mysql",
                    121,
                    &[
                        "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP",
                        "REPLACE",
                    ],
                ),
                (
                    "H40_update_table",
                    7,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                        "SET",
                    ],
                ),
                (
                    "H41_update_after_table",
                    7,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                        "SET",
                    ],
                ),
                (
                    "H42_update_set_empty",
                    5,
                    &["WHERE", "id", "customer_id", "status", "total"],
                ),
                (
                    "H43_update_where",
                    55,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "AND",
                        "OR",
                        "NOT",
                        "IN",
                    ],
                ),
                (
                    "I44_delete_empty",
                    7,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                        "FROM",
                    ],
                ),
                (
                    "I45_delete_from",
                    7,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                        "LATERAL",
                    ],
                ),
                (
                    "I46_delete_where",
                    55,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "AND",
                        "OR",
                        "NOT",
                        "IN",
                    ],
                ),
                (
                    "J47_cte_from",
                    17,
                    &[
                        "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "ORDER", "GROUP",
                    ],
                ),
                (
                    "J48_cte_select",
                    85,
                    &[
                        "FROM",
                        "WHERE",
                        "GROUP",
                        "ORDER",
                        "LIMIT",
                        "UNION",
                        "INTERSECT",
                        "EXCEPT",
                    ],
                ),
                (
                    "J49_cte_body_select",
                    77,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "COUNT(",
                        "SUM(",
                        "AVG(",
                        "MAX(",
                    ],
                ),
                ("J50_cte_sqlite_prefix", 0, &[]),
                (
                    "K51_subquery_from",
                    76,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "COUNT(",
                        "SUM(",
                        "AVG(",
                        "MAX(",
                    ],
                ),
                (
                    "K52_subquery_in",
                    78,
                    &[
                        "id",
                        "name",
                        "email",
                        "customer_id",
                        "status",
                        "total",
                        "COUNT(",
                        "SUM(",
                    ],
                ),
                ("K53_subquery_alias_dot", 0, &[]),
                ("L54_quoted_pg_table", 0, &[]),
                ("L55_quoted_mysql_backtick", 0, &[]),
                ("L56_quoted_mssql_bracket", 0, &[]),
                ("L57_quoted_pg_alias_dot", 0, &[]),
                ("L58_quoted_pg_schema_dot", 0, &[]),
                ("M59_schema_pg_dot", 1, &["sales.events"]),
                ("M60_schema_pg_partial", 1, &["sales.events"]),
                (
                    "M61_schema_pg_select_cols",
                    74,
                    &[
                        "event_id", "payload", "COUNT(", "SUM(", "AVG(", "MAX(", "MIN(", "UPPER(",
                    ],
                ),
                ("M62_schema_mssql_dbo", 0, &[]),
                ("M63_schema_redshift", 1, &["\"analytics.metrics\""]),
                ("M64_schema_clickhouse", 1, &["`analytics.metrics`"]),
                (
                    "N65_multi_stmt_isolation",
                    78,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "name",
                        "email",
                        "COUNT(",
                        "SUM(",
                    ],
                ),
                (
                    "N66_multi_stmt_start",
                    80,
                    &[
                        "FROM",
                        "WHERE",
                        "GROUP",
                        "ORDER",
                        "LIMIT",
                        "UNION",
                        "INTERSECT",
                        "EXCEPT",
                    ],
                ),
                (
                    "N67_multi_stmt_from",
                    16,
                    &[
                        "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "ORDER", "GROUP",
                    ],
                ),
                (
                    "O68_leading_line_comment",
                    7,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                        "LATERAL",
                    ],
                ),
                (
                    "O69_inline_block_comment",
                    76,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "COUNT(",
                        "SUM(",
                        "AVG(",
                        "MAX(",
                    ],
                ),
                ("O70_inside_line_comment", 0, &[]),
                ("O71_inside_block_comment", 0, &[]),
                ("O72_inside_string_literal", 0, &[]),
                ("P73_incomplete_stmt_start", 1, &["SELECT"]),
                ("P74_inside_number", 0, &[]),
                (
                    "P75_mssql_top",
                    76,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "COUNT(",
                        "SUM(",
                        "AVG(",
                        "MAX(",
                    ],
                ),
                ("P76_redshift_ilike", 1, &["ILIKE"]),
                (
                    "P77_clickhouse_from_partial",
                    3,
                    &["ORDER", "orders", "order_items"],
                ),
                ("P78_sqlite_pragma", 1, &["PRAGMA"]),
            ];
            assert_eq!(MATRIX.len(), EXPECTED.len());

            let mut completers: HashMap<String, SqlCompleter> = HashMap::new();
            for ((id, db_type, marked), (exp_id, exp_len, exp_top)) in MATRIX.iter().zip(EXPECTED) {
                assert_eq!(id, exp_id);
                let completer = completers
                    .entry(format!("{db_type:?}"))
                    .or_insert_with(|| completer_for(db_type.clone()));
                let (sql, caret) = at_caret(marked);
                let suggestions = completer.complete(&sql, caret);
                let vals: Vec<&str> = suggestions.iter().map(|s| s.value.as_str()).collect();
                let preview: Vec<&str> = vals.iter().copied().take(8).collect();
                assert_eq!(
                    (vals.len(), preview.as_slice()),
                    (*exp_len, *exp_top),
                    "CLI snapshot mismatch on {id} ({db_type:?}): {marked}"
                );
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn perf_500_line_buffer_baseline() {
            let mut completer = completer_for(DatabaseType::PostgreSQL);
            // Warm caches once (steady-state keystroke cost)
            let _ = completer.complete("SELECT * FROM orders WHERE ", 27);
            let mut buf = String::new();
            for i in 0..495 {
                buf.push_str(&format!("SELECT id, status FROM orders WHERE id = {i};\n"));
            }
            buf.push_str("SELECT o.id, c.name\nFROM orders o\nJOIN customers c ON o.customer_id = c.id\nWHERE o.st");
            let caret = buf.len();
            let iters = 20;
            let start = Instant::now();
            for _ in 0..iters {
                let s = completer.complete(&buf, caret);
                std::hint::black_box(s);
            }
            let per_call = start.elapsed() / iters;
            println!(
                "PERF_500_CLI: {:?} per keystroke ({} bytes)",
                per_call,
                buf.len()
            );
        }
    }
}
