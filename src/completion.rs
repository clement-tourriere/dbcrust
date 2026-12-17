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
use dbcrust_core::completion::{
    Candidate, CandidateKind, Clause, ColumnCandidate, CompletionNames, Context, SchemaView,
    analyze_with_mode, suggest_prepared,
};
use dbcrust_core::model::{TableEntry, TableKind};
use dbcrust_core::sql_buffer::SplitMode;
use nu_ansi_term::{Color, Style};
use reedline::{Completer, Span, Suggestion};
use regex::Regex;
use std::collections::HashMap;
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
    /// Prepared table entries and folded names for the shared SQL engine
    prepared_tables: Option<(DatabaseType, Vec<TableEntry>, CompletionNames)>,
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
            prepared_tables: None,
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
            prepared_tables: None,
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
        self.prepared_tables = None;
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

    /// Format a metadata table name for insertion into SQL.
    fn format_table_completion(name: &str, database_type: DatabaseType) -> String {
        // Quote-aware split so packed names like `analytics."v1.events"`
        // round-trip instead of becoming a 3-part reference.
        let (schema, table) = dbcrust_core::model::listed_table_parts(name, &database_type);
        let quoted_table = crate::ident::quote_identifier(&database_type, &table);
        match schema {
            Some(schema) => format!(
                "{}.{quoted_table}",
                crate::ident::quote_identifier(&database_type, &schema)
            ),
            None => quoted_table,
        }
    }

    /// Format a column/field name for insertion into SQL.
    ///
    /// `dotted_is_nested_path` says whether a dot means path traversal
    /// (Elasticsearch/Mongo fields always; DataFusion struct access only when
    /// the head segment is itself a column). A flat DataFusion column whose
    /// name contains a literal dot must be quoted whole — `"price"."usd"`
    /// resolves as relation.column, `"price.usd"` as the column.
    #[cfg(test)]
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
                .map(|part| crate::ident::quote_identifier(&database_type, part))
                .collect::<Vec<_>>()
                .join(".");
        }
        crate::ident::quote_identifier(&database_type, name)
    }

    /// True when a dotted name is a nested/struct path — its head segment
    /// exists as a column of the same table (e.g. Parquet struct `data` with
    /// path `data.inner`), as opposed to a flat name containing a dot.
    #[cfg(test)]
    fn dotted_head_is_known_column(name: &str, columns: &[String]) -> bool {
        match name.split_once('.') {
            Some((head, _)) => columns.iter().any(|column| column == head),
            None => false,
        }
    }

    fn default_schema_name(database_type: &DatabaseType) -> Option<&'static str> {
        match database_type {
            DatabaseType::PostgreSQL | DatabaseType::Redshift => Some("public"),
            DatabaseType::SQLite | DatabaseType::LibSql | DatabaseType::DuckDB => Some("main"),
            DatabaseType::SqlServer => Some("dbo"),
            _ => None,
        }
    }

    /// Convert cached table names into `TableEntry`s + pre-folded names for the
    /// shared `dbcrust_core::completion` engine.
    fn ensure_prepared_tables(&mut self, database_type: &DatabaseType) {
        if self
            .prepared_tables
            .as_ref()
            .is_some_and(|(cached_type, _, _)| cached_type == database_type)
        {
            return;
        }
        let raw_tables = self.get_tables(None);
        if raw_tables.is_empty() {
            return;
        }
        let entries = Self::table_entries(raw_tables, database_type);
        let names = CompletionNames::new(&entries);
        self.prepared_tables = Some((database_type.clone(), entries, names));
    }

    fn table_entries(listed: Vec<TableInfo>, database_type: &DatabaseType) -> Vec<TableEntry> {
        let default_schema = Self::default_schema_name(database_type);
        listed
            .into_iter()
            .map(|table| {
                let clean_name = table
                    .name
                    .find(" (use ")
                    .map_or(table.name.as_str(), |idx| &table.name[..idx]);
                let (schema, name) =
                    dbcrust_core::model::listed_table_parts(clean_name, database_type);
                let schema = table
                    .schema
                    .or(schema)
                    .or_else(|| default_schema.map(str::to_string));
                let kind = match database_type {
                    DatabaseType::MongoDB => TableKind::Collection,
                    DatabaseType::Elasticsearch => TableKind::Index,
                    _ => TableKind::Table,
                };
                TableEntry {
                    schema,
                    name,
                    kind,
                    owner: None,
                }
            })
            .collect()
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

    /// Prefix-only DDL object-type completion for the single word right after
    /// `DROP `, `CREATE `, or `ALTER `. Once a second word is started (e.g.
    /// `DROP TABLE |`), returns `None` so the shared SQL engine completes
    /// table/object names.
    fn complete_ddl_object_type(
        sql_part: &str,
        sql_pos: usize,
        offset: usize,
    ) -> Option<Vec<Suggestion>> {
        let prefix = sql_part.get(..sql_pos)?;
        let upper = prefix.to_ascii_uppercase();
        let (word_start, objects): (usize, &[(&str, &str)]) = if upper.starts_with("DROP ") {
            (
                5,
                &[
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
                ],
            )
        } else if upper.starts_with("CREATE ") {
            (
                7,
                &[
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
                ],
            )
        } else if upper.starts_with("ALTER ") {
            (
                6,
                &[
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
                ],
            )
        } else {
            return None;
        };

        let current_word = &prefix[word_start..];
        if current_word.contains(char::is_whitespace) {
            return None;
        }
        let upper_word = current_word.to_ascii_uppercase();
        let span = Span {
            start: word_start + offset,
            end: sql_pos + offset,
        };
        Some(
            objects
                .iter()
                .filter(|(obj_type, _)| obj_type.starts_with(&upper_word))
                .map(|(obj_type, desc)| Suggestion {
                    value: (*obj_type).to_string(),
                    description: Some((*desc).to_string()),
                    span,
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Blue)),
                    ..Default::default()
                })
                .collect(),
        )
    }

    fn candidate_to_suggestion(candidate: Candidate, span: Span) -> Suggestion {
        let (fallback_desc, color, append_whitespace) = match candidate.kind {
            CandidateKind::Table => ("Table", Color::Green, false),
            CandidateKind::View => ("View", Color::Green, false),
            CandidateKind::Schema => ("Schema", Color::Green, false),
            CandidateKind::Cte => ("CTE", Color::Green, false),
            CandidateKind::Column => ("Column", Color::Cyan, false),
            CandidateKind::Alias => ("Alias", Color::Cyan, false),
            CandidateKind::Function => ("Function", Color::Magenta, false),
            CandidateKind::Keyword => ("SQL Keyword", Color::Blue, true),
            CandidateKind::SavedQuery => ("Saved query", Color::Yellow, false),
        };
        let description = if candidate.detail.is_empty() {
            fallback_desc.to_string()
        } else {
            candidate.detail
        };
        Suggestion {
            value: candidate.insert,
            description: Some(description),
            span,
            append_whitespace,
            extra: None,
            style: Some(Style::new().fg(color)),
            ..Default::default()
        }
    }

    /// Complete a SQL statement using the shared `dbcrust_core::completion`
    /// engine, shifting replacement spans by `offset` (non-zero for `\ef`,
    /// `\er`, `\ex`, and `\ns`).
    fn complete_sql_query(
        &mut self,
        sql_part: &str,
        sql_pos: usize,
        offset: usize,
    ) -> Vec<Suggestion> {
        let sql_pos = sql_pos.min(sql_part.len());
        if let Some(ddl_suggestions) = Self::complete_ddl_object_type(sql_part, sql_pos, offset) {
            return ddl_suggestions;
        }

        let database_type = self.get_database_type();
        let unsplit = database_type == DatabaseType::MongoDB;
        let Some(plan) = analyze_with_mode(
            sql_part,
            sql_pos,
            Some(&database_type),
            SplitMode::Semicolons,
            unsplit,
        ) else {
            return Vec::new();
        };

        let needs_catalog = !matches!(plan.context, Context::StatementStart | Context::Clause);
        let mut extra_tables: Option<Vec<TableEntry>> = None;
        if needs_catalog {
            self.ensure_prepared_tables(&database_type);

            // A schema the statement names but the default listing lacks (MySQL
            // lists the current database only): ask the catalog for that one
            if database_type != DatabaseType::MongoDB {
                let listed = self
                    .prepared_tables
                    .as_ref()
                    .map_or(&[][..], |(_, entries, _)| entries.as_slice());
                let mut fetched = Vec::new();
                for schema in plan.missing_schemas(listed) {
                    let found = self.get_tables(Some(&schema));
                    fetched.extend(Self::table_entries(found, &database_type));
                }
                if !fetched.is_empty() {
                    if let Some((_, entries, _)) = &self.prepared_tables {
                        fetched.extend(entries.iter().cloned());
                    }
                    extra_tables = Some(fetched);
                }
            }
        }

        let catalog: &[TableEntry] = match (&extra_tables, &self.prepared_tables) {
            (Some(tables), _) => tables,
            (None, Some((cached_type, tables, _))) if *cached_type == database_type => tables,
            _ => &[],
        };

        // Tables no listing shows (system catalogs, temporary or just created
        // tables, aliases, or all of them if the listing failed) are asked for
        // by name; those that have columns join the listing
        let unlisted = plan.unlisted_tables(catalog, Some(&database_type));
        let mut found: Vec<TableEntry> = unlisted
            .into_iter()
            .filter(|entry| {
                let lookup = dbcrust_core::ident::table_reference(&database_type, entry);
                !self.get_columns(&lookup).is_empty()
            })
            .collect();
        if !found.is_empty() {
            found.extend(
                extra_tables
                    .take()
                    .or_else(|| {
                        self.prepared_tables
                            .as_ref()
                            .map(|(_, tables, _)| tables.clone())
                    })
                    .unwrap_or_default(),
            );
            extra_tables = Some(found);
        }
        let catalog: &[TableEntry] = match (&extra_tables, &self.prepared_tables) {
            (Some(tables), _) => tables,
            (None, Some((cached_type, tables, _))) if *cached_type == database_type => tables,
            _ => &[],
        };
        let needed_lookups: Vec<(String, String)> = plan
            .needed_tables(catalog, Some(&database_type))
            .into_iter()
            .map(|entry| {
                (
                    entry.qualified_name(),
                    dbcrust_core::ident::table_reference(&database_type, entry),
                )
            })
            .collect();

        let mut columns: HashMap<String, Vec<ColumnCandidate>> = HashMap::new();
        for (qualified_name, lookup_name) in needed_lookups {
            let cols = self.get_columns(&lookup_name);
            if !cols.is_empty() {
                columns.insert(
                    qualified_name,
                    cols.into_iter()
                        .map(|name| ColumnCandidate::new(name, String::new()))
                        .collect(),
                );
            }
        }

        let candidates = if let Some(ref tables) = extra_tables {
            let schema = SchemaView {
                db_type: Some(&database_type),
                tables,
                columns: &columns,
            };
            suggest_prepared(&plan, &schema, None)
        } else if let Some((ref cached_type, ref tables, ref names)) = self.prepared_tables
            && *cached_type == database_type
        {
            let schema = SchemaView {
                db_type: Some(&database_type),
                tables,
                columns: &columns,
            };
            suggest_prepared(&plan, &schema, Some(names))
        } else {
            let schema = SchemaView {
                db_type: Some(&database_type),
                tables: &[],
                columns: &columns,
            };
            suggest_prepared(&plan, &schema, None)
        };

        // Reedline puts the cursor in the wrong place when a span goes past it,
        // so what follows the cursor stays; a quoted name is replaced whole,
        // or its closing quote would be there twice
        let end = if plan.quote.is_some() {
            plan.replace.end
        } else {
            plan.replace.end.min(sql_pos)
        };
        let span = Span {
            start: plan.replace.start + offset,
            end: end + offset,
        };
        let mut suggestions: Vec<Suggestion> = candidates
            .into_iter()
            .map(|candidate| Self::candidate_to_suggestion(candidate, span))
            .collect();

        // Offer `*` in an empty SELECT projection slot (`SELECT |` or `SELECT | FROM ...`).
        if plan.clause == Clause::Select
            && plan.context == Context::Columns
            && plan.prefix.is_empty()
            && plan.quote.is_none()
            && !suggestions.iter().any(|s| s.value == "*")
        {
            let star = Suggestion {
                value: "*".to_string(),
                description: Some("All columns".to_string()),
                span,
                append_whitespace: true,
                extra: None,
                style: Some(Style::new().fg(Color::Blue)),
                ..Default::default()
            };
            let insert_at = if plan.tables.is_empty() {
                0
            } else {
                suggestions
                    .iter()
                    .position(|s| s.style != Some(Style::new().fg(Color::Cyan)))
                    .unwrap_or(suggestions.len())
            };
            suggestions.insert(insert_at, star);
        }

        // When no catalog metadata is loaded (e.g. disconnected/empty test DB),
        // keep basic SQL keyword hints available in table positions.
        if plan.context == Context::Tables
            && suggestions.is_empty()
            && plan.prefix.is_empty()
            && plan.quote.is_none()
        {
            let fallbacks: &[&str] = match plan.clause {
                Clause::Update => &["SET"],
                Clause::From | Clause::Join => match database_type {
                    DatabaseType::PostgreSQL | DatabaseType::Redshift => &["LATERAL", "ONLY"],
                    _ => &["SELECT"],
                },
                _ => &[],
            };
            for keyword in fallbacks {
                suggestions.push(Suggestion {
                    value: (*keyword).to_string(),
                    description: Some("SQL Keyword".to_string()),
                    span,
                    append_whitespace: true,
                    extra: None,
                    style: Some(Style::new().fg(Color::Blue)),
                    ..Default::default()
                });
            }
        }

        debug!(
            "[SqlCompleter] Shared engine ({:?}/{:?}): {} suggestions",
            plan.context,
            plan.clause,
            suggestions.len()
        );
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

        self.complete_sql_query(line, pos, 0)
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
                        ("analytics.metrics", Some("analytics")),
                    ],
                    DatabaseType::SQLite => vec![
                        ("orders", Some("main")),
                        ("customers", Some("main")),
                        ("order_items", Some("main")),
                        ("sqlite_sequence", Some("main")),
                        ("events.2026", Some("main")),
                    ],
                    _ => vec![("orders", None), ("customers", None)],
                };
                Ok(tables
                    .into_iter()
                    .filter(|(_, s)| match schema {
                        Some(want) => s.is_some_and(|have| have.eq_ignore_ascii_case(want)),
                        // Only these drivers list every schema by default
                        None => {
                            matches!(
                                self.db_type,
                                DatabaseType::PostgreSQL
                                    | DatabaseType::Redshift
                                    | DatabaseType::SqlServer
                            ) || !matches!(s, Some("analytics"))
                        }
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
                    (_, "events.2026") => &["day"],
                    (_, "Orders") => &["Id", "Label"],
                    (Some("pg_catalog"), "pg_class") | (None, "pg_catalog.pg_class") => {
                        &["relname"]
                    }
                    (_, "scratch") => &["tmp_id"],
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

        fn values(db_type: DatabaseType, marked: &str) -> Vec<String> {
            let (line, pos) = at_caret(marked);
            completer_for(db_type)
                .complete(&line, pos)
                .into_iter()
                .map(|s| s.value)
                .collect()
        }

        /// MySQL and ClickHouse list the current database only: a table of
        /// another one, named in full, still offers its columns.
        #[tokio::test(flavor = "multi_thread")]
        async fn columns_of_a_table_outside_the_default_listing() {
            for db_type in [DatabaseType::MySQL, DatabaseType::ClickHouse] {
                for sql in [
                    "SELECT m.| FROM analytics.metrics AS m",
                    "SELECT | FROM analytics.metrics m JOIN orders o ON true",
                ] {
                    let found = values(db_type.clone(), sql);
                    for column in ["ts", "val"] {
                        assert!(
                            found.iter().any(|v| v == column),
                            "{db_type:?} {sql}: {found:?}"
                        );
                    }
                }
            }
        }

        /// A table that no listing shows is looked up by its name.
        #[tokio::test(flavor = "multi_thread")]
        async fn columns_of_an_unlisted_table() {
            for (db_type, sql, column) in [
                (
                    DatabaseType::PostgreSQL,
                    "SELECT c.| FROM pg_catalog.pg_class c",
                    "relname",
                ),
                (
                    DatabaseType::PostgreSQL,
                    "SELECT * FROM scratch WHERE |",
                    "tmp_id",
                ),
                (
                    DatabaseType::SQLite,
                    "SELECT s.| FROM scratch s JOIN orders o ON true",
                    "tmp_id",
                ),
                (DatabaseType::MySQL, "INSERT INTO scratch (|", "tmp_id"),
                // The current database, named, while its tables are listed bare
                (
                    DatabaseType::MySQL,
                    "SELECT o.| FROM shop.orders o",
                    "status",
                ),
            ] {
                let found = values(db_type, sql);
                assert!(found.iter().any(|v| v == column), "{sql}: {found:?}");
            }
            // A CTE is not a table of the database, a typo has no columns
            for sql in [
                "WITH scratch AS (SELECT 1) SELECT s.| FROM scratch s",
                "SELECT t.| FROM typo t",
            ] {
                let found = values(DatabaseType::PostgreSQL, sql);
                assert!(!found.iter().any(|v| v == "tmp_id"), "{sql}: {found:?}");
            }
        }

        /// The word is replaced up to the cursor, never past it.
        #[tokio::test(flavor = "multi_thread")]
        async fn spans_end_at_the_cursor() {
            let (line, pos) = at_caret("SELECT * FROM cust|om");
            let found = completer_for(DatabaseType::SQLite).complete(&line, pos);
            assert!(!found.is_empty());
            assert!(found.iter().all(|s| s.span.end == pos));
        }

        /// A dot in a SQLite table name is part of the name.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_dotted_sqlite_table_is_one_name() {
            let found = values(DatabaseType::SQLite, "SELECT * FROM ev|");
            assert!(found.iter().any(|v| v == "\"events.2026\""), "{found:?}");
            let found = values(DatabaseType::SQLite, "SELECT e.| FROM \"events.2026\" e");
            assert!(found.iter().any(|v| v == "day"), "{found:?}");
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
            // Post-unification snapshot of the CLI completion adapter over
            // `dbcrust_core::completion` across all 78 caret positions (6
            // engines: PostgreSQL, MySQL, SQLite, SQL Server, Redshift,
            // ClickHouse). Each entry records `(id, suggestion_count,
            // top_suggestions_up_to_8)`.
            //
            // Documented behaviour improvements over the legacy CLI engine:
            // - A01/A02/J48/J49/K51/M61/N65/O69/P75: CLI still offers `*` in
            //   empty SELECT projection slots (`SELECT |` and `SELECT | FROM …`)
            //   and `DISTINCT`, now alongside the shared engine's columns,
            //   aliases, dialect functions, and keywords.
            // - A03/D23/E29: Prefix matches (`status`) now rank ahead of
            //   substring matches (`customer_id`).
            // - A04/C19/C21/D24: Qualified `alias.|` now replaces only after
            //   the dot (offering `*` + bare column names) instead of rewriting
            //   `alias.col`, matching the desktop app.
            // - A05/K52: Ambiguous columns across joined/subquery tables (`id`)
            //   are now inserted qualified (`o.id`, `c.id`, `orders.id`).
            // - A06: `SELECT sales.events.|` now resolves `*`, `event_id`, `payload` (was 0).
            // - B09/B10/I45/P77: Table positions no longer mix stray keywords
            //   (`LATERAL`, `ORDER`) ahead of actual table names when tables are present.
            // - B13: `FROM orders, |` now offers tables instead of keywords.
            // - C15/C18/C20/E28/E30/E31/F32/F34/F35/H42: `JOIN |` offers tables,
            //   and `ON`/`GROUP BY`/`ORDER BY`/`HAVING`/`SET` put columns before keywords.
            // - G36/G37/G38: `INSERT INTO |` and `INSERT INTO orders (|` now
            //   complete tables and target columns (previously DML keywords only).
            // - H40/H41/I44: `UPDATE |` offers tables; `UPDATE orders |` and
            //   `DELETE |` offer clause keywords (`SET`, `FROM`, `JOIN`, …).
            // - J47/J50: CTEs (`active`, `recent`) now complete first after `FROM`.
            // - L54/L55/L56/L57/L58: Double-quoted, backtick-quoted, and SQL
            //   Server bracket-quoted tables, aliases, and schemas now complete
            //   cleanly (all five returned 0 previously).
            // - M59/M60/M62/M63/M64: Schema-qualified `schema.|` lists bare
            //   tables in that schema (`dbo.|` fixed from 0; Redshift/ClickHouse
            //   `analytics.|` no longer mis-quoted as a single identifier).
            // - N65/N66/N67: Multi-statement buffers scope to the statement
            //   under the caret; previous statements' tables no longer leak across `;`.
            // - P73: Keyword case now follows the typed prefix (`sel|` -> `select`).
            const EXPECTED: &[(&str, usize, &[&str])] = &[
                (
                    "A01_select_empty",
                    132,
                    &[
                        "*", "COUNT", "SUM", "AVG", "MIN", "MAX", "COALESCE", "NULLIF",
                    ],
                ),
                (
                    "A02_select_fwd_cols",
                    137,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "*",
                        "COUNT",
                        "SUM",
                    ],
                ),
                (
                    "A03_select_fwd_partial",
                    33,
                    &[
                        "status",
                        "string_agg",
                        "customer_id",
                        "offset",
                        "intersect",
                        "set",
                        "select",
                        "fetch first",
                    ],
                ),
                (
                    "A04_select_fwd_alias",
                    5,
                    &["*", "id", "customer_id", "status", "total"],
                ),
                (
                    "A05_select_fwd_join",
                    141,
                    &[
                        "o.id",
                        "customer_id",
                        "status",
                        "total",
                        "c.id",
                        "name",
                        "email",
                        "o",
                    ],
                ),
                (
                    "A06_select_schema_tbl_dot",
                    3,
                    &["*", "event_id", "payload"],
                ),
                (
                    "A07_select_func_arg",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "A08_select_comma_sqlite",
                    12,
                    &[
                        "name",
                        "natural join",
                        "union all",
                        "concat",
                        "julianday",
                        "group_concat",
                        "current_date",
                        "dense_rank",
                    ],
                ),
                (
                    "B09_from_empty",
                    6,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                    ],
                ),
                (
                    "B10_from_partial",
                    3,
                    &["orders", "\"Orders\"", "order_items"],
                ),
                (
                    "B11_from_after_table",
                    72,
                    &[
                        "JOIN",
                        "INNER JOIN",
                        "LEFT JOIN",
                        "LEFT OUTER JOIN",
                        "RIGHT JOIN",
                        "FULL JOIN",
                        "CROSS JOIN",
                        "NATURAL JOIN",
                    ],
                ),
                (
                    "B12_from_after_alias",
                    72,
                    &[
                        "JOIN",
                        "INNER JOIN",
                        "LEFT JOIN",
                        "LEFT OUTER JOIN",
                        "RIGHT JOIN",
                        "FULL JOIN",
                        "CROSS JOIN",
                        "NATURAL JOIN",
                    ],
                ),
                (
                    "B13_from_comma",
                    6,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                    ],
                ),
                (
                    "B14_from_mysql_backticks",
                    4,
                    &["orders", "customers", "order_items", "`order items`"],
                ),
                (
                    "C15_join_empty",
                    6,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                    ],
                ),
                ("C16_left_outer_join_partial", 1, &["customers"]),
                (
                    "C17_join_after_alias",
                    72,
                    &[
                        "JOIN",
                        "INNER JOIN",
                        "LEFT JOIN",
                        "LEFT OUTER JOIN",
                        "RIGHT JOIN",
                        "FULL JOIN",
                        "CROSS JOIN",
                        "NATURAL JOIN",
                    ],
                ),
                (
                    "C18_on_empty",
                    140,
                    &[
                        "o.id",
                        "customer_id",
                        "status",
                        "total",
                        "c.id",
                        "name",
                        "email",
                        "o",
                    ],
                ),
                ("C19_on_alias_dot", 4, &["*", "id", "name", "email"]),
                (
                    "C20_on_and",
                    140,
                    &[
                        "o.id",
                        "customer_id",
                        "status",
                        "total",
                        "c.id",
                        "name",
                        "email",
                        "o",
                    ],
                ),
                (
                    "C21_on_mysql_alias_dot",
                    5,
                    &["*", "id", "customer_id", "status", "total"],
                ),
                (
                    "D22_where_empty",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "D23_where_partial",
                    33,
                    &[
                        "status",
                        "string_agg",
                        "customer_id",
                        "offset",
                        "intersect",
                        "set",
                        "select",
                        "fetch first",
                    ],
                ),
                (
                    "D24_where_alias_dot",
                    5,
                    &["*", "id", "customer_id", "status", "total"],
                ),
                (
                    "D25_where_after_and",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                ("D26_where_mysql_op", 1, &["REGEXP"]),
                (
                    "D27_where_sqlite",
                    120,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "E28_group_by_empty",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "E29_group_by_partial",
                    33,
                    &[
                        "status",
                        "string_agg",
                        "customer_id",
                        "offset",
                        "intersect",
                        "set",
                        "select",
                        "fetch first",
                    ],
                ),
                (
                    "E30_having_empty",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "E31_group_by_clickhouse",
                    93,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "F32_order_by_empty",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "F33_order_by_partial",
                    5,
                    &[
                        "total",
                        "pg_total_relation_size",
                        "left outer join",
                        "to_timestamp",
                        "to_date",
                    ],
                ),
                (
                    "F34_order_by_dir",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "F35_order_by_sqlite",
                    120,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "G36_insert_into_table",
                    6,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                    ],
                ),
                (
                    "G37_insert_cols_open",
                    4,
                    &["id", "customer_id", "status", "total"],
                ),
                (
                    "G38_insert_cols_comma",
                    4,
                    &["id", "customer_id", "status", "total"],
                ),
                (
                    "G39_insert_values_mysql",
                    117,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "H40_update_table",
                    6,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                    ],
                ),
                (
                    "H41_update_after_table",
                    72,
                    &[
                        "JOIN",
                        "INNER JOIN",
                        "LEFT JOIN",
                        "LEFT OUTER JOIN",
                        "RIGHT JOIN",
                        "FULL JOIN",
                        "CROSS JOIN",
                        "NATURAL JOIN",
                    ],
                ),
                (
                    "H42_update_set_empty",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "H43_update_where",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "I44_delete_empty",
                    72,
                    &[
                        "JOIN",
                        "INNER JOIN",
                        "LEFT JOIN",
                        "LEFT OUTER JOIN",
                        "RIGHT JOIN",
                        "FULL JOIN",
                        "CROSS JOIN",
                        "NATURAL JOIN",
                    ],
                ),
                (
                    "I45_delete_from",
                    6,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                    ],
                ),
                (
                    "I46_delete_where",
                    136,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "COUNT",
                        "SUM",
                        "AVG",
                    ],
                ),
                (
                    "J47_cte_from",
                    7,
                    &[
                        "active",
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                    ],
                ),
                (
                    "J48_cte_select",
                    138,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "active",
                        "*",
                        "COUNT",
                    ],
                ),
                (
                    "J49_cte_body_select",
                    138,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "recent",
                        "*",
                        "COUNT",
                    ],
                ),
                ("J50_cte_sqlite_prefix", 1, &["recent"]),
                (
                    "K51_subquery_from",
                    138,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "sub",
                        "*",
                        "COUNT",
                    ],
                ),
                (
                    "K52_subquery_in",
                    141,
                    &[
                        "orders.id",
                        "customer_id",
                        "status",
                        "total",
                        "customers.id",
                        "name",
                        "email",
                        "orders",
                    ],
                ),
                ("K53_subquery_alias_dot", 0, &[]),
                (
                    "L54_quoted_pg_table",
                    3,
                    &["\"orders\"", "\"Orders\"", "\"order_items\""],
                ),
                (
                    "L55_quoted_mysql_backtick",
                    3,
                    &["`orders`", "`order_items`", "`order items`"],
                ),
                (
                    "L56_quoted_mssql_bracket",
                    3,
                    &["[orders]", "[order_items]", "[Order Items]"],
                ),
                (
                    "L57_quoted_pg_alias_dot",
                    5,
                    &["*", "id", "customer_id", "status", "total"],
                ),
                ("L58_quoted_pg_schema_dot", 1, &["events"]),
                ("M59_schema_pg_dot", 1, &["events"]),
                ("M60_schema_pg_partial", 1, &["events"]),
                (
                    "M61_schema_pg_select_cols",
                    135,
                    &[
                        "event_id", "payload", "events", "*", "COUNT", "SUM", "AVG", "MIN",
                    ],
                ),
                (
                    "M62_schema_mssql_dbo",
                    4,
                    &["orders", "customers", "order_items", "[Order Items]"],
                ),
                ("M63_schema_redshift", 1, &["metrics"]),
                ("M64_schema_clickhouse", 1, &["metrics"]),
                (
                    "N65_multi_stmt_isolation",
                    137,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "*",
                        "COUNT",
                        "SUM",
                    ],
                ),
                (
                    "N66_multi_stmt_start",
                    26,
                    &[
                        "SELECT",
                        "WITH",
                        "INSERT INTO",
                        "UPDATE",
                        "DELETE FROM",
                        "CREATE TABLE",
                        "CREATE INDEX",
                        "CREATE VIEW",
                    ],
                ),
                (
                    "N67_multi_stmt_from",
                    6,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                    ],
                ),
                (
                    "O68_leading_line_comment",
                    6,
                    &[
                        "orders",
                        "customers",
                        "order_items",
                        "\"Orders\"",
                        "sales.events",
                        "analytics.metrics",
                    ],
                ),
                (
                    "O69_inline_block_comment",
                    137,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "*",
                        "COUNT",
                        "SUM",
                    ],
                ),
                ("O70_inside_line_comment", 0, &[]),
                ("O71_inside_block_comment", 0, &[]),
                ("O72_inside_string_literal", 0, &[]),
                ("P73_incomplete_stmt_start", 1, &["select"]),
                ("P74_inside_number", 0, &[]),
                (
                    "P75_mssql_top",
                    94,
                    &[
                        "id",
                        "customer_id",
                        "status",
                        "total",
                        "orders",
                        "*",
                        "COUNT",
                        "SUM",
                    ],
                ),
                (
                    "P76_redshift_ilike",
                    12,
                    &[
                        "ILIKE",
                        "UNION ALL",
                        "CEIL",
                        "NTILE",
                        "JSONB_BUILD_OBJECT",
                        "JSON_BUILD_OBJECT",
                        "FIRST_VALUE",
                        "IS NULL",
                    ],
                ),
                ("P77_clickhouse_from_partial", 2, &["orders", "order_items"]),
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
        async fn drop_table_completes_tables_via_shared_engine() {
            let mut completer = completer_for(DatabaseType::PostgreSQL);
            let suggestions = completer.complete("DROP TABLE ord", 14);
            let vals: Vec<&str> = suggestions.iter().map(|s| s.value.as_str()).collect();
            assert_eq!(vals, vec!["orders", "\"Orders\"", "order_items"]);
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
