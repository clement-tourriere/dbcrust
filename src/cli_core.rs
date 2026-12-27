use crate::cli::Args;
use crate::commands::{Command, CommandExecutor, CommandParser, CommandResult};
use crate::completion::{NoopCompleter, SqlCompleter};
use crate::config::Config as DbCrustConfig;
use crate::database::{ConnectionInfo, DatabaseType, DatabaseTypeExt};
use crate::db::Database;
use crate::format::{format_query_results_expanded, format_query_results_psql_with_info};
use crate::history_manager::{SessionHistoryManager, SessionId};
use crate::password_sanitizer::{redact_error, redact_text, redact_url};
use crate::prompt::DbPrompt;
use crate::{logging, pager};
use dirs;
use inquire;
use nu_ansi_term::{Color, Style};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tracing::debug;
use url;

#[cfg(feature = "ai")]
mod ai; // `??`, `???` and the `\ai` wizards

const FILE_PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b']')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// Process-wide gate for interactive prompts. Cleared by `--no-input` or a
/// non-terminal stdin so one-shot/agent callers fail fast with a clear error
/// instead of hanging on an inquire prompt waiting for a keypress.
static PROMPTS_ALLOWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_prompts_allowed(allowed: bool) {
    PROMPTS_ALLOWED.store(allowed, std::sync::atomic::Ordering::Relaxed);
}

pub fn prompts_allowed() -> bool {
    PROMPTS_ALLOWED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Error for a prompt site reached while prompts are disabled.
fn prompt_blocked_error(what: &str, hint: &str) -> CliError {
    CliError::ConnectionError(format!(
        "{what} requires an interactive prompt, but prompts are disabled \
         (--no-input or non-interactive stdin). {hint}"
    ))
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '@' | ':')
}

/// Whether `msg[at..]` ends a token: the next character is not part of a
/// hostname, path or identifier. A `.` or `:` only closes it when whitespace
/// or the end follows (`NOAUTH.`), so `noauth.example.com` does not match.
fn token_ends_at(msg: &str, at: usize) -> bool {
    let mut rest = msg[at..].chars();
    match rest.next() {
        None => true,
        Some('.' | ':') => rest.next().is_none_or(char::is_whitespace),
        Some(c) => !is_token_char(c),
    }
}

/// Whether `token` occurs in `msg` as a whole token (not inside a hostname,
/// path or longer word).
fn contains_token(msg: &str, token: &str) -> bool {
    msg.match_indices(token).any(|(at, _)| {
        let before_ok = msg[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !is_token_char(c));
        before_ok && token_ends_at(msg, at + token.len())
    })
}

/// Per-run overrides from CLI flags, distinct from the persisted Config.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunOverrides {
    /// Output format for query results (`-o/--format`); Expanded is
    /// normalized to Table + `force_expanded` at startup.
    pub format: crate::cli::OutputFormat,
    pub force_expanded: bool,
    /// `--max-rows`: per-run override of the auto-LIMIT (`default_limit`).
    pub max_rows: Option<usize>,
    /// Effective `--read-only` (flag wins over `read_only_default` config).
    pub read_only: bool,
    /// One-shot execution (`-c`/`-f`/stdin script): stdout carries results
    /// only, status chatter is suppressed and the pager never engages.
    pub one_shot: bool,
}

/// Exit code of a one-shot run whose statement ran past `--timeout`: the one
/// `timeout(1)` and `dbcrust-agent` use.
const EXIT_TIMEOUT: i32 = 124;

/// Outcome of one pure-SQL batch in one-shot mode.
#[derive(Debug, PartialEq, Eq)]
enum SqlBatchOutcome {
    Completed,
    /// A statement failed; the rest of the batch was skipped.
    Failed,
    /// A statement was blocked by `--read-only` (exit code 4).
    ReadOnlyViolation,
    /// A statement ran past `--timeout` (exit code 124, error code `timeout`);
    /// the rest of the batch was skipped.
    Timeout,
    /// User-initiated stop (column-selection abort) — not an error.
    Aborted,
}

/// Core CLI functionality shared between Rust and Python interfaces
pub struct CliCore {
    pub config: DbCrustConfig,
    pub run_overrides: RunOverrides,
    pub database: Option<Database>,
    pub connection_info: Option<ConnectionInfo>,
    #[cfg(feature = "ai")]
    pub ai_conversation: crate::ai::conversation::AiConversation,
    /// Separate conversation history for `???` agentic investigations. Kept apart
    /// from `ai_conversation` (which feeds `??` text-to-SQL) so prose analyses
    /// never pollute SQL-generation prompts, while `???` follow-ups still recall
    /// prior investigations.
    #[cfg(feature = "ai")]
    pub agentic_conversation: crate::ai::conversation::AiConversation,
    /// Session cache of the AI schema context, keyed by database name. Building
    /// it is many catalog round-trips (slow over a tunnel); reuse it across `??`
    /// calls within the same database. Only the query-independent build is cached
    /// (see `build_schema_context`'s `cacheable` flag). Invalidated on DB switch.
    #[cfg(feature = "ai")]
    pub ai_schema_cache: Option<(String, String)>,
    /// Test hook: when set, one-shot stdout/stderr lines are collected here
    /// instead of printed, so tests can check the exact bytes a script emits.
    #[cfg(test)]
    captured: std::sync::Mutex<Option<CapturedOutput>>,
    /// Set once a connection failure was written to standard error for a
    /// person ([`CliCore::report_connection_failure`]): the one-shot exit path
    /// must not print the same error again.
    connection_failure_reported: std::sync::atomic::AtomicBool,
    /// The bare `a/b` target being tried as a PostgreSQL `host/database`
    /// (see [`CliCore::bare_target_hint`])
    bare_target: std::sync::Mutex<Option<String>>,
}

#[derive(Debug)]
pub enum CliError {
    ConnectionError(String),
    CommandError(String),
    ConfigError(String),
    ArgumentError(String),
}

impl CliError {
    /// Process exit code for the one-shot contract: 0 success, 1 statement
    /// failure, 2 usage/config (argument parsing also exits 2), 3 connection,
    /// 4 read-only violation (produced in command mode, not from a variant).
    pub fn exit_code(&self) -> i32 {
        match self {
            CliError::ConnectionError(_) => 3,
            CliError::ArgumentError(_) | CliError::ConfigError(_) => 2,
            CliError::CommandError(_) => 1,
        }
    }
}

impl std::error::Error for CliError {}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::ConnectionError(msg) => {
                // Check for specific Vault errors and provide user-friendly messages
                if msg.contains("Failed to list Vault databases") && msg.contains("403 Forbidden") {
                    if msg.contains("invalid token") {
                        write!(
                            f,
                            "❌ Vault authentication failed (403 Forbidden)\n\n\
                                  The Vault token appears to be invalid or expired.\n\n\
                                  To fix this issue:\n\
                                  1. Check your Vault token: $VAULT_TOKEN or ~/.vault-token file\n\
                                  2. Ensure the token is valid: vault token lookup\n\
                                  3. If expired, authenticate again: vault login\n\
                                  4. Verify you have permissions for the database mount path\n\n\
                                  For more details, set 'level = \"debug\"' in config.toml."
                        )
                    } else if msg.contains("permission denied") {
                        write!(
                            f,
                            "❌ Vault access denied (403 Forbidden)\n\n\
                                  You don't have permission to access this Vault mount path.\n\n\
                                  To fix this issue:\n\
                                  1. Check your Vault policies: vault token lookup\n\
                                  2. Verify the mount path is correct (default: 'database')\n\
                                  3. Contact your Vault administrator for access\n\n\
                                  For more details, set 'level = \"debug\"' in config.toml."
                        )
                    } else {
                        write!(
                            f,
                            "❌ Vault authentication failed (403 Forbidden)\n\n{}",
                            redact_text(msg)
                        )
                    }
                } else if msg.contains("Vault address not set") {
                    write!(
                        f,
                        "❌ Vault configuration error\n\n\
                              The VAULT_ADDR environment variable is not set.\n\n\
                              To fix this issue:\n\
                              export VAULT_ADDR='https://your-vault-server:8200'\n\n\
                              Replace the URL with your actual Vault server address."
                    )
                } else if msg.contains("Vault token not found") {
                    write!(
                        f,
                        "❌ Vault authentication required\n\n\
                              No Vault token found.\n\n\
                              To authenticate with Vault:\n\
                              1. Set environment variable: export VAULT_TOKEN='your-token'\n\
                              2. Or save token to file: echo 'your-token' > ~/.vault-token\n\
                              3. Or authenticate: vault login"
                    )
                } else if msg.contains("Failed to get Vault credentials") && msg.contains("404") {
                    write!(
                        f,
                        "❌ Vault role or database not found\n\n\
                              The specified role or database configuration doesn't exist.\n\n\
                              Please check:\n\
                              1. The database configuration exists in Vault\n\
                              2. The role name is correct\n\
                              3. The mount path is correct (default: 'database')"
                    )
                } else {
                    // Default connection error formatting
                    write!(f, "{}", redact_text(msg))
                }
            }
            // Driver/helper text can quote the connection URL or credentials
            CliError::CommandError(msg) => write!(f, "{}", redact_text(msg)),
            CliError::ConfigError(msg) => {
                write!(f, "Configuration error: {}", redact_text(msg))
            }
            CliError::ArgumentError(msg) => write!(f, "Argument error: {}", redact_text(msg)),
        }
    }
}

impl From<Box<dyn StdError>> for CliError {
    fn from(err: Box<dyn StdError>) -> Self {
        CliError::CommandError(err.to_string())
    }
}

impl Default for CliCore {
    fn default() -> Self {
        let config = DbCrustConfig::load();

        // Initialize global vector config for formatters
        crate::vector_display::set_global_vector_config(config.vector_display.clone());

        #[cfg(feature = "ai")]
        let ai_history_len = config.ai.history_length;
        Self {
            config,
            run_overrides: RunOverrides::default(),
            database: None,
            connection_info: None,
            #[cfg(feature = "ai")]
            ai_conversation: crate::ai::conversation::AiConversation::new(ai_history_len),
            #[cfg(feature = "ai")]
            agentic_conversation: crate::ai::conversation::AiConversation::new(ai_history_len),
            #[cfg(feature = "ai")]
            ai_schema_cache: None,
            #[cfg(test)]
            captured: std::sync::Mutex::new(None),
            connection_failure_reported: std::sync::atomic::AtomicBool::new(false),
            bare_target: std::sync::Mutex::new(None),
        }
    }
}

/// What a test run of the one-shot paths wrote, line by line.
#[cfg(test)]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CapturedOutput {
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
}

/// Expand a leading `~` or `~user` to the matching home directory.
///
/// Only a tilde that begins the path (optionally followed by a username and a
/// separator) is expanded, mirroring how a shell expands paths like `~/data`
/// or `~alice/warehouse`. Tildes that appear later in the path (e.g. in a file
/// name) are left untouched.
fn expand_tilde(path: &str) -> String {
    if !path.starts_with('~') {
        return path.to_string();
    }
    let after_tilde = &path[1..];
    // `~/...` -> current user's home. `~` alone -> home.
    if after_tilde.is_empty() || after_tilde.starts_with('/') {
        return match dirs::home_dir() {
            Some(home) => format!("{}{after_tilde}", home.to_string_lossy()),
            None => path.to_string(),
        };
    }
    // `~user/...`: resolve that user's home directory. `dirs` only exposes the
    // current user's home, so for other users fall back to leaving the path
    // unchanged rather than silently rewriting it to the wrong directory.
    let (user, rest) = match after_tilde.find('/') {
        Some(idx) => (&after_tilde[..idx], &after_tilde[idx..]),
        None => (after_tilde, ""),
    };
    if let Some(home) = dirs::home_dir() {
        if home
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name == user)
        {
            return format!("{}{rest}", home.to_string_lossy());
        }
    }
    path.to_string()
}

/// Check if user input matches a named query invocation.
/// Returns `Some((name, args))` if the first word matches a stored named query,
/// or `None` if it looks like SQL or doesn't match any named query.
fn resolve_named_query(
    input: &str,
    config: &DbCrustConfig,
    db_type: Option<&DatabaseType>,
    session_id: Option<&str>,
) -> Option<(String, Vec<String>)> {
    let (name, args) = dbcrust_core::named_query::parse_call(input)?;
    config
        .get_available_named_query(name, db_type, session_id)
        .map(|_| (name.to_string(), args))
}

/// The saved query a statement of an interactive buffer would be glued to, if
/// any: see [`dbcrust_core::named_query::glued_call`], which judges each
/// statement as it is about to be sent. `None` at once when no saved query is
/// available here. An unknown engine is judged as PostgreSQL (default-deny).
fn glued_saved_call(
    statements: &[String],
    config: &DbCrustConfig,
    db_type: Option<&DatabaseType>,
    session_id: Option<&str>,
) -> Option<String> {
    if config
        .list_available_named_queries(db_type, session_id)
        .is_empty()
    {
        return None;
    }
    let known = |name: &str| {
        config
            .get_available_named_query(name, db_type, session_id)
            .is_some()
    };
    let engine = db_type.cloned().unwrap_or(DatabaseType::PostgreSQL);
    statements
        .iter()
        .find_map(|statement| dbcrust_core::named_query::glued_call(statement, &engine, &known))
}

impl CliCore {
    /// Create a new CLI core instance
    pub fn new() -> Self {
        Self::default()
    }

    /// The auto-LIMIT for this run: `--max-rows` wins over `default_limit`.
    fn effective_default_limit(&self) -> usize {
        self.run_overrides
            .max_rows
            .unwrap_or(self.config.default_limit)
    }

    /// Emit a one-shot error to stderr — a single JSON line
    /// (`{"error":{"code":…,"message":…}}`) when the output format is
    /// json/jsonl, plain text otherwise.
    fn emit_one_shot_error(&self, code: &str, message: &str) {
        self.emit_stderr(&self.one_shot_error_text(code, message));
    }

    /// One line (or block) on standard output, the way a result is printed.
    fn emit_stdout(&self, text: &str) {
        #[cfg(test)]
        if let Some(captured) = self.captured.lock().unwrap().as_mut() {
            captured.stdout.push(text.to_string());
            return;
        }
        println!("{text}");
    }

    /// Informational text (a status sentence, a listing nobody can parse as
    /// rows): standard output normally, standard error under `-o json|jsonl`
    /// so stdout holds nothing but JSON there.
    fn emit_info(&self, text: &str) {
        match self.run_overrides.format {
            crate::cli::OutputFormat::Json | crate::cli::OutputFormat::Jsonl => {
                self.emit_stderr(text)
            }
            _ => self.emit_stdout(text),
        }
    }

    /// What a one-shot backslash command printed: data goes to standard
    /// output, anything else (a status sentence) through [`Self::emit_info`].
    /// Nothing at all is not a blank line under `-o json|jsonl`.
    fn emit_command_output(&self, output: &str, is_data: bool) {
        if output.is_empty()
            && matches!(
                self.run_overrides.format,
                crate::cli::OutputFormat::Json | crate::cli::OutputFormat::Jsonl
            )
        {
            return;
        }
        if is_data {
            self.emit_stdout(output);
        } else {
            self.emit_info(output);
        }
    }

    /// Say on standard error that a connection failed, in words for a person:
    /// the failure and the (sanitised) URL. Under `-o json|jsonl` stderr holds
    /// the one JSON error of the failure, which carries the same message, and
    /// nothing else, so nothing is printed here.
    fn report_connection_failure(&self, headline: &str, url: &str) {
        if matches!(
            self.run_overrides.format,
            crate::cli::OutputFormat::Json | crate::cli::OutputFormat::Jsonl
        ) {
            return;
        }
        self.connection_failure_reported
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.emit_stderr(&self.bare_target_hint(headline));
        self.emit_stderr(&format!(
            "Connection URL: {}",
            crate::password_sanitizer::sanitize_connection_url(url)
        ));
    }

    /// One line (or block) on standard error.
    fn emit_stderr(&self, text: &str) {
        #[cfg(test)]
        if let Some(captured) = self.captured.lock().unwrap().as_mut() {
            captured.stderr.push(text.to_string());
            return;
        }
        eprintln!("{text}");
    }

    /// What [`Self::emit_one_shot_error`] prints: a `{"error": …}` object under
    /// `-o json|jsonl`, the plain (redacted) message otherwise.
    fn one_shot_error_text(&self, code: &str, message: &str) -> String {
        let message = &redact_text(message);
        match self.run_overrides.format {
            crate::cli::OutputFormat::Json | crate::cli::OutputFormat::Jsonl => {
                serde_json::json!({"error": {"code": code, "message": message}}).to_string()
            }
            _ => message.to_string(),
        }
    }

    /// Main entry point for CLI execution - replaces async_main_with_args
    pub async fn run_with_args(args: Args) -> Result<i32, CliError> {
        Self::run_with_args_and_original(args, None).await
    }

    /// Main entry point with original args for shell completion generation
    pub async fn run_with_args_and_original(
        args: Args,
        original_args: Option<Vec<String>>,
    ) -> Result<i32, CliError> {
        // Initialize the logging system
        if let Err(e) = logging::init() {
            eprintln!("Warning: Failed to initialize logging: {e}");
        }
        debug!("DbCrust CLI Core started");

        // Column picker, Docker container picker and EXPLAIN viewer for the
        // shared `Database`
        crate::terminal_ui::install();

        let mut cli_core = Self::new();

        // Database clients are constructed without Config access — publish the
        // configured query timeout for them (0 disables it); --timeout
        // overrides for this run
        crate::database::set_query_timeout_seconds(
            args.timeout
                .unwrap_or(cli_core.config.query_timeout_seconds),
        );

        let stdin_is_terminal = std::io::IsTerminal::is_terminal(&std::io::stdin());

        // Per-run overrides: `-o expanded` is sugar for table + \x; one-shot
        // mode keeps stdout parseable (no status chatter, no pager). A piped
        // stdin with a URL and no -c/-f runs as a SQL script (psql-style).
        let (format, force_expanded) = match args.format.unwrap_or_default() {
            crate::cli::OutputFormat::Expanded => (crate::cli::OutputFormat::Table, true),
            other => (other, false),
        };
        let stdin_script = args.connection_url.is_some()
            && args.one_shot_sources().is_empty()
            && !stdin_is_terminal;
        cli_core.run_overrides = RunOverrides {
            format,
            force_expanded,
            max_rows: args.max_rows,
            read_only: args.read_only.unwrap_or(cli_core.config.read_only_default),
            one_shot: !args.one_shot_sources().is_empty() || stdin_script,
        };
        crate::database::set_one_shot_mode(cli_core.run_overrides.one_shot);
        // Must be published BEFORE connecting: backends read it to harden at
        // connect-options level, and Database inits its guard from it
        crate::database::set_read_only_requested(cli_core.run_overrides.read_only);
        set_prompts_allowed(!args.no_input && stdin_is_terminal);
        // The secret store never prompts when the CLI may not (--no-input,
        // piped stdin, one-shot runs): it reports Locked instead.
        crate::secrets::set_interactive(prompts_allowed() && !cli_core.run_overrides.one_shot);

        // Handle shell completion generation if requested; the script calls
        // the binary it was generated for (`dbc` keeps its own name)
        if let Some(shell) = args.completions {
            let binary_name = crate::shell_completion::resolve_binary_name(
                original_args
                    .as_ref()
                    .and_then(|args| args.first())
                    .map(std::ffi::OsStr::new),
            );
            print!(
                "{}",
                crate::shell_completion::completion_script(shell.into(), &binary_name)
            );
            return Ok(0);
        }

        // Handle self-update if requested (runs before any connection logic)
        if args.update {
            return Ok(crate::update::run_update().await);
        }

        // Handle `dbcrust config ...` — no database connection needed
        if let Some(crate::cli::CliCommand::Config { action }) = &args.subcommand {
            cli_core.handle_config_subcommand(action)?;
            return Ok(0);
        }

        // Handle `dbcrust secrets ...` — no database connection needed
        if let Some(crate::cli::CliCommand::Secrets { action }) = &args.subcommand {
            let interactive = prompts_allowed();
            return Ok(crate::secrets_cli::run(
                action.as_ref(),
                args.format,
                &cli_core.config,
                interactive,
            ));
        }

        // Handle `dbcrust broker ...` — credential broker, no database
        // connection needed
        if let Some(crate::cli::CliCommand::Broker { action }) = &args.subcommand {
            let interactive = prompts_allowed();
            return Ok(crate::broker::run(action.as_ref(), args.format, interactive).await);
        }

        // Handle `dbcrust agents` — print the embedded agent guide and exit
        if let Some(crate::cli::CliCommand::Agents) = &args.subcommand {
            println!("{}", include_str!("agent_guide.md"));
            return Ok(0);
        }

        // Log system information
        cli_core.log_system_info(&args);

        // SSH tunnel debug output now handled by tracing system

        // Check if commands can be handled without database connection first
        // (-f files always need a connection)
        if !args.command.is_empty()
            && args.file.is_empty()
            && cli_core.can_handle_commands_without_connection(&args.command)
        {
            if let Err(e) = cli_core.handle_command_mode_standalone(&args.command).await {
                // One-shot: the documented error object under -o json|jsonl
                // and a non-zero exit, like every other failing command
                if cli_core.run_overrides.one_shot {
                    cli_core.emit_one_shot_error("command_error", &e.to_string());
                    return Ok(1);
                }
                return Err(e);
            }
            return Ok(0);
        }

        // Handle connection and database setup if connection URL provided
        if args.connection_url.is_some() {
            if let Err(e) = cli_core.handle_database_connection(&args).await {
                // One-shot mode maps the failure to the exit-code contract
                // itself (JSON on stderr under -o json) so the Rust binary
                // and the Python CLI behave identically
                if cli_core.run_overrides.one_shot {
                    let (kind, code) = match e.exit_code() {
                        3 => ("connection_error", 3),
                        2 => ("usage_error", 2),
                        _ => ("error", 1),
                    };
                    // already said, with the URL, in words for a person
                    if !cli_core
                        .connection_failure_reported
                        .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        cli_core.emit_one_shot_error(kind, &e.to_string());
                    }
                    return Ok(code);
                }
                return Err(e);
            }

            // Handle -c/-f sources if provided (execute and exit)
            if !args.one_shot_sources().is_empty() {
                let exit_code = cli_core.handle_command_mode(&args).await?;
                cli_core.finish_one_shot().await;
                return Ok(exit_code);
            }

            // psql-style: a piped stdin is executed as a SQL script
            if !stdin_is_terminal {
                let mut script = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut script)
                    .map_err(|e| CliError::CommandError(format!("Failed to read stdin: {e}")))?;
                let exit_code = cli_core.run_sql_script(&script).await?;
                cli_core.finish_one_shot().await;
                return Ok(exit_code);
            }

            // Start interactive mode with database connection
            cli_core.run_interactive_mode().await?;
        } else {
            // No connection URL provided
            if !args.one_shot_sources().is_empty() {
                let message = "Database connection required for SQL commands. Use backslash commands like \\h for help without connection.";
                // One-shot: the documented usage error (JSON under -o json|jsonl)
                if cli_core.run_overrides.one_shot {
                    cli_core.emit_one_shot_error("usage_error", message);
                    return Ok(2);
                }
                return Err(CliError::ArgumentError(message.to_string()));
            }

            // No URL and nothing to execute: print help instead of opening an
            // empty REPL — connection examples live in `after_help` (cli.rs).
            print!("{}", Args::help_text());
        }

        Ok(0)
    }

    /// Log system information for debugging
    fn log_system_info(&self, args: &Args) {
        debug!("Operating System: {}", std::env::consts::OS);
        debug!("Architecture: {}", std::env::consts::ARCH);
        debug!("CLI Arguments: {args:?}");

        if let Ok((width, height)) = crossterm::terminal::size() {
            debug!("Terminal size: {width}x{height}");
        }

        if let Ok(user) = std::env::var("USER") {
            debug!("User: {user}");
        }

        if let Ok(pwd) = std::env::var("PWD") {
            debug!("Working directory: {pwd}");
        }
    }

    /// Check if commands can be handled without database connection
    fn can_handle_commands_without_connection(&self, commands: &[String]) -> bool {
        commands.iter().all(|cmd| {
            let trimmed = cmd.trim();
            // Only help and some informational commands can run without connection
            trimmed == "\\h"
                || trimmed == "\\help"
                || trimmed == "\\?"
                || trimmed == "\\s"
                || trimmed == "\\r"
                || trimmed.starts_with("\\config")
        })
    }

    /// Handle standalone command mode (commands that don't require database connection)
    async fn handle_command_mode_standalone(
        &mut self,
        commands: &[String],
    ) -> Result<(), CliError> {
        for command in commands {
            let command_trimmed = command.trim();

            match command_trimmed {
                "\\h" | "\\help" | "\\?" => {
                    self.emit_info(&Self::get_categorized_help());
                }
                "\\s" => {
                    // List saved sessions
                    let sessions = self.config.list_sessions();
                    if sessions.is_empty() {
                        self.emit_info(
                            "No saved sessions found. Use \\ss <name> to save a session.",
                        );
                    } else {
                        let mut lines = vec!["Saved sessions:".to_string()];
                        for (name, session) in sessions {
                            let db_type = session.database_type.display_name();
                            if session.database_type.is_file_based() {
                                if let Some(ref file_path) = session.file_path {
                                    lines.push(format!("  {name} - {file_path} ({db_type})"));
                                } else {
                                    lines.push(format!("  {name} - SQLite (no path)"));
                                }
                            } else {
                                lines.push(format!(
                                    "  {} - {}@{}:{}/{} ({})",
                                    name,
                                    session.user,
                                    session.host,
                                    session.port,
                                    session.dbname,
                                    db_type
                                ));
                            }
                        }
                        self.emit_info(&lines.join("\n"));
                    }
                }
                "\\r" => {
                    // List recent connections
                    let recent = self.config.get_recent_connections();
                    if recent.is_empty() {
                        self.emit_info("No recent connections found.");
                    } else {
                        let mut lines = vec!["Recent connections:".to_string()];
                        for (i, conn) in recent.iter().take(10).enumerate() {
                            let status = if conn.success { "✅" } else { "❌" };
                            let timestamp = conn.timestamp.format("%Y-%m-%d %H:%M");
                            lines.push(format!(
                                "  {} {} {} - {}",
                                i + 1,
                                status,
                                conn.display_name,
                                timestamp
                            ));
                        }
                        self.emit_info(&lines.join("\n"));
                    }
                }
                cmd if cmd.starts_with("\\config") => {
                    self.handle_standalone_config_command(cmd)?;
                }
                _ => {
                    eprintln!("Command '{command_trimmed}' requires a database connection");
                    return Err(CliError::CommandError(
                        "Database connection required for this command".to_string(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// The settings as rows when the run asked for `-o json|jsonl|csv`
    /// (`key`, `value`), else `None`: the text listing is for people.
    fn config_rows_text(&self, key: Option<&str>) -> Option<Result<String, String>> {
        use crate::cli::OutputFormat;
        let format = self.run_overrides.format;
        if !matches!(
            format,
            OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Csv
        ) {
            return None;
        }
        Some(
            crate::config_editor::listing_rows(&self.config, key).map(|rows| {
                crate::format::render_query_results(
                    &rows,
                    None,
                    format,
                    false,
                    &crate::database::NullMask::default(),
                )
            }),
        )
    }

    fn config_summary(&self) -> Result<String, String> {
        self.config_rows_text(None)
            .unwrap_or_else(|| Ok(crate::config_editor::render_summary(&self.config)))
    }

    fn config_value(&self, key: Option<&str>) -> Result<String, String> {
        self.config_rows_text(key)
            .unwrap_or_else(|| crate::config_editor::get_value(&self.config, key))
    }

    /// Handle a `\config ...` string without a database connection
    /// (`dbcrust -c '\config ...'`). Command mode never opens the interactive
    /// menu — a bare `\config` falls back to the read-only summary.
    fn handle_standalone_config_command(&mut self, command_str: &str) -> Result<(), CliError> {
        let command = CommandParser::parse(command_str)
            .map_err(|e| CliError::CommandError(format!("Command parsing failed: {e}")))?;
        let result = match command {
            Command::ConfigMenu | Command::ShowConfig => self.config_summary(),
            Command::ConfigGet { key } => self.config_value(key.as_deref()),
            Command::ConfigSet { key, value } => {
                crate::config_editor::set_value(&mut self.config, &key, &value)
            }
            Command::ConfigEdit => crate::config_editor::edit_in_editor(&mut self.config),
            _ => {
                return Err(CliError::CommandError(
                    "Database connection required for this command".to_string(),
                ));
            }
        };
        match result {
            Ok(message) => {
                println!("{message}");
                Ok(())
            }
            Err(e) => Err(CliError::CommandError(e)),
        }
    }

    /// Handle the `dbcrust config [show|get|set|edit]` CLI subcommand —
    /// no database connection involved. Bare `dbcrust config` opens the
    /// interactive menu when stdin/stdout are TTYs.
    fn handle_config_subcommand(
        &mut self,
        action: &Option<crate::cli::ConfigAction>,
    ) -> Result<(), CliError> {
        use crate::cli::ConfigAction;
        let result = match action {
            None => {
                if crate::config_editor::can_run_interactive() {
                    crate::config_editor::run_menu(&mut self.config)
                } else {
                    self.config_summary()
                }
            }
            Some(ConfigAction::Show) => self.config_summary(),
            Some(ConfigAction::Get { key }) => self.config_value(key.as_deref()),
            Some(ConfigAction::Set { key, value }) => {
                crate::config_editor::set_value(&mut self.config, key, value)
            }
            Some(ConfigAction::Edit) => crate::config_editor::edit_in_editor(&mut self.config),
        };
        match result {
            Ok(message) => {
                println!("{message}");
                Ok(())
            }
            Err(e) => Err(CliError::CommandError(e)),
        }
    }

    /// Print the banner (moved from main.rs)
    fn print_banner(config: &DbCrustConfig) {
        use nu_ansi_term::Color;

        let banner = r#"
██████╗ ██████╗  ██████╗██████╗ ██╗   ██╗███████╗████████╗
██╔══██╗██╔══██╗██╔════╝██╔══██╗██║   ██║██╔════╝╚══██╔══╝
██║  ██║██████╔╝██║     ██████╔╝██║   ██║███████╗   ██║
██║  ██║██╔══██╗██║     ██╔══██╗██║   ██║╚════██║   ██║
██████╔╝██████╔╝╚██████╗██║  ██║╚██████╔╝███████║   ██║
╚═════╝ ╚═════╝  ╚═════╝╚═╝  ╚═╝ ╚═════╝ ╚══════╝   ╚═╝
        "#;

        println!("{}", Color::Cyan.bold().paint(banner));
        println!(
            "SELECT queries use a default limit of {} rows. Use \\config to change defaults.",
            config.default_limit
        );
    }

    fn parse_explicit_ssh_tunnel(
        &self,
        ssh_tunnel: Option<&str>,
    ) -> Result<Option<crate::config::SSHTunnelConfig>, CliError> {
        let Some(tunnel) = ssh_tunnel else {
            return Ok(None);
        };

        let trimmed = tunnel.trim();
        if trimmed.is_empty() {
            return Err(CliError::ArgumentError(
                "--ssh-tunnel cannot be empty".to_string(),
            ));
        }

        let config = self
            .config
            .parse_ssh_tunnel_string(trimmed)
            .ok_or_else(|| {
                CliError::ArgumentError(
                    "Invalid --ssh-tunnel value (expected [user[:password]@]host[:port])"
                        .to_string(),
                )
            })?;

        if config.ssh_host.trim().is_empty() {
            return Err(CliError::ArgumentError(
                "Invalid --ssh-tunnel value: SSH host cannot be empty".to_string(),
            ));
        }

        Ok(Some(config))
    }

    async fn database_from_url_with_explicit_tunnel(
        &self,
        url: &str,
        ssh_tunnel_config: Option<&crate::config::SSHTunnelConfig>,
    ) -> std::result::Result<Database, Box<dyn StdError>> {
        if let Some(tunnel_config) = ssh_tunnel_config {
            let connection_info = ConnectionInfo::parse_url(url)?;
            if !connection_info.supports_ssh_tunnel() {
                return Err(format!(
                    "--ssh-tunnel is not supported for {} connections",
                    connection_info.database_type.display_name()
                )
                .into());
            }

            let database_type = connection_info.database_type.clone();
            let target_host = connection_info.host.clone();
            let ssh_host = tunnel_config.ssh_host.clone();

            return Database::from_connection_info(
                connection_info,
                Some(self.effective_default_limit()),
                Some(self.config.expanded_display_default),
                Some(tunnel_config.clone()),
            )
            .await
            .map_err(|e| {
                if database_type == DatabaseType::Elasticsearch {
                    let mut message = e.to_string();
                    message.push_str(
                        "\n\nSSH tunnel hint: the connection URL host is the remote Elasticsearch host as seen from the SSH server. \
                         If Elasticsearch runs on the SSH server itself, use elasticsearch://127.0.0.1:9200 (or localhost) as the URL host. \
                         Also verify the protocol: use ssl=true only for HTTPS Elasticsearch; omit it for plain HTTP.",
                    );

                    if target_host.as_deref() == Some(ssh_host.as_str()) {
                        message.push_str(
                            "\nYour URL target host is the same as the SSH host, which often fails when Elasticsearch only listens on localhost.",
                        );
                    }

                    message.into()
                } else {
                    e
                }
            });
        }

        Database::from_url(
            url,
            Some(self.effective_default_limit()),
            Some(self.config.expanded_display_default),
        )
        .await
    }

    /// Handle database connection setup - core connection logic
    /// Connect to database with password management (lookup in the secret store / legacy files, prompt on failure, save to the store)
    async fn connect_with_password_management(
        &mut self,
        original_url: &str,
        ssh_tunnel_config: Option<&crate::config::SSHTunnelConfig>,
    ) -> Result<(crate::db::Database, Option<ConnectionInfo>), CliError> {
        use crate::database::ConnectionInfo;

        debug!(
            "🔐 Starting connection with password management for URL: {}",
            redact_url(original_url)
        );

        let parsed_original_connection = ConnectionInfo::parse_url(original_url).ok();
        let password_command = parsed_original_connection
            .as_ref()
            .and_then(|info| crate::config::password_command_from_options(&info.options))
            .map(str::to_string);
        let password_command_connection_info = if password_command.is_some() {
            parsed_original_connection.clone()
        } else {
            None
        };

        let initial_connection_url = if let Some(command) = password_command.as_deref() {
            if parsed_original_connection
                .as_ref()
                .is_some_and(|info| info.password.is_none())
            {
                debug!("🔐 Resolving password from configured password command");
                let command_password = crate::config::resolve_password_command(command)
                    .map_err(CliError::ConnectionError)?;
                let url_with_password =
                    Self::inject_password_into_url(original_url, &command_password).map_err(
                        |e| CliError::ConnectionError(format!("Failed to inject password: {e}")),
                    )?;
                crate::config::strip_password_command_options_from_url(&url_with_password)
                    .map_err(CliError::ConnectionError)?
            } else {
                crate::config::strip_password_command_options_from_url(original_url)
                    .map_err(CliError::ConnectionError)?
            }
        } else {
            original_url.to_string()
        };

        let initial_connection_url = match parsed_original_connection.as_ref() {
            Some(info) => crate::config::add_stored_wallet_password(&initial_connection_url, info),
            None => initial_connection_url,
        };

        // First attempt: Try connection as-is, or with a configured password command.
        match self
            .database_from_url_with_explicit_tunnel(&initial_connection_url, ssh_tunnel_config)
            .await
        {
            Ok(mut database) => {
                debug!("✅ Initial connection successful");
                if let Some(connection_info) = password_command_connection_info {
                    database.set_connection_info_override(connection_info.clone());
                    return Ok((database, Some(connection_info)));
                }
                return Ok((database, None));
            }
            Err(e) => {
                let error_msg = e.to_string();

                // AWS connectors (S3, DynamoDB) with ambient credentials (profile,
                // SSO, role, environment) have no password to look up or to
                // prompt for: their error is final
                let ambient_s3 = ConnectionInfo::parse_url(original_url)
                    .is_ok_and(|info| info.database_type.is_aws() && info.username.is_none());

                // Check if this is an authentication error
                if ambient_s3 || !Self::is_authentication_error(&error_msg) {
                    // Not an auth error, return the original error
                    self.report_connection_failure(
                        &format!("Failed to connect to database: {}", redact_error(&e)),
                        original_url,
                    );
                    return Err(CliError::ConnectionError(e.to_string()));
                }

                debug!("🔐 Authentication error detected, trying password lookup and retry");
            }
        }

        // Parse the connection info to extract parameters for password lookup
        let connection_info = ConnectionInfo::parse_url(original_url).map_err(|e| {
            CliError::ConnectionError(format!("Failed to parse connection URL: {e}"))
        })?;

        // Extract connection parameters
        let database_type = connection_info.database_type.clone();
        match database_type {
            crate::database::DatabaseType::PostgreSQL
            | crate::database::DatabaseType::MySQL
            | crate::database::DatabaseType::MongoDB
            | crate::database::DatabaseType::Elasticsearch
            | crate::database::DatabaseType::ClickHouse
            | crate::database::DatabaseType::Redis
            | crate::database::DatabaseType::SqlServer
            | crate::database::DatabaseType::Oracle
            | crate::database::DatabaseType::Redshift
            | crate::database::DatabaseType::LibSql
            | crate::database::DatabaseType::InfluxDB => {}
            crate::database::DatabaseType::SQLite
            | crate::database::DatabaseType::Parquet
            | crate::database::DatabaseType::CSV
            | crate::database::DatabaseType::JSON
            | crate::database::DatabaseType::DuckDB => {
                // File-based databases don't use passwords, return original error
                eprintln!("Failed to connect to file-based database");
                return Err(CliError::ConnectionError(
                    "File-based connection failed".to_string(),
                ));
            }
            crate::database::DatabaseType::WhiteDragon => {
                return Err(CliError::ConnectionError(
                    "White Dragon authentication is managed by its reverse proxy; include HTTP Basic credentials in the URL"
                        .to_string(),
                ));
            }
            crate::database::DatabaseType::S3
            | crate::database::DatabaseType::DynamoDB
            | crate::database::DatabaseType::CloudWatchLogs => {}
        }

        let (host, port) = crate::config::secret_address(&connection_info);
        let host = host.as_str();
        let database_name = connection_info.database.as_deref().unwrap_or("");
        let username = connection_info.username.as_deref().unwrap_or("");
        let tls_mode = crate::config::tls_mode_from_options(&connection_info.options);

        // If no password was in the original URL, try looking it up
        if connection_info.password.is_none() {
            debug!("🔍 Looking up a saved password");
            match crate::config::lookup_connection_password(
                &database_type,
                host,
                port,
                database_name,
                username,
                tls_mode.as_deref(),
            ) {
                Some(password) => {
                    debug!("✅ Found a saved password");
                    // Create new URL with password
                    let url_with_password = Self::inject_password_into_url(original_url, &password)
                        .map_err(|e| {
                            CliError::ConnectionError(format!("Failed to inject password: {e}"))
                        })?;
                    let url_with_password =
                        crate::config::strip_password_command_options_from_url(&url_with_password)
                            .map_err(CliError::ConnectionError)?;
                    let url_with_password = crate::config::add_stored_secret_options(
                        &url_with_password,
                        &connection_info,
                    );

                    // Try connection with looked-up password
                    match self
                        .database_from_url_with_explicit_tunnel(
                            &url_with_password,
                            ssh_tunnel_config,
                        )
                        .await
                    {
                        Ok(database) => {
                            debug!("✅ Connection successful with looked-up password");
                            return Ok((database, None));
                        }
                        Err(e) => {
                            debug!(
                                "❌ Connection failed even with looked-up password: {}",
                                redact_error(&e)
                            );
                            // Continue to prompt for password
                        }
                    }
                }
                None => {
                    debug!("🔍 No saved password found");
                }
            }
        }

        // Prompt for password interactively using inquire
        if !prompts_allowed() {
            return Err(prompt_blocked_error(
                "Password entry",
                "Put the password in the URL, save it with \\savepass or an interactive connect, use pgpass/myconf, or use a saved session://.",
            ));
        }
        let prompted_password = inquire::Password::new("🔐 Password:")
            .without_confirmation()
            .prompt()
            .map_err(|e| CliError::ConnectionError(format!("Password input error: {e}")))?;

        // Try connection with prompted password
        let url_with_password = Self::inject_password_into_url(original_url, &prompted_password)
            .map_err(|e| CliError::ConnectionError(format!("Failed to inject password: {e}")))?;
        let url_with_password =
            crate::config::strip_password_command_options_from_url(&url_with_password)
                .map_err(CliError::ConnectionError)?;
        let url_with_password =
            crate::config::add_stored_secret_options(&url_with_password, &connection_info);

        match self
            .database_from_url_with_explicit_tunnel(&url_with_password, ssh_tunnel_config)
            .await
        {
            Ok(database) => {
                debug!("✅ Connection successful with prompted password");

                // Save the password to the secret store (no confirmation prompt).
                // Never to the legacy ~/.dbcrust file.
                match crate::config::save_connection_password(
                    &database_type,
                    host,
                    port,
                    database_name,
                    username,
                    tls_mode.as_deref(),
                    &prompted_password,
                ) {
                    Ok(()) => {
                        // stderr: must not pollute one-shot stdout results
                        eprintln!("✅ Password saved to the secure store");
                    }
                    Err(e) => {
                        // The connection worked; only the save failed
                        eprintln!("Password was not saved: {e}");
                    }
                }

                Ok((database, None))
            }
            Err(e) => {
                self.report_connection_failure(
                    &format!(
                        "❌ Connection failed with provided password: {}",
                        redact_error(&e)
                    ),
                    original_url,
                );
                Err(CliError::ConnectionError(format!(
                    "Authentication failed: {e}"
                )))
            }
        }
    }

    /// Whether a connection error means the server rejected the *credentials*,
    /// the only failure a password lookup or prompt can fix.
    ///
    /// Matches on ASCII-lowercased text, so callers pass the error as written.
    /// Network and authorization failures (`connection refused`, SSH publickey,
    /// table or database privileges, timeouts, DNS/TLS, a bare 403) are not
    /// credential failures and never reach the retry/prompt logic.
    fn is_authentication_error(error_msg: &str) -> bool {
        let msg = error_msg.to_ascii_lowercase();

        // Wording the drivers and servers use for a rejected login.
        const AUTH_PHRASES: &[&str] = &[
            "authentication failed",
            "authentication error",
            "authentication required",
            "auth failed",
            "invalid credentials",
            "invalid username or password",
            "wrong password",
            "invalid password",
            "login incorrect",
            "login failed",
        ];
        if AUTH_PHRASES.iter().any(|phrase| msg.contains(phrase)) {
            return true;
        }

        // Oracle: the connector's own refusal to connect without a password,
        // which is what leads to the saved one and to the prompt
        if msg.contains("oracle needs a password") {
            return true;
        }

        // Redis reply codes, the PostgreSQL SQLSTATE for a bad password and
        // Oracle's for a rejected login (01005: an empty password)
        if ["noauth", "wrongpass", "28p01", "ora-01017", "ora-01005"]
            .iter()
            .any(|code| contains_token(&msg, code))
        {
            return true;
        }

        // MySQL/MariaDB: `1045 (28000): Access denied for user 'u'@'h' (using
        // password: YES)`. The same words with `to database` (1044) are an
        // authorization failure after a successful login.
        if msg.contains("access denied for user")
            && !msg.contains(" to database")
            && !contains_token(&msg, "1044")
            && (msg.contains("using password") || contains_token(&msg, "1045"))
        {
            return true;
        }

        // HTTP: only an explicit 401, never 403 or a bare `unauthorized`.
        msg.contains("401 unauthorized")
            || [
                "http 401",
                "http status 401",
                "status code 401",
                "status: 401",
                "status 401",
            ]
            .iter()
            .any(|prefix| {
                msg.match_indices(prefix)
                    .any(|(at, _)| token_ends_at(&msg, at + prefix.len()))
            })
    }

    /// Inject password into a connection URL
    /// An InfluxDB connection that queries in Flux: a program, not `;`-separated
    /// SQL (a `;` in a comment or string must not cut it).
    fn speaks_flux(info: &ConnectionInfo) -> bool {
        info.database_type == crate::database::DatabaseType::InfluxDB
            && crate::database::InfluxLanguage::from_options(&info.options)
                == crate::database::InfluxLanguage::Flux
    }

    fn inject_password_into_url(
        original_url: &str,
        password: &str,
    ) -> Result<String, url::ParseError> {
        let mut parsed_url = url::Url::parse(original_url)?;
        if matches!(parsed_url.scheme(), "redis+unix" | "unix") {
            // No authority to hold it: the socket URL takes it in the query
            parsed_url.query_pairs_mut().append_pair("pass", password);
            return Ok(parsed_url.to_string());
        }
        dbcrust_core::password_sanitizer::set_url_password(&mut parsed_url, password)?;
        Ok(parsed_url.to_string())
    }

    fn normalize_connection_target(connection_url: &str) -> String {
        if connection_url.contains("://") {
            return connection_url.to_string();
        }

        Self::build_file_url_from_path(connection_url)
            .unwrap_or_else(|| format!("postgres://{connection_url}"))
    }

    /// A bare target that names a path (a separator, `./`, `~/`, a file
    /// extension we open) is never a PostgreSQL host: when it was not
    /// recognised as a file, or the file is not there, say so. `host/db`,
    /// `host:5432/db` and `user@host/db` keep their PostgreSQL meaning.
    fn mistyped_file_target(connection_url: &str, normalized: &str) -> Option<String> {
        if connection_url.contains("://") {
            return None;
        }
        let (path, _) = Self::split_path_and_query(connection_url.trim());
        if Self::detect_file_database_type(path).is_some() {
            // An opened file type: the driver says "File not found"
            return None;
        }
        if !normalized.starts_with("postgres://") || !Self::looks_like_path(path) {
            return None;
        }
        let expanded = expand_tilde(path);
        if Path::new(&expanded).exists() {
            Some(format!(
                "'{path}' is not a file type dbcrust opens ({}); for a PostgreSQL server use a postgres:// URL",
                Self::supported_file_extensions()
            ))
        } else {
            Some(format!("file '{path}' does not exist"))
        }
    }

    /// A bare target is a path when it starts with `./`, `../`, `/`, `~` or a
    /// drive letter, has more than one separator, ends in a file type we open,
    /// or its first part is an existing directory. Anything else with one
    /// separator (`myserver/mydb`, `postgres/app?sslmode=disable`) is the
    /// PostgreSQL `host/database` shorthand, as it always was.
    fn looks_like_path(target: &str) -> bool {
        let target = Self::split_path_and_query(target).0;
        if target.starts_with(['/', '~'])
            || target.starts_with("./")
            || target.starts_with("../")
            || target.starts_with(".\\")
            || target.starts_with("..\\")
        {
            return true;
        }
        let bytes = target.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\')
        {
            return true;
        }
        if target.matches(['/', '\\']).count() > 1 {
            return true;
        }
        if Self::detect_file_database_type(target).is_some() {
            return true;
        }
        match target.find(['/', '\\']) {
            Some(at) => Path::new(&target[..at]).is_dir(),
            None => false,
        }
    }

    /// The ambiguous bare target (`myserver/mydb`: a host and database, or a
    /// path that is not there) a failed PostgreSQL connection is explained
    /// with, when the host did not resolve.
    fn bare_target_hint(&self, message: &str) -> String {
        let guard = self.bare_target.lock().unwrap_or_else(|e| e.into_inner());
        let Some(target) = guard.as_deref() else {
            return message.to_string();
        };
        let lower = message.to_lowercase();
        let unresolved = [
            "failed to lookup address",
            "name or service not known",
            "nodename nor servname",
            "no such host",
            "temporary failure in name resolution",
            "failed to resolve",
            "dns error",
            "no address associated",
        ]
        .iter()
        .any(|marker| lower.contains(marker));
        if unresolved && !message.contains("exists either") {
            format!("{message}\n(No file or directory named '{target}' exists either.)")
        } else {
            message.to_string()
        }
    }

    fn split_path_and_query(input: &str) -> (&str, Option<&str>) {
        match input.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (input, None),
        }
    }

    pub(crate) fn detect_file_database_type(
        path: &str,
    ) -> Option<(DatabaseType, Vec<(&'static str, &'static str)>)> {
        crate::database::detect_file_engine(path)
    }

    fn supported_file_extensions() -> &'static str {
        if cfg!(feature = "duckdb") {
            "*.parquet, *.parq, *.csv, *.tsv, *.json, *.jsonl, *.ndjson, *.sqlite, *.sqlite3, *.db, *.duckdb, *.ddb"
        } else {
            "*.parquet, *.parq, *.csv, *.tsv, *.json, *.jsonl, *.ndjson, *.sqlite, *.sqlite3, *.db"
        }
    }

    fn query_has_parameter(query: Option<&str>, key: &str) -> bool {
        query
            .map(|query| {
                query.split('&').any(|part| {
                    let param_key = part.split_once('=').map(|(k, _)| k).unwrap_or(part);
                    param_key.eq_ignore_ascii_case(key)
                })
            })
            .unwrap_or(false)
    }

    fn append_file_query_parameters(
        mut url: String,
        query: Option<&str>,
        default_params: &[(&'static str, &'static str)],
    ) -> String {
        let mut params = Vec::new();

        if let Some(query) = query.filter(|query| !query.is_empty()) {
            params.push(query.to_string());
        }

        for (key, value) in default_params {
            if !Self::query_has_parameter(query, key) {
                const QUERY_VALUE_ENCODE: &percent_encoding::AsciiSet =
                    &percent_encoding::NON_ALPHANUMERIC
                        .remove(b'-')
                        .remove(b'_')
                        .remove(b'.')
                        .remove(b'~');
                let encoded = percent_encoding::utf8_percent_encode(value, QUERY_VALUE_ENCODE);
                params.push(format!("{key}={encoded}"));
            }
        }

        if !params.is_empty() {
            url.push('?');
            url.push_str(&params.join("&"));
        }

        url
    }

    /// Resolve a user-supplied file path into an absolute, filesystem-resolvable
    /// path string suitable for embedding into a `scheme:///path` URL.
    ///
    /// Why this exists: the `url` crate normalizes dot-segments, so a URL like
    /// `parquet:///./data.parquet` round-trips through `Url::parse` as the
    /// path `/data.parquet` — a *root*-absolute path that no longer points at
    /// the caller's working directory. Downstream code (DataFusion's
    /// object_store layer, and our own `parse_url`) then sees a path that is
    /// syntactically absolute but doesn't exist, registering an empty listing
    /// table (`\d` shows zero columns, `SELECT *` returns nothing).
    ///
    /// Resolving to a true absolute path *before* encoding keeps the URL stable
    /// across the `url` round-trip and makes the resulting `file_path` point at
    /// the real file regardless of the backend's own path handling. This also
    /// expands a leading `~`/`~user` to the home directory for parity with a
    /// shell-style CLI.
    ///
    /// Globs are canonicalized as far as possible (the wildcard characters make
    /// `canonicalize()` fail, so we join the literal portion against cwd and
    /// leave the wildcards intact).
    fn resolve_to_absolute_file_path(path: &str) -> String {
        // Expand a leading tilde (~ or ~user) to the home directory. We only
        // expand when `~` begins a path segment, to avoid mangling file names
        // that legitimately contain a tilde later in the path.
        let expanded = expand_tilde(path);

        let path_obj = Path::new(&expanded);
        if path_obj.is_absolute() {
            return expanded;
        }

        // Choose the resolution strategy based on whether the path is a glob.
        // `canonicalize` collapses `.`/`..`/symlinks but errors on wildcards.
        let is_glob = expanded.contains('*') || expanded.contains('?') || expanded.contains('[');
        if !is_glob {
            if let Ok(abs) = std::fs::canonicalize(&expanded) {
                return crate::database::native_file_path(abs.to_string_lossy().into_owned());
            }
        }

        // Fall back to joining against the current working directory. This still
        // yields an absolute path for relative paths and globs that don't yet
        // exist or that `canonicalize` can't resolve.
        let cwd = match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(_) => return expanded,
        };
        cwd.join(&expanded).to_string_lossy().into_owned()
    }

    fn build_file_url(
        database_type: DatabaseType,
        path: &str,
        query: Option<&str>,
        default_params: &[(&'static str, &'static str)],
    ) -> String {
        // Resolve relative and tilde paths to a true absolute path before
        // encoding. Without this, the `url` crate's dot-segment normalization
        // mangles `scheme:///./relative` into a root-absolute `/relative` path
        // that doesn't exist — the root cause of the v0.31.1 regression where
        // `dbc data.parquet` registered an empty listing table.
        let resolved = Self::resolve_to_absolute_file_path(path);
        // `resolve_to_absolute_file_path` returns an absolute path (leading
        // `/`), so we build `scheme://<absolute path>` — the path's leading
        // slash supplies the third slash expected by `scheme:///`. Strip any
        // additional leading slashes on the resolved path to avoid producing
        // `scheme:////path`, which `Url::parse` treats as a network path.
        let trimmed = resolved.trim_start_matches('/');
        let encoded_path = utf8_percent_encode(trimmed, FILE_PATH_ENCODE_SET).to_string();
        // `sqlite:///x` may fall back to the current directory; a path typed
        // as a path is exactly that file, so SQLite gets the four-slash form
        let slashes = if database_type == DatabaseType::SQLite {
            "////"
        } else {
            "///"
        };
        let url = format!("{}:{slashes}{}", database_type.url_scheme(), encoded_path);

        Self::append_file_query_parameters(url, query, default_params)
    }

    fn build_file_url_from_parts(path: &str, query: Option<&str>) -> Option<String> {
        let trimmed_path = path.trim();
        if trimmed_path.is_empty() {
            return None;
        }

        let (database_type, default_params) = Self::detect_file_database_type(trimmed_path)?;
        Some(Self::build_file_url(
            database_type,
            trimmed_path,
            query,
            &default_params,
        ))
    }

    fn build_file_url_from_path(path_with_query: &str) -> Option<String> {
        let (path, query) = Self::split_path_and_query(path_with_query);
        Self::build_file_url_from_parts(path, query)
    }

    fn normalize_file_scheme_path(raw_path: &str) -> String {
        let decoded = percent_encoding::percent_decode_str(raw_path)
            .decode_utf8_lossy()
            .into_owned();

        if decoded.starts_with("/./") || decoded.starts_with("/../") || decoded.starts_with("//") {
            decoded[1..].to_string()
        } else {
            crate::database::native_file_path(decoded)
        }
    }

    fn compatible_files_in_directory(dir: &Path) -> Result<Vec<(String, PathBuf)>, CliError> {
        let entries = std::fs::read_dir(dir).map_err(|e| {
            CliError::ConnectionError(format!("Failed to read directory '{}': {e}", dir.display()))
        })?;

        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| {
                CliError::ConnectionError(format!(
                    "Failed to read directory entry in '{}': {e}",
                    dir.display()
                ))
            })?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            let path_text = path.to_string_lossy();
            if let Some((database_type, _)) = Self::detect_file_database_type(&path_text)
                // A file this build cannot open is not "compatible"
                .filter(|(database_type, _)| crate::drivers::is_compiled(database_type))
            {
                let file_name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_else(|| path_text.as_ref());
                files.push((
                    format!("{} ({})", file_name, database_type.display_name()),
                    path,
                ));
            }
        }

        files.sort_by_key(|(display, _)| display.to_ascii_lowercase());
        Ok(files)
    }

    fn select_compatible_file(dir: &Path) -> Result<PathBuf, CliError> {
        if !crate::config_editor::can_run_interactive() {
            return Err(CliError::ConnectionError(
                "file:// requires an interactive terminal when no file path is provided"
                    .to_string(),
            ));
        }

        let files = Self::compatible_files_in_directory(dir)?;
        if files.is_empty() {
            return Err(CliError::ConnectionError(format!(
                "No compatible files found in '{}'. Supported extensions: {}",
                dir.display(),
                Self::supported_file_extensions()
            )));
        }

        let options: Vec<String> = files.iter().map(|(display, _)| display.clone()).collect();
        let selected = inquire::Select::new("Select a file to open:", options)
            .prompt()
            .map_err(|e| CliError::ConnectionError(format!("File selection cancelled: {e}")))?;

        files
            .into_iter()
            .find(|(display, _)| display == &selected)
            .map(|(_, path)| path)
            .ok_or_else(|| CliError::ConnectionError("Invalid file selection".to_string()))
    }

    async fn handle_file_url(&mut self, url: &str) -> Result<String, CliError> {
        let after_scheme = url.strip_prefix("file://").unwrap_or("");
        let (raw_path, query) = Self::split_path_and_query(after_scheme);
        let normalized_path = Self::normalize_file_scheme_path(raw_path);

        let selected_path = if normalized_path.trim().is_empty() {
            Self::select_compatible_file(Path::new("."))?
        } else {
            let candidate = PathBuf::from(&normalized_path);
            if candidate.is_dir() {
                Self::select_compatible_file(&candidate)?
            } else {
                candidate
            }
        };

        let selected_path_text = selected_path.to_string_lossy();
        Self::build_file_url_from_parts(&selected_path_text, query).ok_or_else(|| {
            CliError::ConnectionError(format!(
                "Unsupported file extension for '{}'. Supported extensions: {}",
                selected_path.display(),
                Self::supported_file_extensions()
            ))
        })
    }

    pub async fn handle_database_connection(&mut self, args: &Args) -> Result<(), CliError> {
        let connection_url = args.connection_url.clone().ok_or_else(|| {
            CliError::ArgumentError("No database connection specified".to_string())
        })?;
        let explicit_ssh_tunnel_config =
            self.parse_explicit_ssh_tunnel(args.ssh_tunnel.as_deref())?;

        let (database, connection_info) =
            Box::pin(self.open_connection(&connection_url, explicit_ssh_tunnel_config.as_ref()))
                .await?;

        // A Vault connection reports its own success
        let vault = connection_info
            .as_ref()
            .is_some_and(|info| info.options.contains_key("vault_role"));
        self.database = Some(database);
        self.connection_info = connection_info;

        // Show success message — but keep one-shot stdout results-only
        if !vault && !self.run_overrides.one_shot {
            println!("✓ Successfully connected to database");
        }
        Ok(())
    }

    /// Resolve `connection_url` (special schemes, saved sessions, Vault, Docker,
    /// password management) and connect, without touching the active
    /// connection: startup stores the result, `\s <name>` swaps it in only
    /// once this succeeded. The run overrides (`--read-only`, output format,
    /// `\x`) are applied to every kind of connection, and exactly one
    /// sanitized recent connection is recorded after the connection validated.
    ///
    /// An explicit `--ssh-tunnel` wins over the tunnel saved with a session;
    /// host patterns apply when neither is given.
    async fn open_connection(
        &mut self,
        connection_url: &str,
        explicit_ssh_tunnel_config: Option<&crate::config::SSHTunnelConfig>,
    ) -> Result<(Database, Option<ConnectionInfo>), CliError> {
        // Normalize bare targets: known local file extensions open as file-backed
        // connections, everything else keeps the historical PostgreSQL default.
        let full_url_str = Self::normalize_connection_target(connection_url);
        if let Some(message) = Self::mistyped_file_target(connection_url, &full_url_str) {
            return Err(CliError::ConnectionError(message));
        }
        // `a/b` is tried as a PostgreSQL host/database: if the host does not
        // resolve, the error says there is no such file either
        *self.bare_target.lock().unwrap_or_else(|e| e.into_inner()) =
            (!connection_url.contains("://") && full_url_str.starts_with("postgres://"))
                .then(|| connection_url.trim().to_string());

        // Handle different URL schemes
        let (full_url_str, saved_ssh_tunnel) =
            self.handle_special_url_schemes(full_url_str).await?;
        let ssh_tunnel_config = explicit_ssh_tunnel_config.or(saved_ssh_tunnel.as_ref());
        if let Some(message) = crate::database::sqlite_three_slash_not_found(&full_url_str) {
            return Err(CliError::ConnectionError(message));
        }
        // An absolute path that is not there, opened as the file of the same
        // name in the current directory (an entry saved by 0.40.0): say which
        if let Some((absolute, relative)) =
            crate::database::sqlite_three_slash_fallback(&full_url_str)
        {
            self.emit_stderr(&format!(
                "note: {} does not exist; opened {} (the current directory) instead",
                absolute.display(),
                relative.display()
            ));
        }

        // Handle vault URLs
        if full_url_str.starts_with("vault://") {
            let (mut database, connection_info) = self
                .handle_vault_connection(&full_url_str, ssh_tunnel_config)
                .await?;
            database.set_ssh_tunnel_settings(ssh_tunnel_config);
            self.apply_run_overrides(&mut database);

            // Track vault connection in history with vault metadata
            if let Err(e) = self.config.record_connection(
                &full_url_str,
                database.get_database_type(),
                connection_info.as_ref(),
            ) {
                debug!("Failed to add vault connection to history: {}", e);
            }

            return Ok((database, connection_info));
        }

        // Create database connection with password management
        let (mut database, connection_info) = if full_url_str.starts_with("docker://") {
            #[cfg(not(feature = "docker"))]
            return Err(CliError::ConnectionError(
                crate::features::FeatureNotCompiled::Docker.to_string(),
            ));

            #[cfg(feature = "docker")]
            {
                if explicit_ssh_tunnel_config.is_some() {
                    return Err(CliError::ArgumentError(
                        "--ssh-tunnel cannot be combined with docker:// URLs".to_string(),
                    ));
                }

                crate::db::Database::from_docker_url_with_tracking(
                    &full_url_str,
                    Some(self.effective_default_limit()),
                    Some(self.config.expanded_display_default),
                )
                .await
                .map_err(|e| {
                    self.report_connection_failure(
                        &format!("Failed to connect to database: {}", redact_error(&e)),
                        &full_url_str,
                    );
                    CliError::ConnectionError(e.to_string())
                })?
            }
        } else {
            // Try connection with password management and retry logic
            self.connect_with_password_management(&full_url_str, ssh_tunnel_config)
                .await
                .map_err(|e| match e {
                    CliError::ConnectionError(message) => {
                        CliError::ConnectionError(self.bare_target_hint(&message))
                    }
                    other => other,
                })?
        };

        // Track connection in history
        if let Err(e) = self.config.record_connection(
            &full_url_str,
            database.get_database_type(),
            connection_info.as_ref(),
        ) {
            debug!("Failed to add connection to history: {}", e);
        }

        if !full_url_str.starts_with("docker://") {
            database.set_ssh_tunnel_settings(ssh_tunnel_config);
        }
        self.apply_run_overrides(&mut database);

        Ok((database, connection_info))
    }

    /// `sqlite:///shop.db` may have opened `./shop.db`: the recent connection
    /// must name the file that was opened, not the typed text.
    #[cfg(test)]
    fn resolved_sqlite_history_url(url: &str) -> String {
        crate::config::resolved_sqlite_history_url(url)
    }

    /// Apply the per-run settings (`--read-only`, `-o`, expanded display) to a
    /// freshly connected database.
    fn apply_run_overrides(&self, database: &mut Database) {
        database.set_output_format(self.run_overrides.format);
        database.set_explicit_row_limit(self.run_overrides.max_rows.is_some());
        if self.run_overrides.force_expanded {
            database.set_expanded_display(true);
        }
        if self.run_overrides.read_only {
            database.set_read_only(true);
        }
    }

    /// The one-shot run is over: an engine that sent `KILL QUERY` for a
    /// cancelled statement waits for it before the process exits.
    async fn finish_one_shot(&mut self) {
        if let Some(database) = self.database.as_mut() {
            database.close_client().await;
        }
    }

    /// Handle -c/-f command mode (execute sources in command-line order and
    /// exit). Returns the process exit code: non-zero when any command
    /// failed, so scripts chaining `dbcrust ... -c "..." && next-step` can
    /// rely on it.
    async fn handle_command_mode(&mut self, args: &Args) -> Result<i32, CliError> {
        let mut exit_code = 0;
        'sources: for source in args.one_shot_sources() {
            // The run stops at the first failure (with exactly one error
            // object, whichever source failed): a later -c/-f must not run
            // after an earlier one failed, on a session that may be in doubt
            let code = match source {
                crate::cli::OneShotSource::Command(command) => {
                    let command_trimmed = command.trim();

                    if command_trimmed.starts_with('\\') {
                        // Handle backslash commands
                        match self.execute_backslash_command(command_trimmed).await? {
                            CommandModeOutcome::Success => 0,
                            CommandModeOutcome::Failed => 1,
                            CommandModeOutcome::Timeout => EXIT_TIMEOUT,
                            CommandModeOutcome::ReadOnlyViolation => 4,
                            // \q is a clean stop, not an error
                            CommandModeOutcome::Exit => break 'sources,
                            // A failed `\s <name>`: exit code 3 (connection),
                            // nothing may run on the wrong database
                            CommandModeOutcome::Stop => 3,
                        }
                    } else if let Some((name, query_args)) =
                        self.resolve_named_query_for_command_mode(command_trimmed)
                    {
                        // Execute named query
                        match self
                            .execute_named_query_command_mode(name, query_args)
                            .await?
                        {
                            CommandModeOutcome::Success => 0,
                            CommandModeOutcome::Failed => 1,
                            CommandModeOutcome::Timeout => EXIT_TIMEOUT,
                            CommandModeOutcome::ReadOnlyViolation => 4,
                            CommandModeOutcome::Exit => break 'sources,
                            CommandModeOutcome::Stop => 3,
                        }
                    } else {
                        match self.sql_source_code(command_trimmed).await? {
                            Some(code) => code,
                            None => break 'sources,
                        }
                    }
                }
                crate::cli::OneShotSource::File(path) => match std::fs::read_to_string(&path) {
                    Ok(script) => match self.sql_source_code(&script).await? {
                        Some(code) => code,
                        None => break 'sources,
                    },
                    Err(e) => {
                        self.emit_one_shot_error(
                            "file_error",
                            &format!("Error reading SQL file '{path}': {e}"),
                        );
                        1
                    }
                },
            };
            if code != 0 {
                exit_code = code;
                break 'sources;
            }
        }

        Ok(exit_code)
    }

    /// Run a SQL source (`-c` text or a `-f` file) and say how it ended as an
    /// exit code; `None` is a user-initiated abort (`Column selection aborted`),
    /// which stops the run without an error.
    async fn sql_source_code(&mut self, sql: &str) -> Result<Option<i32>, CliError> {
        Ok(Some(match self.execute_sql_batch(sql).await? {
            SqlBatchOutcome::Completed => 0,
            SqlBatchOutcome::Failed => 1,
            SqlBatchOutcome::Timeout => EXIT_TIMEOUT,
            SqlBatchOutcome::ReadOnlyViolation => 4,
            // user-initiated: stop the run, without an error
            SqlBatchOutcome::Aborted => return Ok(None),
        }))
    }

    /// Execute a piped-stdin script (psql-style `dbcrust <url> < file.sql`).
    async fn run_sql_script(&mut self, script: &str) -> Result<i32, CliError> {
        match self.execute_sql_batch(script).await? {
            SqlBatchOutcome::Failed => Ok(1),
            SqlBatchOutcome::Timeout => Ok(EXIT_TIMEOUT),
            SqlBatchOutcome::ReadOnlyViolation => Ok(4),
            SqlBatchOutcome::Completed | SqlBatchOutcome::Aborted => Ok(0),
        }
    }

    /// Execute a pure-SQL batch: psql-style, one batch may carry several
    /// semicolon-separated statements (MongoDB, Elasticsearch, and White
    /// Dragon searches run unsplit because their input is not always SQL).
    /// Stops at the first failing statement. `-f` files and stdin scripts go through
    /// here, so they carry SQL only — no backslash commands, no named
    /// queries.
    async fn execute_sql_batch(&mut self, sql: &str) -> Result<SqlBatchOutcome, CliError> {
        let database = self
            .database
            .as_ref()
            .ok_or_else(|| CliError::CommandError("No database connection".to_string()))?;
        let database_type = database
            .get_connection_info()
            .map(|info| info.database_type.clone());
        let splittable = !matches!(
            database_type,
            Some(
                crate::database::DatabaseType::MongoDB
                    | crate::database::DatabaseType::Elasticsearch
                    | crate::database::DatabaseType::WhiteDragon
            )
        ) && !database
            .get_connection_info()
            .is_some_and(Self::speaks_flux);
        let statements = if database_type == Some(crate::database::DatabaseType::Redis) {
            // Not SQL: one command per line, whatever the quoting
            crate::redis_command::split_script(sql)
        } else if database_type == Some(crate::database::DatabaseType::S3) {
            // Not SQL either: one command per line (a key may contain `;`)
            crate::s3_command::split_script(sql)
        } else if database_type == Some(crate::database::DatabaseType::DynamoDB) {
            // One command per line, or a PartiQL SELECT up to its `;`
            crate::dynamodb_command::split_script(sql)
        } else if database_type == Some(crate::database::DatabaseType::CloudWatchLogs) {
            // One command per line, or a Logs Insights query up to its `;` or a blank line
            crate::cloudwatch_command::split_script(sql)
        } else if splittable {
            crate::sql_buffer::split_script_for(sql, database_type.as_ref())
        } else {
            vec![sql.to_string()]
        };

        for statement in &statements {
            let database = self
                .database
                .as_mut()
                .ok_or_else(|| CliError::CommandError("No database connection".to_string()))?;
            match database
                .execute_query_with_info_no_column_selection(statement)
                .await
            {
                Ok(results_with_info) => {
                    if !results_with_info.data.is_empty() {
                        // One-shot output is printed plain: the pager must
                        // never engage (it would hang piped/agent callers
                        // waiting on a keypress)
                        let format = database.output_format();
                        let database_type = database.get_database_type();
                        let rendered = crate::format::render_query_results_checked(
                            &results_with_info.data,
                            results_with_info.column_info.as_ref(),
                            format,
                            database.is_expanded_display(),
                            &results_with_info.nulls,
                            results_with_info.more_rows,
                        );
                        self.emit_stdout(&rendered.text);
                        // csv has no `truncated`: say it on standard error
                        if rendered.cut && format == crate::cli::OutputFormat::Csv {
                            self.emit_stderr(crate::format::CSV_CUT_WARNING);
                        }
                        if let Some(warning) = crate::format::table_cut_warning(
                            &database_type,
                            format,
                            rendered.cut,
                        ) {
                            self.emit_stderr(warning);
                        }
                    } else if let Some(output) = crate::format::render_empty_result(
                        database.output_format(),
                        &results_with_info.empty_columns,
                        crate::sql_buffer::statement_may_return_rows(statement),
                    ) {
                        // A result set with no row still has its columns
                        self.emit_stdout(&output);
                    }
                }
                Err(e) => {
                    let message = e.to_string();
                    // Check if this is a column selection abort
                    if message.contains("Column selection aborted") {
                        return Ok(SqlBatchOutcome::Aborted);
                    }
                    if crate::safety::is_read_only_violation_message(&message) {
                        self.emit_one_shot_error("read_only_violation", &message);
                        return Ok(SqlBatchOutcome::ReadOnlyViolation);
                    }
                    // A statement that ran past --timeout is its own outcome: the
                    // `timeout` error code and exit 124, whatever the engine
                    if let Some(crate::database::DatabaseError::Timeout(_)) =
                        e.downcast_ref::<crate::database::DatabaseError>()
                    {
                        self.emit_one_shot_error(
                            "timeout",
                            &format!("Error executing query: {message}"),
                        );
                        return Ok(SqlBatchOutcome::Timeout);
                    }
                    self.emit_one_shot_error(
                        "query_error",
                        &format!("Error executing query: {message}"),
                    );
                    // Stop the batch at the first failing statement
                    return Ok(SqlBatchOutcome::Failed);
                }
            }
        }

        Ok(SqlBatchOutcome::Completed)
    }

    /// Check if input matches a named query in command mode (non-interactive).
    fn resolve_named_query_for_command_mode(&self, input: &str) -> Option<(String, Vec<String>)> {
        let database = self.database.as_ref()?;
        let db_type = database
            .get_connection_info()
            .map(|info| info.database_type.clone());
        let session_id = SessionId::from_database(database).map(|sid| sid.identifier);
        resolve_named_query(input, &self.config, db_type.as_ref(), session_id.as_deref())
    }

    /// Execute a named query in command mode (non-interactive).
    async fn execute_named_query_command_mode(
        &mut self,
        name: String,
        args: Vec<String>,
    ) -> Result<CommandModeOutcome, CliError> {
        let command = Command::ExecuteNamedQuery { name, args };

        let database = self
            .database
            .take()
            .ok_or_else(|| CliError::CommandError("No database connection".to_string()))?;

        let db_arc = Arc::new(Mutex::new(database));
        let mut last_script = String::new();
        let interrupt_flag = Arc::new(AtomicBool::new(false));

        let (username, db_name) = {
            let db_guard = db_arc.lock().unwrap();
            (
                db_guard.get_username().to_string(),
                db_guard.get_current_db(),
            )
        };
        let mut prompt = DbPrompt::with_config(
            username,
            db_name,
            self.config.multiline_prompt_indicator.clone(),
        );

        let outcome = match command
            .execute(
                &db_arc,
                &mut self.config,
                &mut last_script,
                &interrupt_flag,
                &mut prompt,
            )
            .await
        {
            Ok(CommandResult::Output(output)) => {
                // Plain print: no pager in one-shot mode
                self.emit_command_output(&output, true);
                CommandModeOutcome::Success
            }
            Ok(CommandResult::Error(error)) => {
                self.emit_one_shot_error("command_error", &format!("Named query error: {error}"));
                CommandModeOutcome::Failed
            }
            Ok(CommandResult::Timeout(error)) => {
                self.emit_one_shot_error("timeout", &error);
                CommandModeOutcome::Timeout
            }
            Ok(CommandResult::ReadOnlyViolation(error)) => {
                self.emit_one_shot_error("read_only_violation", &error);
                CommandModeOutcome::ReadOnlyViolation
            }
            Err(e) => {
                self.emit_one_shot_error(
                    "command_error",
                    &format!("Error executing named query: {e}"),
                );
                CommandModeOutcome::Failed
            }
            Ok(CommandResult::Exit) => CommandModeOutcome::Exit,
            Ok(CommandResult::Continue) => CommandModeOutcome::Success,
            // A named query never switches connection
            Ok(CommandResult::ConnectSession(_)) => {
                self.emit_one_shot_error(
                    "command_error",
                    "Named query error: unexpected session switch",
                );
                CommandModeOutcome::Failed
            }
        };

        // Restore database reference
        let updated_db = Arc::try_unwrap(db_arc)
            .map_err(|_| CliError::CommandError("Failed to unwrap database Arc".to_string()))?
            .into_inner()
            .map_err(|_| CliError::CommandError("Failed to unwrap database Mutex".to_string()))?;

        self.database = Some(updated_db);
        Ok(outcome)
    }

    /// Switch the live connection to the saved session `name` (`\s <name>`),
    /// for one-shot and interactive mode alike.
    ///
    /// The candidate is opened first, through the same path as startup, with the
    /// current `self.config` (interactive callers synchronise it with their
    /// shared config around this call). Only when it is connected and validated
    /// is it swapped into `db_arc`; on any error the old connection, prompt,
    /// pending script and AI state are untouched. `--read-only` keeps applying,
    /// also when it was turned on at runtime. The old database (and its SSH
    /// tunnel) is dropped outside the lock.
    async fn switch_session(
        &mut self,
        name: &str,
        db_arc: &Arc<Mutex<Database>>,
        last_script: &mut String,
        prompt: &mut DbPrompt,
    ) -> Result<SwitchOutcome, CliError> {
        // A Ctrl-C'd query leaves the process-wide flag set; connecting to
        // libSQL or Redis polls it and would fail at once. A Ctrl-C during the
        // switch itself sets it again and is still honoured.
        crate::database::interrupt_flag().store(false, std::sync::atomic::Ordering::SeqCst);

        // The candidate is opened before the old connection is dropped (so a
        // failed switch keeps it), which would open an embedded DuckDB file
        // twice in one process: two engine instances on one file, which the
        // engine refuses (or, worse, shares unlocked). Staying put is the
        // switch the user asked for.
        if self.names_the_open_duckdb_file(name, db_arc) {
            return Ok(SwitchOutcome::AlreadyConnected);
        }

        // `--read-only` is published process-wide at startup, before any driver
        // is built, so the candidate is hardened while connecting; a stricter
        // state of the live connection is carried over on top of it
        let was_read_only = db_arc.lock().unwrap().is_read_only();

        // Never inherit the previous connection's tunnel: the session brings its
        // own (or none)
        let (mut candidate, connection_info) =
            Box::pin(self.open_connection(&format!("session://{name}"), None)).await?;
        if was_read_only {
            candidate.set_read_only(true);
        }
        // The user's display toggles (`\x`, `\e`, `\ev`, `\cs`, …) belong to the
        // session at the keyboard, not to one connection
        candidate.carry_display_state_from(&db_arc.lock().unwrap());

        let username = candidate.get_username().to_string();
        let db_name = candidate.get_current_db();
        let previous = {
            let mut guard = db_arc.lock().unwrap();
            std::mem::replace(&mut *guard, candidate)
        };
        drop(previous);

        self.connection_info = connection_info;
        *prompt = DbPrompt::with_config(
            username,
            db_name,
            self.config.multiline_prompt_indicator.clone(),
        );
        last_script.clear();
        #[cfg(feature = "ai")]
        {
            self.ai_conversation.clear();
            self.agentic_conversation.clear();
            // Same database name on another server must not reuse the schema
            self.ai_schema_cache = None;
        }
        Ok(SwitchOutcome::Switched)
    }

    /// Whether saved session `name` is the DuckDB file the live connection
    /// already has open (see [`opens_the_same_duckdb_file`]).
    fn names_the_open_duckdb_file(&self, name: &str, db_arc: &Arc<Mutex<Database>>) -> bool {
        let Some(candidate) = self
            .config
            .get_session(name)
            .and_then(|session| session.reconstruct_connection_url().ok())
            .and_then(|url| ConnectionInfo::parse_url(&url).ok())
        else {
            return false;
        };
        db_arc
            .lock()
            .unwrap()
            .get_connection_info()
            .is_some_and(|current| opens_the_same_duckdb_file(current, &candidate))
    }

    /// Execute a backslash command using the new type-safe command system
    async fn execute_backslash_command(
        &mut self,
        command_str: &str,
    ) -> Result<CommandModeOutcome, CliError> {
        // Parse string command into typed Command enum. A command that does
        // not parse is a failed command like any other: the error object under
        // -o json|jsonl, exit 1, and stdout untouched.
        let command = match CommandParser::parse(command_str) {
            Ok(command) => command,
            Err(e) => {
                self.emit_one_shot_error("command_error", &format!("Command parsing failed: {e}"));
                return Ok(CommandModeOutcome::Failed);
            }
        };

        // Command mode (-c) must never open the interactive menu: a bare
        // \config falls back to the read-only summary.
        let command = if command == Command::ConfigMenu {
            Command::ShowConfig
        } else {
            command
        };

        let is_session_switch = matches!(command, Command::ConnectSession { .. });
        let prints_data = command.prints_data();

        let database = self
            .database
            .take()
            .ok_or_else(|| CliError::CommandError("No database connection".to_string()))?;

        let db_arc = Arc::new(Mutex::new(database));
        let mut last_script = String::new();
        let interrupt_flag = Arc::new(AtomicBool::new(false));

        // Create prompt
        let (username, db_name) = {
            let db_guard = db_arc.lock().unwrap();
            (
                db_guard.get_username().to_string(),
                db_guard.get_current_db(),
            )
        };
        let mut prompt = DbPrompt::with_config(
            username,
            db_name,
            self.config.multiline_prompt_indicator.clone(),
        );

        // Execute the typed command using the CommandExecutor trait
        let outcome = match command
            .execute(
                &db_arc,
                &mut self.config,
                &mut last_script,
                &interrupt_flag,
                &mut prompt,
            )
            .await
        {
            // \q in -c mode is a clean stop (it used to exit 1), and the
            // database must still be restored below before returning
            Ok(CommandResult::Exit) => CommandModeOutcome::Exit,
            Ok(CommandResult::Continue) => CommandModeOutcome::Success,
            Ok(CommandResult::Output(output)) => {
                self.emit_command_output(&output, prints_data);
                CommandModeOutcome::Success
            }
            Ok(CommandResult::Timeout(error)) => {
                self.emit_one_shot_error("timeout", &error);
                CommandModeOutcome::Timeout
            }
            Ok(CommandResult::ReadOnlyViolation(error)) => {
                self.emit_one_shot_error("read_only_violation", &error);
                CommandModeOutcome::ReadOnlyViolation
            }
            Ok(CommandResult::Error(error)) => {
                // A switch that did not happen (unknown session) must stop the
                // run like one that failed: the next source would otherwise
                // run on the wrong database, and a JSON consumer gets the same
                // connection_error object
                if is_session_switch {
                    self.emit_one_shot_error("connection_error", &error);
                    CommandModeOutcome::Stop
                } else {
                    self.emit_one_shot_error("command_error", &error);
                    CommandModeOutcome::Failed
                }
            }
            Ok(CommandResult::ConnectSession(name)) => {
                // The old database stays in `db_arc` until the candidate is
                // connected; it is restored below whatever happens here
                // Boxed: connecting is a very large future, and a debug build
                // would otherwise keep it in this frame (stack overflow)
                match Box::pin(self.switch_session(&name, &db_arc, &mut last_script, &mut prompt))
                    .await
                {
                    Ok(SwitchOutcome::Switched) => {
                        // stderr: stdout carries results only
                        eprintln!("Connected to session '{name}'.");
                        CommandModeOutcome::Success
                    }
                    Ok(SwitchOutcome::AlreadyConnected) => {
                        eprintln!("{}", already_connected_text(&name));
                        CommandModeOutcome::Success
                    }
                    Err(e) => {
                        self.emit_one_shot_error(
                            "connection_error",
                            &format!("Failed to switch to session '{name}': {e}"),
                        );
                        CommandModeOutcome::Stop
                    }
                }
            }
            Err(e) => {
                self.emit_one_shot_error("command_error", &e.to_string());
                CommandModeOutcome::Failed
            }
        };

        // Update database reference
        let updated_db = Arc::try_unwrap(db_arc)
            .map_err(|_| CliError::CommandError("Failed to unwrap database Arc".to_string()))?
            .into_inner()
            .map_err(|_| CliError::CommandError("Failed to unwrap database Mutex".to_string()))?;

        self.database = Some(updated_db);
        Ok(outcome)
    }

    /// The history for the database `db_arc` currently holds: per-connection
    /// when enabled, so it follows `\s <name>` switches.
    fn build_history(&self, db_arc: &Arc<Mutex<Database>>) -> Box<dyn reedline::History> {
        use reedline::FileBackedHistory;
        match SessionHistoryManager::new(&self.config) {
            Ok(mut history_manager) => {
                // Try to generate session ID from database connection
                let session_id = {
                    let db_guard = db_arc.lock().unwrap();
                    SessionId::from_database(&db_guard)
                };

                if let Some(session_id) = session_id {
                    debug!(
                        "Using session-based history for: {}",
                        session_id.display_name
                    );
                    history_manager.get_session_history(&session_id)
                } else {
                    debug!("No session info available, using default history");
                    history_manager.get_default_history()
                }
            }
            Err(e) => {
                debug!(
                    "Failed to create session history manager: {}, using fallback history",
                    e
                );
                // Fallback to default history creation
                let history_path = crate::config::Config::get_config_dir()
                    .map(|dir| dir.join("history"))
                    .unwrap_or_else(|_| {
                        dirs::home_dir()
                            .expect("Could not determine home directory")
                            .join(".dbcrust_history")
                    });
                Box::new(
                    FileBackedHistory::with_file(
                        crate::history_manager::HISTORY_CAPACITY,
                        history_path,
                    )
                    .unwrap_or_else(|_| FileBackedHistory::default()),
                )
            }
        }
    }

    /// After `\s <name>`: history and completion belong to the connection, so
    /// reopen them for the new one. This run's commands are flushed to the old
    /// history file first; otherwise they would be missing when the new history
    /// is the same file (switching to the same connection again) and
    /// reachable only after the next sync.
    fn reopen_for_switched_connection(
        &self,
        mut line_editor: reedline::Reedline,
        db_arc: &Arc<Mutex<Database>>,
        config_arc: &Arc<Mutex<DbCrustConfig>>,
        full_line_buffer: &Arc<Mutex<Option<String>>>,
    ) -> reedline::Reedline {
        if let Err(e) = line_editor.sync_history() {
            debug!("Could not flush the history before switching: {e}");
        }
        line_editor
            .with_history(self.build_history(db_arc))
            .with_completer(self.build_completer(db_arc, config_arc, full_line_buffer))
            .with_validator(Self::build_validator(db_arc))
    }

    /// When Enter submits: it depends on how the connected engine ends a
    /// statement.
    fn build_validator(db_arc: &Arc<Mutex<Database>>) -> Box<dyn reedline::Validator> {
        let oracle = db_arc
            .lock()
            .unwrap()
            .get_connection_info()
            .is_some_and(|info| info.database_type == crate::database::DatabaseType::Oracle);
        if oracle {
            Box::new(crate::sql_validator::OracleValidator)
        } else {
            Box::new(crate::sql_buffer::SqlValidator)
        }
    }

    /// The SQL completer over the database `db_arc` currently holds (a fresh
    /// metadata cache), or none when autocomplete is off.
    fn build_completer(
        &self,
        db_arc: &Arc<Mutex<Database>>,
        config_arc: &Arc<Mutex<DbCrustConfig>>,
        full_line_buffer: &Arc<Mutex<Option<String>>>,
    ) -> Box<dyn reedline::Completer> {
        if self.config.autocomplete_enabled {
            Box::new(SqlCompleter::new_with_line_buffer(
                db_arc.clone(),
                config_arc.clone(),
                full_line_buffer.clone(),
            ))
        } else {
            Box::new(NoopCompleter {})
        }
    }

    /// Run interactive mode - core interactive logic
    /// Install a process-wide SIGINT handler that flags query cancellation
    /// instead of killing the CLI. At the prompt, reedline owns the terminal
    /// in raw mode, so Ctrl-C arrives as a key event and never reaches this
    /// handler; while a query is executing (cooked mode) it lands here and
    /// the database clients cancel server-side.
    fn install_interrupt_handler() {
        static INSTALLED: AtomicBool = AtomicBool::new(false);
        if INSTALLED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let flag = crate::database::interrupt_flag();
        tokio::spawn(async move {
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    break;
                }
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                eprintln!("\nCancel request sent…");
            }
        });
    }

    // The std-Mutex config guard is intentionally held across command
    // execution awaits (Command::execute needs &mut Config); the REPL is
    // single-task so this cannot deadlock across tasks.
    #[allow(clippy::await_holding_lock)]
    pub async fn run_interactive_mode(&mut self) -> Result<(), CliError> {
        use crate::highlighter::SqlHighlighter;
        use reedline::{Reedline, Signal};

        let database = self
            .database
            .take()
            .ok_or_else(|| CliError::CommandError("No database connection".to_string()))?;

        // Show banner if config allows it
        if self.config.show_banner {
            Self::print_banner(&self.config);
        }

        let db_arc = Arc::new(Mutex::new(database));
        let config_arc = Arc::new(Mutex::new(self.config.clone()));
        let mut last_script = String::new();
        // The process-wide flag: the Ctrl-C handler sets it, the database
        // clients poll it to cancel the running statement server-side
        let interrupt_flag = crate::database::interrupt_flag();
        interrupt_flag.store(false, std::sync::atomic::Ordering::SeqCst);
        Self::install_interrupt_handler();

        // Create prompt
        let (username, db_name) = {
            let db_guard = db_arc.lock().unwrap();
            (
                db_guard.get_username().to_string(),
                db_guard.get_current_db(),
            )
        };

        let mut prompt = DbPrompt::with_config(
            username.clone(),
            db_name.clone(),
            self.config.multiline_prompt_indicator.clone(),
        );

        // Create shared state for full line buffer access
        let full_line_buffer = Arc::new(Mutex::new(None::<String>));

        // Create highlighter for SQL syntax
        let highlighter = SqlHighlighter::new(full_line_buffer.clone());

        // Set up reedline components exactly as in the working version
        use reedline::{
            ColumnarMenu, DefaultHinter, Emacs, KeyCode, KeyModifiers, MenuBuilder, ReedlineEvent,
            ReedlineMenu, default_emacs_keybindings,
        };

        // Set up completion menu
        let completion_menu = Box::new(ColumnarMenu::default().with_name("completion_menu"));

        // Set up keybindings (this enables Tab completion!)
        let mut keybindings = default_emacs_keybindings();
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu("completion_menu".to_string()),
                ReedlineEvent::MenuNext,
            ]),
        );

        // Add Shift+Tab for navigating up through suggestions
        keybindings.add_binding(
            KeyModifiers::SHIFT,
            KeyCode::BackTab,
            ReedlineEvent::MenuPrevious,
        );

        let edit_mode = Box::new(Emacs::new(keybindings));

        // Set up hinter
        let hinter = Box::new(
            DefaultHinter::default().with_style(Style::new().italic().fg(Color::LightGray)),
        );

        // Set up session-based history
        let history = self.build_history(&db_arc);

        // Create completer and editor with full configuration
        let completer = self.build_completer(&db_arc, &config_arc, &full_line_buffer);

        let mut line_editor = Reedline::create()
            .use_bracketed_paste(true) // Enable bracketed paste for multi-line pasted content
            .with_completer(completer)
            .with_edit_mode(edit_mode)
            .with_menu(ReedlineMenu::EngineCompleter(completion_menu))
            .with_hinter(hinter)
            .with_highlighter(Box::new(highlighter))
            // Enter inserts a newline instead of submitting while a string,
            // dollar-quote, or block comment is still open
            .with_validator(Self::build_validator(&db_arc))
            .with_history(history);

        println!("Connected! Type \\h for help or \\q to quit.");

        // Main interactive loop
        loop {
            let sig = line_editor
                .read_line(&prompt)
                .map_err(|e| CliError::CommandError(format!("Read line error: {e}")))?;

            // A completion lookup that timed out while typing: say so now that
            // the line editor has given the terminal back
            if let Some(hint) = crate::completion::take_slow_catalog_hint() {
                eprintln!("{hint}");
            }

            match sig {
                Signal::Success(buffer) => {
                    let line = buffer.trim();

                    // If empty input but we have a pending script (from \ed or
                    // \i), execute it ONCE. The buffer is cleared afterwards:
                    // leaving it armed meant every reflexive Enter on an empty
                    // prompt silently re-ran the script — disastrous for DML.
                    if line.is_empty() {
                        if !last_script.is_empty() {
                            println!(
                                "Executing last script ({} lines)...",
                                last_script.lines().count()
                            );
                            let script = std::mem::take(&mut last_script);
                            match self
                                .execute_sql_interactive(
                                    &script,
                                    &db_arc,
                                    &config_arc,
                                    &interrupt_flag,
                                )
                                .await
                            {
                                Ok(_) => {}
                                Err(e) => {
                                    eprintln!("SQL error: {e}");
                                }
                            }
                        }
                        continue;
                    }

                    // Handle AI agentic investigation prefix (???). Must be checked
                    // BEFORE ?? — "???x".strip_prefix("??") would also match.
                    if let Some(nl) = line.strip_prefix("???") {
                        let nl = nl.trim();
                        if nl.is_empty() {
                            eprintln!("Usage: ??? <question to investigate>");
                            continue;
                        }
                        #[cfg(feature = "ai")]
                        match self
                            .handle_ai_agentic(nl, &db_arc, &config_arc, &interrupt_flag)
                            .await
                        {
                            Ok(()) => {}
                            Err(e) => {
                                eprintln!("AI error: {e}");
                            }
                        }
                        #[cfg(not(feature = "ai"))]
                        eprintln!("{}", crate::features::FeatureNotCompiled::Ai);
                        continue;
                    }

                    // Handle AI text-to-SQL prefix (??)
                    if let Some(nl) = line.strip_prefix("??") {
                        let nl = nl.trim();
                        if nl.is_empty() {
                            eprintln!("Usage: ?? <describe what you want in natural language>");
                            continue;
                        }
                        #[cfg(feature = "ai")]
                        match self
                            .handle_ai_text_to_sql(nl, &db_arc, &config_arc, &interrupt_flag)
                            .await
                        {
                            Ok(()) => {}
                            Err(e) => {
                                eprintln!("AI error: {e}");
                            }
                        }
                        #[cfg(not(feature = "ai"))]
                        eprintln!("{}", crate::features::FeatureNotCompiled::Ai);
                        continue;
                    }

                    // Handle backslash commands
                    if line.starts_with('\\') {
                        match self
                            .execute_backslash_command_interactive(
                                line,
                                &db_arc,
                                &config_arc,
                                &mut last_script,
                                &interrupt_flag,
                                &mut prompt,
                            )
                            .await
                        {
                            Ok(InteractiveOutcome::Exit) => break,
                            Ok(InteractiveOutcome::Switched) => {
                                line_editor = self.reopen_for_switched_connection(
                                    line_editor,
                                    &db_arc,
                                    &config_arc,
                                    &full_line_buffer,
                                );
                            }
                            Ok(InteractiveOutcome::Continue) => {}
                            Err(e) => {
                                eprintln!("Command error: {e}");
                            }
                        }
                        continue;
                    }

                    // Try named query auto-detection before SQL execution
                    {
                        let (db_type, session_id) = {
                            let db = db_arc.lock().unwrap();
                            let db_type = db
                                .get_connection_info()
                                .map(|info| info.database_type.clone());
                            let session_id =
                                SessionId::from_database(&db).map(|sid| sid.identifier);
                            (db_type, session_id)
                        };
                        let resolved = {
                            let config = config_arc.lock().unwrap();
                            resolve_named_query(
                                line,
                                &config,
                                db_type.as_ref(),
                                session_id.as_deref(),
                            )
                        };
                        if let Some((name, args)) = resolved {
                            let command = Command::ExecuteNamedQuery { name, args };
                            #[allow(clippy::await_holding_lock)]
                            match command
                                .execute(
                                    &db_arc,
                                    &mut config_arc.lock().unwrap(),
                                    &mut last_script,
                                    &interrupt_flag,
                                    &mut prompt,
                                )
                                .await
                            {
                                Ok(CommandResult::Output(output)) => {
                                    println!("{output}");
                                }
                                Ok(
                                    CommandResult::Error(error)
                                    | CommandResult::Timeout(error)
                                    | CommandResult::ReadOnlyViolation(error),
                                ) => {
                                    eprintln!("Named query error: {error}");
                                }
                                Err(e) => {
                                    eprintln!("Error executing named query: {e}");
                                }
                                Ok(CommandResult::Exit | CommandResult::Continue) => {}
                                // A named query only runs SQL and never answers
                                // with a switch; if that ever changes it must
                                // not be dropped silently
                                Ok(CommandResult::ConnectSession(_)) => {
                                    eprintln!("Named query error: unexpected session switch");
                                }
                            }
                            continue;
                        }
                    }

                    // Handle SQL queries (reedline handles multiline with Alt+Enter automatically)
                    match self
                        .execute_sql_interactive(line, &db_arc, &config_arc, &interrupt_flag)
                        .await
                    {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("SQL error: {e}");
                        }
                    }
                }
                Signal::CtrlC => {
                    // Handle interrupt - just continue to next prompt
                    println!("^C");
                    continue;
                }
                Signal::CtrlD => {
                    // Exit on Ctrl+D
                    println!("Goodbye!");
                    break;
                }
                _ => {
                    // Handle any other signals (e.g., ExternalBreak)
                    continue;
                }
            }
        }

        // Update database reference
        match Arc::try_unwrap(db_arc) {
            Ok(mutex) => match mutex.into_inner() {
                Ok(updated_db) => {
                    self.database = Some(updated_db);
                }
                Err(_) => {
                    debug!("Failed to unwrap database mutex");
                }
            },
            Err(_) => {
                debug!("Failed to unwrap database Arc");
            }
        }

        // Update config reference to persist changes from command execution
        match Arc::try_unwrap(config_arc) {
            Ok(mutex) => match mutex.into_inner() {
                Ok(updated_config) => {
                    self.config = updated_config;
                }
                Err(_) => {
                    debug!("Failed to unwrap config mutex");
                }
            },
            Err(_) => {
                debug!("Failed to unwrap config Arc");
            }
        }

        Ok(())
    }

    /// Execute backslash command in interactive mode - returns whether to exit
    #[allow(clippy::await_holding_lock)]
    async fn execute_backslash_command_interactive(
        &mut self,
        command_str: &str,
        db_arc: &Arc<Mutex<Database>>,
        config_arc: &Arc<Mutex<DbCrustConfig>>,
        last_script: &mut String,
        interrupt_flag: &Arc<AtomicBool>,
        prompt: &mut DbPrompt,
    ) -> Result<InteractiveOutcome, CliError> {
        // Parse string command into typed Command enum
        let command = CommandParser::parse(command_str)
            .map_err(|e| CliError::CommandError(format!("Command parsing failed: {e}")))?;

        // Execute the typed command using the CommandExecutor trait
        // Note: config lock is held across await, but this is necessary to ensure
        // mutable config access is synchronized during command execution.
        // The guard must be dropped BEFORE the match arms run: a guard created
        // in the match scrutinee lives until the end of the whole match, and
        // the AI handlers below re-lock the config — instant deadlock on
        // \ai setup / \ai model otherwise.
        #[allow(clippy::await_holding_lock)]
        let result = {
            let mut config_guard = config_arc.lock().unwrap();
            command
                .execute(
                    db_arc,
                    &mut config_guard,
                    last_script,
                    interrupt_flag,
                    prompt,
                )
                .await
        };

        match result {
            Ok(CommandResult::Exit) => Ok(InteractiveOutcome::Exit),
            Ok(CommandResult::Continue) => Ok(InteractiveOutcome::Continue),
            Ok(CommandResult::ConnectSession(name)) => {
                // No config guard is held here: connecting authenticates,
                // prompts and opens tunnels. The shared config is lent to the
                // switch (it is the live one, with sessions saved in this run)
                // and written back with the recent connection it recorded.
                self.config = config_arc.lock().unwrap().clone();
                let switched = self
                    .switch_session(&name, db_arc, last_script, prompt)
                    .await;
                *config_arc.lock().unwrap() = self.config.clone();
                match switched {
                    Ok(SwitchOutcome::Switched) => {
                        println!("Connected to session '{name}'.");
                        Ok(InteractiveOutcome::Switched)
                    }
                    Ok(SwitchOutcome::AlreadyConnected) => {
                        println!("{}", already_connected_text(&name));
                        Ok(InteractiveOutcome::Continue)
                    }
                    Err(e) => {
                        eprintln!(
                            "Failed to switch to session '{name}': {}",
                            redact_text(&e.to_string())
                        );
                        eprintln!("Staying on the current connection.");
                        Ok(InteractiveOutcome::Continue)
                    }
                }
            }
            Ok(CommandResult::Output(output)) => {
                // Handle AI interactive commands that need special handling
                // (a build without the `ai` feature never produces these)
                #[cfg(feature = "ai")]
                if output == "__AI_SETUP__" {
                    self.handle_ai_setup(config_arc).await;
                    return Ok(InteractiveOutcome::Continue);
                } else if output == "__AI_CLEAR_HISTORY__" {
                    self.ai_conversation.clear();
                    self.agentic_conversation.clear();
                    // Also drop the cached schema context so the next ?? rebuilds it
                    // (e.g. after a DDL change the user wants reflected).
                    self.ai_schema_cache = None;
                    println!("AI conversation history cleared.");
                    return Ok(InteractiveOutcome::Continue);
                } else if output == "__AI_LOGIN__" {
                    self.handle_ai_login(config_arc).await;
                    return Ok(InteractiveOutcome::Continue);
                } else if let Some(arg) = output.strip_prefix("__AI_PROVIDER__") {
                    self.handle_ai_select_provider(arg, config_arc).await;
                    return Ok(InteractiveOutcome::Continue);
                } else if let Some(arg) = output.strip_prefix("__AI_MODEL__") {
                    self.handle_ai_select_model(arg, config_arc, db_arc).await;
                    return Ok(InteractiveOutcome::Continue);
                }
                println!("{output}");
                Ok(InteractiveOutcome::Continue)
            }
            Ok(
                CommandResult::Error(error)
                | CommandResult::Timeout(error)
                | CommandResult::ReadOnlyViolation(error),
            ) => {
                eprintln!("Command error: {error}");
                Ok(InteractiveOutcome::Continue)
            }
            Err(e) => {
                eprintln!("Error executing command: {e}");
                Ok(InteractiveOutcome::Continue)
            }
        }
    }

    /// Execute SQL query in interactive mode
    #[allow(clippy::await_holding_lock)]
    /// Execute a (possibly multi-statement) SQL buffer, statement by
    /// statement. Multi-statement buffers (pasted scripts, `\i` files)
    /// previously went to the driver as one string and failed in the
    /// prepared-statement path.
    async fn execute_sql_interactive(
        &mut self,
        sql: &str,
        db_arc: &Arc<Mutex<Database>>,
        config_arc: &Arc<Mutex<DbCrustConfig>>,
        interrupt_flag: &Arc<AtomicBool>,
    ) -> Result<(), CliError> {
        // Mongo/ES/White Dragon input is not necessarily SQL — never split it
        // on semicolons that may belong to a native query or JSON request.
        let (database_type, flux) = {
            let db_guard = db_arc.lock().unwrap();
            let info = db_guard.get_connection_info();
            (
                info.map(|info| info.database_type.clone()),
                info.is_some_and(Self::speaks_flux),
            )
        };
        let splittable = !flux
            && !matches!(
                database_type,
                Some(
                    crate::database::DatabaseType::MongoDB
                        | crate::database::DatabaseType::Elasticsearch
                        | crate::database::DatabaseType::WhiteDragon
                )
            );

        let statements = if database_type == Some(crate::database::DatabaseType::Redis) {
            // Not SQL: one command per line, whatever the quoting
            crate::redis_command::split_script(sql)
        } else if database_type == Some(crate::database::DatabaseType::S3) {
            // Not SQL either: one command per line (a key may contain `;`)
            crate::s3_command::split_script(sql)
        } else if database_type == Some(crate::database::DatabaseType::DynamoDB) {
            // One command per line, or a PartiQL SELECT up to its `;`
            crate::dynamodb_command::split_script(sql)
        } else if database_type == Some(crate::database::DatabaseType::CloudWatchLogs) {
            // One command per line, or a Logs Insights query up to its `;` or a blank line
            crate::cloudwatch_command::split_script(sql)
        } else if splittable {
            crate::sql_buffer::split_script_for(sql, database_type.as_ref())
        } else {
            vec![sql.to_string()]
        };

        // The one write check of saved-query calls, before anything is sent:
        // interactive input only (`-c`/`-f` never read saved queries, so a
        // script does not change meaning with the queries on this machine).
        if let Some(name) = {
            let session_id =
                SessionId::from_database(&db_arc.lock().unwrap()).map(|sid| sid.identifier);
            let config = config_arc.lock().unwrap();
            glued_saved_call(
                &statements,
                &config,
                database_type.as_ref(),
                session_id.as_deref(),
            )
        } {
            return Err(CliError::CommandError(
                dbcrust_core::named_query::glued_call_message(&name),
            ));
        }

        let total = statements.len();
        for (idx, statement) in statements.iter().enumerate() {
            // Fresh cancellation state for each statement
            interrupt_flag.store(false, std::sync::atomic::Ordering::SeqCst);

            if let Err(e) = self
                .execute_single_statement_interactive(statement, db_arc, interrupt_flag)
                .await
            {
                // Stop the batch at the first failure and say where
                if total > 1 {
                    return Err(CliError::CommandError(format!(
                        "statement {} of {}: {}",
                        idx + 1,
                        total,
                        e
                    )));
                }
                return Err(e);
            }

            // A cancelled statement also cancels the rest of the batch
            if interrupt_flag.load(std::sync::atomic::Ordering::SeqCst) && idx + 1 < total {
                eprintln!("Skipping {} remaining statement(s)", total - idx - 1);
                break;
            }
        }

        Ok(())
    }

    // Lock intentionally held across the await: the REPL is single-task and
    // query execution needs exclusive Database access for its duration
    #[allow(clippy::await_holding_lock)]
    async fn execute_single_statement_interactive(
        &mut self,
        sql: &str,
        db_arc: &Arc<Mutex<Database>>,
        interrupt_flag: &Arc<AtomicBool>,
    ) -> Result<(), CliError> {
        // Lock held across await for query execution with column selection
        let results_with_info = {
            let mut db_guard = db_arc.lock().unwrap();
            match db_guard
                .execute_query_with_interrupt_and_info(sql, interrupt_flag)
                .await
            {
                Ok(results_with_info) => results_with_info,
                Err(e) => {
                    // Check if this is a column selection abort
                    if e.to_string().contains("Column selection aborted") {
                        // Return Ok to go back to REPL without error
                        return Ok(());
                    }
                    return Err(CliError::CommandError(e.to_string()));
                }
            }
        };

        if !results_with_info.data.is_empty() {
            let is_expanded = {
                let db_guard = db_arc.lock().unwrap();
                db_guard.is_expanded_display()
            };

            if is_expanded {
                let tables = format_query_results_expanded(&results_with_info.data);
                let mut combined_output = String::new();
                for table in tables {
                    combined_output.push_str(&format!("{table}\n"));
                }
                Self::page_or_print(&combined_output, &self.config)?;
            } else {
                let formatted_output = format_query_results_psql_with_info(
                    &results_with_info.data,
                    results_with_info.column_info.as_ref(),
                );
                Self::page_or_print(&formatted_output, &self.config)?;
            }
            let warning = crate::format::table_cut_warning(
                &db_arc.lock().unwrap().get_database_type(),
                crate::cli::OutputFormat::Table,
                results_with_info.more_rows,
            );
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
        }

        Ok(())
    }

    /// Handle special URL schemes like file://, session:// and recent://
    ///
    /// Returns the effective URL and, for a `session://` target, the enabled SSH
    /// tunnel saved with that session.
    async fn handle_special_url_schemes(
        &mut self,
        mut url: String,
    ) -> Result<(String, Option<crate::config::SSHTunnelConfig>), CliError> {
        let mut saved_ssh_tunnel = None;

        // Handle file picker / generic file URLs before database URL parsing
        if url.starts_with("file://") {
            url = self.handle_file_url(&url).await?;
        }

        // Handle session URLs
        if url.starts_with("session://") {
            let (session_url, tunnel) = self.handle_session_url(&url).await?;
            url = session_url;
            saved_ssh_tunnel = tunnel;
        }

        // Handle recent URLs
        if url.starts_with("recent://") {
            url = self.handle_recent_url().await?;
        }

        Ok((url, saved_ssh_tunnel))
    }

    /// Handle session:// URLs: the reconstructed URL plus the enabled SSH tunnel
    /// saved with the session. History is recorded by the caller once the
    /// connection validated, never here.
    async fn handle_session_url(
        &mut self,
        url: &str,
    ) -> Result<(String, Option<crate::config::SSHTunnelConfig>), CliError> {
        let session_name = url.strip_prefix("session://").unwrap_or("");

        let final_session_name = if session_name.is_empty() {
            // Interactive session selection
            let sessions = self.config.list_sessions();

            if sessions.is_empty() {
                return Err(CliError::ConnectionError(
                    "No saved sessions found. Use \\ss <name> to save a session first.".to_string(),
                ));
            }

            // Create options for inquire selection
            let mut options = Vec::new();
            for (name, session) in sessions.iter() {
                let db_type = session.database_type.display_name();
                let option = if session.database_type.is_file_based() {
                    if let Some(ref file_path) = session.file_path {
                        format!("{name} - {file_path} ({db_type})")
                    } else {
                        format!("{name} - SQLite (no path)")
                    }
                } else {
                    format!(
                        "{} - {}@{}:{}/{} ({})",
                        name, session.user, session.host, session.port, session.dbname, db_type
                    )
                };
                options.push(option);
            }

            // Use inquire for interactive selection
            if !prompts_allowed() {
                return Err(prompt_blocked_error(
                    "session:// selection",
                    "Pass the session name directly: session://name (list with `dbcrust -c '\\s'`).",
                ));
            }
            let selected_option = inquire::Select::new("Select a saved session:", options)
                .prompt()
                .map_err(|e| CliError::ConnectionError(format!("Selection cancelled: {e}")))?;

            // Find the session name from the selected option
            sessions
                .iter()
                .find(|(name, session)| {
                    let db_type = session.database_type.display_name();
                    let option = if session.database_type.is_file_based() {
                        if let Some(ref file_path) = session.file_path {
                            format!("{name} - {file_path} ({db_type})")
                        } else {
                            format!("{name} - SQLite (no path)")
                        }
                    } else {
                        format!(
                            "{} - {}@{}:{}/{} ({})",
                            name, session.user, session.host, session.port, session.dbname, db_type
                        )
                    };
                    option == selected_option
                })
                .map(|(name, _)| name.clone())
                .ok_or_else(|| CliError::ConnectionError("Invalid selection".to_string()))?
        } else {
            session_name.to_string()
        };

        // Status on stderr: session:// is a primary one-shot target and
        // stdout must stay parseable
        eprintln!("🔗 Connecting to saved session '{final_session_name}'...");

        // Get the saved session from config and reconstruct URL
        match self.config.get_session(&final_session_name) {
            Some(session) => {
                let session_url = session
                    .reconstruct_connection_url()
                    .map_err(CliError::ConnectionError)?;

                Ok((session_url, session.enabled_ssh_tunnel().cloned()))
            }
            None => Err(CliError::ConnectionError(format!(
                "Session '{final_session_name}' not found. Use \\s to list available sessions."
            ))),
        }
    }

    /// Handle recent:// URLs
    async fn handle_recent_url(&mut self) -> Result<String, CliError> {
        let recent_connections = self.config.get_recent_connections();

        if recent_connections.is_empty() {
            return Err(CliError::ConnectionError(
                "No recent connections found. Connect to a database first to build connection history.".to_string()
            ));
        }

        // Create options for inquire selection
        let mut options = Vec::new();
        for conn in recent_connections.iter().take(20) {
            let status = if conn.success { "✅" } else { "❌" };
            let timestamp = conn.timestamp.format("%Y-%m-%d %H:%M");
            let db_type = conn.database_type.display_name();
            let option = format!(
                "{} {} - {} ({})",
                status, conn.display_name, timestamp, db_type
            );
            options.push(option);
        }

        // Use inquire for interactive selection
        if !prompts_allowed() {
            return Err(prompt_blocked_error(
                "recent:// selection",
                "recent:// is interactive-only; pass an explicit connection URL or session://name.",
            ));
        }
        let selected_option = inquire::Select::new("Select a recent connection:", options)
            .prompt()
            .map_err(|e| CliError::ConnectionError(format!("Selection cancelled: {e}")))?;

        // Find the connection URL for the selected option
        let selected_connection = recent_connections
            .iter()
            .take(20)
            .find(|conn| {
                let status = if conn.success { "✅" } else { "❌" };
                let timestamp = conn.timestamp.format("%Y-%m-%d %H:%M");
                let db_type = conn.database_type.display_name();
                let option = format!(
                    "{} {} - {} ({})",
                    status, conn.display_name, timestamp, db_type
                );
                option == selected_option
            })
            .ok_or_else(|| CliError::ConnectionError("Invalid selection".to_string()))?;

        eprintln!(
            "🔗 Connecting to recent connection: {}",
            selected_connection.display_name
        );

        // Reconstruct the connection URL with credentials (similar to session handling)
        let reconstructed_url =
            self.reconstruct_recent_connection_with_credentials(selected_connection)?;
        Ok(reconstructed_url)
    }

    /// Reconstruct a recent connection URL with credentials from credential stores
    fn reconstruct_recent_connection_with_credentials(
        &self,
        connection: &crate::config::RecentConnection,
    ) -> Result<String, CliError> {
        connection
            .reconstruct_connection_url()
            .map_err(CliError::ConnectionError)
    }

    /// Resolve a Vault database login (prompting for database/role when omitted
    /// in the URL) via the shared `vault_client::resolve_vault_login`.
    async fn resolve_vault_login_with_auth(
        &mut self,
        role: Option<String>,
        mount_path: String,
        database_name: Option<String>,
        vault_auth: &crate::vault_client::VaultAuth,
    ) -> Result<crate::vault_client::ResolvedVaultLogin, CliError> {
        // Handle optional parameters - if None, prompt user to select
        let db_name = match database_name {
            Some(name) => name,
            None => {
                // List all available databases and filter to only show accessible ones
                let all_databases =
                    crate::vault_client::list_vault_databases_with_auth(&mount_path, vault_auth)
                        .await
                        .map_err(|e| {
                            CliError::ConnectionError(format!(
                                "Failed to list Vault databases: {e}"
                            ))
                        })?;

                let databases =
                    crate::vault_client::filter_databases_with_available_roles_with_auth(
                        &mount_path,
                        all_databases,
                        vault_auth,
                    )
                    .await
                    .map_err(|e| {
                        CliError::ConnectionError(format!(
                            "Failed to filter accessible databases: {e}"
                        ))
                    })?;

                if databases.is_empty() {
                    return Err(CliError::ConnectionError(
                        "No accessible databases found in Vault mount".to_string(),
                    ));
                }

                if !prompts_allowed() {
                    return Err(prompt_blocked_error(
                        "Vault database selection",
                        "Name the database in the URL: vault://role@mount/database.",
                    ));
                }
                inquire::Select::new("Select a database:", databases)
                    .prompt()
                    .map_err(|e| {
                        CliError::ConnectionError(format!("Database selection cancelled: {e}"))
                    })?
            }
        };

        let role_name = match role {
            Some(name) => name,
            None => {
                // List available roles for the selected database and prompt user to select
                let roles = crate::vault_client::get_available_roles_for_user_with_auth(
                    &mount_path,
                    &db_name,
                    vault_auth,
                )
                .await
                .map_err(|e| {
                    CliError::ConnectionError(format!("Failed to list Vault roles: {e}"))
                })?;

                if roles.is_empty() {
                    return Err(CliError::ConnectionError(format!(
                        "No roles available for database '{db_name}'"
                    )));
                }

                if !prompts_allowed() {
                    return Err(prompt_blocked_error(
                        "Vault role selection",
                        "Name the role in the URL: vault://role@mount/database.",
                    ));
                }
                inquire::Select::new(&format!("Select role for database '{db_name}':"), roles)
                    .prompt()
                    .map_err(|e| {
                        CliError::ConnectionError(format!("Role selection cancelled: {e}"))
                    })?
            }
        };

        crate::vault_client::resolve_vault_login(
            &mount_path,
            &db_name,
            &role_name,
            vault_auth,
            Some(&mut self.config),
        )
        .await
        .map_err(|e| CliError::ConnectionError(format!("Vault connection failed: {e}")))
    }

    /// Handle vault:// URLs
    async fn handle_vault_connection(
        &mut self,
        url: &str,
        ssh_tunnel_config: Option<&crate::config::SSHTunnelConfig>,
    ) -> Result<(Database, Option<ConnectionInfo>), CliError> {
        let (role, mount_path, database_name) = crate::vault_client::parse_vault_url(url)
            .ok_or_else(|| {
                CliError::ConnectionError(format!("Invalid vault URL format: {}", redact_url(url)))
            })?;

        eprintln!("🔐 Connecting to Vault...");

        // Resolve authentication only after special URLs (including
        // session://) have produced an effective vault:// target. A configured
        // credential process is therefore never run for ordinary databases.
        let credential_process = self.config.vault_credential_process.clone();
        let vault_auth = crate::vault_client::resolve_vault_auth(
            None,
            (!credential_process.trim().is_empty()).then_some(credential_process.as_str()),
        )
        .await
        .map_err(|e| CliError::ConnectionError(format!("Vault authentication failed: {e}")))?;

        let login = self
            .resolve_vault_login_with_auth(role, mount_path, database_name, &vault_auth)
            .await?;

        eprintln!("✅ Successfully obtained dynamic credentials from Vault");
        eprintln!("🔗 Connecting to PostgreSQL with temporary credentials...");

        // Create database connection using the dynamic credentials
        let mut database = self
            .database_from_url_with_explicit_tunnel(&login.connection_url, ssh_tunnel_config)
            .await
            .map_err(|e| {
                CliError::ConnectionError(format!("Failed to connect with Vault credentials: {e}"))
            })?;

        // Set the connection info in the database so it's accessible via get_connection_info()
        database.set_connection_info_override(login.connection_info.clone());

        eprintln!("✅ Successfully connected to PostgreSQL via Vault");
        if let Some(username) = login.connection_info.username.as_deref() {
            eprintln!("👤 Connected as temporary user: {username}");
        }

        Ok((database, Some(login.connection_info)))
    }

    /// Get command completions for autocomplete
    pub fn get_command_completions(prefix: &str) -> Vec<String> {
        use crate::commands::CommandParser;
        CommandParser::get_command_names()
            .into_iter()
            .filter(|cmd| cmd.starts_with(prefix))
            .map(|s| s.to_string())
            .collect()
    }

    /// Get help text for a specific command
    pub fn get_command_help(command_str: &str) -> Option<String> {
        use crate::commands::CommandParser;
        if let Ok(command) = CommandParser::parse(command_str) {
            let description = command.description();
            let usage = command.usage();
            Some(format!("{usage} - {description}"))
        } else {
            None
        }
    }

    /// Get categorized help text for all commands
    pub fn get_categorized_help() -> String {
        use crate::commands::CommandParser;
        let mut help = String::new();
        help.push_str("Available Commands:\n\n");

        for (category, commands) in CommandParser::get_commands_by_category() {
            help.push_str(&format!("{category:?}:\n"));
            for (cmd, desc) in commands {
                help.push_str(&format!("  {cmd:<12} - {desc}\n"));
            }
            help.push('\n');
        }

        help
    }

    /// Determine if output should be paged based on line count and configuration
    fn should_use_pager(output: &str, config: &DbCrustConfig) -> bool {
        // If pager is disabled, never page
        if !config.pager_enabled {
            return false;
        }

        // Count lines in output
        let line_count = output.lines().count();

        // Get the threshold
        let threshold = if config.pager_threshold_lines == 0 {
            // Use terminal height if available, otherwise default to 25
            if let Ok((_, height)) = crossterm::terminal::size() {
                height as usize
            } else {
                25 // Fallback default
            }
        } else {
            config.pager_threshold_lines
        };

        line_count > threshold
    }

    /// Route output to pager or direct print based on configuration and content size
    fn page_or_print(output: &str, config: &DbCrustConfig) -> Result<(), CliError> {
        if Self::should_use_pager(output, config) {
            // Try to use pager
            match pager::page_output(output, &config.pager_command) {
                Ok(()) => Ok(()),
                Err(e) => {
                    // Pager failed, fall back to direct output
                    debug!("Pager failed, falling back to direct output: {}", e);
                    print!("{output}");
                    Ok(())
                }
            }
        } else {
            // Direct output
            print!("{output}");
            Ok(())
        }
    }
}

/// Outcome of a single command in non-interactive (-c) mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandModeOutcome {
    /// Command succeeded — keep processing remaining commands.
    Success,
    /// Command failed — the run stops at the first failure (exit 1).
    Failed,
    /// A statement the command ran went past `--timeout` (exit 124, stop).
    Timeout,
    /// `--read-only` refused a statement the command ran (exit 4, stop).
    ReadOnlyViolation,
    /// \q or equivalent — stop processing and exit cleanly.
    Exit,
    /// A failure after which later sources must not run (a failed `\s <name>`
    /// switch: they would hit the wrong database) — stop, exit non-zero.
    Stop,
}

/// What a [`CliCore::switch_session`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwitchOutcome {
    /// The connection was replaced.
    Switched,
    /// The session is the DuckDB file already open: nothing changed.
    AlreadyConnected,
}

fn already_connected_text(name: &str) -> String {
    format!(
        "Already connected to session '{name}': its DuckDB file is open for this connection, \
         and one file cannot be opened twice. Nothing changed."
    )
}

/// Would opening `candidate` open, a second time, the embedded DuckDB file that
/// `current` holds open? Two engine instances on one file in one process is
/// either refused by the engine or unsafe, unless both are read-only. Memory
/// databases are never "the same".
fn opens_the_same_duckdb_file(current: &ConnectionInfo, candidate: &ConnectionInfo) -> bool {
    use crate::database::DatabaseType;
    fn read_only(info: &ConnectionInfo) -> bool {
        crate::database::connection_read_only(&info.options)
            || ["read_only", "readonly"].iter().any(|key| {
                info.options
                    .iter()
                    .any(|(k, v)| k.eq_ignore_ascii_case(key) && !matches!(v.trim(), "0" | "false"))
            })
            || info.options.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("access_mode") && v.trim().eq_ignore_ascii_case("read_only")
            })
    }
    fn file(info: &ConnectionInfo) -> Option<std::path::PathBuf> {
        let path = info.file_path.as_deref()?.trim();
        if path.is_empty() || path == ":memory:" || path.starts_with("md:") {
            return None;
        }
        Some(std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(path)))
    }
    if current.database_type != DatabaseType::DuckDB
        || candidate.database_type != DatabaseType::DuckDB
        || (read_only(current) && read_only(candidate))
    {
        return false;
    }
    match (file(current), file(candidate)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// What an interactive backslash command asks of the REPL loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InteractiveOutcome {
    Continue,
    Exit,
    /// The connection was replaced: rebuild whatever is tied to it
    /// (history file, completer).
    Switched,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NamedQueryScope;

    #[rstest::rstest]
    #[case::postgres(
        "error returned from database: password authentication failed for user \"app\""
    )]
    #[case::postgres_sqlstate("db error: FATAL: 28P01 invalid_password")]
    #[case::mysql_login(
        "error returned from database: 1045 (28000): Access denied for user 'root'@'10.0.0.5' (using password: YES)"
    )]
    #[case::mysql_login_no_code("ERROR: Access denied for user 'root'@'h' (using password: NO)")]
    #[case::mssql("Could not connect to SQL Server: Login failed for user 'sa'.")]
    #[case::redis_wrongpass(
        "Could not connect to Redis: authentication failed: wrong user or password (WRONGPASS)"
    )]
    #[case::redis_noauth("NOAUTH Authentication required.")]
    #[case::redis_code_only("redis reply: wrongpass invalid username-password pair")]
    #[case::libsql("authentication failed: host rejected the auth token (HTTP 403)")]
    #[case::http_401("request failed: 401 Unauthorized")]
    #[case::http_401_status("HTTP status 401 for url")]
    #[case::mixed_case("Invalid Username Or Password")]
    #[case::wrapped("Failed to connect: Connection error: Login Incorrect")]
    #[case::oracle_login("Oracle error: ORA-01017: invalid username/password; logon denied")]
    #[case::oracle_empty_password("ORA-01005: null password given; logon denied")]
    #[case::oracle_no_password(
        "Connection error: Oracle needs a password: put it in the URL, save the session or use `vault://`"
    )]
    fn authentication_errors_are_retried(#[case] message: &str) {
        assert!(CliCore::is_authentication_error(message), "{message}");
    }

    #[rstest::rstest]
    #[case::refused("error communicating with database: Connection refused (os error 111)")]
    #[case::refused_mixed("Could not connect: CONNECTION REFUSED")]
    #[case::mysql_database(
        "error returned from database: 1044 (42000): Access denied for user 'app'@'%' to database 'orders'"
    )]
    #[case::mysql_database_with_password(
        "Access denied for user 'app'@'%' (using password: YES) to database 'orders'"
    )]
    #[case::pg_schema("permission denied for schema private")]
    #[case::pg_table("ERROR: permission denied for table users")]
    #[case::file("failed to open /var/run/db.sock: Permission denied (os error 13)")]
    #[case::ssh("SSH tunnel failed: Permission denied (publickey).")]
    #[case::redis_noperm("NOPERM this user has no permissions to run the 'flushall' command")]
    #[case::http_403("request failed: 403 Forbidden")]
    #[case::oracle_locked("ORA-28000: the account is locked")]
    #[case::oracle_privilege("ORA-01031: insufficient privileges")]
    #[case::bare_unauthorized("operation unauthorized by policy")]
    #[case::timeout("connection timed out after 10s")]
    #[case::dns("failed to lookup address information: Name or service not known")]
    #[case::tls("invalid peer certificate: UnknownIssuer")]
    #[case::hostname_noauth("could not connect to noauth.example.com:5432: no route to host")]
    #[case::hostname_wrongpass("lookup wrongpass.internal: timeout")]
    #[case::hostname_401("could not connect to 10.0.0.401:5432")]
    #[case::port_28p01("host db-28p01.internal unreachable")]
    fn network_and_authorization_failures_are_not_retried(#[case] message: &str) {
        assert!(!CliCore::is_authentication_error(message), "{message}");
    }

    /// A refused connection must not reach the password lookup/prompt: the
    /// failure is reported as is, never as a prompt (blocked or attempted).
    #[tokio::test]
    async fn refused_connection_does_not_enter_password_retry() {
        if !crate::drivers::is_compiled(&crate::database::DatabaseType::Redis) {
            return;
        }
        // Port 1 on loopback refuses immediately; Redis reports it verbatim
        // (the SQL pools wrap it in a pool timeout instead).
        let mut core = CliCore::new();
        let error = core
            .connect_with_password_management("redis://app@127.0.0.1:1/0", None)
            .await
            .map(|_| ())
            .expect_err("nothing listens on port 1")
            .to_string();
        assert!(
            error.to_lowercase().contains("refused"),
            "test must really hit a refused connection: {error}"
        );
        assert!(
            !error.contains("requires an interactive prompt")
                && !error.contains("Password input error"),
            "{error}"
        );
    }

    /// An encrypted wallet's saved password is used when the database password
    /// is given in the URL or by a command: nothing retries a wallet failure.
    #[cfg(feature = "oracle")]
    #[rstest::rstest]
    #[case::password_in_url("oracle+tcps://scott:tiger@127.0.0.1:{port}/XE?wallet={wallet}")]
    #[case::password_command(
        "oracle+tcps://scott@127.0.0.1:{port}/XE?wallet={wallet}&password_command=echo%20tiger"
    )]
    fn a_saved_wallet_password_reaches_the_first_attempt(#[case] url: &str) {
        let wallet = tempfile::tempdir().expect("wallet");
        std::fs::write(
            wallet.path().join("ewallet.pem"),
            include_str!("../crates/driver-oracle/testdata/ewallet_encrypted.pem"),
        )
        .expect("write");
        // answers the TCP connection and hangs up
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        std::thread::spawn(move || listener.incoming().for_each(drop));
        let url = url.replace("{port}", &port.to_string()).replace(
            "{wallet}",
            &wallet.path().to_string_lossy().replace('/', "%2F"),
        );
        let attempt = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(CliCore::new().connect_with_password_management(&url, None))
                .map(|_| ())
                .expect_err("no server")
                .to_string()
        };
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store.clone(), || {
            let error = attempt();
            assert!(error.contains("wallet"), "{error}");

            let binding = crate::config::connection_binding(
                &crate::database::DatabaseType::Oracle,
                "127.0.0.1",
                port,
                "XE",
                "scott",
                Some("tcps"),
            )
            .expect("binding");
            store
                .merge_connection_options(
                    &binding,
                    std::collections::BTreeMap::from([(
                        "wallet_password".to_string(),
                        zeroize::Zeroizing::new("wallet-secret".to_string()),
                    )]),
                )
                .expect("stored");
            let error = attempt();
            assert!(!error.contains("password for wallet"), "{error}");
        });
    }

    /// Round 4, item 12: under `-o json|jsonl` a connection failure prints no
    /// plain-text lines of its own (stderr carries the one JSON error); table
    /// mode keeps them.
    #[rstest::rstest]
    #[case(crate::cli::OutputFormat::Json, false)]
    #[case(crate::cli::OutputFormat::Jsonl, false)]
    #[case(crate::cli::OutputFormat::Table, true)]
    #[tokio::test]
    async fn a_connection_failure_prints_plain_lines_only_in_text_mode(
        #[case] format: crate::cli::OutputFormat,
        #[case] plain_lines: bool,
    ) {
        if !crate::drivers::is_compiled(&crate::database::DatabaseType::Redis) {
            return;
        }
        let mut core = CliCore::new();
        core.run_overrides.format = format;
        *core.captured.lock().unwrap() = Some(CapturedOutput::default());
        let result = core
            .connect_with_password_management("redis://app@127.0.0.1:1/0", None)
            .await;
        assert!(result.is_err());
        let captured = core.captured.lock().unwrap().take().unwrap();
        let stderr = captured.stderr.join("\n");
        assert_eq!(
            stderr.contains("Failed to connect to database")
                && stderr.contains("Connection URL: redis://"),
            plain_lines,
            "{stderr}"
        );
        if !plain_lines {
            assert!(stderr.is_empty(), "{stderr}");
        }
        // what the one-shot exit path checks before printing the error again
        assert_eq!(
            core.connection_failure_reported
                .load(std::sync::atomic::Ordering::Relaxed),
            plain_lines
        );
    }

    fn one_shot_args(url: &str, commands: Vec<String>) -> Args {
        Args {
            connection_url: Some(url.to_string()),
            command: commands,
            file: Vec::new(),
            ssh_tunnel: None,
            completions: None,
            update: false,
            format: None,
            read_only: None,
            timeout: None,
            max_rows: None,
            no_input: true,
            ordered_sources: Vec::new(),
            subcommand: None,
        }
    }

    /// End-to-end one-shot contract over a real (temp) SQLite database:
    /// exit codes 0/1/4, \ddl, and the read-only choke point.
    #[tokio::test]
    async fn test_one_shot_exit_codes_over_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("e2e.db");
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());

        let mut core = CliCore::new();
        let args = one_shot_args(
            &url,
            vec!["CREATE TABLE t(a int, b text); INSERT INTO t VALUES (1,'x'),(2,NULL);".into()],
        );
        core.handle_database_connection(&args)
            .await
            .expect("sqlite connection must succeed");
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);

        // A failing statement exits 1
        let args = one_shot_args(&url, vec!["SELEC nonsense".into()]);
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 1);

        // ...and does not poison later runs
        let args = one_shot_args(&url, vec!["SELECT count(*) FROM t".into()]);
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);

        // \ddl dumps the schema (backslash path in command mode)
        let args = one_shot_args(&url, vec!["\\ddl".into()]);
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);

        // Read-only: writes are blocked with the dedicated exit code,
        // reads still pass
        if let Some(db) = core.database.as_mut() {
            db.set_read_only(true);
        }
        let args = one_shot_args(&url, vec!["INSERT INTO t VALUES (3,'y')".into()]);
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 4);
        let args = one_shot_args(&url, vec!["SELECT count(*) FROM t".into()]);
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);

        // A command that --read-only refuses exits 4 as well, not 1
        for command in ["\\cmi t a", "\\ddmi t a_1"] {
            let args = one_shot_args(&url, vec![command.into()]);
            assert_eq!(
                core.handle_command_mode(&args).await.unwrap(),
                4,
                "{command}"
            );
        }
    }

    /// EXPLAIN mode explains a `SELECT`; a write is refused instead of running
    /// as if it had only been explained, and nothing changes.
    #[tokio::test]
    async fn test_explain_mode_never_runs_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("explain.db");
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());

        let mut core = CliCore::new();
        let args = one_shot_args(
            &url,
            vec!["CREATE TABLE t(a int); INSERT INTO t VALUES (1)".into()],
        );
        core.handle_database_connection(&args).await.unwrap();
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);

        core.database.as_mut().unwrap().toggle_explain_mode();
        for write in ["INSERT INTO t VALUES (2)", "DELETE FROM t", "DROP TABLE t"] {
            let args = one_shot_args(&url, vec![write.into()]);
            assert_eq!(core.handle_command_mode(&args).await.unwrap(), 1, "{write}");
        }
        let err = core
            .database
            .as_mut()
            .unwrap()
            .execute_query_with_info("DELETE FROM t")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("EXPLAIN mode is on") && err.contains("\\e"),
            "{err}"
        );
        // a SELECT is explained, a read-only PRAGMA still runs
        let db = core.database.as_mut().unwrap();
        assert!(db.execute_query_with_info("SELECT * FROM t").await.is_ok());
        assert!(
            db.execute_query_with_info("PRAGMA table_info(t)")
                .await
                .is_ok()
        );
        db.toggle_explain_mode();
        let rows = db
            .execute_query_with_info("SELECT count(*) FROM t")
            .await
            .unwrap();
        assert_eq!(rows.data[1][0], "1");
    }

    /// After a typed `USE`, `\dt` names the database the server says is
    /// current. Needs a MySQL server: `MYSQL_URL` (skipped without it); creates
    /// and drops its own database.
    #[tokio::test]
    async fn test_dt_names_the_current_mysql_database_after_use() {
        let Ok(url) = std::env::var("MYSQL_URL") else {
            return;
        };
        let name = format!("dbc_use_{}", std::process::id());
        let mut core = CliCore::new();
        let setup = one_shot_args(
            &url,
            vec![
                format!("CREATE DATABASE {name}"),
                format!("CREATE TABLE {name}.pets (id int)"),
                format!("USE {name}"),
                "\\dt".to_string(),
            ],
        );
        core.handle_database_connection(&setup).await.unwrap();
        *core.captured.lock().unwrap() = Some(CapturedOutput::default());
        let code = core.handle_command_mode(&setup).await.unwrap();
        let out = core
            .captured
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .stdout
            .join("\n");
        let cleanup = one_shot_args(&url, vec![format!("DROP DATABASE IF EXISTS {name}")]);
        let _ = core.handle_command_mode(&cleanup).await;
        assert_eq!(code, 0, "{out}");
        assert!(out.contains(&name) && out.contains("pets"), "{out}");
    }

    /// `\di` is a catalogue query of ours: `--max-rows` and EXPLAIN mode do not
    /// touch it.
    #[tokio::test]
    async fn test_di_is_not_cut_by_max_rows_or_explain_mode() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("idx.db");
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());
        let mut core = CliCore::new();
        core.run_overrides.max_rows = Some(1);
        let setup = one_shot_args(
            &url,
            vec![
                "CREATE TABLE t(a int, b int, c int); CREATE INDEX i_a ON t(a); CREATE INDEX i_b ON t(b); CREATE INDEX i_c ON t(c);".into(),
            ],
        );
        core.handle_database_connection(&setup).await.unwrap();
        assert_eq!(core.handle_command_mode(&setup).await.unwrap(), 0);
        for explain in [false, true] {
            if explain {
                core.database.as_mut().unwrap().toggle_explain_mode();
            }
            *core.captured.lock().unwrap() = Some(CapturedOutput::default());
            let args = one_shot_args(&url, vec!["\\di".into()]);
            assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);
            let out = core
                .captured
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .stdout
                .join("\n");
            for name in ["i_a", "i_b", "i_c"] {
                assert!(out.contains(name), "explain={explain}: {out}");
            }
        }
    }

    /// `\e` is refused where the engine has no plans (MongoDB), and a saved
    /// `explain_mode_default` does not break that engine's queries. Needs a
    /// MongoDB server: `MONGODB_URL` (skipped without it).
    #[tokio::test]
    async fn test_explain_mode_is_refused_where_there_are_no_plans() {
        let Ok(url) = std::env::var("MONGODB_URL") else {
            return;
        };
        let mut core = CliCore::new();
        let args = one_shot_args(&url, vec!["\\e".into()]);
        core.handle_database_connection(&args).await.unwrap();
        *core.captured.lock().unwrap() = Some(CapturedOutput::default());
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 1);
        let out = core.captured.lock().unwrap().take().unwrap();
        let text = out.stderr.join("\n");
        assert!(text.contains("has no query plans"), "{text}");
        let db = core.database.as_mut().unwrap();
        assert!(!db.is_explain_mode());
        // even with the mode forced on, a query is run, not explained
        db.toggle_explain_mode();
        assert!(db.execute_query_with_info("db.stats()").await.is_ok());
    }

    /// Run `commands` against a fresh SQLite file holding `t` (NULL, an empty
    /// string, the text `NULL` and the text `\N`) in the given output format;
    /// returns what the run wrote.
    async fn one_shot_output(
        format: crate::cli::OutputFormat,
        commands: &[&str],
    ) -> (i32, CapturedOutput) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("nulls.db");
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());

        let mut core = CliCore::new();
        core.run_overrides.format = format;
        let setup = one_shot_args(
            &url,
            vec![
                "CREATE TABLE t(a int, b text); INSERT INTO t VALUES (1,NULL),(2,''),(3,'NULL'),(4,'\\N');"
                    .into(),
            ],
        );
        core.handle_database_connection(&setup).await.unwrap();
        assert_eq!(core.handle_command_mode(&setup).await.unwrap(), 0);

        *core.captured.lock().unwrap() = Some(CapturedOutput::default());
        let args = one_shot_args(&url, commands.iter().map(|c| c.to_string()).collect());
        let code = core.handle_command_mode(&args).await.unwrap();
        let captured = core.captured.lock().unwrap().take().unwrap();
        (code, captured)
    }

    /// Tests that change the process-wide query timeout take turns.
    static TIMEOUT_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// `--timeout` ends a CPU-bound SQLite statement: error code `timeout`
    /// (JSON on stderr) and exit 124, with nothing on stdout.
    #[tokio::test]
    async fn test_timeout_is_exit_124_with_the_timeout_code() {
        let _timeout = TIMEOUT_TESTS.lock().await;
        crate::database::set_query_timeout_seconds(1);
        let (code, out) = one_shot_output(
            crate::cli::OutputFormat::Json,
            &[
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
               SELECT count(*) FROM r WHERE n < 0",
            ],
        )
        .await;
        crate::database::set_query_timeout_seconds(30);
        assert_eq!(code, 124, "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert_eq!(out.stderr.len(), 1, "{out:?}");
        let value: serde_json::Value = serde_json::from_str(&out.stderr[0]).unwrap();
        assert_eq!(value["error"]["code"], "timeout", "{out:?}");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("timed out after 1s"),
            "{out:?}"
        );
    }

    /// A SELECT with no row prints its columns in json (`"rows":[]`) and csv
    /// (the header), nothing in jsonl and table; a statement without a result
    /// set prints nothing in any format.
    #[rstest::rstest]
    #[case::json(
        crate::cli::OutputFormat::Json,
        "SELECT a, b AS label FROM t WHERE a > 100",
        Some(r#"{"columns":["a","label"],"rows":[],"row_count":0,"truncated":false}"#)
    )]
    #[case::csv(
        crate::cli::OutputFormat::Csv,
        "SELECT a, b AS label FROM t WHERE a > 100",
        Some("a,label")
    )]
    #[case::jsonl(crate::cli::OutputFormat::Jsonl, "SELECT a FROM t WHERE a > 100", None)]
    #[case::table(crate::cli::OutputFormat::Table, "SELECT a FROM t WHERE a > 100", None)]
    #[case::expanded(
        crate::cli::OutputFormat::Expanded,
        "SELECT a FROM t WHERE a > 100",
        None
    )]
    #[case::json_ddl(crate::cli::OutputFormat::Json, "CREATE TABLE v1_other (x int)", None)]
    #[case::json_insert(crate::cli::OutputFormat::Json, "INSERT INTO t VALUES (9, 'z')", None)]
    #[case::csv_update(
        crate::cli::OutputFormat::Csv,
        "UPDATE t SET b = 'q' WHERE a > 100",
        None
    )]
    #[tokio::test]
    async fn test_an_empty_result_set_prints_its_columns(
        #[case] format: crate::cli::OutputFormat,
        #[case] statement: &str,
        #[case] expected: Option<&str>,
    ) {
        let (code, out) = one_shot_output(format, &[statement]).await;
        assert_eq!(code, 0, "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        let expected: Vec<String> = expected.into_iter().map(String::from).collect();
        assert_eq!(out.stdout, expected, "{out:?}");
    }

    /// `\config` and `\er` are listings: under `-o json` stdout is one JSON
    /// envelope, not prose or a text table.
    #[rstest::rstest]
    #[case::config_show("\\config show")]
    #[case::config_get("\\config get")]
    #[case::config_get_key("\\config get query_timeout_seconds")]
    #[case::explain_raw("\\er SELECT a FROM t")]
    #[tokio::test]
    async fn test_listing_commands_are_json_under_o_json(#[case] command: &str) {
        let (code, out) = one_shot_output(crate::cli::OutputFormat::Json, &[command]).await;
        assert_eq!(code, 0, "{out:?}");
        assert_eq!(out.stdout.len(), 1, "{out:?}");
        let value: serde_json::Value = serde_json::from_str(&out.stdout[0])
            .unwrap_or_else(|e| panic!("not JSON ({e}): {out:?}"));
        assert!(
            value["columns"].is_array() && value["rows"].is_array(),
            "{out:?}"
        );
        assert!(
            !value["rows"].as_array().unwrap().is_empty(),
            "a listing has rows: {out:?}"
        );
    }

    /// A saved query that runs past `--timeout` or is refused by `--read-only`
    /// keeps its class through the named-query path: exit 124 / 4 with the
    /// `timeout` / `read_only_violation` error code, not a plain exit 1.
    #[rstest::rstest]
    #[case::timeout(
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
         SELECT count(*) FROM r WHERE n < 0",
        false,
        124,
        "timeout"
    )]
    #[case::read_only("DELETE FROM t", true, 4, "read_only_violation")]
    #[tokio::test]
    async fn test_a_named_query_keeps_its_failure_class(
        #[case] query: &str,
        #[case] read_only: bool,
        #[case] expected_exit: i32,
        #[case] expected_code: &str,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("named.db");
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());

        let mut core = CliCore::new();
        core.run_overrides.format = crate::cli::OutputFormat::Json;
        let setup = one_shot_args(&url, vec!["CREATE TABLE t(a int);".into()]);
        core.handle_database_connection(&setup).await.unwrap();
        assert_eq!(core.handle_command_mode(&setup).await.unwrap(), 0);
        core.config
            .add_named_query_with_scope("v1_slow_or_write", query, NamedQueryScope::Global)
            .unwrap();
        if read_only {
            core.database.as_mut().unwrap().set_read_only(true);
        }
        let _timeout = TIMEOUT_TESTS.lock().await;
        crate::database::set_query_timeout_seconds(1);
        *core.captured.lock().unwrap() = Some(CapturedOutput::default());
        let args = one_shot_args(&url, vec!["v1_slow_or_write".into()]);
        let code = core.handle_command_mode(&args).await.unwrap();
        crate::database::set_query_timeout_seconds(30);
        let out = core.captured.lock().unwrap().take().unwrap();
        assert_eq!(code, expected_exit, "{out:?}");
        assert_eq!(out.stderr.len(), 1, "{out:?}");
        let value: serde_json::Value = serde_json::from_str(&out.stderr[0]).unwrap();
        assert_eq!(value["error"]["code"], expected_code, "{out:?}");
    }

    /// The run stops at the first failing `-c`: the second source never
    /// runs and exactly one error object is printed.
    #[tokio::test]
    async fn test_the_run_stops_at_the_first_failing_source() {
        let (code, out) = one_shot_output(
            crate::cli::OutputFormat::Json,
            &["SELEC nonsense", "SELECT 1 AS later"],
        )
        .await;
        assert_eq!(code, 1, "{out:?}");
        assert!(out.stdout.is_empty(), "the second -c must not run: {out:?}");
        assert_eq!(out.stderr.len(), 1, "{out:?}");

        let (code, out) = one_shot_output(
            crate::cli::OutputFormat::Json,
            &["\\ddl nosuch_table", "SELECT 1 AS later"],
        )
        .await;
        assert_eq!(code, 1, "{out:?}");
        assert!(
            !out.stdout.iter().any(|line| line.contains("later")),
            "{out:?}"
        );
    }

    /// With `--max-rows` reached and more rows behind it, json says
    /// `truncated: true` and still returns exactly `max-rows` rows; a result
    /// with exactly that many rows, or the user's own LIMIT, is not truncated.
    #[tokio::test]
    async fn test_max_rows_marks_the_result_truncated_only_when_rows_were_cut() {
        let run = |query: &'static str, limit: usize| async move {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("rows.db");
            std::fs::File::create(&db_path).unwrap();
            let url = format!("sqlite://{}", db_path.display());
            let mut core = CliCore::new();
            core.run_overrides.format = crate::cli::OutputFormat::Json;
            core.run_overrides.max_rows = Some(limit);
            let setup = one_shot_args(
                &url,
                vec!["CREATE TABLE n(i int); INSERT INTO n VALUES (1),(2),(3),(4),(5);".into()],
            );
            core.handle_database_connection(&setup).await.unwrap();
            assert_eq!(core.handle_command_mode(&setup).await.unwrap(), 0);
            *core.captured.lock().unwrap() = Some(CapturedOutput::default());
            let args = one_shot_args(&url, vec![query.to_string()]);
            assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);
            let out = core.captured.lock().unwrap().take().unwrap();
            serde_json::from_str::<serde_json::Value>(&out.stdout[0]).unwrap()
        };

        // 5 rows, limit 3: cut
        let v = run("SELECT i FROM n ORDER BY i", 3).await;
        assert_eq!(v["rows"], serde_json::json!([["1"], ["2"], ["3"]]));
        assert_eq!(v["row_count"], 3);
        assert_eq!(v["truncated"], true);
        // exactly the limit: nothing behind it
        let v = run("SELECT i FROM n ORDER BY i", 5).await;
        assert_eq!(v["row_count"], 5);
        assert_eq!(v["truncated"], false);
        // under the limit
        let v = run("SELECT i FROM n ORDER BY i", 100).await;
        assert_eq!(v["row_count"], 5);
        assert_eq!(v["truncated"], false);
        // the user's own LIMIT is not the automatic one
        let v = run("SELECT i FROM n ORDER BY i LIMIT 2", 100).await;
        assert_eq!(v["row_count"], 2);
        assert_eq!(v["truncated"], false);
        let v = run("SELECT i FROM n ORDER BY i LIMIT 4", 3).await;
        assert_eq!(v["row_count"], 4);
        assert_eq!(v["truncated"], false);
        // an explicit --max-rows bounds statements the text is not rewritten for
        // (a grouped count(), WITH …, a statement with no LIMIT clause at all)
        let v = run("SELECT i, count(*) AS c FROM n GROUP BY i ORDER BY i", 2).await;
        assert_eq!(v["row_count"], 2);
        assert_eq!(v["truncated"], true);
        let v = run("WITH w AS (SELECT i FROM n) SELECT i FROM w ORDER BY i", 2).await;
        assert_eq!(v["row_count"], 2);
        assert_eq!(v["truncated"], true);
        let v = run("SELECT i, count(*) AS c FROM n GROUP BY i ORDER BY i", 5).await;
        assert_eq!(v["row_count"], 5);
        assert_eq!(v["truncated"], false);
        // a LIMIT inside a CTE body or IN (…) is not the statement's own
        let v = run(
            "WITH w AS (SELECT i FROM n LIMIT 4) SELECT i FROM w ORDER BY i",
            2,
        )
        .await;
        assert_eq!(v["row_count"], 2);
        assert_eq!(v["truncated"], true);
        let v = run(
            "SELECT i FROM n WHERE i IN (SELECT i FROM n LIMIT 5) ORDER BY i",
            2,
        )
        .await;
        assert_eq!(v["row_count"], 2);
        assert_eq!(v["truncated"], true);
        // the limit disabled
        let v = run("SELECT i FROM n ORDER BY i", 0).await;
        assert_eq!(v["row_count"], 5);
        assert_eq!(v["truncated"], false);
    }

    /// One-shot run of `query` over a table `n(i)` of `rows` rows with
    /// `--max-rows limit`, in `format`.
    async fn run_over_rows(
        format: crate::cli::OutputFormat,
        rows: usize,
        limit: usize,
        query: &str,
    ) -> (i32, CapturedOutput) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("rows.db");
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());
        let mut core = CliCore::new();
        core.run_overrides.format = format;
        core.run_overrides.max_rows = Some(limit);
        let setup = one_shot_args(
            &url,
            vec![format!(
                "CREATE TABLE n AS WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < {rows}) SELECT i FROM c;"
            )],
        );
        core.handle_database_connection(&setup).await.unwrap();
        assert_eq!(core.handle_command_mode(&setup).await.unwrap(), 0);
        *core.captured.lock().unwrap() = Some(CapturedOutput::default());
        let args = one_shot_args(&url, vec![query.to_string()]);
        let code = core.handle_command_mode(&args).await.unwrap();
        let captured = core.captured.lock().unwrap().take().unwrap();
        (code, captured)
    }

    /// `--max-rows 0` asks for every row: json, jsonl and csv hold all of
    /// them (the 10,000-row cap is the table's), `row_count` is the rows
    /// printed and nothing is `truncated`.
    #[tokio::test]
    async fn test_max_rows_zero_prints_every_row_in_machine_formats() {
        use crate::cli::OutputFormat;
        let rows = 12_000;

        let (code, out) = run_over_rows(OutputFormat::Json, rows, 0, "SELECT i FROM n").await;
        assert_eq!(code, 0, "{out:?}");
        let v: serde_json::Value = serde_json::from_str(&out.stdout[0]).unwrap();
        assert_eq!(v["rows"].as_array().unwrap().len(), rows);
        assert_eq!(v["row_count"], rows);
        assert_eq!(v["truncated"], false);

        let (_, out) = run_over_rows(OutputFormat::Jsonl, rows, 0, "SELECT i FROM n").await;
        assert_eq!(out.stdout[0].lines().count(), rows);
        assert!(!out.stdout[0].contains("_truncated"));

        let (_, out) = run_over_rows(OutputFormat::Csv, rows, 0, "SELECT i FROM n").await;
        assert_eq!(out.stdout[0].lines().count(), rows + 1);
        assert!(out.stderr.is_empty(), "nothing was cut: {out:?}");
    }

    /// A result the limit cut: json says `truncated` with `row_count` = the
    /// rows printed, csv says so on standard error.
    #[tokio::test]
    async fn test_a_cut_result_is_reported_in_every_machine_format() {
        use crate::cli::OutputFormat;
        let (_, out) = run_over_rows(OutputFormat::Json, 50, 10, "SELECT i FROM n").await;
        let v: serde_json::Value = serde_json::from_str(&out.stdout[0]).unwrap();
        assert_eq!(v["rows"].as_array().unwrap().len(), 10);
        assert_eq!(v["row_count"], 10);
        assert_eq!(v["truncated"], true);

        let (_, out) = run_over_rows(OutputFormat::Jsonl, 50, 10, "SELECT i FROM n").await;
        let last: serde_json::Value =
            serde_json::from_str(out.stdout[0].lines().last().unwrap()).unwrap();
        assert_eq!(last["_truncated"], true);
        assert_eq!(last["_row_count"], 10);

        let (code, out) = run_over_rows(OutputFormat::Csv, 50, 10, "SELECT i FROM n").await;
        assert_eq!(code, 0);
        assert_eq!(out.stdout[0].lines().count(), 11);
        assert_eq!(out.stderr, [crate::format::CSV_CUT_WARNING], "{out:?}");

        // the user's own LIMIT is not a cut
        let (_, out) = run_over_rows(OutputFormat::Csv, 50, 10, "SELECT i FROM n LIMIT 5").await;
        assert!(out.stderr.is_empty(), "{out:?}");
    }

    /// DDL on a file engine (DataFusion) has no result set: nothing is
    /// printed in any format, no `{"columns":[]}` envelope under json.
    #[cfg(feature = "files")]
    #[tokio::test]
    async fn test_ddl_on_a_file_prints_nothing() {
        use crate::cli::OutputFormat;
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("t.csv");
        std::fs::write(&csv, "id,note\n1,a\n2,b\n").unwrap();
        let url = csv.display().to_string();
        for format in [
            OutputFormat::Json,
            OutputFormat::Jsonl,
            OutputFormat::Csv,
            OutputFormat::Table,
        ] {
            let mut core = CliCore::new();
            core.run_overrides.format = format;
            let args = one_shot_args(&url, vec!["CREATE TABLE made AS SELECT 1 AS a".into()]);
            core.handle_database_connection(&args).await.unwrap();
            *core.captured.lock().unwrap() = Some(CapturedOutput::default());
            assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);
            let out = core.captured.lock().unwrap().take().unwrap();
            assert!(out.stdout.is_empty(), "{format:?}: {out:?}");
            assert!(out.stderr.is_empty(), "{format:?}: {out:?}");
        }
    }

    /// A statement that is only a MySQL executable comment is content on
    /// MySQL (the server runs `START TRANSACTION`), so the INSERT after it is
    /// inside the transaction and the ROLLBACK undoes it, for `-c` and `-f`.
    /// Gated on `MYSQL_URL` (a live server), like the driver's own live tests.
    #[tokio::test]
    async fn test_mysql_executable_comment_statement_starts_a_transaction() {
        use crate::cli::OutputFormat;
        let Ok(url) = std::env::var("MYSQL_URL") else {
            return;
        };
        let url = url.trim_end_matches('/').to_string();
        // an own database: the URL may name none
        let admin = |sql: &str| {
            let mut args = one_shot_args(&url, vec![sql.to_string()]);
            args.no_input = true;
            args
        };
        let mut core = CliCore::new();
        core.run_overrides.format = OutputFormat::Json;
        core.handle_database_connection(&admin("SELECT 1"))
            .await
            .unwrap();
        for sql in [
            "DROP DATABASE IF EXISTS v1c_exec",
            "CREATE DATABASE v1c_exec",
            "CREATE TABLE v1c_exec.k (i INT) ENGINE=InnoDB",
        ] {
            assert_eq!(
                core.handle_command_mode(&admin(sql)).await.unwrap(),
                0,
                "{sql}"
            );
        }

        let script_dir = tempfile::tempdir().unwrap();
        let script = script_dir.path().join("tx.sql");
        std::fs::write(
            &script,
            "/*!50000 START TRANSACTION */;\nINSERT INTO v1c_exec.k VALUES (2);\nROLLBACK;\n",
        )
        .unwrap();
        let mut by_c = one_shot_args(
            &url,
            vec![
                "/*!50000 START TRANSACTION */".into(),
                "INSERT INTO v1c_exec.k VALUES (1)".into(),
                "ROLLBACK".into(),
            ],
        );
        by_c.no_input = true;
        let mut by_f = one_shot_args(&url, Vec::new());
        by_f.file = vec![script.display().to_string()];
        for (what, args) in [("-c", by_c), ("-f", by_f)] {
            let mut run = CliCore::new();
            run.run_overrides.format = OutputFormat::Json;
            run.handle_database_connection(&args).await.unwrap();
            assert_eq!(run.handle_command_mode(&args).await.unwrap(), 0, "{what}");
        }

        let mut check = CliCore::new();
        check.run_overrides.format = OutputFormat::Json;
        let count = admin("SELECT count(*) AS n FROM v1c_exec.k");
        check.handle_database_connection(&count).await.unwrap();
        *check.captured.lock().unwrap() = Some(CapturedOutput::default());
        assert_eq!(check.handle_command_mode(&count).await.unwrap(), 0);
        let out = check.captured.lock().unwrap().take().unwrap();
        let _ = core
            .handle_command_mode(&admin("DROP DATABASE IF EXISTS v1c_exec"))
            .await;
        assert!(
            out.stdout.iter().any(|line| line.contains(r#"[["0"]]"#)),
            "rows survived the ROLLBACK: {out:?}"
        );
    }

    /// Where the engine does not run executable comments, a statement of only
    /// that is still skipped as a comment, and the script runs.
    #[tokio::test]
    async fn test_sqlite_executable_comment_statement_is_still_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("exec.db");
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());
        let mut core = CliCore::new();
        let args = one_shot_args(
            &url,
            vec![
                "CREATE TABLE a (i INTEGER)".into(),
                "/*!50000 START TRANSACTION */".into(),
                "INSERT INTO a VALUES (1)".into(),
            ],
        );
        core.handle_database_connection(&args).await.unwrap();
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);
    }

    /// A write that merely starts with `WITH` has no result set: nothing is
    /// printed, no empty envelope under json. A `WITH … INSERT … RETURNING`
    /// has rows and they are printed; a `WITH … SELECT` that finds no row
    /// keeps its columns.
    #[tokio::test]
    async fn test_a_with_write_prints_nothing_but_with_returning_prints_its_rows() {
        use crate::cli::OutputFormat;
        for (statement, expected) in [
            (
                "WITH c(x) AS (SELECT 1) INSERT INTO t SELECT x FROM c",
                None,
            ),
            (
                "WITH c(x) AS (SELECT 1) INSERT INTO t SELECT x FROM c RETURNING x",
                Some(r#"{"columns":["x"],"rows":[["1"]],"row_count":1,"truncated":false}"#),
            ),
            (
                "WITH c(x) AS (SELECT 1) SELECT x FROM c WHERE x > 5",
                Some(r#"{"columns":["x"],"rows":[],"row_count":0,"truncated":false}"#),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("w.db");
            std::fs::File::create(&db_path).unwrap();
            let url = format!("sqlite://{}", db_path.display());
            let mut core = CliCore::new();
            core.run_overrides.format = OutputFormat::Json;
            let setup = one_shot_args(&url, vec!["CREATE TABLE t(x int)".into()]);
            core.handle_database_connection(&setup).await.unwrap();
            assert_eq!(core.handle_command_mode(&setup).await.unwrap(), 0);
            *core.captured.lock().unwrap() = Some(CapturedOutput::default());
            let args = one_shot_args(&url, vec![statement.to_string()]);
            assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);
            let out = core.captured.lock().unwrap().take().unwrap();
            match expected {
                None => assert!(out.stdout.is_empty(), "{statement}: {out:?}"),
                Some(json) => assert_eq!(out.stdout, [json], "{statement}"),
            }
        }
    }

    /// A failing backslash command under `-o json|jsonl` is the documented
    /// error object on stderr (one line), exit 1, and nothing on stdout.
    #[rstest::rstest]
    #[case::unknown_command("\\timing", "Unknown command")]
    #[case::wrong_engine("\\collections", "only available for MongoDB")]
    #[case::wrong_engine_find("\\find t", "only available for MongoDB")]
    #[case::wrong_engine_users("\\du", "no user accounts")]
    #[case::missing_argument("\\dc", "collection name")]
    #[tokio::test]
    async fn test_failing_backslash_command_is_a_json_error(
        #[values(crate::cli::OutputFormat::Json, crate::cli::OutputFormat::Jsonl)]
        format: crate::cli::OutputFormat,
        #[case] command: &str,
        #[case] needle: &str,
    ) {
        let (code, out) = one_shot_output(format, &[command]).await;
        assert_eq!(code, 1, "{out:?}");
        assert!(out.stdout.is_empty(), "stdout must stay empty: {out:?}");
        assert_eq!(out.stderr.len(), 1, "{out:?}");
        let value: serde_json::Value = serde_json::from_str(&out.stderr[0]).unwrap();
        assert_eq!(value["error"]["code"], "command_error", "{out:?}");
        let message = value["error"]["message"].as_str().unwrap();
        assert!(message.contains(needle), "{message}");
    }

    /// In the other formats a failing command is also an error (exit 1, plain
    /// text on stderr), never a row on stdout.
    #[tokio::test]
    async fn test_wrong_engine_command_is_an_error_not_a_row() {
        let (code, out) =
            one_shot_output(crate::cli::OutputFormat::Table, &["\\collections"]).await;
        assert_eq!(code, 1, "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert_eq!(out.stderr.len(), 1);
        assert!(
            out.stderr[0].contains("only available for MongoDB"),
            "{out:?}"
        );
    }

    /// Informational text never reaches stdout under `-o json|jsonl`, but
    /// still does in the interactive formats; data commands stay on stdout.
    #[tokio::test]
    async fn test_informational_output_stays_off_stdout_under_json() {
        let (code, out) = one_shot_output(crate::cli::OutputFormat::Json, &["\\x"]).await;
        assert_eq!(code, 0);
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(
            out.stderr.iter().any(|l| l.contains("Expanded display")),
            "{out:?}"
        );

        let (_, out) = one_shot_output(crate::cli::OutputFormat::Table, &["\\x"]).await;
        assert!(
            out.stdout.iter().any(|l| l.contains("Expanded display")),
            "{out:?}"
        );
        assert!(out.stderr.is_empty(), "{out:?}");

        // the table list is data: one JSON envelope on stdout
        let (code, out) = one_shot_output(crate::cli::OutputFormat::Json, &["\\dt"]).await;
        assert_eq!(code, 0);
        assert_eq!(out.stdout.len(), 1, "{out:?}");
        let value: serde_json::Value = serde_json::from_str(&out.stdout[0]).unwrap();
        assert!(value["rows"].as_array().unwrap().len() == 1, "{value}");
        assert!(out.stderr.is_empty(), "{out:?}");
    }

    /// `-o json` and `-o jsonl` write a SQL NULL as `null`, for every
    /// statement of a script, while an empty string and the text `NULL` or
    /// `\N` stay strings.
    #[tokio::test]
    async fn test_json_formats_carry_sql_null_through_scripts() {
        let script =
            "SELECT a, b FROM t ORDER BY a; SELECT NULL AS n, '' AS e; SELECT b FROM t WHERE a = 1";

        let (code, out) = one_shot_output(crate::cli::OutputFormat::Json, &[script]).await;
        assert_eq!(code, 0, "{out:?}");
        assert_eq!(
            out.stdout,
            vec![
                r#"{"columns":["a","b"],"rows":[["1",null],["2",""],["3","NULL"],["4","\\N"]],"row_count":4,"truncated":false}"#,
                r#"{"columns":["n","e"],"rows":[[null,""]],"row_count":1,"truncated":false}"#,
                r#"{"columns":["b"],"rows":[[null]],"row_count":1,"truncated":false}"#,
            ]
        );

        let (code, out) = one_shot_output(crate::cli::OutputFormat::Jsonl, &[script]).await;
        assert_eq!(code, 0, "{out:?}");
        assert_eq!(
            out.stdout,
            vec![
                "{\"a\":\"1\",\"b\":null}\n{\"a\":\"2\",\"b\":\"\"}\n{\"a\":\"3\",\"b\":\"NULL\"}\n{\"a\":\"4\",\"b\":\"\\\\N\"}",
                "{\"n\":null,\"e\":\"\"}",
                "{\"b\":null}",
            ]
        );
    }

    /// Table, expanded and CSV output are untouched by the NULL mask: SQLite
    /// still shows NULL as an empty cell.
    #[tokio::test]
    async fn test_table_expanded_and_csv_output_are_unchanged() {
        let query = "SELECT a, b FROM t ORDER BY a";

        let (code, csv) = one_shot_output(crate::cli::OutputFormat::Csv, &[query]).await;
        assert_eq!(code, 0);
        assert_eq!(csv.stdout, vec!["a,b\n1,\n2,\n3,NULL\n4,\\N"]);

        let (_, table) = one_shot_output(crate::cli::OutputFormat::Table, &[query]).await;
        assert_eq!(
            table.stdout,
            vec!["a | b   \n--+-----\n1 |     \n2 |     \n3 | NULL\n4 | \\N  \n(4 rows)\n"]
        );

        let (_, expanded) = one_shot_output(crate::cli::OutputFormat::Expanded, &[query]).await;
        assert_eq!(expanded.stdout.len(), 1);
        assert!(expanded.stdout[0].contains("Record 1"), "{expanded:?}");
        assert!(!expanded.stdout[0].contains("null"), "{expanded:?}");
    }

    /// -f files execute as pure SQL and missing files fail with exit 1.
    #[tokio::test]
    async fn test_one_shot_file_sources_over_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("files.db");
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());
        let script = dir.path().join("setup.sql");
        std::fs::write(&script, "CREATE TABLE f(x int); INSERT INTO f VALUES (42);").unwrap();

        let mut core = CliCore::new();
        let mut args = one_shot_args(&url, vec!["SELECT x FROM f".into()]);
        args.file = vec![script.display().to_string()];
        // Fallback ordering runs files before commands, so the SELECT sees
        // the table the script created
        core.handle_database_connection(&args).await.unwrap();
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);

        let mut args = one_shot_args(&url, vec![]);
        args.file = vec![dir.path().join("missing.sql").display().to_string()];
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 1);
    }

    /// A SQLite file holding one `marker` row, plus a saved session for it.
    async fn sqlite_marker_db(
        core: &mut CliCore,
        dir: &Path,
        name: &str,
        session: Option<&str>,
    ) -> String {
        let path = dir.join(format!("{name}.db"));
        std::fs::File::create(&path).unwrap();
        let url = format!("sqlite://{}", path.display());
        let mut setup = CliCore::new();
        let args = one_shot_args(
            &url,
            vec![format!(
                "CREATE TABLE marker(v text); INSERT INTO marker VALUES ('{name}');"
            )],
        );
        setup.handle_database_connection(&args).await.unwrap();
        assert_eq!(setup.handle_command_mode(&args).await.unwrap(), 0);
        if let Some(session) = session {
            core.config
                .save_session_from_connection_info(
                    session,
                    &ConnectionInfo::parse_url(&url).unwrap(),
                )
                .unwrap();
        }
        url
    }

    /// The `marker` row of the database the core is connected to.
    async fn marker_of(core: &mut CliCore) -> String {
        let rows = core
            .database
            .as_mut()
            .unwrap()
            .execute_query("SELECT v FROM marker")
            .await
            .unwrap();
        rows.last().unwrap()[0].clone()
    }

    fn unique_session(prefix: &str, dir: &Path) -> String {
        format!(
            "{prefix}-{}",
            dir.file_name().unwrap().to_string_lossy().replace('.', "")
        )
    }

    /// `\s <name>` really connects to the saved session and the commands after
    /// it run there; the switch records one recent connection.
    #[tokio::test]
    async fn test_session_switch_in_one_shot_runs_next_commands_on_new_database() {
        let dir = tempfile::tempdir().unwrap();
        let session = unique_session("switch-ok", dir.path());
        let mut core = CliCore::new();
        let url_a = sqlite_marker_db(&mut core, dir.path(), "a", None).await;
        sqlite_marker_db(&mut core, dir.path(), "b", Some(&session)).await;

        let args = one_shot_args(
            &url_a,
            vec![
                format!("\\s {session}"),
                "INSERT INTO marker VALUES ('written-after-switch')".into(),
            ],
        );
        core.handle_database_connection(&args).await.unwrap();
        assert_eq!(marker_of(&mut core).await, "a");
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);

        // Connected to b: the INSERT landed there, and a was never touched
        assert_eq!(marker_of(&mut core).await, "written-after-switch");
        let b_path = dir.path().join("b.db").display().to_string();
        let recents = core
            .config
            .get_recent_connections()
            .iter()
            .filter(|recent| recent.connection_url.contains(&b_path))
            .count();
        assert_eq!(recents, 1, "exactly one recent connection for the switch");
        // a was never touched
        let args_a = one_shot_args(&url_a, vec![]);
        let mut check = CliCore::new();
        check.handle_database_connection(&args_a).await.unwrap();
        assert_eq!(marker_of(&mut check).await, "a");
    }

    /// `sqlite:///shop.db` (v0.40.0, SQLAlchemy): the file in the current
    /// directory when it is not at `/shop.db`; an error naming both when
    /// neither exists; `sqlite:////shop.db` and a bare `/shop.db` stay strictly
    /// absolute. A session or recent entry written by 0.40.0 (`/shop.db`)
    /// reopens the same way, and what is recorded now is the resolved path.
    #[tokio::test]
    async fn test_sqlite_three_slash_url_falls_back_to_the_current_directory() {
        let cwd = std::env::current_dir().unwrap();
        let name = format!("dbc_three_slash_cli_{}", std::process::id());
        struct Remove(PathBuf);
        impl Drop for Remove {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _remove = Remove(cwd.join(format!("{name}.db")));
        let mut core = CliCore::new();
        sqlite_marker_db(&mut core, &cwd, &name, None).await;

        async fn marker_through(url: &str) -> Result<String, CliError> {
            let mut core = CliCore::new();
            core.handle_database_connection(&one_shot_args(url, vec![]))
                .await?;
            Ok(marker_of(&mut core).await)
        }

        // the relative form opens the file in the current directory
        let relative = format!("sqlite:///{name}.db");
        let mut opened = CliCore::new();
        opened
            .handle_database_connection(&one_shot_args(&relative, vec![]))
            .await
            .unwrap();
        assert_eq!(marker_of(&mut opened).await, name);
        // ... and what open_connection records is the file that was opened:
        // the absolute path, four slashes once stored
        let resolved = format!("sqlite:///{}", cwd.join(format!("{name}.db")).display());
        let history = CliCore::resolved_sqlite_history_url(&relative);
        core.config
            .add_recent_connection_auto_display(history, DatabaseType::SQLite, true)
            .unwrap();
        assert_eq!(
            core.config.get_recent_connections()[0].connection_url,
            resolved
        );
        assert_eq!(
            CliCore::resolved_sqlite_history_url("sqlite:////abs/x.db"),
            "sqlite:////abs/x.db"
        );

        // neither file exists: the error names both candidates
        let missing = format!("sqlite:///{name}_missing.db");
        let error = marker_through(&missing).await.unwrap_err().to_string();
        assert!(error.contains(&format!("'/{name}_missing.db'")), "{error}");
        assert!(
            error.contains(&cwd.join(format!("{name}_missing.db")).display().to_string()),
            "{error}"
        );

        // four slashes and a bare absolute path are exact
        assert!(
            marker_through(&format!("sqlite:////{name}.db"))
                .await
                .is_err()
        );
        assert!(marker_through(&format!("/{name}.db")).await.is_err());

        // an entry written by 0.40.0 for sqlite:///shop.db holds `/shop.db` and
        // reopens as that URL does (see the app crate's tests for the stored
        // form): the fallback opens the current directory's file and says so
        let mut legacy = CliCore::new();
        *legacy.captured.lock().unwrap() = Some(CapturedOutput::default());
        legacy
            .handle_database_connection(&one_shot_args(&relative, vec![]))
            .await
            .unwrap();
        let stderr = legacy
            .captured
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .stderr
            .join("\n");
        assert!(
            stderr.contains(&format!("/{name}.db does not exist"))
                && stderr.contains(&cwd.join(format!("{name}.db")).display().to_string()),
            "{stderr}"
        );
        // ... while a session saved by this version is exact: that file or an error
        let session = format!("three-slash-{name}");
        let exact_entry = ConnectionInfo::parse_url(&format!("sqlite:////{name}.db")).unwrap();
        core.config
            .save_session_from_connection_info(&session, &exact_entry)
            .unwrap();
        assert_eq!(
            core.config
                .get_session(&session)
                .unwrap()
                .reconstruct_connection_url()
                .unwrap(),
            format!("sqlite:////{name}.db")
        );
        assert!(
            marker_through(&format!("session://{session}"))
                .await
                .is_err()
        );
        // a session saved now keeps the absolute path of the resolved file
        let now = ConnectionInfo::parse_url(&relative).unwrap();
        core.config
            .save_session_from_connection_info(&session, &now)
            .unwrap();
        assert_eq!(
            core.config
                .get_session(&session)
                .unwrap()
                .file_path
                .as_deref(),
            Some(cwd.join(format!("{name}.db")).to_string_lossy().as_ref())
        );
        core.config.delete_session(&session).unwrap();
    }

    /// A failed switch (unknown session, unreachable target) keeps the old
    /// connection usable and stops the remaining sources with exit code 3.
    #[rstest::rstest]
    #[case::unknown_session(false)]
    #[case::unreachable_target(true)]
    #[tokio::test]
    async fn test_failed_session_switch_keeps_connection_and_stops(#[case] saved: bool) {
        let dir = tempfile::tempdir().unwrap();
        let session = unique_session("switch-bad", dir.path());
        let mut core = CliCore::new();
        let url_a = sqlite_marker_db(&mut core, dir.path(), "a", None).await;
        if saved {
            // A saved session whose directory does not exist
            let missing = dir.path().join("missing-dir").join("x.db");
            core.config
                .save_session_from_connection_info(
                    &session,
                    &ConnectionInfo::parse_url(&format!("sqlite://{}", missing.display())).unwrap(),
                )
                .unwrap();
        }

        let args = one_shot_args(
            &url_a,
            vec![
                format!("\\s {session}"),
                "INSERT INTO marker VALUES ('must-not-run')".into(),
            ],
        );
        core.handle_database_connection(&args).await.unwrap();
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 3);

        // The old connection still works and the second source never ran
        assert_eq!(marker_of(&mut core).await, "a");
        let rows = core
            .database
            .as_mut()
            .unwrap()
            .execute_query("SELECT count(*) FROM marker")
            .await
            .unwrap();
        assert_eq!(rows.last().unwrap()[0], "1");
    }

    /// `--read-only` (and a stricter state of the live connection) still
    /// applies after the switch.
    #[rstest::rstest]
    #[case::from_the_flag(true, false)]
    #[case::from_the_live_connection(false, true)]
    #[tokio::test]
    async fn test_session_switch_keeps_read_only(
        #[case] flag: bool,
        #[case] live_connection: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let session = unique_session("switch-ro", dir.path());
        let mut core = CliCore::new();
        let url_a = sqlite_marker_db(&mut core, dir.path(), "a", None).await;
        sqlite_marker_db(&mut core, dir.path(), "b", Some(&session)).await;
        core.run_overrides.read_only = flag;

        let args = one_shot_args(&url_a, vec![format!("\\s {session}")]);
        core.handle_database_connection(&args).await.unwrap();
        core.database
            .as_mut()
            .unwrap()
            .set_read_only(live_connection);
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);

        assert_eq!(marker_of(&mut core).await, "b");
        assert!(core.database.as_ref().unwrap().is_read_only());
        let args = one_shot_args(&url_a, vec!["INSERT INTO marker VALUES ('x')".into()]);
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 4);
    }

    /// A tunnel saved with a session is carried to the connection (SQLite has
    /// no tunnel support, which makes the switch fail visibly) and the live
    /// connection survives. A session without one switches normally.
    #[tokio::test]
    async fn test_session_switch_uses_the_saved_tunnel_and_survives_failure() {
        let dir = tempfile::tempdir().unwrap();
        let tunneled = unique_session("switch-tunnel", dir.path());
        let plain = unique_session("switch-plain", dir.path());
        let mut core = CliCore::new();
        let url_a = sqlite_marker_db(&mut core, dir.path(), "a", None).await;
        let url_b = sqlite_marker_db(&mut core, dir.path(), "b", Some(&plain)).await;
        let tunnel = crate::config::SSHTunnelConfig {
            enabled: true,
            ssh_host: "jump.example.com".to_string(),
            ssh_password: Some("hunter2".to_string()),
            ..Default::default()
        };
        core.config
            .save_session_with_ssh_tunnel(
                &tunneled,
                &ConnectionInfo::parse_url(&url_b).unwrap(),
                None,
                Some(&tunnel),
            )
            .unwrap();
        let saved = core.config.get_session(&tunneled).unwrap();
        assert_eq!(
            saved.ssh_tunnel.as_ref().unwrap().ssh_host,
            "jump.example.com"
        );
        assert!(saved.ssh_tunnel.as_ref().unwrap().ssh_password.is_none());

        let (resolved, resolved_tunnel) = core
            .handle_special_url_schemes(format!("session://{tunneled}"))
            .await
            .unwrap();
        assert!(resolved.starts_with("sqlite://"));
        assert_eq!(resolved_tunnel.unwrap().ssh_host, "jump.example.com");

        let args = one_shot_args(&url_a, vec![format!("\\s {tunneled}")]);
        core.handle_database_connection(&args).await.unwrap();
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 3);
        assert_eq!(marker_of(&mut core).await, "a");

        // The next session has no tunnel: nothing is inherited from the last
        let args = one_shot_args(&url_a, vec![format!("\\s {plain}")]);
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);
        assert_eq!(marker_of(&mut core).await, "b");
    }

    fn make_test_config_with_query(
        name: &str,
        query: &str,
        scope: NamedQueryScope,
    ) -> DbCrustConfig {
        let mut config = DbCrustConfig::default();
        config
            .add_named_query_with_scope(name, query, scope)
            .unwrap();
        config
    }

    #[test]
    fn test_parse_explicit_ssh_tunnel() {
        let mut core = CliCore::new();
        core.config = DbCrustConfig::default();

        let tunnel = core
            .parse_explicit_ssh_tunnel(Some("root@62.210.39.121"))
            .unwrap()
            .unwrap();
        assert!(tunnel.enabled);
        assert_eq!(tunnel.ssh_username.as_deref(), Some("root"));
        assert_eq!(tunnel.ssh_host, "62.210.39.121");
        assert_eq!(tunnel.ssh_port, None);

        let tunnel = core
            .parse_explicit_ssh_tunnel(Some("admin@bastion.example.com:2222"))
            .unwrap()
            .unwrap();
        assert_eq!(tunnel.ssh_username.as_deref(), Some("admin"));
        assert_eq!(tunnel.ssh_host, "bastion.example.com");
        assert_eq!(tunnel.ssh_port, Some(2222));

        assert!(core.parse_explicit_ssh_tunnel(None).unwrap().is_none());
        assert!(core.parse_explicit_ssh_tunnel(Some("")).is_err());
        assert!(core.parse_explicit_ssh_tunnel(Some("root@")).is_err());
    }

    #[test]
    fn test_normalize_connection_target_infers_file_formats() {
        // Relative paths resolve to an absolute path joined against cwd, so the
        // built URL is stable across the `url` round-trip (the previous
        // `csv:///./data.csv` shape was silently collapsed to a root-absolute
        // `/data.csv` by the `url` crate). The expected URL embeds cwd, so the
        // assertion stays accurate regardless of where the suite is invoked from.
        let cwd = std::env::current_dir().unwrap();

        assert_eq!(
            CliCore::normalize_connection_target("data.csv"),
            format!("csv://{}/data.csv", cwd.to_string_lossy())
        );
        assert_eq!(
            CliCore::normalize_connection_target("events.ndjson"),
            format!("json://{}/events.ndjson", cwd.to_string_lossy())
        );
        assert_eq!(
            CliCore::normalize_connection_target("warehouse.parquet"),
            format!("parquet://{}/warehouse.parquet", cwd.to_string_lossy())
        );
        assert_eq!(
            CliCore::normalize_connection_target("app.sqlite"),
            // four slashes: a path typed as a path is exactly that file
            format!("sqlite:///{}/app.sqlite", cwd.to_string_lossy())
        );
        // Inferred in every build, so one without DuckDB says so rather than
        // sending the path to PostgreSQL
        assert_eq!(
            CliCore::normalize_connection_target("warehouse.duckdb"),
            format!("duckdb://{}/warehouse.duckdb", cwd.to_string_lossy())
        );
        assert_eq!(
            CliCore::normalize_connection_target("warehouse.ddb"),
            format!("duckdb://{}/warehouse.ddb", cwd.to_string_lossy())
        );
    }

    #[test]
    fn test_file_picker_lists_duckdb_files_only_when_the_connector_is_compiled() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.duckdb", "b.ddb", "c.csv", "d.txt"] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        let listed: Vec<String> = CliCore::compatible_files_in_directory(dir.path())
            .unwrap()
            .into_iter()
            .map(|(display, _)| display)
            .collect();
        let duckdb = cfg!(feature = "duckdb");
        assert_eq!(
            listed.iter().any(|f| f == "a.duckdb (DuckDB)"),
            duckdb,
            "{listed:?}"
        );
        assert_eq!(
            listed.iter().any(|f| f == "b.ddb (DuckDB)"),
            duckdb,
            "{listed:?}"
        );
        assert!(!listed.iter().any(|f| f.starts_with("d.txt")));
        assert_eq!(
            CliCore::supported_file_extensions().contains("*.duckdb"),
            duckdb
        );
    }

    /// Elasticsearch `?timeout=1` is honoured: a server that accepts the
    /// connection and never answers fails the connection after about a
    /// second instead of hanging.
    #[cfg(feature = "elasticsearch")]
    #[tokio::test]
    async fn test_elasticsearch_timeout_option_bounds_a_silent_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _holder = std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().take(4).flatten().collect();
            std::thread::sleep(std::time::Duration::from_secs(8));
            drop(held);
        });
        let url = format!("elasticsearch://127.0.0.1:{port}?timeout=1");
        let mut core = CliCore::new();
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            core.handle_database_connection(&one_shot_args(&url, vec!["select 1".into()])),
        )
        .await;
        assert!(result.is_ok(), "the request was not bounded by timeout=1");
        assert!(result.unwrap().is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    /// `\\ef` into a pipe and `\\ex` into a file: the plan only, no colour
    /// codes, emoji or grade.
    #[tokio::test]
    async fn test_explain_output_to_a_pipe_or_a_file_is_plain() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let export = format!("\\ex SELECT * FROM t {}", file.path().display());
        let (code, out) = one_shot_output(
            crate::cli::OutputFormat::Table,
            &["\\ef SELECT * FROM t", &export],
        )
        .await;
        assert_eq!(code, 0);
        let exported = std::fs::read_to_string(file.path()).unwrap();
        for text in [out.stdout.join("\n"), exported] {
            assert!(text.contains("Query Plan"), "{text}");
            assert!(!text.contains('\u{1b}'), "{text:?}");
            assert!(
                !text.contains("Performance Grade") && !text.contains("Status:"),
                "{text}"
            );
            assert!(
                text.chars()
                    .all(|c| !matches!(c as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF)),
                "{text}"
            );
        }
    }

    /// Deleting a session that does not exist is an error, not a success.
    #[tokio::test]
    async fn test_deleting_an_unknown_session_fails() {
        let (code, out) = one_shot_output(
            crate::cli::OutputFormat::Table,
            &["\\sd no-such-session-v1last"],
        )
        .await;
        assert_eq!(code, 1);
        assert!(
            out.stderr.join("\n").contains("not found"),
            "{:?}",
            out.stderr
        );
        assert!(!out.stdout.join("\n").contains("deleted successfully"));
    }

    /// A saved query with `$@` cannot be tested before it is called: it is
    /// saved, and the answer says it was not tested.
    #[tokio::test]
    async fn test_a_query_with_parameters_is_saved_untested() {
        let (code, out) = one_shot_output(
            crate::cli::OutputFormat::Table,
            &["\\ns -g v1last_in_list SELECT * FROM t WHERE a IN ($@)"],
        )
        .await;
        assert_eq!(code, 0, "{:?}", out.stderr);
        let text = out.stdout.join("\n");
        assert!(text.contains("saved successfully"), "{text}");
        assert!(text.contains("Not tested before saving"), "{text}");
        let (code, _) =
            one_shot_output(crate::cli::OutputFormat::Table, &["\\nd v1last_in_list"]).await;
        assert_eq!(code, 0);
    }

    /// A bare target that is a path is never taken for a PostgreSQL host.
    #[test]
    fn test_a_mistyped_file_name_is_not_a_postgres_host() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("notes.txt");
        std::fs::write(&real, "x").unwrap();
        let check = |target: &str| {
            CliCore::mistyped_file_target(target, &CliCore::normalize_connection_target(target))
        };
        for missing in [
            "./nothere.txt",
            "../up/x",
            "/no/such/file",
            "~/nothere",
            "sub/dir/file",
            "C:\\data\\x",
            "C:/data/x",
            ".\\x",
        ] {
            let message = check(missing).unwrap_or_default();
            assert!(message.contains("does not exist"), "{missing}: {message}");
        }
        let message = check(&real.to_string_lossy()).unwrap();
        assert!(
            message.contains("not a file type dbcrust opens"),
            "{message}"
        );
        // hosts and URLs keep their meaning
        for target in [
            "localhost/mydb",
            "localhost:5432/mydb",
            "user@db.example.com/shop",
            "db.example.com/shop",
            "myhost",
            "postgres://h/db",
            "ordrs.csv",
            // one separator, no file type, no such directory: host/database
            "myserver/mydb",
            "postgres/app?sslmode=disable",
            "sub/dir",
        ] {
            assert_eq!(check(target), None, "{target}");
        }
        // an existing directory as the first part makes it a path
        let first = dir.path().join("exists");
        std::fs::create_dir(&first).unwrap();
        let target = format!("{}/db", first.display());
        assert!(CliCore::looks_like_path(&target));
        assert!(CliCore::looks_like_path("a/b/c"));
        assert!(!CliCore::looks_like_path("myserver/mydb"));
    }

    /// `myserver/mydb` is a host and a database; when the host does not
    /// resolve, the error also says no such file exists.
    #[test]
    fn test_an_unresolved_bare_host_also_says_no_such_file() {
        let core = CliCore::new();
        let message = "Failed to create database client: failed to lookup address information: Name or service not known";
        assert_eq!(core.bare_target_hint(message), message);
        *core.bare_target.lock().unwrap() = Some("myserver/mydb".to_string());
        let hinted = core.bare_target_hint(message);
        assert!(
            hinted.contains("No file or directory named 'myserver/mydb' exists either"),
            "{hinted}"
        );
        // a refused connection is not a resolution failure: no hint
        let refused = "Connection refused (os error 111)";
        assert_eq!(core.bare_target_hint(refused), refused);
    }

    #[test]
    fn test_normalize_connection_target_keeps_postgres_default_for_non_files() {
        assert_eq!(
            CliCore::normalize_connection_target("localhost:5432/mydb"),
            "postgres://localhost:5432/mydb"
        );
        assert_eq!(
            CliCore::normalize_connection_target("postgres://localhost/mydb"),
            "postgres://localhost/mydb"
        );
    }

    #[test]
    fn test_file_url_builder_preserves_queries_and_relative_paths() {
        // Relative paths are resolved to absolute against cwd before encoding,
        // so the resulting URL survives `Url::parse` without the `./` dot-segment
        // being collapsed into a root-absolute path. Query params are preserved.
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            CliCore::build_file_url_from_path("logs/*.csv?header=false"),
            Some(format!(
                "csv://{}/logs/*.csv?header=false",
                cwd.to_string_lossy()
            ))
        );
        assert_eq!(
            CliCore::build_file_url_from_path("exports/data.tsv?header=true"),
            Some(format!(
                "csv://{}/exports/data.tsv?header=true&delimiter=%09",
                cwd.to_string_lossy()
            ))
        );
    }

    #[test]
    fn test_file_url_builder_encodes_spaces() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            CliCore::build_file_url_from_path("my data.csv"),
            Some(format!("csv://{}/my%20data.csv", cwd.to_string_lossy()))
        );
    }

    #[test]
    fn test_normalize_file_scheme_path_variants() {
        assert_eq!(CliCore::normalize_file_scheme_path(""), "");
        assert_eq!(CliCore::normalize_file_scheme_path("data.csv"), "data.csv");
        assert_eq!(
            CliCore::normalize_file_scheme_path("/./data.csv"),
            "./data.csv"
        );
        assert_eq!(
            CliCore::normalize_file_scheme_path("/tmp/data.csv"),
            "/tmp/data.csv"
        );
        assert_eq!(
            CliCore::normalize_file_scheme_path("/tmp/my%20data.csv"),
            "/tmp/my data.csv"
        );
    }

    /// Regression test for the v0.31.1 bug where a relative `dbc data.parquet`
    /// produced `parquet:///./data.parquet`, which `Url::parse` collapsed to the
    /// root-absolute path `/data.parquet`. DataFusion then registered an empty
    /// listing table for the nonexistent root-level file, so `\d` and `SELECT *`
    /// returned nothing even though the file existed under cwd.
    ///
    /// The fix resolves relative paths to absolute before encoding, so the
    /// `parse_url` round-trip must yield a `file_path` that actually points at
    /// the file the user named (resolved against cwd).
    #[test]
    fn test_file_url_round_trips_relative_path_to_existing_file() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let file_path = dir.path().join("data.csv");
        std::fs::write(&file_path, "id,name\n1,Alice\n").unwrap();

        let dir_name = dir.path().file_name().unwrap().to_str().unwrap();
        let relative = format!("{dir_name}/data.csv");

        let url = CliCore::build_file_url_from_path(&relative).unwrap();
        // The built URL must not contain a `./` segment, which the `url` crate
        // would collapse into a root-absolute path.
        assert!(
            !url.contains("/./"),
            "file URL still contains a dot-segment: {url}"
        );

        let info = ConnectionInfo::parse_url(&url).unwrap();
        let resolved = info.file_path.expect("file_path was None after round-trip");
        // The round-tripped path must resolve to a real file identical to the
        // one we created under cwd.
        let canonical_created = std::fs::canonicalize(&file_path).unwrap();
        let canonical_resolved = std::fs::canonicalize(&resolved)
            .unwrap_or_else(|_| panic!("round-tripped path did not resolve: {resolved}"));
        assert_eq!(canonical_created, canonical_resolved);
    }

    /// Same regression guard as above, but for the bare-filename form
    /// (`dbc data.parquet`) and the explicit-dot form (`./data.parquet`),
    /// both of which triggered the bug under v0.31.1.
    #[test]
    fn test_file_url_round_trips_bare_and_dot_relative_paths() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let file_path = dir.path().join("metrics.csv");
        std::fs::write(&file_path, "id,value\n1,42\n").unwrap();

        let dir_name = dir.path().file_name().unwrap().to_str().unwrap();
        for relative in [
            format!("{dir_name}/metrics.csv"),
            format!("./{dir_name}/metrics.csv"),
        ] {
            let url = CliCore::build_file_url_from_path(&relative).unwrap();
            assert!(!url.contains("/./"), "dot-segment survived in {url}");
            let info = ConnectionInfo::parse_url(&url).unwrap();
            let resolved = info.file_path.expect("file_path was None");
            assert_eq!(
                std::fs::canonicalize(&file_path).unwrap(),
                std::fs::canonicalize(&resolved).unwrap(),
                "round-trip mismatch for input {relative:?}"
            );
        }
    }

    /// A glob keeps its wildcards through the file URL round trip, and a bare
    /// `?` in a command-line path still starts the options (so a wildcard `?`
    /// must be written `%3F` in a URL), decoded exactly once.
    #[test]
    fn test_file_url_round_trips_globs_and_encoded_question_marks() {
        // `?header=…` after a pattern is the option query, not part of the path
        let url = CliCore::build_file_url_from_path("/data/logs/app-*.csv?header=false").unwrap();
        let info = ConnectionInfo::parse_url(&url).unwrap();
        assert_eq!(info.file_path.as_deref(), Some("/data/logs/app-*.csv"));
        assert_eq!(
            info.options.get("header").map(String::as_str),
            Some("false")
        );

        // `**` and character classes survive; the class brackets are encoded in
        // the URL and decoded once
        let url = CliCore::build_file_url_from_path("/data/logs/**/part-[0-9].csv").unwrap();
        let info = ConnectionInfo::parse_url(&url).unwrap();
        assert_eq!(
            info.file_path.as_deref(),
            Some("/data/logs/**/part-[0-9].csv")
        );

        // An explicit URL spells a wildcard `?` as %3F
        let info = ConnectionInfo::parse_url("csv:///data/logs/app-%3F.csv?header=false").unwrap();
        assert_eq!(info.file_path.as_deref(), Some("/data/logs/app-?.csv"));
        assert_eq!(
            info.options.get("header").map(String::as_str),
            Some("false")
        );
    }

    #[test]
    fn test_resolve_named_query_match_with_args() {
        let config = make_test_config_with_query(
            "check_migration",
            "SELECT * FROM migrations WHERE app = '$1'",
            NamedQueryScope::Global,
        );
        let result = resolve_named_query("check_migration auth", &config, None, None);
        assert_eq!(
            result,
            Some(("check_migration".to_string(), vec!["auth".to_string()]))
        );
    }

    #[test]
    fn test_resolve_named_query_match_multiple_args() {
        let config = make_test_config_with_query(
            "is_migration_applied",
            "SELECT applied FROM django_migrations WHERE app = '$1' AND name = '$2'",
            NamedQueryScope::Global,
        );
        let result = resolve_named_query(
            "is_migration_applied frontend_tools 0002_delete",
            &config,
            None,
            None,
        );
        assert_eq!(
            result,
            Some((
                "is_migration_applied".to_string(),
                vec!["frontend_tools".to_string(), "0002_delete".to_string()]
            ))
        );
    }

    #[test]
    fn test_resolve_named_query_quoted_arguments_stay_whole() {
        let config = make_test_config_with_query(
            "is_applied",
            "SELECT applied FROM m WHERE app = '$1' AND name = '$2'",
            NamedQueryScope::Global,
        );
        let result = resolve_named_query(r#"is_applied "accounts core" 001"#, &config, None, None);
        assert_eq!(
            result,
            Some((
                "is_applied".to_string(),
                vec![r#""accounts core""#.to_string(), "001".to_string()]
            ))
        );
    }

    #[test]
    fn test_resolve_named_query_trailing_semicolon() {
        let config = make_test_config_with_query("show_users", "SELECT 1", NamedQueryScope::Global);
        assert_eq!(
            resolve_named_query("show_users;", &config, None, None),
            Some(("show_users".to_string(), vec![]))
        );
        assert_eq!(
            resolve_named_query("show_users 5;", &config, None, None),
            Some(("show_users".to_string(), vec!["5".to_string()]))
        );
    }

    #[test]
    fn test_resolve_named_query_match_no_args() {
        let config = make_test_config_with_query(
            "show_users",
            "SELECT * FROM users",
            NamedQueryScope::Global,
        );
        let result = resolve_named_query("show_users", &config, None, None);
        assert_eq!(result, Some(("show_users".to_string(), vec![])));
    }

    #[test]
    fn test_resolve_named_query_no_match() {
        let config = DbCrustConfig::default();
        let result = resolve_named_query("nonexistent_query arg1", &config, None, None);
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_named_query_empty_input() {
        let config = DbCrustConfig::default();
        let result = resolve_named_query("", &config, None, None);
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_named_query_whitespace_only() {
        let config = DbCrustConfig::default();
        let result = resolve_named_query("   ", &config, None, None);
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_named_query_sql_keyword_select_rejected() {
        let config = make_test_config_with_query("select", "SELECT 1", NamedQueryScope::Global);
        let result = resolve_named_query("SELECT * FROM users", &config, None, None);
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_named_query_sql_keyword_case_insensitive() {
        let config = make_test_config_with_query("select", "SELECT 1", NamedQueryScope::Global);
        let result = resolve_named_query("select * FROM users", &config, None, None);
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_named_query_sql_keywords_all_rejected() {
        let config =
            make_test_config_with_query("placeholder", "SELECT 1", NamedQueryScope::Global);
        for keyword in dbcrust_core::named_query::RESERVED_FIRST_WORDS {
            let input = format!("{keyword} something");
            let result = resolve_named_query(&input, &config, None, None);
            assert_eq!(result, None, "SQL keyword '{keyword}' should be rejected");
        }
    }

    #[test]
    fn test_resolve_named_query_scoped_global() {
        let config = make_test_config_with_query("my_query", "SELECT 1", NamedQueryScope::Global);
        // Global queries should match regardless of db_type context
        let result =
            resolve_named_query("my_query", &config, Some(&DatabaseType::PostgreSQL), None);
        assert_eq!(result, Some(("my_query".to_string(), vec![])));
    }

    #[test]
    fn test_resolve_named_query_scoped_database_type() {
        let config = make_test_config_with_query(
            "pg_query",
            "SELECT * FROM pg_tables",
            NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL),
        );

        // Should match when db_type is PostgreSQL
        let result =
            resolve_named_query("pg_query", &config, Some(&DatabaseType::PostgreSQL), None);
        assert_eq!(result, Some(("pg_query".to_string(), vec![])));

        // Should NOT match when db_type is MySQL
        let result = resolve_named_query("pg_query", &config, Some(&DatabaseType::MySQL), None);
        assert_eq!(result, None);

        // Should NOT match when no db_type context
        let result = resolve_named_query("pg_query", &config, None, None);
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_named_query_scoped_session() {
        let config = make_test_config_with_query(
            "session_query",
            "SELECT 1",
            NamedQueryScope::Session("my_session_123".to_string()),
        );

        // Should match with correct session
        let result = resolve_named_query("session_query", &config, None, Some("my_session_123"));
        assert_eq!(result, Some(("session_query".to_string(), vec![])));

        // Should NOT match with wrong session
        let result = resolve_named_query("session_query", &config, None, Some("other_session"));
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_named_query_scope_priority() {
        let mut config = DbCrustConfig::default();
        config
            .add_named_query_with_scope("my_query", "SELECT 'global'", NamedQueryScope::Global)
            .unwrap();
        config
            .add_named_query_with_scope(
                "my_query",
                "SELECT 'postgres'",
                NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL),
            )
            .unwrap();

        // With PostgreSQL context, should resolve (scope priority handled by find_by_name)
        let result = resolve_named_query(
            "my_query arg1",
            &config,
            Some(&DatabaseType::PostgreSQL),
            None,
        );
        assert!(result.is_some());
        assert_eq!(result.unwrap().0, "my_query");
    }

    #[test]
    fn test_resolve_named_query_preserves_arg_order() {
        let config =
            make_test_config_with_query("multi_arg", "SELECT $1, $2, $3", NamedQueryScope::Global);
        let result = resolve_named_query("multi_arg first second third", &config, None, None);
        assert_eq!(
            result,
            Some((
                "multi_arg".to_string(),
                vec![
                    "first".to_string(),
                    "second".to_string(),
                    "third".to_string()
                ]
            ))
        );
    }

    #[test]
    fn test_resolve_named_query_extra_whitespace() {
        let config = make_test_config_with_query("my_query", "SELECT $1", NamedQueryScope::Global);
        let result = resolve_named_query("my_query   arg1   arg2", &config, None, None);
        assert_eq!(
            result,
            Some((
                "my_query".to_string(),
                vec!["arg1".to_string(), "arg2".to_string()]
            ))
        );
    }

    #[test]
    fn test_resolve_named_query_does_not_match_partial() {
        let config = make_test_config_with_query("check", "SELECT 1", NamedQueryScope::Global);
        // "check_migration" should NOT match "check"
        let result = resolve_named_query("check_migration arg1", &config, None, None);
        assert_eq!(result, None);
    }

    /// A blank line ends a call: `search x` and `select 2` are two paragraphs,
    /// as the desktop app reads them; the command line never takes the second
    /// as arguments of the first.
    #[test]
    fn test_resolve_named_query_stops_at_a_blank_line() {
        let config = make_test_config_with_query("search", "SELECT $*", NamedQueryScope::Global);
        assert_eq!(
            resolve_named_query("search x\n\nselect 2", &config, None, None),
            None
        );
        assert_eq!(
            resolve_named_query("search x\nselect 2", &config, None, None),
            Some((
                "search".to_string(),
                vec!["x".to_string(), "select".to_string(), "2".to_string()]
            ))
        );
    }

    /// A SQLite file with `people` (3 rows), connected, as the interactive
    /// loop holds it.
    async fn interactive_over_people(
        dir: &tempfile::TempDir,
    ) -> (CliCore, Arc<Mutex<Database>>, String) {
        let db_path = dir.path().join("glued.db");
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());
        let mut core = CliCore::new();
        let args = one_shot_args(
            &url,
            vec!["CREATE TABLE people(id int); INSERT INTO people VALUES (1),(2),(3);".into()],
        );
        core.handle_database_connection(&args).await.unwrap();
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);
        let db = Arc::new(Mutex::new(core.database.take().unwrap()));
        (core, db, url)
    }

    // The test is single-task: the lock is held across the query on purpose.
    #[allow(clippy::await_holding_lock)]
    async fn people_left(db: &Arc<Mutex<Database>>) -> String {
        let rows = db
            .lock()
            .unwrap()
            .execute_query("SELECT count(*) FROM people")
            .await
            .unwrap();
        format!("{rows:?}")
    }

    /// The typed line is sent as one statement: `returning id count_people`
    /// is a DELETE with an alias. With a saved query of that name, it does not
    /// run: nothing is sent and every row is still there.
    #[tokio::test]
    async fn test_interactive_refuses_a_delete_glued_to_a_saved_call_and_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut core, db, _) = interactive_over_people(&dir).await;
        let config = Arc::new(Mutex::new(make_test_config_with_query(
            "count_people",
            "select count(*) from people",
            NamedQueryScope::Global,
        )));
        let flag = Arc::new(AtomicBool::new(false));
        for text in [
            "delete from people returning id\n\ncount_people",
            "delete from people returning id\n\n/* note */\n\ncount_people",
            "delete from people returning id\n\n/*! note */\n\ncount_people",
            "delete from people returning id\n\ncount_people; -- note",
            &format!(
                "delete from people returning id\n{}\ncount_people",
                " ".repeat(262_144)
            ),
        ] {
            let result = core
                .execute_sql_interactive(text, &db, &config, &flag)
                .await;
            let error = result.expect_err(text).to_string();
            assert!(error.contains("count_people is a saved query"), "{error}");
            assert!(people_left(&db).await.contains('3'), "rows of {text:?}");
        }
        // A read next to a call is still allowed through the same door, and
        // so is the delete once it is on its own (no saved query is involved).
        core.execute_sql_interactive("select 1\n\ncount_people", &db, &config, &flag)
            .await
            .ok();
        core.execute_sql_interactive("delete from people where id = 1", &db, &config, &flag)
            .await
            .unwrap();
        assert!(people_left(&db).await.contains('2'));
    }

    /// Without a saved query by that name nothing changes: the same text runs
    /// as it always did.
    #[tokio::test]
    async fn test_interactive_text_runs_as_before_without_the_saved_query() {
        let dir = tempfile::tempdir().unwrap();
        let (mut core, db, _) = interactive_over_people(&dir).await;
        let config = Arc::new(Mutex::new(DbCrustConfig::default()));
        let flag = Arc::new(AtomicBool::new(false));
        core.execute_sql_interactive(
            "delete from people returning id\n\ncount_people",
            &db,
            &config,
            &flag,
        )
        .await
        .unwrap();
        assert!(people_left(&db).await.contains('0'));
    }

    /// `-c`/`-f` never read saved queries for the text between statements: a
    /// script means the same with or without queries on this machine.
    #[tokio::test]
    async fn test_one_shot_text_is_not_judged_by_saved_queries() {
        let dir = tempfile::tempdir().unwrap();
        let (mut core, db, url) = interactive_over_people(&dir).await;
        core.database = Arc::try_unwrap(db).ok().map(|m| m.into_inner().unwrap());
        core.config = make_test_config_with_query(
            "count_people",
            "select count(*) from people",
            NamedQueryScope::Global,
        );
        let args = one_shot_args(
            &url,
            vec!["delete from people returning id\n\ncount_people".into()],
        );
        // The same as without the saved query (an alias after a blank line
        // is whatever SQL makes of it): exit code 0 and the rows gone.
        assert_eq!(core.handle_command_mode(&args).await.unwrap(), 0);
        let rows = core
            .database
            .as_mut()
            .unwrap()
            .execute_query("SELECT count(*) FROM people")
            .await
            .unwrap();
        assert!(format!("{rows:?}").contains('0'), "{rows:?}");
    }

    /// Words v0.40.0 refused as a command name stay refused: a saved query
    /// called `vacuum` is not what `VACUUM users` runs.
    #[test]
    fn test_resolve_named_query_refuses_the_words_of_v0_40_0() {
        for word in [
            "vacuum", "copy", "use", "table", "pragma", "attach", "values",
        ] {
            let config = make_test_config_with_query(word, "SELECT 1", NamedQueryScope::Global);
            assert_eq!(
                resolve_named_query(&format!("{word} users"), &config, None, None),
                None,
                "{word}"
            );
        }
    }

    // -- session switch: display state, interrupt flag, interactive outcome --

    use reedline::Prompt as _;

    fn rendered(prompt: &DbPrompt) -> String {
        prompt.render_prompt_left().into_owned()
    }

    /// The user's runtime toggles survive a switch; a Ctrl-C'd query's leftover
    /// interrupt flag does not make the switch fail.
    #[tokio::test]
    async fn test_switch_keeps_display_toggles_and_clears_a_stale_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        let session = unique_session("switch-toggles", dir.path());
        let mut core = CliCore::new();
        sqlite_marker_db(&mut core, dir.path(), "a", None).await;
        sqlite_marker_db(&mut core, dir.path(), "b", Some(&session)).await;
        let url_a = format!("sqlite://{}", dir.path().join("a.db").display());
        core.handle_database_connection(&one_shot_args(&url_a, vec![]))
            .await
            .unwrap();
        {
            let db = core.database.as_mut().unwrap();
            db.toggle_expanded_display();
            db.toggle_explain_mode();
            db.toggle_column_select_mode();
            db.set_output_format(crate::cli::OutputFormat::Json);
        }
        // The flag of this thread (the process-wide one is shared by the
        // parallel tests): a Ctrl-C'd query leaves it set
        let flag = Arc::new(AtomicBool::new(true));
        crate::database::set_thread_interrupt_flag(Some(flag.clone()));

        let db_arc = Arc::new(Mutex::new(core.database.take().unwrap()));
        let mut script = String::from("SELECT 1");
        let mut prompt = DbPrompt::new("u".into(), "a".into());
        let switched = core
            .switch_session(&session, &db_arc, &mut script, &mut prompt)
            .await;
        crate::database::set_thread_interrupt_flag(None);
        switched.unwrap();

        assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
        let db = db_arc.lock().unwrap();
        assert!(db.is_expanded_display());
        assert!(db.is_explain_mode());
        assert!(db.is_column_select_mode());
        assert_eq!(db.output_format(), crate::cli::OutputFormat::Json);
        assert!(db.get_current_db().ends_with("b.db") || db.get_current_db().contains('b'));
    }

    /// The interactive `\s <name>` end to end as far as no terminal is needed:
    /// the outcome is `Switched`, the pending script and AI state are gone, the
    /// prompt names the new database, the shared config carries the recent
    /// connection, and the rebuilt history/completer belong to the new
    /// connection and still hold this run's commands.
    #[tokio::test]
    async fn test_interactive_switch_rebuilds_everything_tied_to_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let session = unique_session("switch-repl", dir.path());
        let mut core = CliCore::new();
        let url_a = sqlite_marker_db(&mut core, dir.path(), "a", None).await;
        let url_b = sqlite_marker_db(&mut core, dir.path(), "b", Some(&session)).await;
        core.handle_database_connection(&one_shot_args(&url_a, vec![]))
            .await
            .unwrap();
        let db_arc = Arc::new(Mutex::new(core.database.take().unwrap()));
        let config_arc = Arc::new(Mutex::new(core.config.clone()));
        let full_line_buffer = Arc::new(Mutex::new(None::<String>));
        let interrupt = Arc::new(AtomicBool::new(false));
        let (user, db_name) = {
            let db = db_arc.lock().unwrap();
            (db.get_username().to_string(), db.get_current_db())
        };
        let mut prompt = DbPrompt::new(user, db_name);
        let before = rendered(&prompt);
        let mut script = String::from("SELECT pending");
        #[cfg(feature = "ai")]
        {
            core.ai_conversation
                .add_exchange("how many orders", "SELECT count(*) FROM orders");
            core.agentic_conversation
                .add_exchange("why slow", "because");
        }

        // The history of a, with a command typed in this run
        let history_a = core.build_history(&db_arc);
        let mut editor = reedline::Reedline::create().with_history(history_a);
        editor
            .history_mut()
            .save(reedline::HistoryItem::from_command_line(
                "SELECT typed_before_the_switch",
            ))
            .unwrap();

        let outcome = core
            .execute_backslash_command_interactive(
                &format!("\\s {session}"),
                &db_arc,
                &config_arc,
                &mut script,
                &interrupt,
                &mut prompt,
            )
            .await
            .unwrap();
        assert_eq!(outcome, InteractiveOutcome::Switched);
        assert!(
            script.is_empty(),
            "the pending script belongs to the old connection"
        );
        assert_ne!(rendered(&prompt), before);
        #[cfg(feature = "ai")]
        assert!(core.ai_conversation.is_empty() && core.agentic_conversation.is_empty());
        let b_path = dir.path().join("b.db").display().to_string();
        assert!(
            config_arc
                .lock()
                .unwrap()
                .get_recent_connections()
                .iter()
                .any(|r| r.connection_url.contains(&b_path)),
            "the shared config got the recent connection back"
        );
        assert!(url_b.contains(&b_path));

        // Rebuild: the new history is the new connection's, the completer is a
        // fresh one, and nothing typed so far is lost
        let mut editor =
            core.reopen_for_switched_connection(editor, &db_arc, &config_arc, &full_line_buffer);
        let _ = &mut editor;
        // a's history file kept the command typed before the switch
        let mut again = reedline::Reedline::create().with_history({
            let a_core_db = {
                let mut other = CliCore::new();
                other
                    .handle_database_connection(&one_shot_args(&url_a, vec![]))
                    .await
                    .unwrap();
                Arc::new(Mutex::new(other.database.take().unwrap()))
            };
            core.build_history(&a_core_db)
        });
        let items = again
            .history_mut()
            .search(reedline::SearchQuery::everything(
                reedline::SearchDirection::Backward,
                None,
            ))
            .unwrap();
        assert!(
            items
                .iter()
                .any(|i| i.command_line == "SELECT typed_before_the_switch"),
            "the old connection's history was flushed before it was replaced"
        );
        // ...and the new editor serves b's own (empty) history
        let b_items = editor
            .history_mut()
            .search(reedline::SearchQuery::everything(
                reedline::SearchDirection::Backward,
                None,
            ))
            .unwrap();
        assert!(
            !b_items
                .iter()
                .any(|i| i.command_line == "SELECT typed_before_the_switch")
        );
    }

    /// Switching to the connection that is already open reopens the same
    /// history file: this run's commands must still be there afterwards.
    #[tokio::test]
    async fn test_switch_to_the_same_connection_keeps_this_runs_history() {
        let dir = tempfile::tempdir().unwrap();
        let session = unique_session("switch-same", dir.path());
        let mut core = CliCore::new();
        let url_a = sqlite_marker_db(&mut core, dir.path(), "a", Some(&session)).await;
        core.handle_database_connection(&one_shot_args(&url_a, vec![]))
            .await
            .unwrap();
        let db_arc = Arc::new(Mutex::new(core.database.take().unwrap()));
        let config_arc = Arc::new(Mutex::new(core.config.clone()));
        let full_line_buffer = Arc::new(Mutex::new(None::<String>));

        let mut editor = reedline::Reedline::create().with_history(core.build_history(&db_arc));
        editor
            .history_mut()
            .save(reedline::HistoryItem::from_command_line(
                "SELECT still_reachable_after_the_switch",
            ))
            .unwrap();
        let mut editor =
            core.reopen_for_switched_connection(editor, &db_arc, &config_arc, &full_line_buffer);
        let items = editor
            .history_mut()
            .search(reedline::SearchQuery::everything(
                reedline::SearchDirection::Backward,
                None,
            ))
            .unwrap();
        assert!(
            items
                .iter()
                .any(|i| i.command_line == "SELECT still_reachable_after_the_switch"),
            "{items:?}"
        );
    }

    #[test]
    fn test_one_shot_error_is_a_json_object_under_json_formats() {
        let mut core = CliCore::new();
        core.run_overrides.format = crate::cli::OutputFormat::Jsonl;
        let text = core.one_shot_error_text("connection_error", "Session 'x' not found.");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["error"]["code"], "connection_error");
        assert_eq!(value["error"]["message"], "Session 'x' not found.");
        core.run_overrides.format = crate::cli::OutputFormat::Table;
        assert_eq!(
            core.one_shot_error_text("connection_error", "Session 'x' not found."),
            "Session 'x' not found."
        );
    }

    /// Switching to the DuckDB file that is already open does nothing instead of
    /// opening it twice; a different file, memory databases, other engines and
    /// two read-only openings are not "the same".
    #[rstest::rstest]
    #[case::same_file("a.duckdb", "a.duckdb", true)]
    #[case::same_file_other_spelling("a.duckdb", "sub/../a.duckdb", true)]
    #[case::other_file("a.duckdb", "b.duckdb", false)]
    #[case::both_read_only(
        "a.duckdb?access_mode=read_only",
        "a.duckdb?access_mode=read_only",
        false
    )]
    #[case::one_read_only("a.duckdb", "a.duckdb?access_mode=read_only", true)]
    #[case::memory(":memory:", ":memory:", false)]
    fn test_the_open_duckdb_file_is_recognised(
        #[case] current: &str,
        #[case] candidate: &str,
        #[case] same: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        for name in ["a.duckdb", "b.duckdb"] {
            std::fs::File::create(dir.path().join(name)).unwrap();
        }
        let url = |spec: &str| {
            if spec.starts_with(':') {
                format!("duckdb://{spec}")
            } else {
                format!("duckdb://{}/{spec}", dir.path().display())
            }
        };
        let (a, b) = (
            ConnectionInfo::parse_url(&url(current)).unwrap(),
            ConnectionInfo::parse_url(&url(candidate)).unwrap(),
        );
        assert_eq!(opens_the_same_duckdb_file(&a, &b), same);
    }

    #[test]
    fn test_other_engines_are_never_the_open_duckdb_file() {
        let sqlite = ConnectionInfo::parse_url("sqlite:///tmp/x.db").unwrap();
        assert!(!opens_the_same_duckdb_file(&sqlite, &sqlite));
    }

    #[test]
    fn test_sql_keywords_constant_is_uppercase() {
        for keyword in dbcrust_core::named_query::RESERVED_FIRST_WORDS {
            assert_eq!(
                *keyword,
                keyword.to_uppercase(),
                "SQL keyword '{keyword}' should be uppercase in the constant"
            );
        }
    }

    #[tokio::test]
    async fn test_cli_vault_login_preserves_template_connection_options() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("");
                    let body = if path.contains("/creds/") {
                        r#"{"data":{"username":"v-cli","password":"secret"},"lease_id":"database/creds/ro/1","lease_duration":3600,"renewable":true}"#
                    } else {
                        r#"{"data":{"connection_details":{"connection_url":"postgresql://{{username}}:{{password}}@db.prod.internal:5432/orders?sslmode=verify-full&application_name=vault-test"}}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut core = CliCore::new();
        core.config.vault_credential_cache_enabled = false;
        let auth = crate::vault_client::VaultAuth::new(format!("http://{addr}"), "hvs.cli-test");
        let (role, mount, db) =
            crate::vault_client::parse_vault_url("vault://ro@database/orders").unwrap();
        let login = core
            .resolve_vault_login_with_auth(role, mount, db, &auth)
            .await
            .unwrap();

        assert_eq!(
            login
                .connection_info
                .options
                .get("sslmode")
                .map(String::as_str),
            Some("verify-full"),
            "CLI Vault path must keep template connection options"
        );
        assert_eq!(
            login
                .connection_info
                .options
                .get("application_name")
                .map(String::as_str),
            Some("vault-test")
        );
        assert_eq!(
            login
                .connection_info
                .options
                .get("vault_mount")
                .map(String::as_str),
            Some("database")
        );
        assert_eq!(
            login
                .connection_info
                .options
                .get("vault_database")
                .map(String::as_str),
            Some("orders")
        );
        assert_eq!(
            login
                .connection_info
                .options
                .get("vault_role")
                .map(String::as_str),
            Some("ro")
        );
        assert!(login.connection_info.use_tls);
    }

    #[cfg(feature = "files")]
    #[tokio::test]
    async fn test_cli_bare_tsv_file_opens_and_splits_on_tab_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let tsv_path = dir.path().join("people.tsv");
        std::fs::write(&tsv_path, "id\tname\n1\tAlice\n2\tBob\n").unwrap();

        let bare = tsv_path.to_string_lossy().to_string();
        let url = CliCore::build_file_url_from_path(&bare).expect("tsv URL");
        assert!(
            url.ends_with("?delimiter=%09"),
            "CLI URL must percent-encode tab delimiter: {url}"
        );

        let mut core = CliCore::new();
        core.handle_database_connection(&one_shot_args(&bare, vec![]))
            .await
            .unwrap();
        let rows = core
            .database
            .as_mut()
            .unwrap()
            .execute_query("SELECT id, name FROM people ORDER BY id")
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                vec!["id".to_string(), "name".to_string()],
                vec!["1".to_string(), "Alice".to_string()],
                vec!["2".to_string(), "Bob".to_string()],
            ]
        );
    }
}
