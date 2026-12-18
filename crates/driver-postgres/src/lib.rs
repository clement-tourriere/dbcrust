//! PostgreSQL implementation of the database abstraction layer
use async_trait::async_trait;
use dbcrust_core::complex_display::{
    ArrayDisplayAdapter, ComplexDataDisplay, ComplexDataType, ComplexTypeDetector,
    GenericComplexTypeDetector, get_global_complex_config,
};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, DatabaseType, DisplayRows, MetadataProvider,
    ServerInfo, StructuredQueryResult, connection_read_only, connection_timeout_secs,
    interrupt_flag, is_hardened_connection, query_timeout,
};
use dbcrust_core::geojson_display::GeoJsonDisplayAdapter;
use dbcrust_core::json_display::JsonDisplayAdapter;
use dbcrust_core::model::{
    CheckConstraintInfo, ColumnInfo, ForeignKeyInfo, IndexInfo, ReferencedByInfo, TableDetails,
};
use dbcrust_core::performance_analyzer::PerformanceAnalyzer;
use dbcrust_core::vector_display::{VectorFormatter, get_global_vector_config};
use sqlx::postgres::{PgPool, PgPoolOptions, PgRow, PgValueFormat};
use sqlx::types::ipnetwork::IpNetwork;
use sqlx::{Column, Row, TypeInfo};
use tracing::debug;

mod text_form;

/// An sqlx error as the user reads it. sqlx 0.9 ends a server error with
/// `at line N`, where N is a line of PostgreSQL's own C source (the `L` field):
/// next to a SQL script it reads as a line of the script, so it is left out.
#[derive(Debug)]
struct ReadableError(sqlx::Error);

impl std::fmt::Display for ReadableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            sqlx::Error::Database(db) => {
                write!(f, "error returned from database: {}", db.message())
            }
            other => other.fmt(f),
        }
    }
}

impl std::error::Error for ReadableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// PostgreSQL's sqlx errors as a [`DatabaseError`] (`SQLx error: …`, secrets redacted).
fn db_err(error: sqlx::Error) -> DatabaseError {
    DatabaseError::driver(DatabaseType::PostgreSQL, ReadableError(error))
}

/// Check if a type name is a built-in PostgreSQL type
fn is_builtin_postgresql_type(type_name: &str) -> bool {
    // Common PostgreSQL built-in types
    matches!(
        type_name.to_uppercase().as_str(),
        // Numeric types
        "SMALLINT" | "INT2" | "INTEGER" | "INT4" | "BIGINT" | "INT8" |
        "DECIMAL" | "NUMERIC" | "REAL" | "FLOAT4" | "DOUBLE PRECISION" | "FLOAT8" |
        "SMALLSERIAL" | "SERIAL" | "BIGSERIAL" | "SERIAL2" | "SERIAL4" | "SERIAL8" |
        "MONEY" | "OID" |

        // String types
        "CHARACTER VARYING" | "VARCHAR" | "CHARACTER" | "CHAR" | "BPCHAR" |
        "TEXT" | "NAME" |

        // Binary types
        "BYTEA" |

        // Date/time types
        "TIMESTAMP" | "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" |
        "TIMESTAMP WITHOUT TIME ZONE" | "DATE" | "TIME" | "TIMETZ" |
        "TIME WITH TIME ZONE" | "TIME WITHOUT TIME ZONE" | "INTERVAL" |

        // Boolean type
        "BOOLEAN" | "BOOL" |

        // JSON types
        "JSON" | "JSONB" |

        // Network types
        "INET" | "CIDR" | "MACADDR" | "MACADDR8" |

        // UUID type
        "UUID" |

        // Geometric types
        "POINT" | "LINE" | "LSEG" | "BOX" | "PATH" | "POLYGON" | "CIRCLE" |

        // Range types
        "INT4RANGE" | "INT8RANGE" | "NUMRANGE" | "TSRANGE" | "TSTZRANGE" | "DATERANGE" |

        // Bit string types
        "BIT" | "VARBIT" |

        // XML type
        "XML" |

        // Full-text search types
        "TSVECTOR" | "TSQUERY" |

        // Other common types
        "VOID" | "UNKNOWN" | "RECORD" |

        // Extension types that have special handling - NOT enums!
        // pgvector extension
        "VECTOR" | "HALFVEC" | "SPARSEVEC" |

        // PostGIS extension
        "GEOMETRY" | "GEOGRAPHY" | "BOX2D" | "BOX3D" |

        // PostgreSQL contrib extensions
        "HSTORE" | "LTREE" | "LQUERY" | "LTXTQUERY" | "CUBE" |

        // Other extensions commonly used
        "CITEXT" | "EARTHDISTANCE" | "ISN" | "SEG"
    ) || type_name.ends_with("[]") // Array types are also built-in
}

/// PostgreSQL metadata provider implementation
pub struct PostgreSQLMetadataProvider {
    pool: PgPool,
}

impl PostgreSQLMetadataProvider {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Get detailed column information including data types, nullability, and defaults
    async fn get_detailed_columns(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<Vec<ColumnInfo>, DatabaseError> {
        let schema_name = schema.unwrap_or("public");

        let rows = unnamed_query(
            r#"
            SELECT
                a.attname as column_name,
                format_type(a.atttypid, a.atttypmod) as data_type,
                COALESCE(c.collname, '') as collation,
                NOT a.attnotnull as nullable,
                pg_get_expr(d.adbin, d.adrelid) as default_value
            FROM pg_attribute a
            INNER JOIN pg_class t ON a.attrelid = t.oid
            INNER JOIN pg_namespace n ON t.relnamespace = n.oid
            LEFT JOIN pg_attrdef d ON a.attrelid = d.adrelid AND a.attnum = d.adnum
            LEFT JOIN pg_collation c ON a.attcollation = c.oid AND a.attcollation <> 0
            WHERE n.nspname = $1
              AND t.relname = $2
              AND a.attnum > 0
              AND NOT a.attisdropped
            ORDER BY a.attnum
            "#,
        )
        .bind(schema_name)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let mut columns: Vec<ColumnInfo> = rows
            .iter()
            .map(|row| ColumnInfo {
                name: row.get::<String, _>("column_name"),
                data_type: row.get::<String, _>("data_type"),
                collation: row.get::<String, _>("collation"),
                nullable: row.get::<bool, _>("nullable"),
                default_value: row.get::<Option<String>, _>("default_value"),
                enum_values: None, // Will be populated below for enum types
            })
            .collect();

        // Collect all enum type names (types without modifiers like length)
        let enum_types: Vec<String> = columns
            .iter()
            .filter_map(|col| {
                let base_type = col
                    .data_type
                    .split('(') // Remove modifiers like character varying(200)
                    .next()
                    .unwrap_or(&col.data_type)
                    .trim();

                // Check if this looks like a custom type (not a built-in PostgreSQL type)
                // Built-in types typically have spaces or are well-known keywords
                if !is_builtin_postgresql_type(base_type) {
                    Some(base_type.to_string())
                } else {
                    None
                }
            })
            .collect::<std::collections::HashSet<_>>() // Deduplicate
            .into_iter()
            .collect();

        // Fetch enum values for all custom types found
        if !enum_types.is_empty() {
            debug!(
                "[PostgreSQLMetadataProvider::get_detailed_columns] Found potential enum types: {:?}",
                enum_types
            );

            match self
                .get_enum_values_for_types(&enum_types, schema_name)
                .await
            {
                Ok(enum_map) => {
                    // Update columns with enum values
                    for column in &mut columns {
                        let base_type = column
                            .data_type
                            .split('(')
                            .next()
                            .unwrap_or(&column.data_type)
                            .trim();

                        if let Some(enum_values) = enum_map.get(base_type) {
                            column.enum_values = Some(enum_values.clone());
                            debug!(
                                "[PostgreSQLMetadataProvider::get_detailed_columns] Set enum values for column '{}' type '{}': {:?}",
                                column.name, base_type, enum_values
                            );
                        }
                    }
                }
                Err(e) => {
                    debug!(
                        "[PostgreSQLMetadataProvider::get_detailed_columns] Failed to fetch enum values: {}",
                        e
                    );
                    // Continue without enum values rather than failing the entire operation
                }
            }
        }

        Ok(columns)
    }

    /// Get index information for a table
    async fn get_table_indexes(
        &self,
        table: &str,
        schema: &str,
    ) -> Result<Vec<IndexInfo>, DatabaseError> {
        let rows = unnamed_query(
            r#"
            SELECT
                i.relname as index_name,
                CASE
                    WHEN ix.indisunique AND ix.indisprimary THEN 'PRIMARY KEY'
                    WHEN ix.indisunique THEN 'UNIQUE'
                    ELSE 'INDEX'
                END as index_type,
                ix.indisprimary as is_primary,
                ix.indisunique as is_unique,
                pg_get_expr(ix.indpred, ix.indrelid) as predicate,
                pg_get_indexdef(ix.indexrelid) as definition
            FROM pg_index ix
            INNER JOIN pg_class i ON i.oid = ix.indexrelid
            INNER JOIN pg_class t ON t.oid = ix.indrelid
            INNER JOIN pg_namespace n ON t.relnamespace = n.oid
            WHERE n.nspname = $1 AND t.relname = $2
            ORDER BY ix.indisprimary DESC, ix.indisunique DESC, i.relname
            "#,
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let indexes: Vec<IndexInfo> = rows
            .iter()
            .map(|row| IndexInfo {
                name: row.get::<String, _>("index_name"),
                index_type: row.get::<String, _>("index_type"),
                is_primary: row.get::<bool, _>("is_primary"),
                is_unique: row.get::<bool, _>("is_unique"),
                predicate: row.get::<Option<String>, _>("predicate"),
                definition: row.get::<String, _>("definition"),
                constraint_def: None,
            })
            .collect();

        Ok(indexes)
    }

    /// Get foreign key constraints for a table
    async fn get_table_foreign_keys(
        &self,
        table: &str,
        schema: &str,
    ) -> Result<Vec<ForeignKeyInfo>, DatabaseError> {
        let rows = unnamed_query(
            r#"
            SELECT
                c.conname as constraint_name,
                pg_get_constraintdef(c.oid) as definition
            FROM pg_constraint c
            INNER JOIN pg_class t ON c.conrelid = t.oid
            INNER JOIN pg_namespace n ON t.relnamespace = n.oid
            WHERE n.nspname = $1
              AND t.relname = $2
              AND c.contype = 'f'
            ORDER BY c.conname
            "#,
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let foreign_keys: Vec<ForeignKeyInfo> = rows
            .iter()
            .map(|row| ForeignKeyInfo {
                name: row.get::<String, _>("constraint_name"),
                definition: row.get::<String, _>("definition"),
            })
            .collect();

        Ok(foreign_keys)
    }

    /// Get check constraints for a table
    async fn get_table_check_constraints(
        &self,
        table: &str,
        schema: &str,
    ) -> Result<Vec<CheckConstraintInfo>, DatabaseError> {
        let rows = unnamed_query(
            r#"
            SELECT
                c.conname as constraint_name,
                pg_get_constraintdef(c.oid) as definition
            FROM pg_constraint c
            INNER JOIN pg_class t ON c.conrelid = t.oid
            INNER JOIN pg_namespace n ON t.relnamespace = n.oid
            WHERE n.nspname = $1
              AND t.relname = $2
              AND c.contype = 'c'
            ORDER BY c.conname
            "#,
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let check_constraints: Vec<CheckConstraintInfo> = rows
            .iter()
            .map(|row| CheckConstraintInfo {
                name: row.get::<String, _>("constraint_name"),
                definition: row.get::<String, _>("definition"),
            })
            .collect();

        Ok(check_constraints)
    }

    /// Get enum values for all enum types used in the table
    async fn get_enum_values_for_types(
        &self,
        enum_types: &[String],
        schema: &str,
    ) -> Result<std::collections::HashMap<String, Vec<String>>, DatabaseError> {
        use std::collections::HashMap;

        if enum_types.is_empty() {
            return Ok(HashMap::new());
        }

        debug!(
            "[PostgreSQLMetadataProvider::get_enum_values_for_types] Fetching enum values for types: {:?} in schema: {}",
            enum_types, schema
        );

        // Build query to get enum values for all the specified types
        let type_list = enum_types
            .iter()
            .map(|t| format!("'{t}'"))
            .collect::<Vec<_>>()
            .join(",");

        let query = format!(
            r#"
            SELECT
                t.typname as enum_name,
                e.enumlabel as enum_value
            FROM pg_type t
            JOIN pg_enum e ON t.oid = e.enumtypid
            JOIN pg_namespace n ON t.typnamespace = n.oid
            WHERE n.nspname = $1
              AND t.typname IN ({type_list})
            ORDER BY t.typname, e.enumsortorder
            "#
        );

        let rows = unnamed_query(&query)
            .bind(schema)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        let mut enum_map = HashMap::new();
        for row in rows {
            let enum_name: String = row.get("enum_name");
            let enum_value: String = row.get("enum_value");

            enum_map
                .entry(enum_name)
                .or_insert_with(Vec::new)
                .push(enum_value);
        }

        debug!(
            "[PostgreSQLMetadataProvider::get_enum_values_for_types] Found enum values for {} types",
            enum_map.len()
        );

        Ok(enum_map)
    }

    /// Get tables that reference this table (reverse foreign keys)
    async fn get_table_referenced_by(
        &self,
        table: &str,
        schema: &str,
    ) -> Result<Vec<ReferencedByInfo>, DatabaseError> {
        let rows = unnamed_query(
            r#"
            SELECT
                n.nspname as referencing_schema,
                t.relname as referencing_table,
                c.conname as constraint_name,
                pg_get_constraintdef(c.oid) as definition
            FROM pg_constraint c
            INNER JOIN pg_class t ON c.conrelid = t.oid
            INNER JOIN pg_namespace n ON t.relnamespace = n.oid
            INNER JOIN pg_class ref_t ON c.confrelid = ref_t.oid
            INNER JOIN pg_namespace ref_n ON ref_t.relnamespace = ref_n.oid
            WHERE ref_n.nspname = $1
              AND ref_t.relname = $2
              AND c.contype = 'f'
            ORDER BY n.nspname, t.relname, c.conname
            "#,
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let referenced_by: Vec<ReferencedByInfo> = rows
            .iter()
            .map(|row| ReferencedByInfo {
                schema: row.get::<String, _>("referencing_schema"),
                table: row.get::<String, _>("referencing_table"),
                constraint_name: row.get::<String, _>("constraint_name"),
                definition: row.get::<String, _>("definition"),
            })
            .collect();

        Ok(referenced_by)
    }
}

#[async_trait]
impl MetadataProvider for PostgreSQLMetadataProvider {
    async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
        debug!("[PostgreSQLMetadataProvider::get_schemas] Starting query");

        let rows = unnamed_query(
            r#"
            SELECT nspname as schema_name
            FROM pg_namespace
            WHERE nspname NOT LIKE 'pg_%'
              AND nspname NOT IN ('information_schema', 'pg_toast')
            ORDER BY nspname
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let schemas: Vec<String> = rows.iter().map(|row| row.get::<String, _>(0)).collect();

        debug!(
            "[PostgreSQLMetadataProvider::get_schemas] Found {} schemas",
            schemas.len()
        );
        Ok(schemas)
    }

    async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        debug!(
            "[PostgreSQLMetadataProvider::get_tables] Starting query for schema: {:?}",
            schema
        );

        let query = if let Some(schema_name) = schema {
            unnamed_query(
                r#"
                SELECT n.nspname as schema_name, c.relname as table_name
                FROM pg_class c
                INNER JOIN pg_namespace n ON c.relnamespace = n.oid
                WHERE c.relkind IN ('r', 'v', 'm', 'f', 'p')
                  AND n.nspname = $1
                ORDER BY c.relname
                "#,
            )
            .bind(schema_name)
        } else {
            unnamed_query(
                r#"
                SELECT n.nspname as schema_name, c.relname as table_name
                FROM pg_class c
                INNER JOIN pg_namespace n ON c.relnamespace = n.oid
                WHERE c.relkind IN ('r', 'v', 'm', 'f', 'p')
                  AND n.nspname NOT LIKE 'pg_%'
                  AND n.nspname NOT IN ('information_schema', 'pg_toast')
                ORDER BY n.nspname, c.relname
                "#,
            )
        };

        let rows = query.fetch_all(&self.pool).await.map_err(db_err)?;
        // A literal dot or quote inside an identifier would make the packed
        // `schema.table` string ambiguous for every consumer that re-splits
        // it, so quote such parts (matching db::metadata_table_parts).
        fn pack_part(part: &str) -> String {
            if part.contains('.') || part.contains('"') {
                format!("\"{}\"", part.replace('"', "\"\""))
            } else {
                part.to_string()
            }
        }
        let tables: Vec<String> = rows
            .iter()
            .map(|row| {
                let schema_name = row.get::<String, _>("schema_name");
                let table_name = row.get::<String, _>("table_name");
                if schema.is_none() && schema_name != "public" {
                    format!("{}.{}", pack_part(&schema_name), pack_part(&table_name))
                } else {
                    pack_part(&table_name)
                }
            })
            .collect();

        debug!(
            "[PostgreSQLMetadataProvider::get_tables] Found {} tables",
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
            "[PostgreSQLMetadataProvider::get_columns] Starting query for table: '{}', schema: {:?}",
            table, schema
        );

        let schema_name = schema.unwrap_or("public");

        let rows = unnamed_query(
            r#"
            SELECT a.attname as column_name
            FROM pg_attribute a
            INNER JOIN pg_class c ON a.attrelid = c.oid
            INNER JOIN pg_namespace n ON c.relnamespace = n.oid
            WHERE n.nspname = $1
              AND c.relname = $2
              AND a.attnum > 0
              AND NOT a.attisdropped
            ORDER BY a.attnum
            "#,
        )
        .bind(schema_name)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let columns: Vec<String> = rows.iter().map(|row| row.get::<String, _>(0)).collect();

        debug!(
            "[PostgreSQLMetadataProvider::get_columns] Found {} columns",
            columns.len()
        );
        Ok(columns)
    }

    async fn get_functions(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        debug!(
            "[PostgreSQLMetadataProvider::get_functions] Starting query for schema: {:?}",
            schema
        );

        let query = if let Some(schema_name) = schema {
            unnamed_query(
                r#"
                SELECT p.proname as routine_name
                FROM pg_proc p
                INNER JOIN pg_namespace n ON p.pronamespace = n.oid
                WHERE p.prokind = 'f'
                  AND n.nspname = $1
                ORDER BY p.proname
                "#,
            )
            .bind(schema_name)
        } else {
            unnamed_query(
                r#"
                SELECT p.proname as routine_name
                FROM pg_proc p
                INNER JOIN pg_namespace n ON p.pronamespace = n.oid
                WHERE p.prokind = 'f'
                  AND n.nspname NOT LIKE 'pg_%'
                  AND n.nspname NOT IN ('information_schema', 'pg_toast')
                ORDER BY n.nspname, p.proname
                "#,
            )
        };

        let rows = query.fetch_all(&self.pool).await.map_err(db_err)?;
        let functions: Vec<String> = rows.iter().map(|row| row.get::<String, _>(0)).collect();

        debug!(
            "[PostgreSQLMetadataProvider::get_functions] Found {} functions",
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
            "[PostgreSQLMetadataProvider::get_table_details] Starting query for table: '{}', schema: {:?}",
            table, schema
        );

        let schema_name = schema.unwrap_or("public");

        // Get basic table information and columns
        let columns = self.get_detailed_columns(table, Some(schema_name)).await?;

        // Get indexes
        let indexes = self.get_table_indexes(table, schema_name).await?;

        // Get foreign keys
        let foreign_keys = self.get_table_foreign_keys(table, schema_name).await?;

        // Get check constraints
        let check_constraints = self.get_table_check_constraints(table, schema_name).await?;

        // Get referenced by information
        let referenced_by = self.get_table_referenced_by(table, schema_name).await?;

        let table_details = TableDetails {
            name: table.to_string(),
            schema: schema_name.to_string(),
            full_name: format!("{schema_name}.{table}"),
            columns,
            indexes,
            check_constraints,
            foreign_keys,
            referenced_by,
            nested_field_details: std::collections::HashMap::new(),
        };

        debug!(
            "[PostgreSQLMetadataProvider::get_table_details] Successfully fetched details for table: '{}'",
            table
        );
        Ok(table_details)
    }

    fn supports_explain(&self) -> bool {
        true
    }

    fn default_schema(&self) -> Option<String> {
        Some("public".to_string())
    }
}

/// A `json`/`jsonb` value as the server sent it.
type RawJson = sqlx::types::Json<Box<serde_json::value::RawValue>>;

/// A JSON text made compact, numbers kept as written: never through
/// `serde_json::Value`, which turns `12345678901234567890123` into
/// `1.2345678901234568e+22` and `1.10` into `1.1`.
fn compact_json_text(text: &str) -> String {
    dbcrust_core::json_text::JsonNode::parse(text)
        .map(|json| json.to_string())
        .unwrap_or_else(|_| text.to_string())
}

/// A `json`/`jsonb` cell as compact JSON, numbers kept as written.
fn compact_json_cell(row: &PgRow, column_index: usize) -> Result<String, sqlx::Error> {
    let json = row.try_get::<RawJson, _>(column_index)?;
    Ok(compact_json_text(json.0.get()))
}

/// The undecorated text of a cell whose `display` text is a decoration of it,
/// read from the value itself (never from the display text): `json`/`jsonb`
/// as compact JSON, `vector`/`halfvec` as a JSON array of numbers, `sparsevec`
/// as pgvector's own text (`{1:0.5,3:2}/5`), PostGIS output as the GeoJSON (or
/// the hex WKB) the server sent. `None` when the display text is the value.
fn postgresql_machine_value(row: &PgRow, column_index: usize, display: &str) -> Option<String> {
    use sqlx::TypeInfo;

    let type_name = row.column(column_index).type_info().name().to_uppercase();
    let machine = match type_name.as_str() {
        "JSON" | "JSONB" => compact_json_cell(row, column_index).ok()?,
        "VECTOR" => {
            let vector = row.try_get::<pgvector::Vector, _>(column_index).ok()?;
            serde_json::to_string(vector.as_slice()).ok()?
        }
        "HALFVEC" => {
            let vector = row.try_get::<pgvector::HalfVector, _>(column_index).ok()?;
            let values: Vec<f32> = vector.as_slice().iter().map(|x| x.to_f32()).collect();
            serde_json::to_string(&values).ok()?
        }
        "SPARSEVEC" => {
            let vector = row
                .try_get::<pgvector::SparseVector, _>(column_index)
                .ok()?;
            let pairs: Vec<String> = vector
                .indices()
                .iter()
                .zip(vector.values())
                // pgvector's text form counts from 1
                .map(|(index, value)| format!("{}:{}", index + 1, value))
                .collect();
            format!("{{{}}}/{}", pairs.join(","), vector.dimensions())
        }
        "GEOMETRY" | "GEOGRAPHY" | "BOX2D" | "BOX3D" => {
            row.try_get::<String, _>(column_index).ok()?
        }
        _ => return None,
    };
    (machine != display).then_some(machine)
}

/// Format PostgreSQL complex values using appropriate display adapters
fn format_complex_postgresql_value(
    value: &str,
    detected_type: ComplexDataType,
) -> Result<String, DatabaseError> {
    let config = get_global_complex_config();

    match detected_type {
        ComplexDataType::Json => {
            if let Ok(adapter) = JsonDisplayAdapter::new(value.to_string()) {
                Ok(adapter.format(&config))
            } else {
                Ok(value.to_string())
            }
        }
        ComplexDataType::GeoJson => {
            if let Ok(adapter) = GeoJsonDisplayAdapter::new(value.to_string()) {
                Ok(adapter.format(&config))
            } else {
                Ok(value.to_string())
            }
        }
        ComplexDataType::Array => {
            // Parse PostgreSQL array format like {1,2,3} to Vec<String>
            let array_elements = parse_postgresql_array(value)?;
            let adapter = ArrayDisplayAdapter::new(array_elements);
            Ok(adapter.format(&config))
        }
        ComplexDataType::Vector => {
            // PostgreSQL vectors (pgvector) like [1,2,3] - parse as array
            let array_elements = parse_postgresql_vector(value)?;
            let adapter = ArrayDisplayAdapter::new(array_elements);
            Ok(adapter.format(&config))
        }
        _ => {
            // For Map and Tuple types, use default string representation
            Ok(value.to_string())
        }
    }
}

/// Parse PostgreSQL array format like {1,2,3} into Vec<String>
fn parse_postgresql_array(value: &str) -> Result<Vec<String>, DatabaseError> {
    if value.starts_with('{') && value.ends_with('}') {
        let inner = &value[1..value.len() - 1];
        if inner.is_empty() {
            return Ok(vec![]);
        }
        let elements: Vec<String> = inner
            .split(',')
            .map(|s| s.trim().trim_matches('"').to_string())
            .collect();
        Ok(elements)
    } else {
        Ok(vec![value.to_string()])
    }
}

/// Parse PostgreSQL vector format like [1,2,3] into Vec<String>
fn parse_postgresql_vector(value: &str) -> Result<Vec<String>, DatabaseError> {
    if value.starts_with('[') && value.ends_with(']') {
        let inner = &value[1..value.len() - 1];
        if inner.is_empty() {
            return Ok(vec![]);
        }
        let elements: Vec<String> = inner.split(',').map(|s| s.trim().to_string()).collect();
        Ok(elements)
    } else {
        Ok(vec![value.to_string()])
    }
}

/// Array elements in PostgreSQL's array text syntax, `None` being NULL:
/// `{a,NULL,"b c"}`. See [`quote_array_element`].
fn format_option_array_as_postgres<T: std::fmt::Display>(arr: &[Option<T>]) -> String {
    let elements: Vec<String> = arr
        .iter()
        .map(|element| match element {
            Some(value) => quote_array_element(&value.to_string(), ','),
            None => "NULL".to_string(),
        })
        .collect();
    format!("{{{}}}", elements.join(","))
}

/// State of the pinned per-session connection.
///
/// Interactive statements all run on ONE connection so that transactions
/// (`BEGIN`/`COMMIT`), `SET`, and temp tables behave like psql — previously
/// every statement grabbed a fresh pooled connection, silently scattering
/// session state across backends. Metadata/autocomplete queries keep using
/// the pool and never disturb the session.
struct SessionState {
    conn: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    backend_pid: Option<i32>,
    /// False while a statement is mid-flight. If a new statement starts and
    /// this is still false, the previous future was dropped mid-protocol and
    /// the connection must be discarded.
    clean: bool,
    /// A `BEGIN`/`START TRANSACTION`/`SAVEPOINT` was sent and no
    /// `COMMIT`/`ROLLBACK` since (by the statement's words)
    in_transaction: bool,
    /// The connection was discarded with a transaction open: the next
    /// statement is refused once, since running it on the new connection
    /// would silently autocommit
    lost_transaction: bool,
}

impl SessionState {
    fn discard(&mut self) {
        self.conn = None;
        self.backend_pid = None;
        if self.in_transaction {
            self.in_transaction = false;
            self.lost_transaction = true;
        }
    }
}

/// What the user is told when the session's connection was replaced with a
/// transaction open.
const LOST_TRANSACTION: &str = "the connection was replaced (a statement was interrupted or the \
server closed it), so the open transaction was rolled back and session settings were lost; \
the statement was not run. Start again with BEGIN";

enum CancelReason {
    Interrupted,
    TimedOut(std::time::Duration),
}

/// `sqlx::query` that never leaves a prepared statement on the connection.
///
/// With `statement_cache_capacity(0)` sqlx still gives every persistent
/// query a *named* server-side statement and never closes it (the cache that
/// would evict it is off), so a long session grew `pg_prepared_statements`
/// without bound. A non-persistent query uses the unnamed statement, which
/// the next Parse replaces. Every query of this driver goes through here.
fn unnamed_query(
    sql: &str,
) -> sqlx::query::Query<'static, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

/// "no binary output function available for type …", told by the function that
/// raised it (`array_send` for an array): the message follows the server's language.
fn has_no_binary_form(error: &dyn sqlx::error::DatabaseError) -> bool {
    error
        .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
        .is_some_and(|error| {
            error.code() == "42883"
                && matches!(
                    error.routine(),
                    Some("getTypeBinaryOutputInfo" | "array_send")
                )
        })
}

/// The rows of `sql`, in the text format when sqlx cannot describe their types.
///
/// sqlx 0.9.1 looks a type it does not know up in `pg_type` and fails on a
/// multirange (`typtype` = `m`, PostgreSQL 14+), so a table with such a column
/// could not be read at all. `fetch_all` decodes no cell of ours, hence a
/// column decode error can only be that lookup. It happens between preparing
/// and executing: the statement has not run, and running it as a simple query
/// (no type lookup, every cell already text) runs it once.
async fn fetch_all_or_text(
    conn: &mut sqlx::PgConnection,
    sql: &str,
) -> Result<Vec<PgRow>, sqlx::Error> {
    match unnamed_query(sql).fetch_all(&mut *conn).await {
        Err(sqlx::Error::ColumnDecode { index, source }) => {
            debug!("[PostgreSQL] type lookup failed ({index}: {source}), using the text format");
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .fetch_all(conn)
                .await
        }
        // `aclitem` and a few others have no binary form, so `SELECT * FROM
        // pg_class` failed. The server took the failed statement back, except
        // in a transaction, which it aborted: then the first error is the one
        // to report
        Err(sqlx::Error::Database(error)) if has_no_binary_form(&*error) => {
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .fetch_all(conn)
                .await
                .map_err(|_| sqlx::Error::Database(error))
        }
        result => result,
    }
}

/// Close the named statements sqlx prepared on `conn` (`sqlx_s_<n>`, only
/// `prepare` makes them now). A user's own `PREPARE` is never touched.
async fn close_sqlx_statements(conn: &mut sqlx::PgConnection) {
    let names: Vec<String> = match unnamed_query(
        "SELECT name FROM pg_prepared_statements WHERE name LIKE 'sqlx\\_s\\_%'",
    )
    .fetch_all(&mut *conn)
    .await
    {
        Ok(rows) => rows.iter().filter_map(|r| r.try_get(0).ok()).collect(),
        Err(_) => return,
    };
    for name in names {
        // a name from the server, quoted as an identifier
        let sql = format!("DEALLOCATE \"{}\"", name.replace('"', "\"\""));
        let _ = unnamed_query(&sql).execute(&mut *conn).await;
    }
}

/// PostgreSQL database client implementation
pub struct PostgreSQLClient {
    pool: PgPool,
    connection_info: ConnectionInfo,
    current_database: String,
    metadata_provider: PostgreSQLMetadataProvider,
    session: tokio::sync::Mutex<SessionState>,
}

/// `sslmode` and `sslrootcert` from the URL. An unknown `sslmode` is an error
/// naming the accepted values (it used to become `prefer` in silence, which
/// turns a typo like `verify_full` into an unverified connection); no value
/// keeps sqlx's default. A `sslrootcert` that cannot be read is an error here,
/// not a TLS failure at the first query.
fn apply_ssl_options(
    mut connect_options: sqlx::postgres::PgConnectOptions,
    options: &std::collections::HashMap<String, String>,
) -> Result<sqlx::postgres::PgConnectOptions, DatabaseError> {
    if let Some(sslmode) = options.get("sslmode") {
        let ssl_mode = match sslmode.as_str() {
            "disable" => sqlx::postgres::PgSslMode::Disable,
            "allow" => sqlx::postgres::PgSslMode::Allow,
            "prefer" => sqlx::postgres::PgSslMode::Prefer,
            "require" => sqlx::postgres::PgSslMode::Require,
            "verify-ca" => sqlx::postgres::PgSslMode::VerifyCa,
            "verify-full" => sqlx::postgres::PgSslMode::VerifyFull,
            other => {
                return Err(DatabaseError::ConnectionError(format!(
                    "unknown sslmode '{other}': use one of disable, allow, prefer, require, verify-ca, verify-full"
                )));
            }
        };
        connect_options = connect_options.ssl_mode(ssl_mode);
    }
    if options.get("sslrootcert").map(String::as_str) == Some("system") {
        // libpq 16: `system` is the system trust store, not a file. With no
        // `sslmode` given libpq then verifies the certificate and the host
        // name (verify-full); an explicit `sslmode` is kept as it is.
        if !options.contains_key("sslmode") {
            connect_options = connect_options.ssl_mode(sqlx::postgres::PgSslMode::VerifyFull);
        }
    } else if let Some(root_cert) = options.get("sslrootcert") {
        if let Err(e) = std::fs::File::open(root_cert) {
            return Err(DatabaseError::ConnectionError(format!(
                "cannot read sslrootcert '{root_cert}': {e}"
            )));
        }
        connect_options = connect_options.ssl_root_cert(root_cert);
    }
    Ok(connect_options)
}

impl PostgreSQLClient {
    pub async fn new(connection_info: ConnectionInfo) -> Result<Self, DatabaseError> {
        // Build PostgreSQL connection options
        // Broker connections never consult ~/.pgpass: the stored record is
        // the only credential source
        let mut connect_options = if is_hardened_connection(&connection_info.options) {
            sqlx::postgres::PgConnectOptions::new_without_pgpass()
        } else {
            sqlx::postgres::PgConnectOptions::new()
        };

        if let Some(ref host) = connection_info.host {
            // Resolve *.localhost to 127.0.0.1 for connection, but preserve original hostname
            // for proxy routing via application_name or other mechanisms
            let (connection_host, preserve_original) =
                if host == "localhost" || host.ends_with(".localhost") {
                    ("127.0.0.1", true)
                } else {
                    (host.as_str(), false)
                };

            connect_options = connect_options.host(connection_host);

            // If we resolved a *.localhost domain, preserve the original hostname
            // in the application_name so proxies can route based on it
            if preserve_original && host != "localhost" {
                // Get existing application name or use default
                let app_name = connection_info
                    .options
                    .get("application_name")
                    .map(|name| format!("{name} (host: {host})"))
                    .unwrap_or_else(|| format!("dbcrust (host: {host})"));
                connect_options = connect_options.application_name(&app_name);
            }
        }

        if let Some(port) = connection_info.port {
            connect_options = connect_options.port(port);
        } else if let Some(default_port) = connection_info.default_port() {
            connect_options = connect_options.port(default_port);
        }

        if let Some(ref username) = connection_info.username {
            connect_options = connect_options.username(username);
        }

        if let Some(ref password) = connection_info.password {
            connect_options = connect_options.password(password);
        }

        let database_name = connection_info
            .database
            .clone()
            .unwrap_or_else(|| "postgres".to_string());
        connect_options = connect_options.database(&database_name);

        // --read-only hardening at connect-options level so every pooled
        // connection starts its transactions read-only (server-enforced,
        // unlike the textual statement guard)
        let mut server_options: Vec<(String, String)> = Vec::new();
        if connection_read_only(&connection_info.options) {
            server_options.push(("default_transaction_read_only".into(), "on".into()));
        }
        // Server-side statement timeout (the credential broker's ceiling);
        // the CLI's own timeout is enforced client-side in fetch_all_session
        if let Some(secs) = connection_timeout_secs(&connection_info.options) {
            server_options.push(("statement_timeout".into(), (secs * 1000).to_string()));
        }
        if !server_options.is_empty() {
            connect_options = connect_options.options(server_options);
        }

        connect_options = apply_ssl_options(connect_options, &connection_info.options)?;

        // No cached prepared statements: the server refuses a cached one once
        // DDL changed the table it reads ("cached plan must not change result
        // type"), so a statement typed twice would fail the second time.
        // Without a cache sqlx uses unnamed statements, still one round trip.
        connect_options = connect_options.statement_cache_capacity(0);

        // Configure connection pool - don't connect yet for SSH tunnel scenarios
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .min_connections(0) // Don't pre-connect - wait for SSH tunnel
            .acquire_timeout(std::time::Duration::from_secs(15)) // Allow time for SSH tunnel establishment
            .idle_timeout(std::time::Duration::from_secs(300))
            .test_before_acquire(false) // Skip connection tests
            .connect_with(connect_options)
            .await
            .map_err(|e| DatabaseError::ConnectionError(ReadableError(e).to_string()))?;

        let metadata_provider = PostgreSQLMetadataProvider::new(pool.clone());

        Ok(Self {
            pool,
            connection_info,
            current_database: database_name,
            metadata_provider,
            session: tokio::sync::Mutex::new(SessionState {
                conn: None,
                backend_pid: None,
                clean: true,
                in_transaction: false,
                lost_transaction: false,
            }),
        })
    }

    /// Run `sql` on the pinned session connection, cancelling it server-side
    /// (`pg_cancel_backend`) when Ctrl-C is pressed or the configured query
    /// timeout elapses. Server-side cancellation lets the in-flight future
    /// complete normally (SQLSTATE 57014) instead of being dropped mid-
    /// protocol, so the session connection stays usable.
    async fn fetch_all_session(
        &self,
        sql: &str,
    ) -> Result<Vec<sqlx::postgres::PgRow>, DatabaseError> {
        let mut session = self.session.lock().await;

        // Discard a connection whose previous statement never completed —
        // its protocol state is unknown
        if !session.clean {
            debug!("[PostgreSQLClient] Discarding dirty session connection");
            session.discard();
        }
        if std::mem::take(&mut session.lost_transaction) {
            return Err(DatabaseError::QueryError(LOST_TRANSACTION.to_string()));
        }

        if session.conn.is_none() {
            let mut conn = self
                .pool
                .acquire()
                .await
                .map_err(|e| DatabaseError::ConnectionError(ReadableError(e).to_string()))?;
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .persistent(false)
                .fetch_one(&mut *conn)
                .await
                .map_err(|e| DatabaseError::ConnectionError(ReadableError(e).to_string()))?;
            debug!("[PostgreSQLClient] Pinned session connection (backend pid {pid})");
            session.conn = Some(conn);
            session.backend_pid = Some(pid);
        }

        let backend_pid = session.backend_pid.unwrap_or_default();
        // Take the connection out for the duration of the statement; it is
        // only put back once the statement completes with a synchronized
        // protocol state. clean=false marks the in-flight window.
        session.clean = false;
        let mut conn = session.conn.take().ok_or_else(|| {
            DatabaseError::ConnectionError("session connection unavailable".to_string())
        })?;

        let interrupt = interrupt_flag();
        let timeout = query_timeout();
        let deadline = timeout.map(|t| tokio::time::Instant::now() + t);

        let mut cancel_reason: Option<CancelReason> = None;
        let mut grace_deadline: Option<tokio::time::Instant> = None;
        let mut cancel_expired = false;

        let result = {
            let query_fut = fetch_all_or_text(&mut conn, sql);
            tokio::pin!(query_fut);

            loop {
                tokio::select! {
                    res = &mut query_fut => break res,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                        let now = tokio::time::Instant::now();
                        if let Some(grace) = grace_deadline {
                            if now >= grace {
                                // The cancel request was ignored; abandon the
                                // statement (conn is dropped below instead of
                                // being put back)
                                cancel_expired = true;
                                break Err(sqlx::Error::WorkerCrashed);
                            }
                            continue;
                        }
                        let interrupted =
                            interrupt.load(std::sync::atomic::Ordering::Relaxed);
                        let timed_out = deadline.is_some_and(|d| now >= d);
                        if interrupted || timed_out {
                            cancel_reason = Some(if interrupted {
                                CancelReason::Interrupted
                            } else {
                                CancelReason::TimedOut(timeout.unwrap_or_default())
                            });
                            // Best-effort server-side cancel from a separate
                            // pool connection; the pinned query then completes
                            // with SQLSTATE 57014 and the protocol stays clean
                            // Bounded: with an exhausted pool the cancel
                            // request itself could otherwise wait for the
                            // acquire timeout before the grace period starts
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(3),
                                unnamed_query("SELECT pg_cancel_backend($1)")
                                    .bind(backend_pid)
                                    .execute(&self.pool),
                            )
                            .await;
                            grace_deadline =
                                Some(now + std::time::Duration::from_secs(5));
                        }
                    }
                }
            }
        };

        if cancel_expired {
            // conn is dropped here in unknown protocol state; the next
            // statement pins a fresh one
            let had_transaction = session.in_transaction;
            session.discard();
            return Err(DatabaseError::QueryError(format!(
                "Query did not respond to cancellation; the session connection was discarded{}",
                if had_transaction {
                    " and its open transaction was rolled back"
                } else {
                    ""
                }
            )));
        }

        match result {
            Ok(rows) => {
                session.clean = true;
                session.conn = Some(conn);
                if let Some(open) = dbcrust_core::sql_buffer::transaction_effect(sql) {
                    session.in_transaction = open;
                }
                Ok(rows)
            }
            Err(e) => {
                // A server-reported error leaves the protocol synchronized so
                // the connection can be reused; io/protocol-level failures
                // mean it must be discarded
                if matches!(e, sqlx::Error::Database(_)) {
                    session.clean = true;
                    session.conn = Some(conn);
                } else {
                    session.discard();
                }

                let was_cancelled = matches!(
                    &e,
                    sqlx::Error::Database(db) if db.code().as_deref() == Some("57014")
                );
                match (was_cancelled, cancel_reason) {
                    (true, Some(CancelReason::Interrupted)) => {
                        Err(DatabaseError::QueryError("Query cancelled".to_string()))
                    }
                    (true, Some(CancelReason::TimedOut(t))) => {
                        Err(DatabaseError::Timeout(format!(
                            "Query timed out after {} seconds (query_timeout_seconds)",
                            t.as_secs()
                        )))
                    }
                    _ => Err(DatabaseError::QueryError(ReadableError(e).to_string())),
                }
            }
        }
    }

    /// Format PostgreSQL EXPLAIN JSON output for better readability
    async fn format_explain_output(
        &self,
        raw_results: Vec<Vec<String>>,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[PostgreSQLClient::format_explain_output] Formatting PostgreSQL EXPLAIN output");

        if raw_results.is_empty() {
            return Ok(vec![vec!["No query plan available".to_string()]]);
        }

        let mut formatted_results = Vec::new();
        formatted_results.push(vec!["PostgreSQL Query Plan".to_string()]);
        formatted_results.push(vec!["".to_string()]);

        // Process each row (usually just one row for JSON format)
        // Skip the first row which contains column headers
        for (i, row) in raw_results.iter().enumerate() {
            if i == 0 {
                // Skip header row
                continue;
            }

            let json_str = &row[0];
            debug!(
                "[PostgreSQLClient::format_explain_output] Attempting to parse JSON: {}",
                json_str
            );

            // Parse JSON
            match serde_json::from_str::<serde_json::Value>(json_str) {
                Ok(json) => {
                    // Use performance analyzer to get metrics
                    let performance_metrics = PerformanceAnalyzer::analyze_postgresql_plan(&json);

                    // Add performance summary header
                    let performance_summary =
                        PerformanceAnalyzer::format_metrics_with_colors(&performance_metrics);
                    for line in performance_summary {
                        formatted_results.push(vec![line]);
                    }

                    formatted_results.push(vec!["".to_string()]);
                    formatted_results.push(vec![
                        "💡 Use \\ecopy to copy the raw JSON plan to clipboard".to_string(),
                    ]);
                }
                Err(e) => {
                    debug!(
                        "[PostgreSQLClient::format_explain_output] JSON parse error: {}",
                        e
                    );
                    formatted_results.push(vec![format!("JSON Parse Error: {}", e)]);
                    formatted_results.push(vec![json_str.clone()]);
                }
            }
        }

        if formatted_results.len() <= 2 {
            formatted_results.push(vec!["No query plan information available".to_string()]);
        }

        Ok(formatted_results)
    }

    /// Format PostgreSQL value to string without display adapters (for raw JSON)
    fn format_raw_value(&self, row: &PgRow, column_index: usize) -> Result<String, DatabaseError> {
        use sqlx::TypeInfo;

        let column = row.column(column_index);
        let type_name = column.type_info().name();
        let type_name_upper = type_name.to_uppercase();

        debug!(
            "[PostgreSQL] Processing type '{}' for raw value (normalized: '{}')",
            type_name, type_name_upper
        );

        // Handle NULL values first
        if let Ok(value) = row.try_get::<Option<String>, _>(column_index) {
            if value.is_none() {
                return Ok("".to_string());
            }
        }

        // For JSON types, return raw JSON without display formatting
        if matches!(type_name_upper.as_str(), "JSON" | "JSONB") {
            return compact_json_cell(row, column_index)
                .map_err(|e| DatabaseError::QueryError(e.to_string()));
        }

        // For other types, use the regular formatting function
        format_postgresql_value(row, column_index)
    }

    /// Execute a query and return raw values without display formatting (for EXPLAIN JSON)
    async fn execute_query_raw_json(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        debug!("[PostgreSQLClient::execute_query_raw_json] Executing query for raw JSON");

        // Session connection (EXPLAIN must observe the session's SET state)
        // with Ctrl-C/timeout cancellation
        let rows = self.fetch_all_session(sql).await?;

        if rows.is_empty() {
            return Ok(vec![]);
        }

        let mut results = Vec::new();

        // Get column names from the first row
        let first_row = &rows[0];
        let column_names: Vec<String> = (0..first_row.len())
            .map(|i| first_row.column(i).name().to_string())
            .collect();

        results.push(column_names);

        // Convert rows to strings WITHOUT display formatting for JSON
        for row in rows {
            let mut string_row = Vec::new();
            for i in 0..row.len() {
                // For EXPLAIN queries, we need raw JSON, not formatted display
                let value = self.format_raw_value(&row, i)?;
                string_row.push(value);
            }
            results.push(string_row);
        }

        debug!(
            "[PostgreSQLClient::execute_query_raw_json] Query completed with {} rows",
            results.len() - 1
        );
        Ok(results)
    }

    /// Shared row building for `execute_query`/`execute_query_structured`:
    /// a data cell is `None` exactly when the database value is SQL NULL.
    /// The columns `sql` would return, from a Parse/Describe on the pinned
    /// session connection (the statement is not run; the session's own
    /// temp tables and search_path apply). Empty when it has none or the
    /// server cannot say.
    async fn described_columns(&self, sql: &str) -> Vec<String> {
        use sqlx::{Executor, Statement};
        // An error would abort an open transaction: only a statement that can
        // answer with rows is described (DDL and plain DML never are)
        if !dbcrust_core::sql_buffer::statement_may_return_rows(sql) {
            return Vec::new();
        }
        let mut session = self.session.lock().await;
        if !session.clean {
            return Vec::new();
        }
        let Some(conn) = session.conn.as_mut() else {
            return Vec::new();
        };
        let described = (&mut **conn)
            .prepare(sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(sql)))
            .await;
        // `prepare` makes a named statement whatever the cache says
        // (sqlx has no non-persistent prepare): close what it left
        close_sqlx_statements(conn).await;
        match described {
            Ok(statement) => statement
                .columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect(),
            Err(error) => {
                debug!(
                    "[PostgreSQLClient] describe failed, no columns for the empty result: {error}"
                );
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
    /// a decoration of a value (JSON, vectors, GeoJSON): the text is that
    /// value undecorated and complete.
    async fn execute_query_cells(
        &self,
        sql: &str,
    ) -> Result<(StructuredQueryResult, Vec<(usize, usize, String)>), DatabaseError> {
        debug!("[PostgreSQLClient::execute_query] Executing query");

        // Pinned session connection (transactions/SET/temp tables persist
        // across statements) with Ctrl-C/timeout cancellation
        let rows = self.fetch_all_session(sql).await?;

        if rows.is_empty() {
            // No row: the columns of a SELECT still exist, a statement without
            // a result set (DDL, INSERT) has none
            let empty = StructuredQueryResult {
                columns: self.described_columns(sql).await,
                rows: Vec::new(),
            };
            return Ok((empty, Vec::new()));
        }

        // Get column names from the first row
        let first_row = &rows[0];
        let columns: Vec<String> = (0..first_row.len())
            .map(|i| first_row.column(i).name().to_string())
            .collect();

        // Convert rows to strings, keeping SQL NULL distinct from "" —
        // NULL-ness is decided from the raw value, never from the formatted
        // string (JSON/GeoJSON adapters and friends only see non-NULL cells)
        let mut structured_rows = Vec::with_capacity(rows.len());
        let mut machine_cells = Vec::new();
        for (row_index, row) in rows.into_iter().enumerate() {
            let mut structured_row = Vec::with_capacity(row.len());
            for i in 0..row.len() {
                if postgresql_value_is_null(&row, i) {
                    structured_row.push(None);
                    continue;
                }
                // A cell that cannot be decoded is an error that names the
                // column and its type; no placeholder is ever returned as data
                let value = format_postgresql_value(&row, i).map_err(|e| {
                    DatabaseError::QueryError(undecodable_cell_message(
                        row.column(i).name(),
                        row.column(i).type_info().name(),
                        &e.to_string(),
                    ))
                })?;
                if let Some(machine) = postgresql_machine_value(&row, i, &value) {
                    machine_cells.push((row_index, i, machine));
                }
                structured_row.push(Some(value));
            }
            structured_rows.push(structured_row);
        }

        debug!(
            "[PostgreSQLClient::execute_query] Query completed with {} rows",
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
impl DatabaseClient for PostgreSQLClient {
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
        debug!("[PostgreSQLClient::test_query] Testing query for validation");
        // For PostgreSQL, we can use EXPLAIN to validate query syntax without executing it
        let explain_sql = format!("EXPLAIN {sql}");
        let timeout_duration = std::time::Duration::from_secs(10); // Shorter timeout for tests

        match tokio::time::timeout(
            timeout_duration,
            unnamed_query(&explain_sql).fetch_all(&self.pool),
        )
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(DatabaseError::QueryError(format!(
                "Query validation failed: {}",
                ReadableError(e)
            ))),
            Err(_) => Err(DatabaseError::QueryError(
                "Query validation timed out".to_string(),
            )),
        }
    }

    async fn explain_query(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        let explain_sql = format!("EXPLAIN (FORMAT JSON) {sql}");
        let raw_results = self.execute_query_raw_json(&explain_sql).await?;
        self.format_explain_output(raw_results).await
    }

    async fn explain_query_raw(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        let explain_sql = format!("EXPLAIN (FORMAT JSON) {sql}");
        self.execute_query_raw_json(&explain_sql).await
    }

    async fn explain_analyze_query_raw(
        &self,
        sql: &str,
    ) -> Result<Vec<Vec<String>>, DatabaseError> {
        let explain_sql = format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {sql}");
        self.execute_query_raw_json(&explain_sql).await
    }

    async fn list_databases(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
        let query = r#"
            SELECT
                d.datname AS "Name",
                pg_get_userbyid(d.datdba) AS "Owner",
                pg_encoding_to_char(d.encoding) AS "Encoding",
                CASE WHEN d.datcollate = d.datctype THEN d.datcollate ELSE d.datcollate || '/' || d.datctype END AS "Collate",
                pg_size_pretty(pg_database_size(d.datname)) AS "Size"
            FROM
                pg_database d
            WHERE
                d.datistemplate = false
            ORDER BY
                d.datname
        "#;

        self.execute_query(query).await
    }

    async fn connect_to_database(&mut self, database: &str) -> Result<(), DatabaseError> {
        // Create new connection info with updated database
        let mut new_connection_info = self.connection_info.clone();
        new_connection_info.database = Some(database.to_string());

        // Create new client with the updated connection
        let new_client = PostgreSQLClient::new(new_connection_info).await?;

        // Replace current connection
        *self = new_client;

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
        (unnamed_query("SELECT 1").fetch_one(&self.pool).await).is_ok()
    }

    async fn close(&mut self) -> Result<(), DatabaseError> {
        self.pool.close().await;
        Ok(())
    }

    async fn get_server_info(&self) -> Result<ServerInfo, DatabaseError> {
        debug!("[PostgreSQLClient::get_server_info] Fetching server version information");

        // Query PostgreSQL version
        let version_query = "SELECT version()";
        let version_row = unnamed_query(version_query)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| {
                DatabaseError::QueryError(format!(
                    "Failed to get PostgreSQL version: {}",
                    ReadableError(e)
                ))
            })?;

        let version_string: String = version_row.get(0);
        debug!(
            "[PostgreSQLClient::get_server_info] Raw version string: {}",
            version_string
        );

        // Create ServerInfo for PostgreSQL
        let mut server_info = ServerInfo::postgresql(version_string);

        // Add any additional PostgreSQL-specific information
        server_info.additional_info.insert(
            "current_database".to_string(),
            self.current_database.clone(),
        );

        // Try to get additional server information (non-critical, don't fail if these queries fail)
        if let Ok(uptime_row) = unnamed_query(
            "SELECT EXTRACT(EPOCH FROM (now() - pg_postmaster_start_time())) AS uptime_seconds",
        )
        .fetch_one(&self.pool)
        .await
        {
            if let Ok(uptime_seconds) = uptime_row.try_get::<f64, _>(0) {
                let uptime_days = (uptime_seconds / 86400.0).floor() as i32;
                server_info
                    .additional_info
                    .insert("uptime_days".to_string(), uptime_days.to_string());
            }
        }

        if let Ok(settings_row) =
            unnamed_query("SELECT setting FROM pg_settings WHERE name = 'max_connections'")
                .fetch_one(&self.pool)
                .await
        {
            if let Ok(max_connections) = settings_row.try_get::<String, _>(0) {
                server_info
                    .additional_info
                    .insert("max_connections".to_string(), max_connections);
            }
        }

        debug!("[PostgreSQLClient::get_server_info] Server info retrieved successfully");
        Ok(server_info)
    }
}

/// Format PostgreSQL INTERVAL from its components (microseconds, days, months)
/// This is a pure function that can be tested independently
fn format_interval_components(microseconds: i64, days: i32, months: i32) -> String {
    let mut parts = Vec::new();

    // Handle years and months
    if months != 0 {
        let years = months / 12;
        let remaining_months = months % 12;
        if years != 0 {
            parts.push(format!(
                "{} {}",
                years,
                if years.abs() == 1 { "year" } else { "years" }
            ));
        }
        if remaining_months != 0 {
            parts.push(format!(
                "{} {}",
                remaining_months,
                if remaining_months.abs() == 1 {
                    "mon"
                } else {
                    "mons"
                }
            ));
        }
    }

    // Handle days
    if days != 0 {
        parts.push(format!(
            "{} {}",
            days,
            if days.abs() == 1 { "day" } else { "days" }
        ));
    }

    // Handle time component (microseconds)
    if microseconds != 0 || parts.is_empty() {
        let is_negative = microseconds < 0;
        let abs_microseconds = microseconds.abs();
        let total_seconds = abs_microseconds / 1_000_000;
        let remaining_micros = abs_microseconds % 1_000_000;

        let hours = total_seconds / 3600;
        let minutes = (total_seconds % 3600) / 60;
        let seconds = total_seconds % 60;

        let sign = if is_negative { "-" } else { "" };

        if remaining_micros > 0 {
            // Format with fractional seconds
            let frac = format!("{:06}", remaining_micros);
            let frac_trimmed = frac.trim_end_matches('0');
            parts.push(format!(
                "{}{:02}:{:02}:{:02}.{}",
                sign, hours, minutes, seconds, frac_trimmed
            ));
        } else if hours != 0 || minutes != 0 || seconds != 0 || parts.is_empty() {
            parts.push(format!(
                "{}{:02}:{:02}:{:02}",
                sign, hours, minutes, seconds
            ));
        }
    }

    parts.join(" ")
}

/// Decode PostgreSQL INTERVAL type from raw binary format
/// PostgreSQL sends INTERVAL as 16 bytes in binary protocol:
/// - 8 bytes: microseconds (i64, big-endian)
/// - 4 bytes: days (i32, big-endian)
/// - 4 bytes: months (i32, big-endian)
fn decode_postgresql_interval(row: &PgRow, column_index: usize) -> Result<String, DatabaseError> {
    use sqlx::ValueRef;

    match row.try_get_raw(column_index) {
        Ok(value_ref) => {
            if value_ref.is_null() {
                return Ok(String::new());
            }

            // Try to get raw bytes
            match value_ref.as_bytes() {
                Ok(bytes) if bytes.len() == 16 => {
                    // Parse the 16-byte interval format
                    let microseconds =
                        i64::from_be_bytes(bytes[0..8].try_into().unwrap_or([0u8; 8]));
                    let days = i32::from_be_bytes(bytes[8..12].try_into().unwrap_or([0u8; 4]));
                    let months = i32::from_be_bytes(bytes[12..16].try_into().unwrap_or([0u8; 4]));

                    Ok(format_interval_components(microseconds, days, months))
                }
                Ok(_bytes) => {
                    // Not the expected 16-byte format, fall back to string representation
                    value_ref
                        .as_str()
                        .map(|s| s.to_string())
                        .or_else(|_| Ok("(interval)".to_string()))
                }
                Err(_) => {
                    // Try string representation as fallback
                    value_ref.as_str().map(|s| s.to_string()).map_err(|e| {
                        DatabaseError::QueryError(format!("Failed to decode INTERVAL: {e}"))
                    })
                }
            }
        }
        Err(e) => Err(DatabaseError::QueryError(format!(
            "Failed to get INTERVAL value: {e}"
        ))),
    }
}

/// Handle custom PostgreSQL types (enums, composite types, domains) using raw value access
fn handle_custom_postgresql_type(
    row: &PgRow,
    column_index: usize,
    type_name: &str,
) -> Result<String, DatabaseError> {
    use sqlx::ValueRef;

    debug!(
        "[PostgreSQL] Attempting to handle custom type '{}' using raw value approach",
        type_name
    );

    // Try to get raw value reference
    match row.try_get_raw(column_index) {
        Ok(value_ref) => {
            // Check if value is NULL
            if value_ref.is_null() {
                debug!("[PostgreSQL] Custom type '{}' value is NULL", type_name);
                return Ok("".to_string());
            }

            // An array in the binary format is a header and length-prefixed
            // elements, never text: decoded by its dimensions, and shown as
            // PostgreSQL shows it
            if type_name.ends_with("[]") && value_ref.format() == PgValueFormat::Binary {
                let bytes = value_ref.as_bytes().map_err(|e| {
                    DatabaseError::QueryError(format!(
                        "Failed to get raw bytes for array type '{type_name}': {e}"
                    ))
                })?;
                let element = match row
                    .columns()
                    .get(column_index)
                    .map(|c| c.type_info().kind())
                {
                    Some(sqlx::postgres::PgTypeKind::Array(element)) => Some(element),
                    _ => None,
                };
                return format_binary_array_of(bytes, element).map_err(|message| {
                    DatabaseError::QueryError(format!(
                        "Cannot decode a value of type {type_name}: {message}"
                    ))
                });
            }

            if let Some(text) = decode_binary_cell(row, column_index) {
                return Ok(text);
            }

            // A type with no decoder here. Many extension types send their
            // text; the rest are shown as hex, never as unreadable characters
            let bytes = value_ref.as_bytes().map_err(|e| {
                DatabaseError::QueryError(format!(
                    "Failed to get raw bytes for custom type '{type_name}': {e}"
                ))
            })?;
            let printable = |text: &&str| {
                !text
                    .chars()
                    .any(|c| c.is_control() && !text_form::is_space(c))
            };
            Ok(match std::str::from_utf8(bytes).ok().filter(printable) {
                Some(text) => text.to_string(),
                None => format!("\\x{}", hex::encode(bytes)),
            })
        }
        Err(e) => Err(DatabaseError::QueryError(format!(
            "Failed to get raw value for custom type '{type_name}': {e}"
        ))),
    }
}

/// Whether the raw database value at `column_index` is SQL NULL.
///
/// Every NULL path in [`format_postgresql_value`] renders NULL as the legacy
/// `""` sentinel (the `Option<String>` guard for scalar types, the
/// `Ok(None)` whole-NULL-array branches, and the raw-value NULL checks in
/// [`handle_custom_postgresql_type`] / [`decode_postgresql_interval`]); this
/// lets callers make the same decision from the raw value before formatting.
fn postgresql_value_is_null(row: &PgRow, column_index: usize) -> bool {
    use sqlx::ValueRef;

    row.try_get_raw(column_index)
        .map(|value_ref| value_ref.is_null())
        .unwrap_or(false)
}

/// Whether the cell came in the text format (see [`fetch_all_or_text`]).
fn postgresql_value_is_text(row: &PgRow, column_index: usize) -> bool {
    row.try_get_raw(column_index)
        .is_ok_and(|value_ref| value_ref.format() == PgValueFormat::Text)
}

/// The message for a cell the driver cannot decode.
fn undecodable_cell_message(column: &str, type_name: &str, cause: &str) -> String {
    format!("Cannot decode column '{column}' (type {type_name}): {cause}")
}

/// An `INET`/`CIDR` value as PostgreSQL prints it: a `cidr` always shows its
/// prefix, an `inet` leaves out the prefix of a single host (`/32`, `/128`).
fn format_network(network: IpNetwork, is_cidr: bool) -> String {
    let host_prefix = match network {
        IpNetwork::V4(_) => 32,
        IpNetwork::V6(_) => 128,
    };
    if !is_cidr && network.prefix() == host_prefix {
        network.ip().to_string()
    } else {
        network.to_string()
    }
}

/// A `TIMETZ[]` cell: PostgreSQL's own text form, or the binary array
/// decoded element by element.
fn format_timetz_array_cell(row: &PgRow, column_index: usize) -> Result<String, DatabaseError> {
    use sqlx::ValueRef;

    let raw = row
        .try_get_raw(column_index)
        .map_err(|e| DatabaseError::QueryError(e.to_string()))?;
    if raw.is_null() {
        return Ok(String::new());
    }
    match raw.format() {
        PgValueFormat::Text => raw
            .as_str()
            .map(str::to_string)
            .map_err(|e| DatabaseError::QueryError(e.to_string())),
        PgValueFormat::Binary => {
            let bytes = raw
                .as_bytes()
                .map_err(|e| DatabaseError::QueryError(e.to_string()))?;
            format_timetz_array_binary(bytes).map_err(DatabaseError::QueryError)
        }
    }
}

/// Binary array: `ndim`, a has-null flag, the element type, `(length,
/// lower bound)` per dimension, then each element as a length (`-1` = NULL)
/// and its bytes. Printed the way PostgreSQL prints it: `{a,NULL,b}`,
/// nested braces for more than one dimension.
fn format_timetz_array_binary(bytes: &[u8]) -> Result<String, String> {
    fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Result<&'a [u8], String> {
        let end = at
            .checked_add(n)
            .filter(|end| *end <= bytes.len())
            .ok_or("TIMETZ[] value is truncated")?;
        let slice = &bytes[*at..end];
        *at = end;
        Ok(slice)
    }
    fn int(bytes: &[u8], at: &mut usize) -> Result<i32, String> {
        let raw = take(bytes, at, 4)?;
        Ok(i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }
    fn render(
        bytes: &[u8],
        at: &mut usize,
        dims: &[usize],
        out: &mut String,
    ) -> Result<(), String> {
        out.push('{');
        for index in 0..dims[0] {
            if index > 0 {
                out.push(',');
            }
            if dims.len() > 1 {
                render(bytes, at, &dims[1..], out)?;
                continue;
            }
            match int(bytes, at)? {
                -1 => out.push_str("NULL"),
                length if length >= 0 => {
                    out.push_str(&format_timetz_binary(take(bytes, at, length as usize)?)?)
                }
                length => return Err(format!("TIMETZ[] element length {length} is invalid")),
            }
        }
        out.push('}');
        Ok(())
    }

    let mut at = 0;
    let dimensions = int(bytes, &mut at)?;
    let _has_null = int(bytes, &mut at)?;
    let _element_type = int(bytes, &mut at)?;
    if dimensions == 0 {
        return Ok("{}".to_string());
    }
    let dimensions = usize::try_from(dimensions)
        .ok()
        .filter(|n| (1..=6).contains(n))
        .ok_or_else(|| format!("TIMETZ[] has {dimensions} dimensions"))?;
    let mut dims = Vec::with_capacity(dimensions);
    for _ in 0..dimensions {
        let length = int(bytes, &mut at)?;
        let _lower_bound = int(bytes, &mut at)?;
        dims.push(
            usize::try_from(length)
                .map_err(|_| format!("TIMETZ[] dimension {length} is invalid"))?,
        );
    }
    if dims.contains(&0) {
        return Ok("{}".to_string());
    }
    let mut out = String::new();
    render(bytes, &mut at, &dims, &mut out)?;
    Ok(out)
}

/// One element of an array in PostgreSQL's array text syntax: quoted when it
/// is empty, says `NULL`, or holds the delimiter, a brace, quote, backslash or
/// whitespace.
fn quote_array_element(text: &str, delimiter: char) -> String {
    if text.is_empty()
        || text.eq_ignore_ascii_case("null")
        || text.contains([delimiter, '"', '{', '}', '\\'])
        || text.contains(text_form::is_space)
    {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        text.to_string()
    }
}

/// `NUMERIC` in the binary format: base-10000 digits, a weight, a sign and the
/// display scale.
fn format_numeric_binary(bytes: &[u8]) -> Result<String, String> {
    let short = || "NUMERIC value is truncated".to_string();
    if bytes.len() < 8 {
        return Err(short());
    }
    let short_at = |at: usize| i16::from_be_bytes([bytes[at], bytes[at + 1]]);
    let digit_count = usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
    let weight = i32::from(short_at(2));
    let sign = u16::from_be_bytes([bytes[4], bytes[5]]);
    let scale = usize::from(u16::from_be_bytes([bytes[6], bytes[7]]));
    match sign {
        0xC000 => return Ok("NaN".to_string()),
        0xD000 => return Ok("Infinity".to_string()),
        0xF000 => return Ok("-Infinity".to_string()),
        _ => {}
    }
    if bytes.len() < 8 + digit_count * 2 {
        return Err(short());
    }
    let digit = |index: i32| -> u16 {
        usize::try_from(index)
            .ok()
            .filter(|index| *index < digit_count)
            .map_or(0, |index| short_at(8 + index * 2) as u16)
    };
    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }
    if weight < 0 {
        out.push('0');
    } else {
        for index in 0..=weight {
            if index == 0 {
                out.push_str(&digit(index).to_string());
            } else {
                out.push_str(&format!("{:04}", digit(index)));
            }
        }
    }
    if scale > 0 {
        out.push('.');
        let mut fraction = String::new();
        let mut index = weight + 1;
        while fraction.len() < scale {
            fraction.push_str(&format!("{:04}", digit(index)));
            index += 1;
        }
        fraction.truncate(scale);
        out.push_str(&fraction);
    }
    Ok(out)
}

/// The array types of PostgreSQL's own types (`SELECT oid FROM pg_type WHERE
/// typcategory = 'A'`). A field of an anonymous record names only its OID; the
/// array in it names its element type.
const BUILT_IN_ARRAYS: [u32; 69] = [
    143, 199, 271, 629, 651, 719, 775, 791, 1000, 1001, 1002, 1003, 1005, 1006, 1007, 1008, 1009,
    1010, 1011, 1012, 1013, 1014, 1015, 1016, 1017, 1018, 1019, 1020, 1021, 1022, 1027, 1028, 1040,
    1041, 1115, 1182, 1183, 1185, 1187, 1231, 1270, 1561, 1563, 2201, 2207, 2208, 2209, 2210, 2211,
    2287, 2949, 2951, 3221, 3643, 3645, 3735, 3770, 3807, 3905, 3907, 3909, 3911, 3913, 3927, 4073,
    4090, 4097, 4192, 5039,
];

/// One element of a binary array, by the element type's OID. `None` for a
/// type that has no decoder here.
fn format_binary_element(oid: u32, bytes: &[u8]) -> Option<Result<String, String>> {
    let wrong = |what: &str| format!("{what} element has {} bytes", bytes.len());
    Some(match oid {
        16 => match bytes {
            [b] => Ok(if *b == 0 { "f" } else { "t" }.to_string()),
            _ => Err(wrong("BOOL")),
        },
        21 => <[u8; 2]>::try_from(bytes)
            .map(|b| i16::from_be_bytes(b).to_string())
            .map_err(|_| wrong("INT2")),
        23 => <[u8; 4]>::try_from(bytes)
            .map(|b| i32::from_be_bytes(b).to_string())
            .map_err(|_| wrong("INT4")),
        26 => <[u8; 4]>::try_from(bytes)
            .map(|b| u32::from_be_bytes(b).to_string())
            .map_err(|_| wrong("OID")),
        20 => <[u8; 8]>::try_from(bytes)
            .map(|b| i64::from_be_bytes(b).to_string())
            .map_err(|_| wrong("INT8")),
        700 => <[u8; 4]>::try_from(bytes)
            .map(|b| f32::from_be_bytes(b).to_string())
            .map_err(|_| wrong("FLOAT4")),
        701 => <[u8; 8]>::try_from(bytes)
            .map(|b| f64::from_be_bytes(b).to_string())
            .map_err(|_| wrong("FLOAT8")),
        1700 => format_numeric_binary(bytes),
        // TEXT, VARCHAR, BPCHAR, NAME, "char", JSON, XML, and a literal whose
        // type was never decided (`unknown`), REFCURSOR
        18 | 19 | 25 | 114 | 142 | 705 | 1042 | 1043 | 1790 => std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|_| "text element is not valid UTF-8".to_string()),
        3802 => match bytes {
            // JSONB: a version byte, then the JSON text
            [1, rest @ ..] => std::str::from_utf8(rest)
                .map(str::to_string)
                .map_err(|_| "JSONB element is not valid UTF-8".to_string()),
            _ => Err(wrong("JSONB")),
        },
        17 => Ok(format!("\\x{}", hex::encode(bytes))),
        2950 => {
            if bytes.len() == 16 {
                let hex = hex::encode(bytes);
                Ok(format!(
                    "{}-{}-{}-{}-{}",
                    &hex[0..8],
                    &hex[8..12],
                    &hex[12..16],
                    &hex[16..20],
                    &hex[20..32]
                ))
            } else {
                Err(wrong("UUID"))
            }
        }
        1082 => <[u8; 4]>::try_from(bytes)
            .map(|b| text_form::date(i32::from_be_bytes(b)))
            .map_err(|_| wrong("DATE")),
        1083 => <[u8; 8]>::try_from(bytes)
            .map_err(|_| wrong("TIME"))
            .and_then(|b| format_time(i64::from_be_bytes(b))),
        1114 | 1184 => <[u8; 8]>::try_from(bytes)
            .map(|b| {
                let micros = i64::from_be_bytes(b);
                match common_era_moment(micros) {
                    Some(moment) if oid == 1184 => moment.to_string(),
                    Some(moment) => moment.naive_utc().to_string(),
                    None => text_form::timestamp(micros, if oid == 1184 { "+00" } else { "" }),
                }
            })
            .map_err(|_| wrong("TIMESTAMP")),
        1186 => match bytes {
            [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p] => Ok(format_interval_components(
                i64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h]),
                i32::from_be_bytes([*i, *j, *k, *l]),
                i32::from_be_bytes([*m, *n, *o, *p]),
            )),
            _ => Err(wrong("INTERVAL")),
        },
        1266 => format_timetz_binary(bytes),
        // INET / CIDR: family (2 = IPv4, 3 = IPv6), prefix bits, is_cidr, the
        // address length, then the address
        869 | 650 => match bytes {
            [family, bits, _is_cidr, length, address @ ..]
                if usize::from(*length) == address.len() =>
            {
                let ip = match (*family, address) {
                    (2, [a, b, c, d]) => Some(std::net::IpAddr::from([*a, *b, *c, *d])),
                    (3, address) if address.len() == 16 => <[u8; 16]>::try_from(address)
                        .ok()
                        .map(std::net::IpAddr::from),
                    _ => None,
                };
                ip.and_then(|ip| IpNetwork::new(ip, *bits).ok())
                    .map(|network| format_network(network, oid == 650))
                    .ok_or_else(|| wrong("INET"))
            }
            _ => Err(wrong("INET")),
        },
        // MACADDR / MACADDR8
        829 | 774 if bytes.len() == if oid == 829 { 6 } else { 8 } => Ok(bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":")),
        829 | 774 => Err(wrong("MACADDR")),
        // INT2VECTOR / OIDVECTOR: one-dimensional arrays printed `1 2 3`
        22 | 30 => format_binary_array_of(bytes, None)
            .map(|text| text.trim_matches(['{', '}']).replace(',', " ")),
        // An anonymous record: each field carries its type's OID
        2249 => format_binary_record(bytes, &[]),
        _ if BUILT_IN_ARRAYS.contains(&oid) => format_binary_array_of(bytes, None),
        _ => {
            if let Some((bound_oid, multi)) = text_form::range_bounds(oid) {
                let bound = |bytes: &[u8]| format_range_bound(bound_oid, None, bytes);
                return Some(if multi {
                    text_form::multirange(bytes, &bound)
                } else {
                    text_form::range(bytes, &bound)
                });
            }
            return text_form::by_oid(oid, bytes);
        }
    })
}

/// The moment `micros` after 2000-01-01 UTC when its year has four digits,
/// the range `chrono` prints the way every other date here is printed.
/// Infinity, years BC and years from 10000 are left to [`text_form`].
fn common_era_moment(micros: i64) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::Datelike;
    // PostgreSQL's epoch is 2000-01-01
    let unix = micros.checked_add(946_684_800_000_000)?;
    chrono::DateTime::from_timestamp_micros(unix)
        .filter(|moment| (1..=9999).contains(&moment.year()))
}

/// TIME from microseconds since midnight. `chrono` has no 24:00:00, which
/// PostgreSQL accepts and keeps apart from 00:00:00.
fn format_time(micros: i64) -> Result<String, String> {
    if micros == 86_400_000_000 {
        return Ok("24:00:00".to_string());
    }
    u32::try_from(micros.div_euclid(1_000_000))
        .ok()
        .and_then(|seconds| {
            let nanos = (micros.rem_euclid(1_000_000)) as u32 * 1000;
            chrono::NaiveTime::from_num_seconds_from_midnight_opt(seconds, nanos)
        })
        .map(|time| time.to_string())
        .ok_or_else(|| "TIME value is out of range".to_string())
}

/// One bound of a range. Timestamps and floats are printed as PostgreSQL
/// prints them (`2026-01-01 00:00:00+00`, in UTC; `1e+20`).
fn format_range_bound(
    oid: u32,
    info: Option<&sqlx::postgres::PgTypeInfo>,
    bytes: &[u8],
) -> Result<String, String> {
    match (oid, <[u8; 8]>::try_from(bytes)) {
        (1114, Ok(b)) => Ok(text_form::timestamp(i64::from_be_bytes(b), "")),
        (1184, Ok(b)) => Ok(text_form::timestamp(i64::from_be_bytes(b), "+00")),
        (701, Ok(b)) => Ok(text_form::float(f64::from_be_bytes(b))),
        _ => format_typed_element(oid, info, bytes),
    }
}

/// One element (or record field) by its OID and, when known, the type the
/// server reported for it. The built-in types decode by OID; the rest by what
/// the type is: an enum is its label (the binary form is the label's text), a
/// domain is its base type, a composite is a record of typed fields, an
/// array nests, `citext` is text. What remains is an error that names the
/// way out; raw bytes are never shown as data.
fn format_typed_element(
    oid: u32,
    info: Option<&sqlx::postgres::PgTypeInfo>,
    bytes: &[u8],
) -> Result<String, String> {
    use sqlx::postgres::PgTypeKind;
    if let Some(decoded) = format_binary_element(oid, bytes) {
        return decoded;
    }
    let unknown = || {
        let name = info.map_or_else(|| format!("OID {oid}"), |i| i.name().to_string());
        format!(
            "values of this type ({name}) are not decoded by dbcrust; \
             cast the column to text (`col::text`) to see the value"
        )
    };
    let Some(info) = info else {
        return Err(unknown());
    };
    match info.kind() {
        PgTypeKind::Enum(_) => std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|_| "enum element is not valid UTF-8".to_string()),
        PgTypeKind::Domain(base) => {
            let base_oid = base.oid().map_or(0, |oid| oid.0);
            format_typed_element(base_oid, Some(base), bytes)
        }
        PgTypeKind::Composite(fields) => format_binary_record(bytes, fields),
        PgTypeKind::Array(inner) => format_binary_array_of(bytes, Some(inner)),
        PgTypeKind::Range(bound) => {
            let oid = bound.oid().map_or(0, |oid| oid.0);
            text_form::range(bytes, &|bytes| format_range_bound(oid, Some(bound), bytes))
        }
        _ => text_form::by_extension_name(info.name(), bytes).unwrap_or_else(|| Err(unknown())),
    }
}

/// A composite value in the binary format printed as PostgreSQL's record text
/// `(1,"a b",)`: a field count, then per field its type OID and a length
/// (`-1` = NULL, printed as nothing) with the bytes.
fn format_binary_record(
    bytes: &[u8],
    fields: &[(String, sqlx::postgres::PgTypeInfo)],
) -> Result<String, String> {
    let short = || "composite value is truncated".to_string();
    let int = |at: usize| -> Result<i32, String> {
        bytes
            .get(at..at + 4)
            .map(|b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or_else(short)
    };
    let count = usize::try_from(int(0)?).map_err(|_| short())?;
    let mut at = 4;
    let mut out = String::from("(");
    for index in 0..count {
        if index > 0 {
            out.push(',');
        }
        let oid = u32::try_from(int(at)?).map_err(|_| short())?;
        let length = int(at + 4)?;
        at += 8;
        if length < 0 {
            continue; // NULL: nothing between the commas
        }
        let end = at.checked_add(length as usize).ok_or_else(short)?;
        let value = bytes.get(at..end).ok_or_else(short)?;
        at = end;
        let text = format_typed_element(oid, fields.get(index).map(|(_, info)| info), value)?;
        out.push_str(&text_form::quote(&text, &['(', ')', ',', '"', '\\']));
    }
    out.push(')');
    Ok(out)
}

/// A binary array of any dimensions, printed the way PostgreSQL prints one
/// (`{{1,2},{3,4}}`, `{a,NULL,"b c"}`). An element type without a decoder is an
/// error that says how to get the value as text: raw bytes are never shown as
/// data.
#[cfg(test)]
fn format_binary_array(bytes: &[u8]) -> Result<String, String> {
    format_binary_array_of(bytes, None)
}

/// [`format_binary_array`] knowing the element's type as the server reported
/// it (`element`): enum labels, a domain's base type and a composite's fields
/// are known there, which is what lets those elements print.
fn format_binary_array_of(
    bytes: &[u8],
    element: Option<&sqlx::postgres::PgTypeInfo>,
) -> Result<String, String> {
    fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Result<&'a [u8], String> {
        let end = at
            .checked_add(n)
            .filter(|end| *end <= bytes.len())
            .ok_or("array value is truncated")?;
        let slice = &bytes[*at..end];
        *at = end;
        Ok(slice)
    }
    fn int(bytes: &[u8], at: &mut usize) -> Result<i32, String> {
        let raw = take(bytes, at, 4)?;
        Ok(i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }
    fn render(
        bytes: &[u8],
        at: &mut usize,
        dims: &[usize],
        oid: u32,
        element_type: Option<&sqlx::postgres::PgTypeInfo>,
        out: &mut String,
    ) -> Result<(), String> {
        // BOX is the one type that separates its elements with a semicolon
        let delimiter = if oid == 603 { ';' } else { ',' };
        out.push('{');
        for index in 0..dims[0] {
            if index > 0 {
                out.push(delimiter);
            }
            if dims.len() > 1 {
                render(bytes, at, &dims[1..], oid, element_type, out)?;
                continue;
            }
            match int(bytes, at)? {
                -1 => out.push_str("NULL"),
                length if length >= 0 => {
                    let value = take(bytes, at, length as usize)?;
                    let text = format_typed_element(oid, element_type, value)?;
                    out.push_str(&quote_array_element(&text, delimiter));
                }
                length => return Err(format!("array element length {length} is invalid")),
            }
        }
        out.push('}');
        Ok(())
    }

    let mut at = 0;
    let dimensions = int(bytes, &mut at)?;
    let _has_null = int(bytes, &mut at)?;
    let oid = u32::try_from(int(bytes, &mut at)?).map_err(|_| "array element type is invalid")?;
    if dimensions == 0 {
        return Ok("{}".to_string());
    }
    let dimensions = usize::try_from(dimensions)
        .ok()
        .filter(|n| (1..=6).contains(n))
        .ok_or_else(|| format!("array has {dimensions} dimensions"))?;
    let mut dims = Vec::with_capacity(dimensions);
    for _ in 0..dimensions {
        let length = int(bytes, &mut at)?;
        let _lower_bound = int(bytes, &mut at)?;
        dims.push(
            usize::try_from(length).map_err(|_| format!("array dimension {length} is invalid"))?,
        );
    }
    if dims.contains(&0) {
        return Ok("{}".to_string());
    }
    let mut out = String::new();
    render(bytes, &mut at, &dims, oid, element, &mut out)?;
    Ok(out)
}

/// A cell that arrived in the binary format, decoded by its type: the server's
/// OID for the built-in types, what the server says the type is for the rest.
/// `None` for a NULL, for the text format (already the display form), and for a
/// value nothing here decodes.
fn decode_binary_cell(row: &PgRow, column_index: usize) -> Option<String> {
    use sqlx::ValueRef;

    let raw = row.try_get_raw(column_index).ok()?;
    if raw.is_null() || raw.format() != PgValueFormat::Binary {
        return None;
    }
    let bytes = raw.as_bytes().ok()?;
    let info = row.columns().get(column_index)?.type_info();
    let oid = info.oid().map_or(0, |oid| oid.0);
    if let (1184, Ok(b)) = (oid, <[u8; 8]>::try_from(bytes)) {
        if let Some(moment) = common_era_moment(i64::from_be_bytes(b)) {
            return Some(moment.to_rfc3339());
        }
    }
    match format_typed_element(oid, Some(info), bytes) {
        Ok(text) => Some(text),
        Err(message) => {
            debug!("[PostgreSQL] {}", message);
            None
        }
    }
}

/// A `TIMETZ` cell, shown the way PostgreSQL prints it (`12:34:56.5+02`,
/// `08:00:00-03:30`). NULL is the empty string like every other type.
fn format_timetz_cell(row: &PgRow, column_index: usize) -> Result<String, DatabaseError> {
    use sqlx::{Row, ValueRef};

    let raw = row
        .try_get_raw(column_index)
        .map_err(|e| DatabaseError::QueryError(e.to_string()))?;
    if raw.is_null() {
        return Ok(String::new());
    }
    match raw.format() {
        // The server's own text form is already the display form
        PgValueFormat::Text => raw
            .as_str()
            .map(str::to_string)
            .map_err(|e| DatabaseError::QueryError(e.to_string())),
        PgValueFormat::Binary => {
            let bytes = raw
                .as_bytes()
                .map_err(|e| DatabaseError::QueryError(e.to_string()))?;
            format_timetz_binary(bytes).map_err(DatabaseError::QueryError)
        }
    }
}

/// Binary `TIMETZ`: microseconds since midnight (`i64`, up to and including
/// `24:00:00`) then the zone as seconds **west** of UTC (`i32`).
fn format_timetz_binary(bytes: &[u8]) -> Result<String, String> {
    let [a, b, c, d, e, f, g, h, i, j, k, l] = bytes else {
        return Err(format!(
            "TIMETZ value is {} bytes, expected 12",
            bytes.len()
        ));
    };
    let micros = i64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h]);
    let west = i32::from_be_bytes([*i, *j, *k, *l]);
    render_timetz(micros, west)
}

fn render_timetz(micros: i64, west_seconds: i32) -> Result<String, String> {
    if !(0..=86_400_000_000).contains(&micros) {
        return Err(format!("TIMETZ time {micros} microseconds is out of range"));
    }
    let mut text = format!(
        "{:02}:{:02}:{:02}",
        micros / 3_600_000_000,
        (micros / 60_000_000) % 60,
        (micros / 1_000_000) % 60
    );
    let fraction = micros % 1_000_000;
    if fraction != 0 {
        text.push_str(format!(".{fraction:06}").trim_end_matches('0'));
    }
    let east = -i64::from(west_seconds);
    let magnitude = east.abs();
    let (hours, minutes, seconds) = (magnitude / 3600, (magnitude / 60) % 60, magnitude % 60);
    text.push(if east < 0 { '-' } else { '+' });
    text.push_str(&format!("{hours:02}"));
    if minutes != 0 || seconds != 0 {
        text.push_str(&format!(":{minutes:02}"));
    }
    if seconds != 0 {
        text.push_str(&format!(":{seconds:02}"));
    }
    Ok(text)
}

/// Format a PostgreSQL value to string representation
fn format_postgresql_value(row: &PgRow, column_index: usize) -> Result<String, DatabaseError> {
    use sqlx::TypeInfo;

    let column = row.column(column_index);
    let type_name = column.type_info().name();

    // Normalize type name to uppercase for consistent matching
    // PostgreSQL standard types come as uppercase (TEXT, VARCHAR)
    // Extension types come as lowercase (halfvec, geometry)
    let type_name_upper = type_name.to_uppercase();

    debug!(
        "[PostgreSQL] Processing type '{}' (normalized: '{}')",
        type_name, type_name_upper
    );

    // Handle NULL values first - but NOT for array types (they need special handling)
    // Array types end with "[]" and need Option<Vec<T>>, not Option<String>
    if !type_name_upper.ends_with("[]") {
        if let Ok(value) = row.try_get::<Option<String>, _>(column_index) {
            if value.is_none() {
                return Ok("".to_string());
            }
        }
    }

    // Match on normalized PostgreSQL type names and convert appropriately
    match type_name_upper.as_str() {
        // String types
        "TEXT" | "VARCHAR" | "CHAR" | "BPCHAR" | "NAME" | "CITEXT" => row
            .try_get::<String, _>(column_index)
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),

        // Integer types
        "INT2" | "SMALLINT" => row
            .try_get::<i16, _>(column_index)
            .map(|v| v.to_string())
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),
        "INT4" | "INTEGER" | "SERIAL" => row
            .try_get::<i32, _>(column_index)
            .map(|v| v.to_string())
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),
        "INT8" | "BIGINT" | "BIGSERIAL" => row
            .try_get::<i64, _>(column_index)
            .map(|v| v.to_string())
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),
        "OID" => row
            .try_get::<i32, _>(column_index)
            .map(|v| v.to_string())
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),

        // Floating point types
        "FLOAT4" | "REAL" => row
            .try_get::<f32, _>(column_index)
            .map(|v| v.to_string())
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),
        "FLOAT8" | "DOUBLE PRECISION" => row
            .try_get::<f64, _>(column_index)
            .map(|v| v.to_string())
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),
        // Any precision, NaN and infinity: more than `Decimal` can hold
        "NUMERIC" | "DECIMAL" => handle_custom_postgresql_type(row, column_index, type_name),

        // Boolean type
        "BOOL" | "BOOLEAN" => row
            .try_get::<bool, _>(column_index)
            .map(|v| v.to_string())
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),

        // Date and time types
        // Not through `chrono`: it has no infinity, no 24:00:00 and fewer years
        // than PostgreSQL, and sqlx panics on a value it cannot hold
        "TIMESTAMPTZ" if postgresql_value_is_text(row, column_index) => row
            .try_get::<chrono::DateTime<chrono::Utc>, _>(column_index)
            .map(|moment| moment.to_rfc3339())
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),
        "TIMESTAMPTZ" | "TIMESTAMP" | "DATE" | "TIME" => {
            handle_custom_postgresql_type(row, column_index, type_name)
        }
        // `chrono` has no time-with-offset type, and sqlx cannot read TIMETZ as
        // text or `NaiveTime` (both used to fail, so the cell was an error).
        "TIMETZ" => format_timetz_cell(row, column_index)
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),
        "INTERVAL" => {
            // PostgreSQL intervals - SQLx doesn't have built-in support for INTERVAL type
            // PostgreSQL sends INTERVAL as 16 bytes: 8 bytes microseconds, 4 bytes days, 4 bytes months
            decode_postgresql_interval(row, column_index)
        }

        // JSON types with complex display support
        "JSON" | "JSONB" => {
            let raw_value = compact_json_cell(row, column_index)
                .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name))?;

            // Use JsonDisplayAdapter for enhanced formatting
            if let Ok(adapter) = JsonDisplayAdapter::new(raw_value.clone()) {
                let config = get_global_complex_config();
                Ok(adapter.format(&config))
            } else {
                Ok(raw_value)
            }
        }

        // UUID type
        "UUID" => row
            .try_get::<sqlx::types::Uuid, _>(column_index)
            .map(|v| v.to_string())
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),

        // Binary data types
        "BYTEA" => row
            .try_get::<Vec<u8>, _>(column_index)
            .map(|v| format!("\\x{}", hex::encode(v)))
            .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name)),

        // Network address types
        "INET" | "CIDR" => row
            .try_get::<IpNetwork, _>(column_index)
            .map(|network| format_network(network, type_name == "CIDR"))
            .map_err(|e| DatabaseError::QueryError(e.to_string())),

        // Array types - handle common array types
        // PostgreSQL arrays must be decoded using Vec<T> in SQLx, not String
        // IMPORTANT: Always use Option<Vec<T>> to handle NULL arrays properly
        t if t.ends_with("[]") => {
            // Get the base type by stripping the [] suffix
            let base_type = t.trim_end_matches("[]");

            // Normalize base type to uppercase for matching
            let base_type_upper = base_type.to_uppercase();

            // Try type-specific array decoding based on the base type
            // IMPORTANT: Use Vec<Option<T>> to handle arrays containing NULL elements
            // Then wrap in Option<> to handle the whole array being NULL
            match base_type_upper.as_str() {
                // String array types (most common - VARCHAR[], TEXT[], CHAR[], etc.)
                // Note: PostgreSQL reports "character varying" for VARCHAR
                "VARCHAR" | "CHARACTER VARYING" | "TEXT" | "CHAR" | "CHARACTER" | "BPCHAR"
                | "NAME" | "CITEXT" => {
                    // Use Vec<Option<String>> to handle NULL elements within the array
                    match row.try_get::<Option<Vec<Option<String>>>, _>(column_index) {
                        Ok(Some(arr)) => Ok(format_option_array_as_postgres(&arr)),
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                // Integer array types
                "INT2" | "SMALLINT" => {
                    match row.try_get::<Option<Vec<Option<i16>>>, _>(column_index) {
                        Ok(Some(arr)) => Ok(format_option_array_as_postgres(&arr)),
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                "INT4" | "INTEGER" | "SERIAL" => {
                    match row.try_get::<Option<Vec<Option<i32>>>, _>(column_index) {
                        Ok(Some(arr)) => Ok(format_option_array_as_postgres(&arr)),
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                "INT8" | "BIGINT" | "BIGSERIAL" => {
                    match row.try_get::<Option<Vec<Option<i64>>>, _>(column_index) {
                        Ok(Some(arr)) => Ok(format_option_array_as_postgres(&arr)),
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                // Float array types
                "FLOAT4" | "REAL" => {
                    match row.try_get::<Option<Vec<Option<f32>>>, _>(column_index) {
                        Ok(Some(arr)) => Ok(format_option_array_as_postgres(&arr)),
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                "FLOAT8" | "DOUBLE PRECISION" => {
                    match row.try_get::<Option<Vec<Option<f64>>>, _>(column_index) {
                        Ok(Some(arr)) => Ok(format_option_array_as_postgres(&arr)),
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                // Boolean array types
                "BOOL" | "BOOLEAN" => {
                    match row.try_get::<Option<Vec<Option<bool>>>, _>(column_index) {
                        Ok(Some(arr)) => Ok(format_option_array_as_postgres(&arr)),
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                // UUID array types
                "UUID" => {
                    match row.try_get::<Option<Vec<Option<sqlx::types::Uuid>>>, _>(column_index) {
                        Ok(Some(arr)) => Ok(format_option_array_as_postgres(&arr)),
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                // Decoded element by element, for the same reasons as the scalars
                "NUMERIC" | "DECIMAL" | "TIMESTAMP" | "TIMESTAMPTZ" | "DATE" | "TIME" => {
                    handle_custom_postgresql_type(row, column_index, type_name)
                }
                // JSON array types - JSON values can't be null inside arrays (use jsonb null)
                "JSON" | "JSONB" => {
                    match row.try_get::<Option<Vec<Option<RawJson>>>, _>(column_index) {
                        Ok(Some(arr)) => {
                            let cells: Vec<Option<String>> = arr
                                .iter()
                                .map(|json| {
                                    json.as_ref().map(|json| compact_json_text(json.0.get()))
                                })
                                .collect();
                            Ok(format_option_array_as_postgres(&cells))
                        }
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                // Read from the raw value: chrono cannot hold 24:00:00, which
                // PostgreSQL accepts, and a failed decode must not turn into bytes
                "TIMETZ" => format_timetz_array_cell(row, column_index),
                // Network types array: INET prints a host address without its /32 (/128)
                "INET" | "CIDR" => {
                    let is_cidr = base_type_upper == "CIDR";
                    match row.try_get::<Option<Vec<Option<IpNetwork>>>, _>(column_index) {
                        Ok(Some(arr)) => {
                            let cells: Vec<Option<String>> = arr
                                .into_iter()
                                .map(|network| network.map(|n| format_network(n, is_cidr)))
                                .collect();
                            Ok(format_option_array_as_postgres(&cells))
                        }
                        Ok(None) => Ok("".to_string()),
                        Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                    }
                }
                // Bytea array
                "BYTEA" => match row.try_get::<Option<Vec<Option<Vec<u8>>>>, _>(column_index) {
                    Ok(Some(arr)) => {
                        let formatted: Vec<Option<String>> = arr
                            .iter()
                            .map(|bytes| bytes.as_ref().map(|b| format!("\\x{}", hex::encode(b))))
                            .collect();
                        Ok(format_option_array_as_postgres(&formatted))
                    }
                    Ok(None) => Ok("".to_string()),
                    Err(_) => handle_custom_postgresql_type(row, column_index, type_name),
                },
                // Interval array - use raw value approach since SQLx doesn't have native INTERVAL support
                "INTERVAL" => {
                    // Use handle_custom_postgresql_type for the raw array value
                    handle_custom_postgresql_type(row, column_index, type_name)
                }
                // Default: try string array first, then fallback for unknown array types
                _ => {
                    // Always try Option<Vec<Option<String>>> to handle NULL elements and arrays
                    match row.try_get::<Option<Vec<Option<String>>>, _>(column_index) {
                        Ok(Some(arr)) => Ok(format_option_array_as_postgres(&arr)),
                        Ok(None) => Ok("".to_string()),
                        Err(_) => {
                            // No built-in decoder for the element (enum,
                            // domain, composite, extension type): the typed
                            // binary array decoder, never raw bytes as data
                            handle_custom_postgresql_type(row, column_index, type_name)
                        }
                    }
                }
            }
        }

        // Extension types - provide specific guidance for known extensions
        "VECTOR" | "HALFVEC" | "SPARSEVEC" => {
            debug!(
                "[PostgreSQL] Processing pgvector type '{}' (normalized: '{}')",
                type_name, type_name_upper
            );

            // Use VectorFormatter for smart vector display with global config
            let vector_config = get_global_vector_config();
            let formatter = VectorFormatter::new(&vector_config);

            // Use proper pgvector types (always available)
            match type_name_upper.as_str() {
                "VECTOR" => row
                    .try_get::<pgvector::Vector, _>(column_index)
                    .map(|v| {
                        let values: Vec<f32> = v.as_slice().to_vec();
                        formatter.format(&values)
                    })
                    .map_err(|e| {
                        DatabaseError::QueryError(format!(
                            "Failed to format {type_name_upper} type '{type_name}': {e}"
                        ))
                    }),
                "HALFVEC" => row
                    .try_get::<pgvector::HalfVector, _>(column_index)
                    .map(|v| formatter.format_half(v.as_slice()))
                    .map_err(|e| {
                        DatabaseError::QueryError(format!(
                            "Failed to format {type_name_upper} type '{type_name}': {e}"
                        ))
                    }),
                "SPARSEVEC" => row
                    .try_get::<pgvector::SparseVector, _>(column_index)
                    .map(|v| formatter.format_sparse(v.indices(), v.values()))
                    .map_err(|e| {
                        DatabaseError::QueryError(format!(
                            "Failed to format {type_name_upper} type '{type_name}': {e}"
                        ))
                    }),
                _ => unreachable!(),
            }
        }

        "GEOMETRY" | "GEOGRAPHY" | "BOX2D" | "BOX3D" => {
            debug!(
                "[PostgreSQL] Processing PostGIS type '{}' (normalized: '{}')",
                type_name, type_name_upper
            );

            // Try String first, fallback to raw value extraction
            let raw_value = row
                .try_get::<String, _>(column_index)
                .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name))?;

            // Enhanced PostGIS processing with complex display support
            if raw_value.starts_with("01") || raw_value.starts_with("00") {
                // This looks like WKB (Well-Known Binary) format
                Ok(format!("WKB: {raw_value}"))
            } else if GenericComplexTypeDetector::detect_type(&raw_value)
                == Some(ComplexDataType::GeoJson)
            {
                // Try to use GeoJsonDisplayAdapter for GeoJSON-like content
                if let Ok(adapter) = GeoJsonDisplayAdapter::new(raw_value.clone()) {
                    let config = get_global_complex_config();
                    Ok(adapter.format(&config))
                } else {
                    Ok(raw_value)
                }
            } else {
                // Use generic complex type detection for other formats
                if let Some(detected_type) = GenericComplexTypeDetector::detect_type(&raw_value) {
                    format_complex_postgresql_value(&raw_value, detected_type)
                } else {
                    Ok(raw_value)
                }
            }
        }

        "HSTORE" => {
            debug!(
                "[PostgreSQL] Processing hstore type '{}' (normalized: '{}')",
                type_name, type_name_upper
            );
            row.try_get::<String, _>(column_index)
                .map(|s| {
                    // Clean up hstore format for better readability
                    if s.starts_with('"') && s.ends_with('"') && s.len() > 1 {
                        // Remove outer quotes if present
                        s[1..s.len() - 1].to_string()
                    } else {
                        s
                    }
                    // Could add more hstore-specific formatting here
                })
                .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name))
        }

        "LTREE" | "LQUERY" | "LTXTQUERY" => {
            debug!(
                "[PostgreSQL] Processing ltree type '{}' (normalized: '{}')",
                type_name, type_name_upper
            );
            row.try_get::<String, _>(column_index)
                .map(|s| {
                    // ltree paths are typically dot-separated, ensure they're readable
                    match type_name_upper.as_str() {
                        "LTREE" => s,                             // Path format is already readable
                        "LQUERY" => format!("Query: {s}"),        // Prefix to indicate it's a query
                        "LTXTQUERY" => format!("TextQuery: {s}"), // Prefix for text query
                        _ => s,
                    }
                })
                .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name))
        }

        "CUBE" => {
            debug!(
                "[PostgreSQL] Processing cube type '{}' (normalized: '{}')",
                type_name, type_name_upper
            );
            row.try_get::<String, _>(column_index)
                .map(|s| {
                    // Cube format is typically (lower_bounds, upper_bounds) or just (point)
                    // Clean up for better readability
                    if s.starts_with('(') && s.ends_with(')') {
                        s // Already formatted properly
                    } else {
                        format!("Cube: {s}")
                    }
                })
                .or_else(|_| handle_custom_postgresql_type(row, column_index, type_name))
        }

        // Custom/composite types and unknown types - try as string with enhanced error messages
        _ => {
            // Check if this might be a known extension type we haven't implemented yet
            let extension_hint = if type_name_upper.contains("VECTOR") {
                " (possibly pgvector-related)"
            } else if type_name_upper.contains("GEOM") || type_name_upper.contains("GEOGRAPHY") {
                " (possibly PostGIS-related)"
            } else if type_name.contains("_") {
                " (possibly custom extension type)"
            } else {
                ""
            };

            debug!(
                "[PostgreSQL] Attempting string fallback for unknown type '{}' (normalized: '{}'){}",
                type_name, type_name_upper, extension_hint
            );

            // First try normal string conversion
            match row.try_get::<String, _>(column_index) {
                Ok(value) => Ok(value),
                Err(e) => {
                    // If string conversion fails, try to handle as custom type using raw value
                    debug!(
                        "[PostgreSQL] String conversion failed for type '{}', attempting raw value fallback: {}",
                        type_name, e
                    );

                    match handle_custom_postgresql_type(row, column_index, type_name) {
                        Ok(value) => {
                            debug!(
                                "[PostgreSQL] Successfully handled custom type '{}' using raw value approach",
                                type_name
                            );
                            Ok(value)
                        }
                        Err(raw_error) => {
                            debug!(
                                "[PostgreSQL] Raw value fallback also failed for type '{}': {}",
                                type_name, raw_error
                            );

                            // Return enhanced error message
                            Err(DatabaseError::QueryError(format!(
                                "Unable to format PostgreSQL type '{}'{}.{} Original error: {}. Raw value fallback error: {}",
                                type_name,
                                extension_hint,
                                if !extension_hint.is_empty() {
                                    " Consider enabling appropriate extension support or check if the extension is installed."
                                } else {
                                    " This may be a custom type (enum/composite/domain) that requires special handling."
                                },
                                e,
                                raw_error
                            )))
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sslmode_unknown_is_an_error_naming_the_accepted_values() {
        use std::collections::HashMap;
        let options = HashMap::from([("sslmode".to_string(), "verify_full".to_string())]);
        let err = apply_ssl_options(sqlx::postgres::PgConnectOptions::new(), &options)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("verify_full") && err.contains("verify-full"),
            "{err}"
        );

        for mode in [
            "disable",
            "allow",
            "prefer",
            "require",
            "verify-ca",
            "verify-full",
        ] {
            let options = HashMap::from([("sslmode".to_string(), mode.to_string())]);
            assert!(apply_ssl_options(sqlx::postgres::PgConnectOptions::new(), &options).is_ok());
        }
        // a missing value keeps the default
        let none =
            apply_ssl_options(sqlx::postgres::PgConnectOptions::new(), &HashMap::new()).unwrap();
        assert_eq!(
            none.get_ssl_mode() as u8,
            sqlx::postgres::PgConnectOptions::new().get_ssl_mode() as u8
        );
    }

    #[test]
    fn sslrootcert_system_is_the_trust_store_not_a_file() {
        use std::collections::HashMap;
        let system = HashMap::from([("sslrootcert".to_string(), "system".to_string())]);
        let built = apply_ssl_options(sqlx::postgres::PgConnectOptions::new(), &system).unwrap();
        // no sslmode: libpq implies verify-full, and no root file is set
        assert_eq!(
            built.get_ssl_mode() as u8,
            sqlx::postgres::PgSslMode::VerifyFull as u8
        );
        assert!(!format!("{built:?}").contains("system"), "{built:?}");
        // an explicit sslmode is kept
        let explicit = HashMap::from([
            ("sslrootcert".to_string(), "system".to_string()),
            ("sslmode".to_string(), "require".to_string()),
        ]);
        let built = apply_ssl_options(sqlx::postgres::PgConnectOptions::new(), &explicit).unwrap();
        assert_eq!(
            built.get_ssl_mode() as u8,
            sqlx::postgres::PgSslMode::Require as u8
        );
    }

    #[test]
    fn sslrootcert_is_honoured_and_an_unreadable_file_is_an_error() {
        use std::collections::HashMap;
        let dir = std::env::temp_dir().join(format!("dbcrust_pg_rootcert_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("root.pem");
        std::fs::write(&cert, "x").unwrap();
        let options = HashMap::from([(
            "sslrootcert".to_string(),
            cert.to_string_lossy().into_owned(),
        )]);
        let built = apply_ssl_options(sqlx::postgres::PgConnectOptions::new(), &options).unwrap();
        assert!(format!("{built:?}").contains("root.pem"), "{built:?}");

        let missing = HashMap::from([(
            "sslrootcert".to_string(),
            dir.join("nope.pem").to_string_lossy().into_owned(),
        )]);
        let err = apply_ssl_options(sqlx::postgres::PgConnectOptions::new(), &missing)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("sslrootcert") && err.contains("nope.pem"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Discarding the pinned connection with a transaction open is remembered:
    /// the next statement is refused once instead of silently autocommitting
    /// on a fresh connection.
    #[test]
    fn discarding_the_session_in_a_transaction_is_remembered() {
        let mut session = SessionState {
            conn: None,
            backend_pid: Some(7),
            clean: true,
            in_transaction: true,
            lost_transaction: false,
        };
        session.discard();
        assert!(session.lost_transaction && !session.in_transaction);
        assert_eq!(session.backend_pid, None);

        // no transaction, nothing lost
        let mut idle = SessionState {
            conn: None,
            backend_pid: Some(8),
            clean: true,
            in_transaction: false,
            lost_transaction: false,
        };
        idle.discard();
        assert!(!idle.lost_transaction);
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

    #[test]
    fn test_builtin_type_detection() {
        // Test that built-in PostgreSQL types are correctly identified
        assert!(is_builtin_postgresql_type("TEXT"));
        assert!(is_builtin_postgresql_type("INTEGER"));
        assert!(is_builtin_postgresql_type("TIMESTAMP"));
        assert!(is_builtin_postgresql_type("JSON"));
        assert!(is_builtin_postgresql_type("JSONB"));

        // Test that extension types are correctly identified as built-in (so not treated as enums)
        assert!(is_builtin_postgresql_type("VECTOR"));
        assert!(is_builtin_postgresql_type("HALFVEC"));
        assert!(is_builtin_postgresql_type("SPARSEVEC"));
        assert!(is_builtin_postgresql_type("GEOMETRY"));
        assert!(is_builtin_postgresql_type("GEOGRAPHY"));
        assert!(is_builtin_postgresql_type("HSTORE"));
        assert!(is_builtin_postgresql_type("LTREE"));
        assert!(is_builtin_postgresql_type("CUBE"));

        // Test that actual custom enum types are NOT identified as built-in
        assert!(!is_builtin_postgresql_type("userrole"));
        assert!(!is_builtin_postgresql_type("status_type"));
        assert!(!is_builtin_postgresql_type("custom_enum"));

        // Test array types
        assert!(is_builtin_postgresql_type("text[]"));
        assert!(is_builtin_postgresql_type("integer[]"));
    }

    #[tokio::test]
    async fn test_format_explain_output() {
        // Create a mock PostgreSQLClient for testing
        // Note: This test doesn't require a real database connection
        let raw_results = [
            vec!["QUERY PLAN".to_string()],  // Header row
            vec![r#"[{"Plan": {"Node Type": "Seq Scan", "Relation Name": "test_table", "Alias": "test_table", "Startup Cost": 0.00, "Total Cost": 10.00, "Plan Rows": 100, "Plan Width": 32}}]"#.to_string()],
        ];

        // We can't easily test the full format_explain_output without a real client,
        // but we can test the JSON parsing logic
        let json_str = &raw_results[1][0];
        let json_result = serde_json::from_str::<serde_json::Value>(json_str);

        assert!(
            json_result.is_ok(),
            "Should successfully parse EXPLAIN JSON output"
        );

        // Test that trying to parse the header row would fail
        let header_str = &raw_results[0][0];
        let header_result = serde_json::from_str::<serde_json::Value>(header_str);

        assert!(
            header_result.is_err(),
            "Should fail to parse header row as JSON"
        );
    }

    #[tokio::test]
    async fn test_postgresql_client_creation() {
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("localhost".to_string()),
            port: Some(5432),
            username: Some("postgres".to_string()),
            password: Some("test".to_string()),
            database: Some("postgres".to_string()),
            ..Default::default()
        };

        // This test will fail if no PostgreSQL server is running, which is expected
        // In a real test environment, we'd use a test database or mock
        match PostgreSQLClient::new(connection_info).await {
            Ok(_) => {
                // Connection successful - this would happen in integration tests
            }
            Err(DatabaseError::ConnectionError(_)) => {
                // Expected when no test database is available
            }
            Err(e) => {
                panic!("Unexpected error: {e:?}");
            }
        }
    }

    #[test]
    fn test_interval_formatting() {
        // Test zero interval
        assert_eq!(format_interval_components(0, 0, 0), "00:00:00");

        // Test hours only
        assert_eq!(
            format_interval_components(3600 * 1_000_000, 0, 0),
            "01:00:00"
        );

        // Test minutes and seconds
        assert_eq!(format_interval_components(90 * 1_000_000, 0, 0), "00:01:30");

        // Test days only
        assert_eq!(format_interval_components(0, 5, 0), "5 days");

        // Test single day
        assert_eq!(format_interval_components(0, 1, 0), "1 day");

        // Test months only
        assert_eq!(format_interval_components(0, 0, 3), "3 mons");

        // Test single month
        assert_eq!(format_interval_components(0, 0, 1), "1 mon");

        // Test years
        assert_eq!(format_interval_components(0, 0, 12), "1 year");
        assert_eq!(format_interval_components(0, 0, 24), "2 years");

        // Test years and months
        assert_eq!(format_interval_components(0, 0, 14), "1 year 2 mons");

        // Test complex interval: 1 year 2 months 3 days 04:05:06
        let microseconds = (4 * 3600 + 5 * 60 + 6) * 1_000_000;
        assert_eq!(
            format_interval_components(microseconds, 3, 14),
            "1 year 2 mons 3 days 04:05:06"
        );

        // Test fractional seconds
        let microseconds_with_frac = 1_500_000; // 1.5 seconds
        assert_eq!(
            format_interval_components(microseconds_with_frac, 0, 0),
            "00:00:01.5"
        );

        // Test more complex fractional seconds
        let microseconds_complex = 1_234_567; // 1.234567 seconds
        assert_eq!(
            format_interval_components(microseconds_complex, 0, 0),
            "00:00:01.234567"
        );

        // Test negative values (negative interval)
        // PostgreSQL represents negative intervals with negative components
        assert_eq!(
            format_interval_components(-3600 * 1_000_000, 0, 0),
            "-01:00:00"
        );
    }

    #[test]
    fn test_interval_edge_cases() {
        // Test large interval (like from age() function)
        // Example: 10 hours 23 minutes 45 seconds
        let microseconds = (10 * 3600 + 23 * 60 + 45) * 1_000_000;
        assert_eq!(format_interval_components(microseconds, 0, 0), "10:23:45");

        // Test interval with only time component (common from age())
        let age_microseconds = (2 * 3600 + 15 * 60 + 30) * 1_000_000; // 2h 15m 30s
        assert_eq!(
            format_interval_components(age_microseconds, 0, 0),
            "02:15:30"
        );

        // Test days and time
        let microseconds = (5 * 3600) * 1_000_000; // 5 hours
        assert_eq!(
            format_interval_components(microseconds, 2, 0),
            "2 days 05:00:00"
        );
    }

    #[test]
    fn test_all_builtin_types_have_format_handler() {
        // Verify that every type listed in is_builtin_postgresql_type is recognized
        let all_types = vec![
            // Numeric
            "SMALLINT",
            "INT2",
            "INTEGER",
            "INT4",
            "BIGINT",
            "INT8",
            "DECIMAL",
            "NUMERIC",
            "REAL",
            "FLOAT4",
            "DOUBLE PRECISION",
            "FLOAT8",
            "SMALLSERIAL",
            "SERIAL",
            "BIGSERIAL",
            "SERIAL2",
            "SERIAL4",
            "SERIAL8",
            "MONEY",
            "OID",
            // String
            "CHARACTER VARYING",
            "VARCHAR",
            "CHARACTER",
            "CHAR",
            "BPCHAR",
            "TEXT",
            "NAME",
            // Binary
            "BYTEA",
            // Date/time
            "TIMESTAMP",
            "TIMESTAMPTZ",
            "TIMESTAMP WITH TIME ZONE",
            "TIMESTAMP WITHOUT TIME ZONE",
            "DATE",
            "TIME",
            "TIMETZ",
            "TIME WITH TIME ZONE",
            "TIME WITHOUT TIME ZONE",
            "INTERVAL",
            // Boolean
            "BOOLEAN",
            "BOOL",
            // JSON
            "JSON",
            "JSONB",
            // Network
            "INET",
            "CIDR",
            "MACADDR",
            "MACADDR8",
            // UUID
            "UUID",
            // Geometric
            "POINT",
            "LINE",
            "LSEG",
            "BOX",
            "PATH",
            "POLYGON",
            "CIRCLE",
            // Range
            "INT4RANGE",
            "INT8RANGE",
            "NUMRANGE",
            "TSRANGE",
            "TSTZRANGE",
            "DATERANGE",
            // Bit
            "BIT",
            "VARBIT",
            // XML
            "XML",
            // FTS
            "TSVECTOR",
            "TSQUERY",
            // Extensions
            "VECTOR",
            "HALFVEC",
            "SPARSEVEC",
            "GEOMETRY",
            "GEOGRAPHY",
            "BOX2D",
            "BOX3D",
            "HSTORE",
            "LTREE",
            "LQUERY",
            "LTXTQUERY",
            "CUBE",
            "CITEXT",
        ];

        for type_name in &all_types {
            assert!(
                is_builtin_postgresql_type(type_name),
                "Type '{}' should be recognized as built-in",
                type_name
            );
        }

        // Also verify array variants
        for type_name in &all_types {
            let array_type = format!("{}[]", type_name);
            assert!(
                is_builtin_postgresql_type(&array_type),
                "Array type '{}' should be recognized as built-in",
                array_type
            );
        }
    }

    #[test]
    fn test_format_option_array_edge_cases() {
        // All NULLs
        let all_nulls: Vec<Option<i32>> = vec![None, None, None];
        assert_eq!(
            format_option_array_as_postgres(&all_nulls),
            "{NULL,NULL,NULL}"
        );

        // Mixed NULLs and values
        let mixed: Vec<Option<i32>> = vec![Some(1), None, Some(3)];
        assert_eq!(format_option_array_as_postgres(&mixed), "{1,NULL,3}");

        // Empty array
        let empty: Vec<Option<i32>> = vec![];
        assert_eq!(format_option_array_as_postgres(&empty), "{}");

        // Single NULL
        let single_null: Vec<Option<i32>> = vec![None];
        assert_eq!(format_option_array_as_postgres(&single_null), "{NULL}");

        // String arrays with special characters
        let special: Vec<Option<String>> = vec![
            Some("hello world".to_string()),
            Some("with,comma".to_string()),
            None,
            Some("normal".to_string()),
        ];
        assert_eq!(
            format_option_array_as_postgres(&special),
            "{\"hello world\",\"with,comma\",NULL,normal}"
        );
    }

    #[rstest::rstest]
    #[case::quote("has\"quote", r#"{"has\"quote"}"#)]
    #[case::braces("{nested}", r#"{"{nested}"}"#)]
    #[case::plain("hello", "{hello}")]
    #[case::empty("", r#"{""}"#)]
    #[case::backslash("back\\slash", r#"{"back\\slash"}"#)]
    #[case::newline("a\nb", "{\"a\nb\"}")]
    #[case::the_word_null("NULL", r#"{"NULL"}"#)]
    #[case::the_word_null_in_lower_case("null", r#"{"null"}"#)]
    fn an_array_element_is_quoted_like_postgresql(#[case] element: &str, #[case] expected: &str) {
        assert_eq!(format_option_array_as_postgres(&[Some(element)]), expected);
    }

    #[test]
    fn test_no_hard_error_pattern_in_array_handlers() {
        // Regression guard: verify that the array type handling section
        // does not contain hard error returns that would crash on decode failure.
        // All array type Err arms should use handle_custom_postgresql_type fallback.
        let source = include_str!("lib.rs");

        // Find the array handling section between "Array types" comment and the closing
        // of the array match block. We look for the pattern within the array match arms.
        let array_section_start = source
            .find("// Array types - handle common array types")
            .expect("Should find array types section");
        let array_section_end = source[array_section_start..]
            .find("// Extension types")
            .expect("Should find extension types section");
        let array_section = &source[array_section_start..array_section_start + array_section_end];

        // The pattern "Err(e) => Err(DatabaseError::QueryError(e.to_string()))" should
        // NOT appear in the array handling section (except in the default fallback's
        // raw bytes error which is acceptable as an absolute last resort)
        let hard_error_pattern = "Err(e) => Err(DatabaseError::QueryError(e.to_string()))";
        let occurrences: Vec<_> = array_section.match_indices(hard_error_pattern).collect();

        // The only acceptable occurrence is in the default "_" arm's raw bytes fallback
        // which provides its own detailed error message
        assert!(
            occurrences.is_empty(),
            "Found {} hard error pattern(s) in array handlers that should use \
             handle_custom_postgresql_type fallback instead. \
             Occurrences at byte offsets: {:?}",
            occurrences.len(),
            occurrences.iter().map(|(i, _)| i).collect::<Vec<_>>()
        );
    }

    fn timetz_bytes(micros: i64, west_seconds: i32) -> Vec<u8> {
        let mut bytes = micros.to_be_bytes().to_vec();
        bytes.extend(west_seconds.to_be_bytes());
        bytes
    }

    #[rstest::rstest]
    // `12:34:56+02` is stored as 2 hours *west* of UTC = -7200
    #[case(45_296_000_000, -7_200, "12:34:56+02")]
    #[case(45_296_000_000, 7_200, "12:34:56-02")]
    // half-hour zones, both signs
    #[case(28_800_000_000, 12_600, "08:00:00-03:30")]
    #[case(28_800_000_000, -19_800, "08:00:00+05:30")]
    // UTC and midnight
    #[case(0, 0, "00:00:00+00")]
    // fractions keep their precision and drop trailing zeros
    #[case(45_296_500_000, -3_600, "12:34:56.5+01")]
    #[case(45_296_000_001, -3_600, "12:34:56.000001+01")]
    #[case(45_296_123_450, 0, "12:34:56.12345+00")]
    // a zone with seconds
    #[case(3_600_000_000, -19_815, "01:00:00+05:30:15")]
    // PostgreSQL allows 24:00:00
    #[case(86_400_000_000, 0, "24:00:00+00")]
    // the extremes PostgreSQL accepts
    #[case(0, 57_599, "00:00:00-15:59:59")]
    #[case(0, -57_599, "00:00:00+15:59:59")]
    fn timetz_binary_is_shown_like_postgresql(
        #[case] micros: i64,
        #[case] west_seconds: i32,
        #[case] expected: &str,
    ) {
        assert_eq!(
            format_timetz_binary(&timetz_bytes(micros, west_seconds)).unwrap(),
            expected
        );
    }

    #[test]
    fn timetz_binary_rejects_malformed_values() {
        assert!(format_timetz_binary(&[0; 8]).is_err());
        assert!(format_timetz_binary(&timetz_bytes(-1, 0)).is_err());
        assert!(format_timetz_binary(&timetz_bytes(86_400_000_001, 0)).is_err());
    }

    fn array_header(dims: &[(i32, i32)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend((dims.len() as i32).to_be_bytes());
        bytes.extend(1_i32.to_be_bytes());
        bytes.extend(1266_u32.to_be_bytes());
        for (length, lower) in dims {
            bytes.extend(length.to_be_bytes());
            bytes.extend(lower.to_be_bytes());
        }
        bytes
    }

    fn array_element(bytes: &mut Vec<u8>, element: Option<Vec<u8>>) {
        match element {
            Some(value) => {
                bytes.extend((value.len() as i32).to_be_bytes());
                bytes.extend(value);
            }
            None => bytes.extend((-1_i32).to_be_bytes()),
        }
    }

    #[test]
    fn timetz_array_binary_is_shown_like_postgresql() {
        let mut one = array_header(&[(3, 1)]);
        array_element(&mut one, Some(timetz_bytes(3_600_000_000, -3600)));
        array_element(&mut one, None);
        array_element(&mut one, Some(timetz_bytes(86_400_000_000, 0)));
        assert_eq!(
            format_timetz_array_binary(&one).unwrap(),
            "{01:00:00+01,NULL,24:00:00+00}"
        );

        let mut two = array_header(&[(2, 1), (1, 1)]);
        array_element(&mut two, Some(timetz_bytes(0, 0)));
        array_element(&mut two, Some(timetz_bytes(1_000_000, 7200)));
        assert_eq!(
            format_timetz_array_binary(&two).unwrap(),
            "{{00:00:00+00},{00:00:01-02}}"
        );
        assert_eq!(
            format_timetz_array_binary(&array_header(&[])).unwrap(),
            "{}"
        );
    }

    #[test]
    fn timetz_array_binary_rejects_malformed_values() {
        assert!(format_timetz_array_binary(&[0, 0]).is_err());
        let mut truncated = array_header(&[(2, 1)]);
        array_element(&mut truncated, Some(timetz_bytes(0, 0)));
        assert!(format_timetz_array_binary(&truncated).is_err());
        let mut bad_element = array_header(&[(1, 1)]);
        array_element(&mut bad_element, Some(vec![0; 5]));
        assert!(format_timetz_array_binary(&bad_element).is_err());
    }

    /// A binary array of `oid` elements with the given dimensions.
    fn typed_array(oid: u32, dims: &[i32], elements: Vec<Option<Vec<u8>>>) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend((dims.len() as i32).to_be_bytes());
        bytes.extend(1_i32.to_be_bytes());
        bytes.extend(oid.to_be_bytes());
        for length in dims {
            bytes.extend(length.to_be_bytes());
            bytes.extend(1_i32.to_be_bytes());
        }
        for element in elements {
            array_element(&mut bytes, element);
        }
        bytes
    }

    /// Round 4, item 10: a multi-dimensional array is printed from its binary
    /// dimensions, not as the raw bytes of its header.
    #[test]
    fn a_multi_dimensional_array_is_printed_by_its_dimensions() {
        let ints = |values: &[i32]| -> Vec<Option<Vec<u8>>> {
            values
                .iter()
                .map(|v| Some(v.to_be_bytes().to_vec()))
                .collect()
        };
        assert_eq!(
            format_binary_array(&typed_array(23, &[2, 2], ints(&[1, 2, 3, 4]))).unwrap(),
            "{{1,2},{3,4}}"
        );
        assert_eq!(
            format_binary_array(&typed_array(23, &[2, 1, 2], ints(&[1, 2, 3, 4]))).unwrap(),
            "{{{1,2}},{{3,4}}}"
        );
        let mut with_null = ints(&[7]);
        with_null.push(None);
        assert_eq!(
            format_binary_array(&typed_array(23, &[1, 2], with_null)).unwrap(),
            "{{7,NULL}}"
        );
        let text = |s: &str| Some(s.as_bytes().to_vec());
        assert_eq!(
            format_binary_array(&typed_array(
                25,
                &[2, 2],
                vec![text("a"), text("b c"), text(""), text("q\"x\\")]
            ))
            .unwrap(),
            r#"{{a,"b c"},{"","q\"x\\"}}"#
        );
        assert_eq!(
            format_binary_array(&typed_array(
                16,
                &[2, 1],
                vec![Some(vec![1]), Some(vec![0])]
            ))
            .unwrap(),
            "{{t},{f}}"
        );
        assert_eq!(
            format_binary_array(&typed_array(
                701,
                &[1, 2],
                vec![
                    Some(1.5_f64.to_be_bytes().to_vec()),
                    Some(2.0_f64.to_be_bytes().to_vec())
                ]
            ))
            .unwrap(),
            "{{1.5,2}}"
        );
        let uuid = vec![
            0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc,
            0xde, 0xf0,
        ];
        assert_eq!(
            format_binary_array(&typed_array(2950, &[1, 1], vec![Some(uuid)])).unwrap(),
            "{{12345678-9abc-def0-1234-56789abcdef0}}"
        );
        // 2000-01-01 and 2000-01-03
        assert_eq!(
            format_binary_array(&typed_array(
                1082,
                &[1, 2],
                vec![
                    Some(0_i32.to_be_bytes().to_vec()),
                    Some(2_i32.to_be_bytes().to_vec())
                ]
            ))
            .unwrap(),
            "{{2000-01-01,2000-01-03}}"
        );
    }

    #[rstest::rstest]
    // ndigits, weight, sign, dscale, digits
    #[case(&[1, 0, 0, 0, 1], "1")]
    #[case(&[1, 0, 0, 2, 1234], "1234.00")]
    #[case(&[2, 0, 0, 2, 1, 5000], "1.50")]
    #[case(&[2, 1, 0, 0, 12, 3456], "123456")]
    #[case(&[1, -1, 0, 4, 1], "0.0001")]
    #[case(&[0, 0, 0, 3], "0.000")]
    #[case(&[1, 0, 0x4000, 0, 5], "-5")]
    fn numeric_binary_is_printed_like_postgresql(#[case] fields: &[i32], #[case] expected: &str) {
        // header fields as the wire has them: ndigits, weight, sign, dscale
        let mut bytes = Vec::new();
        bytes.extend((fields[0] as i16).to_be_bytes());
        bytes.extend((fields[1] as i16).to_be_bytes());
        bytes.extend((fields[2] as u16).to_be_bytes());
        bytes.extend((fields[3] as u16).to_be_bytes());
        for digit in &fields[4..] {
            bytes.extend((*digit as i16).to_be_bytes());
        }
        assert_eq!(format_numeric_binary(&bytes).unwrap(), expected);
    }

    #[test]
    fn an_array_that_cannot_be_decoded_is_an_error_never_raw_bytes() {
        // an element type without a decoder (an OID no array uses here)
        let error = format_binary_array(&typed_array(
            99_999,
            &[2, 1],
            vec![Some(vec![1, 2]), Some(vec![3])],
        ))
        .unwrap_err();
        assert!(error.contains("::text"), "{error}");
        assert!(format_binary_array(&[0, 0, 0]).is_err());
        let mut truncated = typed_array(23, &[2, 2], vec![Some(1_i32.to_be_bytes().to_vec())]);
        truncated.truncate(truncated.len() - 1);
        assert!(format_binary_array(&truncated).is_err());
        // an empty array has no elements, whatever the type
        assert_eq!(
            format_binary_array(&typed_array(23, &[], vec![])).unwrap(),
            "{}"
        );
    }

    #[rstest::rstest]
    #[case("192.168.1.1", false, "192.168.1.1")]
    #[case("192.168.1.5/24", false, "192.168.1.5/24")]
    #[case("::1", false, "::1")]
    #[case("10.0.0.1/32", false, "10.0.0.1")]
    #[case("192.168.1.0/24", true, "192.168.1.0/24")]
    #[case("10.0.0.1/32", true, "10.0.0.1/32")]
    #[case("2001:db8::/32", true, "2001:db8::/32")]
    fn networks_are_shown_like_postgresql(
        #[case] input: &str,
        #[case] is_cidr: bool,
        #[case] expected: &str,
    ) {
        let network: IpNetwork = input.parse().unwrap();
        assert_eq!(format_network(network, is_cidr), expected);
    }

    #[test]
    fn an_undecodable_cell_names_its_column_and_type() {
        let message = undecodable_cell_message("addr", "CIDR", "boom");
        assert_eq!(message, "Cannot decode column 'addr' (type CIDR): boom");
        assert!(!message.contains("?error?"));
    }

    /// `INET`/`CIDR` scalars and arrays, and `TIMETZ[]` holding 24:00:00,
    /// against a real server.
    #[tokio::test]
    async fn network_and_timetz_array_cells_against_a_server() {
        let Ok(database_url) = std::env::var("DATABASE_URL") else {
            eprintln!(
                "Skipping network_and_timetz_array_cells_against_a_server: DATABASE_URL not set"
            );
            return;
        };
        let Ok(pool) = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect(&database_url)
            .await
        else {
            eprintln!("Skipping: could not connect to database");
            return;
        };
        let rows = unnamed_query(
            "SELECT '192.168.1.1'::inet AS a, '192.168.1.5/24'::inet AS b, \
             '192.168.1.0/24'::cidr AS c, '10.0.0.1/32'::cidr AS d, '::1'::inet AS e, \
             '2001:db8::/32'::cidr AS f, NULL::cidr AS g, \
             ARRAY['10.0.0.1'::inet, NULL, '10.0.0.0/8'::inet] AS h, \
             ARRAY['10.0.0.0/8'::cidr, NULL] AS i, \
             ARRAY['24:00:00+00'::timetz, NULL, '01:30:00-05'::timetz] AS j, \
             '{}'::timetz[] AS k, NULL::timetz[] AS l",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let row = &rows[0];
        let cells: Vec<String> = (0..12)
            .map(|i| format_postgresql_value(row, i).unwrap())
            .collect();
        assert_eq!(
            cells,
            [
                "192.168.1.1",
                "192.168.1.5/24",
                "192.168.1.0/24",
                "10.0.0.1/32",
                "::1",
                "2001:db8::/32",
                "",
                "{10.0.0.1,NULL,10.0.0.0/8}",
                "{10.0.0.0/8,NULL}",
                "{24:00:00+00,NULL,01:30:00-05}",
                "{}",
                "",
            ]
        );
    }

    /// `TIMETZ` values, a NULL and an array, against a real server.
    #[tokio::test]
    async fn timetz_round_trip_against_a_server() {
        let Ok(database_url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping timetz_round_trip_against_a_server: DATABASE_URL not set");
            return;
        };
        let Ok(pool) = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect(&database_url)
            .await
        else {
            eprintln!("Skipping: could not connect to database");
            return;
        };
        let rows = unnamed_query(
            "SELECT '12:34:56+02'::timetz AS a, '08:00:00-03:30'::timetz AS b, \
             '12:34:56.5+05:30'::timetz AS c, NULL::timetz AS d, '24:00:00+00'::timetz AS e, \
             ARRAY['01:00:00+01'::timetz, NULL, '02:00:00-04'::timetz] AS f",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let row = &rows[0];
        let cells: Vec<String> = (0..6)
            .map(|i| format_postgresql_value(row, i).unwrap())
            .collect();
        assert_eq!(
            cells,
            [
                "12:34:56+02",
                "08:00:00-03:30",
                "12:34:56.5+05:30",
                "",
                "24:00:00+00",
                "{01:00:00+01,NULL,02:00:00-04}",
            ]
        );
    }

    #[tokio::test]
    async fn test_all_postgresql_types_decode_gracefully() {
        // Skip if no database available
        let database_url = match std::env::var("DATABASE_URL") {
            Ok(url) => url,
            Err(_) => {
                eprintln!(
                    "Skipping test_all_postgresql_types_decode_gracefully: DATABASE_URL not set"
                );
                return;
            }
        };

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            ..Default::default()
        };

        // Parse the URL to create a proper client
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect(&database_url)
            .await;

        let pool = match pool {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Skipping: could not connect to database: {}", e);
                return;
            }
        };

        let metadata_provider = PostgreSQLMetadataProvider::new(pool.clone());
        let client = PostgreSQLClient {
            pool,
            connection_info,
            current_database: "test".to_string(),
            metadata_provider,
            session: tokio::sync::Mutex::new(SessionState {
                conn: None,
                backend_pid: None,
                clean: true,
                in_transaction: false,
                lost_transaction: false,
            }),
        };

        // Comprehensive type query - tests ALL scalar and array types using SELECT with casts
        let sql = r#"
            SELECT
                -- Scalar types
                1::int2 AS small_int,
                1::int4 AS integer_val,
                1::int8 AS big_int,
                1.5::float4 AS real_val,
                1.5::float8 AS double_val,
                1.23::numeric AS numeric_val,
                true::bool AS bool_val,
                'hello'::text AS text_val,
                'c'::char AS char_val,
                '2024-01-01'::date AS date_val,
                '2024-01-01 12:00:00'::timestamp AS timestamp_val,
                now()::timestamptz AS timestamptz_val,
                '12:00:00'::time AS time_val,
                '1 year 2 months'::interval AS interval_val,
                '{"key":"value"}'::json AS json_val,
                '{"key":"value"}'::jsonb AS jsonb_val,
                '192.168.1.1'::inet AS inet_val,
                '192.168.1.0/24'::cidr AS cidr_val,
                gen_random_uuid()::uuid AS uuid_val,
                '\xDEADBEEF'::bytea AS bytea_val,
                '(1,2)'::point AS point_val,
                '[1,10]'::int4range AS int4range_val,
                NULL::int4 AS null_int,
                NULL::text AS null_text,

                -- Array types (main focus)
                ARRAY[1,2,3]::int4[] AS int4_arr,
                ARRAY[1,2]::int2[] AS int2_arr,
                ARRAY[1,2]::int8[] AS int8_arr,
                ARRAY[1.5,2.5]::float4[] AS float4_arr,
                ARRAY[1.5,2.5]::float8[] AS float8_arr,
                ARRAY[true,false]::bool[] AS bool_arr,
                ARRAY['a','b']::text[] AS text_arr,
                ARRAY['a','b']::varchar[] AS varchar_arr,
                ARRAY['2024-01-01'::date]::date[] AS date_arr,
                ARRAY['2024-01-01 12:00:00'::timestamp]::timestamp[] AS timestamp_arr,
                ARRAY[now()]::timestamptz[] AS timestamptz_arr,
                ARRAY['12:00:00'::time]::time[] AS time_arr,
                ARRAY['{"a":1}'::jsonb]::jsonb[] AS jsonb_arr,
                ARRAY[gen_random_uuid()]::uuid[] AS uuid_arr,
                ARRAY[1.23::numeric]::numeric[] AS numeric_arr,
                ARRAY['\xDEAD'::bytea]::bytea[] AS bytea_arr,

                -- Edge cases
                ARRAY[NULL::int4] AS arr_with_null,
                NULL::int4[] AS null_array,
                '{}'::int4[] AS empty_array
        "#;

        let result = client.execute_query(sql).await;

        match result {
            Ok(rows) => {
                assert!(
                    rows.len() >= 2,
                    "Should have header + at least 1 data row, got {} rows",
                    rows.len()
                );

                let headers = &rows[0];
                let data = &rows[1];

                // Verify no column returned the error placeholder
                for (i, value) in data.iter().enumerate() {
                    assert_ne!(
                        value,
                        "?error?",
                        "Column '{}' (index {}) returned error placeholder. \
                         All types should decode gracefully.",
                        headers.get(i).unwrap_or(&format!("col_{}", i)),
                        i
                    );
                }

                // Verify specific known values
                assert_eq!(
                    data[headers.iter().position(|h| h == "small_int").unwrap()],
                    "1"
                );
                assert_eq!(
                    data[headers.iter().position(|h| h == "integer_val").unwrap()],
                    "1"
                );
                assert_eq!(
                    data[headers.iter().position(|h| h == "big_int").unwrap()],
                    "1"
                );
                assert_eq!(
                    data[headers.iter().position(|h| h == "bool_val").unwrap()],
                    "true"
                );
                assert_eq!(
                    data[headers.iter().position(|h| h == "text_val").unwrap()],
                    "hello"
                );

                // Verify NULL values are empty strings
                assert_eq!(
                    data[headers.iter().position(|h| h == "null_int").unwrap()],
                    ""
                );
                assert_eq!(
                    data[headers.iter().position(|h| h == "null_text").unwrap()],
                    ""
                );
                assert_eq!(
                    data[headers.iter().position(|h| h == "null_array").unwrap()],
                    ""
                );

                // Verify empty array
                assert_eq!(
                    data[headers.iter().position(|h| h == "empty_array").unwrap()],
                    "{}"
                );

                // Verify array with NULL element contains "NULL"
                let arr_with_null =
                    &data[headers.iter().position(|h| h == "arr_with_null").unwrap()];
                assert!(
                    arr_with_null.contains("NULL"),
                    "Array with NULL element should contain 'NULL', got: {}",
                    arr_with_null
                );

                eprintln!("All {} columns decoded successfully!", headers.len());
            }
            Err(e) => {
                panic!(
                    "Query should not fail with graceful degradation enabled: {}",
                    e
                );
            }
        }
    }

    #[tokio::test]
    async fn test_array_agg_with_nulls() {
        // Skip if no database available
        let database_url = match std::env::var("DATABASE_URL") {
            Ok(url) => url,
            Err(_) => {
                eprintln!("Skipping test_array_agg_with_nulls: DATABASE_URL not set");
                return;
            }
        };

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            ..Default::default()
        };

        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect(&database_url)
            .await;

        let pool = match pool {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Skipping: could not connect to database: {}", e);
                return;
            }
        };

        let metadata_provider = PostgreSQLMetadataProvider::new(pool.clone());
        let client = PostgreSQLClient {
            pool,
            connection_info,
            current_database: "test".to_string(),
            metadata_provider,
            session: tokio::sync::Mutex::new(SessionState {
                conn: None,
                backend_pid: None,
                clean: true,
                in_transaction: false,
                lost_transaction: false,
            }),
        };

        // Test ARRAY_AGG over NULL values - this is the exact scenario from the user's bug
        let sql = "SELECT ARRAY_AGG(x) AS agg_result FROM (SELECT NULL::int4 AS x) sub";

        let result = client.execute_query(sql).await;
        match result {
            Ok(rows) => {
                assert!(rows.len() >= 2, "Should have header + data row");
                let value = &rows[1][0];
                assert_ne!(
                    value, "?error?",
                    "ARRAY_AGG over NULL should not produce error placeholder"
                );
                eprintln!("ARRAY_AGG(NULL) result: {}", value);
            }
            Err(e) => {
                panic!("ARRAY_AGG query should not fail: {}", e);
            }
        }

        // Test ARRAY_AGG producing a real integer array
        let sql2 = "SELECT ARRAY_AGG(x) AS agg_ints FROM generate_series(1, 3) AS x";
        let result2 = client.execute_query(sql2).await;
        match result2 {
            Ok(rows) => {
                assert!(rows.len() >= 2);
                let value = &rows[1][0];
                assert_ne!(value, "?error?");
                // Should contain 1, 2, 3 in some array format
                assert!(
                    value.contains('1') && value.contains('2') && value.contains('3'),
                    "ARRAY_AGG should contain 1, 2, 3, got: {}",
                    value
                );
                eprintln!("ARRAY_AGG(1..3) result: {}", value);
            }
            Err(e) => {
                panic!("ARRAY_AGG query should not fail: {}", e);
            }
        }
    }

    /// Regex operators are native PostgreSQL syntax and must reach the server
    /// untranslated (unlike the other backends, which rewrite them).
    #[tokio::test]
    async fn test_regex_operators_are_native() {
        let database_url = match std::env::var("DATABASE_URL") {
            Ok(url) => url,
            Err(_) => {
                eprintln!("Skipping test_regex_operators_are_native: DATABASE_URL not set");
                return;
            }
        };

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            ..Default::default()
        };

        let pool = match PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect(&database_url)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Skipping: could not connect to database: {}", e);
                return;
            }
        };

        let metadata_provider = PostgreSQLMetadataProvider::new(pool.clone());
        let client = PostgreSQLClient {
            pool,
            connection_info,
            current_database: "test".to_string(),
            metadata_provider,
            session: tokio::sync::Mutex::new(SessionState {
                conn: None,
                backend_pid: None,
                clean: true,
                in_transaction: false,
                lost_transaction: false,
            }),
        };

        let sql = "SELECT \
            CASE WHEN 'key=AKIAIOSFODNN7EXAMPLE' ~ 'AKIA[0-9A-Z]{16}' THEN 'yes' ELSE 'no' END AS m, \
            CASE WHEN 'ABC' ~* 'abc' THEN 'yes' ELSE 'no' END AS ci, \
            CASE WHEN 'abc' !~ 'xyz' THEN 'yes' ELSE 'no' END AS n";
        let rows = client.execute_query(sql).await.unwrap();
        assert_eq!(rows[1], vec!["yes", "yes", "yes"]);
    }

    /// Round 4, item 10, against a server: multi-dimensional arrays print as
    /// PostgreSQL prints them, for the element types decoded, and never as
    /// raw bytes.
    #[tokio::test]
    async fn live_multi_dimensional_arrays_print_by_their_dimensions() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping: DATABASE_URL not set");
            return;
        };
        let client = PostgreSQLClient::new(ConnectionInfo::parse_url(&url).unwrap())
            .await
            .unwrap();
        for (select, expected) in [
            ("ARRAY[ARRAY[1,2],ARRAY[3,4]]", "{{1,2},{3,4}}"),
            ("ARRAY[ARRAY[1,2],ARRAY[3,4]]::int2[]", "{{1,2},{3,4}}"),
            ("ARRAY[ARRAY[1,2],ARRAY[3,4]]::int8[]", "{{1,2},{3,4}}"),
            ("ARRAY[[[1,2]],[[3,4]]]", "{{{1,2}},{{3,4}}}"),
            (
                "ARRAY[ARRAY['a','b c'],ARRAY[NULL,'d']]",
                r#"{{a,"b c"},{NULL,d}}"#,
            ),
            (
                "ARRAY[ARRAY['','NULL'],ARRAY['q\"x','y,z']]",
                r#"{{"","NULL"},{"q\"x","y,z"}}"#,
            ),
            ("ARRAY[ARRAY[true,false]]", "{{t,f}}"),
            ("ARRAY[ARRAY[1.5::float8,2]]", "{{1.5,2}}"),
            (
                "ARRAY[ARRAY[1.50,2],ARRAY[3,4.125]]::numeric[]",
                "{{1.50,2},{3,4.125}}",
            ),
            (
                "ARRAY[ARRAY['12345678-9abc-def0-1234-56789abcdef0'::uuid]]",
                "{{12345678-9abc-def0-1234-56789abcdef0}}",
            ),
            (
                "ARRAY[ARRAY['2024-02-29'::date, '2000-01-01']]",
                "{{2024-02-29,2000-01-01}}",
            ),
            ("(ARRAY[ARRAY[1,2],ARRAY[3,4]])[2:2][1:2]", "{{3,4}}"),
        ] {
            let rows = client
                .execute_query(&format!("SELECT {select} AS a"))
                .await
                .unwrap_or_else(|e| panic!("{select}: {e}"));
            assert_eq!(rows[1][0], expected, "{select}");
        }
        // a 1-D interval array used to come out as raw bytes too
        let rows = client
            .execute_query("SELECT ARRAY['1 day 02:00:00'::interval, '3 months']::interval[] AS a")
            .await
            .unwrap();
        assert!(
            !rows[1][0].contains('\u{0}') && !rows[1][0].starts_with("\\x"),
            "{:?}",
            rows[1][0]
        );
        assert!(
            rows[1][0].starts_with('{') && rows[1][0].contains("day"),
            "{:?}",
            rows[1][0]
        );
        // an element type with no decoder is an error naming the way out
        let error = client
            .execute_query("SELECT ARRAY[ARRAY['(1,2)'::point]] AS a")
            .await;
        match error {
            Ok(rows) => assert!(
                !rows[1][0].contains('\u{0}'),
                "raw bytes shown as data: {:?}",
                rows[1][0]
            ),
            Err(e) => assert!(
                e.to_string().contains("::text") || e.to_string().contains("decode"),
                "{e}"
            ),
        }
    }

    /// A `SELECT *` must not fail because one column is an array of a type
    /// with no built-in decoder: enum, domain, composite and extension
    /// (citext) elements, network types, NULL elements and nested arrays all
    /// print exactly as the server prints them (`expr::text`).
    #[tokio::test]
    async fn live_arrays_of_enum_domain_composite_and_network_types_print() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping: DATABASE_URL not set");
            return;
        };
        let client = PostgreSQLClient::new(ConnectionInfo::parse_url(&url).unwrap())
            .await
            .unwrap();
        for sql in [
            "DROP TABLE IF EXISTS v1c_arr",
            "DROP TYPE IF EXISTS v1c_pt",
            "DROP DOMAIN IF EXISTS v1c_dom",
            "DROP TYPE IF EXISTS v1c_mood",
            "CREATE TYPE v1c_mood AS ENUM ('happy', 'sad', 'in love')",
            "CREATE DOMAIN v1c_dom AS text",
            "CREATE TYPE v1c_pt AS (x int, label text, m v1c_mood, tags text[])",
        ] {
            client.execute_query(sql).await.unwrap();
        }
        let have_citext = client
            .execute_query("CREATE EXTENSION IF NOT EXISTS citext")
            .await
            .is_ok();
        let mut cases = vec![
            "ARRAY['happy','sad']::v1c_mood[]",
            "ARRAY['happy',NULL,'in love']::v1c_mood[]",
            "ARRAY[ARRAY['happy','sad'],ARRAY['sad','in love']]::v1c_mood[]",
            "'{}'::v1c_mood[]",
            "ARRAY['a','b c',NULL,'']::v1c_dom[]",
            "ARRAY['10.0.0.1','::1','10.0.0.0/8','2001:db8::/32']::inet[]",
            "ARRAY['10.0.0.0/8','::/0']::cidr[]",
            "ARRAY['08:00:2b:01:02:03']::macaddr[]",
            "ARRAY['08:00:2b:01:02:03:04:05']::macaddr8[]",
            "ARRAY[ROW(1,'a b','happy',ARRAY['q','r s'])::v1c_pt, NULL, ROW(NULL,'x,y\"z',NULL,NULL)::v1c_pt]",
            "ARRAY[ROW(1,'p','sad',NULL)::v1c_pt]",
        ];
        if have_citext {
            cases.push("ARRAY['Abc','b c',NULL]::citext[]");
        }
        for expr in cases {
            let expected = client
                .execute_query(&format!("SELECT ({expr})::text AS t"))
                .await
                .unwrap()[1][0]
                .clone();
            let got = client
                .execute_query(&format!("SELECT {expr} AS a"))
                .await
                .unwrap_or_else(|e| panic!("{expr}: {e}"));
            assert_eq!(got[1][0], expected, "{expr}");
        }

        // one such column does not take the whole row with it
        for sql in [
            "CREATE TABLE v1c_arr (id int, moods v1c_mood[], addrs inet[], note text)",
            "INSERT INTO v1c_arr VALUES (1, '{happy,sad}', '{10.0.0.1}', 'n')",
            "INSERT INTO v1c_arr VALUES (2, NULL, NULL, 'm')",
        ] {
            client.execute_query(sql).await.unwrap();
        }
        let rows = client
            .execute_query("SELECT * FROM v1c_arr ORDER BY id")
            .await
            .unwrap();
        assert_eq!(rows[1], ["1", "{happy,sad}", "{10.0.0.1}", "n"]);
        assert_eq!(rows[2], ["2", "", "", "m"]);
        for sql in [
            "DROP TABLE v1c_arr",
            "DROP TYPE v1c_pt",
            "DROP DOMAIN v1c_dom",
            "DROP TYPE v1c_mood",
        ] {
            client.execute_query(sql).await.unwrap();
        }
    }

    /// Every cell below must read as the server's own `::text` does. This is
    /// what keeps a type from being shown as its raw bytes.
    #[tokio::test]
    async fn live_cells_read_like_the_servers_own_text() {
        let Ok(database_url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping: DATABASE_URL not set");
            return;
        };
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect(&database_url)
            .await
            .expect("DATABASE_URL is set but does not answer");
        let mut conn = pool.acquire().await.unwrap();
        for setup in [
            "SET TimeZone = 'UTC'",
            "CREATE TYPE pg_temp.floats AS RANGE (subtype = float8)",
            "CREATE TYPE pg_temp.mood AS ENUM ('so so', 'ok')",
            "CREATE TYPE pg_temp.pair AS (a int, b tstzrange)",
            "CREATE DOMAIN pg_temp.small AS numeric CHECK (VALUE < 10)",
        ] {
            unnamed_query(setup).execute(&mut *conn).await.unwrap();
        }
        let expressions = r#"
            'NaN'::numeric
            '-Infinity'::numeric
            0::numeric
            -0.00::numeric
            12.3400::numeric
            10000::numeric
            -100000001.00010::numeric
            1e40::numeric
            123456789012345678901234567890.123456789::numeric
            0.000000000000000000000000000000001::numeric
            ARRAY['NaN',1.50,NULL,1e40]::numeric[]
            1.5::pg_temp.small
            B'101'::bit(3)
            B'10110011101'::varbit
            B''::varbit
            ARRAY[B'101'::bit(3)]
            '[1,5)'::int4range
            'empty'::int4range
            '(,)'::int4range
            '(,5)'::int8range
            '(1.5,2.5]'::numrange
            '[2026-01-01,2026-02-01)'::daterange
            '[infinity,)'::daterange
            '[2026-01-01 00:00:00.5,)'::tsrange
            '[2026-01-01 00:00+00,infinity)'::tstzrange
            ARRAY['[1,5)'::int4range, NULL]
            '{[1,3),[5,8)}'::int4multirange
            '{}'::datemultirange
            '{[2026-01-01 00:00+00,)}'::tstzmultirange
            '[1.5,1e20)'::pg_temp.floats
            ARRAY['[1.5,)'::pg_temp.floats]
            'so so'::pg_temp.mood
            ARRAY['so so','ok']::pg_temp.mood[]
            ROW(1,'[2026-01-01 00:00+00,)')::pg_temp.pair
            ROW(1,'a b',NULL,'','q"\',2.50)
            ROW(ROW(1,2),ARRAY['x,y'])
            ARRAY[ROW(1,'a')]
            ARRAY['NULL',NULL,'null','','a b','a"b','a\b','{x}','a,b',E'a\nb','é']::text[]
            ARRAY['NULL',NULL]::varchar[]
            ARRAY['null'::jsonb, NULL]
            ARRAY['infinity','2026-01-01','0044-03-15 BC']::date[]
            ARRAY['-infinity','2026-01-01 01:02:03']::timestamp[]
            '0001-01-01'::date
            '0001-12-31 BC'::date
            '4713-01-01 BC'::date
            '9999-12-31'::date
            '10000-01-01'::date
            '5874897-12-31'::date
            '0044-03-15 12:00:00.25 BC'::timestamp
            '294276-12-31 23:59:59.999999'::timestamp
            '10000-01-01 00:00+00'::timestamptz
            '-infinity'::timestamptz
            '24:00:00'::time
            '23:59:59.999999'::time
            ARRAY['24:00:00','00:00:00']::time[]
            '(1,2)'::point
            '(1e-7,-1.5e300)'::point
            '((0,0),(1,1))'::box
            ARRAY['((0,0),(1,1))'::box, '((0,0),(2,2))'::box]
            ROW(ARRAY['[1,2)'::int4range], ARRAY['1.5'::numeric], ARRAY[now()] = ARRAY[now()])
            '<(0,0),2>'::circle
            '[(0,0),(1,1)]'::lseg
            '{1,2,3}'::line
            '[(0,0),(1,1)]'::path
            '((0,0),(1,1))'::path
            '((0,0),(1,1),(2,0))'::polygon
            '08:00:2b:01:02:03'::macaddr
            '08:00:2b:01:02:03:04:05'::macaddr8
            ARRAY['08:00:2b:01:02:03'::macaddr]
            to_tsvector('english', 'The fat cats ate rats, rats')
            setweight('a:1 b:2,3'::tsvector, 'A') || 'it''s:4B back\\slash'::tsvector
            ''::tsvector
            'a & b'::tsquery
            'a & (b | !c) & !(d | e:*AB)'::tsquery
            '(a | b) <-> c <3> d'::tsquery
            'a <-> (b <-> c)'::tsquery
            '!(a <-> b) | !!c'::tsquery
            'a <-> (b & c) | d & (e & f)'::tsquery
            '16/B374D848'::pg_lsn
            '0/0'::pg_lsn
            4294967295::oid
            '5'::xid
            '5'::xid8
            '7'::cid
            '(12,3)'::tid
            '10:20:10,14'::txid_snapshot
            '10:10:'::pg_snapshot
            '1 2 3'::int2vector
            '1 2'::oidvector
            '$.a[*] ? (@.b > 1)'::jsonpath
            '<a>b</a>'::xml
            'x'::"char"
            'abc'::name
            '10.0.0.1/8'::inet
            '\xdeadbeef'::bytea
            ARRAY['\xde'::bytea, NULL]
        "#;
        let mut wrong = Vec::new();
        for expression in expressions
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            let sql = format!("SELECT {expression}, ({expression})::text");
            let rows = fetch_all_or_text(&mut conn, &sql).await.unwrap();
            let expected: String = rows[0].get(1);
            let shown = format_postgresql_value(&rows[0], 0);
            if shown.as_deref().ok() != Some(expected.as_str()) {
                wrong.push(format!("{expression}: {shown:?}, expected {expected:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));

        // Not the server's text, on purpose: the amount without the locale's
        // sign and separators, and the number behind a `reg*` name
        let row = unnamed_query(
            "SELECT (-1234567.89)::money, ARRAY[12.5::money], 'pg_class'::regclass, \
             '2026-01-01 01:02:03+00'::timestamptz",
        )
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        let cells: Vec<String> = (0..4)
            .map(|i| format_postgresql_value(&row, i).unwrap())
            .collect();
        assert_eq!(
            cells,
            [
                "-1234567.89",
                "{12.50}",
                "1259",
                "2026-01-01T01:02:03+00:00"
            ]
        );
    }

    /// sqlx 0.8 panicked on these values
    #[tokio::test]
    async fn live_infinite_dates_print_the_way_psql_prints_them() {
        let Ok(database_url) = std::env::var("DATABASE_URL") else {
            eprintln!("skipping: DATABASE_URL is not set");
            return;
        };
        let info = ConnectionInfo::parse_url(&database_url).unwrap();
        let client = PostgreSQLClient::new(info).await.unwrap();
        let rows = client
            .execute_query(
                "SELECT 'infinity'::timestamptz, '-infinity'::timestamp, \
                 'infinity'::date, '-infinity'::date, '2026-01-02'::date",
            )
            .await
            .unwrap();
        assert_eq!(
            rows[1],
            [
                "infinity",
                "-infinity",
                "infinity",
                "-infinity",
                "2026-01-02"
            ]
        );
    }

    /// With `statement_cache_capacity(0)` sqlx still names a prepared
    /// statement per query and never closes it: a long session grew
    /// `pg_prepared_statements` without bound. No query of the session
    /// connection (statements and the `describe` behind column names) may
    /// leave one behind.
    #[tokio::test]
    async fn live_the_session_leaves_no_prepared_statements_behind() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping: DATABASE_URL not set");
            return;
        };
        let client = PostgreSQLClient::new(ConnectionInfo::parse_url(&url).unwrap())
            .await
            .unwrap();
        async fn prepared(client: &PostgreSQLClient) -> i64 {
            client
                .execute_query("SELECT count(*)::text FROM pg_prepared_statements")
                .await
                .unwrap()[1][0]
                .parse::<i64>()
                .unwrap()
        }
        let before = prepared(&client).await;
        for n in 0..50 {
            client
                .execute_query(&format!("SELECT {n} AS a, 'x' AS b"))
                .await
                .unwrap();
        }
        // a statement with no rows goes through `describe` for its columns
        for n in 0..10 {
            client
                .execute_query(&format!("SELECT {n} AS a WHERE false"))
                .await
                .unwrap();
        }
        let after = prepared(&client).await;
        assert_eq!(
            after,
            before,
            "{} prepared statements left on the session after 60 queries",
            after - before
        );
    }

    /// `aclitem` has no binary form: such a column failed the whole statement.
    #[tokio::test]
    async fn live_a_type_without_a_binary_form_is_read_as_text() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping: DATABASE_URL not set");
            return;
        };
        let client = PostgreSQLClient::new(ConnectionInfo::parse_url(&url).unwrap())
            .await
            .unwrap();
        let sql = "SELECT relname, relacl FROM pg_class WHERE relname = 'pg_class'";
        let rows = client.execute_query(sql).await.unwrap();
        assert_eq!(rows[1][0], "pg_class");
        assert!(rows[1][1].starts_with('{'), "{:?}", rows[1]);
        // A transaction is aborted by then: the error names the cause
        client.execute_query("BEGIN").await.unwrap();
        let error = client.execute_query(sql).await.unwrap_err().to_string();
        assert!(error.contains("aclitem"), "{error}");
        client.execute_query("ROLLBACK").await.unwrap();
    }

    /// Numbers inside JSON are shown as the server wrote them.
    #[tokio::test]
    async fn live_json_numbers_keep_their_digits() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping: DATABASE_URL not set");
            return;
        };
        let client = PostgreSQLClient::new(ConnectionInfo::parse_url(&url).unwrap())
            .await
            .unwrap();
        let rows = client
            .execute_query(
                r#"SELECT '{"big": 12345678901234567890123, "price": 1.10}'::jsonb AS b,
                          '[1e2, 1.10, {"a": 1, "a": 2}]'::json AS j,
                          ARRAY['{"n": 99999999999999999999.5}'::jsonb] AS arr"#,
            )
            .await
            .unwrap();
        assert!(
            rows[1][0].contains("12345678901234567890123") && rows[1][0].contains("1.10"),
            "{:?}",
            rows[1]
        );
        assert!(
            rows[1][1].contains("1e2") && rows[1][1].contains("1.10"),
            "{:?}",
            rows[1]
        );
        assert!(
            rows[1][2].contains("99999999999999999999.5"),
            "{:?}",
            rows[1]
        );
        let raw = client
            .execute_query_raw_json(
                r#"SELECT '{"big": 12345678901234567890123}'::jsonb, '{"a": 1, "a": 2}'::json"#,
            )
            .await
            .unwrap();
        assert_eq!(raw[1][0], r#"{"big":12345678901234567890123}"#);
        // `json` keeps a repeated key, and so do we
        assert_eq!(raw[1][1], r#"{"a":1,"a":2}"#);
    }

    #[tokio::test]
    async fn live_a_server_error_names_no_line_of_the_servers_source() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping: DATABASE_URL not set");
            return;
        };
        let client = PostgreSQLClient::new(ConnectionInfo::parse_url(&url).unwrap())
            .await
            .unwrap();
        let expected = "error returned from database: syntax error at or near \"x\"";
        let error = client.execute_query("SELECT 1\nfrm x").await.unwrap_err();
        assert!(error.to_string().ends_with(expected), "{error}");
        let error = client.test_query("SELECT 1\nfrm x").await.unwrap_err();
        assert!(error.to_string().ends_with(expected), "{error}");
        let error = db_err(
            unnamed_query("SELECT 1\nfrm x")
                .execute(&client.pool)
                .await
                .unwrap_err(),
        );
        assert!(error.to_string().ends_with(expected), "{error}");
    }

    /// sqlx 0.9.1 cannot describe a multirange. Such a statement still answers,
    /// runs once, and leaves the session and its open transaction in place.
    #[tokio::test]
    async fn live_a_multirange_column_is_read_and_its_statement_runs_once() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping: DATABASE_URL not set");
            return;
        };
        let client = PostgreSQLClient::new(ConnectionInfo::parse_url(&url).unwrap())
            .await
            .unwrap();
        client.execute_query("BEGIN").await.unwrap();
        client
            .execute_query("CREATE TEMP TABLE spans (id serial, at int4multirange, note text)")
            .await
            .unwrap();
        let rows = client
            .execute_query(
                "INSERT INTO spans (at) VALUES ('{[1,3),[5,8)}') \
                 RETURNING *, true AS ok, ARRAY[1,NULL] AS list, 1.50 AS n",
            )
            .await
            .unwrap();
        assert_eq!(rows[0], ["id", "at", "note", "ok", "list", "n"]);
        assert_eq!(
            rows[1],
            ["1", "{[1,3),[5,8)}", "", "true", "{1,NULL}", "1.50"]
        );
        // Same transaction (the table is still there), one row inserted
        let rows = client
            .execute_query("SELECT count(*) FROM spans")
            .await
            .unwrap();
        assert_eq!(rows[1], ["1"]);
        client.execute_query("ROLLBACK").await.unwrap();
    }

    /// Round 4, item 1: the same statement text must mean what it says NOW.
    /// sqlx caches a prepared statement per text; after DDL changed the
    /// table the server refuses the cached one ("cached plan must not change
    /// result type"), and a `SET search_path` must move the same text to the
    /// other schema.
    #[tokio::test]
    async fn live_the_same_text_after_ddl_or_a_search_path_change_runs() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("Skipping: DATABASE_URL not set");
            return;
        };
        let info = ConnectionInfo::parse_url(&url).unwrap();
        let client = PostgreSQLClient::new(info).await.unwrap();
        for sql in [
            "DROP TABLE IF EXISTS v1b_pc",
            "DROP SCHEMA IF EXISTS v1b_s1 CASCADE",
            "DROP SCHEMA IF EXISTS v1b_s2 CASCADE",
            "CREATE TABLE v1b_pc (a int)",
            "INSERT INTO v1b_pc VALUES (1)",
        ] {
            client.execute_query(sql).await.unwrap();
        }
        let select = "SELECT * FROM v1b_pc";
        for _ in 0..2 {
            assert_eq!(client.execute_query(select).await.unwrap()[0], ["a"]);
        }
        client
            .execute_query("ALTER TABLE v1b_pc ADD COLUMN b int DEFAULT 7")
            .await
            .unwrap();
        let rows = client.execute_query(select).await.unwrap();
        assert_eq!(rows[0], ["a", "b"], "the new column is seen");
        assert_eq!(rows[1], ["1", "7"]);
        client.execute_query("DROP TABLE v1b_pc").await.unwrap();
        client
            .execute_query("CREATE TABLE v1b_pc AS SELECT 'x'::text AS z")
            .await
            .unwrap();
        assert_eq!(client.execute_query(select).await.unwrap()[0], ["z"]);
        client.execute_query("DROP TABLE v1b_pc").await.unwrap();

        // the same text, another schema
        for sql in [
            "CREATE SCHEMA v1b_s1",
            "CREATE SCHEMA v1b_s2",
            "CREATE TABLE v1b_s1.t AS SELECT 1 AS n",
            "CREATE TABLE v1b_s2.t AS SELECT 2 AS n",
        ] {
            client.execute_query(sql).await.unwrap();
        }
        for (schema, expected) in [("v1b_s1", "1"), ("v1b_s2", "2"), ("v1b_s1", "1")] {
            client
                .execute_query(&format!("SET search_path = {schema}"))
                .await
                .unwrap();
            for _ in 0..2 {
                assert_eq!(
                    client.execute_query("SELECT n FROM t").await.unwrap()[1],
                    [expected],
                    "in {schema}"
                );
            }
        }
        client.execute_query("RESET search_path").await.unwrap();
        client
            .execute_query("DROP SCHEMA v1b_s1 CASCADE")
            .await
            .unwrap();
        client
            .execute_query("DROP SCHEMA v1b_s2 CASCADE")
            .await
            .unwrap();
    }
}
