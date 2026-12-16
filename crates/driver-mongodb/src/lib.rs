//! MongoDB implementation of the database abstraction layer
use async_trait::async_trait;
use bson::{Bson, Document, doc};
use dbcrust_core::complex_display::{
    ArrayDisplayAdapter, ComplexDataDisplay, ComplexDataType, ComplexDisplayConfig,
    ComplexTypeDetector, GenericComplexTypeDetector,
};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, DatabaseType, DatabaseTypeExt, DisplayRows,
    MetadataProvider, ServerInfo, StructuredQueryResult,
};
use dbcrust_core::geojson_display::GeoJsonDisplayAdapter;
use dbcrust_core::json_display::JsonDisplayAdapter;
use dbcrust_core::model::{ColumnInfo, IndexInfo, TableDetails};
use dbcrust_core::mongodb_command::{self, MongoCommand};
use dbcrust_core::mongodb_sql;
use dbcrust_core::options::is_dbcrust_internal_connection_option;
use dbcrust_core::password_sanitizer::{redact_error, redact_url};
use futures_util::stream::TryStreamExt;
use mongodb::{Client, Database as MongoDatabase, options::ClientOptions};
use tracing::debug;

mod find;
use find::FindPlan;

#[derive(Default)]
struct MongoFieldStats {
    data_types: std::collections::BTreeSet<String>,
    present_in_documents: usize,
}

/// MongoDB metadata provider implementation
pub struct MongoDBMetadataProvider {
    database: MongoDatabase,
}

impl MongoDBMetadataProvider {
    pub fn new(database: MongoDatabase) -> Self {
        Self { database }
    }

    async fn sample_documents(&self, collection: &str) -> Result<Vec<Document>, DatabaseError> {
        // Server-side limit: without it the driver's first batch ships far
        // more documents than the sample needs, plus a killCursors round trip.
        let cursor = self
            .database
            .collection::<Document>(collection)
            .find(Document::new())
            .limit(10)
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to sample documents: {e}")))?;
        cursor
            .try_collect()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed while sampling documents: {e}")))
    }

    fn bson_type_name(value: &Bson) -> &'static str {
        match value {
            Bson::Double(_) => "double",
            Bson::String(_) => "string",
            Bson::Array(_) => "array",
            Bson::Document(_) => "document",
            Bson::Boolean(_) => "boolean",
            Bson::Null => "null",
            Bson::RegularExpression(_) => "regex",
            Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_) => "javascript",
            Bson::Int32(_) => "int32",
            Bson::Int64(_) => "int64",
            Bson::Timestamp(_) => "timestamp",
            Bson::Binary(_) => "binary",
            Bson::ObjectId(_) => "objectId",
            Bson::DateTime(_) => "date",
            Bson::Symbol(_) => "symbol",
            Bson::Decimal128(_) => "decimal128",
            Bson::Undefined => "undefined",
            Bson::MaxKey => "maxKey",
            Bson::MinKey => "minKey",
            Bson::DbPointer(_) => "dbPointer",
        }
    }

    fn collect_document_fields(
        document: &Document,
        prefix: &str,
        fields: &mut Vec<(String, String)>,
    ) {
        for (name, value) in document {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            fields.push((path.clone(), Self::bson_type_name(value).to_string()));
            if let Bson::Document(nested) = value {
                Self::collect_document_fields(nested, &path, fields);
            }
        }
    }

    fn infer_columns(documents: &[Document]) -> Vec<ColumnInfo> {
        let mut stats = std::collections::BTreeMap::<String, MongoFieldStats>::new();
        for document in documents {
            let mut document_fields = Vec::new();
            Self::collect_document_fields(document, "", &mut document_fields);
            for (name, data_type) in document_fields {
                let field = stats.entry(name).or_default();
                field.data_types.insert(data_type);
                field.present_in_documents += 1;
            }
        }

        stats
            .into_iter()
            .map(|(name, field)| {
                let nullable = field.present_in_documents < documents.len()
                    || field.data_types.contains("null");
                ColumnInfo {
                    name,
                    data_type: field.data_types.into_iter().collect::<Vec<_>>().join(" | "),
                    collation: String::new(),
                    nullable,
                    default_value: None,
                    enum_values: None,
                }
            })
            .collect()
    }
}

#[async_trait]
impl MetadataProvider for MongoDBMetadataProvider {
    async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
        // MongoDB doesn't have schemas, return empty list
        Ok(Vec::new())
    }

    async fn get_tables(&self, _schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        // For MongoDB, collections are like tables
        let collections =
            self.database.list_collection_names().await.map_err(|e| {
                DatabaseError::QueryError(format!("Failed to list collections: {e}"))
            })?;

        Ok(collections)
    }

    async fn get_columns(
        &self,
        table: &str,
        _schema: Option<&str>,
    ) -> Result<Vec<String>, DatabaseError> {
        // Infer the union of fields across a bounded sample rather than only
        // looking at the first document. MongoDB documents in one collection
        // commonly have optional and nested fields.
        let sample_documents = self.sample_documents(table).await?;
        Ok(Self::infer_columns(&sample_documents)
            .into_iter()
            .map(|column| column.name)
            .collect())
    }

    async fn get_functions(&self, _schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        // MongoDB doesn't have stored functions like SQL databases
        Ok(Vec::new())
    }

    async fn get_table_details(
        &self,
        collection: &str,
        _schema: Option<&str>,
    ) -> Result<TableDetails, DatabaseError> {
        let sample_documents = self.sample_documents(collection).await?;
        let columns = Self::infer_columns(&sample_documents);
        let collection_handle = self.database.collection::<Document>(collection);

        // The legacy system.indexes collection was removed in MongoDB 3.0;
        // listIndexes is the source. A failure is an error, not an empty list:
        // "no indexes" and "could not read the indexes" must not look alike.
        let indexes = read_indexes(&collection_handle).await.map_err(|e| {
            DatabaseError::MetadataError(format!(
                "Failed to list indexes of '{collection}': {}",
                redact_error(&e)
            ))
        })?;

        Ok(TableDetails {
            name: collection.to_string(),
            schema: "".to_string(), // MongoDB doesn't have schemas
            columns,
            indexes,
            full_name: collection.to_string(),
            check_constraints: Vec::new(), // MongoDB doesn't have traditional constraints
            foreign_keys: Vec::new(),
            referenced_by: Vec::new(),
            nested_field_details: std::collections::HashMap::new(),
        })
    }

    fn supports_explain(&self) -> bool {
        // Not through DBCrust: it has no server-side plan to show
        false
    }

    fn default_schema(&self) -> Option<String> {
        None // MongoDB doesn't have schemas
    }
}

/// MongoDB client implementation
pub struct MongoDBClient {
    client: Client,
    database: MongoDatabase,
    connection_info: ConnectionInfo,
    current_database: String,
    metadata_provider: MongoDBMetadataProvider,
}

impl MongoDBClient {
    /// The driver connection string, password included. Only ever hand this
    /// to the driver; log [`redact_url`] of it.
    fn build_connection_string(connection_info: &ConnectionInfo) -> String {
        let mut connection_string = "mongodb://".to_string();

        // Add authentication if provided
        if let (Some(username), Some(password)) =
            (&connection_info.username, &connection_info.password)
        {
            connection_string.push_str(&format!("{username}:{password}@"));
        }

        // Add host and port with *.localhost resolution
        let (connection_host, original_host) = if let Some(host) = &connection_info.host {
            // Resolve *.localhost to 127.0.0.1 for connection, but preserve original
            if host == "localhost" || host.ends_with(".localhost") {
                ("127.0.0.1", Some(host.clone()))
            } else {
                (host.as_str(), None)
            }
        } else {
            ("localhost", None)
        };
        connection_string.push_str(connection_host);

        if let Some(port) = connection_info.port {
            connection_string.push_str(&format!(":{port}"));
        } else if let Some(default_port) = connection_info.database_type.default_port() {
            connection_string.push_str(&format!(":{default_port}"));
        }

        // Add database if specified
        if let Some(database) = &connection_info.database {
            connection_string.push_str(&format!("/{database}"));
        }

        // Add query parameters and preserve original hostname if resolved
        let mut params = Vec::new();

        // If we resolved a *.localhost domain, preserve the original hostname
        // as a connection option (but exclude plain "localhost")
        if let Some(ref original) = original_host {
            if original != "localhost" {
                use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
                let encoded_host = utf8_percent_encode(original, NON_ALPHANUMERIC);
                params.push(format!("originalHost={encoded_host}"));
            }
        }

        // Add user-provided options
        for (k, v) in &connection_info.options {
            if is_dbcrust_internal_connection_option(k) {
                continue;
            }
            params.push(format!("{k}={v}"));
        }

        if !params.is_empty() {
            connection_string.push('?');
            connection_string.push_str(&params.join("&"));
        }

        connection_string
    }

    pub async fn new(connection_info: ConnectionInfo) -> Result<Self, DatabaseError> {
        debug!("[MongoDBClient::new] Creating MongoDB client");

        // Build MongoDB connection string (holds the password: never log it)
        let connection_string = Self::build_connection_string(&connection_info);

        debug!(
            "[MongoDBClient::new] Connection string: {}",
            redact_url(&connection_string)
        );

        // Parse connection string into ClientOptions
        let client_options = ClientOptions::parse(&connection_string)
            .await
            .map_err(|e| {
                DatabaseError::ConnectionError(format!(
                    "Failed to parse MongoDB connection string: {}",
                    redact_error(&e)
                ))
            })?;

        // Create client
        let client = Client::with_options(client_options).map_err(|e| {
            DatabaseError::ConnectionError(format!("Failed to create MongoDB client: {e}"))
        })?;

        // Get database name
        let database_name = connection_info
            .database
            .clone()
            .unwrap_or_else(|| "test".to_string());

        let database = client.database(&database_name);

        // Test connection
        database
            .run_command(doc! { "ping": 1 })
            .await
            .map_err(|e| {
                DatabaseError::ConnectionError(format!("Failed to connect to MongoDB: {e}"))
            })?;

        let metadata_provider = MongoDBMetadataProvider::new(database.clone());

        Ok(Self {
            client,
            database,
            connection_info,
            current_database: database_name,
            metadata_provider,
        })
    }

    /// List all collections in the current database
    pub async fn list_collections(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[MongoDBClient::list_collections] Listing collections");

        let collections =
            self.database.list_collection_names().await.map_err(|e| {
                DatabaseError::QueryError(format!("Failed to list collections: {e}"))
            })?;

        let mut results = Vec::new();
        results.push(vec!["Collection".to_string()]);

        for collection in collections {
            results.push(vec![collection]);
        }

        Ok(results)
    }

    /// Execute a MongoDB find with a JSON filter, projection and limit
    /// (none by default). A limit of zero or less is rejected: MongoDB reads
    /// `limit(0)` as "no limit".
    pub async fn mongo_find(
        &self,
        collection: &str,
        filter: Option<&str>,
        projection: Option<&str>,
        limit: Option<i64>,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        debug!(
            "[MongoDBClient::mongo_find] Executing find on collection: {}",
            collection
        );
        let plan = FindPlan::from_json(filter, projection, limit)?;
        self.execute_find(collection, plan, &mut CellNotes::default())
            .await
    }

    /// Run one find with one set of options and build the table from the
    /// documents it returned.
    async fn execute_find(
        &self,
        collection_name: &str,
        plan: FindPlan,
        notes: &mut CellNotes,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        let collection = self.database.collection::<Document>(collection_name);
        let mut cursor = collection
            .find(plan.filter.clone())
            .with_options(plan.options())
            .await
            .map_err(|e| operation_error("Failed to execute find", e))?;

        let mut documents = Vec::new();
        while let Some(document) = cursor
            .try_next()
            .await
            .map_err(|e| operation_error("Cursor error", e))?
        {
            documents.push(document);
            if plan
                .limit
                .is_some_and(|limit| documents.len() as i64 >= limit)
            {
                break;
            }
        }

        let result = plan.table_with_notes(&documents, notes);
        debug!(
            "[MongoDBClient::execute_find] {} columns, {} rows",
            result.columns.len(),
            result.rows.len()
        );
        Ok(result)
    }

    /// Execute MongoDB aggregation pipeline
    pub async fn mongo_aggregate(
        &self,
        collection: &str,
        pipeline: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        self.mongo_aggregate_with_notes(collection, pipeline, &mut CellNotes::default())
            .await
    }

    /// [`MongoDBClient::mongo_aggregate`] that notes each document's compact
    /// Extended JSON as the machine text of its (pretty-printed) cell.
    async fn mongo_aggregate_with_notes(
        &self,
        collection: &str,
        pipeline: &str,
        notes: &mut CellNotes,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!(
            "[MongoDBClient::mongo_aggregate] Executing aggregation on collection: {}",
            collection
        );

        let collection_handle = self.database.collection::<Document>(collection);

        // Parse pipeline JSON
        let pipeline_docs: Vec<Document> = serde_json::from_str(pipeline)
            .map_err(|e| DatabaseError::QueryError(format!("Invalid pipeline JSON: {e}")))?;

        let mut aggregate = collection_handle.aggregate(pipeline_docs);
        if let Some(limit) = server_time_limit() {
            aggregate = aggregate.max_time(limit);
        }
        let mut cursor = aggregate
            .await
            .map_err(|e| operation_error("Failed to execute aggregation", e))?;

        let mut results = Vec::new();
        results.push(vec!["result".to_string()]);

        while let Some(doc) = cursor
            .try_next()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Cursor error: {e}")))?
        {
            let (doc_json, machine) = aggregate_texts(doc);
            if machine != doc_json {
                notes.machine.push((results.len() - 1, 0, machine));
            }
            results.push(vec![doc_json]);
        }

        debug!(
            "[MongoDBClient::mongo_aggregate] Aggregation completed with {} rows",
            results.len() - 1
        );
        Ok(results)
    }

    /// Get MongoDB database statistics
    pub async fn mongo_stats(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[MongoDBClient::mongo_stats] Getting database statistics");

        let stats = self
            .database
            .run_command(doc! { "dbStats": 1 })
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to get database stats: {e}")))?;

        let mut results = Vec::new();
        results.push(vec!["Property".to_string(), "Value".to_string()]);

        // Add key statistics
        if let Ok(db_name) = stats.get_str("db") {
            results.push(vec!["Database".to_string(), db_name.to_string()]);
        }
        if let Ok(collections) = stats.get_i32("collections") {
            results.push(vec!["Collections".to_string(), collections.to_string()]);
        }
        if let Ok(objects) = stats.get_i64("objects") {
            results.push(vec!["Documents".to_string(), objects.to_string()]);
        }
        if let Ok(data_size) = stats.get_f64("dataSize") {
            results.push(vec![
                "Data Size".to_string(),
                format!("{:.2} MB", data_size / (1024.0 * 1024.0)),
            ]);
        }
        if let Ok(storage_size) = stats.get_f64("storageSize") {
            results.push(vec![
                "Storage Size".to_string(),
                format!("{:.2} MB", storage_size / (1024.0 * 1024.0)),
            ]);
        }
        if let Ok(indexes) = stats.get_i32("indexes") {
            results.push(vec!["Indexes".to_string(), indexes.to_string()]);
        }

        Ok(results)
    }
}

impl MongoDBClient {
    /// Execute a MongoDB shell command. The grammar is
    /// `dbcrust_core::mongodb_command`; anything it does not accept is an
    /// error, never a different query.
    async fn execute_mongodb_command(
        &self,
        command: &str,
        notes: &mut CellNotes,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        debug!(
            "[MongoDBClient::execute_mongodb_command] Executing command: {}",
            command
        );

        match mongodb_command::parse(command)
            .map_err(|e| DatabaseError::QueryError(format!("Unsupported MongoDB command: {e}")))?
        {
            MongoCommand::Stats => Ok(StructuredQueryResult::from_display_rows(
                self.mongo_stats().await?,
            )),
            MongoCommand::Collection(collection) => {
                self.execute_find(collection, FindPlan::everything(), notes)
                    .await
            }
            MongoCommand::Find(find) => {
                self.execute_find(find.collection, FindPlan::from_find(&find)?, notes)
                    .await
            }
            MongoCommand::Aggregate(aggregate) => Ok(StructuredQueryResult::from_display_rows(
                self.mongo_aggregate_with_notes(aggregate.collection, aggregate.pipeline, notes)
                    .await?,
            )),
        }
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

    /// Drop a MongoDB database
    async fn drop_database(&self, database_name: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!(
            "[MongoDBClient::drop_database] Dropping database: {}",
            database_name
        );

        let target_db = self.client.database(database_name);
        let mut cmd = Document::new();
        cmd.insert("dropDatabase", 1);

        match target_db.run_command(cmd).await {
            Ok(_) => Ok(vec![
                vec!["Result".to_string()],
                vec![format!("Database '{}' dropped successfully", database_name)],
            ]),
            Err(e) => Err(DatabaseError::QueryError(format!(
                "Failed to drop database '{database_name}': {e}"
            ))),
        }
    }

    /// Create a MongoDB database (implicit creation by switching and creating a collection)
    async fn create_database(
        &self,
        database_name: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!(
            "[MongoDBClient::create_database] Creating database: {}",
            database_name
        );

        let target_db = self.client.database(database_name);

        // MongoDB creates databases implicitly when you first create a collection
        // We'll create a temporary collection and then drop it to initialize the database
        let temp_collection = target_db.collection::<Document>("_temp_init");
        let temp_doc = doc! { "_id": "temp", "created": "init" };

        match temp_collection.insert_one(temp_doc).await {
            Ok(_) => {
                // Remove the temporary document
                let filter = doc! { "_id": "temp" };
                let _ = temp_collection.delete_one(filter).await;

                Ok(vec![
                    vec!["Result".to_string()],
                    vec![format!("Database '{}' created successfully", database_name)],
                ])
            }
            Err(e) => Err(DatabaseError::QueryError(format!(
                "Failed to create database '{database_name}': {e}"
            ))),
        }
    }

    /// Create a MongoDB collection
    async fn create_collection(
        &self,
        collection_name: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!(
            "[MongoDBClient::create_collection] Creating collection: {}",
            collection_name
        );

        let mut cmd = Document::new();
        cmd.insert("create", collection_name);

        match self.database.run_command(cmd).await {
            Ok(_) => Ok(vec![
                vec!["Result".to_string()],
                vec![format!(
                    "Collection '{}' created successfully",
                    collection_name
                )],
            ]),
            Err(e) => Err(DatabaseError::QueryError(format!(
                "Failed to create collection '{collection_name}': {e}"
            ))),
        }
    }

    /// Drop a MongoDB collection
    async fn drop_collection(
        &self,
        collection_name: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!(
            "[MongoDBClient::drop_collection] Dropping collection: {}",
            collection_name
        );

        let collection = self.database.collection::<Document>(collection_name);

        match collection.drop().await {
            Ok(_) => Ok(vec![
                vec!["Result".to_string()],
                vec![format!(
                    "Collection '{}' dropped successfully",
                    collection_name
                )],
            ]),
            Err(e) => Err(DatabaseError::QueryError(format!(
                "Failed to drop collection '{collection_name}': {e}"
            ))),
        }
    }

    /// Handle `DROP DATABASE [IF EXISTS] name`.
    async fn handle_drop_database_sql(
        &self,
        query: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[handle_drop_database_sql] Parsing query");
        let target = parse_ddl("DROP DATABASE", "IF EXISTS", query)?;
        self.drop_database(&target.name).await
    }

    /// Handle `CREATE DATABASE [IF NOT EXISTS] name`.
    async fn handle_create_database_sql(
        &self,
        query: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[handle_create_database_sql] Parsing query");
        let target = parse_ddl("CREATE DATABASE", "IF NOT EXISTS", query)?;
        self.create_database(&target.name).await
    }

    /// Handle `CREATE COLLECTION [IF NOT EXISTS] name`.
    async fn handle_create_collection_sql(
        &self,
        query: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[handle_create_collection_sql] Parsing query");
        let target = parse_ddl("CREATE COLLECTION", "IF NOT EXISTS", query)?;
        if self.collection_exists(&target.name).await? {
            return if target.conditional {
                Ok(vec![
                    vec!["Result".to_string()],
                    vec![format!("Collection '{}' already exists", target.name)],
                ])
            } else {
                Err(DatabaseError::QueryError(format!(
                    "Collection '{}' already exists in database '{}' \
                     (CREATE COLLECTION IF NOT EXISTS ignores an existing one)",
                    target.name, self.current_database
                )))
            };
        }
        self.create_collection(&target.name).await
    }

    /// Handle `DROP COLLECTION [IF EXISTS] name`.
    async fn handle_drop_collection_sql(
        &self,
        query: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[handle_drop_collection_sql] Parsing query");
        let target = parse_ddl("DROP COLLECTION", "IF EXISTS", query)?;
        if !self.collection_exists(&target.name).await? {
            return if target.conditional {
                Ok(vec![
                    vec!["Result".to_string()],
                    vec![format!(
                        "Collection '{}' does not exist, nothing dropped",
                        target.name
                    )],
                ])
            } else {
                Err(DatabaseError::QueryError(format!(
                    "Collection '{}' does not exist in database '{}' \
                     (DROP COLLECTION IF EXISTS ignores a missing collection)",
                    target.name, self.current_database
                )))
            };
        }
        self.drop_collection(&target.name).await
    }

    /// Index changes are the one write this client makes outside the DDL
    /// statements, which the read-only guard keeps out: refuse them here too.
    fn refuse_when_read_only(&self, what: &str) -> Result<(), DatabaseError> {
        if dbcrust_core::database::connection_read_only(&self.connection_info.options) {
            return Err(DatabaseError::QueryError(format!(
                "read-only mode: cannot {what}"
            )));
        }
        Ok(())
    }

    async fn collection_exists(&self, name: &str) -> Result<bool, DatabaseError> {
        Ok(self
            .database
            .list_collection_names()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to list collections: {e}")))?
            .iter()
            .any(|existing| existing == name))
    }

    /// The collection a query reads, or `None` when it names none
    /// (`dbStats`). Errors are exactly the ones execution would give.
    fn query_collection(query: &str) -> Result<Option<String>, DatabaseError> {
        let query = query.trim();
        if mongodb_command::is_shell_input(query) {
            let command = mongodb_command::parse(query).map_err(|e| {
                DatabaseError::QueryError(format!("Unsupported MongoDB command: {e}"))
            })?;
            return Ok(match command {
                MongoCommand::Stats => None,
                MongoCommand::Collection(collection) => Some(collection.to_string()),
                MongoCommand::Find(find) => Some(find.collection.to_string()),
                MongoCommand::Aggregate(aggregate) => Some(aggregate.collection.to_string()),
            });
        }
        if query.to_uppercase().starts_with("SELECT") {
            return Ok(Some(translate_select(query)?.collection));
        }
        let name = query.trim_end_matches(';').trim_end();
        reject_call_like(name)?;
        Ok(Some(name.to_string()))
    }

    /// Run a SQL `SELECT` as one `find`. The subset is
    /// `dbcrust_core::mongodb_sql`; anything outside it is an error before
    /// any request is made.
    async fn execute_sql_select(
        &self,
        query: &str,
        notes: &mut CellNotes,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        debug!(
            "[MongoDBClient::execute_sql_select] Translating SQL query: {}",
            query
        );
        let select = translate_select(query)?;
        let plan = FindPlan::from_select(&select)?;
        if select.count {
            // One count of the filter's matches (no default limit applies)
            let total = self
                .database
                .collection::<Document>(&select.collection)
                .count_documents(plan.filter.clone())
                .await
                .map_err(|e| {
                    DatabaseError::QueryError(format!(
                        "Failed to count documents in '{}': {}",
                        select.collection,
                        redact_error(&e)
                    ))
                })?;
            return Ok(StructuredQueryResult {
                columns: vec!["count".to_string()],
                rows: vec![vec![Some(total.to_string())]],
            });
        }
        if select.limit == Some(0) {
            // MongoDB reads limit(0) as "no limit", so LIMIT 0 is answered here
            return Ok(plan.table(&[]));
        }
        self.execute_find(&select.collection, plan, notes).await
    }

    /// Run one statement. `notes` collects what json/jsonl/csv and Python
    /// need beyond the display text of the cells.
    async fn run_query(
        &self,
        query: &str,
        notes: &mut CellNotes,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        debug!("[MongoDBClient::execute_query] Executing query: {}", query);

        if query.trim().is_empty() {
            return Ok(StructuredQueryResult::from_display_rows(vec![vec![
                "No query provided".to_string(),
            ]]));
        }

        let query = query.trim();
        let query_upper = query.to_uppercase();

        // Handle MongoDB shell syntax
        if mongodb_command::is_shell_input(query) {
            return self.execute_mongodb_command(query, notes).await;
        }

        // Handle database management SQL commands
        if query_upper.starts_with("DROP DATABASE") {
            return Ok(StructuredQueryResult::from_display_rows(
                self.handle_drop_database_sql(query).await?,
            ));
        }

        if query_upper.starts_with("CREATE DATABASE") {
            return Ok(StructuredQueryResult::from_display_rows(
                self.handle_create_database_sql(query).await?,
            ));
        }

        if query_upper.starts_with("CREATE COLLECTION") {
            return Ok(StructuredQueryResult::from_display_rows(
                self.handle_create_collection_sql(query).await?,
            ));
        }

        if query_upper.starts_with("DROP COLLECTION") {
            return Ok(StructuredQueryResult::from_display_rows(
                self.handle_drop_collection_sql(query).await?,
            ));
        }

        // Handle SQL-like queries for MongoDB collections
        if query_upper.starts_with("SELECT") {
            return self.execute_sql_select(query, notes).await;
        }

        // A bare collection name (for backward compatibility). Anything that
        // looks like a call, a document or a sentence is a mistyped command,
        // not a name, and a name that is not a collection says so.
        let name = query.trim_end_matches(';').trim_end();
        reject_call_like(name)?;
        if !self.collection_exists(name).await? {
            return Err(DatabaseError::QueryError(format!(
                "Collection '{name}' does not exist in database '{}' \
                 (list them with \\collections)",
                self.current_database
            )));
        }
        self.execute_find(name, FindPlan::everything(), notes).await
    }
}

#[async_trait]
impl DatabaseClient for MongoDBClient {
    async fn execute_query_structured(
        &self,
        query: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        self.run_query(query, &mut CellNotes::default()).await
    }

    async fn execute_query_display(&self, query: &str) -> Result<DisplayRows, DatabaseError> {
        let mut notes = CellNotes::default();
        let result = self.run_query(query, &mut notes).await?;
        Ok(notes.apply(result.into_display(self.null_display())))
    }

    async fn test_query(&self, query: &str) -> Result<(), DatabaseError> {
        debug!("[MongoDBClient::test_query] Testing query: {}", query);

        // Parse the way execution does, then check the collection exists
        // (nothing is executed).
        let Some(collection_name) = Self::query_collection(query)? else {
            return Ok(());
        };

        let collections =
            self.database.list_collection_names().await.map_err(|e| {
                DatabaseError::QueryError(format!("Failed to list collections: {e}"))
            })?;

        if collections.contains(&collection_name) {
            Ok(())
        } else {
            Err(DatabaseError::QueryError(format!(
                "Collection '{collection_name}' does not exist"
            )))
        }
    }

    /// There is no plan to show. This used to run an unrelated empty `find`
    /// and print a made-up "Collection Scan" for every query; use `explain()`
    /// in `mongosh` for a real plan.
    async fn explain_query(&self, _query: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        Err(explain_unsupported())
    }

    async fn explain_query_raw(&self, _query: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        Err(explain_unsupported())
    }

    async fn create_field_index(
        &self,
        collection: &str,
        field: &str,
        kind: Option<&str>,
    ) -> Result<String, DatabaseError> {
        self.refuse_when_read_only("create indexes")?;
        let direction = match kind {
            None | Some("asc") => Bson::Int32(1),
            Some("desc") => Bson::Int32(-1),
            Some("text") => Bson::String("text".to_string()),
            Some("hash") | Some("hashed") => Bson::String("hashed".to_string()),
            Some(other) => {
                return Err(DatabaseError::QueryError(format!(
                    "Unknown index type '{other}': use desc, text or hash (or none for ascending)"
                )));
            }
        };
        if field.is_empty()
            || field.contains('\0')
            || field
                .split('.')
                .any(|part| part.is_empty() || part.starts_with('$'))
        {
            return Err(DatabaseError::QueryError(format!(
                "'{field}' is not a field path"
            )));
        }
        // createIndexes would create a missing collection: a typo must not
        if !self.collection_exists(collection).await? {
            return Err(DatabaseError::QueryError(format!(
                "Collection '{collection}' does not exist in database '{}'",
                self.current_database
            )));
        }
        let model = mongodb::IndexModel::builder()
            .keys(doc! { field: direction })
            .build();
        let created = self
            .database
            .collection::<Document>(collection)
            .create_index(model)
            .await
            .map_err(|e| {
                DatabaseError::QueryError(format!(
                    "Failed to create the index on '{collection}.{field}': {}",
                    redact_error(&e)
                ))
            })?;
        Ok(created.index_name)
    }

    async fn drop_index(&self, collection: &str, index: &str) -> Result<(), DatabaseError> {
        self.refuse_when_read_only("drop indexes")?;
        if index == "_id_" {
            return Err(DatabaseError::QueryError(
                "The _id_ index cannot be dropped".to_string(),
            ));
        }
        if index.is_empty() || index == "*" {
            return Err(DatabaseError::QueryError(
                "Name the index to drop (dropping every index is not supported)".to_string(),
            ));
        }
        let handle = self.database.collection::<Document>(collection);
        let existing = read_indexes(&handle).await.map_err(|e| {
            DatabaseError::QueryError(format!(
                "Failed to list the indexes of '{collection}': {}",
                redact_error(&e)
            ))
        })?;
        if !existing.iter().any(|candidate| candidate.name == index) {
            return Err(DatabaseError::QueryError(format!(
                "'{collection}' has no index named '{index}' (list them with \\dmi)"
            )));
        }
        handle.drop_index(index).await.map_err(|e| {
            DatabaseError::QueryError(format!(
                "Failed to drop the index '{index}' of '{collection}': {}",
                redact_error(&e)
            ))
        })
    }

    async fn list_databases(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[MongoDBClient::list_databases] Listing databases");

        let admin_db = self.client.database("admin");
        let mut cmd = Document::new();
        cmd.insert("listDatabases", 1);
        let databases = admin_db
            .run_command(cmd)
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to list databases: {e}")))?;

        let mut results = Vec::new();
        results.push(vec!["Name".to_string(), "Size".to_string()]);

        if let Ok(databases_array) = databases.get_array("databases") {
            for db_doc in databases_array {
                if let Some(db_obj) = db_doc.as_document() {
                    let name = db_obj.get_str("name").unwrap_or("N/A").to_string();
                    let size = db_obj.get_f64("sizeOnDisk").unwrap_or(0.0);
                    results.push(vec![name, format!("{:.2} MB", size / (1024.0 * 1024.0))]);
                }
            }
        }

        Ok(results)
    }

    async fn connect_to_database(&mut self, database: &str) -> Result<(), DatabaseError> {
        debug!(
            "[MongoDBClient::connect_to_database] Switching to database: {}",
            database
        );

        self.database = self.client.database(database);
        self.current_database = database.to_string();
        self.metadata_provider = MongoDBMetadataProvider::new(self.database.clone());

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
        // Test connection with a simple ping
        self.database.run_command(doc! { "ping": 1 }).await.is_ok()
    }

    async fn close(&mut self) -> Result<(), DatabaseError> {
        debug!("[MongoDBClient::close] Closing MongoDB connection");
        // MongoDB client doesn't have an explicit close method
        // The connection will be closed when the client is dropped
        Ok(())
    }

    async fn get_server_info(&self) -> Result<ServerInfo, DatabaseError> {
        debug!("[MongoDBClient::get_server_info] Getting server info");

        let admin_db = self.client.database("admin");
        let server_info = admin_db
            .run_command(doc! { "buildInfo": 1 })
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to get server info: {e}")))?;

        let version = server_info.get_str("version").unwrap_or("unknown");
        let mut additional_info = std::collections::HashMap::new();

        if let Ok(modules) = server_info.get_array("modules") {
            additional_info.insert("modules".to_string(), format!("{modules:?}"));
        }

        Ok(ServerInfo {
            server_type: "MongoDB".to_string(),
            server_version: version.to_string(),
            version_major: None, // Would need to parse version string
            version_minor: None,
            version_patch: None,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            supports_transactions: true, // MongoDB supports transactions
            supports_roles: true,        // MongoDB supports role-based auth
            additional_info,
        })
    }
}

/// A BSON value as a cell: what tables show, and what `-o json|jsonl|csv` and
/// Python hold when that differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BsonCell {
    /// What tables show, with the complex-type formatting the other engines
    /// get. `None` is an explicit BSON `Null` (SQL NULL); a field missing from
    /// the document is `Some("")`, so NULL and absent stay distinguishable.
    pub display: Option<String>,
    /// The complete undecorated text of an array or a document: compact JSON
    /// (an ObjectId, date or Decimal128 inside is MongoDB Extended JSON,
    /// `{"$oid":…}`), whatever the display settings. `None` when the display
    /// text is already the value.
    pub machine: Option<String>,
    /// The field is not in the document: json/jsonl/Python read it as null
    /// (tables keep showing nothing).
    pub missing: bool,
}

/// What a result's cells need besides their display text.
#[derive(Debug, Default)]
pub(crate) struct CellNotes {
    machine: Vec<(usize, usize, String)>,
    missing: Vec<(usize, usize)>,
}

impl CellNotes {
    pub(crate) fn note(&mut self, row: usize, column: usize, cell: &BsonCell) {
        if let Some(text) = &cell.machine {
            self.machine.push((row, column, text.clone()));
        }
        if cell.missing {
            self.missing.push((row, column));
        }
    }

    /// `display` with these notes: machine text for decorated cells, SQL NULL
    /// (in the mask only; the display text stays empty) for missing fields.
    pub(crate) fn apply(self, display: DisplayRows) -> DisplayRows {
        display
            .with_machine_cells(self.machine)
            .with_null_cells(self.missing)
    }
}

/// A BSON value as a display cell (see [`bson_cell`]).
#[cfg(test)]
pub(crate) fn cell_from_bson(field: &str, value: Option<&Bson>) -> Option<String> {
    bson_cell(field, value).display
}

/// A BSON date as RFC 3339 (`2026-01-01T00:00:00Z`, milliseconds only when
/// they are not zero); Extended JSON when the year is out of range.
fn date_text(date: bson::DateTime) -> String {
    date.try_to_rfc3339_string().unwrap_or_else(|_| {
        serde_json::to_string(&Bson::DateTime(date)).unwrap_or_else(|_| date.to_string())
    })
}

/// Standard base64 with padding (the one MongoDB Extended JSON uses).
fn base64_text(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = u32::from(chunk[0]) << 16
            | u32::from(chunk.get(1).copied().unwrap_or(0)) << 8
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        for position in 0..4 {
            if position <= chunk.len() {
                text.push(ALPHABET[(group >> (18 - 6 * position) & 0x3f) as usize] as char);
            } else {
                text.push('=');
            }
        }
    }
    text
}

/// An aggregation result document as `(table text, machine text)`: pretty JSON
/// for tables, compact MongoDB Extended JSON (a binary keeps its subtype, as in
/// a find) for json/jsonl/csv/Python.
fn aggregate_texts(doc: Document) -> (String, String) {
    let pretty = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string());
    let machine = extended_json(&Bson::Document(doc));
    (pretty, machine)
}

/// A BSON value as `serde_json` writes it: what tables show. (A binary is a
/// bare array of numbers there.)
fn plain_json(value: &Bson) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("{value:?}"))
}

/// A BSON value as relaxed MongoDB Extended JSON text, binary included:
/// `serde_json` alone writes a binary as a bare array of numbers (which reads
/// as an array and loses the subtype) and a date in the canonical
/// `$numberLong` form. Built as text so a document keeps its field order.
fn extended_json(value: &Bson) -> String {
    match value {
        Bson::Binary(binary) => format!(
            r#"{{"$binary":{{"base64":"{}","subType":"{:02x}"}}}}"#,
            base64_text(&binary.bytes),
            u8::from(binary.subtype)
        ),
        Bson::Array(items) => {
            let items: Vec<String> = items.iter().map(extended_json).collect();
            format!("[{}]", items.join(","))
        }
        Bson::Document(document) => {
            let fields: Vec<String> = document
                .iter()
                .map(|(key, value)| {
                    let key = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
                    format!("{key}:{}", extended_json(value))
                })
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        // relaxed Extended JSON: a date is `{"$date":"2026-01-01T00:00:00Z"}`
        // (years 1970 to 9999; the `$numberLong` form outside them)
        Bson::DateTime(date) => match date.try_to_rfc3339_string() {
            Ok(text) if date.timestamp_millis() >= 0 => {
                format!(r#"{{"$date":{}}}"#, serde_json::Value::String(text))
            }
            _ => format!(
                r#"{{"$date":{{"$numberLong":"{}"}}}}"#,
                date.timestamp_millis()
            ),
        },
        // integers and finite doubles are plain numbers, an ObjectId is
        // `{"$oid":…}`, as serde writes them
        other => serde_json::to_string(other).unwrap_or_else(|_| format!("{other:?}")),
    }
}

pub(crate) fn bson_cell(field: &str, value: Option<&Bson>) -> BsonCell {
    let display_only = |display: Option<String>| BsonCell {
        display,
        machine: None,
        missing: false,
    };
    // the display text of a value that may be decorated, and its machine text
    let (display, machine) = match value {
        None => {
            return BsonCell {
                display: Some(String::new()), // field not present in this document
                machine: None,
                missing: true,
            };
        }
        Some(Bson::Null) => return display_only(None),
        Some(Bson::String(s)) => (s.clone(), None),
        Some(Bson::Int32(i)) => (i.to_string(), None),
        Some(Bson::Int64(i)) => (i.to_string(), None),
        Some(Bson::Double(d)) => (d.to_string(), None),
        Some(Bson::Boolean(b)) => (b.to_string(), None),
        Some(Bson::ObjectId(oid)) => (oid.to_hex(), None),
        Some(Bson::DateTime(dt)) => (date_text(*dt), None),
        Some(nested @ (Bson::Array(_) | Bson::Document(_))) => {
            // the display text is what tables have always shown (a binary is a
            // list of numbers there, `[97, 98, 99] (3)`); the machine text is
            // that value's compact MongoDB Extended JSON, complete (an ObjectId
            // or a date inside is Extended JSON, a binary keeps its subtype),
            // whatever the display settings
            (plain_json(nested), Some(extended_json(nested)))
        }
        Some(other) => {
            // other BSON types: `{"$numberDecimal": …}`, a binary (shown as
            // its bytes in tables, Extended JSON for machines)
            (plain_json(other), Some(extended_json(other)))
        }
    };

    // Check if the raw value should use complex display
    let shown = if GenericComplexTypeDetector::should_use_complex_display(field, &display) {
        match GenericComplexTypeDetector::detect_type(&display) {
            Some(detected_type) => MongoDBClient::format_complex_value(&display, detected_type),
            None => display.clone(),
        }
    } else {
        display.clone()
    };
    // The machine text of a plain string/number is the cell itself; that of an
    // array or document is its Extended JSON, which differs from the display
    // text only when something was decorated or typed values were involved
    let machine = match machine {
        Some(text) => (text != shown).then_some(text),
        // a string that looks like JSON was decorated for display: its
        // machine text is the string itself
        None => (shown != display).then_some(display),
    };
    BsonCell {
        display: Some(shown),
        machine,
        missing: false,
    }
}

/// One `IndexInfo` per index of the collection, `_id_` included.
async fn read_indexes(
    collection: &mongodb::Collection<Document>,
) -> Result<Vec<IndexInfo>, mongodb::error::Error> {
    // A view has no indexes of its own: the server answers listIndexes with
    // CommandNotSupportedOnView (166), which means "none", not a failure.
    let mut cursor = match collection.list_indexes().await {
        Ok(cursor) => cursor,
        Err(error) if is_view_error(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut indexes = Vec::new();
    while let Some(model) = cursor.try_next().await? {
        indexes.push(index_info(&model));
    }
    Ok(indexes)
}

/// The query timeout as the server's own limit (`maxTimeMS`): MongoDB stops
/// the operation itself, so a timed-out query does not keep running after
/// dbcrust gave up on it. `None` when the timeout is off.
pub(crate) fn server_time_limit() -> Option<std::time::Duration> {
    dbcrust_core::database::query_timeout()
}

/// Tests that change the process-wide query timeout take turns.
#[cfg(test)]
pub(crate) static TIMEOUT_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `MaxTimeMSExpired`
const MAX_TIME_MS_EXPIRED: i32 = 50;

fn is_max_time_expired(error: &mongodb::error::Error) -> bool {
    matches!(
        error.kind.as_ref(),
        mongodb::error::ErrorKind::Command(command) if command.code == MAX_TIME_MS_EXPIRED
    )
}

/// An operation error: `maxTimeMS` expiring is a timeout, anything else the
/// engine's own failure.
fn operation_error(context: &str, error: mongodb::error::Error) -> DatabaseError {
    if is_max_time_expired(&error) {
        let secs = server_time_limit().map_or(0, |limit| limit.as_secs());
        return DatabaseError::Timeout(format!(
            "query timed out after {secs}s and was stopped by the server"
        ));
    }
    if is_text_index_missing(&error) {
        return DatabaseError::QueryError(
            "this collection has no text index, so $text / \\search cannot run: create one with \\cmi <collection> <field> text"
                .to_string(),
        );
    }
    DatabaseError::QueryError(format!("{context}: {error}"))
}

/// `IndexNotFound` (code 27) for a `$text` query: the collection has no text
/// index. The server's own answer carries a raw document buffer, not a sentence.
fn is_text_index_missing(error: &mongodb::error::Error) -> bool {
    matches!(
        error.kind.as_ref(),
        mongodb::error::ErrorKind::Command(command)
            if command.code == 27 && command.message.contains("text index")
    )
}

/// `CommandNotSupportedOnView`
const VIEW_ERROR_CODE: i32 = 166;

fn is_view_error(error: &mongodb::error::Error) -> bool {
    matches!(
        error.kind.as_ref(),
        mongodb::error::ErrorKind::Command(command) if command.code == VIEW_ERROR_CODE
    )
}

fn index_info(model: &mongodb::IndexModel) -> IndexInfo {
    let options = model.options.as_ref();
    let name = options
        .and_then(|o| o.name.clone())
        .unwrap_or_else(|| model.keys.to_string());
    let is_unique = options.and_then(|o| o.unique).unwrap_or(false) || name == "_id_";
    IndexInfo {
        name: name.clone(),
        index_type: "INDEX".to_string(),
        is_primary: name == "_id_",
        is_unique,
        predicate: None,
        definition: model.keys.to_string(),
        constraint_def: None,
    }
}

fn explain_unsupported() -> DatabaseError {
    DatabaseError::FeatureNotSupported {
        database_type: DatabaseType::MongoDB,
        feature: "EXPLAIN (DBCrust does not read MongoDB query plans; use explain() in mongosh)"
            .to_string(),
    }
}

/// A bare collection name never contains a call, a document or a space; text
/// that does is a mistyped command and must not become a collection lookup.
fn reject_call_like(name: &str) -> Result<(), DatabaseError> {
    if name.contains(['(', ')', '{', '}']) || name.contains(char::is_whitespace) {
        let first = name.split_whitespace().next().unwrap_or_default();
        let hint = match first.to_ascii_uppercase().as_str() {
            "SHOW" | "LIST" | "DESCRIBE" | "DESC" => {
                " (list collections with \\collections, describe one with \\dc <collection>)"
            }
            "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "MERGE" | "TRUNCATE" | "ALTER" => {
                " (this engine reads data only: writes are not supported)"
            }
            "SELECT" | "SELCT" | "SELEC" | "SLECT" => " (check the spelling of SELECT)",
            _ => "",
        };
        return Err(DatabaseError::QueryError(format!(
            "Unrecognised MongoDB input{hint}. Use db.<collection>.find(...), \
             db.<collection>.aggregate([...]), db.stats(), a SELECT statement, \
             CREATE/DROP COLLECTION, or a collection name (no spaces)"
        )));
    }
    Ok(())
}

/// The target of a `CREATE`/`DROP` of a database or collection.
#[derive(Debug, PartialEq, Eq)]
struct DdlTarget {
    name: String,
    /// `IF EXISTS` / `IF NOT EXISTS` was written.
    conditional: bool,
}

/// Parse `<VERB WORDS> [<IF WORDS>] name [;]` (case-insensitive keywords, one
/// name, optionally quoted). Anything else is an error: a stray word is never
/// read as another name.
fn parse_ddl(verb: &str, condition: &str, query: &str) -> Result<DdlTarget, DatabaseError> {
    let syntax =
        || DatabaseError::QueryError(format!("Invalid syntax. Use: {verb} [{condition}] name"));
    let text = query.trim().trim_end_matches(';').trim_end();
    let mut words = text.split_whitespace();
    for keyword in verb.split(' ') {
        if !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case(keyword))
        {
            return Err(syntax());
        }
    }
    let rest: Vec<&str> = words.collect();
    let condition_words: Vec<&str> = condition.split(' ').collect();
    let (conditional, name) = match rest.as_slice() {
        [name] => (false, *name),
        [.., name]
            if rest.len() == condition_words.len() + 1
                && rest
                    .iter()
                    .zip(&condition_words)
                    .all(|(word, keyword)| word.eq_ignore_ascii_case(keyword)) =>
        {
            (true, *name)
        }
        _ => return Err(syntax()),
    };
    let name = name
        .strip_prefix(['"', '\'', '`'])
        .and_then(|inner| inner.strip_suffix(['"', '\'', '`']))
        .unwrap_or(name);
    if name.is_empty() || name.contains('\0') {
        return Err(syntax());
    }
    Ok(DdlTarget {
        name: name.to_string(),
        conditional,
    })
}

/// `dbcrust_core::mongodb_sql::translate`, with its error as a query error.
fn translate_select(query: &str) -> Result<mongodb_sql::MongoSelect, DatabaseError> {
    mongodb_sql::translate(query)
        .map_err(|e| DatabaseError::QueryError(format!("Unsupported MongoDB SELECT: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbcrust_core::database::DatabaseType;
    use rstest::rstest;

    fn canary_info(options: &[(&str, &str)]) -> ConnectionInfo {
        ConnectionInfo {
            database_type: DatabaseType::MongoDB,
            host: Some("mongo.internal".to_string()),
            port: Some(27017),
            username: Some("app".to_string()),
            password: Some("Cnry-7f3a9".to_string()),
            database: Some("shop".to_string()),
            options: options
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[rstest]
    #[case(&[])]
    #[case(&[("authSource", "admin"), ("tlsCertificateKeyFilePassword", "Cnry-7f3a9")])]
    #[case(&[("password", "Cnry-7f3a9")])]
    fn connection_string_log_form_is_redacted(#[case] options: &[(&str, &str)]) {
        let info = canary_info(options);
        let connection_string = MongoDBClient::build_connection_string(&info);
        // The driver still gets the real password…
        assert!(
            connection_string.starts_with("mongodb://app:Cnry-7f3a9@mongo.internal:27017/shop")
        );
        // …but what is logged does not
        let logged = redact_url(&connection_string);
        assert!(!logged.contains("Cnry-7f3a9"), "{logged}");
        assert!(logged.starts_with("mongodb://app:[REDACTED]@mongo.internal:27017/shop"));
        let debug = format!("{info:?}");
        assert!(!debug.contains("Cnry-7f3a9"), "{debug}");
    }

    #[test]
    fn metadata_inference_unions_optional_nested_fields() {
        let documents = vec![
            doc! { "_id": 1, "profile": { "name": "Ada" } },
            doc! { "_id": 2, "profile": { "name": "Lin", "active": true }, "score": 4.5 },
        ];

        let columns = MongoDBMetadataProvider::infer_columns(&documents);
        let by_name: std::collections::HashMap<_, _> = columns
            .into_iter()
            .map(|column| (column.name.clone(), column))
            .collect();

        assert_eq!(by_name["profile.name"].data_type, "string");
        assert!(!by_name["profile.name"].nullable);
        assert!(by_name["profile.active"].nullable);
        assert_eq!(by_name["score"].data_type, "double");
    }

    #[rstest]
    #[case("nil", None)] // explicit BSON Null -> SQL NULL
    #[case("missing", Some(""))] // absent field stays an empty string, not NULL
    #[case("text", Some("NULL"))] // a literal "NULL" string stays text
    #[case("count", Some("7"))]
    fn bson_cells_keep_null_distinct_from_missing(
        #[case] field: &str,
        #[case] expected: Option<&str>,
    ) {
        let document = doc! { "nil": Bson::Null, "text": "NULL", "count": 7 };
        assert_eq!(
            cell_from_bson(field, document.get(field)),
            expected.map(str::to_string)
        );
    }

    /// A binary is MongoDB Extended JSON (base64 and subtype), at the top and
    /// inside documents and arrays; never a bare array of numbers.
    #[test]
    fn a_binary_is_extended_json_not_an_array_of_numbers() {
        for (bytes, expected) in [
            (vec![], ""),
            (vec![0u8], "AA=="),
            (vec![0u8, 1], "AAE="),
            (vec![0u8, 1, 2], "AAEC"),
            (b"hello".to_vec(), "aGVsbG8="),
        ] {
            assert_eq!(base64_text(&bytes), expected);
        }
        let binary = Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: vec![0, 1, 2],
        });
        let top = bson_cell("blob", Some(&binary));
        // the table keeps showing it the way v0.40.0 did
        assert_eq!(top.display.as_deref(), Some("[0, 1, 2] (3)"));
        // tables may decorate it as JSON; json/csv/Python get this text
        assert_eq!(
            top.machine.as_deref().or(top.display.as_deref()),
            Some(r#"{"$binary":{"base64":"AAEC","subType":"00"}}"#)
        );
        let document = doc! { "blob": binary.clone(), "list": [binary] };
        let nested = bson_cell("doc", Some(&Bson::Document(document)));
        let text = nested.machine.expect("a document has a machine text");
        assert!(
            text.contains(r#""blob":{"$binary":{"base64":"AAEC","subType":"00"}}"#),
            "{text}"
        );
        assert!(text.contains(r#""list":[{"$binary""#), "{text}");
    }

    /// An aggregation document's machine text is Extended JSON like a find's:
    /// the same binary is `{"$binary": …}`, never a list of numbers.
    #[test]
    fn an_aggregate_document_uses_extended_json_for_a_binary() {
        let document = doc! {
            "_id": 1,
            "blob": Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: b"abc".to_vec(),
            }),
        };
        let (table, machine) = aggregate_texts(document);
        assert_eq!(
            machine,
            r#"{"_id":1,"blob":{"$binary":{"base64":"YWJj","subType":"00"}}}"#
        );
        assert!(table.contains("97"), "the table text is unchanged: {table}");
    }

    /// Round 4, item 13: a date inside a document or an aggregation result is
    /// relaxed Extended JSON for machines (`{"$date":"…"}`, plain numbers),
    /// as the agent guide says, in `find` cells and in `aggregate` documents.
    #[test]
    fn dates_inside_documents_are_relaxed_extended_json() {
        let id = bson::oid::ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        let document = doc! {
            "_id": id,
            "at": bson::DateTime::from_millis(1_767_225_600_000), // 2026-01-01T00:00:00Z
            "precise": bson::DateTime::from_millis(1_767_225_600_123),
            "before_1970": bson::DateTime::from_millis(-86_400_000),
            "n": 7,
            "big": 9_007_199_254_740_993_i64,
            "x": 1.5,
            "list": [bson::DateTime::from_millis(0), 2],
            "inner": { "when": bson::DateTime::from_millis(1_767_225_600_000) },
        };
        let machine = extended_json(&Bson::Document(document.clone()));
        let parsed: serde_json::Value = serde_json::from_str(&machine).unwrap();
        assert_eq!(
            parsed["at"],
            serde_json::json!({"$date": "2026-01-01T00:00:00Z"})
        );
        assert_eq!(
            parsed["precise"],
            serde_json::json!({"$date": "2026-01-01T00:00:00.123Z"})
        );
        assert_eq!(
            parsed["before_1970"],
            serde_json::json!({"$date": {"$numberLong": "-86400000"}})
        );
        assert_eq!(
            parsed["list"][0],
            serde_json::json!({"$date": "1970-01-01T00:00:00Z"})
        );
        assert_eq!(
            parsed["inner"]["when"],
            serde_json::json!({"$date": "2026-01-01T00:00:00Z"})
        );
        assert_eq!(
            parsed["_id"],
            serde_json::json!({"$oid": "65a1b2c3d4e5f60718293a4b"})
        );
        assert_eq!(
            (&parsed["n"], &parsed["x"], &parsed["big"]),
            (
                &serde_json::json!(7),
                &serde_json::json!(1.5),
                &serde_json::json!(9_007_199_254_740_993_i64)
            ),
            "integers and doubles are plain numbers"
        );
        assert!(!machine.contains("numberLong\":\"1767"), "{machine}");

        // an aggregation result document
        let (_, machine) = aggregate_texts(document.clone());
        assert!(
            machine.contains(r#""at":{"$date":"2026-01-01T00:00:00Z"}"#),
            "{machine}"
        );
        // a find cell holding the document
        let cell = bson_cell("inner", document.get("inner"));
        assert_eq!(
            cell.machine.as_deref(),
            Some(r#"{"when":{"$date":"2026-01-01T00:00:00Z"}}"#)
        );
    }

    /// A cell shows the complex display in tables; json/jsonl/csv/Python get
    /// the whole value as compact JSON, whatever the display settings. A date is
    /// RFC 3339 everywhere.
    #[test]
    fn bson_cells_hold_the_whole_value_beside_their_display_text() {
        let id = bson::oid::ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        let date = bson::DateTime::from_millis(1_767_225_600_000); // 2026-01-01T00:00:00Z
        let document = doc! {
            "plain": [1, 2, 3],
            "embedding": [0.5, 0.25, 0.125, 0.0625, 1.0, 2.0, 3.0, 4.0],
            "nested": { "id": id, "at": date, "tags": ["a", "b"] },
            "when": date,
            "when_ms": bson::DateTime::from_millis(1_767_225_600_123),
            "missing_is_not_here": Bson::Null,
        };

        // a date is RFC 3339, with milliseconds only when they are not zero
        for (field, expected) in [
            ("when", "2026-01-01T00:00:00Z"),
            ("when_ms", "2026-01-01T00:00:00.123Z"),
        ] {
            let cell = bson_cell(field, document.get(field));
            assert_eq!(cell.display.as_deref(), Some(expected), "{field}");
            assert_eq!(cell.machine, None, "{field}: the display text is the value");
        }

        // an array or a document: compact, complete JSON
        let nested = bson_cell("nested", document.get("nested"));
        let machine = nested.machine.expect("a document has a machine text");
        let parsed: serde_json::Value = serde_json::from_str(&machine).unwrap();
        assert_eq!(parsed["tags"], serde_json::json!(["a", "b"]));
        assert!(
            !machine.contains(" (") && !machine.contains('\n'),
            "{machine}"
        );
        assert!(machine.contains("65a1b2c3d4e5f60718293a4b"), "{machine}");

        // the decorated display of a long numeric array is not what json gets
        let embedding = bson_cell("embedding", document.get("embedding"));
        let machine = embedding
            .machine
            .or_else(|| embedding.display.clone())
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<f64>>(&machine).unwrap(),
            [0.5, 0.25, 0.125, 0.0625, 1.0, 2.0, 3.0, 4.0]
        );

        // null and absent are not the same, absent is null for json
        let null = bson_cell("missing_is_not_here", document.get("missing_is_not_here"));
        assert_eq!((null.display, null.missing), (None, false));
        let absent = bson_cell("nope", None);
        assert_eq!(
            (absent.display.as_deref(), absent.machine, absent.missing),
            (Some(""), None, true)
        );
    }

    /// A client that never connects: every call below must answer before any
    /// I/O, so a made-up plan or a stray `find` would surface as a different
    /// error (the server does not exist).
    async fn offline_client() -> MongoDBClient {
        let client = Client::with_uri_str("mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=100")
            .await
            .unwrap();
        let database = client.database("shop");
        MongoDBClient {
            metadata_provider: MongoDBMetadataProvider::new(database.clone()),
            client,
            database,
            connection_info: canary_info(&[]),
            current_database: "shop".to_string(),
        }
    }

    #[test]
    fn index_info_marks_the_id_index_primary_and_reads_options() {
        let id = mongodb::IndexModel::builder()
            .keys(doc! { "_id": 1 })
            .options(
                mongodb::options::IndexOptions::builder()
                    .name("_id_".to_string())
                    .build(),
            )
            .build();
        let info = index_info(&id);
        assert!(info.is_primary && info.is_unique);
        assert_eq!(info.name, "_id_");

        let email = mongodb::IndexModel::builder()
            .keys(doc! { "email": 1 })
            .options(
                mongodb::options::IndexOptions::builder()
                    .name("email_1".to_string())
                    .unique(true)
                    .build(),
            )
            .build();
        let info = index_info(&email);
        assert!(!info.is_primary && info.is_unique);
        assert_eq!(info.definition, doc! { "email": 1 }.to_string());

        let unnamed = mongodb::IndexModel::builder().keys(doc! { "a": 1 }).build();
        assert_eq!(index_info(&unnamed).name, doc! { "a": 1 }.to_string());
    }

    #[tokio::test]
    async fn explain_is_unsupported_not_a_made_up_plan() {
        let client = offline_client().await;
        assert!(!client.get_metadata_provider().supports_explain());
        for query in [
            "db.orders.find({\"a\": 1})",
            "SELECT * FROM orders",
            "orders",
        ] {
            let plain = client.explain_query(query).await.unwrap_err();
            let raw = client.explain_query_raw(query).await.unwrap_err();
            for error in [plain, raw] {
                assert!(
                    matches!(
                        error,
                        DatabaseError::FeatureNotSupported {
                            database_type: DatabaseType::MongoDB,
                            ..
                        }
                    ),
                    "{query}: {error}"
                );
            }
        }
    }

    #[rstest]
    #[case("db.orders.find({}).sort({\"a\": 1})", Some("orders"))]
    #[case("db.orders", Some("orders"))]
    #[case("db.orders.aggregate([{\"$match\": {}}]);", Some("orders"))]
    #[case("db.stats()", None)]
    #[case("dbStats", None)]
    #[case("SELECT * FROM \"audit events\" LIMIT 3", Some("audit events"))]
    #[case("orders", Some("orders"))]
    #[case("orders;", Some("orders"))]
    fn queries_name_the_collection_they_read(#[case] query: &str, #[case] expected: Option<&str>) {
        assert_eq!(
            MongoDBClient::query_collection(query).unwrap().as_deref(),
            expected
        );
    }

    #[rstest]
    // Unsupported shell input is an error, not a collection lookup
    #[case("db.orders.insertOne({\"a\": 1})")]
    #[case("db.orders.find({\"a\": 1}).limit(0)")]
    #[case("db.orders.find({\"a\": 1}")]
    #[case("db.runCommand({ ping: 1 })")]
    // Call-like text is never a collection name
    #[case("orders.find({})")]
    #[case("{\"a\": 1}")]
    #[case("SELECT")]
    fn queries_that_are_not_commands_are_errors(#[case] query: &str) {
        assert!(
            MongoDBClient::query_collection(query).is_err(),
            "{query} was accepted"
        );
    }

    #[rstest]
    #[case(
        "DROP COLLECTION users",
        "DROP COLLECTION",
        "IF EXISTS",
        "users",
        false
    )]
    #[case(
        "drop collection IF EXISTS users;",
        "DROP COLLECTION",
        "IF EXISTS",
        "users",
        true
    )]
    #[case(
        "DROP COLLECTION \"my-coll\"",
        "DROP COLLECTION",
        "IF EXISTS",
        "my-coll",
        false
    )]
    #[case(
        "DROP COLLECTION if exists `x`;",
        "DROP COLLECTION",
        "IF EXISTS",
        "x",
        true
    )]
    #[case(
        "CREATE COLLECTION IF NOT EXISTS logs",
        "CREATE COLLECTION",
        "IF NOT EXISTS",
        "logs",
        true
    )]
    #[case(
        "DROP DATABASE IF EXISTS shop",
        "DROP DATABASE",
        "IF EXISTS",
        "shop",
        true
    )]
    fn ddl_names_skip_the_if_modifier(
        #[case] query: &str,
        #[case] verb: &str,
        #[case] condition: &str,
        #[case] name: &str,
        #[case] conditional: bool,
    ) {
        assert_eq!(
            parse_ddl(verb, condition, query).unwrap(),
            DdlTarget {
                name: name.to_string(),
                conditional
            }
        );
    }

    #[rstest]
    #[case("DROP COLLECTION")]
    #[case("DROP COLLECTION IF EXISTS")]
    #[case("DROP COLLECTION users now")]
    #[case("DROP COLLECTION IF NOT EXISTS users")]
    #[case("DROP COLLECTION IF users")]
    #[case("DROP DATABASE users")]
    fn ddl_with_stray_words_is_refused(#[case] query: &str) {
        assert!(
            parse_ddl("DROP COLLECTION", "IF EXISTS", query).is_err(),
            "{query}"
        );
    }

    #[rstest]
    #[case("UPDATE users SET a = 1", "writes are not supported")]
    #[case("SHOW COLLECTIONS", "\\collections")]
    #[case("SELCT * FROM users", "SELECT")]
    #[case("users where a", "no spaces")]
    fn text_with_spaces_is_never_a_collection_name(#[case] text: &str, #[case] hint: &str) {
        let error = reject_call_like(text).unwrap_err().to_string();
        assert!(error.contains(hint), "{error}");
        assert!(reject_call_like("users").is_ok());
        assert!(reject_call_like("logs.2024").is_ok());
    }

    // ---- live server (MONGODB_URL) ----------------------------------------
    //
    // `MONGODB_URL=mongodb://127.0.0.1:27017/test cargo test -p
    // dbcrust-driver-mongodb`; skipped when unset. Every test works in
    // `dbcrust_live_*` collections it creates and drops itself.

    async fn live_client(read_only: bool) -> Option<MongoDBClient> {
        let url = std::env::var("MONGODB_URL").ok()?;
        let mut info = ConnectionInfo::parse_url(&url).expect("MONGODB_URL parses");
        if read_only {
            info.options.insert(
                dbcrust_core::options::OPT_HARDEN_READ_ONLY.to_string(),
                "1".to_string(),
            );
        }
        Some(
            MongoDBClient::new(info)
                .await
                .expect("MONGODB_URL connects"),
        )
    }

    async fn live_seed(client: &MongoDBClient, name: &str, documents: Vec<Document>) {
        let collection = client.database.collection::<Document>(name);
        collection.drop().await.unwrap();
        if documents.is_empty() {
            client.database.create_collection(name).await.unwrap();
        } else {
            collection.insert_many(documents).await.unwrap();
        }
    }

    async fn live_drop(client: &MongoDBClient, names: &[&str]) {
        for name in names {
            client
                .database
                .collection::<Document>(name)
                .drop()
                .await
                .unwrap();
        }
    }

    async fn live_exists(client: &MongoDBClient, name: &str) -> bool {
        client
            .database
            .list_collection_names()
            .await
            .unwrap()
            .iter()
            .any(|existing| existing == name)
    }

    #[tokio::test]
    async fn live_text_that_is_no_command_is_an_error_not_an_empty_success() {
        let Some(client) = live_client(false).await else {
            eprintln!("skipping: MONGODB_URL is not set");
            return;
        };
        live_seed(&client, "dbcrust_live_known", vec![doc! { "a": 1 }]).await;
        live_seed(&client, "dbcrust_live_empty", vec![]).await;
        for query in [
            "UPDATE dbcrust_live_known SET a = 1",
            "SHOW COLLECTIONS",
            "SELCT * FROM dbcrust_live_known",
            "dbcrust_live_known where a",
            "dbcrust_live_does_not_exist",
        ] {
            let error = client
                .execute_query_structured(query)
                .await
                .expect_err(&format!("{query} must not succeed"))
                .to_string();
            assert!(!error.is_empty(), "{query}");
        }
        // The helpful parts
        let error = client
            .execute_query_structured("SHOW COLLECTIONS")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("\\collections") || error.contains("\\dt"),
            "{error}"
        );
        let error = client
            .execute_query_structured("dbcrust_live_does_not_exist")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("does not exist"), "{error}");
        // A bare name that exists is still a find, even when it is empty
        assert_eq!(
            client
                .execute_query_structured("dbcrust_live_known")
                .await
                .unwrap()
                .rows
                .len(),
            1
        );
        assert!(
            client
                .execute_query_structured("dbcrust_live_empty")
                .await
                .unwrap()
                .rows
                .is_empty()
        );
        live_drop(&client, &["dbcrust_live_known", "dbcrust_live_empty"]).await;
    }

    #[tokio::test]
    async fn live_if_exists_is_a_modifier_not_the_name() {
        let Some(client) = live_client(false).await else {
            return;
        };
        // A collection called IF must survive DROP COLLECTION IF EXISTS x
        live_seed(&client, "IF", vec![doc! { "keep": 1 }]).await;
        live_seed(&client, "dbcrust_live_gone", vec![doc! { "a": 1 }]).await;

        client
            .execute_query("DROP COLLECTION IF EXISTS dbcrust_live_gone")
            .await
            .unwrap();
        assert!(!live_exists(&client, "dbcrust_live_gone").await);
        assert!(
            live_exists(&client, "IF").await,
            "the collection IF was dropped"
        );

        // Missing: IF EXISTS is a no-op, without it an error
        client
            .execute_query("DROP COLLECTION IF EXISTS dbcrust_live_gone;")
            .await
            .unwrap();
        assert!(
            client
                .execute_query("DROP COLLECTION dbcrust_live_gone")
                .await
                .is_err()
        );
        // Extra words are refused, not read as other names
        assert!(
            client
                .execute_query("DROP COLLECTION dbcrust_live_gone now")
                .await
                .is_err()
        );
        assert!(live_exists(&client, "IF").await);

        // CREATE COLLECTION [IF NOT EXISTS]
        client
            .execute_query("CREATE COLLECTION IF NOT EXISTS dbcrust_live_made")
            .await
            .unwrap();
        assert!(live_exists(&client, "dbcrust_live_made").await);
        assert!(!live_exists(&client, "NOT").await);
        client
            .execute_query("CREATE COLLECTION IF NOT EXISTS dbcrust_live_made")
            .await
            .unwrap();
        assert!(
            client
                .execute_query("CREATE COLLECTION dbcrust_live_made")
                .await
                .is_err()
        );
        live_drop(&client, &["IF", "dbcrust_live_made"]).await;
    }

    #[tokio::test]
    async fn live_a_view_does_not_break_index_listing() {
        let Some(client) = live_client(false).await else {
            return;
        };
        live_seed(&client, "dbcrust_live_base", vec![doc! { "a": 1 }]).await;
        client
            .database
            .run_command(doc! {
                "create": "dbcrust_live_view", "viewOn": "dbcrust_live_base", "pipeline": []
            })
            .await
            .unwrap();
        let details = client
            .metadata_provider
            .get_table_details("dbcrust_live_view", None)
            .await
            .expect("a view has no indexes, which is not an error");
        assert!(details.indexes.is_empty());
        // The base collection still lists its _id index
        let base = client
            .metadata_provider
            .get_table_details("dbcrust_live_base", None)
            .await
            .unwrap();
        assert_eq!(base.indexes.len(), 1);
        // Other failures still fail: a name the server cannot list
        live_drop(&client, &["dbcrust_live_view", "dbcrust_live_base"]).await;
    }

    #[tokio::test]
    async fn live_sql_count_qualifier_user_field_and_big_integers() {
        let Some(client) = live_client(false).await else {
            return;
        };
        live_seed(
            &client,
            "dbcrust_live_people",
            vec![
                doc! { "name": "Ada", "age": 36, "user": "ada", "current_user": "a1" },
                doc! { "name": "Bob", "age": 25, "user": "bob", "current_user": "b1" },
                doc! { "name": "Cy", "age": 41, "user": "cy", "current_user": "c1" },
            ],
        )
        .await;
        let count = |sql: &'static str| {
            let client = &client;
            async move {
                client
                    .execute_query_structured(sql)
                    .await
                    .unwrap_or_else(|e| panic!("{sql}: {e}"))
            }
        };
        let all = count("SELECT count(*) FROM dbcrust_live_people").await;
        assert_eq!(all.columns, vec!["count"]);
        assert_eq!(all.rows, vec![vec![Some("3".to_string())]]);
        let some = count("SELECT COUNT(*) FROM dbcrust_live_people WHERE age > 30").await;
        assert_eq!(some.rows, vec![vec![Some("2".to_string())]]);
        // More than the default find limit of 100 are counted, not capped
        let many: Vec<Document> = (0..250).map(|n| doc! { "n": n }).collect();
        live_seed(&client, "dbcrust_live_many", many).await;
        assert_eq!(
            count("SELECT count(*) FROM dbcrust_live_many").await.rows,
            vec![vec![Some("250".to_string())]]
        );
        live_drop(&client, &["dbcrust_live_many"]).await;

        // A column qualified by the collection name is that column
        let named = count(
            "SELECT dbcrust_live_people.name FROM dbcrust_live_people \
             WHERE dbcrust_live_people.age > 30 ORDER BY dbcrust_live_people.name",
        )
        .await;
        assert_eq!(named.columns, vec!["name"]);
        assert_eq!(
            named.rows,
            vec![vec![Some("Ada".to_string())], vec![Some("Cy".to_string())]]
        );
        // `user` and `current_user` are fields
        let users =
            count("SELECT user, current_user FROM dbcrust_live_people WHERE user = 'bob'").await;
        assert_eq!(
            users.rows,
            vec![vec![Some("bob".to_string()), Some("b1".to_string())]]
        );
        // A 64-bit overflow is an error before any request
        let error = client
            .execute_query_structured(
                "SELECT * FROM dbcrust_live_people WHERE age = 9223372036854775808",
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("64-bit"), "{error}");
        live_drop(&client, &["dbcrust_live_people"]).await;
    }

    #[tokio::test]
    async fn live_positional_projection_resolves_the_array_column() {
        let Some(client) = live_client(false).await else {
            return;
        };
        live_seed(
            &client,
            "dbcrust_live_pos",
            vec![doc! { "_id": 1, "items": [10, 20, 30], "other": "x" }],
        )
        .await;
        let result = client
            .execute_query_structured(r#"db.dbcrust_live_pos.find({"items": 20}, {"items.$": 1})"#)
            .await
            .unwrap();
        assert_eq!(result.columns, vec!["_id", "items"]);
        let cell = result.rows[0][1]
            .as_deref()
            .expect("the matched element, not NULL");
        assert!(cell.contains("20") && !cell.contains("10"), "{cell}");
        live_drop(&client, &["dbcrust_live_pos"]).await;
    }

    async fn live_index_names(client: &MongoDBClient) -> Vec<String> {
        client
            .metadata_provider
            .get_table_details("dbcrust_live_idx", None)
            .await
            .unwrap()
            .indexes
            .into_iter()
            .map(|index| index.name)
            .collect()
    }

    #[tokio::test]
    async fn live_indexes_are_created_and_dropped_with_the_driver_api() {
        let Some(client) = live_client(false).await else {
            return;
        };
        live_seed(
            &client,
            "dbcrust_live_idx",
            vec![doc! { "email": "a@x", "bio": "hi" }],
        )
        .await;
        assert_eq!(
            client
                .create_field_index("dbcrust_live_idx", "email", None)
                .await
                .unwrap(),
            "email_1"
        );
        assert_eq!(
            client
                .create_field_index("dbcrust_live_idx", "email", Some("desc"))
                .await
                .unwrap(),
            "email_-1"
        );
        assert_eq!(
            client
                .create_field_index("dbcrust_live_idx", "bio", Some("text"))
                .await
                .unwrap(),
            "bio_text"
        );
        assert_eq!(
            client
                .create_field_index("dbcrust_live_idx", "email", Some("hash"))
                .await
                .unwrap(),
            "email_hashed"
        );
        let listed = live_index_names(&client).await;
        for expected in ["_id_", "email_1", "email_-1", "bio_text", "email_hashed"] {
            assert!(listed.iter().any(|name| name == expected), "{listed:?}");
        }

        client
            .drop_index("dbcrust_live_idx", "email_1")
            .await
            .unwrap();
        assert!(
            !live_index_names(&client)
                .await
                .contains(&"email_1".to_string())
        );

        // Only the documented forms
        for bad in [Some("geo"), Some("2dsphere"), Some("")] {
            assert!(
                client
                    .create_field_index("dbcrust_live_idx", "email", bad)
                    .await
                    .is_err()
            );
        }
        assert!(
            client
                .create_field_index("dbcrust_live_idx", "", None)
                .await
                .is_err()
        );
        assert!(
            client
                .create_field_index("dbcrust_live_idx", "$where", None)
                .await
                .is_err()
        );
        assert!(
            client
                .create_field_index("dbcrust_live_idx_missing", "a", None)
                .await
                .is_err()
        );
        assert!(
            !live_exists(&client, "dbcrust_live_idx_missing").await,
            "no collection is created by a typo"
        );
        assert!(client.drop_index("dbcrust_live_idx", "_id_").await.is_err());
        assert!(client.drop_index("dbcrust_live_idx", "*").await.is_err());
        assert!(
            client
                .drop_index("dbcrust_live_idx", "no_such_index")
                .await
                .is_err()
        );

        // Read-only connections change nothing
        let read_only = live_client(true).await.unwrap();
        let error = read_only
            .create_field_index("dbcrust_live_idx", "bio", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("read-only"), "{error}");
        assert!(
            read_only
                .drop_index("dbcrust_live_idx", "bio_text")
                .await
                .is_err()
        );
        assert!(
            live_index_names(&client)
                .await
                .contains(&"bio_text".to_string())
        );
        live_drop(&client, &["dbcrust_live_idx"]).await;
    }

    fn command_error(code: i32, name: &str) -> mongodb::error::Error {
        let command: mongodb::error::CommandError = mongodb::bson::deserialize_from_document(
            doc! { "code": code, "codeName": name, "errmsg": "operation exceeded time limit" },
        )
        .expect("a command error document");
        mongodb::error::Error::from(mongodb::error::ErrorKind::Command(command))
    }

    /// A `$text` query on a collection without a text index is one sentence,
    /// not the server's raw buffer.
    #[test]
    fn a_missing_text_index_is_one_readable_sentence() {
        let error = {
            let command: mongodb::error::CommandError = mongodb::bson::deserialize_from_document(
                doc! { "code": 27, "codeName": "IndexNotFound", "errmsg": "text index required for $text query" },
            )
            .unwrap();
            mongodb::error::Error::from(mongodb::error::ErrorKind::Command(command))
        };
        let text = operation_error("Failed to execute find", error).to_string();
        assert!(
            text.contains("no text index") && text.contains("\\cmi"),
            "{text}"
        );
        assert!(!text.contains("RawDocumentBuf"), "{text}");
    }

    /// `MaxTimeMSExpired` (code 50), the answer to `maxTimeMS`, is a timeout
    /// (exit 124); any other command failure stays a query error.
    #[test]
    fn max_time_expired_is_a_timeout_and_other_failures_are_not() {
        let _turn = TIMEOUT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        dbcrust_core::database::set_query_timeout_seconds(5);
        let timeout = operation_error(
            "Failed to execute find",
            command_error(50, "MaxTimeMSExpired"),
        );
        let other = operation_error("Failed to execute find", command_error(2, "BadValue"));
        dbcrust_core::database::set_query_timeout_seconds(30);
        assert!(
            matches!(&timeout, DatabaseError::Timeout(m) if m.contains("after 5s")),
            "{timeout:?}"
        );
        assert!(matches!(other, DatabaseError::QueryError(_)), "{other:?}");
    }
}
