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
use genai::chat::{ChatMessage, ChatRequest, StopReason, Tool, ToolCall, ToolResponse};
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
        let (replay, responses) = answer_tool_calls(
            &step.tool_calls,
            step.stop_reason.as_ref(),
            executor,
            progress,
            interrupt,
        )
        .await?;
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

/// The arguments to run and replay `call` with, or `None` when they are unusable.
///
/// genai hands over a parsed JSON value when the arguments parse, and the raw
/// string when they do not: a call cut off by `max_tokens`, but also, from its
/// OpenAI Chat and Responses streamers, a complete call without parameters
/// (`Value::String("")`). A call cut off before its first argument byte looks the
/// same, so a blank string is only trusted when the round did not end on a token
/// limit (`cut_by_token_limit`).
///
/// So an object or null is usable as it is; a blank string counts as `{}` when
/// the round was not cut and the advertised tool has no required argument
/// (derived from `tools`, so an unknown tool is not covered); anything else is
/// unusable.
fn usable_arguments(
    call: &ToolCall,
    tools: &[Tool],
    cut_by_token_limit: bool,
) -> Option<serde_json::Value> {
    match &call.fn_arguments {
        args if args.is_object() || args.is_null() => Some(args.clone()),
        serde_json::Value::String(s) if s.trim().is_empty() && !cut_by_token_limit => tools
            .iter()
            .find(|t| t.name.as_str() == call.fn_name)
            .is_some_and(|t| {
                let required = t.schema.as_ref().and_then(|s| s.get("required"));
                required.is_none_or(|r| r.as_array().is_some_and(Vec::is_empty))
            })
            .then(|| json!({})),
        _ => None,
    }
}

/// The tool answer for a call whose arguments are not usable. It tells the model
/// what went wrong so it can retry; the call is never executed.
fn unusable_arguments_outcome(call: &ToolCall) -> ToolOutcome {
    ToolOutcome {
        content: format!(
            "ERROR: the arguments of this `{}` call were empty, cut off or are not valid JSON, \
             so it was not run. Supply every required argument. If they were cut off: Retry with \
             a shorter call (a smaller query, fewer parameters).",
            call.fn_name
        ),
        summary: "⚠ arguments were cut off or invalid; not run (if this repeats, raise [ai] \
                  max_tokens)"
            .to_string(),
    }
}

/// Answer one round of tool calls. Returns the calls to replay to the model and
/// one `ToolResponse` per call, in order.
///
/// A call whose arguments are not [usable](usable_arguments) is never executed.
/// It is replayed with `{}` as arguments, because providers reject a non-object
/// `input` (Anthropic answers 400) and the model's next request would fail
/// otherwise, and its response is a tool error asking for a shorter call. A
/// blank string for a tool without required arguments runs, and is replayed, as
/// `{}`, unless `stop_reason` says the round hit a token limit. Call ids and
/// thought signatures are preserved; complete calls in the same batch run as
/// usual.
async fn answer_tool_calls(
    calls: &[ToolCall],
    stop_reason: Option<&StopReason>,
    executor: &dyn AgentToolExecutor,
    progress: &dyn ProgressSink,
    interrupt: &Arc<AtomicBool>,
) -> Result<(Vec<ToolCall>, Vec<ToolResponse>), AiError> {
    let tools = agent_tools();
    let cut_by_token_limit = stop_reason.is_some_and(StopReason::is_max_tokens);
    let mut replay = Vec::with_capacity(calls.len());
    let mut responses = Vec::with_capacity(calls.len());
    for call in calls {
        if interrupt.load(Ordering::Relaxed) {
            return Err(AiError::Cancelled);
        }
        progress.note(&format!("🔧 {}", tool_call_label(call)));
        let mut replayed = call.clone();
        let outcome = match usable_arguments(call, &tools, cut_by_token_limit) {
            Some(args) => {
                replayed.fn_arguments = args;
                executor.execute(&replayed).await
            }
            None => {
                replayed.fn_arguments = json!({});
                unusable_arguments_outcome(call)
            }
        };
        replay.push(replayed);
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
                | DatabaseType::Oracle
                | DatabaseType::InfluxDB
                | DatabaseType::S3
                | DatabaseType::DynamoDB
                | DatabaseType::CloudWatchLogs
        ) {
            // T-SQL: the shared textual guard cannot see `SELECT 1 EXEC …` (no
            // `;` needed), so SQL Server gets its lexer-based check, and no
            // `LIMIT` wrapper (T-SQL has none; the driver caps the rows it reads).
            // Oracle has no `LIMIT` either, and its own lexer-based check.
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
    use genai::resolver::{AuthData, Endpoint};
    use rstest::rstest;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const LIMIT: Duration = Duration::from_secs(10);
    const CUT: &str = "{\"query\": \"SELECT * FROM us";

    /// Records the calls it runs; `raise` is set while it runs one.
    #[derive(Default)]
    struct Recorder {
        executed: Mutex<Vec<ToolCall>>,
        raise: Option<Arc<AtomicBool>>,
    }

    impl Recorder {
        fn ids(&self) -> Vec<String> {
            let executed = self.executed.lock().unwrap();
            executed.iter().map(|c| c.call_id.clone()).collect()
        }
    }

    #[async_trait(?Send)]
    impl AgentToolExecutor for Recorder {
        async fn execute(&self, call: &ToolCall) -> ToolOutcome {
            self.executed.lock().unwrap().push(call.clone());
            if let Some(flag) = &self.raise {
                flag.store(true, Ordering::Relaxed);
            }
            let content = format!("ran {}", call.fn_name);
            ToolOutcome {
                content,
                summary: "ok".to_string(),
            }
        }
    }

    fn call(id: &str, name: &str, args: Value) -> ToolCall {
        let fn_name = name.to_string();
        ToolCall {
            call_id: id.to_string(),
            fn_name,
            fn_arguments: args,
            thought_signatures: None,
        }
    }

    async fn answer(calls: &[ToolCall], rec: &Recorder) -> (Vec<ToolCall>, Vec<ToolResponse>) {
        answer_after(None, calls, rec).await
    }

    /// `answer` for a round that ended with `stop`.
    async fn answer_after(
        stop: Option<&StopReason>,
        calls: &[ToolCall],
        rec: &Recorder,
    ) -> (Vec<ToolCall>, Vec<ToolResponse>) {
        let quiet = Arc::new(AtomicBool::new(false));
        answer_tool_calls(calls, stop, rec, &NoOpProgress, &quiet)
            .await
            .unwrap()
    }

    #[rstest]
    #[case::cut_off("run_sql", json!(CUT))]
    #[case::string_that_parses("run_sql", json!("{\"query\": \"SELECT 1\"}"))]
    #[case::blank_run_sql("run_sql", json!(""))]
    #[case::blank_describe_table("describe_table", json!("  "))]
    #[case::blank_explain("explain", json!(""))]
    #[case::blank_unknown_tool("mystery", json!(""))]
    #[case::array("list_tables", json!(["x"]))]
    #[tokio::test]
    async fn unusable_arguments_are_never_executed(#[case] name: &str, #[case] args: Value) {
        let rec = Recorder::default();
        let mut bad = call("toolu_1", name, args);
        bad.thought_signatures = Some(vec!["sig".to_string()]);

        let (replay, responses) = answer(&[bad], &rec).await;

        assert!(rec.ids().is_empty(), "must not execute");
        assert_eq!(replay[0].fn_arguments, json!({}));
        assert_eq!(
            (&replay[0].call_id, &replay[0].fn_name),
            (&"toolu_1".to_string(), &name.to_string())
        );
        assert_eq!(replay[0].thought_signatures, Some(vec!["sig".to_string()]));
        assert_eq!(responses[0].call_id, "toolu_1");
        assert!(responses[0].content.starts_with("ERROR:"));
        assert!(responses[0].content.contains("Retry with a shorter call"));
    }

    #[rstest]
    #[case::object("run_sql", json!({"query": "SELECT 1"}), json!({"query": "SELECT 1"}))]
    #[case::empty_object("run_sql", json!({}), json!({}))]
    #[case::null("list_tables", Value::Null, Value::Null)]
    #[case::empty_string("list_tables", json!(""), json!({}))]
    #[case::blank_string("list_tables", json!("  "), json!({}))]
    #[tokio::test]
    async fn usable_arguments_run_and_replay(
        #[case] name: &str,
        #[case] args: Value,
        #[case] expected: Value,
    ) {
        let rec = Recorder::default();
        let (replay, responses) = answer(&[call("c1", name, args)], &rec).await;

        assert_eq!(rec.executed.lock().unwrap()[0].fn_arguments, expected);
        assert_eq!(replay[0].fn_arguments, expected);
        assert_eq!(responses[0].content, format!("ran {name}"));
    }

    /// The same blank arguments, judged by why the round ended (each provider's
    /// own string): a token limit may have cut the call off before its first
    /// argument byte. The complete sibling runs either way.
    #[rstest]
    #[case::anthropic_max_tokens("max_tokens", false)]
    #[case::anthropic_context_window("model_context_window_exceeded", false)]
    #[case::openai_chat_length("length", false)]
    #[case::openai_responses_max_output("max_output_tokens", false)]
    #[case::openai_responses_incomplete("incomplete", false)]
    #[case::gemini_max_tokens("MAX_TOKENS", false)]
    #[case::anthropic_tool_use("tool_use", true)]
    #[case::openai_tool_calls("tool_calls", true)]
    #[case::completed("completed", true)]
    #[tokio::test]
    async fn blank_arguments_depend_on_why_the_round_ended(#[case] stop: &str, #[case] runs: bool) {
        let stop = StopReason::from(stop.to_string());
        let calls = [
            call("complete", "run_sql", json!({"query": "SELECT 1"})),
            call("blank", "list_tables", json!("")),
        ];
        let rec = Recorder::default();

        let (replay, responses) = answer_after(Some(&stop), &calls, &rec).await;

        let expected: &[&str] = if runs {
            &["complete", "blank"]
        } else {
            &["complete"]
        };
        assert_eq!(rec.ids(), expected);
        assert_eq!(replay[1].fn_arguments, json!({}));
        assert_eq!(responses[1].content.starts_with("ERROR:"), !runs);
    }

    /// Ctrl-C before the first call, and Ctrl-C arriving while call 1 of 2 runs.
    #[rstest]
    #[case::before_the_first_call(true, 0)]
    #[case::during_the_first_call(false, 1)]
    #[tokio::test]
    async fn interrupt_stops_before_the_next_call(#[case] preset: bool, #[case] runs: usize) {
        let flag = Arc::new(AtomicBool::new(preset));
        let rec = Recorder {
            raise: Some(flag.clone()),
            ..Default::default()
        };
        let calls = [
            call("a", "list_tables", json!({})),
            call("b", "list_tables", json!({})),
        ];

        let res = answer_tool_calls(&calls, None, &rec, &NoOpProgress, &flag).await;

        assert!(matches!(res, Err(AiError::Cancelled)));
        assert_eq!(rec.ids().len(), runs);
    }

    // -- loopback wire tests: genai against a local server, fixture key only --

    /// Serves one canned reply per connection, in order, and returns the JSON body
    /// of every request. Short reads are reassembled; a request cut short is an
    /// error, not a panic.
    async fn serve(l: tokio::net::TcpListener, replies: Vec<String>) -> Result<Vec<Value>, String> {
        let (mut bodies, e) = (Vec::new(), |e: std::io::Error| e.to_string());
        for reply in replies {
            let (mut sock, _) = l.accept().await.map_err(e)?;
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
            let body = loop {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                    let len = head.lines().find_map(|l| l.strip_prefix("content-length:"));
                    let len = len.and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                    if buf.len() >= pos + 4 + len {
                        break buf[pos + 4..pos + 4 + len].to_vec();
                    }
                }
                match sock.read(&mut chunk).await.map_err(e)? {
                    0 => return Err("connection closed before the request was complete".into()),
                    n => buf.extend_from_slice(&chunk[..n]),
                }
            };
            bodies.push(serde_json::from_slice(&body).map_err(|e| e.to_string())?);
            sock.write_all(reply.as_bytes()).await.map_err(e)?;
            let _ = sock.shutdown().await;
        }
        Ok(bodies)
    }

    async fn loopback() -> (tokio::net::TcpListener, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        (listener, url)
    }

    /// Send `req` to `model` through genai (fixture key, a client that ignores
    /// proxies) and return the JSON body genai put on the wire. The whole
    /// exchange is bounded; when no body arrives the client's error is reported.
    async fn wire_body(model: &str, expected: AdapterKind, req: ChatRequest) -> Value {
        dbcrust_core::tls::install_default_crypto_provider();
        let (listener, endpoint) = loopback().await;
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        let server = tokio::spawn(serve(listener, vec![ok.to_string()]));
        let client = genai::Client::builder()
            .with_reqwest(reqwest_genai::Client::builder().no_proxy().build().unwrap())
            .with_service_target_resolver_fn(move |mut target: genai::ServiceTarget| {
                assert_eq!(target.model.adapter_kind, expected);
                target.endpoint = Endpoint::from_owned(endpoint.clone());
                target.auth = AuthData::from_single("fixture-key-not-real");
                Ok(target)
            })
            .build()
            .unwrap();
        // The reply is not a valid completion; only the request counts.
        let sent = tokio::time::timeout(LIMIT, client.exec_chat(model, req, None)).await;
        // The server has answered by now unless genai failed before connecting.
        match tokio::time::timeout(Duration::from_secs(2), server).await {
            Ok(Ok(Ok(mut bodies))) => bodies.remove(0),
            other => panic!("no request body ({other:?}); client said: {sent:?}"),
        }
    }

    /// What `run_agent` appends after a round of a truncated and a complete call.
    async fn replayed_request() -> ChatRequest {
        let mut cut = call("call_1", "run_sql", json!(CUT));
        cut.thought_signatures = Some(vec!["sig".into()]);
        let calls = [cut, call("call_2", "list_tables", json!({}))];
        let (replay, responses) = answer(&calls, &Recorder::default()).await;
        let mut req = ChatRequest::new(vec![ChatMessage::user("why is it slow?")])
            .with_system("sys")
            .with_tools(agent_tools())
            .append_message(replay);
        for r in responses {
            req = req.append_message(r);
        }
        req
    }

    fn anthropic_check(body: &Value) {
        let blocks: Vec<&Value> = (body["messages"].as_array().unwrap().iter())
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .collect();
        let uses: Vec<_> = blocks.iter().filter(|p| p["type"] == "tool_use").collect();
        assert!(uses.iter().all(|u| u["input"].is_object()), "{body}");
        assert_eq!(
            (&uses[0]["id"], &uses[0]["input"]),
            (&json!("call_1"), &json!({}))
        );
        let result = blocks.iter().find(|p| p["type"] == "tool_result").unwrap();
        assert_eq!(result["tool_use_id"], "call_1");
        assert!(result.to_string().contains("cut off"), "{body}");
    }

    fn openai_chat_check(body: &Value) {
        let calls: Vec<&Value> = (body["messages"].as_array().unwrap().iter())
            .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten())
            .collect();
        assert_eq!(calls.len(), 2, "{body}");
        assert_eq!(
            (&calls[0]["id"], &calls[0]["function"]["arguments"]),
            (&json!("call_1"), &json!("{}"))
        );
    }

    fn openai_responses_check(body: &Value) {
        let items = body["input"].as_array().unwrap();
        let reasoning = items
            .iter()
            .position(|i| i["type"] == "reasoning" && i["encrypted_content"] == "sig");
        let first_call = items.iter().position(|i| i["type"] == "function_call");
        assert!(reasoning.is_some() && reasoning < first_call, "{body}");
        let first = &items[first_call.unwrap()];
        assert_eq!(
            (&first["call_id"], &first["arguments"]),
            (&json!("call_1"), &json!("{}"))
        );
    }

    fn gemini_check(body: &Value) {
        let calls: Vec<&Value> = (body["contents"].as_array().unwrap().iter())
            .flat_map(|c| c["parts"].as_array().into_iter().flatten())
            .filter(|p| p.get("functionCall").is_some())
            .collect();
        assert_eq!(calls.len(), 2, "{body}");
        assert_eq!(calls[0]["functionCall"]["args"], json!({}));
        assert_eq!(calls[0]["thoughtSignature"], "sig", "{body}");
    }

    #[rstest]
    #[case::anthropic("claude-sonnet-4-5", AdapterKind::Anthropic, anthropic_check)]
    #[case::openai_chat("gpt-4o", AdapterKind::OpenAI, openai_chat_check)]
    #[case::openai_responses("gpt-5.1", AdapterKind::OpenAIResp, openai_responses_check)]
    #[case::gemini("gemini-2.5-flash", AdapterKind::Gemini, gemini_check)]
    #[tokio::test]
    async fn replay_is_valid_on_the_wire(
        #[case] model: &str,
        #[case] adapter: AdapterKind,
        #[case] check: fn(&Value),
    ) {
        let body = wire_body(model, adapter, replayed_request().await).await;
        check(&body);
        assert!(!body.to_string().contains("SELECT * FROM us"), "{body}");
    }

    /// An SSE reply from lines of `event-name json-data`.
    fn sse(lines: &str) -> String {
        let events = lines.lines().filter_map(|l| l.trim().split_once(' '));
        let body: String = events
            .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
            .collect();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        )
    }

    /// Blank arguments count as `{}` only when nothing is required; an odd
    /// `required` fails closed.
    #[rstest]
    #[case::no_schema(None, true)]
    #[case::no_required(Some(json!({"type": "object"})), true)]
    #[case::empty_required(Some(json!({"required": []})), true)]
    #[case::required(Some(json!({"required": ["query"]})), false)]
    #[case::null_required(Some(json!({"required": null})), false)]
    #[case::odd_required(Some(json!({"required": "query"})), false)]
    fn blank_arguments_follow_the_schema(#[case] schema: Option<Value>, #[case] usable: bool) {
        let mut tool = Tool::new("t");
        tool.schema = schema;
        let args = usable_arguments(&call("c", "t", json!("")), &[tool], false);
        assert_eq!(args, usable.then(|| json!({})));
    }

    /// Why the end-to-end test cannot be confined to loopback here: `run_agent`
    /// builds its own client, which honours proxies, and a provider key in the
    /// environment wins over the in-memory store, so either would let the test
    /// leave loopback.
    fn run_agent_skip_reason() -> Option<String> {
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            return Some("the OS proxy settings could apply".to_string());
        }
        let proxies = "HTTP_PROXY http_proxy HTTPS_PROXY https_proxy ALL_PROXY all_proxy";
        let key = crate::key_storage::env_var_name(AdapterKind::Anthropic);
        (proxies.split(' ').chain(key))
            .find(|var| std::env::var_os(var).is_some())
            .map(|var| format!("{var} is set"))
    }

    /// End to end through `run_agent`: a streamed Anthropic call cut off by
    /// `max_tokens`, inside its arguments or before their first byte, is not
    /// executed, and the next request replays it with an object `input` (the API
    /// answers 400 to a string).
    #[rstest]
    #[case::inside_the_arguments(
        "run_sql",
        r#"content_block_delta {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\": \"SELECT * FROM us"}}"#
    )]
    #[case::before_the_first_argument_byte("list_tables", "")]
    fn run_agent_survives_a_call_cut_off_by_max_tokens(
        #[case] tool: &str,
        #[case] argument_events: &str,
    ) {
        if let Some(reason) = run_agent_skip_reason() {
            eprintln!("skipping: {reason}; the test must only reach loopback with a fixture key");
            return;
        }
        let start = r#"content_block_start {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"TOOL","input":{}}}"#;
        let end = r#"
            message_delta {"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":5}}
            message_stop {"type":"message_stop"}"#;
        let start = start.replace("TOOL", tool);
        let cut = sse(&format!("{start}\n{argument_events}{end}"));
        let done = sse(r#"
            content_block_start {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}
            content_block_delta {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done."}}
            message_stop {"type":"message_stop"}"#);

        let rec = Recorder::default();
        let store = Arc::new(dbcrust_secrets::SecretStore::in_memory());
        let (answer, bodies) = dbcrust_secrets::with_store_override(store, || {
            let method = crate::key_storage::KeyStorageMethod::SecretStore;
            crate::key_storage::store_api_key(
                AdapterKind::Anthropic,
                "fixture-key-not-real",
                &method,
            )
            .unwrap();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let (listener, endpoint) = loopback().await;
                let server = tokio::spawn(serve(listener, vec![cut, done]));
                let config = AiConfig {
                    enabled: true,
                    model: "claude-sonnet-4-5".to_string(),
                    endpoint: Some(format!("{endpoint}v1/")),
                    ..Default::default()
                };
                let messages = [(MessageRole::User, "why is it slow?".to_string())];
                let quiet = Arc::new(AtomicBool::new(false));
                let run = run_agent(&config, "sys", &messages, 5, &rec, &NoOpProgress, &quiet);
                let answer = tokio::time::timeout(LIMIT, run)
                    .await
                    .expect("in time")
                    .unwrap();
                // Bounded too: an early answer would leave the server in accept().
                let bodies = tokio::time::timeout(LIMIT, server)
                    .await
                    .expect("the agent sent fewer requests than expected");
                (answer, bodies.unwrap().unwrap())
            })
        });

        assert_eq!(answer, "Done.");
        assert!(rec.ids().is_empty(), "the cut-off call must not run");
        assert_eq!(bodies.len(), 2);
        anthropic_check(&bodies[1]);
    }
}
