use crate::database::NullMask;
use crate::model::{ColumnFilteringInfo, TableDetails};
use crate::output_format::OutputFormat;
use chrono;
use prettytable::{Cell, Row, Table};

const MAX_FORMAT_CELL_CHARS: usize = 4_096;
const MAX_FORMAT_DATA_ROWS: usize = 10_000;
const MAX_FORMAT_OUTPUT_BYTES: usize = 32 * 1024 * 1024;

fn bounded_cell_prefix(value: &str, max_chars: usize) -> (&str, bool) {
    match value.char_indices().nth(max_chars) {
        Some((split_at, _)) => (&value[..split_at], true),
        None => (value, false),
    }
}

/// Sanitize a cell value for table display by replacing newlines and control characters.
///
/// This also caps cell display size before allocating replacements. Without this,
/// a single huge text cell (for example a Parquet `file_content` column) can make
/// dbcrust allocate a massive formatted table and freeze the terminal/machine.
fn sanitize_cell_for_display(value: &str) -> String {
    let (prefix, truncated) = bounded_cell_prefix(value, MAX_FORMAT_CELL_CHARS);

    // Replace various newline formats with a visual indicator.
    // Use ↵ (U+21B5) as a visual newline indicator.
    // Handle \r\n first to avoid double replacement, then handle remaining \n and \r.
    let mut sanitized = prefix
        .replace("\r\n", "↵")
        .replace(['\n', '\r'], "↵")
        // Also handle tabs which can mess up column alignment.
        .replace('\t', "→");

    if truncated {
        sanitized.push_str(&format!("… [truncated; {} bytes]", value.len()));
    }

    sanitized
}

/// Format a data type with enum values if available
fn format_type_with_enum_values(data_type: &str, enum_values: &Option<Vec<String>>) -> String {
    match enum_values {
        Some(values) if !values.is_empty() => {
            // Format enum values in a readable way
            let values_str = values.join(", ");
            format!("{data_type} ({values_str})")
        }
        _ => data_type.to_string(),
    }
}

/// Safe formatting function to prevent "Formatting argument out of range" errors
fn safe_format_with_width(text: &str, width: usize, left_align: bool) -> String {
    if width == 0 {
        return text.to_string();
    }

    if text.len() >= width {
        text.to_string()
    } else {
        let padding = width - text.len();
        if left_align {
            format!("{}{}", text, " ".repeat(padding))
        } else {
            format!("{}{}", " ".repeat(padding), text)
        }
    }
}

#[allow(dead_code)]
pub fn format_query_results_expanded(data: &[Vec<String>]) -> Vec<Table> {
    let mut tables = Vec::new();

    if data.len() < 2 {
        // If there's only a header row or empty data, return empty tables vector
        return tables;
    }

    let header = &data[0]; // First row is header

    // For each data row, create a separate vertical table, bounded so expanded
    // mode cannot create an unbounded number of prettytable allocations.
    for (i, row) in data.iter().skip(1).take(MAX_FORMAT_DATA_ROWS).enumerate() {
        let mut table = Table::new();

        // Add title row indicating record number
        table.add_row(Row::new(vec![
            Cell::new(&format!("Record {}", i + 1)),
            Cell::new(""),
        ]));

        // Add each field with its column name and value
        for (col_idx, col_name) in header.iter().enumerate() {
            // Make sure we don't go out of bounds
            if col_idx < row.len() {
                let cell_value = sanitize_cell_for_display(&row[col_idx]);
                table.add_row(Row::new(vec![Cell::new(col_name), Cell::new(&cell_value)]));
            }
        }

        tables.push(table);
    }

    if data.len().saturating_sub(1) > MAX_FORMAT_DATA_ROWS {
        let mut table = Table::new();
        table.add_row(Row::new(vec![
            Cell::new("⚠ Output truncated"),
            Cell::new(&format!(
                "showing first {MAX_FORMAT_DATA_ROWS} rows out of {} returned rows",
                data.len() - 1
            )),
        ]));
        tables.push(table);
    }

    tables
}

#[allow(dead_code)]
pub fn format_query_results_psql(data: &[Vec<String>]) -> String {
    format_query_results_psql_with_info(data, None)
}

#[allow(dead_code)]
pub fn format_query_results_psql_with_info(
    data: &[Vec<String>],
    column_info: Option<&ColumnFilteringInfo>,
) -> String {
    // Use panic catching to handle any formatting errors gracefully
    let result = std::panic::catch_unwind(|| format_query_results_psql_internal(data, column_info));

    match result {
        Ok(formatted) => formatted,
        Err(_panic_info) => {
            eprintln!("PANIC caught in format_query_results_psql!");

            // Log the analysis instead of writing a file into the user's CWD:
            // it contains actual row contents (data leak into arbitrary
            // directories). It lands in the configured log sink only.
            let analysis = analyze_format_crash(data, "query_results_formatting");
            tracing::error!("Formatting crash analysis:\n{analysis}");
            eprintln!("Enable [logging] in config.toml to capture crash details.");

            // Return a safe fallback representation
            if data.is_empty() {
                return "No data to display".to_string();
            }

            let mut fallback = String::new();
            fallback.push_str("=== FORMATTING ERROR - SAFE FALLBACK ===\n");
            fallback.push_str(&format!("Rows: {}\n", data.len()));
            if !data.is_empty() {
                fallback.push_str(&format!("Columns: {}\n", data[0].len()));
                fallback.push_str("Header: ");
                for (i, col) in data[0].iter().enumerate() {
                    if i > 0 {
                        fallback.push_str(", ");
                    }
                    fallback.push_str(&format!("\"{col}\""));
                }
                fallback.push('\n');
                fallback.push_str("First few rows (unformatted):\n");
                for (row_idx, row) in data.iter().skip(1).take(3).enumerate() {
                    fallback.push_str(&format!("Row {}: {:?}\n", row_idx + 1, row));
                }
            }
            fallback.push_str("Enable debug logging for detailed analysis\n");
            fallback
        }
    }
}

/// Render one result set in the requested output format.
///
/// This is the single dispatch point for query-result rendering. `Expanded`
/// as a format is equivalent to `Table` with `expanded = true` (the `\x`
/// toggle), so both spellings render identically.
///
/// `nulls` says which data cells are SQL NULL. Only `json` and `jsonl` read
/// it (they write `null`); every other format prints the cell text as it
/// always did.
pub fn render_query_results(
    data: &[Vec<String>],
    column_info: Option<&ColumnFilteringInfo>,
    format: OutputFormat,
    expanded: bool,
    nulls: &NullMask,
) -> String {
    render_query_results_with_limit(data, column_info, format, expanded, nulls, false)
}

/// [`render_query_results`] for a result that an automatic row limit cut:
/// `more_rows` says the engine had more rows than were returned. `json` and
/// `jsonl` report it as `truncated` (the other formats show the rows only).
pub fn render_query_results_with_limit(
    data: &[Vec<String>],
    column_info: Option<&ColumnFilteringInfo>,
    format: OutputFormat,
    expanded: bool,
    nulls: &NullMask,
    more_rows: bool,
) -> String {
    render_query_results_checked(data, column_info, format, expanded, nulls, more_rows).text
}

/// The line `-o csv` prints on standard error when the result was cut: csv
/// has nowhere in its data to say it (json says `truncated`).
pub const CSV_CUT_WARNING: &str = "warning: the csv output is incomplete: the result was cut short \
(--max-rows, the engine's own row limit or the output size budget); raise the limit, narrow the \
query, or use -o json, which reports `truncated`";

/// The warning that goes with a table that holds only the first rows, where
/// nothing else says so. Oracle results are cut while they are read (the
/// default limit, `--max-rows` or `max_rows`): no `LIMIT` shows in the text.
pub fn table_cut_warning(
    database_type: &crate::database::DatabaseType,
    format: OutputFormat,
    cut: bool,
) -> Option<&'static str> {
    let table = matches!(format, OutputFormat::Table | OutputFormat::Expanded);
    (cut && table && *database_type == crate::database::DatabaseType::Oracle).then_some(
        "warning: not every row is shown: the result was cut (--max-rows sets the number, 0 \
         removes the limit)",
    )
}

/// A rendered result and whether it holds less than the query returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    /// Rows were left out: the engine's or the automatic limit cut the result
    /// (`more_rows`), or the output budget did. Always the same fact the
    /// machine formats report as `truncated`; csv has no place for it in the
    /// data, so the caller says it on standard error.
    pub cut: bool,
}

/// [`render_query_results_with_limit`] that also says whether anything was
/// left out.
///
/// The 10,000-row display cap is a limit of the **table** renderers (a
/// terminal cannot show more). `json`, `jsonl` and `csv` print every row they
/// are given, up to the output byte budget; what keeps the process safe is
/// that budget (so a huge result is cut and reported, never printed whole)
/// and each engine's own ceiling, not a row count.
pub fn render_query_results_checked(
    data: &[Vec<String>],
    column_info: Option<&ColumnFilteringInfo>,
    format: OutputFormat,
    expanded: bool,
    nulls: &NullMask,
    more_rows: bool,
) -> Rendered {
    // json, jsonl and csv carry data only: trailing rows that are messages for
    // people (`(0 rows)`) stay in the table
    let data = match format {
        OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Csv
            if nulls.trailing_notes() > 0 =>
        {
            &data[..data
                .len()
                .saturating_sub(nulls.trailing_notes())
                .max(1.min(data.len()))]
        }
        _ => data,
    };
    match format {
        OutputFormat::Table | OutputFormat::Expanded => {
            let text = if expanded || format == OutputFormat::Expanded {
                let mut out = String::new();
                for table in format_query_results_expanded(data) {
                    out.push_str(&format!("{table}\n"));
                }
                out
            } else {
                format_query_results_psql_with_info(data, column_info)
            };
            Rendered {
                text,
                cut: more_rows || data.len().saturating_sub(1) > MAX_FORMAT_DATA_ROWS,
            }
        }
        OutputFormat::Csv => csv_rendered(data, nulls, more_rows),
        OutputFormat::Json => json_rendered(data, nulls, more_rows),
        OutputFormat::Jsonl => jsonl_rendered(data, nulls, more_rows),
    }
}

/// What a statement that returned **no row** prints in one-shot mode, or
/// `None` for nothing.
///
/// `columns` are the result set's columns when the engine knows them;
/// `returns_rows` says the statement is of a kind that answers with a result
/// set (a `SELECT`, not a `CREATE TABLE`). `-o json` always carries the
/// envelope for a result set, with `"columns":[]` when the engine could not
/// say; `-o csv` is the header line when the columns are known; jsonl has one
/// object per row (none here), and table/expanded output is unchanged
/// (nothing). A statement without a result set prints nothing in every format.
pub fn render_empty_result(
    format: OutputFormat,
    columns: &[String],
    returns_rows: bool,
) -> Option<String> {
    match format {
        OutputFormat::Json if returns_rows || !columns.is_empty() => Some(
            format_query_results_json_with_limit(&[columns.to_vec()], &NullMask::default(), false),
        ),
        OutputFormat::Csv if !columns.is_empty() => {
            Some(format_query_results_csv(&[columns.to_vec()]))
        }
        _ => None,
    }
}

/// Escape a value as a JSON string literal (infallible for UTF-8 input).
fn json_string(value: &str) -> String {
    serde_json::Value::String(value.to_string()).to_string()
}

/// One cell as JSON: `null` for a SQL NULL, else the string.
fn json_cell(cell: &str, is_null: bool, machine: Option<&str>) -> String {
    if is_null {
        "null".to_string()
    } else {
        json_string(machine.unwrap_or(cell))
    }
}

fn push_json_header(out: &mut String, cells: &[String]) {
    out.push('[');
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&json_string(cell));
    }
    out.push(']');
}

/// A data row; `data_row` is its index among the data rows (header not counted).
fn push_json_row(out: &mut String, cells: &[String], data_row: usize, nulls: &NullMask) {
    out.push('[');
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&json_cell(
            cell,
            nulls.is_null(data_row, i),
            nulls.machine(data_row, i),
        ));
    }
    out.push(']');
}

/// One compact JSON envelope per result set, on a single line:
/// `{"columns":[…],"rows":[[…]],"row_count":n,"truncated":bool}`.
///
/// Cells are the pre-stringified values as returned by the backend; a SQL
/// NULL (per `nulls`) is the JSON `null`, never a string, so an empty string
/// and the text `NULL` stay what they are. `row_count` is the number of rows
/// in `rows`; `truncated` is true when rows were left out (the output byte
/// budget, or a limit that cut the result: see `more_rows`).
pub fn format_query_results_json(data: &[Vec<String>], nulls: &NullMask) -> String {
    format_query_results_json_with_limit(data, nulls, false)
}

/// [`format_query_results_json`] with `more_rows`: the engine had rows beyond
/// the automatic limit, which makes the result `truncated` too.
pub fn format_query_results_json_with_limit(
    data: &[Vec<String>],
    nulls: &NullMask,
    more_rows: bool,
) -> String {
    json_rendered(data, nulls, more_rows).text
}

fn json_rendered(data: &[Vec<String>], nulls: &NullMask, more_rows: bool) -> Rendered {
    let total_rows = data.len().saturating_sub(1);
    let mut out = String::from("{\"columns\":");
    match data.first() {
        Some(header) => push_json_header(&mut out, header),
        None => out.push_str("[]"),
    }
    out.push_str(",\"rows\":[");
    let mut emitted = 0usize;
    for (data_row, row) in data.iter().skip(1).enumerate() {
        let mut row_buf = String::new();
        push_json_row(&mut row_buf, row, data_row, nulls);
        if out.len() + row_buf.len() > MAX_FORMAT_OUTPUT_BYTES {
            break;
        }
        if emitted > 0 {
            out.push(',');
        }
        out.push_str(&row_buf);
        emitted += 1;
    }
    let truncated = emitted < total_rows || more_rows;
    // `row_count` is what `rows` holds, whatever was left out
    out.push_str(&format!(
        "],\"row_count\":{emitted},\"truncated\":{truncated}}}"
    ));
    Rendered {
        text: out,
        cut: truncated,
    }
}

/// One JSON object per data row (`{"col":"val",…}`), keys in column order.
/// Duplicate column names get `_2`, `_3`, … suffixes. When the row/byte
/// budget (or a limit) cut the stream, the final line is
/// `{"_truncated":true,"_row_count":n}` (`n` = the rows printed) so consumers
/// can detect it. A SQL
/// NULL (per `nulls`) is the JSON `null`.
pub fn format_query_results_jsonl(data: &[Vec<String>], nulls: &NullMask) -> String {
    format_query_results_jsonl_with_limit(data, nulls, false)
}

/// [`format_query_results_jsonl`] with `more_rows`: the engine had rows beyond
/// the automatic limit, which ends the stream with the truncation line too.
pub fn format_query_results_jsonl_with_limit(
    data: &[Vec<String>],
    nulls: &NullMask,
    more_rows: bool,
) -> String {
    jsonl_rendered(data, nulls, more_rows).text
}

fn jsonl_rendered(data: &[Vec<String>], nulls: &NullMask, more_rows: bool) -> Rendered {
    let Some(header) = data.first() else {
        return Rendered {
            text: String::new(),
            cut: false,
        };
    };
    let keys = dedup_column_names(header);
    let total_rows = data.len().saturating_sub(1);
    let mut lines: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    for (data_row, row) in data.iter().skip(1).enumerate() {
        let mut line = String::from("{");
        for (i, (key, cell)) in keys.iter().zip(row.iter()).enumerate() {
            if i > 0 {
                line.push(',');
            }
            line.push_str(&json_string(key));
            line.push(':');
            line.push_str(&json_cell(
                cell,
                nulls.is_null(data_row, i),
                nulls.machine(data_row, i),
            ));
        }
        line.push('}');
        bytes += line.len() + 1;
        if bytes > MAX_FORMAT_OUTPUT_BYTES {
            break;
        }
        lines.push(line);
    }
    let cut = lines.len() < total_rows || (more_rows && total_rows > 0);
    if cut {
        // the rows above, whatever was left out
        let printed = lines.len();
        lines.push(format!("{{\"_truncated\":true,\"_row_count\":{printed}}}"));
    }
    Rendered {
        text: lines.join("\n"),
        cut,
    }
}

/// Disambiguate duplicate column names using `format_suffix(name, n)` (with
/// `n` starting at 2). A generated name never collides with an existing column
/// or an earlier generated name.
pub fn disambiguate_column_names(
    columns: &[String],
    format_suffix: impl Fn(&str, usize) -> String,
) -> Vec<String> {
    let originals: std::collections::HashSet<&str> = columns.iter().map(String::as_str).collect();
    let mut used: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(columns.len());
    let mut names = Vec::with_capacity(columns.len());
    for name in columns {
        let unique = if used.contains(name.as_str()) {
            (2..)
                .map(|n| format_suffix(name, n))
                .find(|candidate| {
                    !used.contains(candidate) && !originals.contains(candidate.as_str())
                })
                .unwrap_or_else(|| name.clone())
        } else {
            name.clone()
        };
        used.insert(unique.clone());
        names.push(unique);
    }
    names
}

/// Append `value` enclosed in double quotes with embedded quotes doubled.
fn push_quoted_field(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
}

/// Append one RFC 4180 CSV field for plain text (`""` stays unquoted; CLI
/// contract).
pub fn push_csv_field(out: &mut String, value: &str) {
    if value.contains(['"', ',', '\n', '\r']) {
        push_quoted_field(out, value);
    } else {
        out.push_str(value);
    }
}

/// Append one RFC 4180 CSV cell where `None` (SQL `NULL`) is an empty unquoted
/// field and `Some("")` is `""`, keeping `NULL` and empty text distinguishable.
pub fn push_csv_cell(out: &mut String, value: Option<&str>) {
    match value {
        None => {}
        Some("") => out.push_str("\"\""),
        Some(value) => push_csv_field(out, value),
    }
}

/// Append one spreadsheet-clipboard TSV cell: `None` is empty, and values
/// containing a tab, quote, CR or LF are quoted with doubled quotes.
pub fn push_tsv_cell(out: &mut String, value: Option<&str>) {
    match value {
        None => {}
        Some(value) if value.contains(['\t', '"', '\r', '\n']) => push_quoted_field(out, value),
        Some(value) => out.push_str(value),
    }
}

/// Suffix duplicate column names (`a, b, a` → `a, b, a_2`) so JSONL objects
/// keep one key per column without colliding with existing names.
fn dedup_column_names(header: &[String]) -> Vec<String> {
    disambiguate_column_names(header, |name, n| format!("{name}_{n}"))
}

fn csv_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    push_csv_field(&mut out, value);
    out
}

/// RFC 4180 CSV with a header row. Every row is printed up to the output byte
/// budget; csv has no place for a notice, so [`render_query_results_checked`]
/// reports a cut (`Rendered::cut`) for the caller to say on standard error.
pub fn format_query_results_csv(data: &[Vec<String>]) -> String {
    format_query_results_csv_with_cells(data, &NullMask::default())
}

/// [`format_query_results_csv`] where a cell the engine decorated for display
/// (an array, a document, JSON, a vector) is its complete undecorated text
/// (`nulls.machine`). Every other cell is the display text, as always.
pub fn format_query_results_csv_with_cells(data: &[Vec<String>], nulls: &NullMask) -> String {
    csv_rendered(data, nulls, false).text
}

fn csv_rendered(data: &[Vec<String>], nulls: &NullMask, more_rows: bool) -> Rendered {
    let mut lines: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    for (i, row) in data.iter().enumerate() {
        let line = row
            .iter()
            .enumerate()
            .map(|(column, cell)| match i.checked_sub(1) {
                Some(data_row) => csv_field(nulls.machine(data_row, column).unwrap_or(cell)),
                None => csv_field(cell),
            })
            .collect::<Vec<_>>()
            .join(",");
        bytes += line.len() + 1;
        if bytes > MAX_FORMAT_OUTPUT_BYTES {
            break;
        }
        lines.push(line);
    }
    let cut = lines.len() < data.len() || (more_rows && data.len() > 1);
    Rendered {
        text: lines.join("\n"),
        cut,
    }
}

fn format_query_results_psql_internal(
    data: &[Vec<String>],
    column_info: Option<&ColumnFilteringInfo>,
) -> String {
    if data.is_empty() {
        return String::new();
    }

    let header = &data[0];

    // Safety check: ensure header is not empty to prevent column width access errors
    if header.is_empty() {
        return String::new();
    }

    let total_data_rows = data.len().saturating_sub(1);
    let display_data_rows = total_data_rows.min(MAX_FORMAT_DATA_ROWS);
    let display_row_limit = display_data_rows + 1; // include header

    // Find the maximum number of columns across displayed rows (header + data).
    // Very large result sets are already in memory by this point, but formatting
    // them all into one terminal string is still dangerous; bound display work.
    let max_cols = data
        .iter()
        .take(display_row_limit)
        .map(|row| row.len())
        .max()
        .unwrap_or(0);
    let header_cols = header.len();

    // Create an extended header if some rows have more columns than the original header
    let mut extended_header = header.clone();
    if max_cols > header_cols {
        for i in header_cols..max_cols {
            extended_header.push(format!("column_{}", i + 1));
        }
        eprintln!(
            "Info: Some rows have more columns than header. Extended header from {header_cols} to {max_cols} columns."
        );
    }

    // Validate data consistency with the extended header
    let mut inconsistent_rows = 0usize;
    for (row_idx, row) in data.iter().take(display_row_limit).enumerate() {
        if row.len() != max_cols && row.len() != header_cols {
            inconsistent_rows += 1;
            tracing::debug!(
                "Row {} has {} columns, table has {} columns. Will pad/truncate as needed.",
                row_idx,
                row.len(),
                max_cols
            );
        }
    }

    // Log the analysis instead of dumping row contents into a file in the
    // user's CWD (that leaked query data into arbitrary directories)
    if inconsistent_rows > 0 {
        eprintln!(
            "Info: {inconsistent_rows} row(s) had a different column count than the header; padded/truncated as needed."
        );
        tracing::debug!(
            "Data structure analysis:\n{}",
            analyze_format_crash(data, "data_consistency_info")
        );
    }

    // Find the maximum width needed for each column (using extended header)
    let mut col_widths = vec![0; max_cols];

    // Calculate widths for header columns (including extended ones)
    for (i, col_name) in extended_header.iter().enumerate() {
        col_widths[i] = col_name.len();
    }

    // Calculate widths for all data cells
    // Use sanitized values to get accurate display widths (newlines replaced with single char)
    for row in data.iter().take(display_row_limit) {
        for (i, cell) in row.iter().enumerate() {
            if i < col_widths.len() {
                let sanitized = sanitize_cell_for_display(cell);
                col_widths[i] = col_widths[i].max(sanitized.len());
            }
            // Note: No warning here since we're handling dynamic column counts
        }
    }

    let mut result = String::new();

    // Add header row using extended header (left-aligned in psql)
    for (i, h) in extended_header.iter().enumerate() {
        if i > 0 {
            result.push_str(" | ");
        }
        result.push_str(&safe_format_with_width(h, col_widths[i], true));
    }
    result.push('\n');

    // Add separator line
    for (i, width) in col_widths.iter().enumerate() {
        if i > 0 {
            result.push_str("-+-");
        }
        result.push_str(&"-".repeat(*width));
    }
    result.push('\n');

    // Add data rows (skip header which is data[0])
    let mut output_truncated = false;
    for row in data.iter().skip(1).take(display_data_rows) {
        if result.len() >= MAX_FORMAT_OUTPUT_BYTES {
            output_truncated = true;
            break;
        }

        for i in 0..max_cols {
            if i > 0 {
                result.push_str(" | ");
            }

            let raw_cell_value = if i < row.len() { &row[i] } else { "" };

            // Sanitize cell value to prevent newlines from breaking table format
            let cell_value = sanitize_cell_for_display(raw_cell_value);

            // Try to right-align numeric values, left-align text
            let is_numeric = !cell_value.is_empty()
                && cell_value
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.' || c == '-' || c == '+');

            if is_numeric && !cell_value.is_empty() {
                result.push_str(&safe_format_with_width(&cell_value, col_widths[i], false));
            } else {
                result.push_str(&safe_format_with_width(&cell_value, col_widths[i], true));
            }
        }
        result.push('\n');

        if result.len() >= MAX_FORMAT_OUTPUT_BYTES {
            output_truncated = true;
            break;
        }
    }

    if total_data_rows > display_data_rows {
        result.push_str(&format!(
            "⚠ dbcrust formatted output truncated: showing first {display_data_rows} of {total_data_rows} returned rows. Add LIMIT or narrow the SELECT list.\n"
        ));
    }
    if output_truncated {
        result.push_str(&format!(
            "⚠ dbcrust formatted output truncated after {MAX_FORMAT_OUTPUT_BYTES} bytes. Add LIMIT or select fewer/smaller columns.\n"
        ));
    }

    // Add row count
    let row_count = total_data_rows;
    result.push_str(&format!(
        "({} {})\n",
        row_count,
        if row_count == 1 { "row" } else { "rows" }
    ));

    // Add column indicator if columns are filtered
    if let Some(info) = column_info {
        if info.is_filtered() {
            result.push_str(&format!(
                "📊 Displaying {} of {} columns: {}\n",
                info.displayed_columns,
                info.total_columns,
                info.filtered_column_names.join(", ")
            ));
            result.push_str("💡 Use \\clrcs to clear column selections or \\resetview to reset all view settings\n");
        }
    }

    result
}

#[allow(dead_code)]
pub fn analyze_format_crash(data: &[Vec<String>], query: &str) -> String {
    let mut analysis = String::new();

    analysis.push_str("=== DBCRUST DATA STRUCTURE ANALYSIS ===\n");
    analysis.push_str(&format!("Query: {query}\n"));
    analysis.push_str(&format!(
        "Timestamp: {}\n",
        chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
    ));
    analysis.push_str("=======================================\n\n");

    if data.is_empty() {
        analysis.push_str("ISSUE: Data array is completely empty\n");
        return analysis;
    }

    let header = &data[0];
    analysis.push_str(&format!("Header row: {} columns\n", header.len()));
    analysis.push_str(&format!("Header contents: {header:?}\n\n"));

    if header.is_empty() {
        analysis.push_str("ISSUE: Header row is empty\n");
        return analysis;
    }

    analysis.push_str("Data row analysis:\n");
    for (row_idx, row) in data.iter().enumerate() {
        if row_idx == 0 {
            continue; // Skip header
        }

        if row.len() != header.len() {
            analysis.push_str(&format!(
                "ROW {}: {} columns (MISMATCH! Expected {})\n",
                row_idx,
                row.len(),
                header.len()
            ));
            analysis.push_str(&format!("  Contents: {row:?}\n"));
        } else if row_idx < 5 {
            analysis.push_str(&format!("ROW {}: {} columns (OK)\n", row_idx, row.len()));
        }
    }

    let mismatched_rows: Vec<usize> = data
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, row)| row.len() != header.len())
        .map(|(idx, _)| idx)
        .collect();

    if !mismatched_rows.is_empty() {
        analysis.push_str(&format!(
            "\nFOUND {} MISMATCHED ROWS: {:?}\n",
            mismatched_rows.len(),
            mismatched_rows
        ));
    }

    // Check for any rows with suspiciously large column counts
    let max_cols = data.iter().map(|row| row.len()).max().unwrap_or(0);
    let min_cols = data.iter().map(|row| row.len()).min().unwrap_or(0);

    analysis.push_str(&format!("Column count range: {min_cols} to {max_cols}\n"));

    if max_cols > header.len() {
        analysis.push_str("INFO: Some rows have more columns than header!\n");
        analysis.push_str(&format!(
            "SOLUTION: Extended header from {} to {} columns with auto-generated names\n",
            header.len(),
            max_cols
        ));
    }

    if min_cols < header.len() {
        analysis.push_str("INFO: Some rows have fewer columns than header!\n");
        analysis.push_str("SOLUTION: Missing columns will be displayed as empty cells\n");
    }

    analysis.push_str("\n=== DATA HANDLING STRATEGY ===\n");
    analysis.push_str("1. Extended header to accommodate all columns\n");
    analysis.push_str("2. Rows with missing columns: padded with empty cells\n");
    analysis.push_str("3. Rows with extra columns: all values displayed\n");
    analysis.push_str("4. Consistent formatting applied across all rows\n");
    analysis.push_str("5. No data loss - all values are preserved and shown\n\n");

    if max_cols != header.len() {
        analysis.push_str("RESULT: Table will display all data with consistent formatting.\n");
        analysis.push_str("Extra columns will have auto-generated names (column_N).\n");
    } else {
        analysis.push_str("RESULT: Data structure is consistent, normal formatting applied.\n");
    }

    analysis
}

pub fn format_table_details(details: &TableDetails) -> String {
    let mut result = String::new();

    // Table header
    // A schemaless engine (MongoDB) has no schema to put before the dot
    if details.schema.is_empty() {
        result.push_str(&format!("Table \"{}\"\n", details.name));
    } else {
        result.push_str(&format!("Table \"{}.{}\"\n", details.schema, details.name));
    }

    // Detect database type based on schema patterns
    let is_sqlite = details.schema == "main";
    let is_mysql = details.schema != "main"
        && details.schema != "public"
        && !details.columns.is_empty()
        && details.columns[0].collation.is_empty();

    // Search backends reuse the otherwise-SQL collation slot for field
    // capabilities supplied by their metadata APIs.
    let is_search_metadata = !details.columns.is_empty()
        && details.columns.iter().any(|c| {
            c.collation.contains("filter")
                || c.collation.contains("search")
                || c.collation.contains("select")
                || c.collation.contains("agg")
                || c.collation.contains("stored")
                || c.collation.contains("columnar")
                || c.collation.contains("indexed")
        });

    if is_sqlite {
        // SQLite-style format (3 columns: Column, Type, Modifiers)
        let mut col_widths = vec![0; 3]; // For Column, Type, Modifiers

        // Calculate column widths
        col_widths[0] = "Column".len().max(
            details
                .columns
                .iter()
                .map(|c| c.name.len())
                .max()
                .unwrap_or(0),
        );
        col_widths[1] = "Type".len().max(
            details
                .columns
                .iter()
                .map(|c| c.data_type.len())
                .max()
                .unwrap_or(0),
        );

        // Modifiers column combines nullable and default
        col_widths[2] = "Modifiers".len().max(
            details
                .columns
                .iter()
                .map(|c| {
                    let mut modifiers = Vec::new();
                    if !c.nullable {
                        modifiers.push("NOT NULL".to_string());
                    }
                    if let Some(ref default) = c.default_value {
                        if !default.is_empty() {
                            modifiers.push(format!("DEFAULT {default}"));
                        }
                    }
                    if modifiers.is_empty() {
                        1 // For the dash
                    } else {
                        modifiers.join(" ").len()
                    }
                })
                .max()
                .unwrap_or(1),
        );

        // Add padding
        for width in &mut col_widths {
            *width += 2;
        }

        // Header row
        result.push_str(&format!(
            "{:<width0$} | {:<width1$} | {:<width2$}\n",
            "Column",
            "Type",
            "Modifiers",
            width0 = col_widths[0],
            width1 = col_widths[1],
            width2 = col_widths[2]
        ));

        // Separator row
        result.push_str(&format!(
            "{}-+-{}-+-{}\n",
            "-".repeat(col_widths[0]),
            "-".repeat(col_widths[1]),
            "-".repeat(col_widths[2])
        ));

        // Data rows
        for col in &details.columns {
            let mut modifiers = Vec::new();
            if !col.nullable {
                modifiers.push("NOT NULL".to_string());
            }
            if let Some(ref default) = col.default_value {
                if !default.is_empty() {
                    modifiers.push(format!("DEFAULT {default}"));
                }
            }
            let modifiers_str = if modifiers.is_empty() {
                "-".to_string() // Use dash for empty modifiers for better visual consistency
            } else {
                modifiers.join(" ")
            };

            result.push_str(&format!(
                "{:<width0$} | {:<width1$} | {:<width2$}\n",
                col.name,
                col.data_type,
                modifiers_str,
                width0 = col_widths[0],
                width1 = col_widths[1],
                width2 = col_widths[2]
            ));
        }
    } else if is_mysql {
        // MySQL-style format (4 columns: Column, Type, Nullable, Default)
        let mut col_widths = vec![0; 4]; // For Column, Type, Nullable, Default

        // Start with header widths as minimums
        col_widths[0] = "Column".len();
        col_widths[1] = "Type".len();
        col_widths[2] = "Nullable".len();
        col_widths[3] = "Default".len();

        // Find maximum width for each column
        for col in &details.columns {
            col_widths[0] = col_widths[0].max(col.name.len());
            col_widths[1] = col_widths[1].max(col.data_type.len());
            col_widths[2] = col_widths[2].max(if col.nullable {
                "YES".len()
            } else {
                "NO".len()
            });
            col_widths[3] = col_widths[3].max(col.default_value.as_ref().map_or(4, |v| v.len())); // 4 for "NULL"
        }

        // Add some padding
        for width in &mut col_widths {
            *width += 2;
        }

        // Header row
        result.push_str(&format!(
            "{:<width0$} | {:<width1$} | {:<width2$} | {:<width3$}\n",
            "Column",
            "Type",
            "Nullable",
            "Default",
            width0 = col_widths[0],
            width1 = col_widths[1],
            width2 = col_widths[2],
            width3 = col_widths[3]
        ));

        // Separator row
        let sep_line = format!(
            "{}-+-{}-+-{}-+-{}\n",
            "-".repeat(col_widths[0]),
            "-".repeat(col_widths[1]),
            "-".repeat(col_widths[2]),
            "-".repeat(col_widths[3])
        );
        result.push_str(&sep_line);

        // Data rows
        for col in &details.columns {
            result.push_str(&format!(
                "{:<width0$} | {:<width1$} | {:<width2$} | {:<width3$}\n",
                col.name,
                col.data_type,
                if col.nullable { "YES" } else { "NO" },
                col.default_value.as_ref().unwrap_or(&"NULL".to_string()),
                width0 = col_widths[0],
                width1 = col_widths[1],
                width2 = col_widths[2],
                width3 = col_widths[3]
            ));
        }
    } else {
        // PostgreSQL-style format (5 columns with collation)
        let mut col_widths = vec![0; 5]; // For Column, Type, Collation, Nullable, Default

        // Start with header widths as minimums
        col_widths[0] = "Column".len();
        col_widths[1] = "Type".len();
        col_widths[2] = if is_search_metadata {
            "Capabilities".len()
        } else {
            "Collation".len()
        };
        col_widths[3] = "Nullable".len();
        col_widths[4] = "Default".len();

        // Find maximum width for each column
        for col in &details.columns {
            col_widths[0] = col_widths[0].max(col.name.len());

            // Calculate width for type column including enum values if present
            let type_display = format_type_with_enum_values(&col.data_type, &col.enum_values);
            col_widths[1] = col_widths[1].max(type_display.len());

            col_widths[2] = col_widths[2].max(col.collation.len());
            col_widths[3] = col_widths[3].max(if col.nullable {
                "yes".len()
            } else {
                "not null".len()
            });
            col_widths[4] = col_widths[4].max(col.default_value.as_ref().map_or(0, |v| v.len()));
        }

        // Add some padding
        for width in &mut col_widths {
            *width += 2;
        }

        // Header row
        let collation_header = if is_search_metadata {
            "Capabilities"
        } else {
            "Collation"
        };
        result.push_str(&format!(
            "{:<width0$} | {:<width1$} | {:<width2$} | {:<width3$} | {:<width4$}\n",
            "Column",
            "Type",
            collation_header,
            "Nullable",
            "Default",
            width0 = col_widths[0],
            width1 = col_widths[1],
            width2 = col_widths[2],
            width3 = col_widths[3],
            width4 = col_widths[4]
        ));

        // Separator row
        let sep_line = format!(
            "{}-+-{}-+-{}-+-{}-+-{}\n",
            "-".repeat(col_widths[0]),
            "-".repeat(col_widths[1]),
            "-".repeat(col_widths[2]),
            "-".repeat(col_widths[3]),
            "-".repeat(col_widths[4])
        );
        result.push_str(&sep_line);

        // Data rows
        for col in &details.columns {
            result.push_str(&format!(
                "{:<width0$} | {:<width1$} | {:<width2$} | {:<width3$} | {:<width4$}\n",
                col.name,
                format_type_with_enum_values(&col.data_type, &col.enum_values),
                col.collation,
                if col.nullable { "" } else { "not null" },
                col.default_value.as_ref().unwrap_or(&String::new()),
                width0 = col_widths[0],
                width1 = col_widths[1],
                width2 = col_widths[2],
                width3 = col_widths[3],
                width4 = col_widths[4]
            ));
        }
    }

    // Indexes
    if !details.indexes.is_empty() {
        result.push_str("Indexes:\n");

        for idx in &details.indexes {
            // Use the part of the definition after "USING" or the full definition if "USING" is not present.
            // This part usually contains the method and columns, e.g., "btree (column_name)".
            let def_part = idx
                .definition
                .split_once(" USING ")
                .map_or(&*idx.definition, |(_create_kw, def)| def.trim());

            let idx_type_display = if def_part
                .to_lowercase()
                .starts_with(&idx.index_type.to_lowercase())
            {
                // If def_part already starts with the index type (e.g. "btree (id)"), don't prepend idx.index_type
                String::new()
            } else {
                // Otherwise, include idx.index_type (e.g. for GIN, GIST if not in def_part directly)
                format!("{} ", idx.index_type)
            };

            let idx_desc = if idx.is_primary {
                format!(
                    "\"{}\" PRIMARY KEY, {}{}",
                    idx.name,
                    idx_type_display, // Potentially empty if type is in def_part
                    def_part
                )
            } else if idx.is_unique {
                format!(
                    "\"{}\" UNIQUE CONSTRAINT, {}{}",
                    idx.name, idx_type_display, def_part
                )
            } else {
                format!("\"{}\" {}{}", idx.name, idx_type_display, def_part)
            };

            // Add predicate (WHERE clause) if present
            let idx_line = if let Some(pred) = &idx.predicate {
                format!("    {idx_desc} WHERE {pred}")
            } else {
                format!("    {idx_desc}")
            };

            result.push_str(&format!("{idx_line}\n"));
        }
        result.push('\n'); // Add a blank line after the Indexes section if it's not empty
    }

    // Check constraints
    if !details.check_constraints.is_empty() {
        result.push_str("Check constraints:\n");
        for cc in &details.check_constraints {
            result.push_str(&format!("    \"{}\" {}\n", cc.name, cc.definition));
        }
        result.push('\n'); // Add a blank line after the Check constraints section if it's not empty
    }

    // Foreign keys
    if !details.foreign_keys.is_empty() {
        result.push_str("Foreign-key constraints:\n");

        for fk in &details.foreign_keys {
            result.push_str(&format!("    \"{}\" {}\n", fk.name, fk.definition));
        }
        result.push('\n'); // Add a blank line after the Foreign keys section if it's not empty
    }

    // Referenced by
    if !details.referenced_by.is_empty() {
        result.push_str("Referenced by:\n");

        for rf in &details.referenced_by {
            result.push_str(&format!(
                "    TABLE \"{}\".\"{}\" CONSTRAINT \"{}\" {}\n",
                rf.schema, rf.table, rf.constraint_name, rf.definition
            ));
        }
        result.push('\n'); // Add a blank line after the Referenced by section
    }

    // Nested field details (for struct/complex types like in DataFusion/Arrow)
    if !details.nested_field_details.is_empty() {
        result.push_str("Nested field details:\n");

        // Sort column names for consistent display
        let mut column_names: Vec<&String> = details.nested_field_details.keys().collect();
        column_names.sort();

        for column_name in column_names {
            if let Some(field_details) = details.nested_field_details.get(column_name) {
                result.push_str(&format!("  {column_name} (Struct):\n"));
                for detail in field_details {
                    result.push_str(&format!("{detail}\n"));
                }
                result.push('\n');
            }
        }
        result.push('\n'); // Add a blank line after the Referenced by section if it's not empty
    }

    result
}

#[cfg(test)]
mod machine_cell_tests {
    use super::*;
    use crate::database::DisplayRows;

    fn decorated() -> (Vec<Vec<String>>, NullMask) {
        let rows = DisplayRows::without_nulls(vec![
            vec!["id".to_string(), "tags".to_string(), "gone".to_string()],
            vec!["1".to_string(), "[a, b] (2)".to_string(), String::new()],
            vec!["2".to_string(), "plain".to_string(), "x".to_string()],
        ])
        .with_machine_cells([(0, 1, r#"["a","b"]"#.to_string())])
        .with_null_cells([(0, 2)]);
        (rows.rows, rows.nulls)
    }

    /// json, jsonl and csv hold the complete value of a decorated cell, a
    /// missing field is null; table and expanded keep the display text.
    #[test]
    fn json_jsonl_and_csv_get_the_machine_text() {
        let (data, nulls) = decorated();
        assert_eq!(
            format_query_results_json(&data, &nulls),
            r#"{"columns":["id","tags","gone"],"rows":[["1","[\"a\",\"b\"]",null],["2","plain","x"]],"row_count":2,"truncated":false}"#
        );
        assert_eq!(
            format_query_results_jsonl(&data, &nulls),
            "{\"id\":\"1\",\"tags\":\"[\\\"a\\\",\\\"b\\\"]\",\"gone\":null}\n{\"id\":\"2\",\"tags\":\"plain\",\"gone\":\"x\"}"
        );
        assert_eq!(
            render_query_results(&data, None, OutputFormat::Csv, false, &nulls),
            "id,tags,gone\n1,\"[\"\"a\"\",\"\"b\"\"]\",\n2,plain,x"
        );
        // the table is what it always was
        let table = render_query_results(&data, None, OutputFormat::Table, false, &nulls);
        assert!(table.contains("[a, b] (2)"), "{table}");
        assert!(!table.contains(r#"["a","b"]"#), "{table}");
    }

    /// Messages for people at the end of a result are not data in json.
    #[test]
    fn trailing_notes_are_not_rows() {
        let rows = DisplayRows::without_nulls(vec![
            vec!["a".to_string(), "b".to_string()],
            vec!["(0 rows)".to_string(), String::new()],
        ])
        .with_trailing_notes(1);
        assert_eq!(
            format_query_results_json(&rows.rows[..rows.rows.len() - 1], &rows.nulls),
            r#"{"columns":["a","b"],"rows":[],"row_count":0,"truncated":false}"#
        );
        for (format, expected) in [
            (
                OutputFormat::Json,
                r#"{"columns":["a","b"],"rows":[],"row_count":0,"truncated":false}"#,
            ),
            (OutputFormat::Csv, "a,b"),
            (OutputFormat::Jsonl, ""),
        ] {
            assert_eq!(
                render_query_results(&rows.rows, None, format, false, &rows.nulls),
                expected,
                "{format:?}"
            );
        }
        let table = render_query_results(&rows.rows, None, OutputFormat::Table, false, &rows.nulls);
        assert!(table.contains("(0 rows)"), "{table}");
    }
}

#[cfg(test)]
mod empty_result_tests {
    use super::*;

    fn columns(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// A result set with no row prints its columns where the format has a
    /// place for them; nothing else changes.
    #[rstest::rstest]
    #[case::json_known(OutputFormat::Json, &["a", "b"], true, Some(r#"{"columns":["a","b"],"rows":[],"row_count":0,"truncated":false}"#))]
    #[case::json_unknown(OutputFormat::Json, &[], true, Some(r#"{"columns":[],"rows":[],"row_count":0,"truncated":false}"#))]
    #[case::json_no_result_set(OutputFormat::Json, &[], false, None)]
    #[case::csv_known(OutputFormat::Csv, &["a", "b"], true, Some("a,b"))]
    #[case::csv_unknown(OutputFormat::Csv, &[], true, None)]
    #[case::jsonl(OutputFormat::Jsonl, &["a"], true, None)]
    #[case::table(OutputFormat::Table, &["a"], true, None)]
    #[case::expanded(OutputFormat::Expanded, &["a"], true, None)]
    fn what_an_empty_result_prints(
        #[case] format: OutputFormat,
        #[case] names: &[&str],
        #[case] returns_rows: bool,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            render_empty_result(format, &columns(names), returns_rows).as_deref(),
            expected
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_cut_oracle_table_needs_a_warning_of_its_own() {
        use crate::database::DatabaseType::{Oracle, PostgreSQL};
        for format in [OutputFormat::Table, OutputFormat::Expanded] {
            assert!(table_cut_warning(&Oracle, format, true).is_some());
            assert!(table_cut_warning(&Oracle, format, false).is_none());
            assert!(table_cut_warning(&PostgreSQL, format, true).is_none());
        }
        // these say it themselves
        for format in [OutputFormat::Csv, OutputFormat::Json, OutputFormat::Jsonl] {
            assert!(table_cut_warning(&Oracle, format, true).is_none());
        }
    }
    use crate::database::{DisplayRows, StructuredQueryResult};

    #[test]
    fn test_format_with_inconsistent_columns() {
        // Test case that reproduces the type of data inconsistency that could cause crashes
        let test_data = vec![
            // Header with 10 columns (like historical_scan_historicalscan table)
            vec![
                "id".to_string(),
                "gg_created_at".to_string(),
                "gg_updated_at".to_string(),
                "type".to_string(),
                "company_id".to_string(),
                "status".to_string(),
                "commit_search_query".to_string(),
                "scan_informations".to_string(),
                "platform_account_id".to_string(),
                "recurrent".to_string(),
            ],
            // Normal row with correct number of columns
            vec![
                "1".to_string(),
                "2023-01-01 00:00:00+00".to_string(),
                "2023-01-01 00:00:00+00".to_string(),
                "full".to_string(),
                "123".to_string(),
                "completed".to_string(),
                "{}".to_string(),
                "{}".to_string(),
                "456".to_string(),
                "true".to_string(),
            ],
            // Problematic row with fewer columns (could happen with corrupted data)
            vec![
                "2".to_string(),
                "2023-01-02 00:00:00+00".to_string(),
                "2023-01-02 00:00:00+00".to_string(),
                "partial".to_string(),
                "124".to_string(),
                // Missing columns that could cause index out of bounds
            ],
            // Row with more columns than expected
            vec![
                "3".to_string(),
                "2023-01-03 00:00:00+00".to_string(),
                "2023-01-03 00:00:00+00".to_string(),
                "full".to_string(),
                "125".to_string(),
                "completed".to_string(),
                "{}".to_string(),
                "{}".to_string(),
                "789".to_string(),
                "false".to_string(),
                "extra_column".to_string(), // Extra column that shouldn't be there
            ],
        ];

        // This should not panic, even with inconsistent data
        let result = format_query_results_psql(&test_data);

        // Verify we get some result (even if it's a fallback)
        assert!(!result.is_empty(), "Should return some formatted output");
        assert!(result.contains("id"), "Should contain header information");

        // Verify that all actual data values are present in the output
        assert!(result.contains("1"), "Should contain row 1 id");
        assert!(result.contains("2"), "Should contain row 2 id");
        assert!(result.contains("3"), "Should contain row 3 id");
        assert!(
            result.contains("2023-01-01"),
            "Should contain row 1 timestamp"
        );
        assert!(
            result.contains("2023-01-02"),
            "Should contain row 2 timestamp"
        );
        assert!(
            result.contains("2023-01-03"),
            "Should contain row 3 timestamp"
        );
        assert!(result.contains("partial"), "Should contain row 2 type");
        assert!(
            result.contains("extra_column"),
            "Should contain extra column value"
        );

        // Verify that auto-generated column name appears for the extra column
        assert!(
            result.contains("column_11"),
            "Should contain auto-generated column name"
        );

        // Verify proper table structure with separators
        assert!(result.contains(" | "), "Should contain column separators");
        assert!(
            result.contains("---"),
            "Should contain header separator line"
        );

        // Count the number of rows (should have 3 data rows plus header and separator)
        let line_count = result.lines().count();
        assert!(
            line_count >= 5,
            "Should have at least 5 lines (header, separator, 3 data rows)"
        );

        println!(
            "Enhanced test completed successfully. Output length: {}",
            result.len()
        );
        println!("Formatted output:\n{result}");
    }

    #[test]
    fn test_safe_formatting_functions() {
        // Test our safe formatting function
        assert_eq!(safe_format_with_width("test", 0, true), "test");
        assert_eq!(safe_format_with_width("test", 10, true), "test      ");
        assert_eq!(safe_format_with_width("test", 10, false), "      test");
        assert_eq!(
            safe_format_with_width("toolongtext", 5, true),
            "toolongtext"
        );
    }

    #[test]
    fn test_empty_data_handling() {
        let empty_data: Vec<Vec<String>> = Vec::new();
        let result = format_query_results_psql(&empty_data);
        assert_eq!(result, "");
    }

    #[test]
    fn test_empty_header_handling() {
        let data_with_empty_header = vec![vec![]];
        let result = format_query_results_psql(&data_with_empty_header);
        assert_eq!(result, "");
    }

    #[test]
    fn test_column_filtering_info_display() {
        use crate::model::ColumnFilteringInfo;

        let test_data = vec![
            vec!["col1".to_string(), "col2".to_string()],
            vec!["val1".to_string(), "val2".to_string()],
        ];

        // Test with column filtering info
        let column_info = ColumnFilteringInfo::new(
            5, // total columns
            2, // displayed columns
            vec!["col1".to_string(), "col2".to_string()],
        );

        let result = format_query_results_psql_with_info(&test_data, Some(&column_info));

        // Verify the column indicator is present and appears after row count
        assert!(
            result.contains("📊 Displaying 2 of 5 columns"),
            "Should contain column indicator"
        );
        assert!(result.contains("col1, col2"), "Should contain column names");
        assert!(result.contains("(1 row)"), "Should contain row count");
        assert!(
            result.contains("💡 Use \\clrcs to clear"),
            "Should contain help message"
        );

        // Verify order: row count should come before column indicator
        let row_pos = result.find("(1 row)").unwrap();
        let col_pos = result.find("📊 Displaying").unwrap();
        assert!(
            row_pos < col_pos,
            "Row count should appear before column indicator"
        );

        // Test without column filtering info
        let result_no_info = format_query_results_psql_with_info(&test_data, None);
        assert!(
            !result_no_info.contains("📊"),
            "Should not contain column indicator when no filtering"
        );
        assert!(
            result_no_info.contains("(1 row)"),
            "Should still contain row count"
        );
    }

    #[test]
    fn test_newline_handling_in_cells() {
        // Test that newlines in cell values don't break table formatting
        let test_data = vec![
            vec!["pid".to_string(), "state".to_string(), "query".to_string()],
            vec![
                "12345".to_string(),
                "active".to_string(),
                "SELECT *\nFROM users\nWHERE id = 1".to_string(), // Multi-line query
            ],
            vec![
                "12346".to_string(),
                "idle".to_string(),
                "simple query".to_string(),
            ],
        ];

        let result = format_query_results_psql(&test_data);

        // Verify the output doesn't have raw newlines breaking the table
        // Each data row should be on a single line (plus header and separator)
        let lines: Vec<&str> = result.lines().collect();

        // Should have: header, separator, 2 data rows, row count = 5 lines
        assert_eq!(
            lines.len(),
            5,
            "Should have exactly 5 lines (header + separator + 2 rows + count)"
        );

        // Verify the newline indicator is present
        assert!(
            result.contains("↵"),
            "Should contain newline indicator (↵) for embedded newlines"
        );

        // Verify the query is on a single line with indicators
        assert!(
            result.contains("SELECT *↵FROM users↵WHERE id = 1"),
            "Multi-line query should be on single line with ↵ indicators"
        );

        // Verify table structure is intact
        assert!(result.contains(" | "), "Should have column separators");
        assert!(result.contains("(2 rows)"), "Should have correct row count");
    }

    #[test]
    fn test_sanitize_cell_for_display() {
        // Test the sanitization function directly
        assert_eq!(sanitize_cell_for_display("hello"), "hello");
        assert_eq!(sanitize_cell_for_display("hello\nworld"), "hello↵world");
        assert_eq!(sanitize_cell_for_display("hello\r\nworld"), "hello↵world");
        assert_eq!(sanitize_cell_for_display("hello\rworld"), "hello↵world");
        assert_eq!(sanitize_cell_for_display("hello\tworld"), "hello→world");
        assert_eq!(
            sanitize_cell_for_display("line1\nline2\nline3"),
            "line1↵line2↵line3"
        );
        assert_eq!(
            sanitize_cell_for_display("col1\tcol2\tcol3"),
            "col1→col2→col3"
        );
    }

    #[test]
    fn test_sanitize_cell_for_display_truncates_huge_cells() {
        let huge = "x".repeat(MAX_FORMAT_CELL_CHARS + 100);
        let sanitized = sanitize_cell_for_display(&huge);

        assert!(sanitized.starts_with(&"x".repeat(MAX_FORMAT_CELL_CHARS)));
        assert!(sanitized.contains("[truncated;"));
        assert!(sanitized.len() < huge.len());
    }

    #[test]
    fn test_psql_format_limits_displayed_rows() {
        let mut data = vec![vec!["id".to_string()]];
        for i in 0..(MAX_FORMAT_DATA_ROWS + 2) {
            data.push(vec![i.to_string()]);
        }

        let result = format_query_results_psql(&data);

        assert!(result.contains("formatted output truncated"));
        assert!(result.contains(&format!("showing first {MAX_FORMAT_DATA_ROWS}")));
        assert!(result.contains(&format!("({} rows)", MAX_FORMAT_DATA_ROWS + 2)));
    }

    #[test]
    fn test_mixed_content_with_newlines() {
        // Test realistic pg_stat_activity style output
        let test_data = vec![
            vec![
                "pid".to_string(),
                "state".to_string(),
                "usename".to_string(),
                "query".to_string(),
            ],
            vec![
                "100".to_string(),
                "active".to_string(),
                "postgres".to_string(),
                "SELECT pid, state\nFROM pg_stat_activity".to_string(),
            ],
            vec![
                "101".to_string(),
                "idle".to_string(),
                "admin".to_string(),
                "SELECT 1".to_string(),
            ],
        ];

        let result = format_query_results_psql(&test_data);

        // All content should be properly aligned
        let lines: Vec<&str> = result.lines().collect();
        assert_eq!(lines.len(), 5); // header + sep + 2 rows + count

        // The multi-line query should have the newline replaced
        assert!(result.contains("SELECT pid, state↵FROM pg_stat_activity"));

        // Verify table is properly formatted
        assert!(result.contains("pid"));
        assert!(result.contains("state"));
        assert!(result.contains("active"));
        assert!(result.contains("idle"));
    }

    #[test]
    fn test_expanded_format_single_row() {
        let data = vec![
            vec!["id".to_string(), "name".to_string(), "email".to_string()],
            vec![
                "1".to_string(),
                "Alice".to_string(),
                "alice@example.com".to_string(),
            ],
        ];

        let tables = format_query_results_expanded(&data);
        assert_eq!(
            tables.len(),
            1,
            "Should produce exactly one table for one data row"
        );

        let output = tables[0].to_string();
        assert!(
            output.contains("Record 1"),
            "Should contain 'Record 1' header"
        );
        assert!(output.contains("id"), "Should contain column name 'id'");
        assert!(output.contains("name"), "Should contain column name 'name'");
        assert!(
            output.contains("email"),
            "Should contain column name 'email'"
        );
        assert!(output.contains("1"), "Should contain value '1'");
        assert!(output.contains("Alice"), "Should contain value 'Alice'");
        assert!(
            output.contains("alice@example.com"),
            "Should contain value 'alice@example.com'"
        );
    }

    #[test]
    fn test_expanded_format_multiple_rows() {
        let data = vec![
            vec!["id".to_string(), "city".to_string()],
            vec!["1".to_string(), "Paris".to_string()],
            vec!["2".to_string(), "London".to_string()],
            vec!["3".to_string(), "Tokyo".to_string()],
        ];

        let tables = format_query_results_expanded(&data);
        assert_eq!(
            tables.len(),
            3,
            "Should produce one table per data row (3 rows)"
        );

        let output_1 = tables[0].to_string();
        assert!(
            output_1.contains("Record 1"),
            "First table should be Record 1"
        );
        assert!(
            output_1.contains("Paris"),
            "First table should contain 'Paris'"
        );

        let output_2 = tables[1].to_string();
        assert!(
            output_2.contains("Record 2"),
            "Second table should be Record 2"
        );
        assert!(
            output_2.contains("London"),
            "Second table should contain 'London'"
        );

        let output_3 = tables[2].to_string();
        assert!(
            output_3.contains("Record 3"),
            "Third table should be Record 3"
        );
        assert!(
            output_3.contains("Tokyo"),
            "Third table should contain 'Tokyo'"
        );
    }

    #[test]
    fn test_expanded_format_empty_data() {
        let data: Vec<Vec<String>> = Vec::new();
        let tables = format_query_results_expanded(&data);
        assert!(
            tables.is_empty(),
            "Empty data should return empty tables vec"
        );
    }

    #[test]
    fn test_expanded_format_header_only() {
        let data = vec![vec![
            "id".to_string(),
            "name".to_string(),
            "email".to_string(),
        ]];

        let tables = format_query_results_expanded(&data);
        assert!(
            tables.is_empty(),
            "Header-only data (len < 2) should return empty tables vec"
        );
    }

    #[test]
    fn test_format_table_details_basic() {
        use crate::model::{
            CheckConstraintInfo, ColumnInfo, IndexInfo, ReferencedByInfo, TableDetails,
        };

        let details = TableDetails {
            name: "users".to_string(),
            schema: "public".to_string(),
            full_name: "public.users".to_string(),
            columns: vec![
                ColumnInfo {
                    name: "id".to_string(),
                    data_type: "integer".to_string(),
                    collation: "".to_string(),
                    nullable: false,
                    default_value: Some("nextval('users_id_seq'::regclass)".to_string()),
                    enum_values: None,
                },
                ColumnInfo {
                    name: "name".to_string(),
                    data_type: "text".to_string(),
                    collation: "default".to_string(),
                    nullable: true,
                    default_value: None,
                    enum_values: None,
                },
                ColumnInfo {
                    name: "email".to_string(),
                    data_type: "varchar(255)".to_string(),
                    collation: "default".to_string(),
                    nullable: false,
                    default_value: None,
                    enum_values: None,
                },
            ],
            indexes: vec![IndexInfo {
                name: "users_pkey".to_string(),
                index_type: "btree".to_string(),
                is_primary: true,
                is_unique: true,
                predicate: None,
                definition: "CREATE UNIQUE INDEX users_pkey ON public.users USING btree (id)"
                    .to_string(),
                constraint_def: None,
            }],
            check_constraints: vec![CheckConstraintInfo {
                name: "users_email_check".to_string(),
                definition: "CHECK (email ~~ '%@%'::text)".to_string(),
            }],
            foreign_keys: vec![],
            referenced_by: vec![ReferencedByInfo {
                schema: "public".to_string(),
                table: "orders".to_string(),
                constraint_name: "orders_user_id_fkey".to_string(),
                definition: "FOREIGN KEY (user_id) REFERENCES users(id)".to_string(),
            }],
            nested_field_details: std::collections::HashMap::new(),
        };

        let output = format_table_details(&details);

        // Verify table header
        assert!(
            output.contains("Table \"public.users\""),
            "Should contain table header with schema and name"
        );

        // Verify column names are present
        assert!(output.contains("id"), "Should contain column 'id'");
        assert!(output.contains("name"), "Should contain column 'name'");
        assert!(output.contains("email"), "Should contain column 'email'");

        // Verify data types are present
        assert!(output.contains("integer"), "Should contain type 'integer'");
        assert!(output.contains("text"), "Should contain type 'text'");
        assert!(
            output.contains("varchar(255)"),
            "Should contain type 'varchar(255)'"
        );

        // Verify index information
        assert!(
            output.contains("users_pkey"),
            "Should contain index name 'users_pkey'"
        );

        // Verify check constraint
        assert!(
            output.contains("users_email_check"),
            "Should contain check constraint name"
        );

        // Verify referenced-by information
        assert!(
            output.contains("orders_user_id_fkey"),
            "Should contain referenced-by constraint name"
        );
    }

    const NO_NULLS: NullMask = NullMask::empty();

    fn rows(data: &[&[&str]]) -> Vec<Vec<String>> {
        data.iter()
            .map(|row| row.iter().map(|cell| cell.to_string()).collect())
            .collect()
    }

    #[test]
    fn test_json_envelope_basic() {
        let data = rows(&[&["id", "name"], &["1", "Alice"], &["2", "NULL"]]);
        let out = format_query_results_json(&data, &NO_NULLS);
        assert_eq!(
            out,
            r#"{"columns":["id","name"],"rows":[["1","Alice"],["2","NULL"]],"row_count":2,"truncated":false}"#
        );
        // Must be a single line of valid JSON
        assert!(!out.contains('\n'));
        serde_json::from_str::<serde_json::Value>(&out).expect("envelope must be valid JSON");
    }

    #[test]
    fn test_json_escaping() {
        let data = rows(&[&["col"], &["he said \"hi\"\nline2\ttab\u{1}ctrl é✓"]]);
        let out = format_query_results_json(&data, &NO_NULLS);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            parsed["rows"][0][0].as_str().unwrap(),
            "he said \"hi\"\nline2\ttab\u{1}ctrl é✓"
        );
        assert!(
            !out.contains('\n'),
            "escaped newline must not break the line"
        );
    }

    #[test]
    fn test_json_empty_and_header_only() {
        let empty: Vec<Vec<String>> = vec![];
        assert_eq!(
            format_query_results_json(&empty, &NO_NULLS),
            r#"{"columns":[],"rows":[],"row_count":0,"truncated":false}"#
        );
        let header_only = rows(&[&["a", "b"]]);
        assert_eq!(
            format_query_results_json(&header_only, &NO_NULLS),
            r#"{"columns":["a","b"],"rows":[],"row_count":0,"truncated":false}"#
        );
    }

    fn many_rows(count: usize) -> Vec<Vec<String>> {
        let mut data = vec![vec!["n".to_string()]];
        for i in 0..count {
            data.push(vec![i.to_string()]);
        }
        data
    }

    /// The 10,000-row display cap belongs to the table renderers: json, jsonl
    /// and csv print every row and say so (`row_count` is the rows printed).
    #[test]
    fn test_machine_formats_print_every_row_past_the_table_cap() {
        let count = MAX_FORMAT_DATA_ROWS + 2_000;
        let data = many_rows(count);

        let json = format_query_results_json(&data, &NO_NULLS);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["rows"].as_array().unwrap().len(), count);
        assert_eq!(parsed["row_count"], count);
        assert_eq!(parsed["truncated"], false);

        let jsonl = format_query_results_jsonl(&data, &NO_NULLS);
        assert_eq!(jsonl.lines().count(), count);
        assert!(!jsonl.contains("_truncated"));

        let csv =
            render_query_results_checked(&data, None, OutputFormat::Csv, false, &NO_NULLS, false);
        assert_eq!(csv.text.lines().count(), count + 1);
        assert!(!csv.cut);

        // the table is still bounded, and says it was cut
        let table =
            render_query_results_checked(&data, None, OutputFormat::Table, false, &NO_NULLS, false);
        assert!(table.cut);
        assert!(table.text.contains("formatted output truncated"));
    }

    /// What the output budget leaves out is never counted as printed.
    #[test]
    fn test_row_count_is_the_rows_printed_when_the_byte_budget_cuts() {
        let big = "x".repeat(MAX_FORMAT_OUTPUT_BYTES / 3);
        let data = vec![
            vec!["c".to_string()],
            vec![big.clone()],
            vec![big.clone()],
            vec![big.clone()],
            vec![big],
        ];
        let json =
            render_query_results_checked(&data, None, OutputFormat::Json, false, &NO_NULLS, false);
        let parsed: serde_json::Value = serde_json::from_str(&json.text).unwrap();
        let printed = parsed["rows"].as_array().unwrap().len();
        assert!(printed < 4, "the budget cuts");
        assert_eq!(parsed["row_count"], printed);
        assert_eq!(parsed["truncated"], true);
        assert!(json.cut);

        let jsonl =
            render_query_results_checked(&data, None, OutputFormat::Jsonl, false, &NO_NULLS, false);
        let lines: Vec<&str> = jsonl.text.lines().collect();
        let last: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
        assert_eq!(last["_truncated"], true);
        assert_eq!(last["_row_count"], lines.len() - 1);
        assert!(jsonl.cut);

        let csv =
            render_query_results_checked(&data, None, OutputFormat::Csv, false, &NO_NULLS, false);
        assert!(csv.cut);
    }

    /// A result the engine or the automatic limit cut is `cut` in every
    /// format, with `row_count` still the rows printed.
    #[test]
    fn test_a_limit_that_cut_the_result_is_reported_in_every_machine_format() {
        let data = many_rows(3);
        let json =
            render_query_results_checked(&data, None, OutputFormat::Json, false, &NO_NULLS, true);
        let parsed: serde_json::Value = serde_json::from_str(&json.text).unwrap();
        assert_eq!(parsed["row_count"], 3);
        assert_eq!(parsed["truncated"], true);
        assert!(json.cut);
        let csv =
            render_query_results_checked(&data, None, OutputFormat::Csv, false, &NO_NULLS, true);
        assert!(csv.cut);
        let whole =
            render_query_results_checked(&data, None, OutputFormat::Csv, false, &NO_NULLS, false);
        assert!(!whole.cut);
    }

    #[test]
    fn test_json_byte_budget_sets_truncated() {
        let huge = "a".repeat(MAX_FORMAT_OUTPUT_BYTES + 1024);
        let data = vec![vec!["c".to_string()], vec![huge]];
        let out = format_query_results_json(&data, &NO_NULLS);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["rows"].as_array().unwrap().len(), 0);
        assert_eq!(parsed["truncated"], true);
    }

    #[test]
    fn test_jsonl_basic_and_duplicate_columns() {
        let data = rows(&[&["id", "v", "v"], &["1", "x", "y"], &["2", "a", "b"]]);
        let out = format_query_results_jsonl(&data, &NO_NULLS);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], r#"{"id":"1","v":"x","v_2":"y"}"#);
        assert_eq!(lines[1], r#"{"id":"2","v":"a","v_2":"b"}"#);
    }

    #[test]
    fn test_jsonl_ragged_rows_and_empty() {
        // Shorter row → fewer keys; longer row → extra cells dropped
        let data = rows(&[&["a", "b"], &["1"], &["1", "2", "3"]]);
        let out = format_query_results_jsonl(&data, &NO_NULLS);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], r#"{"a":"1"}"#);
        assert_eq!(lines[1], r#"{"a":"1","b":"2"}"#);

        let empty: Vec<Vec<String>> = vec![];
        assert_eq!(format_query_results_jsonl(&empty, &NO_NULLS), "");
        assert_eq!(format_query_results_jsonl(&rows(&[&["a"]]), &NO_NULLS), "");
    }

    #[test]
    fn test_jsonl_truncation_sentinel() {
        // a limit cut the result: the last line says so, with the rows printed
        let data = many_rows(5);
        let out = format_query_results_jsonl_with_limit(&data, &NO_NULLS, true);
        let last = out.lines().last().unwrap();
        assert_eq!(last, "{\"_truncated\":true,\"_row_count\":5}");
        assert_eq!(out.lines().count(), 6);
    }

    #[rstest::rstest]
    #[case("plain", "plain")]
    #[case("with,comma", "\"with,comma\"")]
    #[case("with\"quote", "\"with\"\"quote\"")]
    #[case("with\nnewline", "\"with\nnewline\"")]
    #[case("with\r\ncrlf", "\"with\r\ncrlf\"")]
    #[case("", "")]
    fn test_csv_field_quoting(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(csv_field(input), expected);
    }

    #[test]
    fn test_csv_output() {
        let data = rows(&[&["id", "note"], &["1", "a,b"], &["2", "NULL"]]);
        assert_eq!(
            format_query_results_csv(&data),
            "id,note\n1,\"a,b\"\n2,NULL"
        );
        let empty: Vec<Vec<String>> = vec![];
        assert_eq!(format_query_results_csv(&empty), "");
        assert_eq!(format_query_results_csv(&rows(&[&["a", "b"]])), "a,b");
    }

    #[test]
    fn test_render_query_results_dispatch() {
        let data = rows(&[&["id"], &["1"]]);
        assert_eq!(
            render_query_results(&data, None, OutputFormat::Json, false, &NO_NULLS),
            format_query_results_json(&data, &NO_NULLS)
        );
        assert_eq!(
            render_query_results(&data, None, OutputFormat::Csv, false, &NO_NULLS),
            format_query_results_csv(&data)
        );
        assert_eq!(
            render_query_results(&data, None, OutputFormat::Jsonl, false, &NO_NULLS),
            format_query_results_jsonl(&data, &NO_NULLS)
        );
        assert_eq!(
            render_query_results(&data, None, OutputFormat::Table, false, &NO_NULLS),
            format_query_results_psql_with_info(&data, None)
        );
        // Expanded as a format and expanded-as-toggle render identically
        assert_eq!(
            render_query_results(&data, None, OutputFormat::Expanded, false, &NO_NULLS),
            render_query_results(&data, None, OutputFormat::Table, true, &NO_NULLS)
        );
        // The expanded toggle also wins when a structured format is not requested
        assert!(
            render_query_results(&data, None, OutputFormat::Table, true, &NO_NULLS)
                .contains("Record 1")
        );
    }

    /// A result whose cells are `Some(text)` or `None` (SQL NULL), as a driver
    /// hands it over, with `null_text` standing for NULL in the display rows.
    fn display(columns: &[&str], cells: &[&[Option<&str>]], null_text: &str) -> DisplayRows {
        StructuredQueryResult {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: cells
                .iter()
                .map(|row| row.iter().map(|c| c.map(str::to_string)).collect())
                .collect(),
        }
        .into_display(null_text)
    }

    /// `more_rows` (the engine had rows past the automatic limit) is what
    /// `truncated` means for json and jsonl; the other formats ignore it.
    #[test]
    fn more_rows_past_the_limit_is_truncated_in_json_and_jsonl() {
        let data = rows(&[&["a"], &["1"], &["2"]]);
        assert_eq!(
            render_query_results_with_limit(
                &data,
                None,
                OutputFormat::Json,
                false,
                &NO_NULLS,
                true
            ),
            r#"{"columns":["a"],"rows":[["1"],["2"]],"row_count":2,"truncated":true}"#
        );
        assert_eq!(
            render_query_results_with_limit(
                &data,
                None,
                OutputFormat::Json,
                false,
                &NO_NULLS,
                false
            ),
            r#"{"columns":["a"],"rows":[["1"],["2"]],"row_count":2,"truncated":false}"#
        );
        assert_eq!(
            render_query_results_with_limit(
                &data,
                None,
                OutputFormat::Jsonl,
                false,
                &NO_NULLS,
                true
            ),
            "{\"a\":\"1\"}\n{\"a\":\"2\"}\n{\"_truncated\":true,\"_row_count\":2}"
        );
        for format in [
            OutputFormat::Table,
            OutputFormat::Csv,
            OutputFormat::Expanded,
        ] {
            assert_eq!(
                render_query_results_with_limit(&data, None, format, false, &NO_NULLS, true),
                render_query_results(&data, None, format, false, &NO_NULLS),
                "{format:?}"
            );
        }
    }

    #[test]
    fn json_writes_null_for_sql_null_and_strings_for_look_alikes() {
        // One row, five cells: a real NULL, the text NULL, the text \N, an
        // empty string and a normal value
        let result = display(
            &["a", "b", "c", "d", "e"],
            &[&[None, Some("NULL"), Some("\\N"), Some(""), Some("x")]],
            "NULL",
        );
        let out = format_query_results_json(&result.rows, &result.nulls);
        assert_eq!(
            out,
            r#"{"columns":["a","b","c","d","e"],"rows":[[null,"NULL","\\N","","x"]],"row_count":1,"truncated":false}"#
        );
        serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
    }

    #[test]
    fn jsonl_writes_null_for_sql_null_and_strings_for_look_alikes() {
        let result = display(
            &["a", "b", "c", "d"],
            &[
                &[None, Some("NULL"), Some(""), Some("\\N")],
                &[Some("1"), None, None, None],
            ],
            "",
        );
        let out = format_query_results_jsonl(&result.rows, &result.nulls);
        assert_eq!(
            out,
            "{\"a\":null,\"b\":\"NULL\",\"c\":\"\",\"d\":\"\\\\N\"}\n{\"a\":\"1\",\"b\":null,\"c\":null,\"d\":null}"
        );
    }

    #[rstest::rstest]
    #[case::empty_text("")]
    #[case::null_text("NULL")]
    #[case::clickhouse_text("\\N")]
    fn null_text_of_the_engine_never_decides_json(#[case] null_text: &str) {
        // The same cells with whichever text the engine shows for NULL: the
        // JSON is identical, so it cannot depend on that text
        let cells: &[&[Option<&str>]] = &[&[None, Some("NULL"), Some(""), Some("\\N")]];
        let result = display(&["a", "b", "c", "d"], cells, null_text);
        let out = format_query_results_json(&result.rows, &result.nulls);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            parsed["rows"][0],
            serde_json::json!([null, "NULL", "", "\\N"])
        );
    }

    #[test]
    fn null_mask_follows_rows_past_the_first_word_and_ragged_rows() {
        // 130 rows x 3 columns crosses several 64-bit words; NULL on the
        // diagonal-ish cells only
        let cells: Vec<Vec<Option<String>>> = (0..130)
            .map(|r| {
                (0..3)
                    .map(|c| {
                        if (r + c) % 7 == 0 {
                            None
                        } else {
                            Some(format!("{r}:{c}"))
                        }
                    })
                    .collect()
            })
            .collect();
        let mask = NullMask::from_cells(&cells, 3);
        for (r, row) in cells.iter().enumerate() {
            for (c, cell) in row.iter().enumerate() {
                assert_eq!(mask.is_null(r, c), cell.is_none(), "cell {r},{c}");
            }
        }
        // Outside the result nothing is NULL, and a result without NULL is empty
        assert!(!mask.is_null(500, 0) && !mask.is_null(0, 9));
        assert!(NullMask::from_cells(&[vec![Some("a".to_string())]], 1).is_empty());
        assert!(!mask.is_empty());
    }

    /// Table, expanded and CSV output are what they were before NULLs were
    /// carried: the NULL cell shows the engine's own text, whatever the mask.
    #[rstest::rstest]
    #[case::sql_engines("")]
    #[case::most_engines("NULL")]
    #[case::clickhouse("\\N")]
    fn table_expanded_and_csv_ignore_the_null_mask(#[case] null_text: &str) {
        let result = display(
            &["id", "note"],
            &[
                &[Some("1"), None],
                &[Some("2"), Some("NULL")],
                &[Some("3"), Some("")],
            ],
            null_text,
        );
        let plain = result.rows.clone();
        for format in [
            OutputFormat::Table,
            OutputFormat::Expanded,
            OutputFormat::Csv,
        ] {
            for expanded in [false, true] {
                assert_eq!(
                    render_query_results(&plain, None, format, expanded, &result.nulls),
                    render_query_results(&plain, None, format, expanded, &NO_NULLS),
                    "{format:?} expanded={expanded}"
                );
            }
        }
        assert_eq!(
            format_query_results_csv(&plain),
            format!("id,note\n1,{null_text}\n2,NULL\n3,"),
        );
    }

    /// The exact bytes of the table, expanded and CSV renderings, pinned.
    #[test]
    fn table_expanded_and_csv_bytes_are_pinned() {
        let result = display(
            &["id", "note"],
            &[&[Some("1"), None], &[Some("2"), Some("NULL")]],
            "",
        );
        let data = &result.rows;
        assert_eq!(
            render_query_results(data, None, OutputFormat::Table, false, &result.nulls),
            "id | note\n---+-----\n 1 |     \n 2 | NULL\n(2 rows)\n"
        );
        assert_eq!(
            render_query_results(data, None, OutputFormat::Csv, false, &result.nulls),
            "id,note\n1,\n2,NULL"
        );
        let expanded =
            render_query_results(data, None, OutputFormat::Expanded, false, &result.nulls);
        assert!(expanded.contains("Record 1") && expanded.contains("Record 2"));
    }

    #[test]
    fn shared_csv_tsv_and_column_disambiguation_primitives() {
        // CSV cell distinguishes NULL from empty string; plain CSV field keeps CLI contract.
        let mut null_cell = String::new();
        push_csv_cell(&mut null_cell, None);
        assert_eq!(null_cell, "");

        let mut empty_cell = String::new();
        push_csv_cell(&mut empty_cell, Some(""));
        assert_eq!(empty_cell, "\"\"");

        let mut plain_empty = String::new();
        push_csv_field(&mut plain_empty, "");
        assert_eq!(plain_empty, "");

        let mut quoted = String::new();
        push_csv_cell(&mut quoted, Some("a,\"b\"\nc"));
        assert_eq!(quoted, "\"a,\"\"b\"\"\nc\"");

        let mut tsv_comma = String::new();
        push_tsv_cell(&mut tsv_comma, Some("a,b"));
        assert_eq!(tsv_comma, "a,b");

        let mut tsv_tab = String::new();
        push_tsv_cell(&mut tsv_tab, Some("a\t\"b\""));
        assert_eq!(tsv_tab, "\"a\t\"\"b\"\"\"");

        // Column disambiguation avoids colliding with existing columns in both styles.
        let cols: Vec<String> = ["a", "a_2", "a", "a"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(dedup_column_names(&cols), vec!["a", "a_2", "a_3", "a_4"]);
        let gui_cols: Vec<String> = ["id", "id (2)", "id"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            disambiguate_column_names(&gui_cols, |name, n| format!("{name} ({n})")),
            vec!["id", "id (2)", "id (3)"]
        );
    }
}
