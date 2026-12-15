//! MongoDB implementation of the database abstraction layer
use async_trait::async_trait;
use bson::{Bson, Document, doc};
use dbcrust_core::complex_display::{
    ArrayDisplayAdapter, ComplexDataDisplay, ComplexDataType, ComplexDisplayConfig,
    ComplexTypeDetector, GenericComplexTypeDetector,
};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, DatabaseType, DatabaseTypeExt, MetadataProvider,
    ServerInfo, StructuredQueryResult,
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
    /// (default 100). A limit of zero or less is rejected: MongoDB reads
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
        self.execute_find(collection, plan).await
    }

    /// Run one find with one set of options and build the table from the
    /// documents it returned.
    async fn execute_find(
        &self,
        collection_name: &str,
        plan: FindPlan,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        let collection = self.database.collection::<Document>(collection_name);
        let mut cursor = collection
            .find(plan.filter.clone())
            .with_options(plan.options())
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to execute find: {e}")))?;

        let mut documents = Vec::new();
        while let Some(document) = cursor
            .try_next()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Cursor error: {e}")))?
        {
            documents.push(document);
            if documents.len() as i64 >= plan.limit {
                break;
            }
        }

        let result = plan.table(&documents);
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
        debug!(
            "[MongoDBClient::mongo_aggregate] Executing aggregation on collection: {}",
            collection
        );

        let collection_handle = self.database.collection::<Document>(collection);

        // Parse pipeline JSON
        let pipeline_docs: Vec<Document> = serde_json::from_str(pipeline)
            .map_err(|e| DatabaseError::QueryError(format!("Invalid pipeline JSON: {e}")))?;

        let mut cursor = collection_handle
            .aggregate(pipeline_docs)
            .await
            .map_err(|e| {
                DatabaseError::QueryError(format!("Failed to execute aggregation: {e}"))
            })?;

        let mut results = Vec::new();
        results.push(vec!["result".to_string()]);

        while let Some(doc) = cursor
            .try_next()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Cursor error: {e}")))?
        {
            let doc_json = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string());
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
                self.execute_find(collection, FindPlan::everything()).await
            }
            MongoCommand::Find(find) => {
                self.execute_find(find.collection, FindPlan::from_find(&find)?)
                    .await
            }
            MongoCommand::Aggregate(aggregate) => Ok(StructuredQueryResult::from_display_rows(
                self.mongo_aggregate(aggregate.collection, aggregate.pipeline)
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

    /// Handle DROP DATABASE SQL command
    async fn handle_drop_database_sql(
        &self,
        query: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[handle_drop_database_sql] Parsing query: {}", query);

        // Extract database name from "DROP DATABASE database_name;"
        let parts: Vec<&str> = query.split_whitespace().collect();
        if parts.len() < 3 {
            return Err(DatabaseError::QueryError(
                "Invalid DROP DATABASE syntax. Use: DROP DATABASE database_name".to_string(),
            ));
        }

        let database_name = parts[2].trim_end_matches(';');
        self.drop_database(database_name).await
    }

    /// Handle CREATE DATABASE SQL command
    async fn handle_create_database_sql(
        &self,
        query: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[handle_create_database_sql] Parsing query: {}", query);

        // Extract database name from "CREATE DATABASE database_name;"
        let parts: Vec<&str> = query.split_whitespace().collect();
        if parts.len() < 3 {
            return Err(DatabaseError::QueryError(
                "Invalid CREATE DATABASE syntax. Use: CREATE DATABASE database_name".to_string(),
            ));
        }

        let database_name = parts[2].trim_end_matches(';');
        self.create_database(database_name).await
    }

    /// Handle CREATE COLLECTION SQL command
    async fn handle_create_collection_sql(
        &self,
        query: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[handle_create_collection_sql] Parsing query: {}", query);

        // Extract collection name from "CREATE COLLECTION collection_name;"
        let parts: Vec<&str> = query.split_whitespace().collect();
        if parts.len() < 3 {
            return Err(DatabaseError::QueryError(
                "Invalid CREATE COLLECTION syntax. Use: CREATE COLLECTION collection_name"
                    .to_string(),
            ));
        }

        let collection_name = parts[2].trim_end_matches(';');
        self.create_collection(collection_name).await
    }

    /// Handle DROP COLLECTION SQL command
    async fn handle_drop_collection_sql(
        &self,
        query: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[handle_drop_collection_sql] Parsing query: {}", query);

        // Extract collection name from "DROP COLLECTION collection_name;"
        let parts: Vec<&str> = query.split_whitespace().collect();
        if parts.len() < 3 {
            return Err(DatabaseError::QueryError(
                "Invalid DROP COLLECTION syntax. Use: DROP COLLECTION collection_name".to_string(),
            ));
        }

        let collection_name = parts[2].trim_end_matches(';');
        self.drop_collection(collection_name).await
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
    ) -> Result<StructuredQueryResult, DatabaseError> {
        debug!(
            "[MongoDBClient::execute_sql_select] Translating SQL query: {}",
            query
        );
        let select = translate_select(query)?;
        let plan = FindPlan::from_select(&select)?;
        if select.limit == Some(0) {
            // MongoDB reads limit(0) as "no limit", so LIMIT 0 is answered here
            return Ok(plan.table(&[]));
        }
        self.execute_find(&select.collection, plan).await
    }
}

#[async_trait]
impl DatabaseClient for MongoDBClient {
    async fn execute_query(&self, query: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        // "NULL" is this backend's historical display sentinel for BSON Null.
        Ok(self
            .execute_query_structured(query)
            .await?
            .into_display_rows("NULL"))
    }

    async fn execute_query_structured(
        &self,
        query: &str,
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
            return self.execute_mongodb_command(query).await;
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
            return self.execute_sql_select(query).await;
        }

        // A bare collection name (for backward compatibility). Anything that
        // looks like a call or a document is a mistyped command, not a name.
        let name = query.trim_end_matches(';').trim_end();
        reject_call_like(name)?;
        self.execute_find(name, FindPlan::everything()).await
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

/// A BSON value as a display cell, with the complex-type formatting the
/// other engines get.
///
/// `None` means the field holds an explicit BSON `Null` (SQL NULL). A field
/// missing from the document (`value` is `None`) stays `Some("")` so NULL and
/// absent remain distinguishable for structured consumers.
pub(crate) fn cell_from_bson(field: &str, value: Option<&Bson>) -> Option<String> {
    let raw_value = match value {
        Some(bson::Bson::String(s)) => s.clone(),
        Some(bson::Bson::Int32(i)) => i.to_string(),
        Some(bson::Bson::Int64(i)) => i.to_string(),
        Some(bson::Bson::Double(d)) => d.to_string(),
        Some(bson::Bson::Boolean(b)) => b.to_string(),
        Some(bson::Bson::ObjectId(oid)) => oid.to_hex(),
        Some(bson::Bson::DateTime(dt)) => dt.to_string(),
        Some(bson::Bson::Array(arr)) => {
            // Try to use ArrayDisplayAdapter for better formatting
            match serde_json::to_string(arr) {
                Ok(json_str) => {
                    if GenericComplexTypeDetector::should_use_complex_display(field, &json_str) {
                        if let Some(detected_type) =
                            GenericComplexTypeDetector::detect_type(&json_str)
                        {
                            return Some(MongoDBClient::format_complex_value(
                                &json_str,
                                detected_type,
                            ));
                        }
                    }
                    json_str
                }
                Err(_) => format!("[{} items]", arr.len()),
            }
        }
        Some(bson::Bson::Document(nested_doc)) => {
            // Try to use JSON or GeoJSON display for better formatting
            match serde_json::to_string(nested_doc) {
                Ok(json_str) => {
                    if GenericComplexTypeDetector::should_use_complex_display(field, &json_str) {
                        if let Some(detected_type) =
                            GenericComplexTypeDetector::detect_type(&json_str)
                        {
                            return Some(MongoDBClient::format_complex_value(
                                &json_str,
                                detected_type,
                            ));
                        }
                    }
                    json_str
                }
                Err(_) => "{}".to_string(),
            }
        }
        Some(bson::Bson::Null) => return None,
        Some(other) => {
            // For other BSON types, try to serialize as JSON
            serde_json::to_string(other).unwrap_or_else(|_| format!("{other:?}"))
        }
        None => return Some(String::new()), // Field not present in this document
    };

    // Check if the raw value should use complex display
    if GenericComplexTypeDetector::should_use_complex_display(field, &raw_value) {
        if let Some(detected_type) = GenericComplexTypeDetector::detect_type(&raw_value) {
            return Some(MongoDBClient::format_complex_value(
                &raw_value,
                detected_type,
            ));
        }
    }

    Some(raw_value)
}

/// One `IndexInfo` per index of the collection, `_id_` included.
async fn read_indexes(
    collection: &mongodb::Collection<Document>,
) -> Result<Vec<IndexInfo>, mongodb::error::Error> {
    let mut cursor = collection.list_indexes().await?;
    let mut indexes = Vec::new();
    while let Some(model) = cursor.try_next().await? {
        indexes.push(index_info(&model));
    }
    Ok(indexes)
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

/// A bare collection name never contains a call or a document; text that
/// does is a mistyped command and must not become a collection lookup.
fn reject_call_like(name: &str) -> Result<(), DatabaseError> {
    if name.contains(['(', ')', '{', '}']) {
        return Err(DatabaseError::QueryError(
            "Unrecognised MongoDB input. Use db.<collection>.find(...), \
             db.<collection>.aggregate([...]), db.stats(), a SELECT statement or a collection name"
                .to_string(),
        ));
    }
    Ok(())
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
}
