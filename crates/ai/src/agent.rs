//! Agentic investigation loop for the `???` command.
//!
//! A tool-using agent: the model calls read-only tools (`list_tables`,
//! `describe_table`, `run_sql`, `explain`), observes the results, and iterates
//! until it produces a structured analysis. The loop core ([`run_agent`]) is
//! backend-agnostic and reused by both the interactive REPL (`handle_ai_agentic`
//! in `cli_core`) and the Python entry point (`run_ai_investigation` in `lib`).
//!
//! Safety: every query is gated by [`crate::streaming::is_select_query`] plus
//! a [`side_effect_guard`], so the agent runs only read-only statements — no
//! INSERT/UPDATE/DELETE/DDL, `SELECT … INTO` / file writes, mutating `PRAGMA`,
//! sequence bumps, or share/advisory locks. This is best-effort SQL inspection,
//! NOT a hard sandbox (a SELECT can still call a user-defined side-effecting
//! function); for hard enforcement run it under a read-only database role or
//! against a replica.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use genai::chat::{ChatMessage, ChatRequest, Tool, ToolCall, ToolResponse};
use serde_json::json;

use crate::config::AiConfig;
use crate::{AgentStep, AiError, AiSession, MessageRole, run_agent_step};

/// Result of one tool invocation. `content` is fed back to the model; `summary`
/// is a short human-readable line for the progress display.
pub struct ToolOutcome {
    pub content: String,
    pub summary: String,
}

/// Executes the agent's tool calls. Kept as a trait so the loop core stays
/// independent of how the database is owned/locked. `?Send` because the DB-backed
/// implementation holds a `std::sync::MutexGuard` across the query await (the loop
/// is awaited directly, never spawned across threads).
#[async_trait(?Send)]
pub trait AgentToolExecutor {
    async fn execute(&self, call: &ToolCall) -> ToolOutcome;
}

/// Sink for the agent's progress narration (dim tool lines and interim text).
pub trait ProgressSink {
    fn note(&self, line: &str);
}

/// Discards progress — the default for programmatic callers (e.g. the Python
/// `ask_ai` API) so tool traces don't leak into stdout / server logs.
pub struct NoOpProgress;

impl ProgressSink for NoOpProgress {
    fn note(&self, _line: &str) {}
}

/// Prints dim progress to stdout — used by the REPL.
pub struct StdoutProgress;

impl ProgressSink for StdoutProgress {
    fn note(&self, line: &str) {
        println!("\x1b[2m{line}\x1b[0m");
    }
}

/// Appends each progress line (plain, no ANSI) to a file. Lets a Python caller
/// (e.g. the Django dashboard) tail the agent's progress while it runs in a
/// background thread — the GIL is released, so the file is the side channel.
pub struct FileProgress {
    path: std::path::PathBuf,
}

impl FileProgress {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl ProgressSink for FileProgress {
    fn note(&self, line: &str) {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// The read-only tools exposed to the model. Schemas are plain JSON Schema; no
/// provider-specific configuration.
pub fn agent_tools() -> Vec<Tool> {
    vec![
        Tool::new("list_tables")
            .with_description("List tables and views in the database.")
            .with_schema(json!({
                "type": "object",
                "properties": {
                    "schema": {
                        "type": "string",
                        "description": "Optional schema name; omit for the default search path."
                    }
                }
            })),
        Tool::new("describe_table")
            .with_description(
                "Show columns, indexes, primary/foreign keys and referencing tables for one table.",
            )
            .with_schema(json!({
                "type": "object",
                "properties": {
                    "table": {
                        "type": "string",
                        "description": "Table or view name; may be schema-qualified as schema.table."
                    },
                    "schema": {
                        "type": "string",
                        "description": "Optional schema name; omit for the default / search-path schema."
                    }
                },
                "required": ["table"]
            })),
        Tool::new("run_sql")
            .with_description(
                "Run ONE read-only SQL statement (SELECT/WITH/SHOW/EXPLAIN) and return the rows. \
                 Writes (INSERT/UPDATE/DELETE/DDL) are rejected.",
            )
            .with_schema(json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "A single read-only SQL statement." }
                },
                "required": ["query"]
            })),
        Tool::new("explain")
            .with_description(
                "Return the query plan for a read-only statement. Set analyze=true to actually run \
                 it (read-only only) for real timings; otherwise it only plans.",
            )
            .with_schema(json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "A single read-only SQL statement to plan." },
                    "analyze": { "type": "boolean", "description": "If true, use EXPLAIN ANALYZE (executes the query)." }
                },
                "required": ["query"]
            })),
    ]
}

/// Run the agentic investigation loop. Returns the final analysis text.
///
/// Tool rounds are non-streaming (the structured response is needed to read tool
/// calls). When the iteration budget is exhausted, a final pass is issued with the
/// tools removed so the model is forced to answer in prose — the caller always
/// gets a conclusion, never a silent dead-end.
pub async fn run_agent(
    ai_config: &AiConfig,
    system_prompt: &str,
    messages: &[(MessageRole, String)],
    max_iters: usize,
    executor: &dyn AgentToolExecutor,
    progress: &dyn ProgressSink,
    interrupt: &Arc<AtomicBool>,
) -> Result<String, AiError> {
    let max_iters = max_iters.max(1);
    // The caller threads any prior-investigation history here (the current
    // question is the last user message); the REPL keeps a dedicated agentic
    // history separate from the `??` text-to-SQL history.
    let initial: Vec<ChatMessage> = messages
        .iter()
        .map(|(role, content)| match role {
            MessageRole::System => ChatMessage::system(content.clone()),
            MessageRole::User => ChatMessage::user(content.clone()),
            MessageRole::Assistant => ChatMessage::assistant(content.clone()),
        })
        .collect();
    let mut req = ChatRequest::new(initial)
        .with_system(system_prompt)
        .with_tools(agent_tools());

    for _ in 0..max_iters {
        if interrupt.load(Ordering::Relaxed) {
            return Err(AiError::Cancelled);
        }

        let step = race_step(ai_config, &req, interrupt).await?;

        if step.tool_calls.is_empty() {
            // No tool calls → this is the final answer.
            let answer = step.text.unwrap_or_default();
            if answer.trim().is_empty() {
                return Err(AiError::RequestFailed(
                    "AI returned no analysis".to_string(),
                ));
            }
            return Ok(answer);
        }

        // The model may narrate before/with its tool calls — surface it dimly.
        if let Some(text) = step.text.as_ref().filter(|t| !t.trim().is_empty()) {
            progress.note(text);
        }

        // Re-append the ORIGINAL tool calls (preserves Gemini thought signatures),
        // except that unusable arguments are replayed as `{}` (see `answer_tool_calls`).
        let (replay, responses) =
            answer_tool_calls(&step.tool_calls, executor, progress, interrupt).await?;
        req = req.append_message(replay);
        for response in responses {
            req = req.append_message(response);
        }
    }

    // Budget exhausted — force a prose answer by re-issuing without tools.
    progress.note("⏳ reached the investigation limit — summarizing findings…");
    let mut forced = req.clone();
    forced.tools = None;
    let step = race_step(ai_config, &forced, interrupt).await?;
    Ok(step
        .text
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| {
            "The investigation reached its iteration limit without a definitive conclusion."
                .to_string()
        }))
}

/// Whether a call's arguments can be handed to a tool. Providers deliver an
/// object, or null for a call without parameters; a call cut off by `max_tokens`
/// (or otherwise unparseable) comes back as the raw string instead.
fn arguments_usable(call: &ToolCall) -> bool {
    call.fn_arguments.is_object() || call.fn_arguments.is_null()
}

/// The tool answer for a call whose arguments are not usable. It tells the model
/// what went wrong so it can retry; the call is never executed.
fn unusable_arguments_outcome(call: &ToolCall) -> ToolOutcome {
    ToolOutcome {
        content: format!(
            "ERROR: the arguments of this `{}` call were cut off or are not valid JSON, so it \
             was not run. Retry with a shorter call (a smaller query, fewer parameters).",
            call.fn_name
        ),
        summary: "⚠ arguments were cut off or invalid; the call was not run".to_string(),
    }
}

/// Answer one round of tool calls. Returns the calls to replay to the model and
/// one `ToolResponse` per call, in order.
///
/// A call whose arguments are not an object (or null) is never executed. It is
/// replayed with `{}` as arguments, because providers reject a non-object `input`
/// (Anthropic answers 400) and the model's next request would fail otherwise, and
/// its response is a tool error asking for a shorter call. Call ids and thought
/// signatures are preserved; complete calls in the same batch run as usual.
async fn answer_tool_calls(
    calls: &[ToolCall],
    executor: &dyn AgentToolExecutor,
    progress: &dyn ProgressSink,
    interrupt: &Arc<AtomicBool>,
) -> Result<(Vec<ToolCall>, Vec<ToolResponse>), AiError> {
    let mut replay = Vec::with_capacity(calls.len());
    let mut responses = Vec::with_capacity(calls.len());
    for call in calls {
        if interrupt.load(Ordering::Relaxed) {
            return Err(AiError::Cancelled);
        }
        progress.note(&format!("🔧 {}", tool_call_label(call)));
        let outcome = if arguments_usable(call) {
            replay.push(call.clone());
            executor.execute(call).await
        } else {
            let mut sanitized = call.clone();
            sanitized.fn_arguments = json!({});
            replay.push(sanitized);
            unusable_arguments_outcome(call)
        };
        progress.note(&format!("   {}", outcome.summary));
        responses.push(ToolResponse::new(call.call_id.clone(), outcome.content));
    }
    Ok((replay, responses))
}

/// One agent round-trip, raced against Ctrl-C. Dropping the genai future on
/// cancellation aborts the underlying request (mirrors `handle_ai_text_to_sql`).
async fn race_step(
    ai_config: &AiConfig,
    req: &ChatRequest,
    interrupt: &Arc<AtomicBool>,
) -> Result<AgentStep, AiError> {
    let fut = run_agent_step(ai_config, req);
    tokio::pin!(fut);
    loop {
        tokio::select! {
            res = &mut fut => return res,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if interrupt.load(Ordering::Relaxed) {
                    return Err(AiError::Cancelled);
                }
            }
        }
    }
}

/// Collapse whitespace and cap to one short line for the progress display.
fn one_line(s: &str) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(100).collect();
    if truncated.len() < collapsed.len() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn tool_call_label(call: &ToolCall) -> String {
    let arg = |k: &str| {
        call.fn_arguments
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
    };
    match call.fn_name.as_str() {
        "list_tables" => {
            let schema = arg("schema");
            if schema.is_empty() {
                "list_tables".to_string()
            } else {
                format!("list_tables: {schema}")
            }
        }
        "describe_table" => format!("describe_table: {}", arg("table")),
        "run_sql" => format!("run_sql: {}", one_line(arg("query"))),
        "explain" => format!("explain: {}", one_line(arg("query"))),
        other => other.to_string(),
    }
}

// ==================== Serialization helpers ====================

/// Render a table/view name list compactly, capped.
pub fn serialize_table_list(names: &[String]) -> String {
    const CAP: usize = 200;
    let mut out = format!("{} tables/views:\n", names.len());
    for name in names.iter().take(CAP) {
        out.push_str(name);
        out.push('\n');
    }
    if names.len() > CAP {
        out.push_str(&format!("… ({} more)\n", names.len() - CAP));
    }
    out
}

/// Render query result rows (row 0 = header) as compact pipe-delimited text,
/// capped to `max_rows` data rows, wide cells truncated, total payload bounded.
pub fn serialize_rows(rows: &[Vec<String>], max_rows: usize) -> String {
    if rows.is_empty() {
        return "(no rows)".to_string();
    }
    const MAX_CELL: usize = 120;
    const MAX_TOTAL: usize = 8000;
    let max_rows = max_rows.max(1);

    let truncate_cell = |s: &str| -> String {
        let t: String = s.chars().take(MAX_CELL).collect();
        if t.len() < s.len() {
            format!("{t}…")
        } else {
            t
        }
    };

    let total_data_rows = rows.len().saturating_sub(1);
    let header = &rows[0];
    let mut out = format!("rows={} cols={}\n", total_data_rows, header.len());
    out.push_str(
        &header
            .iter()
            .map(|c| truncate_cell(c))
            .collect::<Vec<_>>()
            .join(" | "),
    );
    out.push('\n');

    for row in rows.iter().skip(1).take(max_rows) {
        out.push_str(
            &row.iter()
                .map(|c| truncate_cell(c))
                .collect::<Vec<_>>()
                .join(" | "),
        );
        out.push('\n');
        if out.len() > MAX_TOTAL {
            out.push_str("… (truncated)\n");
            return out;
        }
    }

    let shown = total_data_rows.min(max_rows);
    if total_data_rows > shown {
        // The fetch is itself capped (see `cap_query`), so the true total is
        // unknown — report the limit rather than a misleading exact count.
        out.push_str(&format!("… (output limited to {max_rows} rows)\n"));
    }
    out
}

/// Bound how many rows a data query can materialize. `agentic_max_rows_per_tool`
/// only caps what's SENT to the model; without this a `SELECT` over a huge table
/// (or one the model gave a giant LIMIT) would still load every row into memory
/// first. SELECT/WITH are wrapped in a capped subquery (one extra row so
/// truncation is detectable); SHOW/EXPLAIN results are already bounded and aren't
/// subquery-able, so they pass through unchanged.
fn cap_query(sql: &str, max_rows: usize) -> String {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    let upper = trimmed.to_uppercase();
    if upper.starts_with("SELECT") || upper.starts_with("WITH") {
        // Newline before `)` so a trailing line comment in the inner query can't
        // comment out the wrapper's closing paren.
        format!(
            "SELECT * FROM (\n{trimmed}\n) AS _dbcrust_agent LIMIT {}",
            max_rows.saturating_add(1)
        )
    } else {
        trimmed.to_string()
    }
}

fn err_outcome(msg: &str) -> ToolOutcome {
    ToolOutcome {
        content: format!("ERROR: {msg}"),
        summary: format!("⚠ {msg}"),
    }
}

fn rejected_outcome(detail: &str) -> ToolOutcome {
    ToolOutcome {
        content: format!(
            "REJECTED: only read-only queries are allowed in agentic mode. {detail} Rephrase it \
             as a plain SELECT / EXPLAIN / SHOW."
        ),
        summary: "⛔ rejected (read-only only)".to_string(),
    }
}

// The secondary side-effect guard lives in dbcrust_core::safety (shared with the
// CLI --read-only path); see safety::side_effect_guard.
use dbcrust_core::database::DatabaseType;
use dbcrust_core::safety::side_effect_guard;

// ==================== Database-backed tool executor ====================

/// Tool executor backed by a shared [`AiSession`] (the REPL/Python `Database`). Locks the mutex only for the
/// duration of each DB call; the agent's LLM round-trips happen outside, with no
/// lock held. Reused by the REPL and the Python entry point.
pub struct DbToolExecutor {
    db: Arc<std::sync::Mutex<dyn AiSession + Send>>,
    interrupt: Arc<AtomicBool>,
    max_rows: usize,
}

impl DbToolExecutor {
    pub fn new(
        db: Arc<std::sync::Mutex<dyn AiSession + Send>>,
        interrupt: Arc<AtomicBool>,
        max_rows: usize,
    ) -> Self {
        Self {
            db,
            interrupt,
            max_rows: max_rows.max(1),
        }
    }

    /// The agent's pre-flight check of one statement: `Some(rejection)` when it
    /// may modify data or has side effects. InfluxDB is not SQL (Flux programs
    /// start with `from(`), and neither are S3 or DynamoDB commands: each is
    /// judged by its own guard alone.
    fn guard_statement(&self, sql: &str) -> Option<ToolOutcome> {
        let db_type = self.db.lock().unwrap().get_database_type();
        if matches!(
            db_type,
            DatabaseType::InfluxDB
                | DatabaseType::S3
                | DatabaseType::DynamoDB
                | DatabaseType::CloudWatchLogs
        ) {
            return dbcrust_core::safety::check_read_only(sql, &db_type)
                .err()
                .map(|violation| rejected_outcome(&format!("{}.", violation.reason)));
        }
        if !crate::streaming::is_select_query(sql) {
            return Some(rejected_outcome(
                "It appears to modify data or is multi-statement.",
            ));
        }
        // DuckDB reads files, URLs and the environment from plain SELECTs
        // (`read_csv('/etc/passwd')`): its own default-deny check as well
        if db_type == DatabaseType::DuckDB {
            if let Err(violation) = dbcrust_core::safety::check_read_only(sql, &db_type) {
                return Some(rejected_outcome(&format!("{}.", violation.reason)));
            }
        }
        side_effect_guard(sql)
            .map(|reason| rejected_outcome(&format!("It {reason}, which has side effects.")))
    }

    /// Run a read-only query, neutralizing the user's `\x` explain-mode so the
    /// agent gets ACTUAL ROWS rather than a silently-rewritten EXPLAIN plan
    /// (`Database::execute_query_with_interrupt_and_info` rewrites to EXPLAIN when
    /// `explain_mode` is on). The query is wrapped in a hard row cap first (see
    /// [`cap_query`]) so a huge result can't be materialized into memory.
    #[allow(clippy::await_holding_lock)]
    async fn run_readonly(&self, sql: &str) -> ToolOutcome {
        let db_type = self.db.lock().unwrap().get_database_type();
        let capped_sql = if matches!(
            db_type,
            DatabaseType::SqlServer
                | DatabaseType::InfluxDB
                | DatabaseType::S3
                | DatabaseType::DynamoDB
                | DatabaseType::CloudWatchLogs
        ) {
            // T-SQL: the shared textual guard cannot see `SELECT 1 EXEC …` (no
            // `;` needed), so SQL Server gets its lexer-based check, and no
            // `LIMIT` wrapper (T-SQL has none; the driver caps the rows it reads).
            // InfluxDB speaks InfluxQL, Flux or v3 SQL: its own lexer-based
            // check, and no wrapper either (a Flux program cannot be wrapped).
            // S3, DynamoDB and CloudWatch Logs input is read-only by construction
            // and bounded by the driver (a PartiQL SELECT or an Insights query
            // cannot be wrapped in a LIMIT either)
            if let Err(violation) = dbcrust_core::safety::check_read_only(sql, &db_type) {
                return rejected_outcome(&format!("{}.", violation.reason));
            }
            sql.trim().trim_end_matches(';').trim().to_string()
        } else {
            if db_type == DatabaseType::DuckDB {
                if let Err(violation) = dbcrust_core::safety::check_read_only(sql, &db_type) {
                    return rejected_outcome(&format!("{}.", violation.reason));
                }
            }
            cap_query(sql, self.max_rows)
        };
        let result = {
            let mut db = self.db.lock().unwrap();
            let was_explain = db.is_explain_mode();
            if was_explain {
                db.toggle_explain_mode();
            }
            // No-column-selection variant: the agent must never raise an
            // interactive `inquire` prompt on a wide result (hangs a background
            // thread; wrong mid-investigation in the REPL).
            let r = db
                .execute_query_with_interrupt_no_column_selection(&capped_sql, &self.interrupt)
                .await;
            if was_explain {
                db.toggle_explain_mode();
            }
            r
        };
        match result {
            Ok(rows) => {
                let data_rows = rows.len().saturating_sub(1);
                let cols = rows.first().map(|r| r.len()).unwrap_or(0);
                // cap_query fetches one extra row past the cap so truncation is
                // detectable; show a `+` when the result was capped.
                let capped = data_rows > self.max_rows;
                let shown = data_rows.min(self.max_rows);
                let plus = if capped { "+" } else { "" };
                ToolOutcome {
                    content: serialize_rows(&rows, self.max_rows),
                    summary: format!("📊 {shown}{plus} rows × {cols} cols"),
                }
            }
            Err(e) => err_outcome(&format!("query failed: {e}")),
        }
    }
}

#[async_trait(?Send)]
impl AgentToolExecutor for DbToolExecutor {
    #[allow(clippy::await_holding_lock)]
    async fn execute(&self, call: &ToolCall) -> ToolOutcome {
        let arg_str = |k: &str| {
            call.fn_arguments
                .get(k)
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        };

        match call.fn_name.as_str() {
            "list_tables" => {
                let schema = arg_str("schema");
                let result = {
                    let mut db = self.db.lock().unwrap();
                    db.get_tables_and_views(schema.as_deref()).await
                };
                match result {
                    Ok(names) => ToolOutcome {
                        summary: format!("📋 {} tables", names.len()),
                        content: serialize_table_list(&names),
                    },
                    Err(e) => err_outcome(&format!("list_tables failed: {e}")),
                }
            }
            "describe_table" => {
                let Some(raw_table) = arg_str("table") else {
                    return err_outcome("describe_table requires a 'table' argument");
                };
                // Resolve the schema: an explicit `schema` arg wins; otherwise
                // accept a dotted `schema.table` form so non-public tables
                // (e.g. analytics.orders) describe correctly instead of silently
                // falling back to public.
                let (schema, table) = match arg_str("schema") {
                    Some(s) => (Some(s), raw_table),
                    None => match raw_table.split_once('.') {
                        Some((s, t)) => (Some(s.to_string()), t.to_string()),
                        None => (None, raw_table),
                    },
                };
                let label = match &schema {
                    Some(s) => format!("{s}.{table}"),
                    None => table.clone(),
                };
                let (db_type, details) = {
                    let mut db = self.db.lock().unwrap();
                    let dt = db.get_database_type();
                    (
                        dt,
                        db.get_table_details_in_schema(&table, schema.as_deref())
                            .await,
                    )
                };
                match details {
                    Ok(d) => ToolOutcome {
                        summary: format!("🗂  {label}: {} cols", d.columns.len()),
                        content: crate::schema_context::format_table_ddl(&d, &db_type),
                    },
                    Err(e) => err_outcome(&format!("describe_table({label}) failed: {e}")),
                }
            }
            "run_sql" => {
                let Some(raw) = arg_str("query") else {
                    return err_outcome("run_sql requires a 'query' argument");
                };
                let sql = crate::streaming::extract_sql(&raw);
                if let Some(rejected) = self.guard_statement(&sql) {
                    return rejected;
                }
                self.run_readonly(&sql).await
            }
            "explain" => {
                let Some(raw) = arg_str("query") else {
                    return err_outcome("explain requires a 'query' argument");
                };
                let inner = crate::streaming::extract_sql(&raw);
                if let Some(rejected) = self.guard_statement(&inner) {
                    return rejected;
                }
                let analyze = call
                    .fn_arguments
                    .get("analyze")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let prefix = if analyze {
                    "EXPLAIN ANALYZE "
                } else {
                    "EXPLAIN "
                };
                self.run_readonly(&format!("{prefix}{inner}")).await
            }
            other => err_outcome(&format!("unknown tool: {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_serialize_rows_caps_rows() {
        let mut rows = vec![vec!["id".to_string(), "name".to_string()]];
        for i in 0..100 {
            rows.push(vec![i.to_string(), format!("name{i}")]);
        }
        let out = serialize_rows(&rows, 10);
        assert!(out.contains("rows=100 cols=2"));
        assert!(out.contains("output limited to 10 rows"));
        // header + count line + 10 data rows + trailing limit line
        assert!(out.lines().count() <= 14);
    }

    #[test]
    fn test_serialize_rows_empty() {
        assert_eq!(serialize_rows(&[], 10), "(no rows)");
    }

    #[test]
    fn test_serialize_table_list_caps() {
        let names: Vec<String> = (0..250).map(|i| format!("t{i}")).collect();
        let out = serialize_table_list(&names);
        assert!(out.starts_with("250 tables/views:"));
        assert!(out.contains("… (50 more)"));
    }

    #[test]
    fn test_agent_tools_shape() {
        let tools = agent_tools();
        assert_eq!(tools.len(), 4);
    }

    #[test]
    fn test_cap_query_wraps_data_queries_only() {
        let wrapped = cap_query("SELECT * FROM big", 50);
        assert!(wrapped.starts_with("SELECT * FROM ("));
        assert!(wrapped.ends_with("LIMIT 51"));
        // WITH is wrapped too (one extra row past the cap).
        assert!(cap_query("WITH x AS (SELECT 1) SELECT * FROM x", 10).contains("LIMIT 11"));
        // SHOW / EXPLAIN are not subquery-able — passed through unchanged.
        assert_eq!(cap_query("SHOW TABLES", 50), "SHOW TABLES");
        assert!(cap_query("EXPLAIN SELECT 1", 50).starts_with("EXPLAIN"));
        // A trailing semicolon is stripped before wrapping (no `;` inside the subquery).
        assert!(!cap_query("SELECT 1;", 5).contains(";\n)"));
    }
}

#[cfg(test)]
mod truncated_call_tests {
    use super::*;
    use std::sync::Mutex;

    use genai::adapter::AdapterKind;
    use genai::chat::ChatMessage;
    use genai::resolver::{AuthData, Endpoint};
    use rstest::rstest;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Records the calls it is asked to run and answers each with its name.
    #[derive(Default)]
    struct Recorder {
        executed: Mutex<Vec<ToolCall>>,
    }

    #[async_trait(?Send)]
    impl AgentToolExecutor for Recorder {
        async fn execute(&self, call: &ToolCall) -> ToolOutcome {
            self.executed.lock().unwrap().push(call.clone());
            ToolOutcome {
                content: format!("ran {}", call.fn_name),
                summary: "ok".to_string(),
            }
        }
    }

    fn call(id: &str, name: &str, args: Value) -> ToolCall {
        ToolCall {
            call_id: id.to_string(),
            fn_name: name.to_string(),
            fn_arguments: args,
            thought_signatures: None,
        }
    }

    fn quiet() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    async fn answer(calls: &[ToolCall], rec: &Recorder) -> (Vec<ToolCall>, Vec<ToolResponse>) {
        answer_tool_calls(calls, rec, &NoOpProgress, &quiet())
            .await
            .unwrap()
    }

    #[rstest]
    #[case::cut_off_string(json!("{\"query\": \"SELECT * FROM us"))]
    #[case::empty_string(json!(""))]
    #[case::string_that_parses(json!("{\"query\": \"SELECT 1\"}"))]
    #[case::array(json!(["SELECT 1"]))]
    #[case::number(json!(7))]
    #[case::boolean(json!(true))]
    #[tokio::test]
    async fn unusable_arguments_are_never_executed(#[case] args: Value) {
        let rec = Recorder::default();
        let sig = vec!["sig".to_string()];
        let mut truncated = call("toolu_1", "run_sql", args);
        truncated.thought_signatures = Some(sig.clone());

        let (replay, responses) = answer(&[truncated], &rec).await;

        assert!(rec.executed.lock().unwrap().is_empty(), "must not execute");
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].fn_arguments, json!({}));
        assert_eq!(replay[0].call_id, "toolu_1");
        assert_eq!(replay[0].fn_name, "run_sql");
        assert_eq!(replay[0].thought_signatures, Some(sig));
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].call_id, "toolu_1");
        assert!(responses[0].content.starts_with("ERROR:"));
        assert!(responses[0].content.contains("cut off"));
        assert!(responses[0].content.contains("Retry with a shorter call"));
    }

    #[rstest]
    #[case::object(json!({"query": "SELECT 1"}))]
    #[case::empty_object(json!({}))]
    #[case::null(Value::Null)]
    #[tokio::test]
    async fn usable_arguments_run_as_before(#[case] args: Value) {
        let rec = Recorder::default();
        let ok = call("c1", "run_sql", args.clone());

        let (replay, responses) = answer(std::slice::from_ref(&ok), &rec).await;

        let executed = rec.executed.lock().unwrap();
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0].fn_arguments, args);
        // The replayed call is the original, byte for byte (null stays null).
        assert_eq!(replay[0].fn_arguments, args);
        assert_eq!(responses[0].content, "ran run_sql");
    }

    #[tokio::test]
    async fn mixed_batch_runs_complete_calls_and_keeps_order() {
        let rec = Recorder::default();
        let calls = [
            call("a", "list_tables", json!({})),
            call("b", "run_sql", json!("{\"query\": \"SELECT ")),
            call("c", "describe_table", json!({"table": "users"})),
            call("d", "list_tables", Value::Null),
        ];

        let (replay, responses) = answer(&calls, &rec).await;

        let ran: Vec<String> = rec
            .executed
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.call_id.clone())
            .collect();
        assert_eq!(ran, ["a", "c", "d"]);
        let replay_ids: Vec<_> = replay.iter().map(|c| c.call_id.as_str()).collect();
        assert_eq!(replay_ids, ["a", "b", "c", "d"]);
        let response_ids: Vec<_> = responses.iter().map(|r| r.call_id.as_str()).collect();
        assert_eq!(response_ids, ["a", "b", "c", "d"]);
        assert_eq!(replay[1].fn_arguments, json!({}));
        assert_eq!(replay[0].fn_arguments, json!({}));
        assert_eq!(replay[2].fn_arguments, json!({"table": "users"}));
        assert!(responses[1].content.starts_with("ERROR:"));
        assert_eq!(responses[0].content, "ran list_tables");
    }

    #[tokio::test]
    async fn interrupt_stops_before_the_next_call() {
        let rec = Recorder::default();
        let flag = Arc::new(AtomicBool::new(true));
        let res = answer_tool_calls(
            &[call("a", "list_tables", json!({}))],
            &rec,
            &NoOpProgress,
            &flag,
        )
        .await;
        assert!(matches!(res, Err(AiError::Cancelled)));
        assert!(rec.executed.lock().unwrap().is_empty());
    }

    /// One-shot loopback HTTP server: reads a single request, answers `200 {}`
    /// and returns the request body.
    async fn capture_request_body(
        listener: tokio::net::TcpListener,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let (mut sock, _) = listener.accept().await?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let (head_end, content_len) = loop {
            let n = sock.read(&mut chunk).await?;
            if n == 0 {
                return Err("closed before headers".into());
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                break (pos + 4, len);
            }
        };
        while buf.len() < head_end + content_len {
            let n = sock.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = serde_json::from_slice(&buf[head_end..head_end + content_len])?;
        sock.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await?;
        Ok(body)
    }

    /// Send `req` to `model` through genai against a loopback server (fixture key,
    /// a client that ignores proxies) and return the JSON body genai put on the
    /// wire. The server's reply is not a valid completion; only the request counts.
    async fn wire_body(model: &str, expected: AdapterKind, req: ChatRequest) -> Value {
        dbcrust_core::tls::install_default_crypto_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(capture_request_body(listener));

        let http = reqwest_genai::Client::builder()
            .no_proxy()
            .build()
            .expect("loopback client");
        let client = genai::Client::builder()
            .with_reqwest(http)
            .with_service_target_resolver_fn(move |mut target: genai::ServiceTarget| {
                assert_eq!(target.model.adapter_kind, expected);
                target.endpoint = Endpoint::from_owned(endpoint.clone());
                target.auth = AuthData::from_single("fixture-key-not-real");
                Ok(target)
            })
            .build()
            .expect("genai client");
        let _ = client.exec_chat(model, req, None).await;
        server.await.unwrap().expect("captured request body")
    }

    /// Everything `run_agent` would append after a truncated round, as a request.
    async fn replayed_request(args: Value) -> ChatRequest {
        let rec = Recorder::default();
        let mut truncated = call("call_1", "run_sql", args);
        truncated.thought_signatures = Some(vec!["sig".into()]);
        let calls = [truncated, call("call_2", "list_tables", json!({}))];
        let (replay, responses) = answer(&calls, &rec).await;
        let mut req = ChatRequest::new(vec![ChatMessage::user("why is it slow?")])
            .with_system("sys")
            .with_tools(agent_tools())
            .append_message(replay);
        for r in responses {
            req = req.append_message(r);
        }
        req
    }

    const CUT: &str = "{\"query\": \"SELECT * FROM us";

    #[tokio::test]
    async fn anthropic_replay_has_an_object_input() {
        let body = wire_body(
            "claude-sonnet-4-5",
            AdapterKind::Anthropic,
            replayed_request(json!(CUT)).await,
        )
        .await;
        let uses: Vec<&Value> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter(|p| p["type"] == "tool_use")
            .collect();
        assert_eq!(uses.len(), 2, "{body}");
        for u in &uses {
            assert!(u["input"].is_object(), "input must be an object: {u}");
        }
        assert_eq!(uses[0]["id"], "call_1");
        assert_eq!(uses[0]["input"], json!({}));
        assert!(!body.to_string().contains("SELECT * FROM us"));
        // The error answer is replayed against the same id.
        let results: Vec<&Value> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter(|p| p["type"] == "tool_result")
            .collect();
        assert_eq!(results[0]["tool_use_id"], "call_1");
        assert!(results[0].to_string().contains("cut off"));
    }

    #[tokio::test]
    async fn openai_chat_replay_has_empty_object_arguments() {
        let body = wire_body(
            "gpt-4o",
            AdapterKind::OpenAI,
            replayed_request(json!(CUT)).await,
        )
        .await;
        let calls: Vec<&Value> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten())
            .collect();
        assert_eq!(calls.len(), 2, "{body}");
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(calls[0]["function"]["arguments"], "{}");
        assert!(!body.to_string().contains("SELECT * FROM us"));
    }

    #[tokio::test]
    async fn openai_responses_replay_has_empty_object_arguments() {
        let body = wire_body(
            "gpt-5.1",
            AdapterKind::OpenAIResp,
            replayed_request(json!(CUT)).await,
        )
        .await;
        let calls: Vec<&Value> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "function_call")
            .collect();
        assert_eq!(calls.len(), 2, "{body}");
        assert_eq!(calls[0]["call_id"], "call_1");
        assert_eq!(calls[0]["arguments"], "{}");
        assert!(!body.to_string().contains("SELECT * FROM us"));
    }

    #[tokio::test]
    async fn gemini_replay_has_object_args() {
        let body = wire_body(
            "gemini-2.5-flash",
            AdapterKind::Gemini,
            replayed_request(json!(CUT)).await,
        )
        .await;
        let calls: Vec<&Value> = body["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|c| c["parts"].as_array().into_iter().flatten())
            .filter_map(|p| p.get("functionCall"))
            .collect();
        assert_eq!(calls.len(), 2, "{body}");
        assert_eq!(calls[0]["args"], json!({}));
        assert!(!body.to_string().contains("SELECT * FROM us"));
    }

    /// Without the fix the Anthropic body carries the raw string, which the API
    /// rejects. This pins the premise the sanitising rests on (genai 0.7.6).
    #[tokio::test]
    async fn premise_genai_replays_string_input_unchanged() {
        let req = ChatRequest::new(vec![ChatMessage::user("q")]).append_message(vec![call(
            "call_1",
            "run_sql",
            json!(CUT),
        )]);
        let body = wire_body("claude-sonnet-4-5", AdapterKind::Anthropic, req).await;
        let input = &body["messages"][1]["content"][0]["input"];
        assert!(input.is_string(), "genai now sanitises itself? {body}");
    }
}
