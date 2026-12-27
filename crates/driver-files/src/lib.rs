//! DataFusion implementation for file format support (Parquet, CSV, JSON)
use async_trait::async_trait;
use datafusion::arrow::array::{
    BinaryArray, BinaryViewArray, FixedSizeBinaryArray, LargeBinaryArray, LargeStringArray,
    RecordBatch, StringArray, StringViewArray,
};
use datafusion::arrow::datatypes::{DataType, Schema};
use datafusion::datasource::file_format::options::{
    CsvReadOptions, JsonReadOptions, ParquetReadOptions,
};
use datafusion::execution::SessionStateBuilder;
use datafusion::execution::context::SessionContext;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::prelude::{DataFrame, SessionConfig};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, DatabaseType, DatabaseTypeExt, DisplayRows,
    MetadataProvider, ResultRequest, ServerInfo, StructuredQueryResult,
};
use dbcrust_core::model::{ColumnInfo, TableDetails};
use futures_util::StreamExt;
use paths::{Compression, FileFamily, NameSource, PathPlan, eligible, expand_glob, plan_path};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::debug;

mod paths;

/// DataFusion errors as a [`DatabaseError`] (`DataFusion error: …`). The file
/// engines (Parquet, CSV, JSON) share this client, so the variant only selects
/// the DataFusion error text.
fn db_err(error: datafusion::error::DataFusionError) -> DatabaseError {
    DatabaseError::driver(DatabaseType::Parquet, error)
}

const DEFAULT_DATAFUSION_MEMORY_LIMIT_BYTES: usize = 512 * 1024 * 1024;
const DEFAULT_DATAFUSION_BATCH_SIZE: usize = 256;
const DEFAULT_DATAFUSION_MAX_RESULT_ROWS: usize = 10_000;
const DEFAULT_DATAFUSION_MAX_CELL_CHARS: usize = 2_048;
const DEFAULT_DATAFUSION_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_DATAFUSION_MAX_QUERY_SECONDS: usize = 60;

/// Text DataFusion results have always used for a top-level SQL NULL cell.
/// Structured `None` cells render back to this in the legacy display path.
const DATAFUSION_NULL_DISPLAY: &str = "NULL";

/// The limits one result is read under: the engine's own, or what the caller
/// asked for ([`ResultRequest`]).
#[derive(Debug, Clone, Copy)]
struct StreamPlan {
    max_rows: usize,
    max_cell_chars: usize,
}

/// A streamed result and the reason a limit stopped it, if one did.
struct Streamed {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    column_count: usize,
    cut_reason: Option<String>,
}

impl Streamed {
    /// The notice for a person, as one row of text under the columns.
    fn notice_row(&self, reason: String) -> Vec<Option<String>> {
        DataFusionClient::truncation_notice_row(self.column_count, reason)
    }

    /// Rows and notice together, the notice being the last row (the shape
    /// `execute_query_structured` has always had).
    fn into_structured(mut self) -> StructuredQueryResult {
        if let Some(reason) = self.cut_reason.take() {
            let notice = self.notice_row(reason);
            self.rows.push(notice);
        }
        StructuredQueryResult {
            columns: self.columns,
            rows: self.rows,
        }
    }
}

#[derive(Debug, Clone)]
struct DataFusionSafetyLimits {
    memory_limit_bytes: usize,
    target_partitions: usize,
    batch_size: usize,
    max_result_rows: usize,
    max_cell_chars: usize,
    max_output_bytes: usize,
    max_query_seconds: usize,
}

impl DataFusionSafetyLimits {
    fn from_connection_info(connection_info: &ConnectionInfo) -> Self {
        let default_partitions = std::thread::available_parallelism()
            .map(|parallelism| parallelism.get().min(2))
            .unwrap_or(2)
            .max(1);

        Self {
            memory_limit_bytes: Self::setting(
                &connection_info.options,
                "datafusion_memory_limit_bytes",
                "DBCRUST_DATAFUSION_MEMORY_LIMIT_BYTES",
                DEFAULT_DATAFUSION_MEMORY_LIMIT_BYTES,
                1,
            ),
            target_partitions: Self::setting(
                &connection_info.options,
                "datafusion_target_partitions",
                "DBCRUST_DATAFUSION_TARGET_PARTITIONS",
                default_partitions,
                1,
            ),
            batch_size: Self::setting(
                &connection_info.options,
                "datafusion_batch_size",
                "DBCRUST_DATAFUSION_BATCH_SIZE",
                DEFAULT_DATAFUSION_BATCH_SIZE,
                1,
            ),
            max_result_rows: Self::setting(
                &connection_info.options,
                "datafusion_max_result_rows",
                "DBCRUST_DATAFUSION_MAX_RESULT_ROWS",
                DEFAULT_DATAFUSION_MAX_RESULT_ROWS,
                0,
            ),
            max_cell_chars: Self::setting(
                &connection_info.options,
                "datafusion_max_cell_chars",
                "DBCRUST_DATAFUSION_MAX_CELL_CHARS",
                DEFAULT_DATAFUSION_MAX_CELL_CHARS,
                16,
            ),
            max_output_bytes: Self::setting(
                &connection_info.options,
                "datafusion_max_output_bytes",
                "DBCRUST_DATAFUSION_MAX_OUTPUT_BYTES",
                DEFAULT_DATAFUSION_MAX_OUTPUT_BYTES,
                1024,
            ),
            max_query_seconds: Self::setting(
                &connection_info.options,
                "datafusion_max_query_seconds",
                "DBCRUST_DATAFUSION_MAX_QUERY_SECONDS",
                DEFAULT_DATAFUSION_MAX_QUERY_SECONDS,
                1,
            ),
        }
    }

    /// The limits for one result. `request` is what the caller told the
    /// engine (`ResultRequest::rows`: `usize::MAX` = nothing, 0 = every row)
    /// and whether a program reads the cells. Asking for all the rows, or for
    /// more than the ceiling, lifts the row ceiling; the output byte cap
    /// stays: it is what keeps the process bounded when there is no row limit.
    /// A program gets complete cells, up to that byte cap.
    fn plan(&self, request: Option<ResultRequest>) -> StreamPlan {
        let Some(request) = request else {
            return StreamPlan {
                max_rows: self.max_result_rows,
                max_cell_chars: self.max_cell_chars,
            };
        };
        let max_rows = match request.rows {
            usize::MAX => self.max_result_rows,
            // a ceiling of 0 is a configured refusal, not a number to raise
            _ if self.max_result_rows == 0 => 0,
            0 => usize::MAX,
            // the probe row after the rows asked for must not be cut
            asked => self.max_result_rows.max(asked.saturating_add(1)),
        };
        StreamPlan {
            max_rows,
            max_cell_chars: if request.machine {
                self.max_output_bytes
            } else {
                self.max_cell_chars
            },
        }
    }

    fn setting(
        options: &std::collections::HashMap<String, String>,
        option_key: &str,
        env_key: &str,
        default_value: usize,
        min_value: usize,
    ) -> usize {
        let configured = options
            .get(option_key)
            .and_then(|value| value.parse::<usize>().ok())
            .or_else(|| {
                std::env::var(env_key)
                    .ok()
                    .and_then(|value| value.parse::<usize>().ok())
            })
            .unwrap_or(default_value);

        configured.max(min_value)
    }
}

/// One file chosen for a table, with the outer compression it needs undone.
#[derive(Debug, Clone)]
struct SelectedFile {
    path: PathBuf,
    compression: Compression,
}

/// The eligible files of a pattern (see [`FileFamily`] for the suffixes);
/// none is an error, and so is a matching file in an unreadable compression.
fn select_glob(
    plan: &paths::GlobPlan,
    family: FileFamily,
    pattern: &str,
) -> Result<Vec<SelectedFile>, DatabaseError> {
    let selected: Vec<SelectedFile> = expand_glob(plan)?
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            eligible(&name, family).map(|compression| SelectedFile { path, compression })
        })
        .collect();
    if selected.is_empty() {
        return Err(DatabaseError::ConnectionError(format!(
            "No {} files match '{pattern}'",
            family.label()
        )));
    }
    Ok(selected)
}

/// A selected file ready to be read.
#[derive(Debug)]
struct PreparedInput {
    /// File DataFusion reads (the original, or a temporary decompressed or
    /// converted copy).
    read_path: PathBuf,
    /// The user's file, for messages.
    label: String,
    /// Delimiter its name implies (tab for `.tsv`/`.tab`, else comma).
    inferred_delimiter: u8,
}

/// Prepared inputs, owning the temporary files they read.
#[derive(Debug)]
struct Prepared {
    inputs: Vec<PreparedInput>,
    temps: Vec<tempfile::NamedTempFile>,
    /// Files left out because they hold nothing at all (0 bytes, blank, or a
    /// JSON document with no record).
    skipped: usize,
}

fn prep_error(label: &str, action: &str, error: impl std::fmt::Display) -> DatabaseError {
    DatabaseError::ConnectionError(format!("Failed to {action} '{label}': {error}"))
}

/// Blocking file work: undo gzip, and turn every JSON document that is not
/// line-delimited into line-delimited JSON, each into its own temporary file.
fn prepare_inputs(
    selected: Vec<SelectedFile>,
    family: FileFamily,
) -> Result<Prepared, DatabaseError> {
    let mut prepared = Prepared {
        inputs: Vec::with_capacity(selected.len()),
        temps: Vec::new(),
        skipped: 0,
    };
    for file in selected {
        let label = file.path.to_string_lossy().into_owned();
        let name = file
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (logical, _) = paths::split_compression(&name);

        // The file the system would open (`link/../x.csv` resolves the link
        // first), so the `file:` URL built from it cannot name another file.
        let mut read_path = std::fs::canonicalize(&file.path).unwrap_or_else(|_| file.path.clone());
        match file.compression {
            Compression::None => {}
            Compression::Gzip => {
                let suffix = Path::new(&logical)
                    .extension()
                    .map(|ext| format!(".{}", ext.to_string_lossy()))
                    .unwrap_or_default();
                let temp = decompress_gzip(&read_path, &suffix, &label)?;
                read_path = temp.path().to_path_buf();
                prepared.temps.push(temp);
            }
            Compression::Unsupported(suffix) => {
                return Err(DatabaseError::ConnectionError(format!(
                    "'{label}' is compressed with {suffix}, which is not supported \
                     (only .gz and .gzip can be read)"
                )));
            }
        }

        if family != FileFamily::Parquet
            && is_blank_file(&read_path).map_err(|e| prep_error(&label, "read", e))?
        {
            // Nothing in it: zero rows, and no columns to disagree about.
            prepared.skipped += 1;
            continue;
        }

        if family == FileFamily::Json {
            let line_delimited_by_name = [".jsonl", ".ndjson", ".json-lines"]
                .iter()
                .any(|suffix| logical.ends_with(suffix));
            if !line_delimited_by_name
                && !looks_line_delimited(&read_path).map_err(|e| prep_error(&label, "read", e))?
            {
                let converted = convert_json_file(&read_path, &label)?;
                if is_blank_file(converted.path()).map_err(|e| prep_error(&label, "read", e))? {
                    // `[]`: a document with no record
                    prepared.skipped += 1;
                    continue;
                }
                read_path = converted.path().to_path_buf();
                prepared.temps.push(converted);
            }
        }

        let inferred_delimiter = if logical.ends_with(".tsv") || logical.ends_with(".tab") {
            b'\t'
        } else {
            b','
        };
        prepared.inputs.push(PreparedInput {
            read_path,
            label,
            inferred_delimiter,
        });
    }
    Ok(prepared)
}

/// Whether a file holds nothing but whitespace (only small files are read
/// to find out; a large one is never blank).
fn is_blank_file(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    const LIMIT: u64 = 64 * 1024;
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() > LIMIT {
        return Ok(false);
    }
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    Ok(content.iter().all(u8::is_ascii_whitespace))
}

/// For each column of a CSV file, whether its first records (as many as
/// schema inference reads) hold no value at all. Inference calls such a
/// column text, which would turn the same column of another file into text
/// too; knowing it carries no information lets the other files decide.
fn csv_columns_without_values(
    path: &Path,
    columns: usize,
    delimiter: u8,
    has_header: bool,
) -> std::io::Result<Vec<bool>> {
    use datafusion::arrow::csv::ReaderBuilder;
    use datafusion::arrow::datatypes::Field;
    let text = Arc::new(Schema::new(
        (0..columns)
            .map(|index| Field::new(format!("c{index}"), DataType::Utf8, true))
            .collect::<Vec<_>>(),
    ));
    let mut reader = ReaderBuilder::new(text)
        .with_header(has_header)
        .with_delimiter(delimiter)
        .with_batch_size(1000)
        .build(std::fs::File::open(path)?)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut empty = vec![true; columns];
    if let Some(batch) = reader.next() {
        let batch = batch.map_err(|e| std::io::Error::other(e.to_string()))?;
        for (index, flag) in empty.iter_mut().enumerate() {
            *flag = batch.column(index).null_count() == batch.num_rows();
        }
    }
    Ok(empty)
}

/// Stream-decompress a gzip file (concatenated members included) into a new
/// temporary file named with the logical suffix.
fn decompress_gzip(
    source: &Path,
    suffix: &str,
    label: &str,
) -> Result<tempfile::NamedTempFile, DatabaseError> {
    use std::io::Write;
    let input = std::fs::File::open(source).map_err(|e| prep_error(label, "open", e))?;
    let mut decoder = flate2::read::MultiGzDecoder::new(std::io::BufReader::new(input));
    let mut temp = tempfile::Builder::new()
        .prefix("dbcrust-")
        .suffix(suffix)
        .tempfile()
        .map_err(|e| prep_error(label, "create a temporary file for", e))?;
    std::io::copy(&mut decoder, &mut temp).map_err(|e| prep_error(label, "decompress", e))?;
    temp.flush()
        .map_err(|e| prep_error(label, "write the decompressed copy of", e))?;
    Ok(temp)
}

/// Whether the start of a JSON file is already line-delimited JSON: its
/// first (up to 1000) non-blank lines are each a complete JSON object.
fn looks_line_delimited(path: &Path) -> std::io::Result<bool> {
    use std::io::BufRead;
    let reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut records = 0;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if !matches!(
            serde_json::from_str::<serde_json::Value>(&line),
            Ok(serde_json::Value::Object(_))
        ) {
            return Ok(false);
        }
        records += 1;
        if records >= 1000 {
            break;
        }
    }
    Ok(records > 0)
}

/// Convert a regular JSON document (array, pretty-printed object, …) into a
/// temporary line-delimited JSON file.
fn convert_json_file(path: &Path, label: &str) -> Result<tempfile::NamedTempFile, DatabaseError> {
    let content = std::fs::read_to_string(path).map_err(|e| prep_error(label, "read", e))?;
    let ndjson = DataFusionClient::convert_json_to_ndjson(&content)
        .map_err(|e| prep_error(label, "convert JSON file", e))?;
    let mut temp = tempfile::Builder::new()
        .prefix("dbcrust-")
        .suffix(".json")
        .tempfile()
        .map_err(|e| prep_error(label, "create a temporary file for", e))?;
    std::io::Write::write_all(&mut temp, ndjson.as_bytes())
        .and_then(|()| std::io::Write::flush(&mut temp))
        .map_err(|e| prep_error(label, "write the converted copy of", e))?;
    Ok(temp)
}

/// The one delimiter every file's name implies; two different ones need an
/// explicit `delimiter=` option.
fn common_delimiter(inputs: &[PreparedInput]) -> Result<u8, DatabaseError> {
    let first = inputs
        .first()
        .map_or(b',', |input| input.inferred_delimiter);
    if let Some(other) = inputs
        .iter()
        .find(|input| input.inferred_delimiter != first)
    {
        return Err(DatabaseError::ConnectionError(format!(
            "The matched files need different CSV delimiters (e.g. '{}'); \
             add a delimiter option such as ?delimiter=%2C to read them as one table",
            other.label
        )));
    }
    Ok(first)
}

/// An absolute path as an encoded `file:` URL, so no character in it can be
/// read as a pattern.
fn file_url(path: &Path) -> Result<String, DatabaseError> {
    url::Url::from_file_path(path)
        .map(String::from)
        .map_err(|()| {
            DatabaseError::ConnectionError(format!(
                "Cannot read '{}' as a file URL",
                path.display()
            ))
        })
}

fn read_error(family: FileFamily, label: &str, error: &dyn std::fmt::Display) -> DatabaseError {
    DatabaseError::ConnectionError(format!(
        "Failed to read {} file '{label}': {error}",
        family.label()
    ))
}

fn describe_columns(schema: &Schema) -> String {
    schema
        .fields()
        .iter()
        .map(|field| format!("{}: {}", field.name(), field.data_type()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The type two files' column of the same name widens to: no information
/// (`Null`) yields to the other side, the same type stays, integers and
/// floats become floats, and anything else is text.
fn widen_type(a: &DataType, b: &DataType) -> DataType {
    match (a, b) {
        (DataType::Null, other) | (other, DataType::Null) => other.clone(),
        (a, b) if a == b => a.clone(),
        (DataType::Int64, DataType::Float64) | (DataType::Float64, DataType::Int64) => {
            DataType::Float64
        }
        _ => DataType::Utf8,
    }
}

/// The schema the combined table is read with.
///
/// CSV files must have the same column names in the same order (they are
/// read by position); their types are widened with [`widen_type`] (a column
/// with no value in any file is text). Parquet and JSON files are merged by
/// column name: a column missing from some files reads as NULL there, and a
/// column whose types cannot be merged is an error.
fn common_schema(
    family: FileFamily,
    inputs: &[PreparedInput],
    schemas: &[Arc<Schema>],
) -> Result<Arc<Schema>, DatabaseError> {
    use datafusion::arrow::datatypes::Field;
    if family != FileFamily::Csv {
        let merged = Schema::try_merge(schemas.iter().map(|schema| schema.as_ref().clone()))
            .map_err(|e| {
                DatabaseError::ConnectionError(format!(
                    "The matched {} files have incompatible schemas: {e}",
                    family.label()
                ))
            })?;
        // `try_merge` keeps a column's nullability from the files that have
        // it; a file without the column reads it as NULL.
        let fields: Vec<Field> = merged
            .fields()
            .iter()
            .map(|field| {
                let everywhere = schemas
                    .iter()
                    .all(|schema| schema.field_with_name(field.name()).is_ok());
                if everywhere {
                    field.as_ref().clone()
                } else {
                    field.as_ref().clone().with_nullable(true)
                }
            })
            .collect();
        return Ok(Arc::new(Schema::new(fields)));
    }

    let (Some(first), Some(first_input)) = (schemas.first(), inputs.first()) else {
        return Err(DatabaseError::ConnectionError(
            "No files to read".to_string(),
        ));
    };
    let mut types: Vec<DataType> = first
        .fields()
        .iter()
        .map(|field| field.data_type().clone())
        .collect();
    for (schema, input) in schemas.iter().zip(inputs).skip(1) {
        let same_names = schema.fields().len() == first.fields().len()
            && schema
                .fields()
                .iter()
                .zip(first.fields())
                .all(|(a, b)| a.name() == b.name());
        if !same_names {
            return Err(DatabaseError::ConnectionError(format!(
                "The matched {} files do not share one schema: '{}' has columns ({}) but '{}' \
                 has ({})",
                family.label(),
                input.label,
                describe_columns(schema),
                first_input.label,
                describe_columns(first),
            )));
        }
        for (widened, field) in types.iter_mut().zip(schema.fields()) {
            *widened = widen_type(widened, field.data_type());
        }
    }
    Ok(Arc::new(Schema::new(
        first
            .fields()
            .iter()
            .zip(types)
            .map(|(field, data_type)| {
                // A column that no file has a value for is text
                let data_type = if data_type == DataType::Null {
                    DataType::Utf8
                } else {
                    data_type
                };
                Field::new(field.name(), data_type, true)
            })
            .collect::<Vec<_>>(),
    )))
}

/// DataFusion client for querying file formats (Parquet, CSV, JSON, etc.)
pub struct DataFusionClient {
    /// DataFusion session context (shared with metadata provider)
    ctx: Arc<SessionContext>,

    /// Connection information
    connection_info: ConnectionInfo,

    /// Registered tables: the absolute path or pattern as resolved (symlinks
    /// not followed) -> the table's name
    registered_tables: std::collections::HashMap<String, String>,

    /// Metadata provider
    metadata_provider: DataFusionMetadataProvider,

    /// Conservative DataFusion resource and output safety limits
    safety_limits: DataFusionSafetyLimits,

    /// What the caller does with the next result (`prepare_result`): rows
    /// asked for (`usize::MAX` = not told) and whether a program reads it
    request_rows: std::sync::atomic::AtomicUsize,
    request_machine: std::sync::atomic::AtomicBool,

    /// Temporary files for converted JSON and decompressed gzip inputs (kept
    /// alive during the session, removed when the client is dropped)
    #[allow(dead_code)]
    temp_files: Vec<tempfile::NamedTempFile>,
}

impl DataFusionClient {
    /// Create a new DataFusionClient from connection info
    pub async fn new(connection_info: ConnectionInfo) -> Result<Self, DatabaseError> {
        let cwd = std::env::current_dir().map_err(|e| {
            DatabaseError::ConnectionError(format!("Could not get current directory: {e}"))
        })?;
        Self::new_in(connection_info, &cwd).await
    }

    /// [`Self::new`] with relative paths resolved against `cwd` instead of the
    /// process working directory.
    async fn new_in(connection_info: ConnectionInfo, cwd: &Path) -> Result<Self, DatabaseError> {
        debug!(
            "[DataFusionClient::new] Creating DataFusion client for {:?}",
            connection_info.database_type
        );

        let safety_limits = DataFusionSafetyLimits::from_connection_info(&connection_info);
        debug!(
            "[DataFusionClient::new] Safety limits: memory={} bytes, partitions={}, batch_size={}, max_rows={}, max_cell_chars={}, max_output={} bytes, max_query_seconds={}",
            safety_limits.memory_limit_bytes,
            safety_limits.target_partitions,
            safety_limits.batch_size,
            safety_limits.max_result_rows,
            safety_limits.max_cell_chars,
            safety_limits.max_output_bytes,
            safety_limits.max_query_seconds
        );

        // Create DataFusion session context with conservative resource limits.
        // `SessionContext::new()` uses DataFusion defaults, which can use many
        // cores and unbounded memory on very large local files. DBCrust is an
        // interactive shell, so default to bounded local-machine-safe settings
        // and let power users raise them via URL options or environment vars.
        let config = SessionConfig::new()
            .with_batch_size(safety_limits.batch_size)
            .with_target_partitions(safety_limits.target_partitions);
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_limit(safety_limits.memory_limit_bytes, 0.8)
            .build_arc()
            .map_err(|e| {
                DatabaseError::ConnectionError(format!(
                    "Failed to initialize DataFusion runtime limits: {e}"
                ))
            })?;
        let state = SessionStateBuilder::new()
            .with_config(config)
            .with_runtime_env(runtime)
            .with_default_features()
            .build();
        let ctx = Arc::new(SessionContext::new_with_state(state));

        // Create metadata provider
        let metadata_provider =
            DataFusionMetadataProvider::new(Arc::clone(&ctx), connection_info.clone());

        let mut client = Self {
            ctx,
            connection_info: connection_info.clone(),
            registered_tables: std::collections::HashMap::new(),
            metadata_provider,
            safety_limits,
            request_rows: std::sync::atomic::AtomicUsize::new(usize::MAX),
            request_machine: std::sync::atomic::AtomicBool::new(false),
            temp_files: Vec::new(),
        };

        // Register file(s) based on the file_path
        if let Some(ref file_path) = connection_info.file_path {
            client.register_file(file_path, cwd).await?;
        }

        Ok(client)
    }

    /// The file family this client reads.
    fn file_family(&self) -> Result<FileFamily, DatabaseError> {
        match self.connection_info.database_type {
            DatabaseType::Parquet => Ok(FileFamily::Parquet),
            DatabaseType::CSV => Ok(FileFamily::Csv),
            DatabaseType::JSON => Ok(FileFamily::Json),
            _ => Err(DatabaseError::FeatureNotSupported {
                database_type: self.connection_info.database_type.clone(),
                feature: "file registration".to_string(),
            }),
        }
    }

    /// Register a file, an existing directory or a glob pattern as one table.
    ///
    /// An existing file or directory is taken literally even when its name
    /// contains `*`, `?` or `[`. Anything else with a wildcard is a pattern:
    /// its matching regular files of this engine's formats are listed here
    /// (see [`paths`]) and read as one table, named after the directory in
    /// front of the first wildcard component. A pattern matching no eligible
    /// file is an error; it never falls back to the directory.
    ///
    /// Relative paths are resolved against `cwd`; DataFusion only ever sees
    /// absolute `file:` URLs, so it never reads a path as a glob itself.
    async fn register_file(&mut self, path: &str, cwd: &Path) -> Result<(), DatabaseError> {
        debug!(
            "[DataFusionClient::register_file] Registering file: {}",
            path
        );

        let family = self.file_family()?;
        let planned = plan_path(path, cwd, &|candidate| candidate.exists())?;
        let table_name = match &planned.name_source {
            NameSource::Path(path) => Self::extract_table_name(&path.to_string_lossy()),
            NameSource::FixedDirectory(name) => name
                .as_deref()
                .map(Self::sanitize_table_name)
                .unwrap_or_else(|| "data".to_string()),
        };
        debug!(
            "[DataFusionClient::register_file] Table name: {}, Path: {}",
            table_name, planned.resolved
        );

        match planned.plan {
            PathPlan::Directory(dir) => {
                // The directory the system would open (`link/..` follows the link)
                let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
                self.register_directory(family, &table_name, &dir).await?;
            }
            PathPlan::File(file) => {
                let compression = file
                    .file_name()
                    .map(|name| paths::split_compression(&name.to_string_lossy()).1)
                    .unwrap_or(Compression::None);
                let selected = vec![SelectedFile {
                    path: file,
                    compression,
                }];
                self.register_files(family, &table_name, selected).await?;
            }
            PathPlan::Glob(plan) => {
                let pattern = planned.resolved.clone();
                let selected =
                    tokio::task::spawn_blocking(move || select_glob(&plan, family, &pattern))
                        .await
                        .map_err(|e| {
                            DatabaseError::ConnectionError(format!(
                                "Listing files was interrupted: {e}"
                            ))
                        })??;
                self.register_files(family, &table_name, selected).await?;
            }
        }

        self.registered_tables
            .insert(planned.resolved, table_name.clone());
        debug!(
            "[DataFusionClient::register_file] Successfully registered table: {}",
            table_name
        );

        Ok(())
    }

    /// Register an existing directory as a listing table over the files in
    /// it (the engine's default extension), the way directories always were.
    async fn register_directory(
        &self,
        family: FileFamily,
        table_name: &str,
        dir: &Path,
    ) -> Result<(), DatabaseError> {
        let url = url::Url::from_directory_path(dir)
            .map_err(|()| {
                DatabaseError::ConnectionError(format!(
                    "Cannot read '{}' as a directory URL",
                    dir.display()
                ))
            })?
            .to_string();
        let ctx = Arc::as_ref(&self.ctx);

        match family {
            FileFamily::Parquet => {
                // Configure options to preserve column names from Parquet metadata
                let options = ParquetReadOptions {
                    skip_metadata: Some(false), // Preserve metadata including column names
                    ..Default::default()
                };
                ctx.register_parquet(table_name, &url, options)
                    .await
                    .map_err(|e| {
                        DatabaseError::ConnectionError(format!(
                            "Failed to register Parquet directory: {e}"
                        ))
                    })?;

                // Normalize column names to lowercase for case-insensitive access
                self.normalize_parquet_column_names(table_name).await?;
            }
            FileFamily::Csv => {
                let mut options = CsvReadOptions::default().has_header(self.csv_has_header());
                if let Some(delimiter) = self.csv_delimiter_option() {
                    options.delimiter = delimiter;
                }
                ctx.register_csv(table_name, &url, options)
                    .await
                    .map_err(|e| {
                        DatabaseError::ConnectionError(format!(
                            "Failed to register CSV directory: {e}"
                        ))
                    })?;
            }
            FileFamily::Json => {
                ctx.register_json(table_name, &url, JsonReadOptions::default())
                    .await
                    .map_err(|e| {
                        DatabaseError::ConnectionError(format!(
                            "Failed to register JSON directory: {e}"
                        ))
                    })?;
            }
        }
        Ok(())
    }

    /// `header=` option (a header row unless it says otherwise).
    fn csv_has_header(&self) -> bool {
        self.connection_info
            .options
            .get("header")
            .is_none_or(|header| header.eq_ignore_ascii_case("true"))
    }

    /// `delimiter=` option: its first character.
    fn csv_delimiter_option(&self) -> Option<u8> {
        self.connection_info
            .options
            .get("delimiter")
            .and_then(|delimiter| delimiter.chars().next())
            .map(|c| c as u8)
    }

    /// Register the given files as one lazily read table.
    ///
    /// Gzip files are decompressed and JSON documents normalised to
    /// line-delimited JSON into temporary files first (off the async
    /// executor); every file's schema is then inferred on its own and the
    /// set must agree (JSON: compatible schemas are merged by field name),
    /// so no file is read through another file's column layout. Nothing is
    /// registered, and no temporary file kept, unless all of that succeeds.
    async fn register_files(
        &mut self,
        family: FileFamily,
        table_name: &str,
        selected: Vec<SelectedFile>,
    ) -> Result<(), DatabaseError> {
        let prepared = tokio::task::spawn_blocking(move || prepare_inputs(selected, family))
            .await
            .map_err(|e| {
                DatabaseError::ConnectionError(format!("Preparing files was interrupted: {e}"))
            })??;

        if prepared.inputs.is_empty() {
            return Err(DatabaseError::ConnectionError(format!(
                "No usable {} file: the {} matched file{} {} empty",
                family.label(),
                prepared.skipped,
                if prepared.skipped == 1 { "" } else { "s" },
                if prepared.skipped == 1 { "is" } else { "are" },
            )));
        }

        let delimiter = match (family, self.csv_delimiter_option()) {
            (FileFamily::Csv, Some(explicit)) => explicit,
            (FileFamily::Csv, None) => common_delimiter(&prepared.inputs)?,
            _ => b',',
        };

        let urls = prepared
            .inputs
            .iter()
            .map(|input| file_url(&input.read_path))
            .collect::<Result<Vec<String>, _>>()?;

        let mut schemas = Vec::with_capacity(urls.len());
        for (input, url) in prepared.inputs.iter().zip(&urls) {
            let frame = self
                .read_files(family, vec![url.clone()], delimiter, None)
                .await
                .map_err(|e| read_error(family, &input.label, &e))?;
            let mut schema = frame.schema().as_arrow().clone();
            if family == FileFamily::Csv {
                schema = self
                    .mark_columns_without_values(schema, input, delimiter)
                    .await?;
            }
            schemas.push(Arc::new(schema));
        }
        let schema = common_schema(family, &prepared.inputs, &schemas)?;

        let urls_label = prepared
            .inputs
            .first()
            .map_or_else(String::new, |input| input.label.clone());
        let frame = self
            .read_files(family, urls, delimiter, Some(&schema))
            .await
            .map_err(|e| read_error(family, &urls_label, &e))?;
        self.ctx
            .register_table(table_name, frame.into_view())
            .map_err(|e| {
                DatabaseError::ConnectionError(format!(
                    "Failed to register {} table: {e}",
                    family.label()
                ))
            })?;

        if family == FileFamily::Parquet {
            // Normalize column names once, after the whole set is one table
            self.normalize_parquet_column_names(table_name).await?;
        }

        self.temp_files.extend(prepared.temps);
        Ok(())
    }

    /// The inferred CSV schema with `Null` for every text column that has no
    /// value in the records inference looked at (see
    /// [`csv_columns_without_values`]).
    async fn mark_columns_without_values(
        &self,
        schema: Schema,
        input: &PreparedInput,
        delimiter: u8,
    ) -> Result<Schema, DatabaseError> {
        use datafusion::arrow::datatypes::Field;
        if !schema
            .fields()
            .iter()
            .any(|field| matches!(field.data_type(), DataType::Utf8 | DataType::Utf8View))
        {
            return Ok(schema);
        }
        let path = input.read_path.clone();
        let columns = schema.fields().len();
        let has_header = self.csv_has_header();
        let empty = tokio::task::spawn_blocking(move || {
            csv_columns_without_values(&path, columns, delimiter, has_header)
        })
        .await
        .map_err(|e| DatabaseError::ConnectionError(format!("Reading files was interrupted: {e}")))?
        .map_err(|e| prep_error(&input.label, "read", e))?;
        Ok(Schema::new(
            schema
                .fields()
                .iter()
                .zip(empty)
                .map(|(field, empty)| {
                    if empty && matches!(field.data_type(), DataType::Utf8 | DataType::Utf8View) {
                        Field::new(field.name(), DataType::Null, true)
                    } else {
                        field.as_ref().clone()
                    }
                })
                .collect::<Vec<_>>(),
        ))
    }

    /// A lazy read of explicit `file:` URLs (no extension filter, no glob).
    async fn read_files(
        &self,
        family: FileFamily,
        urls: Vec<String>,
        delimiter: u8,
        schema: Option<&Schema>,
    ) -> Result<DataFrame, datafusion::error::DataFusionError> {
        match family {
            FileFamily::Csv => {
                let mut options = CsvReadOptions::default()
                    .file_extension("")
                    .has_header(self.csv_has_header())
                    .delimiter(delimiter);
                if let Some(schema) = schema {
                    options = options.schema(schema);
                }
                self.ctx.read_csv(urls, options).await
            }
            FileFamily::Parquet => {
                let mut options = ParquetReadOptions {
                    file_extension: "",
                    // Preserve metadata including column names
                    skip_metadata: Some(false),
                    ..Default::default()
                };
                if let Some(schema) = schema {
                    options = options.schema(schema);
                }
                self.ctx.read_parquet(urls, options).await
            }
            FileFamily::Json => {
                let mut options = JsonReadOptions::default().file_extension("");
                if let Some(schema) = schema {
                    options = options.schema(schema);
                }
                self.ctx.read_json(urls, options).await
            }
        }
    }

    /// Normalize Parquet column names to lowercase for case-insensitive SQL access
    /// This allows unquoted identifiers to work: SELECT _col_20 instead of "_COL_20"
    async fn normalize_parquet_column_names(&self, table_name: &str) -> Result<(), DatabaseError> {
        // Get the registered table from the catalog
        let catalog = self
            .ctx
            .catalog("datafusion")
            .ok_or_else(|| DatabaseError::MetadataError("Catalog not found".to_string()))?;

        let schema_provider = catalog
            .schema("public")
            .ok_or_else(|| DatabaseError::MetadataError("Schema not found".to_string()))?;

        let table = schema_provider
            .table(table_name)
            .await
            .map_err(db_err)?
            .ok_or_else(|| {
                DatabaseError::MetadataError(format!("Table '{table_name}' not found"))
            })?;

        let table_schema = table.schema();

        // Check if any column names contain uppercase letters
        let needs_normalization = table_schema
            .fields()
            .iter()
            .any(|f| f.name().chars().any(|c| c.is_uppercase()));

        if !needs_normalization {
            debug!(
                "[DataFusionClient] Table '{}' column names already lowercase, skipping normalization",
                table_name
            );
            return Ok(());
        }

        debug!(
            "[DataFusionClient] Normalizing column names to lowercase for table '{}'",
            table_name
        );

        // Create a DataFrame from the table with lowercase column aliases
        let df = self
            .ctx
            .table(table_name)
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to access table: {e}")))?;

        // Build SELECT expressions with lowercase aliases
        use datafusion::prelude::*;
        let select_exprs: Vec<Expr> = table_schema
            .fields()
            .iter()
            .map(|field| {
                let original_name = field.name();
                let lowercase_name = original_name.to_lowercase();

                if original_name != &lowercase_name {
                    // Use quoted identifier to preserve exact case for uppercase columns
                    // This prevents DataFusion from lowercasing the column name
                    let quoted_col = format!("\"{original_name}\"");
                    col(quoted_col).alias(&lowercase_name)
                } else {
                    // No change needed - already lowercase
                    col(original_name)
                }
            })
            .collect();

        // Apply the projection to create normalized DataFrame
        let normalized_df = df
            .select(select_exprs)
            .map_err(|e| DatabaseError::QueryError(format!("Failed to normalize columns: {e}")))?;

        // Deregister the original table
        self.ctx.deregister_table(table_name).map_err(|e| {
            DatabaseError::QueryError(format!("Failed to deregister original table: {e}"))
        })?;

        // Register the normalized DataFrame with the same table name
        self.ctx
            .register_table(table_name, normalized_df.into_view())
            .map_err(|e| {
                DatabaseError::QueryError(format!("Failed to register normalized table: {e}"))
            })?;

        debug!(
            "[DataFusionClient] Successfully normalized column names for table '{}'",
            table_name
        );

        Ok(())
    }

    /// Extract table name from file path
    /// Converts filename to a valid SQL identifier by replacing invalid characters
    fn extract_table_name(path: &str) -> String {
        let path = std::path::Path::new(path);
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("data");

        Self::sanitize_table_name(stem)
    }

    /// Sanitize a string to create a valid SQL table identifier
    fn sanitize_table_name(name: &str) -> String {
        // Replace invalid characters with underscores
        // SQL identifiers can't contain dots, dashes, spaces, etc.
        let table_name = name.replace(['.', '-', ' ', '/', '\\'], "_");

        // If name starts with a digit, prefix with underscore
        if table_name.chars().next().is_some_and(|c| c.is_numeric()) {
            format!("_{table_name}")
        } else {
            table_name
        }
    }

    /// Convert regular JSON (object or array) to NDJSON format
    /// Handles:
    /// - Single JSON objects: {"a": 1, "b": 2} -> {"a": 1, "b": 2}\n
    /// - JSON arrays: [{"a": 1}, {"a": 2}] -> {"a": 1}\n{"a": 2}\n
    /// - Nested structures: Extracts array elements or flattens nested objects
    fn convert_json_to_ndjson(json_str: &str) -> Result<String, String> {
        use serde_json::Value;

        let json_value: Value =
            serde_json::from_str(json_str).map_err(|e| format!("Failed to parse JSON: {e}"))?;

        let mut ndjson_lines = Vec::new();

        match &json_value {
            // If it's an array, each element becomes a line
            Value::Array(arr) => {
                for item in arr {
                    let line = serde_json::to_string(item)
                        .map_err(|e| format!("Failed to serialize array item: {e}"))?;
                    ndjson_lines.push(line);
                }
            }
            // If it's an object, check if it has nested data
            Value::Object(obj) => {
                // Try to find an array field (common in API responses)
                let mut found_array = false;
                for (_key, value) in obj {
                    if let Value::Array(arr) = value {
                        // Check if array contains objects (not primitives)
                        let has_objects = arr.iter().any(|item| matches!(item, Value::Object(_)));
                        if has_objects {
                            // Use the first array with objects found
                            for item in arr {
                                if matches!(item, Value::Object(_)) {
                                    let line = serde_json::to_string(item).map_err(|e| {
                                        format!("Failed to serialize nested array item: {e}")
                                    })?;
                                    ndjson_lines.push(line);
                                }
                            }
                            found_array = true;
                            break;
                        }
                    }
                }

                // If no suitable array found, use entire object as single record
                if !found_array {
                    // Preserve the complete object structure including all fields
                    // This allows access to both top-level fields and nested structures
                    // Example: request_id, lease_id, data.chroot_namespace, etc.
                    let line = serde_json::to_string(&json_value)
                        .map_err(|e| format!("Failed to serialize object: {e}"))?;
                    ndjson_lines.push(line);
                }
            }
            // For primitive values, wrap in an object
            _ => {
                let wrapped = serde_json::json!({"value": json_value});
                let line = serde_json::to_string(&wrapped)
                    .map_err(|e| format!("Failed to serialize primitive value: {e}"))?;
                ndjson_lines.push(line);
            }
        }

        // `[]` is a document with no record: zero rows, not an error
        if ndjson_lines.is_empty() {
            return Ok(String::new());
        }

        Ok(ndjson_lines.join("\n") + "\n")
    }

    /// Execute a DataFusion query and convert results to structured rows
    /// (per-cell NULLs preserved).
    ///
    /// This intentionally streams and bounds results instead of using
    /// `DataFrame::collect()`: collecting a huge Parquet/CSV/JSON result can
    /// materialize many Arrow batches, then dbcrust would duplicate them into
    /// strings and formatted terminal output. Streaming lets us stop at safety
    /// caps and drop DataFusion execution early.
    async fn execute_datafusion_query(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        Ok(self
            .stream_datafusion_query(sql, self.safety_limits.plan(None))
            .await?
            .into_structured())
    }

    /// Run `sql` under `plan` and keep the reason a limit stopped it, if one did.
    async fn stream_datafusion_query(
        &self,
        sql: &str,
        plan: StreamPlan,
    ) -> Result<Streamed, DatabaseError> {
        debug!(
            "[DataFusionClient::execute_datafusion_query] Executing query: {}",
            sql
        );

        let df = self
            .ctx
            .sql(sql)
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Failed to execute query: {e}")))?;

        let stream = df.execute_stream().await.map_err(|e| {
            DatabaseError::QueryError(format!("Failed to start streaming results: {e}"))
        })?;

        Self::stream_results(stream, &self.safety_limits, plan).await
    }

    #[cfg(test)]
    async fn record_batch_stream_to_structured(
        stream: datafusion::execution::SendableRecordBatchStream,
        limits: &DataFusionSafetyLimits,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        Ok(Self::stream_results(stream, limits, limits.plan(None))
            .await?
            .into_structured())
    }

    async fn stream_results(
        mut stream: datafusion::execution::SendableRecordBatchStream,
        limits: &DataFusionSafetyLimits,
        plan: StreamPlan,
    ) -> Result<Streamed, DatabaseError> {
        let schema = stream.schema();
        let column_count = schema.fields().len();
        let headers: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
        let mut approx_output_bytes = headers.iter().map(|h| h.len()).sum::<usize>();
        let mut rows: Vec<Vec<Option<String>>> = Vec::new();
        let mut data_rows = 0usize;
        let started_at = Instant::now();
        let timeout = Duration::from_secs(limits.max_query_seconds as u64);
        let mut truncation_reason = None;

        if plan.max_rows == 0 {
            return Ok(Streamed {
                columns: headers,
                rows,
                column_count,
                cut_reason: Some(
                    "result row safety cap reached (0 rows). Raise datafusion_max_result_rows if you need rows returned.".to_string(),
                ),
            });
        }

        loop {
            let remaining = timeout.checked_sub(started_at.elapsed()).ok_or_else(|| {
                Self::query_timeout_error(limits.max_query_seconds, started_at.elapsed())
            })?;

            let next_batch = tokio::time::timeout(remaining, stream.next())
                .await
                .map_err(|_| {
                    Self::query_timeout_error(limits.max_query_seconds, started_at.elapsed())
                })?;

            let Some(batch) = next_batch else {
                break;
            };
            let batch = batch
                .map_err(|e| DatabaseError::QueryError(format!("Failed to read results: {e}")))?;

            for row_idx in 0..batch.num_rows() {
                if data_rows >= plan.max_rows {
                    truncation_reason = Some(format!(
                        "result row safety cap reached ({} rows). Add a narrower SELECT/LIMIT or raise datafusion_max_result_rows if you really need more.",
                        plan.max_rows
                    ));
                    break;
                }

                let row = Self::record_batch_row_to_cells(&batch, row_idx, plan.max_cell_chars);
                // Count NULL cells at their display width ("NULL") so the
                // output byte cap trips at exactly the same point as before
                // the structured (Option<String>) conversion.
                let row_bytes = row
                    .iter()
                    .map(|cell| {
                        cell.as_deref()
                            .map_or(DATAFUSION_NULL_DISPLAY.len(), str::len)
                    })
                    .sum::<usize>();
                if approx_output_bytes.saturating_add(row_bytes) > limits.max_output_bytes {
                    truncation_reason = Some(format!(
                        "output safety cap reached ({} bytes). Select fewer columns or raise datafusion_max_output_bytes if you really need more.",
                        limits.max_output_bytes
                    ));
                    break;
                }

                approx_output_bytes = approx_output_bytes.saturating_add(row_bytes);
                rows.push(row);
                data_rows += 1;
            }

            if truncation_reason.is_some() {
                break;
            }
        }

        Ok(Streamed {
            columns: headers,
            rows,
            column_count,
            cut_reason: truncation_reason,
        })
    }

    fn query_timeout_error(max_query_seconds: usize, elapsed: Duration) -> DatabaseError {
        DatabaseError::Timeout(format!(
            "DataFusion query stopped after {:.1}s (safety timeout: {}s). Use a narrower predicate/projection/LIMIT or raise datafusion_max_query_seconds if this scan is intentional.",
            elapsed.as_secs_f64(),
            max_query_seconds
        ))
    }

    fn record_batch_row_to_cells(
        batch: &RecordBatch,
        row_idx: usize,
        max_cell_chars: usize,
    ) -> Vec<Option<String>> {
        let mut row = Vec::with_capacity(batch.num_columns());
        for col_idx in 0..batch.num_columns() {
            let column = batch.column(col_idx);
            row.push(Self::array_value_to_cell(column, row_idx, max_cell_chars));
        }
        row
    }

    fn truncation_notice_row(column_count: usize, reason: String) -> Vec<Option<String>> {
        let mut row = vec![Some(String::new()); column_count.max(1)];
        row[0] = Some(format!("⚠ dbcrust truncated DataFusion results: {reason}"));
        row
    }

    fn truncate_cell_value(value: &str, max_cell_chars: usize) -> String {
        match value.char_indices().nth(max_cell_chars) {
            Some((split_at, _)) => {
                format!("{}… [truncated; {} bytes]", &value[..split_at], value.len())
            }
            None => value.to_string(),
        }
    }

    fn bytes_to_display(bytes: &[u8], max_cell_chars: usize) -> String {
        let suffix_budget = 32usize;
        let max_hex_chars = max_cell_chars.saturating_sub(suffix_budget);
        let max_bytes = (max_hex_chars / 2).max(1).min(bytes.len());
        let mut rendered = String::with_capacity(max_bytes.saturating_mul(2).saturating_add(32));
        for byte in &bytes[..max_bytes] {
            rendered.push_str(&format!("{byte:02x}"));
        }
        if bytes.len() > max_bytes {
            rendered.push_str(&format!("… [truncated; {} bytes]", bytes.len()));
        }
        rendered
    }

    /// Convert an Arrow array value to a bounded cell.
    ///
    /// `None` means the cell is SQL NULL at the top level. Nulls nested
    /// inside arrays/structs are not structured: they keep rendering as the
    /// text "NULL" *within* the returned `Some(...)` string (the
    /// `.with_null("NULL")` formatter option below).
    fn array_value_to_cell(
        array: &Arc<dyn datafusion::arrow::array::Array>,
        row_idx: usize,
        max_cell_chars: usize,
    ) -> Option<String> {
        use datafusion::arrow::util::display::{ArrayFormatter, FormatOptions};

        // A NullArray (an untyped `SELECT NULL`) has no validity bitmap, so
        // `is_null` says false for it although every cell is NULL
        if array.data_type() == &DataType::Null || array.is_null(row_idx) {
            return None;
        }

        // Handle large string/binary cells without first allocating their full
        // display representation. This is essential for Parquet columns such as
        // `patch` or `file_content` where a single cell can be megabytes.
        if let Some(values) = array.as_any().downcast_ref::<StringArray>() {
            return Some(Self::truncate_cell_value(
                values.value(row_idx),
                max_cell_chars,
            ));
        }
        if let Some(values) = array.as_any().downcast_ref::<LargeStringArray>() {
            return Some(Self::truncate_cell_value(
                values.value(row_idx),
                max_cell_chars,
            ));
        }
        if let Some(values) = array.as_any().downcast_ref::<StringViewArray>() {
            return Some(Self::truncate_cell_value(
                values.value(row_idx),
                max_cell_chars,
            ));
        }
        if let Some(values) = array.as_any().downcast_ref::<BinaryArray>() {
            return Some(Self::bytes_to_display(
                values.value(row_idx),
                max_cell_chars,
            ));
        }
        if let Some(values) = array.as_any().downcast_ref::<LargeBinaryArray>() {
            return Some(Self::bytes_to_display(
                values.value(row_idx),
                max_cell_chars,
            ));
        }
        if let Some(values) = array.as_any().downcast_ref::<BinaryViewArray>() {
            return Some(Self::bytes_to_display(
                values.value(row_idx),
                max_cell_chars,
            ));
        }
        if let Some(values) = array.as_any().downcast_ref::<FixedSizeBinaryArray>() {
            return Some(Self::bytes_to_display(
                values.value(row_idx),
                max_cell_chars,
            ));
        }

        // Arrow's value formatter renders the single cell for every remaining
        // type (dates, timestamps, decimals, lists, structs…). Bound its output
        // before passing it to the formatter/display layer.
        let options = FormatOptions::default().with_null("NULL");
        let rendered = match ArrayFormatter::try_new(array.as_ref(), &options) {
            Ok(formatter) => formatter
                .value(row_idx)
                .try_to_string()
                .unwrap_or_else(|e| format!("?{e}?")),
            Err(e) => format!("?{e}?"),
        };
        Some(Self::truncate_cell_value(&rendered, max_cell_chars))
    }
}

/// DataFusion metadata provider implementation
pub struct DataFusionMetadataProvider {
    ctx: Arc<SessionContext>,
    #[allow(dead_code)] // May be used for future features
    connection_info: ConnectionInfo,
}

impl DataFusionMetadataProvider {
    pub fn new(ctx: Arc<SessionContext>, connection_info: ConnectionInfo) -> Self {
        Self {
            ctx,
            connection_info,
        }
    }

    /// Helper function to simplify Arrow DataType for readable display
    /// Returns (summary, optional_field_details)
    fn simplify_datatype_for_display(data_type: &DataType) -> (String, Option<Vec<String>>) {
        match data_type {
            DataType::Struct(fields) if !fields.is_empty() => {
                let summary = format!("Struct<{} fields>", fields.len());

                // Extract field details for separate display
                let max_fields = 10;
                let mut details = Vec::new();
                for field in fields.iter().take(max_fields) {
                    let field_type = Self::simplify_datatype_for_display_simple(field.data_type());
                    details.push(format!("  - {}: {}", field.name(), field_type));
                }

                if fields.len() > max_fields {
                    details.push(format!(
                        "  ... and {} more fields",
                        fields.len() - max_fields
                    ));
                }

                (summary, Some(details))
            }
            _ => (Self::simplify_datatype_for_display_simple(data_type), None),
        }
    }

    /// Simplified type display without nested expansion (for inline display)
    fn simplify_datatype_for_display_simple(data_type: &DataType) -> String {
        match data_type {
            DataType::Struct(fields) => {
                format!("Struct<{} fields>", fields.len())
            }
            DataType::List(field) => {
                format!(
                    "List<{}>",
                    Self::simplify_datatype_for_display_simple(field.data_type())
                )
            }
            DataType::LargeList(field) => {
                format!(
                    "LargeList<{}>",
                    Self::simplify_datatype_for_display_simple(field.data_type())
                )
            }
            DataType::Map(entries, _) => {
                format!(
                    "Map<{}>",
                    Self::simplify_datatype_for_display_simple(entries.data_type())
                )
            }
            // Simple types - use debug format
            _ => format!("{data_type:?}"),
        }
    }

    /// Extract all field paths including nested struct fields
    /// Returns paths like ["data", "data.chroot_namespace", "data.exact_paths"]
    fn extract_all_field_paths(schema: &Arc<datafusion::arrow::datatypes::Schema>) -> Vec<String> {
        let mut paths = Vec::new();
        for field in schema.fields() {
            Self::extract_nested_field_paths(field, "", &mut paths);
        }
        paths
    }

    /// Recursively extract nested field paths from an Arrow Field
    fn extract_nested_field_paths(
        field: &datafusion::arrow::datatypes::Field,
        prefix: &str,
        paths: &mut Vec<String>,
    ) {
        let field_path = if prefix.is_empty() {
            field.name().clone()
        } else {
            format!("{}.{}", prefix, field.name())
        };

        paths.push(field_path.clone());

        // Recurse into struct fields
        if let DataType::Struct(nested_fields) = field.data_type() {
            for nested_field in nested_fields {
                Self::extract_nested_field_paths(nested_field, &field_path, paths);
            }
        }
    }
}

#[async_trait]
impl MetadataProvider for DataFusionMetadataProvider {
    async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
        // DataFusion has a single default schema
        Ok(vec!["datafusion".to_string()])
    }

    async fn get_tables(&self, _schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        // Get registered tables from catalog
        let catalog = self
            .ctx
            .catalog("datafusion")
            .ok_or_else(|| DatabaseError::MetadataError("Default catalog not found".to_string()))?;

        let schema = catalog
            .schema("public")
            .ok_or_else(|| DatabaseError::MetadataError("Default schema not found".to_string()))?;

        let table_names: Vec<String> = schema.table_names();
        Ok(table_names)
    }

    async fn get_columns(
        &self,
        table: &str,
        _schema: Option<&str>,
    ) -> Result<Vec<String>, DatabaseError> {
        // Get table schema from catalog
        let catalog = self
            .ctx
            .catalog("datafusion")
            .ok_or_else(|| DatabaseError::MetadataError("Default catalog not found".to_string()))?;

        let schema = catalog
            .schema("public")
            .ok_or_else(|| DatabaseError::MetadataError("Default schema not found".to_string()))?;

        let table_provider =
            schema.table(table).await.map_err(db_err)?.ok_or_else(|| {
                DatabaseError::MetadataError(format!("Table '{table}' not found"))
            })?;

        let table_schema = table_provider.schema();

        // Return all field paths including nested struct fields for autocomplete
        Ok(Self::extract_all_field_paths(&table_schema))
    }

    async fn get_functions(&self, _schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        // DataFusion has built-in functions
        // For now, return empty list - can be enhanced later
        Ok(vec![])
    }

    async fn get_table_details(
        &self,
        table: &str,
        _schema: Option<&str>,
    ) -> Result<TableDetails, DatabaseError> {
        // Get basic table information
        let catalog = self
            .ctx
            .catalog("datafusion")
            .ok_or_else(|| DatabaseError::MetadataError("Default catalog not found".to_string()))?;

        let schema = catalog
            .schema("public")
            .ok_or_else(|| DatabaseError::MetadataError("Default schema not found".to_string()))?;

        let table_provider =
            schema.table(table).await.map_err(db_err)?.ok_or_else(|| {
                DatabaseError::MetadataError(format!("Table '{table}' not found"))
            })?;

        let table_schema = table_provider.schema();

        // Convert Arrow schema to TableDetails and collect nested field details
        let mut nested_field_details = std::collections::HashMap::new();
        let columns: Vec<ColumnInfo> = table_schema
            .fields()
            .iter()
            .map(|f| {
                let (type_summary, details) = Self::simplify_datatype_for_display(f.data_type());

                // Store nested field details if present
                if let Some(details) = details {
                    nested_field_details.insert(f.name().clone(), details);
                }

                ColumnInfo {
                    name: f.name().clone(),
                    data_type: type_summary,
                    collation: String::new(),
                    nullable: f.is_nullable(),
                    default_value: None,
                    enum_values: None,
                }
            })
            .collect();

        Ok(TableDetails {
            name: table.to_string(),
            schema: "public".to_string(),
            full_name: format!("public.{table}"),
            columns,
            nested_field_details,
            indexes: vec![],
            check_constraints: vec![],
            foreign_keys: vec![],
            referenced_by: vec![],
        })
    }

    fn supports_explain(&self) -> bool {
        true
    }

    fn default_schema(&self) -> Option<String> {
        Some("public".to_string())
    }
}

#[async_trait]
impl DatabaseClient for DataFusionClient {
    fn prepare_result(&self, request: ResultRequest) {
        use std::sync::atomic::Ordering::Relaxed;
        self.request_rows.store(request.rows, Relaxed);
        self.request_machine.store(request.machine, Relaxed);
    }

    /// The rows, with a limit's notice as a trailing note a table shows and
    /// the machine formats leave out; `cut` says the limit stopped the result.
    async fn execute_query_display(&self, sql: &str) -> Result<DisplayRows, DatabaseError> {
        use std::sync::atomic::Ordering::Relaxed;
        // one statement's request: the next starts from the engine's limits
        let rows = self.request_rows.swap(usize::MAX, Relaxed);
        let machine = self.request_machine.swap(false, Relaxed);
        let plan = self.safety_limits.plan(Some(ResultRequest {
            rows,
            machine,
            keep: None,
            explicit: false,
        }));
        let mut streamed = self.stream_datafusion_query(sql, plan).await?;
        let reason = streamed.cut_reason.take();
        let mut display = StructuredQueryResult {
            columns: std::mem::take(&mut streamed.columns),
            rows: std::mem::take(&mut streamed.rows),
        }
        // no column and no row (DDL) is no result set: nothing to print
        .into_sql_display(self.null_display());
        if let Some(reason) = reason {
            let notice = streamed.notice_row(reason);
            display.rows.push(
                notice
                    .into_iter()
                    .map(|cell| cell.unwrap_or_else(|| DATAFUSION_NULL_DISPLAY.to_string()))
                    .collect(),
            );
            display = display.with_trailing_notes(1).with_cut(true);
        }
        Ok(display)
    }

    async fn execute_query_structured(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        self.execute_datafusion_query(sql).await
    }

    async fn test_query(&self, sql: &str) -> Result<(), DatabaseError> {
        // For DataFusion, just try to parse the query
        self.ctx
            .sql(sql)
            .await
            .map_err(|e| DatabaseError::QueryError(format!("Query validation failed: {e}")))?;
        Ok(())
    }

    async fn explain_query(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        let explain_sql = format!("EXPLAIN {sql}");
        Ok(self
            .execute_datafusion_query(&explain_sql)
            .await?
            .into_display_rows(DATAFUSION_NULL_DISPLAY))
    }

    async fn explain_query_raw(&self, sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        // DataFusion doesn't have JSON EXPLAIN, so return same as explain_query
        self.explain_query(sql).await
    }

    async fn list_databases(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
        // DataFusion doesn't have multiple databases concept
        Ok(vec![
            vec!["Name".to_string()],
            vec!["datafusion".to_string()],
        ])
    }

    async fn connect_to_database(&mut self, _database: &str) -> Result<(), DatabaseError> {
        // DataFusion doesn't support switching databases
        Err(DatabaseError::FeatureNotSupported {
            database_type: self.connection_info.database_type.clone(),
            feature: "database switching".to_string(),
        })
    }

    fn get_current_database(&self) -> String {
        // The table this client registered (a glob is named after its fixed
        // directory), or "datafusion" when nothing was opened
        self.registered_tables
            .values()
            .next()
            .cloned()
            .unwrap_or_else(|| "datafusion".to_string())
    }

    fn get_connection_info(&self) -> &ConnectionInfo {
        &self.connection_info
    }

    fn get_metadata_provider(&self) -> &dyn MetadataProvider {
        &self.metadata_provider
    }

    async fn is_connected(&self) -> bool {
        // For file-based databases, check if files are still accessible
        true
    }

    async fn close(&mut self) -> Result<(), DatabaseError> {
        // DataFusion doesn't need explicit cleanup
        Ok(())
    }

    async fn get_server_info(&self) -> Result<ServerInfo, DatabaseError> {
        Ok(ServerInfo::new(
            self.connection_info
                .database_type
                .display_name()
                .to_string(),
            format!("DataFusion {}", datafusion::DATAFUSION_VERSION),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `DatabaseError::DataFusionError` used to render `DataFusion error: <text>`;
    /// the boxed `Driver` variant must keep that text byte for byte.
    #[test]
    fn driver_error_text_matches_the_old_datafusion_variant() {
        let error = db_err(datafusion::error::DataFusionError::Plan(
            "table 'orders' not found".to_string(),
        ));
        assert_eq!(
            error.to_string(),
            "DataFusion error: Error during planning: table 'orders' not found"
        );
        assert!(std::error::Error::source(&error).is_some());
    }
    use datafusion::arrow::array::{Int32Array, StringViewArray};
    use datafusion::arrow::datatypes::{Field, Schema};
    use datafusion::physical_plan::stream::RecordBatchStreamAdapter;

    fn test_limits() -> DataFusionSafetyLimits {
        DataFusionSafetyLimits {
            memory_limit_bytes: DEFAULT_DATAFUSION_MEMORY_LIMIT_BYTES,
            target_partitions: 1,
            batch_size: 2,
            max_result_rows: 10,
            max_cell_chars: 32,
            max_output_bytes: 1024 * 1024,
            max_query_seconds: 5,
        }
    }

    #[test]
    fn string_view_cells_are_truncated_before_display() {
        let long_value = "x".repeat(100);
        let array: Arc<dyn datafusion::arrow::array::Array> =
            Arc::new(StringViewArray::from(vec![long_value.as_str()]));

        let rendered = DataFusionClient::array_value_to_cell(&array, 0, 8);

        assert_eq!(
            rendered,
            Some("xxxxxxxx… [truncated; 100 bytes]".to_string())
        );
    }

    #[tokio::test]
    async fn streaming_conversion_stops_at_result_row_cap() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int32,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int32Array::from(vec![1, 2, 3]))],
        )
        .unwrap();
        let input = futures_util::stream::iter(vec![Ok(batch)]);
        let stream = Box::pin(RecordBatchStreamAdapter::new(Arc::clone(&schema), input))
            as datafusion::execution::SendableRecordBatchStream;
        let mut limits = test_limits();
        limits.max_result_rows = 2;

        let results = DataFusionClient::record_batch_stream_to_structured(stream, &limits)
            .await
            .unwrap()
            .into_display_rows(DATAFUSION_NULL_DISPLAY);

        assert_eq!(results[0], vec!["value".to_string()]);
        assert_eq!(results[1], vec!["1".to_string()]);
        assert_eq!(results[2], vec!["2".to_string()]);
        assert!(results[3][0].contains("result row safety cap reached"));
        assert_eq!(results.len(), 4);
    }

    #[tokio::test]
    async fn streaming_conversion_stops_at_output_byte_cap() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "payload",
            DataType::Utf8View,
            false,
        )]));
        let values = StringViewArray::from(vec!["abcdef", "ghijkl"]);
        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(values)]).unwrap();
        let input = futures_util::stream::iter(vec![Ok(batch)]);
        let stream = Box::pin(RecordBatchStreamAdapter::new(Arc::clone(&schema), input))
            as datafusion::execution::SendableRecordBatchStream;
        let mut limits = test_limits();
        limits.max_output_bytes = "payload".len() + "abcde".len();

        let results = DataFusionClient::record_batch_stream_to_structured(stream, &limits)
            .await
            .unwrap()
            .into_display_rows(DATAFUSION_NULL_DISPLAY);

        assert_eq!(results[0], vec!["payload".to_string()]);
        assert!(results[1][0].contains("output safety cap reached"));
        assert_eq!(results.len(), 2);
    }

    #[tokio::test]
    async fn datafusion_client_caps_explicitly_large_limit() {
        let mut file = tempfile::Builder::new().suffix(".csv").tempfile().unwrap();
        use std::io::Write;
        writeln!(file, "id,name").unwrap();
        writeln!(file, "1,Alice").unwrap();
        writeln!(file, "2,Bob").unwrap();
        writeln!(file, "3,Carol").unwrap();
        file.flush().unwrap();

        let path = file.path().to_string_lossy().to_string();
        let mut options = std::collections::HashMap::new();
        options.insert("header".to_string(), "true".to_string());
        options.insert("datafusion_max_result_rows".to_string(), "2".to_string());
        options.insert(
            "datafusion_max_output_bytes".to_string(),
            (1024 * 1024).to_string(),
        );
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::CSV,
            file_path: Some(path.clone()),
            options,
            ..Default::default()
        };

        let client = DataFusionClient::new(connection_info).await.unwrap();
        let table_name = DataFusionClient::extract_table_name(&path);
        let results = client
            .execute_query(&format!("SELECT * FROM {table_name} LIMIT 100"))
            .await
            .unwrap();

        assert_eq!(results[0], vec!["id".to_string(), "name".to_string()]);
        assert_eq!(results[1], vec!["1".to_string(), "Alice".to_string()]);
        assert_eq!(results[2], vec!["2".to_string(), "Bob".to_string()]);
        assert!(results[3][0].contains("result row safety cap reached"));
        assert_eq!(results.len(), 4);
    }

    /// A statement that answers with nothing at all (DDL: no column, no row)
    /// is an empty result, not a result set with an empty header: every
    /// format prints nothing for it, `-o json` no `{"columns":[]}` envelope.
    #[tokio::test]
    async fn ddl_has_no_result_set_to_print() {
        let (client, _sql) = client_with_small_limits(1024 * 1024, 10).await;
        let created = client
            .execute_query_display("CREATE TABLE v1b_made AS SELECT 1 AS a")
            .await
            .unwrap();
        assert!(created.rows.is_empty(), "{:?}", created.rows);
        assert!(created.empty_columns.is_empty());
        // a query with columns and no row keeps its columns
        let none = client
            .execute_query_display("SELECT 1 AS a WHERE false")
            .await
            .unwrap();
        assert_eq!(none.rows, vec![vec!["a".to_string()]]);
    }

    /// A csv of five rows, the third with a 600-character cell, behind a row
    /// ceiling of 2 and a cell limit of 16.
    async fn client_with_small_limits(
        max_output_bytes: usize,
        big_cell: usize,
    ) -> (DataFusionClient, String) {
        let mut file = tempfile::Builder::new().suffix(".csv").tempfile().unwrap();
        use std::io::Write;
        writeln!(file, "id,note").unwrap();
        for id in 1..=5 {
            let note = if id == 3 {
                "z".repeat(big_cell)
            } else {
                format!("n{id}")
            };
            writeln!(file, "{id},{note}").unwrap();
        }
        file.flush().unwrap();
        let path = file.path().to_string_lossy().to_string();
        let mut options = std::collections::HashMap::new();
        options.insert("header".to_string(), "true".to_string());
        options.insert("datafusion_max_result_rows".to_string(), "2".to_string());
        options.insert("datafusion_max_cell_chars".to_string(), "16".to_string());
        options.insert(
            "datafusion_max_output_bytes".to_string(),
            max_output_bytes.to_string(),
        );
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::CSV,
            file_path: Some(path.clone()),
            options,
            ..Default::default()
        };
        let client = DataFusionClient::new(connection_info).await.unwrap();
        // keep the temp file alive for the test's duration
        std::mem::forget(file);
        let table = DataFusionClient::extract_table_name(&path);
        (client, format!("SELECT * FROM {table} ORDER BY id"))
    }

    /// A table keeps the engine's limits and says so as a note under the rows;
    /// a program asking for every row gets every row, complete cells and no
    /// note in its data; what still bounds it (the output byte cap) is
    /// reported as `cut`.
    #[tokio::test]
    async fn a_machine_request_lifts_the_row_ceiling_and_the_cell_limit() {
        let (client, sql) = client_with_small_limits(1024 * 1024, 600).await;

        // a screen: the ceiling and the cell limit, the notice under the rows
        client.prepare_result(ResultRequest::default());
        let shown = client.execute_query_display(&sql).await.unwrap();
        assert!(shown.cut);
        assert_eq!(shown.nulls.trailing_notes(), 1);
        assert_eq!(shown.rows.len(), 1 + 2 + 1, "header, 2 rows, the notice");
        assert!(shown.rows[3][0].contains("result row safety cap reached"));

        // every row asked for, read by a program: all five, complete
        client.prepare_result(ResultRequest {
            rows: 0,
            machine: true,
            keep: None,
            explicit: false,
        });
        let all = client.execute_query_display(&sql).await.unwrap();
        assert!(!all.cut);
        assert_eq!(all.nulls.trailing_notes(), 0);
        assert_eq!(all.rows.len(), 1 + 5);
        assert_eq!(all.rows[3][1], "z".repeat(600), "the cell is complete");
        assert!(
            all.rows
                .iter()
                .all(|row| !row[0].contains("dbcrust truncated")),
            "no notice row among the data"
        );

        // more rows asked for than the ceiling: the ceiling gives way
        client.prepare_result(ResultRequest {
            rows: 100,
            machine: false,
            keep: None,
            explicit: false,
        });
        let more = client.execute_query_display(&sql).await.unwrap();
        assert!(!more.cut);
        assert_eq!(more.rows.len(), 1 + 5);
        assert!(
            more.rows[3][1].contains("[truncated;"),
            "a table still shortens the cell"
        );

        // the request is for one statement: the next one has the limits again
        let again = client.execute_query_display(&sql).await.unwrap();
        assert!(again.cut);
        assert_eq!(again.rows.len(), 1 + 2 + 1);
    }

    /// With no row limit, the output byte cap is what bounds the result, and a
    /// cut by it is `cut` with the notice kept out of the data.
    #[tokio::test]
    async fn the_output_byte_cap_still_bounds_an_unlimited_request() {
        let (client, sql) = client_with_small_limits(1024, 1100).await;
        client.prepare_result(ResultRequest {
            rows: 0,
            machine: true,
            keep: None,
            explicit: false,
        });
        let cut = client.execute_query_display(&sql).await.unwrap();
        assert!(cut.cut);
        assert_eq!(cut.nulls.trailing_notes(), 1);
        let data_rows = cut.rows.len() - 1 - cut.nulls.trailing_notes();
        assert!(data_rows < 5, "the cap stops the stream, got {data_rows}");
    }

    /// Structured results must distinguish SQL NULL (`None`) from empty
    /// strings and literal "NULL" text. This encodes ACTUAL arrow-csv
    /// behavior (verified empirically):
    /// - an empty CSV field parses as SQL NULL → `None` for EVERY column
    ///   type, strings included — and a quoted `""` is indistinguishable
    ///   from an unquoted empty field after CSV unescaping, so it is `None`
    ///   too. CSV input therefore cannot produce a non-NULL empty string.
    /// - the text `NULL` is just a four-character string → `Some("NULL")`
    /// - a SQL literal `''` is a non-NULL empty string → `Some("")`,
    ///   proving the structured path keeps NULL and empty apart.
    #[tokio::test]
    async fn datafusion_structured_nulls_distinguish_empty_and_null_text() {
        let mut file = tempfile::Builder::new().suffix(".csv").tempfile().unwrap();
        use std::io::Write;
        writeln!(file, "id,name,score").unwrap();
        writeln!(file, "1,,").unwrap(); // empty string field + empty numeric field
        writeln!(file, "2,\"\",7").unwrap(); // quoted empty string field
        writeln!(file, "3,NULL,9").unwrap(); // literal text NULL
        writeln!(file, "4,alice,11").unwrap();
        file.flush().unwrap();

        let path = file.path().to_string_lossy().to_string();
        let mut options = std::collections::HashMap::new();
        options.insert("header".to_string(), "true".to_string());
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::CSV,
            file_path: Some(path.clone()),
            options,
            ..Default::default()
        };

        let client = DataFusionClient::new(connection_info).await.unwrap();
        let table_name = DataFusionClient::extract_table_name(&path);
        let sql = format!("SELECT name, score, '' AS empty_lit FROM {table_name} ORDER BY id");

        let structured = client.execute_query_structured(&sql).await.unwrap();

        assert_eq!(structured.columns, vec!["name", "score", "empty_lit"]);
        assert_eq!(
            structured.rows,
            vec![
                vec![None, None, Some(String::new())],
                vec![None, Some("7".to_string()), Some(String::new())],
                vec![
                    Some("NULL".to_string()),
                    Some("9".to_string()),
                    Some(String::new()),
                ],
                vec![
                    Some("alice".to_string()),
                    Some("11".to_string()),
                    Some(String::new()),
                ],
            ]
        );

        // The legacy display path flattens None to the historical "NULL"
        // sentinel — indistinguishable from the literal text, which is
        // exactly why the structured path exists.
        let display = client.execute_query(&sql).await.unwrap();
        assert_eq!(
            display[1],
            vec!["NULL".to_string(), "NULL".to_string(), String::new()]
        );
        assert_eq!(
            display[3],
            vec!["NULL".to_string(), "9".to_string(), String::new()]
        );
    }

    /// An untyped `NULL` literal (Arrow's Null type has no validity bitmap)
    /// is SQL NULL in the structured result, not the text "NULL".
    #[tokio::test]
    async fn an_untyped_null_literal_is_sql_null() {
        let mut file = tempfile::Builder::new().suffix(".csv").tempfile().unwrap();
        use std::io::Write;
        writeln!(file, "id\n1").unwrap();
        file.flush().unwrap();
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::CSV,
            file_path: Some(file.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let client = DataFusionClient::new(connection_info).await.unwrap();
        let structured = client
            .execute_query_structured("SELECT NULL AS n, 'NULL' AS t, 1 AS a")
            .await
            .unwrap();
        assert_eq!(
            structured.rows,
            vec![vec![None, Some("NULL".to_string()), Some("1".to_string())]]
        );
    }

    /// Regex operators (~, ~*, !~, !~*) are native DataFusion SQL and need no
    /// translation for file backends (CSV, Parquet, JSON).
    #[tokio::test]
    async fn datafusion_regex_operators_are_native() {
        let mut file = tempfile::Builder::new().suffix(".csv").tempfile().unwrap();
        use std::io::Write;
        writeln!(file, "line").unwrap();
        writeln!(file, "key=AKIAIOSFODNN7EXAMPLE").unwrap();
        writeln!(file, "hello world").unwrap();
        writeln!(file, "GHP token").unwrap();
        file.flush().unwrap();

        let path = file.path().to_string_lossy().to_string();
        let mut options = std::collections::HashMap::new();
        options.insert("header".to_string(), "true".to_string());
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::CSV,
            file_path: Some(path.clone()),
            options,
            ..Default::default()
        };

        let client = DataFusionClient::new(connection_info).await.unwrap();
        let table_name = DataFusionClient::extract_table_name(&path);

        let results = client
            .execute_query(&format!(
                "SELECT line FROM {table_name} WHERE line ~ 'AKIA[0-9A-Z]{{16}}'"
            ))
            .await
            .unwrap();
        assert_eq!(results.len(), 2); // header + 1 match
        assert!(results[1][0].contains("AKIA"));

        let results = client
            .execute_query(&format!(
                "SELECT line FROM {table_name} WHERE line ~* 'ghp'"
            ))
            .await
            .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[1][0], "GHP token");

        let results = client
            .execute_query(&format!(
                "SELECT count(*) AS c FROM {table_name} WHERE line !~ 'AKIA'"
            ))
            .await
            .unwrap();
        assert_eq!(results[1][0], "2");
    }

    /// Regression test: relative paths (e.g. `./data.csv` or `data.csv`) must
    /// be resolved to absolute before handing to DataFusion. Without this,
    /// `register_parquet`/`register_csv` silently creates an empty listing
    /// table and both `\d` and `SELECT *` return nothing.
    #[tokio::test]
    async fn datafusion_client_resolves_relative_csv_path() {
        // Create a temp directory under cwd so relative paths resolve without
        // mutating the process-wide working directory (which would race with
        // parallel tests).
        let dir = tempfile::tempdir_in(".").unwrap();
        let file_path = dir.path().join("data.csv");
        let mut file = std::fs::File::create(&file_path).unwrap();
        use std::io::Write;
        writeln!(file, "id,name").unwrap();
        writeln!(file, "1,Alice").unwrap();
        writeln!(file, "2,Bob").unwrap();
        file.flush().unwrap();

        let dir_name = dir.path().file_name().unwrap().to_str().unwrap();
        let relative_path = format!("./{dir_name}/data.csv");

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::CSV,
            file_path: Some(relative_path),
            ..Default::default()
        };

        let client = DataFusionClient::new(connection_info).await.unwrap();
        let results = client
            .execute_query("SELECT * FROM data LIMIT 100")
            .await
            .unwrap();

        assert_eq!(results[0], vec!["id".to_string(), "name".to_string()]);
        assert_eq!(results[1], vec!["1".to_string(), "Alice".to_string()]);
        assert_eq!(results[2], vec!["2".to_string(), "Bob".to_string()]);
    }

    /// Regression test: `\d <table>` (get_table_details) must return the
    /// correct column list when the file was opened via a relative path.
    #[tokio::test]
    async fn datafusion_client_relative_path_table_details() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let file_path = dir.path().join("metrics.csv");
        let mut file = std::fs::File::create(&file_path).unwrap();
        use std::io::Write;
        writeln!(file, "id,value").unwrap();
        writeln!(file, "1,42").unwrap();
        file.flush().unwrap();

        let dir_name = dir.path().file_name().unwrap().to_str().unwrap();
        let relative_path = format!("./{dir_name}/metrics.csv");

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::CSV,
            file_path: Some(relative_path),
            ..Default::default()
        };

        let client = DataFusionClient::new(connection_info).await.unwrap();
        let details = client
            .metadata_provider
            .get_table_details("metrics", None)
            .await
            .unwrap();

        assert_eq!(details.schema, "public");
        assert_eq!(details.columns.len(), 2);
        assert_eq!(details.columns[0].name, "id");
        assert_eq!(details.columns[1].name, "value");
    }

    /// Helper: write a tiny parquet file using DataFusion's own writer so the
    /// regression tests below don't need an external fixture or the `parquet`
    /// crate as a direct dev-dependency.
    async fn write_parquet_fixture(path: &std::path::Path) {
        use datafusion::arrow::array::{Int32Array, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("name", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int32Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec!["alice", "bob"])),
            ],
        )
        .unwrap();

        // `tempdir_in(".")` keeps the temp fixture on the same filesystem as
        // cwd so a relative path resolves identically during the test run.
        let ctx = SessionContext::new();
        let df = ctx.read_batch(batch).unwrap();
        df.write_parquet(
            path.to_str().unwrap(),
            datafusion::dataframe::DataFrameWriteOptions::default(),
            None,
        )
        .await
        .unwrap();
    }

    /// Regression test: relative Parquet paths must resolve to absolute before
    /// registration. This mirrors `datafusion_client_resolves_relative_csv_path`
    /// but exercises `register_parquet`, which previous CSV-only coverage missed.
    #[tokio::test]
    async fn datafusion_client_resolves_relative_parquet_path() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let file_path = dir.path().join("data.parquet");
        write_parquet_fixture(&file_path).await;

        let dir_name = dir.path().file_name().unwrap().to_str().unwrap();
        let relative_path = format!("./{dir_name}/data.parquet");

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::Parquet,
            file_path: Some(relative_path),
            ..Default::default()
        };

        let client = DataFusionClient::new(connection_info).await.unwrap();
        let results = client
            .execute_query("SELECT * FROM data LIMIT 100")
            .await
            .unwrap();

        assert_eq!(results[0], vec!["id".to_string(), "name".to_string()]);
        assert_eq!(results[1], vec!["1".to_string(), "alice".to_string()]);
        assert_eq!(results[2], vec!["2".to_string(), "bob".to_string()]);
    }

    /// Regression test: `\d <table>` on a Parquet file opened via a relative
    /// path must report the columns read from the parquet schema, not an empty
    /// listing-table result. Reproduces the user-reported v0.31.1 regression
    /// where `dbc export.parquet` showed zero columns.
    #[tokio::test]
    async fn datafusion_client_relative_parquet_table_details() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let file_path = dir.path().join("metrics.parquet");
        write_parquet_fixture(&file_path).await;

        let dir_name = dir.path().file_name().unwrap().to_str().unwrap();
        let relative_path = format!("./{dir_name}/metrics.parquet");

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::Parquet,
            file_path: Some(relative_path),
            ..Default::default()
        };

        let client = DataFusionClient::new(connection_info).await.unwrap();
        let details = client
            .metadata_provider
            .get_table_details("metrics", None)
            .await
            .unwrap();

        assert_eq!(details.schema, "public");
        assert_eq!(
            details.columns.len(),
            2,
            "parquet relative path reported zero columns"
        );
        assert_eq!(details.columns[0].name, "id");
        assert_eq!(details.columns[1].name, "name");
    }

    // ---- glob selection ---------------------------------------------------

    use rstest::rstest;

    #[derive(Clone, Copy, Debug)]
    enum Kind {
        Csv,
        Parquet,
        Json,
    }

    impl Kind {
        fn database_type(self) -> DatabaseType {
            match self {
                Kind::Csv => DatabaseType::CSV,
                Kind::Parquet => DatabaseType::Parquet,
                Kind::Json => DatabaseType::JSON,
            }
        }

        fn ext(self) -> &'static str {
            match self {
                Kind::Csv => "csv",
                Kind::Parquet => "parquet",
                Kind::Json => "jsonl",
            }
        }
    }

    async fn write_parquet_ids(path: &Path, ids: &[i64], column: &str) {
        use datafusion::arrow::array::Int64Array;
        use datafusion::arrow::datatypes::Field;
        let schema = Arc::new(Schema::new(vec![Field::new(
            column,
            DataType::Int64,
            false,
        )]));
        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(ids.to_vec()))]).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        SessionContext::new()
            .read_batch(batch)
            .unwrap()
            .write_parquet(
                path.to_str().unwrap(),
                datafusion::dataframe::DataFrameWriteOptions::default(),
                None,
            )
            .await
            .unwrap();
    }

    fn write_text(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// A file of the given kind under `root` with one row per id.
    async fn fixture(kind: Kind, root: &Path, relative: &str, ids: &[i64]) {
        let path = root.join(relative);
        match kind {
            Kind::Parquet => write_parquet_ids(&path, ids, "id").await,
            Kind::Csv => {
                let rows: String = ids.iter().map(|id| format!("{id}\n")).collect();
                write_text(&path, &format!("id\n{rows}"));
            }
            Kind::Json => {
                let rows: String = ids.iter().map(|id| format!("{{\"id\":{id}}}\n")).collect();
                write_text(&path, &rows);
            }
        }
    }

    async fn open(
        kind: Kind,
        pattern: &str,
        cwd: &Path,
        options: &[(&str, &str)],
    ) -> Result<DataFusionClient, DatabaseError> {
        let mut connection_info = ConnectionInfo {
            database_type: kind.database_type(),
            file_path: Some(pattern.to_string()),
            ..Default::default()
        };
        for (key, value) in options {
            connection_info
                .options
                .insert((*key).to_string(), (*value).to_string());
        }
        DataFusionClient::new_in(connection_info, cwd).await
    }

    async fn ids(client: &DataFusionClient, table: &str) -> Vec<String> {
        client
            .execute_query(&format!("SELECT id FROM \"{table}\" ORDER BY id"))
            .await
            .unwrap()
            .into_iter()
            .skip(1)
            .map(|mut row| row.remove(0))
            .collect()
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[rstest]
    #[case::csv(Kind::Csv)]
    #[case::parquet(Kind::Parquet)]
    #[case::json(Kind::Json)]
    #[tokio::test]
    async fn glob_reads_only_the_matching_files(#[case] kind: Kind) {
        let dir = tempfile::tempdir().unwrap();
        let e = kind.ext();
        fixture(kind, dir.path(), &format!("logs/app-1.{e}"), &[1, 2]).await;
        fixture(kind, dir.path(), &format!("logs/app-2.{e}"), &[3]).await;
        // Same extension but another name, nested decoy, foreign format
        fixture(kind, dir.path(), &format!("logs/other.{e}"), &[90]).await;
        fixture(kind, dir.path(), &format!("logs/sub/app-3.{e}"), &[91]).await;
        write_text(&dir.path().join("logs/app-4.txt"), "id\n92\n");
        write_text(&dir.path().join("logs/app-5.md"), "# 93\n");

        let pattern = dir.path().join(format!("logs/app-*.{e}"));
        let client = open(kind, pattern.to_str().unwrap(), dir.path(), &[])
            .await
            .unwrap();

        assert_eq!(ids(&client, "logs").await, strings(&["1", "2", "3"]));
        assert_eq!(client.get_current_database(), "logs");
        let tables = client.metadata_provider.get_tables(None).await.unwrap();
        assert_eq!(tables, vec!["logs"]);
    }

    #[rstest]
    #[case::csv(Kind::Csv)]
    #[case::parquet(Kind::Parquet)]
    #[case::json(Kind::Json)]
    #[tokio::test]
    async fn a_single_match_still_names_the_table_after_the_directory(#[case] kind: Kind) {
        let dir = tempfile::tempdir().unwrap();
        let e = kind.ext();
        fixture(kind, dir.path(), &format!("metrics/only.{e}"), &[7]).await;
        fixture(kind, dir.path(), &format!("metrics/other.txt.{e}"), &[8]).await;

        let client = open(kind, &format!("metrics/o*ly.{e}"), dir.path(), &[])
            .await
            .unwrap();

        assert_eq!(ids(&client, "metrics").await, strings(&["7"]));
        assert_eq!(client.get_current_database(), "metrics");
    }

    #[tokio::test]
    async fn relative_patterns_resolve_against_the_given_directory() {
        let dir = tempfile::tempdir().unwrap();
        fixture(Kind::Csv, dir.path(), "data/a.csv", &[1]).await;
        fixture(Kind::Csv, dir.path(), "data/b.csv", &[2]).await;
        fixture(Kind::Csv, dir.path(), "elsewhere/c.csv", &[9]).await;

        let client = open(Kind::Csv, "*.csv", &dir.path().join("data"), &[])
            .await
            .unwrap();
        assert_eq!(ids(&client, "data").await, strings(&["1", "2"]));

        let client = open(Kind::Csv, "./data/../data/[ab].csv", dir.path(), &[])
            .await
            .unwrap();
        assert_eq!(ids(&client, "data").await, strings(&["1", "2"]));
    }

    #[tokio::test]
    async fn existing_literal_names_with_wildcard_characters_are_files() {
        let dir = tempfile::tempdir().unwrap();
        fixture(Kind::Csv, dir.path(), "a[1].csv", &[1]).await;
        fixture(Kind::Csv, dir.path(), "a1.csv", &[2]).await;
        fixture(Kind::Csv, dir.path(), "logs[1]/x.csv", &[3]).await;
        fixture(Kind::Csv, dir.path(), "logs1/decoy.csv", &[4]).await;

        let client = open(Kind::Csv, "a[1].csv", dir.path(), &[]).await.unwrap();
        let tables = client.metadata_provider.get_tables(None).await.unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(ids(&client, &tables[0]).await, strings(&["1"]));

        let client = open(Kind::Csv, "logs[1]/*.csv", dir.path(), &[])
            .await
            .unwrap();
        let tables = client.metadata_provider.get_tables(None).await.unwrap();
        assert_eq!(ids(&client, &tables[0]).await, strings(&["3"]));
    }

    #[rstest]
    #[case::csv(Kind::Csv)]
    #[case::parquet(Kind::Parquet)]
    #[case::json(Kind::Json)]
    #[tokio::test]
    async fn a_pattern_without_eligible_files_is_an_error(#[case] kind: Kind) {
        let dir = tempfile::tempdir().unwrap();
        // Unrelated files exist next to the pattern; none may be read instead
        write_text(&dir.path().join("logs/readme.txt"), "x");
        write_text(&dir.path().join("logs/data.bin"), "x");
        fixture(Kind::Csv, dir.path(), "logs/foreign.csv", &[1]).await;
        let e = match kind {
            Kind::Csv => "tsv",
            other => other.ext(),
        };

        let error = open(kind, &format!("logs/nomatch-*.{e}"), dir.path(), &[])
            .await
            .err()
            .expect("no match must fail")
            .to_string();
        assert!(error.contains("No "), "{error}");
        assert!(error.contains("nomatch-*"), "{error}");
    }

    #[tokio::test]
    async fn pattern_extension_filter_ignores_other_formats() {
        let dir = tempfile::tempdir().unwrap();
        fixture(Kind::Csv, dir.path(), "d/a.csv", &[1]).await;
        write_text(&dir.path().join("d/b.json"), "{\"id\": 2}\n");
        // `*` matches both files; only the CSV engine's own are read
        let client = open(Kind::Csv, "d/*", dir.path(), &[]).await.unwrap();
        assert_eq!(ids(&client, "d").await, strings(&["1"]));
        let client = open(Kind::Json, "d/*", dir.path(), &[]).await.unwrap();
        assert_eq!(ids(&client, "d").await, strings(&["2"]));
    }

    #[tokio::test]
    async fn malformed_pattern_is_a_connection_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = open(Kind::Csv, "a[.csv", dir.path(), &[])
            .await
            .err()
            .expect("malformed pattern")
            .to_string();
        assert!(error.contains("Invalid glob pattern"), "{error}");
    }

    #[rstest]
    #[case::csv(Kind::Csv)]
    #[case::parquet(Kind::Parquet)]
    #[case::json(Kind::Json)]
    #[tokio::test]
    async fn double_star_recurses_including_the_root_directory(#[case] kind: Kind) {
        let dir = tempfile::tempdir().unwrap();
        let e = kind.ext();
        fixture(kind, dir.path(), &format!("logs/top.{e}"), &[1]).await;
        fixture(kind, dir.path(), &format!("logs/x/mid.{e}"), &[2]).await;
        fixture(kind, dir.path(), &format!("logs/x/y/deep.{e}"), &[3]).await;
        fixture(kind, dir.path(), &format!("other/skip.{e}"), &[99]).await;

        let client = open(kind, &format!("logs/**/*.{e}"), dir.path(), &[])
            .await
            .unwrap();
        assert_eq!(ids(&client, "logs").await, strings(&["1", "2", "3"]));
        assert_eq!(client.get_current_database(), "logs");
    }

    #[tokio::test]
    async fn names_with_spaces_and_percent_signs_are_not_re_read_as_patterns() {
        let dir = tempfile::tempdir().unwrap();
        fixture(Kind::Csv, dir.path(), "my logs/50% off/a one.csv", &[1]).await;
        fixture(Kind::Csv, dir.path(), "my logs/50% off/b two.csv", &[2]).await;

        let client = open(Kind::Csv, "my logs/50% off/*.csv", dir.path(), &[])
            .await
            .unwrap();
        let tables = client.metadata_provider.get_tables(None).await.unwrap();
        assert_eq!(tables, vec!["_50%_off"]);
        assert_eq!(ids(&client, "_50%_off").await, strings(&["1", "2"]));
        // The single spaced file is an existing literal, not a pattern
        let client = open(Kind::Csv, "my logs/50% off/a one.csv", dir.path(), &[])
            .await
            .unwrap();
        assert_eq!(client.get_current_database(), "a_one");
    }

    #[tokio::test]
    async fn tsv_files_infer_a_tab_delimiter_unless_overridden() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("t/a.tsv"), "id\tname\n1\tx\n");
        write_text(&dir.path().join("t/b.TAB"), "id\tname\n2\ty\n");
        write_text(&dir.path().join("p/a.csv"), "id,name\n3,x\n");
        write_text(&dir.path().join("p/b.tsv"), "id\tname\n4\ty\n");

        let client = open(Kind::Csv, "t/*", dir.path(), &[]).await.unwrap();
        assert_eq!(ids(&client, "t").await, strings(&["1", "2"]));

        // Files that imply different delimiters need an explicit one
        let error = open(Kind::Csv, "p/*", dir.path(), &[])
            .await
            .err()
            .expect("mixed delimiters")
            .to_string();
        assert!(error.contains("different CSV delimiters"), "{error}");
        assert!(error.contains("b.tsv"), "{error}");

        // An explicit delimiter applies to every file
        write_text(&dir.path().join("s/a.csv"), "id;name\n5;x\n");
        write_text(&dir.path().join("s/b.tsv"), "id;name\n6;y\n");
        let client = open(Kind::Csv, "s/*", dir.path(), &[("delimiter", ";")])
            .await
            .unwrap();
        assert_eq!(ids(&client, "s").await, strings(&["5", "6"]));
    }

    #[tokio::test]
    async fn csv_files_with_different_headers_do_not_combine() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("d/a.csv"), "id,name\n1,x\n");
        write_text(&dir.path().join("d/b.csv"), "id,other\n2,y\n");
        let error = open(Kind::Csv, "d/*.csv", dir.path(), &[])
            .await
            .err()
            .expect("different headers")
            .to_string();
        assert!(error.contains("do not share one schema"), "{error}");
        assert!(error.contains("name") && error.contains("other"), "{error}");

        // Same names in another order are mislabelled by position: refused too
        write_text(&dir.path().join("e/a.csv"), "id,name\n1,x\n");
        write_text(&dir.path().join("e/b.csv"), "name,id\ny,2\n");
        assert!(open(Kind::Csv, "e/*.csv", dir.path(), &[]).await.is_err());
    }

    async fn rows(client: &DataFusionClient, sql: &str) -> Vec<Vec<String>> {
        client
            .execute_query(sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .into_iter()
            .skip(1)
            .collect()
    }

    fn row(values: &[&str]) -> Vec<String> {
        strings(values)
    }

    #[tokio::test]
    async fn parquet_files_with_different_columns_combine_with_nulls() {
        use datafusion::arrow::array::{Int64Array, StringArray};
        use datafusion::arrow::datatypes::Field;
        let dir = tempfile::tempdir().unwrap();
        write_parquet_ids(&dir.path().join("d/a.parquet"), &[1], "id").await;
        // b has an extra column
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("extra", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![2])),
                Arc::new(StringArray::from(vec!["x"])),
            ],
        )
        .unwrap();
        SessionContext::new()
            .read_batch(batch)
            .unwrap()
            .write_parquet(
                dir.path().join("d/b.parquet").to_str().unwrap(),
                datafusion::dataframe::DataFrameWriteOptions::default(),
                None,
            )
            .await
            .unwrap();

        let client = open(Kind::Parquet, "d/*.parquet", dir.path(), &[])
            .await
            .expect("different column sets combine");
        let all = rows(&client, "SELECT id, extra FROM d ORDER BY id").await;
        assert_eq!(all.len(), 2);
        assert_eq!(all[0][0], "1");
        assert_ne!(all[0][1], "x", "the file without the column reads NULL");
        assert_eq!(all[1], row(&["2", "x"]));
    }

    #[tokio::test]
    async fn parquet_files_whose_column_types_conflict_do_not_combine() {
        use datafusion::arrow::array::StringArray;
        use datafusion::arrow::datatypes::Field;
        let dir = tempfile::tempdir().unwrap();
        write_parquet_ids(&dir.path().join("d/a.parquet"), &[1], "id").await;
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Utf8, false)]));
        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(vec!["x"]))]).unwrap();
        SessionContext::new()
            .read_batch(batch)
            .unwrap()
            .write_parquet(
                dir.path().join("d/b.parquet").to_str().unwrap(),
                datafusion::dataframe::DataFrameWriteOptions::default(),
                None,
            )
            .await
            .unwrap();
        let error = open(Kind::Parquet, "d/*.parquet", dir.path(), &[])
            .await
            .err()
            .expect("conflicting types")
            .to_string();
        assert!(error.contains("incompatible"), "{error}");
    }

    #[tokio::test]
    async fn csv_empty_files_are_ignored_and_header_only_files_accepted() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("d/a.csv"), "id,v\n1,10\n");
        write_text(&dir.path().join("d/b.csv"), "");
        write_text(&dir.path().join("d/c.csv"), "id,v\n");
        write_text(&dir.path().join("d/d.csv"), "id,v\n2,20\n");
        let client = open(Kind::Csv, "d/*.csv", dir.path(), &[])
            .await
            .expect("an empty and a header-only file do not break the set");
        assert_eq!(
            rows(&client, "SELECT id, v FROM d ORDER BY id").await,
            vec![row(&["1", "10"]), row(&["2", "20"])]
        );
        // Types stay numeric: the header-only file says nothing about them
        assert_eq!(
            rows(&client, "SELECT sum(v) FROM d").await,
            vec![row(&["30"])]
        );
    }

    #[tokio::test]
    async fn csv_files_with_no_data_at_all_give_an_empty_table_or_an_error() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("h/a.csv"), "id,v\n");
        write_text(&dir.path().join("h/b.csv"), "id,v\n");
        let client = open(Kind::Csv, "h/*.csv", dir.path(), &[])
            .await
            .expect("header-only files are a table without rows");
        assert!(rows(&client, "SELECT id, v FROM h").await.is_empty());

        write_text(&dir.path().join("z/a.csv"), "");
        write_text(&dir.path().join("z/b.csv"), "");
        let error = open(Kind::Csv, "z/*.csv", dir.path(), &[])
            .await
            .err()
            .expect("nothing usable")
            .to_string();
        assert!(error.contains("empty"), "{error}");
    }

    #[tokio::test]
    async fn csv_column_types_are_widened_across_files() {
        let dir = tempfile::tempdir().unwrap();
        // Int64 + Float64 is Float64
        write_text(&dir.path().join("n/a.csv"), "id,v\n1,10\n");
        write_text(&dir.path().join("n/b.csv"), "id,v\n2,2.5\n");
        let client = open(Kind::Csv, "n/*.csv", dir.path(), &[]).await.unwrap();
        assert_eq!(
            rows(&client, "SELECT id, v FROM n ORDER BY id").await,
            vec![row(&["1", "10.0"]), row(&["2", "2.5"])]
        );
        assert_eq!(
            rows(&client, "SELECT sum(v) FROM n").await,
            vec![row(&["12.5"])]
        );

        // Anything else is text
        write_text(&dir.path().join("t/a.csv"), "id,v\n1,10\n");
        write_text(&dir.path().join("t/b.csv"), "id,v\n2,abc\n");
        let client = open(Kind::Csv, "t/*.csv", dir.path(), &[]).await.unwrap();
        assert_eq!(
            rows(&client, "SELECT v FROM t ORDER BY id").await,
            vec![row(&["10"]), row(&["abc"])]
        );

        // A column that is empty in one file takes the other file's type
        write_text(&dir.path().join("e/a.csv"), "id,v\n1,\n");
        write_text(&dir.path().join("e/b.csv"), "id,v\n2,7\n");
        let client = open(Kind::Csv, "e/*.csv", dir.path(), &[]).await.unwrap();
        assert_eq!(
            rows(&client, "SELECT sum(v) FROM e").await,
            vec![row(&["7"])]
        );
    }

    #[tokio::test]
    async fn json_empty_files_and_empty_arrays_are_zero_rows() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("j/a.json"), "[{\"id\": 1}, {\"id\": 2}]");
        write_text(&dir.path().join("j/b.json"), "");
        write_text(&dir.path().join("j/c.json"), "  \n");
        write_text(&dir.path().join("j/d.json"), "[]");
        write_text(&dir.path().join("j/e.jsonl"), "{\"id\": 3}\n");
        let client = open(Kind::Json, "j/*", dir.path(), &[])
            .await
            .expect("empty JSON files are zero rows");
        assert_eq!(ids(&client, "j").await, strings(&["1", "2", "3"]));

        write_text(&dir.path().join("k/a.json"), "[]");
        write_text(&dir.path().join("k/b.json"), "");
        let error = open(Kind::Json, "k/*.json", dir.path(), &[])
            .await
            .err()
            .expect("no record anywhere")
            .to_string();
        assert!(error.contains("empty"), "{error}");
    }

    #[cfg(unix)]
    #[rstest]
    #[case::csv(Kind::Csv)]
    #[case::parquet(Kind::Parquet)]
    #[case::json(Kind::Json)]
    #[tokio::test]
    async fn a_file_reached_directly_and_through_a_symlink_is_read_once(#[case] kind: Kind) {
        let dir = tempfile::tempdir().unwrap();
        let e = kind.ext();
        fixture(kind, dir.path(), &format!("d/a.{e}"), &[1]).await;
        fixture(kind, dir.path(), &format!("d/b.{e}"), &[2]).await;
        std::os::unix::fs::symlink(
            dir.path().join(format!("d/a.{e}")),
            dir.path().join(format!("d/alias.{e}")),
        )
        .unwrap();
        // A link to a directory with the same files, reached by `**`
        std::fs::create_dir_all(dir.path().join("d/sub")).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join(format!("d/b.{e}")),
            dir.path().join(format!("d/sub/b-link.{e}")),
        )
        .unwrap();

        let client = open(kind, &format!("d/*.{e}"), dir.path(), &[])
            .await
            .unwrap();
        assert_eq!(ids(&client, "d").await, strings(&["1", "2"]));
        let client = open(kind, &format!("d/**/*.{e}"), dir.path(), &[])
            .await
            .unwrap();
        assert_eq!(ids(&client, "d").await, strings(&["1", "2"]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_literal_path_through_a_symlink_opens_what_the_system_opens() {
        let dir = tempfile::tempdir().unwrap();
        // link -> other/sub, so `link/..` is `other`, not the directory holding `link`
        write_text(&dir.path().join("x.csv"), "id\n1\n");
        write_text(&dir.path().join("other/x.csv"), "id\n2\n");
        std::fs::create_dir_all(dir.path().join("other/sub")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("other/sub"), dir.path().join("link")).unwrap();

        let client = open(Kind::Csv, "link/../x.csv", dir.path(), &[])
            .await
            .unwrap();
        let tables = client.metadata_provider.get_tables(None).await.unwrap();
        assert_eq!(ids(&client, &tables[0]).await, strings(&["2"]));
    }

    #[tokio::test]
    async fn parquet_column_names_are_normalised_once_for_the_whole_table() {
        let dir = tempfile::tempdir().unwrap();
        write_parquet_ids(&dir.path().join("d/a.parquet"), &[1], "ID").await;
        write_parquet_ids(&dir.path().join("d/b.parquet"), &[2], "ID").await;
        let client = open(Kind::Parquet, "d/*.parquet", dir.path(), &[])
            .await
            .unwrap();
        // The unquoted lower-case name works
        assert_eq!(ids(&client, "d").await, strings(&["1", "2"]));
    }

    fn gzip(content: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(content).unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn plain_and_gzip_files_read_as_one_table() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("g/a.csv"), "id\n1\n");
        std::fs::write(dir.path().join("g/b.csv.gz"), gzip(b"id\n2\n")).unwrap();
        // Two gzip members in one file are both read
        let mut members = gzip(b"id\n3\n");
        members.extend(gzip(b"4\n"));
        std::fs::write(dir.path().join("g/c.CSV.GZIP"), members).unwrap();

        let client = open(Kind::Csv, "g/*", dir.path(), &[]).await.unwrap();
        assert_eq!(ids(&client, "g").await, strings(&["1", "2", "3", "4"]));
        assert_eq!(client.temp_files.len(), 2);
    }

    #[tokio::test]
    async fn gzip_wrapped_parquet_and_json_are_read() {
        let dir = tempfile::tempdir().unwrap();
        write_parquet_ids(&dir.path().join("raw.parquet"), &[5, 6], "id").await;
        let bytes = std::fs::read(dir.path().join("raw.parquet")).unwrap();
        std::fs::create_dir_all(dir.path().join("p")).unwrap();
        std::fs::write(dir.path().join("p/a.parquet.gz"), gzip(&bytes)).unwrap();
        let client = open(Kind::Parquet, "p/*", dir.path(), &[]).await.unwrap();
        assert_eq!(ids(&client, "p").await, strings(&["5", "6"]));

        write_text(&dir.path().join("j/x.txt"), "ignored");
        std::fs::write(
            dir.path().join("j/a.json.gz"),
            gzip(b"[{\"id\":1},{\"id\":2}]"),
        )
        .unwrap();
        let client = open(Kind::Json, "j/*", dir.path(), &[]).await.unwrap();
        assert_eq!(ids(&client, "j").await, strings(&["1", "2"]));
    }

    #[tokio::test]
    async fn invalid_gzip_and_unsupported_compression_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("g/a.csv"), "id\n1\n");
        write_text(&dir.path().join("g/b.csv.gz"), "this is not gzip");
        let error = open(Kind::Csv, "g/*", dir.path(), &[])
            .await
            .err()
            .expect("corrupt gzip")
            .to_string();
        assert!(error.contains("b.csv.gz"), "{error}");

        write_text(&dir.path().join("z/a.csv"), "id\n1\n");
        write_text(&dir.path().join("z/b.csv.zst"), "frame");
        let error = open(Kind::Csv, "z/*", dir.path(), &[])
            .await
            .err()
            .expect("zstd shard must not be skipped")
            .to_string();
        assert!(
            error.contains(".zst") && error.contains("b.csv.zst"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn json_arrays_and_line_delimited_files_combine_with_optional_fields() {
        let dir = tempfile::tempdir().unwrap();
        write_text(
            &dir.path().join("j/a.json"),
            "[{\"id\":1,\"tag\":\"x\"},{\"id\":2}]",
        );
        write_text(
            &dir.path().join("j/b.jsonl"),
            "{\"id\":3,\"extra\":true}\n{\"id\":4}\n",
        );
        write_text(&dir.path().join("j/c.json"), "{\n  \"id\": 5\n}\n");
        write_text(&dir.path().join("j/d.json"), "{\"id\":6}\n");

        let client = open(Kind::Json, "j/*", dir.path(), &[]).await.unwrap();
        assert_eq!(
            ids(&client, "j").await,
            strings(&["1", "2", "3", "4", "5", "6"])
        );
        let columns = client
            .execute_query("SELECT * FROM j LIMIT 1")
            .await
            .unwrap();
        for name in ["id", "tag", "extra"] {
            assert!(
                columns[0].iter().any(|c| c == name),
                "{name} in {:?}",
                columns[0]
            );
        }
        // Duplicates across files are kept
        write_text(&dir.path().join("k/a.jsonl"), "{\"id\":1}\n");
        write_text(&dir.path().join("k/b.jsonl"), "{\"id\":1}\n");
        let client = open(Kind::Json, "k/*", dir.path(), &[]).await.unwrap();
        assert_eq!(ids(&client, "k").await, strings(&["1", "1"]));
    }

    #[tokio::test]
    async fn malformed_json_and_conflicting_types_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("m/a.json"), "{ not json");
        let error = open(Kind::Json, "m/*.json", dir.path(), &[])
            .await
            .err()
            .expect("malformed json")
            .to_string();
        assert!(error.contains("a.json"), "{error}");

        write_text(&dir.path().join("t/a.jsonl"), "{\"id\":1}\n");
        write_text(&dir.path().join("t/b.jsonl"), "{\"id\":\"one\"}\n");
        let error = open(Kind::Json, "t/*.jsonl", dir.path(), &[])
            .await
            .err()
            .expect("conflicting types")
            .to_string();
        assert!(error.contains("incompatible"), "{error}");
    }

    #[tokio::test]
    async fn two_clients_with_the_same_basename_do_not_interfere() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("one/data.jsonl"), "{\"id\":1}\n");
        write_text(&dir.path().join("two/data.jsonl"), "{\"id\":2}\n");
        let first = open(Kind::Json, "one/data.jsonl", dir.path(), &[])
            .await
            .unwrap();
        let second = open(Kind::Json, "two/data.jsonl", dir.path(), &[])
            .await
            .unwrap();
        assert_eq!(ids(&first, "data").await, strings(&["1"]));
        assert_eq!(ids(&second, "data").await, strings(&["2"]));
    }

    #[tokio::test]
    async fn temporary_files_are_removed_with_the_client() {
        let dir = tempfile::tempdir().unwrap();
        write_text(&dir.path().join("t/a.json"), "[{\"id\":1}]");
        std::fs::write(dir.path().join("t/b.csv.gz"), gzip(b"id\n1\n")).unwrap();
        let client = open(Kind::Json, "t/a.json", dir.path(), &[]).await.unwrap();
        let temps: Vec<PathBuf> = client
            .temp_files
            .iter()
            .map(|f| f.path().to_path_buf())
            .collect();
        assert_eq!(temps.len(), 1);
        assert!(temps[0].exists());
        drop(client);
        assert!(!temps[0].exists());
        // The user's own files are untouched
        assert!(dir.path().join("t/a.json").exists());
    }

    #[tokio::test]
    async fn explicit_directories_and_single_files_keep_working() {
        let dir = tempfile::tempdir().unwrap();
        fixture(Kind::Csv, dir.path(), "d/a.csv", &[1]).await;
        fixture(Kind::Csv, dir.path(), "d/b.csv", &[2]).await;
        write_text(&dir.path().join("d/notes.txt"), "ignored");
        let client = open(Kind::Csv, "d", dir.path(), &[]).await.unwrap();
        assert_eq!(ids(&client, "d").await, strings(&["1", "2"]));
        assert_eq!(client.get_current_database(), "d");

        // A single file with a name that is not one of the engine's suffixes
        write_text(&dir.path().join("odd.data"), "id\n7\n");
        let client = open(Kind::Csv, "odd.data", dir.path(), &[]).await.unwrap();
        assert_eq!(ids(&client, "odd").await, strings(&["7"]));
        assert_eq!(client.get_current_database(), "odd");
    }

    #[tokio::test]
    async fn symlinked_files_are_named_after_the_link() {
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            write_text(&dir.path().join("real_name.csv"), "id\n1\n");
            std::os::unix::fs::symlink(
                dir.path().join("real_name.csv"),
                dir.path().join("alias.csv"),
            )
            .unwrap();
            let client = open(Kind::Csv, "alias.csv", dir.path(), &[]).await.unwrap();
            assert_eq!(client.get_current_database(), "alias");
            assert_eq!(ids(&client, "alias").await, strings(&["1"]));
        }
    }

    #[tokio::test]
    async fn a_missing_file_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = open(Kind::Csv, "missing.csv", dir.path(), &[])
            .await
            .err()
            .expect("missing file")
            .to_string();
        assert!(error.contains("File not found"), "{error}");
    }
}
