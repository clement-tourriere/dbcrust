//! Type-safe enum-based command system with traits for compile-time validation
//! This replaces the string-based BackslashCommandRegistry with a robust type system

// Note: Many database operations in this module hold locks across await points.
// This is intentional and necessary for maintaining data consistency during async operations.
#![allow(clippy::await_holding_lock)]

use crate::config::{Config as DbCrustConfig, NamedQueryScope};
use crate::database::{DatabaseType, DatabaseTypeExt};
use crate::db::Database;
use crate::history_manager::SessionId;
use crate::prompt::DbPrompt;
use std::error::Error as StdError;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use strum::{Display, EnumIter, IntoEnumIterator};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    // Core commands
    Quit,
    Help,

    // Database navigation
    ListDatabases,
    ListTables,
    DescribeTable {
        table_name: Option<String>,
    },
    DumpDdl {
        tables: Vec<String>,
    },
    ConnectDatabase {
        database_name: String,
    },

    // Display options
    ToggleExpandedDisplay,
    ToggleExplainMode,
    ToggleExplainTuiMode,
    ShowConfig,

    // Configuration management (\config)
    ConfigMenu,
    ConfigGet {
        key: Option<String>,
    },
    ConfigSet {
        key: String,
        value: String,
    },
    ConfigEdit,

    // Script handling
    WriteScript {
        filename: String,
    },
    LoadScript {
        filename: String,
    },
    EditMultiline,
    CopyExplainPlan,

    // Named queries
    ListNamedQueries,
    SaveNamedQuery {
        name: String,
        query: String,
        global: bool,
        postgres: bool,
        mysql: bool,
        sqlite: bool,
    },
    DeleteNamedQuery {
        name: String,
    },
    ExecuteNamedQuery {
        name: String,
        args: Vec<String>,
    },

    // Session management
    ListSessions,
    SaveSession {
        name: String,
        password_command: Option<String>,
    },
    DeleteSession {
        name: String,
    },
    ConnectSession {
        name: String,
    },

    // Connection history
    ListRecentConnections,
    ClearRecentConnections,

    // History management
    ClearSessionHistory {
        session_hash: Option<String>,
    },

    // Advanced commands (future expansion)
    SetMultilineIndicator {
        indicator: String,
    },
    TogglePager,
    ToggleBanner,
    ToggleServerInfo,
    ToggleAutocomplete,
    ToggleColumnSelection,
    SetColumnSelectionThreshold {
        threshold: usize,
    },
    ClearColumnViews,
    ResetView,

    // Vector display configuration commands
    SetVectorDisplayMode {
        mode: String,
    },
    ShowVectorDisplayConfig,
    ToggleVectorStatistics,

    // Vault credential caching commands
    VaultCacheStatus,
    VaultCacheClear,
    VaultCacheRefresh {
        role: Option<String>,
    },
    VaultCacheExpired,

    // Password management commands (secure store; legacy .dbcrust read-only)
    SavePassword {
        db_type: Option<String>,
        host: Option<String>,
        port: Option<u16>,
        database: Option<String>,
        username: Option<String>,
        encrypt: bool,
    },
    ListPasswords,
    DeletePassword {
        db_type: Option<String>,
        host: Option<String>,
        port: Option<u16>,
        database: Option<String>,
        username: Option<String>,
    },

    // Database-specific commands
    ListUsers,
    ListIndexes,
    ListPragmas,
    ShowPgpass,
    ShowMyconf,
    ListDockerContainers,

    // MongoDB-specific commands
    ListCollections,
    DescribeCollection {
        collection_name: String,
    },
    ListMongoIndexes,
    CreateMongoIndex {
        collection: String,
        field: String,
        index_type: Option<String>,
    },
    DropMongoIndex {
        collection: String,
        index_name: String,
    },
    MongoStats,
    MongoFind {
        collection: String,
        filter: Option<String>,
        projection: Option<String>,
        limit: Option<i64>,
    },
    MongoAggregate {
        collection: String,
        pipeline: String,
    },
    MongoTextSearch {
        collection: String,
        search_term: String,
    },

    // EXPLAIN variants
    ExplainRaw {
        query: String,
    },
    ExplainFormatted {
        query: String,
    },
    ExplainExport {
        query: String,
        filename: String,
    },

    // Connection pool monitoring
    ShowPoolStats,

    // Complex display commands
    ComplexDisplayMode {
        mode: Option<String>,
    },
    ComplexDisplayJsonToggle,

    // Schema viewer
    SchemaViewer,

    // AI assistant commands
    AiStatus,
    AiSetup,
    AiSelectProvider {
        provider: Option<String>,
    },
    AiSelectModel {
        model: Option<String>,
    },
    AiToggle {
        state: Option<bool>,
    },
    AiClearHistory,
    AiLogin,
    AiLogout,
    AiGenerateSql {
        natural_language: String,
    },
}

#[derive(Error, Debug)]
pub enum CommandError {
    #[error("Invalid command syntax: {0}")]
    InvalidSyntax(String),
    #[error("Missing required argument: {0}")]
    MissingArgument(String),
    #[error("Database error: {0}")]
    DatabaseError(#[from] Box<dyn StdError>),
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("Unknown command: {0}")]
    UnknownCommand(String),
}

/// Trait for command execution with proper error handling and context
#[allow(async_fn_in_trait)]
pub trait CommandExecutor {
    async fn execute(
        &self,
        database: &Arc<Mutex<Database>>,
        config: &mut DbCrustConfig,
        last_script: &mut String,
        interrupt_flag: &Arc<AtomicBool>,
        prompt: &mut DbPrompt,
    ) -> Result<CommandResult, CommandError>;

    fn description(&self) -> &'static str;
    fn usage(&self) -> &'static str;
    fn category(&self) -> CommandCategory;
}

#[derive(Debug, Clone)]
pub enum CommandResult {
    Exit,
    Continue,
    Output(String),
    Error(String),
    /// A statement the command ran went past the query timeout (JSON error
    /// code `timeout`, exit 124). An error to the interactive loop.
    Timeout(String),
    /// `--read-only` refused the statement (JSON error code
    /// `read_only_violation`, exit 4). An error to the interactive loop.
    ReadOnlyViolation(String),
    /// `\s <name>`: the CLI must open the saved session and switch to it. Carries
    /// only the session name; the CLI resolves credentials and tunnels itself.
    ConnectSession(String),
}

impl CommandResult {
    /// The failure of a statement a command ran, keeping its class (timeout,
    /// read-only refusal) so a one-shot run reports the same code and exit
    /// status as for a plain statement.
    pub fn failed(message: String, error: &(dyn std::error::Error + 'static)) -> Self {
        match crate::database::classify_failure(error) {
            crate::database::FailureKind::Timeout => Self::Timeout(message),
            crate::database::FailureKind::ReadOnlyViolation => Self::ReadOnlyViolation(message),
            crate::database::FailureKind::Other => Self::Error(message),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EnumIter, Display)]
pub enum CommandCategory {
    Core,
    DatabaseNavigation,
    DisplayOptions,
    ScriptHandling,
    NamedQueries,
    SessionManagement,
    ConnectionHistory,
    HistoryManagement,
    DatabaseSpecific,
    VaultManagement,
    PasswordManagement,
    AiAssistant,
    Advanced,
}

/// Command shortcuts with associated metadata for automatic generation
#[derive(Debug, Clone, PartialEq, EnumIter)]
pub enum CommandShortcut {
    // Core commands
    Q,
    H,
    // Database navigation
    L,
    Dt,
    D,
    Ddl,
    C,
    // Display options
    X,
    E,
    Ev,
    Config,
    // Script handling
    W,
    I,
    Ed,
    Ecopy,
    // Named queries
    N,
    Ns,
    Nd,
    // Session management
    S,
    Ss,
    Sd,
    // Connection history
    R,
    Rc,
    // History management
    Hc,
    // Database-specific commands
    Du,
    Di,
    Dp,
    Pgpass,
    Myconf,
    Docker,
    // MongoDB commands (listed for every engine, like \du or \pgpass: they
    // answer with an error on any other engine)
    Collections,
    Dc,
    Dmi,
    Cmi,
    Ddmi,
    Mstats,
    Find,
    Aggregate,
    Search,
    // EXPLAIN variants (Advanced)
    Er,
    Ef,
    Ex,
    // Advanced commands
    Setmulti,
    Pager,
    Banner,
    ServerInfo,
    A,
    Cs,
    Csthreshold,
    Clrcs,
    Resetview,
    // Vector display commands
    Vd,
    Vdc,
    Vs,
    // Connection pool monitoring
    Ps,
    // Vault credential cache commands
    Vc,
    Vcc,
    Vcr,
    Vce,
    // Password management commands
    Savepass,
    Listpass,
    Deletepass,
    // Complex display commands (minimal set)
    Cd,
    Cdj,
    // Schema viewer
    Sv,
    // AI assistant
    Ai,
}

impl CommandShortcut {
    /// Get the command string (with backslash prefix)
    pub fn command(&self) -> &'static str {
        match self {
            // Core commands
            CommandShortcut::Q => "\\q",
            CommandShortcut::H => "\\h",
            // Database navigation
            CommandShortcut::L => "\\l",
            CommandShortcut::Dt => "\\dt",
            CommandShortcut::D => "\\d",
            CommandShortcut::Ddl => "\\ddl",
            CommandShortcut::C => "\\c",
            // Display options
            CommandShortcut::X => "\\x",
            CommandShortcut::E => "\\e",
            CommandShortcut::Ev => "\\ev",
            CommandShortcut::Config => "\\config",
            // Script handling
            CommandShortcut::W => "\\w",
            CommandShortcut::I => "\\i",
            CommandShortcut::Ed => "\\ed",
            CommandShortcut::Ecopy => "\\ecopy",
            // Named queries
            CommandShortcut::N => "\\n",
            CommandShortcut::Ns => "\\ns",
            CommandShortcut::Nd => "\\nd",
            // Session management
            CommandShortcut::S => "\\s",
            CommandShortcut::Ss => "\\ss",
            CommandShortcut::Sd => "\\sd",
            // Connection history
            CommandShortcut::R => "\\r",
            CommandShortcut::Rc => "\\rc",
            // History management
            CommandShortcut::Hc => "\\hc",
            // Database-specific commands
            CommandShortcut::Du => "\\du",
            CommandShortcut::Di => "\\di",
            CommandShortcut::Dp => "\\dp",
            CommandShortcut::Pgpass => "\\pgpass",
            CommandShortcut::Myconf => "\\myconf",
            CommandShortcut::Docker => "\\docker",
            // MongoDB commands
            CommandShortcut::Collections => "\\collections",
            CommandShortcut::Dc => "\\dc",
            CommandShortcut::Dmi => "\\dmi",
            CommandShortcut::Cmi => "\\cmi",
            CommandShortcut::Ddmi => "\\ddmi",
            CommandShortcut::Mstats => "\\mstats",
            CommandShortcut::Find => "\\find",
            CommandShortcut::Aggregate => "\\aggregate",
            CommandShortcut::Search => "\\search",
            // EXPLAIN variants (Advanced)
            CommandShortcut::Er => "\\er",
            CommandShortcut::Ef => "\\ef",
            CommandShortcut::Ex => "\\ex",
            // Advanced commands
            CommandShortcut::Setmulti => "\\setmulti",
            CommandShortcut::Pager => "\\pager",
            CommandShortcut::Banner => "\\banner",
            CommandShortcut::ServerInfo => "\\serverinfo",
            CommandShortcut::A => "\\a",
            CommandShortcut::Cs => "\\cs",
            CommandShortcut::Csthreshold => "\\csthreshold",
            CommandShortcut::Clrcs => "\\clrcs",
            CommandShortcut::Resetview => "\\resetview",
            // Vector display commands
            CommandShortcut::Vd => "\\vd",
            CommandShortcut::Vdc => "\\vdc",
            CommandShortcut::Vs => "\\vs",
            // Connection pool monitoring
            CommandShortcut::Ps => "\\ps",
            // Vault credential cache commands
            CommandShortcut::Vc => "\\vc",
            CommandShortcut::Vcc => "\\vcc",
            CommandShortcut::Vcr => "\\vcr",
            CommandShortcut::Vce => "\\vce",
            // Password management commands
            CommandShortcut::Savepass => "\\savepass",
            CommandShortcut::Listpass => "\\listpass",
            CommandShortcut::Deletepass => "\\deletepass",
            // Complex display commands (minimal set)
            CommandShortcut::Cd => "\\cd",
            CommandShortcut::Cdj => "\\cdj",
            // Schema viewer
            CommandShortcut::Sv => "\\sv",
            // AI assistant
            CommandShortcut::Ai => "\\ai",
        }
    }

    /// Get the command description
    pub fn description(&self) -> &'static str {
        match self {
            // Core commands
            CommandShortcut::Q => "Quit dbcrust",
            CommandShortcut::H => "Show help",
            // Database navigation
            CommandShortcut::L => "List databases",
            CommandShortcut::Dt => "List tables",
            CommandShortcut::D => "Describe table or list all tables",
            CommandShortcut::Ddl => "Dump compact schema DDL (all tables by default)",
            CommandShortcut::C => "Connect to database",
            // Display options
            CommandShortcut::X => "Toggle expanded display",
            CommandShortcut::E => "Toggle EXPLAIN mode",
            CommandShortcut::Ev => "Toggle EXPLAIN TUI visualizer mode",
            CommandShortcut::Config => "Configuration menu (show|get|set|edit)",
            // Script handling
            CommandShortcut::W => "Write the edited or loaded script (\\ed, \\i) to a file",
            CommandShortcut::I => "Load script from file",
            CommandShortcut::Ed => "Edit multiline script",
            CommandShortcut::Ecopy => "Copy EXPLAIN plan to clipboard",
            // Named queries
            CommandShortcut::N => "List or execute named queries",
            CommandShortcut::Ns => "Save named query",
            CommandShortcut::Nd => "Delete named query",
            // Session management
            CommandShortcut::S => "List or connect to sessions",
            CommandShortcut::Ss => "Save session",
            CommandShortcut::Sd => "Delete session",
            // Connection history
            CommandShortcut::R => "List recent connections",
            CommandShortcut::Rc => "Clear recent connections",
            // History management
            CommandShortcut::Hc => "Clear session history",
            // Database-specific commands
            CommandShortcut::Du => "List users",
            CommandShortcut::Di => "List indexes",
            CommandShortcut::Dp => "List pragmas",
            CommandShortcut::Pgpass => "Show .pgpass info",
            CommandShortcut::Myconf => "Show .my.cnf info",
            CommandShortcut::Docker => "List Docker containers",
            CommandShortcut::Collections => "(MongoDB) List collections in current database",
            CommandShortcut::Dc => "(MongoDB) Describe collection structure",
            CommandShortcut::Dmi => "(MongoDB) List indexes of all collections",
            CommandShortcut::Cmi => "(MongoDB) Create an index: <collection> <field> [type]",
            CommandShortcut::Ddmi => "(MongoDB) Drop an index: <collection> <index_name>",
            CommandShortcut::Mstats => "(MongoDB) Show database statistics",
            CommandShortcut::Find => {
                "(MongoDB) Find documents: <collection> [filter] [projection] [limit]"
            }
            CommandShortcut::Aggregate => {
                "(MongoDB) Run an aggregation pipeline: <collection> <pipeline>"
            }
            CommandShortcut::Search => "(MongoDB) Text search: <collection> <search_term>",
            // EXPLAIN variants (Advanced)
            CommandShortcut::Er => "Run EXPLAIN query in raw format",
            CommandShortcut::Ef => "Run EXPLAIN query in formatted output",
            CommandShortcut::Ex => "Export EXPLAIN result to file",
            // Advanced commands
            CommandShortcut::Setmulti => "Set multiline prompt indicator",
            CommandShortcut::Pager => "Toggle pager for long output",
            CommandShortcut::Banner => "Toggle banner display",
            CommandShortcut::ServerInfo => "Toggle server info display",
            CommandShortcut::A => "Toggle autocomplete",
            CommandShortcut::Cs => "Toggle column selection",
            CommandShortcut::Csthreshold => "Set column selection threshold",
            CommandShortcut::Clrcs => "Clear column views",
            CommandShortcut::Resetview => "Reset view",
            // Vector display commands
            CommandShortcut::Vd => "Set vector display mode",
            CommandShortcut::Vdc => "Show vector display config",
            CommandShortcut::Vs => "Toggle vector statistics",
            // Connection pool monitoring
            CommandShortcut::Ps => "Show connection pool statistics",
            // Vault credential cache commands
            CommandShortcut::Vc => "Show vault credential cache status",
            CommandShortcut::Vcc => "Clear all cached vault credentials",
            CommandShortcut::Vcr => "Force refresh vault credentials",
            CommandShortcut::Vce => "Show expired vault credentials",
            // Password management commands
            CommandShortcut::Savepass => "Save password to the secure store",
            CommandShortcut::Listpass => "List stored passwords (without showing passwords)",
            CommandShortcut::Deletepass => "Delete stored password",
            // Complex display commands (minimal set)
            CommandShortcut::Cd => "Set complex data display mode",
            CommandShortcut::Cdj => "Toggle JSON pretty printing",
            // Schema viewer
            CommandShortcut::Sv => "Interactive schema viewer (TUI)",
            // AI assistant
            CommandShortcut::Ai => {
                "AI assistant (setup|status|provider|model|login|logout|toggle|clear)"
            }
        }
    }

    /// Get the command category
    pub fn category(&self) -> CommandCategory {
        match self {
            // Core commands
            CommandShortcut::Q | CommandShortcut::H => CommandCategory::Core,
            // Database navigation
            CommandShortcut::L
            | CommandShortcut::Dt
            | CommandShortcut::D
            | CommandShortcut::Ddl
            | CommandShortcut::C => CommandCategory::DatabaseNavigation,
            // Display options (including some advanced display commands)
            CommandShortcut::X
            | CommandShortcut::E
            | CommandShortcut::Ev
            | CommandShortcut::Config
            | CommandShortcut::Setmulti
            | CommandShortcut::Pager
            | CommandShortcut::Banner
            | CommandShortcut::ServerInfo
            | CommandShortcut::A
            | CommandShortcut::Cs
            | CommandShortcut::Csthreshold
            | CommandShortcut::Clrcs
            | CommandShortcut::Resetview => CommandCategory::DisplayOptions,
            // Vector display commands
            CommandShortcut::Vd | CommandShortcut::Vdc | CommandShortcut::Vs => {
                CommandCategory::DisplayOptions
            }
            // Script handling
            CommandShortcut::W
            | CommandShortcut::I
            | CommandShortcut::Ed
            | CommandShortcut::Ecopy => CommandCategory::ScriptHandling,
            // Named queries
            CommandShortcut::N | CommandShortcut::Ns | CommandShortcut::Nd => {
                CommandCategory::NamedQueries
            }
            // Session management
            CommandShortcut::S | CommandShortcut::Ss | CommandShortcut::Sd => {
                CommandCategory::SessionManagement
            }
            // Connection history
            CommandShortcut::R | CommandShortcut::Rc => CommandCategory::ConnectionHistory,
            // History management
            CommandShortcut::Hc => CommandCategory::HistoryManagement,
            // Database-specific commands
            CommandShortcut::Du
            | CommandShortcut::Di
            | CommandShortcut::Dp
            | CommandShortcut::Pgpass
            | CommandShortcut::Myconf
            | CommandShortcut::Docker
            | CommandShortcut::Dmi
            | CommandShortcut::Cmi
            | CommandShortcut::Ddmi
            | CommandShortcut::Mstats
            | CommandShortcut::Find
            | CommandShortcut::Aggregate
            | CommandShortcut::Search => CommandCategory::DatabaseSpecific,
            // MongoDB navigation (same category as \dt and \d)
            CommandShortcut::Collections | CommandShortcut::Dc => {
                CommandCategory::DatabaseNavigation
            }
            // Vault management
            CommandShortcut::Vc
            | CommandShortcut::Vcc
            | CommandShortcut::Vcr
            | CommandShortcut::Vce => CommandCategory::VaultManagement,
            // Password management
            CommandShortcut::Savepass | CommandShortcut::Listpass | CommandShortcut::Deletepass => {
                CommandCategory::PasswordManagement
            }
            // EXPLAIN variants (Advanced)
            CommandShortcut::Er
            | CommandShortcut::Ef
            | CommandShortcut::Ex
            | CommandShortcut::Ps => CommandCategory::Advanced,
            // Complex display commands
            CommandShortcut::Cd | CommandShortcut::Cdj => CommandCategory::DisplayOptions,
            // Schema viewer
            CommandShortcut::Sv => CommandCategory::DatabaseNavigation,
            // AI assistant
            CommandShortcut::Ai => CommandCategory::AiAssistant,
        }
    }
}

/// Parser for converting string commands to typed Command enums
pub struct CommandParser;

impl Default for CommandParser {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandParser {
    pub fn new() -> Self {
        Self
    }

    fn parse_save_session_args(args: &str) -> Result<Command, CommandError> {
        if args.is_empty() {
            return Err(CommandError::MissingArgument("session name".to_string()));
        }

        let mut parts = args.splitn(2, char::is_whitespace);
        let first_token = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim();

        if matches!(rest, "--password-command" | "--password-cmd") {
            return Err(CommandError::MissingArgument(
                "password command".to_string(),
            ));
        }

        let password_command = rest
            .strip_prefix("--password-command ")
            .or_else(|| rest.strip_prefix("--password-command="))
            .or_else(|| rest.strip_prefix("--password-cmd "))
            .or_else(|| rest.strip_prefix("--password-cmd="));

        if let Some(command) = password_command {
            let command = command.trim();
            if command.is_empty() {
                return Err(CommandError::MissingArgument(
                    "password command".to_string(),
                ));
            }

            return Ok(Command::SaveSession {
                name: first_token.to_string(),
                password_command: Some(command.to_string()),
            });
        }

        Ok(Command::SaveSession {
            name: args.to_string(),
            password_command: None,
        })
    }

    /// Parse a string command into a typed Command enum
    pub fn parse(input: &str) -> Result<Command, CommandError> {
        let trimmed = input.trim();
        if !trimmed.starts_with('\\') {
            return Err(CommandError::InvalidSyntax(
                "Commands must start with '\\'".to_string(),
            ));
        }

        let mut parts = trimmed[1..].splitn(2, ' ');
        let cmd = parts.next().unwrap_or("");
        let args = parts.next().unwrap_or("").trim();

        match cmd {
            // Core commands
            "q" => Ok(Command::Quit),
            "h" => Ok(Command::Help),

            // Database navigation
            "l" => Ok(Command::ListDatabases),
            "dt" => Ok(Command::ListTables),
            "d" => {
                if args.is_empty() {
                    Ok(Command::DescribeTable { table_name: None })
                } else {
                    Ok(Command::DescribeTable {
                        table_name: Some(args.to_string()),
                    })
                }
            }
            "ddl" => Ok(Command::DumpDdl {
                tables: args.split_whitespace().map(|s| s.to_string()).collect(),
            }),
            "c" => {
                if args.is_empty() {
                    Err(CommandError::MissingArgument("database name".to_string()))
                } else {
                    Ok(Command::ConnectDatabase {
                        database_name: args.to_string(),
                    })
                }
            }

            // Display options
            "x" => Ok(Command::ToggleExpandedDisplay),
            "e" => Ok(Command::ToggleExplainMode),
            "ev" => Ok(Command::ToggleExplainTuiMode),
            "config" => {
                if args.is_empty() {
                    Ok(Command::ConfigMenu)
                } else {
                    let mut sub_parts = args.splitn(2, ' ');
                    let subcmd = sub_parts.next().unwrap_or("");
                    let sub_args = sub_parts.next().unwrap_or("").trim();

                    match subcmd {
                        "show" => Ok(Command::ShowConfig),
                        "get" => Ok(Command::ConfigGet {
                            key: if sub_args.is_empty() {
                                None
                            } else {
                                Some(sub_args.to_string())
                            },
                        }),
                        "set" => {
                            let mut kv = sub_args.splitn(2, ' ');
                            let key = kv.next().unwrap_or("").trim();
                            // The value is the remainder of the line, so it may contain spaces.
                            let value = kv.next().unwrap_or("").trim();
                            if key.is_empty() {
                                Err(CommandError::MissingArgument(
                                    "key (usage: \\config set <key> <value>)".to_string(),
                                ))
                            } else if value.is_empty() {
                                Err(CommandError::MissingArgument(format!(
                                    "value (usage: \\config set {key} <value>)"
                                )))
                            } else {
                                Ok(Command::ConfigSet {
                                    key: key.to_string(),
                                    value: value.to_string(),
                                })
                            }
                        }
                        "edit" => Ok(Command::ConfigEdit),
                        _ => Err(CommandError::InvalidSyntax(format!(
                            "Unknown \\config subcommand: {subcmd}. Use: show|get|set|edit"
                        ))),
                    }
                }
            }

            // Script handling
            "w" => {
                if args.is_empty() {
                    Err(CommandError::MissingArgument("filename".to_string()))
                } else {
                    Ok(Command::WriteScript {
                        filename: args.to_string(),
                    })
                }
            }
            "i" => {
                if args.is_empty() {
                    Err(CommandError::MissingArgument("filename".to_string()))
                } else {
                    Ok(Command::LoadScript {
                        filename: args.to_string(),
                    })
                }
            }
            "ed" => Ok(Command::EditMultiline),
            "ecopy" => Ok(Command::CopyExplainPlan),

            // Named queries
            "n" => {
                if args.is_empty() {
                    Ok(Command::ListNamedQueries)
                } else {
                    // Parse \n <name> [args...] for execution
                    let mut name_parts = args.splitn(2, ' ');
                    let name = name_parts.next().unwrap().to_string();
                    let exec_args = name_parts
                        .next()
                        .map(dbcrust_core::named_query::split_args)
                        .unwrap_or_default();
                    Ok(Command::ExecuteNamedQuery {
                        name,
                        args: exec_args,
                    })
                }
            }
            "ns" => {
                // Parse scope flags - supports flags before name, between name and query, or after query
                let args_parts: Vec<&str> = args.split_whitespace().collect();
                if args_parts.len() < 2 {
                    return Err(CommandError::MissingArgument(
                        "query name and query".to_string(),
                    ));
                }

                let mut global = false;
                let mut postgres = false;
                let mut mysql = false;
                let mut sqlite = false;

                // Phase 1: Consume leading flags, find name, consume middle flags, find query start
                let mut idx = 0;

                // Consume leading flags (before name)
                while idx < args_parts.len() {
                    match args_parts[idx] {
                        "-g" | "--global" => {
                            global = true;
                            idx += 1;
                        }
                        "--postgres" => {
                            postgres = true;
                            idx += 1;
                        }
                        "--mysql" => {
                            mysql = true;
                            idx += 1;
                        }
                        "--sqlite" => {
                            sqlite = true;
                            idx += 1;
                        }
                        _ => break,
                    }
                }

                // idx now points to the name (or past the end if only flags)
                if idx >= args_parts.len() {
                    return Err(CommandError::MissingArgument(
                        "query name and query after flags".to_string(),
                    ));
                }
                let name = args_parts[idx].to_string();
                idx += 1;

                // Consume middle flags (between name and query)
                while idx < args_parts.len() {
                    match args_parts[idx] {
                        "-g" | "--global" => {
                            global = true;
                            idx += 1;
                        }
                        "--postgres" => {
                            postgres = true;
                            idx += 1;
                        }
                        "--mysql" => {
                            mysql = true;
                            idx += 1;
                        }
                        "--sqlite" => {
                            sqlite = true;
                            idx += 1;
                        }
                        _ => break,
                    }
                }

                // Everything from idx onward is the query body (before trailing flag stripping)
                if idx >= args_parts.len() {
                    return Err(CommandError::MissingArgument(
                        "query after name and flags".to_string(),
                    ));
                }

                let mut query_parts: Vec<&str> = args_parts[idx..].to_vec();

                // Phase 2: Strip trailing flags from query body
                while !query_parts.is_empty() {
                    match *query_parts.last().unwrap() {
                        "-g" | "--global" => {
                            global = true;
                            query_parts.pop();
                        }
                        "--postgres" => {
                            postgres = true;
                            query_parts.pop();
                        }
                        "--mysql" => {
                            mysql = true;
                            query_parts.pop();
                        }
                        "--sqlite" => {
                            sqlite = true;
                            query_parts.pop();
                        }
                        _ => break,
                    }
                }

                if query_parts.is_empty() {
                    return Err(CommandError::MissingArgument(
                        "query text is required".to_string(),
                    ));
                }

                let query = query_parts.join(" ");

                Ok(Command::SaveNamedQuery {
                    name,
                    query,
                    global,
                    postgres,
                    mysql,
                    sqlite,
                })
            }
            "nd" => {
                if args.is_empty() {
                    Err(CommandError::MissingArgument("query name".to_string()))
                } else {
                    Ok(Command::DeleteNamedQuery {
                        name: args.to_string(),
                    })
                }
            }

            // Session management
            "s" => {
                if args.is_empty() {
                    Ok(Command::ListSessions)
                } else {
                    Ok(Command::ConnectSession {
                        name: args.to_string(),
                    })
                }
            }
            "ss" => Self::parse_save_session_args(args),
            "sd" => {
                if args.is_empty() {
                    Err(CommandError::MissingArgument("session name".to_string()))
                } else {
                    Ok(Command::DeleteSession {
                        name: args.to_string(),
                    })
                }
            }

            // Connection history
            "r" => Ok(Command::ListRecentConnections),
            "rc" => Ok(Command::ClearRecentConnections),

            // History management
            "hc" => {
                if args.is_empty() {
                    Ok(Command::ClearSessionHistory { session_hash: None })
                } else {
                    Ok(Command::ClearSessionHistory {
                        session_hash: Some(args.to_string()),
                    })
                }
            }

            // Database-specific commands
            "du" => Ok(Command::ListUsers),
            "di" => Ok(Command::ListIndexes),
            "dp" => Ok(Command::ListPragmas),
            "pgpass" => Ok(Command::ShowPgpass),
            "myconf" => Ok(Command::ShowMyconf),
            "docker" => Ok(Command::ListDockerContainers),

            // EXPLAIN variants
            "er" => {
                if args.is_empty() {
                    Err(CommandError::MissingArgument("query".to_string()))
                } else {
                    Ok(Command::ExplainRaw {
                        query: args.to_string(),
                    })
                }
            }
            "ef" => {
                if args.is_empty() {
                    Err(CommandError::MissingArgument("query".to_string()))
                } else {
                    Ok(Command::ExplainFormatted {
                        query: args.to_string(),
                    })
                }
            }
            "ex" => {
                // Split on the last space to separate query from filename
                if let Some(last_space_pos) = args.rfind(' ') {
                    let query = &args[..last_space_pos];
                    let filename = &args[last_space_pos + 1..];
                    if query.is_empty() {
                        Err(CommandError::MissingArgument("query".to_string()))
                    } else if filename.is_empty() {
                        Err(CommandError::MissingArgument("filename".to_string()))
                    } else {
                        Ok(Command::ExplainExport {
                            query: query.to_string(),
                            filename: filename.to_string(),
                        })
                    }
                } else {
                    Err(CommandError::MissingArgument("filename".to_string()))
                }
            }

            // Advanced commands
            "setmulti" => Ok(Command::SetMultilineIndicator {
                indicator: args.to_string(),
            }),
            "pager" => Ok(Command::TogglePager),
            "banner" => Ok(Command::ToggleBanner),
            "serverinfo" => Ok(Command::ToggleServerInfo),
            "a" => Ok(Command::ToggleAutocomplete),
            "cs" => Ok(Command::ToggleColumnSelection),
            "csthreshold" => {
                let threshold = args.parse::<usize>().map_err(|_| {
                    CommandError::InvalidSyntax("Invalid threshold number".to_string())
                })?;
                Ok(Command::SetColumnSelectionThreshold { threshold })
            }
            "clrcs" => Ok(Command::ClearColumnViews),
            "resetview" => Ok(Command::ResetView),

            // Vector display commands
            "vd" => Ok(Command::SetVectorDisplayMode {
                mode: args.to_string(),
            }),
            "vdc" => Ok(Command::ShowVectorDisplayConfig),
            "vs" => Ok(Command::ToggleVectorStatistics),

            // Connection pool monitoring
            "ps" => Ok(Command::ShowPoolStats),

            // Complex display commands
            "cd" => {
                if args.is_empty() {
                    Ok(Command::ComplexDisplayMode { mode: None })
                } else {
                    Ok(Command::ComplexDisplayMode {
                        mode: Some(args.to_string()),
                    })
                }
            }
            "cdj" => Ok(Command::ComplexDisplayJsonToggle),

            // Vault credential cache commands
            "vc" => Ok(Command::VaultCacheStatus),
            "vcc" => Ok(Command::VaultCacheClear),
            "vcr" => {
                let role = if args.is_empty() {
                    None
                } else {
                    Some(args.to_string())
                };
                Ok(Command::VaultCacheRefresh { role })
            }
            "vce" => Ok(Command::VaultCacheExpired),

            // Password management commands
            "savepass" => {
                // Interactive mode - all parameters will be collected interactively
                Ok(Command::SavePassword {
                    db_type: None,
                    host: None,
                    port: None,
                    database: None,
                    username: None,
                    encrypt: true, // Default to encrypted
                })
            }
            "listpass" => Ok(Command::ListPasswords),
            "deletepass" => {
                // Interactive mode - parameters will be selected interactively
                Ok(Command::DeletePassword {
                    db_type: None,
                    host: None,
                    port: None,
                    database: None,
                    username: None,
                })
            }

            // Schema viewer
            "sv" => Ok(Command::SchemaViewer),

            // AI assistant commands
            "ai" => {
                if args.is_empty() {
                    Ok(Command::AiStatus)
                } else {
                    let mut sub_parts = args.splitn(2, ' ');
                    let subcmd = sub_parts.next().unwrap_or("");
                    let sub_args = sub_parts.next().unwrap_or("").trim();

                    match subcmd {
                        "status" => Ok(Command::AiStatus),
                        "setup" => Ok(Command::AiSetup),
                        "provider" => Ok(Command::AiSelectProvider {
                            provider: if sub_args.is_empty() {
                                None
                            } else {
                                Some(sub_args.to_string())
                            },
                        }),
                        "model" => Ok(Command::AiSelectModel {
                            model: if sub_args.is_empty() {
                                None
                            } else {
                                Some(sub_args.to_string())
                            },
                        }),
                        "toggle" => Ok(Command::AiToggle { state: None }),
                        "on" => Ok(Command::AiToggle { state: Some(true) }),
                        "off" => Ok(Command::AiToggle { state: Some(false) }),
                        "clear" => Ok(Command::AiClearHistory),
                        "login" => Ok(Command::AiLogin),
                        "logout" => Ok(Command::AiLogout),
                        _ => Err(CommandError::InvalidSyntax(format!(
                            "Unknown \\ai subcommand: {subcmd}. Use: setup|status|provider|model|login|logout|toggle|on|off|clear"
                        ))),
                    }
                }
            }

            // MongoDB-specific commands
            "collections" => Ok(Command::ListCollections),
            "dc" => {
                if args.is_empty() {
                    Err(CommandError::MissingArgument("collection name".to_string()))
                } else {
                    Ok(Command::DescribeCollection {
                        collection_name: args.to_string(),
                    })
                }
            }
            "dmi" => Ok(Command::ListMongoIndexes),
            "cmi" => {
                // Parse collection field [type]
                let parts: Vec<&str> = args.split_whitespace().collect();
                if parts.len() < 2 {
                    return Err(CommandError::MissingArgument(
                        "collection and field name".to_string(),
                    ));
                }
                let collection = parts[0].to_string();
                let field = parts[1].to_string();
                let index_type = parts.get(2).map(|s| s.to_string());
                Ok(Command::CreateMongoIndex {
                    collection,
                    field,
                    index_type,
                })
            }
            "ddmi" => {
                // Parse collection index_name
                let parts: Vec<&str> = args.split_whitespace().collect();
                if parts.len() < 2 {
                    return Err(CommandError::MissingArgument(
                        "collection and index name".to_string(),
                    ));
                }
                let collection = parts[0].to_string();
                let index_name = parts[1].to_string();
                Ok(Command::DropMongoIndex {
                    collection,
                    index_name,
                })
            }
            "mstats" => Ok(Command::MongoStats),
            "find" => {
                // `<collection> [filter] [projection] [limit]`: the filter and
                // projection are JSON objects that may contain spaces.
                if args.trim().is_empty() {
                    return Err(CommandError::MissingArgument("collection name".to_string()));
                }
                let find = dbcrust_core::mongodb_command::parse_find_arguments(args)
                    .map_err(|e| CommandError::InvalidSyntax(e.to_string()))?;
                Ok(Command::MongoFind {
                    collection: find.collection.to_string(),
                    filter: find.filter.map(str::to_string),
                    projection: find.projection.map(str::to_string),
                    limit: find.limit,
                })
            }
            "aggregate" => {
                // `<collection> <pipeline>`: the pipeline is one JSON array
                let (collection, rest) = args
                    .trim()
                    .split_once(char::is_whitespace)
                    .unwrap_or((args.trim(), ""));
                if collection.is_empty() || rest.trim().is_empty() {
                    return Err(CommandError::MissingArgument(
                        "collection and aggregation pipeline".to_string(),
                    ));
                }
                let (collection, pipeline, _writes) =
                    dbcrust_core::mongodb_command::parse_aggregate_arguments(args)
                        .map_err(|e| CommandError::InvalidSyntax(e.to_string()))?;
                Ok(Command::MongoAggregate {
                    collection: collection.to_string(),
                    pipeline: pipeline.to_string(),
                })
            }
            "search" => {
                // Parse collection search_term
                let parts: Vec<&str> = args.splitn(2, ' ').collect();
                if parts.len() < 2 {
                    return Err(CommandError::MissingArgument(
                        "collection and search term".to_string(),
                    ));
                }
                let collection = parts[0].to_string();
                let search_term = parts[1].to_string();
                Ok(Command::MongoTextSearch {
                    collection,
                    search_term,
                })
            }

            _ => Err(CommandError::UnknownCommand(cmd.to_string())),
        }
    }

    /// Get all available command names for autocomplete - automatically derived using strum
    pub fn get_command_names() -> Vec<&'static str> {
        CommandShortcut::iter()
            .map(|shortcut| shortcut.command())
            .collect()
    }

    /// Get commands grouped by category for help display - automatically derived using strum
    pub fn get_commands_by_category() -> Vec<(CommandCategory, Vec<(&'static str, &'static str)>)> {
        use std::collections::HashMap;

        // Group commands by category using strum iteration
        let mut categories: HashMap<CommandCategory, Vec<(&'static str, &'static str)>> =
            HashMap::new();

        // Process all command shortcuts using automatic iteration
        for shortcut in CommandShortcut::iter() {
            let category = shortcut.category();
            let cmd = shortcut.command();
            let desc = shortcut.description();
            categories.entry(category).or_default().push((cmd, desc));
        }

        // Return in a deterministic order using strum iteration over categories
        CommandCategory::iter()
            .filter_map(|cat| {
                categories.get(&cat).map(|commands| {
                    let mut sorted_commands = commands.clone();
                    sorted_commands.sort_by_key(|(cmd, _)| *cmd);
                    (cat, sorted_commands)
                })
            })
            .collect()
    }
}

/// Render tabular command results honoring the session's output format
/// (`-o/--format`) and the `\x` expanded toggle.
fn render_command_results(db: &Database, results: &[Vec<String>]) -> String {
    crate::format::render_query_results(
        results,
        None,
        db.output_format(),
        db.is_expanded_display(),
        &crate::database::NullMask::default(),
    )
}

/// `-o json|jsonl|csv`: a command that lists things prints rows, not prose.
fn machine_listing_format(format: crate::cli::OutputFormat) -> bool {
    use crate::cli::OutputFormat;
    matches!(
        format,
        OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Csv
    )
}

/// What a listing command prints when there is nothing to list: the sentence
/// for people, an empty result for `-o json|jsonl` (stdout stays JSON).
fn nothing_found(db: &Database, sentence: &str) -> CommandResult {
    use crate::cli::OutputFormat;
    match db.output_format() {
        OutputFormat::Json | OutputFormat::Jsonl => {
            CommandResult::Output(render_command_results(db, &[]))
        }
        _ => CommandResult::Output(sentence.to_string()),
    }
}

/// A command's result rows: what the session's output format asks for
/// (`-o json|jsonl|csv|expanded`), else the interactive table (expanded with `\x`).
fn render_listing(db: &Database, results: &[Vec<String>]) -> String {
    render_listing_with_nulls(db, results, &crate::database::NullMask::default(), false)
}

/// [`render_listing`] for a result that knows which cells are SQL NULL (and
/// whether an automatic limit cut it): `-o json|jsonl` writes `null` for them.
fn render_listing_info(db: &Database, info: &crate::db::QueryResultsWithInfo) -> String {
    render_listing_with_nulls(db, &info.data, &info.nulls, info.more_rows)
}

fn render_listing_with_nulls(
    db: &Database,
    results: &[Vec<String>],
    nulls: &crate::database::NullMask,
    more_rows: bool,
) -> String {
    use crate::cli::OutputFormat;
    match db.output_format() {
        OutputFormat::Json | OutputFormat::Jsonl | OutputFormat::Csv | OutputFormat::Expanded => {
            crate::format::render_query_results_with_limit(
                results,
                None,
                db.output_format(),
                db.is_expanded_display(),
                nulls,
                more_rows,
            )
        }
        OutputFormat::Table => {
            if db.is_expanded_display() {
                let tables = crate::format::format_query_results_expanded(results);
                tables
                    .into_iter()
                    .map(|t| t.to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                crate::format::format_query_results_psql(results)
            }
        }
    }
}

impl Command {
    /// Whether the output of this command is the answer the caller asked for
    /// (rows rendered in the session's output format, or the DDL text) as
    /// opposed to a status sentence or a human listing. One-shot mode prints
    /// data on standard output and the rest on standard error under
    /// `-o json|jsonl`, where stdout must stay machine-readable.
    ///
    /// Exhaustive on purpose: a new command has to be classified.
    pub fn prints_data(&self) -> bool {
        match self {
            Command::ListDatabases
            | Command::ListTables
            | Command::DescribeTable { .. }
            | Command::DumpDdl { .. }
            | Command::ExecuteNamedQuery { .. }
            | Command::ListUsers
            | Command::ListIndexes
            | Command::ListPragmas
            | Command::ListCollections
            | Command::DescribeCollection { .. }
            | Command::ListMongoIndexes
            | Command::MongoStats
            | Command::MongoFind { .. }
            | Command::MongoAggregate { .. }
            | Command::MongoTextSearch { .. }
            | Command::ExplainRaw { .. }
            | Command::ExplainFormatted { .. }
            // asked for by name: the value / the summary is the answer
            | Command::ShowConfig
            | Command::ConfigGet { .. } => true,
            Command::Quit
            | Command::Help
            | Command::ConnectDatabase { .. }
            | Command::ToggleExpandedDisplay
            | Command::ToggleExplainMode
            | Command::ToggleExplainTuiMode
            | Command::ConfigMenu
            | Command::ConfigSet { .. }
            | Command::ConfigEdit
            | Command::WriteScript { .. }
            | Command::LoadScript { .. }
            | Command::EditMultiline
            | Command::CopyExplainPlan
            | Command::ListNamedQueries
            | Command::SaveNamedQuery { .. }
            | Command::DeleteNamedQuery { .. }
            | Command::ListSessions
            | Command::SaveSession { .. }
            | Command::DeleteSession { .. }
            | Command::ConnectSession { .. }
            | Command::ListRecentConnections
            | Command::ClearRecentConnections
            | Command::ClearSessionHistory { .. }
            | Command::SetMultilineIndicator { .. }
            | Command::TogglePager
            | Command::ToggleBanner
            | Command::ToggleServerInfo
            | Command::ToggleAutocomplete
            | Command::ToggleColumnSelection
            | Command::SetColumnSelectionThreshold { .. }
            | Command::ClearColumnViews
            | Command::ResetView
            | Command::SetVectorDisplayMode { .. }
            | Command::ShowVectorDisplayConfig
            | Command::ToggleVectorStatistics
            | Command::VaultCacheStatus
            | Command::VaultCacheClear
            | Command::VaultCacheRefresh { .. }
            | Command::VaultCacheExpired
            | Command::SavePassword { .. }
            | Command::ListPasswords
            | Command::DeletePassword { .. }
            | Command::ShowPgpass
            | Command::ShowMyconf
            | Command::ListDockerContainers
            | Command::CreateMongoIndex { .. }
            | Command::DropMongoIndex { .. }
            | Command::ExplainExport { .. }
            | Command::ShowPoolStats
            | Command::ComplexDisplayMode { .. }
            | Command::ComplexDisplayJsonToggle
            | Command::SchemaViewer
            | Command::AiStatus
            | Command::AiSetup
            | Command::AiSelectProvider { .. }
            | Command::AiSelectModel { .. }
            | Command::AiToggle { .. }
            | Command::AiClearHistory
            | Command::AiLogin
            | Command::AiLogout
            | Command::AiGenerateSql { .. } => false,
        }
    }
}

impl CommandExecutor for Command {
    async fn execute(
        &self,
        database: &Arc<Mutex<Database>>,
        config: &mut DbCrustConfig,
        last_script: &mut String,
        _interrupt_flag: &Arc<AtomicBool>,
        prompt: &mut DbPrompt,
    ) -> Result<CommandResult, CommandError> {
        match self {
            Command::Quit => Ok(CommandResult::Exit),
            Command::Help => {
                let help_text = generate_help_text();
                Ok(CommandResult::Output(help_text))
            }

            Command::ToggleExpandedDisplay => {
                let mut db = database.lock().unwrap();
                db.toggle_expanded_display();
                let status = if db.is_expanded_display() {
                    "on"
                } else {
                    "off"
                };
                Ok(CommandResult::Output(format!(
                    "Expanded display is {status}."
                )))
            }

            Command::ToggleExplainMode => {
                let mut db = database.lock().unwrap();
                if !db.is_explain_mode() && !db.supports_explain() {
                    return Ok(CommandResult::Error(format!(
                        "{} has no query plans: explain mode stays off",
                        db.get_database_type()
                    )));
                }
                db.toggle_explain_mode();
                let status = if db.is_explain_mode() { "on" } else { "off" };
                Ok(CommandResult::Output(format!("Explain mode is {status}.")))
            }

            Command::ToggleExplainTuiMode => {
                #[cfg(not(feature = "explain-tui"))]
                {
                    Ok(CommandResult::Error(
                        crate::features::FeatureNotCompiled::ExplainTui.to_string(),
                    ))
                }
                #[cfg(feature = "explain-tui")]
                {
                    let mut db = database.lock().unwrap();
                    db.toggle_explain_tui_mode();
                    let status = if db.is_explain_tui_mode() {
                        "ON"
                    } else {
                        "OFF"
                    };
                    let db_type = db.get_database_type();

                    // Check if TUI can run
                    if db.is_explain_tui_mode() {
                        if !crate::explain_tui::can_run_tui() {
                            db.toggle_explain_tui_mode(); // Turn it back off
                            if let Some(reason) = crate::explain_tui::tui_unavailable_reason() {
                                return Ok(CommandResult::Error(format!(
                                    "Cannot enable TUI mode: {reason}"
                                )));
                            }
                        }

                        // Check database compatibility
                        if !matches!(db_type, crate::database::DatabaseType::PostgreSQL) {
                            db.toggle_explain_tui_mode(); // Turn it back off
                            return Ok(CommandResult::Error(format!(
                                "Explain TUI mode currently only supports PostgreSQL. Current database: {}",
                                db_type.display_name()
                            )));
                        }

                        Ok(CommandResult::Output(format!(
                            "Explain TUI visualizer mode: {status}\n\
                             Queries will now display in an interactive TUI.\n\
                             Press 'q' to exit the visualizer and return to the prompt."
                        )))
                    } else {
                        Ok(CommandResult::Output(format!(
                            "Explain TUI visualizer mode: {status}"
                        )))
                    }
                }
            }

            Command::ShowConfig | Command::ConfigGet { .. }
                if machine_listing_format(database.lock().unwrap().output_format()) =>
            {
                let key = match self {
                    Command::ConfigGet { key } => key.as_deref(),
                    _ => None,
                };
                match crate::config_editor::listing_rows(config, key) {
                    Ok(rows) => {
                        let db = database.lock().unwrap();
                        Ok(CommandResult::Output(render_command_results(&db, &rows)))
                    }
                    Err(e) => Ok(CommandResult::Error(e)),
                }
            }

            Command::ShowConfig => {
                // Never Debug-dump the whole Config: it embeds decrypted vault
                // credentials and other secrets in memory. The schema-driven
                // summary only renders whitelisted fields (passwords sanitized).
                Ok(CommandResult::Output(crate::config_editor::render_summary(
                    config,
                )))
            }

            Command::ConfigMenu => {
                if crate::config_editor::can_run_interactive() {
                    match crate::config_editor::run_menu(config) {
                        Ok(message) => Ok(CommandResult::Output(message)),
                        Err(e) => Ok(CommandResult::Error(e)),
                    }
                } else {
                    // No TTY (piped/scripted use): fall back to the summary.
                    Ok(CommandResult::Output(crate::config_editor::render_summary(
                        config,
                    )))
                }
            }

            Command::ConfigGet { key } => {
                match crate::config_editor::get_value(config, key.as_deref()) {
                    Ok(output) => Ok(CommandResult::Output(output)),
                    Err(e) => Ok(CommandResult::Error(e)),
                }
            }

            Command::ConfigSet { key, value } => {
                match crate::config_editor::set_value(config, key, value) {
                    Ok(message) => Ok(CommandResult::Output(message)),
                    Err(e) => Ok(CommandResult::Error(e)),
                }
            }

            Command::ConfigEdit => match crate::config_editor::edit_in_editor(config) {
                Ok(message) => Ok(CommandResult::Output(message)),
                Err(e) => Ok(CommandResult::Error(e)),
            },

            Command::SchemaViewer => {
                #[cfg(not(feature = "explain-tui"))]
                {
                    Ok(CommandResult::Error(
                        crate::features::FeatureNotCompiled::ExplainTui.to_string(),
                    ))
                }
                #[cfg(feature = "explain-tui")]
                {
                    // Check if TUI can run
                    if !crate::explain_tui::can_run_tui() {
                        if let Some(reason) = crate::explain_tui::tui_unavailable_reason() {
                            return Ok(CommandResult::Error(format!(
                                "Cannot launch schema viewer: {reason}"
                            )));
                        }
                    }

                    // Load schema metadata (fast: only names + FK relationships)
                    let mut db = database.lock().unwrap();
                    let schema_data = crate::schema_tui::load_schema_data(&mut db).await;
                    drop(db);

                    match schema_data {
                        Ok(data) => match crate::schema_tui::run_schema_tui(data, database.clone())
                        {
                            Ok(_) => Ok(CommandResult::Continue),
                            Err(e) => Ok(CommandResult::Error(format!("Schema viewer error: {e}"))),
                        },
                        Err(e) => Ok(CommandResult::Error(format!(
                            "Failed to load schema data: {e}"
                        ))),
                    }
                }
            }

            Command::ListDatabases => {
                let mut db = database.lock().unwrap();
                match db.list_databases().await {
                    Ok(results) => {
                        if results.is_empty() {
                            Ok(nothing_found(&db, "No databases found."))
                        } else {
                            Ok(CommandResult::Output(render_command_results(&db, &results)))
                        }
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to list databases: {e}"
                    ))),
                }
            }

            Command::ListTables => {
                let mut db = database.lock().unwrap();
                match db.list_tables().await {
                    Ok(results) => {
                        if results.is_empty() {
                            Ok(nothing_found(&db, "No tables found."))
                        } else {
                            Ok(CommandResult::Output(render_command_results(&db, &results)))
                        }
                    }
                    Err(e) => Ok(CommandResult::Error(format!("Failed to list tables: {e}"))),
                }
            }

            Command::DescribeTable { table_name } => {
                let mut db = database.lock().unwrap();
                match table_name {
                    Some(name) => match db.get_table_details(name).await {
                        Ok(details) => match db.output_format() {
                            crate::cli::OutputFormat::Json | crate::cli::OutputFormat::Jsonl => {
                                match serde_json::to_string(&details) {
                                    Ok(json) => Ok(CommandResult::Output(json)),
                                    Err(e) => Ok(CommandResult::Error(format!(
                                        "Failed to serialize table details: {e}"
                                    ))),
                                }
                            }
                            _ => Ok(CommandResult::Output(crate::format::format_table_details(
                                &details,
                            ))),
                        },
                        Err(e) => Ok(CommandResult::Error(format!(
                            "Failed to describe table '{name}': {e}"
                        ))),
                    },
                    None => {
                        // List all tables when no table name provided
                        match db.list_tables().await {
                            Ok(results) => {
                                if results.is_empty() {
                                    Ok(nothing_found(&db, "No tables found."))
                                } else {
                                    Ok(CommandResult::Output(render_command_results(&db, &results)))
                                }
                            }
                            Err(e) => {
                                Ok(CommandResult::Error(format!("Failed to list tables: {e}")))
                            }
                        }
                    }
                }
            }

            Command::DumpDdl { tables } => {
                let mut db = database.lock().unwrap();
                let db_type = db.get_database_type();

                // With no explicit tables, dump everything up to a cap so a
                // huge catalog can't produce an unbounded dump
                const DDL_TABLE_CAP: usize = 100;
                let (names, overflow_note) = if tables.is_empty() {
                    match crate::ddl::collect_table_names(&mut *db, &db_type).await {
                        Ok(mut names) => {
                            let total = names.len();
                            if total > DDL_TABLE_CAP {
                                names.truncate(DDL_TABLE_CAP);
                                (
                                    names,
                                    Some(format!(
                                        "-- …and {} more tables; run \\ddl <table …> for specific tables",
                                        total - DDL_TABLE_CAP
                                    )),
                                )
                            } else {
                                (names, None)
                            }
                        }
                        Err(e) => {
                            return Ok(CommandResult::Error(format!("Failed to list tables: {e}")));
                        }
                    }
                } else {
                    (tables.clone(), None)
                };

                if names.is_empty() {
                    return Ok(CommandResult::Output("-- no tables found".to_string()));
                }

                // Parallel fetch (bounded concurrency) + the same compact DDL
                // serialization the AI agent uses
                let details = db.get_table_details_bulk(&names).await;
                // A table asked for by name that does not exist is an error,
                // not a comment line in a successful dump
                if !tables.is_empty() {
                    let missing: Vec<&str> = details
                        .iter()
                        .filter(|(_, detail)| detail.is_none())
                        .map(|(name, _)| name.as_str())
                        .collect();
                    if !missing.is_empty() {
                        return Ok(CommandResult::Error(format!(
                            "Table not found: {}",
                            missing.join(", ")
                        )));
                    }
                }
                let mut out = String::new();
                for (name, detail) in details {
                    match detail {
                        Some(d) => {
                            out.push_str(&crate::ddl::format_table_ddl(&d, &db_type));
                            out.push('\n');
                        }
                        None => {
                            out.push_str(&format!("-- {name}: no details available\n"));
                        }
                    }
                }
                if let Some(note) = overflow_note {
                    out.push_str(&note);
                    out.push('\n');
                }
                Ok(CommandResult::Output(out.trim_end().to_string()))
            }

            Command::ConnectDatabase { database_name } => {
                let mut db = database.lock().unwrap();
                match db.connect_to_db(database_name).await {
                    Ok(_) => {
                        // Update prompt with new database name
                        let username = db.get_username().to_string();
                        let new_db_name = db.get_current_db();
                        *prompt = DbPrompt::with_config(
                            username,
                            new_db_name.clone(),
                            config.multiline_prompt_indicator.clone(),
                        );
                        Ok(CommandResult::Output(format!(
                            "Connected to database '{new_db_name}'."
                        )))
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to connect to database '{database_name}': {e}"
                    ))),
                }
            }

            Command::ListSessions => {
                let sessions = config.list_sessions();
                if sessions.is_empty() {
                    Ok(CommandResult::Output(
                        "No saved sessions found. Use \\ss <name> to save a session.".to_string(),
                    ))
                } else {
                    let mut output = String::new();
                    output.push_str("Saved sessions:\n");
                    for (name, session) in sessions.iter() {
                        let db_type = session.database_type.display_name();
                        if session.database_type.is_file_based() {
                            if let Some(ref file_path) = session.file_path {
                                output.push_str(&format!("  {name} - {file_path} ({db_type})\n"));
                            } else {
                                output.push_str(&format!("  {name} - SQLite (no path)\n"));
                            }
                        } else {
                            output.push_str(&format!(
                                "  {} - {}@{}:{}/{} ({})\n",
                                name,
                                session.user,
                                session.host,
                                session.port,
                                session.dbname,
                                db_type
                            ));
                        }
                    }
                    Ok(CommandResult::Output(output))
                }
            }

            Command::ListRecentConnections => {
                let recent = config.get_recent_connections();
                if recent.is_empty() {
                    Ok(CommandResult::Output(
                        "No recent connections found.".to_string(),
                    ))
                } else {
                    let mut output = String::new();
                    output.push_str("Recent connections:\n");
                    for (i, conn) in recent.iter().take(20).enumerate() {
                        let status = if conn.success { "✅" } else { "❌" };
                        let timestamp = conn.timestamp.format("%Y-%m-%d %H:%M");
                        let db_type = conn.database_type.display_name();
                        output.push_str(&format!(
                            "  {}: {} {} - {} ({})\n",
                            i + 1,
                            status,
                            conn.display_name,
                            timestamp,
                            db_type
                        ));
                    }
                    Ok(CommandResult::Output(output))
                }
            }

            Command::ClearRecentConnections => {
                if let Err(e) = config.clear_recent_connections() {
                    Ok(CommandResult::Error(format!(
                        "Failed to clear recent connections: {e}"
                    )))
                } else {
                    Ok(CommandResult::Output(
                        "Recent connections cleared.".to_string(),
                    ))
                }
            }

            Command::SaveSession {
                name,
                password_command,
            } => {
                // Extract connection info from database and use the proper save method
                let db = database.lock().unwrap();
                let connection_info = match db.get_connection_info() {
                    Some(info) => info,
                    None => {
                        return Ok(CommandResult::Error(
                            "Cannot save session: connection information not available. This may happen with certain connection types.".to_string()
                        ));
                    }
                };

                match config.save_session_with_ssh_tunnel(
                    name,
                    connection_info,
                    password_command.as_deref(),
                    db.ssh_tunnel_settings(),
                ) {
                    Ok(_) => {
                        let suffix = if password_command.is_some() {
                            " Password command configured."
                        } else {
                            ""
                        };
                        Ok(CommandResult::Output(format!(
                            "Session '{name}' saved successfully.{suffix}"
                        )))
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to save session '{name}': {e}"
                    ))),
                }
            }

            Command::DeleteSession { name } => match config.delete_session(name) {
                Ok(true) => Ok(CommandResult::Output(format!(
                    "Session '{name}' deleted successfully."
                ))),
                Ok(false) => Ok(CommandResult::Error(format!(
                    "Session '{name}' not found. Use \\s to list available sessions."
                ))),
                Err(e) => Ok(CommandResult::Error(format!(
                    "Failed to delete session '{name}': {e}"
                ))),
            },

            Command::ConnectSession { name } => {
                // Switching engines needs the front end's full connect flow
                // (password management, tunnels, Docker, Vault), so only
                // check that the session exists and hand its name back.
                if config.get_session(name).is_some() {
                    Ok(CommandResult::ConnectSession(name.clone()))
                } else {
                    Ok(CommandResult::Error(format!(
                        "Session '{name}' not found. Use \\s to list available sessions."
                    )))
                }
            }

            Command::ListNamedQueries => {
                // Get current context for filtering
                let (current_database_type, current_session_id) = {
                    let db = database.lock().unwrap();
                    let db_type = db
                        .get_connection_info()
                        .map(|info| info.database_type.clone());
                    let session_id = SessionId::from_database(&db).map(|sid| sid.identifier);
                    (db_type, session_id)
                };

                // Use new API to list available queries with scope information
                let available_queries = config.list_available_named_queries(
                    current_database_type.as_ref(),
                    current_session_id.as_deref(),
                );

                if available_queries.is_empty() {
                    Ok(CommandResult::Output("No named queries available in current context.\nUse \\ns <name> <query> to save a session query.\nUse \\ns -g <name> <query> for global queries.\nUse \\ns --postgres <name> <query> for PostgreSQL-only queries.".to_string()))
                } else {
                    let mut output = String::new();
                    output.push_str("Named queries:\n");
                    for (name, query, scope) in available_queries.iter() {
                        let preview = if query.len() > 45 {
                            format!("{}...", &query[..42])
                        } else {
                            query.clone()
                        };

                        let scope_str = match scope {
                            NamedQueryScope::Global => "[global]".to_string(),
                            NamedQueryScope::DatabaseType(db_type) => {
                                format!("[{}]", db_type.to_string().to_lowercase())
                            }
                            NamedQueryScope::Session(_) => "[session]".to_string(),
                        };

                        output.push_str(&format!("  {name:<15} {scope_str:<10} - {preview}\n"));
                    }
                    Ok(CommandResult::Output(output))
                }
            }

            Command::SaveNamedQuery {
                name,
                query,
                global,
                postgres,
                mysql,
                sqlite,
            } => {
                // Determine scope based on flags
                let scope = if *global {
                    NamedQueryScope::Global
                } else if *postgres {
                    NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL)
                } else if *mysql {
                    NamedQueryScope::DatabaseType(DatabaseType::MySQL)
                } else if *sqlite {
                    NamedQueryScope::DatabaseType(DatabaseType::SQLite)
                } else {
                    // Default to session scope
                    let session_id = {
                        let db = database.lock().unwrap();
                        SessionId::from_database(&db)
                            .map(|sid| sid.identifier)
                            .unwrap_or_else(|| "unknown".to_string())
                    };
                    NamedQueryScope::Session(session_id)
                };

                // A query with `$1`/`$*`/`$@` is a template: its SQL only exists
                // once a call fills it, so there is nothing to test yet
                let untestable = crate::named_queries::Signature::of(query).has_parameters();

                // Test query before saving if enabled
                if config.test_named_query_before_saving && !untestable {
                    let mut db = database.lock().unwrap();
                    // Try to execute the query in a transaction (rollback to avoid side effects)
                    match db.test_query_execution(query).await {
                        Ok(_) => {
                            // Query is valid, proceed with saving
                        }
                        Err(e) => {
                            return Ok(CommandResult::Error(format!(
                                "Query test failed: {e}\nQuery not saved. Use config option 'test_named_query_before_saving = false' to disable testing."
                            )));
                        }
                    }
                }

                match config.add_named_query_with_scope(name, query, scope.clone()) {
                    Ok(_) => {
                        let scope_str = match scope {
                            NamedQueryScope::Global => "global".to_string(),
                            NamedQueryScope::DatabaseType(db_type) => {
                                db_type.to_string().to_lowercase()
                            }
                            NamedQueryScope::Session(_) => "session".to_string(),
                        };
                        let untested_note = if config.test_named_query_before_saving && untestable {
                            "\nNot tested before saving: the query has parameters ($1, $*, $@), so its SQL is only known when it is called."
                        } else {
                            ""
                        };
                        Ok(CommandResult::Output(format!(
                            "Named query '{name}' saved successfully (scope: {scope_str}).{untested_note}"
                        )))
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to save named query '{name}': {e}"
                    ))),
                }
            }

            Command::DeleteNamedQuery { name } => {
                // Get current context for scoped query lookup
                let (current_database_type, current_session_id) = {
                    let db = database.lock().unwrap();
                    let db_type = db
                        .get_connection_info()
                        .map(|info| info.database_type.clone());
                    let session_id = db
                        .get_connection_info()
                        .map(|info| SessionId::from_connection_info(info).identifier);
                    (db_type, session_id)
                };

                // Try to find the query first to determine which scope to delete from
                if let Some(query) = config.get_available_named_query(
                    name,
                    current_database_type.as_ref(),
                    current_session_id.as_deref(),
                ) {
                    let scope = query.scope.clone();
                    match config.delete_named_query_with_scope(name, &scope) {
                        Ok(true) => {
                            let scope_str = match scope {
                                crate::config::NamedQueryScope::Global => "global",
                                crate::config::NamedQueryScope::DatabaseType(ref db_type) => {
                                    &format!("{db_type}")
                                }
                                crate::config::NamedQueryScope::Session(_) => "session",
                            };
                            Ok(CommandResult::Output(format!(
                                "Named query '{name}' deleted successfully (scope: {scope_str})."
                            )))
                        }
                        Ok(false) => Ok(CommandResult::Error(format!(
                            "Named query '{name}' not found."
                        ))),
                        Err(e) => Ok(CommandResult::Error(format!(
                            "Failed to delete named query '{name}': {e}"
                        ))),
                    }
                } else {
                    Ok(CommandResult::Error(format!(
                        "Named query '{name}' not found in current context."
                    )))
                }
            }

            Command::ExecuteNamedQuery { name, args } => {
                // Get current context for scoped query lookup
                let (current_database_type, current_session_id) = {
                    let db = database.lock().unwrap();
                    let db_type = db
                        .get_connection_info()
                        .map(|info| info.database_type.clone());
                    let session_id = SessionId::from_database(&db).map(|sid| sid.identifier);
                    (db_type, session_id)
                };

                match config.get_available_named_query(
                    name,
                    current_database_type.as_ref(),
                    current_session_id.as_deref(),
                ) {
                    Some(named_query) => {
                        // Apply parameter substitution; a wrong number of arguments
                        // never reaches the database.
                        let final_query =
                            match dbcrust_core::named_query::expand(&named_query.query, args) {
                                Ok(sql) => sql,
                                Err(e) => {
                                    return Ok(CommandResult::Error(e.message(
                                        name,
                                        &dbcrust_core::named_query::Signature::of(
                                            &named_query.query,
                                        ),
                                    )));
                                }
                            };
                        let mut db = database.lock().unwrap();

                        // Execute the query
                        match db
                            .execute_query_with_info_no_column_selection(&final_query)
                            .await
                        {
                            Ok(results) => {
                                if results.data.is_empty() {
                                    Ok(nothing_found(
                                        &db,
                                        "Query executed successfully (no results).",
                                    ))
                                } else {
                                    // The mask keeps a SQL NULL a `null` in JSON
                                    let rendered = crate::format::render_query_results_checked(
                                        &results.data,
                                        results.column_info.as_ref(),
                                        db.output_format(),
                                        db.is_expanded_display(),
                                        &results.nulls,
                                        results.more_rows,
                                    );
                                    if rendered.cut
                                        && db.output_format() == crate::cli::OutputFormat::Csv
                                    {
                                        eprintln!("{}", crate::format::CSV_CUT_WARNING);
                                    }
                                    if let Some(warning) = crate::format::table_cut_warning(
                                        &db.get_database_type(),
                                        db.output_format(),
                                        rendered.cut,
                                    ) {
                                        eprintln!("{warning}");
                                    }
                                    Ok(CommandResult::Output(rendered.text))
                                }
                            }
                            Err(e) => Ok(CommandResult::failed(
                                format!("Error executing named query '{name}': {e}"),
                                &*e,
                            )),
                        }
                    }
                    None => Ok(CommandResult::Error(format!(
                        "Named query '{name}' not found or not available in current context.\nUse \\n to list available queries."
                    ))),
                }
            }

            Command::WriteScript { filename } => {
                if last_script.is_empty() {
                    Ok(CommandResult::Error(
                        "No script to write: \\w saves the script you edited with \\ed or loaded with \\i, not the last query.".to_string(),
                    ))
                } else {
                    match std::fs::write(filename, last_script) {
                        Ok(_) => Ok(CommandResult::Output(format!(
                            "Script saved to '{filename}'."
                        ))),
                        Err(e) => Ok(CommandResult::Error(format!(
                            "Failed to write script to '{filename}': {e}"
                        ))),
                    }
                }
            }

            Command::LoadScript { filename } => match std::fs::read_to_string(filename) {
                Ok(content) => {
                    *last_script = content.clone();
                    let line_count = content.lines().count();
                    Ok(CommandResult::Output(format!(
                        "Script loaded from '{filename}' ({line_count} lines). Press Enter to execute, \\ed to edit, or \\w to save elsewhere."
                    )))
                }
                Err(e) => Ok(CommandResult::Error(format!(
                    "Failed to load script from '{filename}': {e}"
                ))),
            },

            Command::EditMultiline => {
                // Launch external editor with current script content
                match crate::script::edit_multiline_script(last_script) {
                    Ok(edited_content) => {
                        *last_script = edited_content.clone();
                        if edited_content.trim().is_empty() {
                            Ok(CommandResult::Output(
                                "Editor closed with empty content.".to_string(),
                            ))
                        } else {
                            let line_count = edited_content.lines().count();
                            Ok(CommandResult::Output(format!(
                                "Script edited ({line_count} lines). Execute it by pressing Enter, or save with \\w filename"
                            )))
                        }
                    }
                    Err(e) => Ok(CommandResult::Error(format!("Editor error: {e}"))),
                }
            }

            Command::ListUsers => {
                let mut db = database.lock().unwrap();
                match db.list_users().await {
                    Ok(results) => {
                        if results.is_empty() {
                            Ok(nothing_found(&db, "No users found."))
                        } else {
                            let output = render_listing(&db, &results);
                            Ok(CommandResult::Output(output))
                        }
                    }
                    Err(e) => Ok(CommandResult::Error(format!("Failed to list users: {e}"))),
                }
            }

            Command::ListIndexes => {
                let mut db = database.lock().unwrap();
                match db.list_indexes().await {
                    Ok(results) => {
                        if results.is_empty() {
                            Ok(nothing_found(&db, "No indexes found."))
                        } else {
                            let output = render_listing(&db, &results);
                            Ok(CommandResult::Output(output))
                        }
                    }
                    Err(e) => Ok(CommandResult::Error(format!("Failed to list indexes: {e}"))),
                }
            }

            Command::ShowPgpass => match crate::pgpass::get_pgpass_path() {
                Some(path) => {
                    let exists = std::path::Path::new(&path).exists();
                    Ok(CommandResult::Output(format!(
                        "PostgreSQL .pgpass file: {} (exists: {})",
                        path.to_string_lossy(),
                        exists
                    )))
                }
                None => Ok(CommandResult::Output(
                    "No .pgpass file path configured.".to_string(),
                )),
            },

            Command::ShowMyconf => match crate::myconf::get_mysql_config_path() {
                Some(path) => {
                    let exists = std::path::Path::new(&path).exists();
                    Ok(CommandResult::Output(format!(
                        "MySQL .my.cnf file: {} (exists: {})",
                        path.to_string_lossy(),
                        exists
                    )))
                }
                None => Ok(CommandResult::Output(
                    "No .my.cnf file path configured.".to_string(),
                )),
            },

            Command::CopyExplainPlan => {
                #[cfg(not(feature = "clipboard"))]
                {
                    Ok(CommandResult::Error(
                        crate::features::FeatureNotCompiled::Clipboard.to_string(),
                    ))
                }
                #[cfg(feature = "clipboard")]
                {
                    use arboard::Clipboard;
                    let db = database.lock().unwrap();
                    match db.get_last_json_plan() {
                        Some(json_plan) => match Clipboard::new() {
                            Ok(mut clipboard) => match clipboard.set_text(json_plan.clone()) {
                                Ok(()) => Ok(CommandResult::Output(format!(
                                    "EXPLAIN JSON plan copied to clipboard ({} characters)",
                                    json_plan.len()
                                ))),
                                Err(e) => Ok(CommandResult::Error(format!(
                                    "Error copying to clipboard: {e}"
                                ))),
                            },
                            Err(e) => Ok(CommandResult::Error(format!(
                                "Error accessing clipboard: {e}"
                            ))),
                        },
                        None => {
                            // Check if we have a database client to provide a more specific error message
                            if let Some(database_client) = db.get_database_client() {
                                if database_client
                                    .get_connection_info()
                                    .database_type
                                    .is_file_based()
                                {
                                    Ok(CommandResult::Error("\\ecopy is not supported for SQLite databases. SQLite EXPLAIN queries don't produce JSON plans.".to_string()))
                                } else {
                                    Ok(CommandResult::Error("No EXPLAIN JSON plan available. Run an EXPLAIN query first with \\ef or \\er.".to_string()))
                                }
                            } else {
                                Ok(CommandResult::Error("No EXPLAIN JSON plan available. Run an EXPLAIN query first with \\ef or \\er.".to_string()))
                            }
                        }
                    }
                }
            }

            Command::ListPragmas => {
                let mut db = database.lock().unwrap();
                match db.list_pragmas().await {
                    Ok(results) => {
                        if results.is_empty() {
                            Ok(nothing_found(&db, "No pragmas found."))
                        } else {
                            let output = render_listing(&db, &results);
                            Ok(CommandResult::Output(output))
                        }
                    }
                    Err(e) => Ok(CommandResult::Error(format!("Failed to list pragmas: {e}"))),
                }
            }

            Command::ListDockerContainers => {
                #[cfg(not(feature = "docker"))]
                {
                    Ok(CommandResult::Error(
                        crate::features::FeatureNotCompiled::Docker.to_string(),
                    ))
                }
                #[cfg(feature = "docker")]
                match crate::docker::DockerClient::new() {
                    Ok(docker_client) => match docker_client.list_database_containers().await {
                        Ok(containers) => {
                            if containers.is_empty() {
                                Ok(CommandResult::Output(
                                    "No database containers found.".to_string(),
                                ))
                            } else {
                                let output = containers
                                    .iter()
                                    .map(|c| {
                                        let db_type = c
                                            .database_type
                                            .as_ref()
                                            .map(|dt| dt.to_string())
                                            .unwrap_or_else(|| "Unknown".to_string());
                                        format!("{} ({})", c.name, db_type)
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                Ok(CommandResult::Output(format!(
                                    "Available database containers:\n{output}"
                                )))
                            }
                        }
                        Err(e) => Ok(CommandResult::Error(format!(
                            "Failed to list Docker containers: {e}"
                        ))),
                    },
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to connect to Docker: {e}"
                    ))),
                }
            }

            Command::ExplainRaw { query } => {
                let mut db = database.lock().unwrap();
                match db.execute_explain_query_raw(query).await {
                    Ok(results) => {
                        // `-o json|jsonl|csv|expanded` asks for rows, the
                        // table is only the default
                        let output = render_listing(&db, &results);
                        Ok(CommandResult::Output(output))
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to explain query: {e}"
                    ))),
                }
            }

            Command::ExplainFormatted { query } => {
                let mut db = database.lock().unwrap();
                // Use execute_explain_query_formatted which provides the same output as explain mode
                // and automatically stores the JSON plan for \ecopy
                match db.execute_explain_query_formatted(query).await {
                    Ok(results) => {
                        let output = render_listing(&db, &results);
                        Ok(CommandResult::Output(output))
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to explain query: {e}"
                    ))),
                }
            }

            Command::ExplainExport { query, filename } => {
                let mut db = database.lock().unwrap();
                match db.execute_explain_query_formatted(query).await {
                    Ok(results) => {
                        // A file keeps the plan only: no colours, emoji or grade
                        let results = dbcrust_core::performance_analyzer::plain_plan_rows(&results);
                        let output = crate::format::format_query_results_psql(&results);
                        match std::fs::write(filename, &output) {
                            Ok(_) => Ok(CommandResult::Output(format!(
                                "EXPLAIN results exported to {filename}"
                            ))),
                            Err(e) => Ok(CommandResult::Error(format!(
                                "Failed to write to {filename}: {e}"
                            ))),
                        }
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to explain query: {e}"
                    ))),
                }
            }

            Command::SetMultilineIndicator { indicator } => {
                config.multiline_prompt_indicator = indicator.clone();
                config
                    .save_with_documentation()
                    .map_err(|e| CommandError::DatabaseError(e.into()))?;
                Ok(CommandResult::Output(format!(
                    "Multiline indicator set to: {indicator} (will take effect on next restart)"
                )))
            }

            Command::TogglePager => {
                config.pager_enabled = !config.pager_enabled;
                config
                    .save_with_documentation()
                    .map_err(|e| CommandError::DatabaseError(e.into()))?;
                let status = if config.pager_enabled {
                    "enabled"
                } else {
                    "disabled"
                };
                Ok(CommandResult::Output(format!("Pager is now {status}.")))
            }

            Command::ToggleBanner => {
                config.show_banner = !config.show_banner;
                config
                    .save_with_documentation()
                    .map_err(|e| CommandError::DatabaseError(e.into()))?;
                let status = if config.show_banner {
                    "enabled"
                } else {
                    "disabled"
                };
                Ok(CommandResult::Output(format!("Banner is now {status}.")))
            }

            Command::ToggleServerInfo => {
                config.show_server_info = !config.show_server_info;
                config
                    .save_with_documentation()
                    .map_err(|e| CommandError::DatabaseError(e.into()))?;
                let status = if config.show_server_info {
                    "enabled"
                } else {
                    "disabled"
                };
                Ok(CommandResult::Output(format!(
                    "Server info display is now {status}."
                )))
            }

            Command::ToggleAutocomplete => {
                config.autocomplete_enabled = !config.autocomplete_enabled;
                config
                    .save_with_documentation()
                    .map_err(|e| CommandError::DatabaseError(e.into()))?;
                let status = if config.autocomplete_enabled {
                    "enabled"
                } else {
                    "disabled"
                };
                Ok(CommandResult::Output(format!(
                    "Autocomplete is now {status}."
                )))
            }

            Command::ToggleColumnSelection => {
                let mut db = database.lock().unwrap();
                let new_status = db.toggle_column_select_mode();
                let status = if new_status { "enabled" } else { "disabled" };
                Ok(CommandResult::Output(format!(
                    "Column selection mode is now {status}."
                )))
            }

            Command::SetColumnSelectionThreshold { threshold } => {
                config.column_selection_threshold = *threshold;
                config
                    .save_with_documentation()
                    .map_err(|e| CommandError::DatabaseError(e.into()))?;
                Ok(CommandResult::Output(format!(
                    "Column selection threshold set to: {threshold}"
                )))
            }

            Command::ClearColumnViews => {
                let mut db = database.lock().unwrap();
                db.clear_column_views();
                Ok(CommandResult::Output("Column views cleared.".to_string()))
            }

            Command::ResetView => {
                let mut db = database.lock().unwrap();
                if db.is_explain_mode() {
                    db.toggle_explain_mode();
                }
                if db.is_expanded_display() {
                    db.toggle_expanded_display();
                }
                db.reset_column_view();
                config.explain_mode_default = false;
                config.expanded_display_default = false;
                config
                    .save_with_documentation()
                    .map_err(|e| CommandError::DatabaseError(e.into()))?;
                Ok(CommandResult::Output(
                    "View settings reset to defaults.".to_string(),
                ))
            }

            // Vector display commands
            Command::SetVectorDisplayMode { mode } => {
                use crate::vector_display::VectorDisplayMode;

                if mode.is_empty() {
                    return Ok(CommandResult::Output(format!(
                        "Current vector display mode: {}\nAvailable modes: {}",
                        config.vector_display.display_mode,
                        VectorDisplayMode::all_modes().join(", ")
                    )));
                }

                match mode.parse::<VectorDisplayMode>() {
                    Ok(new_mode) => {
                        config.vector_display.display_mode = new_mode;

                        // Update global config so formatters can use it immediately
                        crate::vector_display::set_global_vector_config(
                            config.vector_display.clone(),
                        );

                        config
                            .save_with_documentation()
                            .map_err(|e| CommandError::DatabaseError(e.into()))?;
                        Ok(CommandResult::Output(format!(
                            "Vector display mode set to: {mode}"
                        )))
                    }
                    Err(e) => Ok(CommandResult::Error(e.to_string())),
                }
            }

            Command::ShowVectorDisplayConfig => {
                let config_display = format!(
                    "Vector Display Configuration:\n\
                    • Display mode: {}\n\
                    • Truncation length: {}\n\
                    • Viz width: {}\n\
                    • Show statistics: {}\n\
                    • Dimension threshold: {}\n\
                    • Show dimensions: {}",
                    config.vector_display.display_mode,
                    config.vector_display.truncation_length,
                    config.vector_display.viz_width,
                    config.vector_display.show_statistics,
                    config.vector_display.dimension_threshold,
                    config.vector_display.show_dimensions
                );
                Ok(CommandResult::Output(config_display))
            }

            Command::ToggleVectorStatistics => {
                config.vector_display.show_statistics = !config.vector_display.show_statistics;

                // Update global config so formatters can use it immediately
                crate::vector_display::set_global_vector_config(config.vector_display.clone());

                config
                    .save_with_documentation()
                    .map_err(|e| CommandError::DatabaseError(e.into()))?;
                let status = if config.vector_display.show_statistics {
                    "enabled"
                } else {
                    "disabled"
                };
                Ok(CommandResult::Output(format!(
                    "Vector statistics display is now {status}."
                )))
            }

            // Vault credential cache commands
            Command::VaultCacheStatus => {
                if !config.vault_credential_cache_enabled {
                    return Ok(CommandResult::Output(
                        "Vault credential caching is disabled.".to_string(),
                    ));
                }

                let cached_creds = config.list_cached_vault_credentials();
                if let Some(lock) = config.vault_cache_lock() {
                    Ok(CommandResult::Output(lock.status_message()))
                } else if cached_creds.is_empty() {
                    Ok(CommandResult::Output(
                        "No vault credentials cached.".to_string(),
                    ))
                } else {
                    let mut output = format!(
                        "Vault credential cache status (showing {} entries):\n",
                        cached_creds.len()
                    );
                    let now = chrono::Utc::now();

                    for (key, creds) in cached_creds {
                        let remaining_seconds = (creds.expire_time - now).num_seconds().max(0);
                        let remaining_hours = remaining_seconds / 3600;
                        let remaining_mins = (remaining_seconds % 3600) / 60;

                        // The same decision an ordinary lookup makes
                        let status = match config.vault_cache_status_at(creds, now) {
                            crate::config::VaultCacheStatus::Expired => "EXPIRED",
                            crate::config::VaultCacheStatus::ExpiringSoon => "EXPIRING SOON",
                            crate::config::VaultCacheStatus::Valid => "VALID",
                        };

                        output.push_str(&format!(
                            "  {} ({}) - {}h{}m remaining - {}\n",
                            key, creds.username, remaining_hours, remaining_mins, status
                        ));
                    }
                    Ok(CommandResult::Output(output))
                }
            }

            Command::VaultCacheClear => match config.clear_vault_credentials() {
                Ok(()) => Ok(CommandResult::Output(
                    "All vault credentials cleared from cache.".to_string(),
                )),
                Err(e) => Ok(CommandResult::Error(format!(
                    "Failed to clear vault credentials: {e}"
                ))),
            },

            Command::VaultCacheRefresh { role } => {
                match role {
                    Some(role_key) => {
                        match crate::vault_client::refresh_cached_role(config, role_key.trim())
                            .await
                        {
                            Ok(message) => Ok(CommandResult::Output(message)),
                            Err(e) => Ok(CommandResult::Error(format!(
                                "Failed to refresh Vault credentials: {e}"
                            ))),
                        }
                    }
                    None => {
                        // Reload from file
                        config.reload_vault_credentials();
                        Ok(CommandResult::Output(
                            "Vault credential cache reloaded from file.".to_string(),
                        ))
                    }
                }
            }

            Command::VaultCacheExpired => {
                let cached_creds = config.list_cached_vault_credentials();
                let now = chrono::Utc::now();
                let expired_creds: Vec<_> = cached_creds
                    .into_iter()
                    .filter(|(_, creds)| now >= creds.expire_time)
                    .collect();

                if expired_creds.is_empty() {
                    Ok(CommandResult::Output(
                        "No expired vault credentials found.".to_string(),
                    ))
                } else {
                    let mut output = format!(
                        "Expired vault credentials ({} entries):\n",
                        expired_creds.len()
                    );
                    for (key, creds) in expired_creds {
                        let expired_since = (now - creds.expire_time).num_seconds();
                        let expired_hours = expired_since / 3600;
                        let expired_mins = (expired_since % 3600) / 60;

                        output.push_str(&format!(
                            "  {} ({}) - expired {}h{}m ago\n",
                            key, creds.username, expired_hours, expired_mins
                        ));
                    }
                    Ok(CommandResult::Output(output))
                }
            }

            // Password management commands (secret store; the legacy
            // ~/.dbcrust file is only read, listed and deleted from)
            Command::SavePassword { .. } => {
                use crate::database::DatabaseType;
                use inquire::{Password, Select, Text};

                // Interactive prompts for all parameters
                let mut database_types = vec![
                    "postgresql",
                    "mysql",
                    "mongodb",
                    "elasticsearch",
                    "clickhouse",
                    "redis",
                    "sqlserver",
                    "redshift",
                    "libsql",
                ];
                if crate::drivers::is_compiled(&DatabaseType::Oracle) {
                    database_types.push("oracle");
                }
                let db_type_str = Select::new("Database type:", database_types)
                    .prompt()
                    .map_err(|e| CommandError::InvalidSyntax(format!("Input error: {e}")))?;

                let (db_type, default_port) = match db_type_str {
                    "mysql" => (DatabaseType::MySQL, "3306"),
                    "mongodb" => (DatabaseType::MongoDB, "27017"),
                    "elasticsearch" => (DatabaseType::Elasticsearch, "9200"),
                    "clickhouse" => (DatabaseType::ClickHouse, "8123"),
                    "redis" => (DatabaseType::Redis, "6379"),
                    "sqlserver" => (DatabaseType::SqlServer, "1433"),
                    "redshift" => (DatabaseType::Redshift, "5439"),
                    "libsql" => (DatabaseType::LibSql, "443"),
                    "oracle" => (DatabaseType::Oracle, oracle_default_port(false)),
                    _ => (DatabaseType::PostgreSQL, "5432"),
                };

                let host = Text::new("Host:")
                    .with_default("localhost")
                    .prompt()
                    .map_err(|e| CommandError::InvalidSyntax(format!("Input error: {e}")))?;

                // An Oracle password belongs to one kind of name and one
                // transport: ask for both, the transport decides the port
                let (target_mode, default_port) = if db_type == DatabaseType::Oracle {
                    let ask = |question, choices: [&'static str; 2]| {
                        Select::new(question, choices.to_vec())
                            .prompt()
                            .map_err(|e| CommandError::InvalidSyntax(format!("Input error: {e}")))
                    };
                    let kind = ask("The name is a:", ["service name", "SID"])?;
                    let transport = ask("Transport:", ["TCP (oracle://)", "TLS (oracle+tcps://)"])?;
                    let tls = transport.starts_with("TLS");
                    (
                        crate::config::oracle_secret_mode(tls, kind == "SID"),
                        oracle_default_port(tls),
                    )
                } else {
                    (None, default_port)
                };

                let port_str = Text::new("Port:")
                    .with_default(default_port)
                    .prompt()
                    .map_err(|e| CommandError::InvalidSyntax(format!("Input error: {e}")))?;

                let port: u16 = port_str
                    .parse()
                    .map_err(|_| CommandError::InvalidSyntax("Invalid port number".to_string()))?;

                let database_prompt = match db_type {
                    DatabaseType::Oracle => "Service name or SID:",
                    _ => "Database name:",
                };
                let database = Text::new(database_prompt)
                    .prompt()
                    .map_err(|e| CommandError::InvalidSyntax(format!("Input error: {e}")))?;

                let username = Text::new("Username:")
                    .prompt()
                    .map_err(|e| CommandError::InvalidSyntax(format!("Input error: {e}")))?;

                let password = Password::new("Password:")
                    .without_confirmation()
                    .prompt()
                    .map_err(|e| {
                        CommandError::InvalidSyntax(format!("Password input error: {e}"))
                    })?;

                match crate::config::save_connection_password(
                    &db_type,
                    &host,
                    port,
                    &database,
                    &username,
                    target_mode.as_deref(),
                    &password,
                ) {
                    Ok(()) => Ok(CommandResult::Output(format!(
                        "Password saved for {db_type_str}:{username}@{host}:{port}/{database} (secure store)"
                    ))),
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to save password: {e}"
                    ))),
                }
            }

            Command::ListPasswords => {
                let entries = saved_password_entries();
                if entries.is_empty() {
                    Ok(CommandResult::Output(
                        "No saved passwords found.".to_string(),
                    ))
                } else {
                    let mut output = "Saved passwords:\n".to_string();
                    let mut has_legacy = false;
                    for entry in &entries {
                        output.push_str(&format!("  {}\n", entry.label()));
                        has_legacy |= entry.legacy;
                    }
                    if has_legacy {
                        output.push_str(
                            "\n(legacy) entries are still in ~/.dbcrust — run `dbcrust secrets migrate` to move them into the secure store.\n",
                        );
                    }
                    Ok(CommandResult::Output(output))
                }
            }

            Command::DeletePassword { .. } => {
                use inquire::Select;

                let entries = saved_password_entries();
                if entries.is_empty() {
                    return Ok(CommandResult::Output(
                        "No saved passwords to delete.".to_string(),
                    ));
                }

                let labels: Vec<String> = entries.iter().map(SavedPasswordEntry::label).collect();
                let selection = Select::new("Select password to delete:", labels.clone())
                    .prompt()
                    .map_err(|e| CommandError::InvalidSyntax(format!("Input error: {e}")))?;

                let Some(entry) = labels
                    .iter()
                    .position(|label| *label == selection)
                    .map(|index| &entries[index])
                else {
                    return Ok(CommandResult::Error(
                        "Selected entry not found.".to_string(),
                    ));
                };
                match entry.delete() {
                    Ok(true) => Ok(CommandResult::Output(format!(
                        "Password deleted: {selection}"
                    ))),
                    Ok(false) => Ok(CommandResult::Output(
                        "No matching password found to delete.".to_string(),
                    )),
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to delete password: {e}"
                    ))),
                }
            }

            Command::ShowPoolStats => {
                let db = database.lock().unwrap();
                let connection_status = if db.is_connected().await {
                    "✅ Connected"
                } else {
                    "❌ Disconnected"
                };

                let output = format!(
                    "Connection Status: {connection_status}\n\nNote: Detailed pool statistics are no longer available.\nConnection pooling is now managed by database-specific clients."
                );

                Ok(CommandResult::Output(output))
            }

            Command::ComplexDisplayMode { mode } => {
                match mode {
                    None => {
                        // Show current mode
                        let current_mode = config.complex_display.display_mode.clone();
                        Ok(CommandResult::Output(format!(
                            "Current complex display mode: {current_mode}"
                        )))
                    }
                    Some(mode_str) => {
                        // Set new mode
                        use crate::complex_display::ComplexDisplayMode;
                        match ComplexDisplayMode::from_str(mode_str) {
                            Some(new_mode) => {
                                config.complex_display.display_mode = new_mode.clone();
                                // Update global config
                                crate::complex_display::set_global_complex_config(
                                    config.complex_display.clone(),
                                );

                                // Save config
                                if let Err(e) = config.save_with_documentation() {
                                    return Ok(CommandResult::Error(format!(
                                        "Failed to save config: {e}"
                                    )));
                                }

                                Ok(CommandResult::Output(format!(
                                    "Complex display mode set to: {new_mode}"
                                )))
                            }
                            None => Ok(CommandResult::Error(
                                "Invalid mode. Available modes: full, truncated, summary, viz"
                                    .to_string(),
                            )),
                        }
                    }
                }
            }

            Command::ComplexDisplayJsonToggle => {
                // Toggle JSON pretty printing
                config.complex_display.json_pretty_print =
                    !config.complex_display.json_pretty_print;

                // Update global config
                crate::complex_display::set_global_complex_config(config.complex_display.clone());

                // Save config
                if let Err(e) = config.save_with_documentation() {
                    return Ok(CommandResult::Error(format!("Failed to save config: {e}")));
                }

                let status = if config.complex_display.json_pretty_print {
                    "enabled"
                } else {
                    "disabled"
                };
                Ok(CommandResult::Output(format!(
                    "JSON pretty printing {status}"
                )))
            }

            // MongoDB-specific commands
            Command::ListCollections => {
                let mut db = database.lock().unwrap();
                match db.list_collections().await {
                    Ok(results) => {
                        if results.is_empty() {
                            Ok(nothing_found(&db, "No collections found."))
                        } else {
                            let output = render_listing(&db, &results);
                            Ok(CommandResult::Output(output))
                        }
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to list collections: {e}"
                    ))),
                }
            }

            Command::DescribeCollection { collection_name } => {
                let mut db = database.lock().unwrap();
                match db.describe_collection(collection_name).await {
                    Ok(details) => {
                        let output = crate::format::format_table_details(&details);
                        Ok(CommandResult::Output(output))
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to describe collection '{collection_name}': {e}"
                    ))),
                }
            }

            Command::ListMongoIndexes => {
                let mut db = database.lock().unwrap();
                match db.list_mongo_indexes().await {
                    Ok(results) => {
                        if results.is_empty() {
                            Ok(nothing_found(&db, "No indexes found."))
                        } else {
                            let output = render_listing(&db, &results);
                            Ok(CommandResult::Output(output))
                        }
                    }
                    Err(e) => Ok(CommandResult::Error(format!("Failed to list indexes: {e}"))),
                }
            }

            Command::CreateMongoIndex {
                collection,
                field,
                index_type,
            } => {
                let mut db = database.lock().unwrap();
                if db.is_read_only() {
                    return Ok(CommandResult::ReadOnlyViolation(
                        "read-only mode: index creation is disabled".to_string(),
                    ));
                }
                match db
                    .create_mongo_index(collection, field, index_type.as_deref())
                    .await
                {
                    Ok(name) => Ok(CommandResult::Output(format!(
                        "Index '{name}' created on collection '{collection}' field '{field}'"
                    ))),
                    Err(e) => Ok(CommandResult::Error(format!("Failed to create index: {e}"))),
                }
            }

            Command::DropMongoIndex {
                collection,
                index_name,
            } => {
                let mut db = database.lock().unwrap();
                if db.is_read_only() {
                    return Ok(CommandResult::ReadOnlyViolation(
                        "read-only mode: index removal is disabled".to_string(),
                    ));
                }
                match db.drop_mongo_index(collection, index_name).await {
                    Ok(_) => Ok(CommandResult::Output(format!(
                        "Index '{index_name}' dropped successfully from collection '{collection}'"
                    ))),
                    Err(e) => Ok(CommandResult::Error(format!("Failed to drop index: {e}"))),
                }
            }

            Command::MongoStats => {
                let mut db = database.lock().unwrap();
                match db.mongo_stats().await {
                    Ok(results) => {
                        let output = render_listing(&db, &results);
                        Ok(CommandResult::Output(output))
                    }
                    Err(e) => Ok(CommandResult::Error(format!(
                        "Failed to get MongoDB stats: {e}"
                    ))),
                }
            }

            Command::MongoFind {
                collection,
                filter,
                projection,
                limit,
            } => {
                let mut db = database.lock().unwrap();
                match db
                    .mongo_find(collection, filter.as_deref(), projection.as_deref(), *limit)
                    .await
                {
                    Ok(results) => {
                        let output = render_listing_info(&db, &results);
                        Ok(CommandResult::Output(output))
                    }
                    Err(e) => Ok(CommandResult::failed(
                        format!("Failed to execute find: {e}"),
                        &*e,
                    )),
                }
            }

            Command::MongoAggregate {
                collection,
                pipeline,
            } => {
                let mut db = database.lock().unwrap();
                match db.mongo_aggregate(collection, pipeline).await {
                    Ok(results) => {
                        let output = render_listing_info(&db, &results);
                        Ok(CommandResult::Output(output))
                    }
                    Err(e) => Ok(CommandResult::failed(
                        format!("Failed to execute aggregation: {e}"),
                        &*e,
                    )),
                }
            }
            Command::MongoTextSearch {
                collection,
                search_term,
            } => {
                let mut db = database.lock().unwrap();
                match db.mongo_text_search(collection, search_term).await {
                    Ok(results) => {
                        let output = render_listing_info(&db, &results);
                        Ok(CommandResult::Output(output))
                    }
                    Err(e) => Ok(CommandResult::failed(
                        format!("Failed to execute text search: {e}"),
                        &*e,
                    )),
                }
            }

            // History management commands
            Command::ClearSessionHistory { session_hash } => {
                let history_manager =
                    match crate::history_manager::SessionHistoryManager::new(config) {
                        Ok(manager) => manager,
                        Err(e) => {
                            return Ok(CommandResult::Error(format!(
                                "Failed to create history manager: {e}"
                            )));
                        }
                    };

                match session_hash {
                    Some(hash) => {
                        // Clear specific session history
                        let histories = match history_manager.list_session_histories() {
                            Ok(h) => h,
                            Err(e) => {
                                return Ok(CommandResult::Error(format!(
                                    "Failed to list histories: {e}"
                                )));
                            }
                        };

                        if let Some(history) = histories.iter().find(|h| h.session_hash == *hash) {
                            match std::fs::remove_file(&history.path) {
                                Ok(_) => Ok(CommandResult::Output(format!(
                                    "Cleared history for session hash: {hash}"
                                ))),
                                Err(e) => Ok(CommandResult::Error(format!(
                                    "Failed to clear history: {e}"
                                ))),
                            }
                        } else {
                            Ok(CommandResult::Error(format!(
                                "No history found for session hash: {hash}"
                            )))
                        }
                    }
                    None => {
                        // Clear current session history
                        let db_guard = database.lock().unwrap();
                        if let Some(session_id) =
                            crate::history_manager::SessionId::from_database(&db_guard)
                        {
                            let history_filename = session_id.history_filename();
                            let config_dir = match crate::config::Config::get_config_dir() {
                                Ok(dir) => dir,
                                Err(e) => {
                                    return Ok(CommandResult::Error(format!(
                                        "Failed to get config directory: {e}"
                                    )));
                                }
                            };
                            let history_path = config_dir.join(&history_filename);

                            if history_path.exists() {
                                match std::fs::remove_file(&history_path) {
                                    Ok(_) => Ok(CommandResult::Output(format!(
                                        "Cleared history for current session: {}",
                                        session_id.display_name
                                    ))),
                                    Err(e) => Ok(CommandResult::Error(format!(
                                        "Failed to clear current session history: {e}"
                                    ))),
                                }
                            } else {
                                Ok(CommandResult::Output(
                                    "No history found for current session.".to_string(),
                                ))
                            }
                        } else {
                            Ok(CommandResult::Error(
                                "No session information available for current connection."
                                    .to_string(),
                            ))
                        }
                    }
                }
            }

            // AI assistant commands (only with the `ai` feature; a build without
            // it answers every one of them with the "not compiled in" error)
            #[cfg(not(feature = "ai"))]
            Command::AiStatus
            | Command::AiSetup
            | Command::AiSelectProvider { .. }
            | Command::AiSelectModel { .. }
            | Command::AiToggle { .. }
            | Command::AiClearHistory
            | Command::AiLogin
            | Command::AiLogout
            | Command::AiGenerateSql { .. } => Ok(CommandResult::Error(
                crate::features::FeatureNotCompiled::Ai.to_string(),
            )),

            #[cfg(feature = "ai")]
            Command::AiStatus => {
                let mut output = String::new();
                let route = crate::ai::route::resolve(&config.ai);
                output.push_str("AI Assistant Status:\n");
                output.push_str(&format!("  Enabled: {}\n", config.ai.enabled));
                output.push_str(&format!("  Model: {}\n", config.ai.model));
                output.push_str(&format!(
                    "  Provider: {} ({}{})\n",
                    route.adapter.as_str(),
                    route.source.describe(),
                    if route.source == crate::ai::route::RouteSource::Inferred {
                        "; set with \\ai provider"
                    } else {
                        ""
                    }
                ));
                if let Some(warning) = route.routing_warning() {
                    output.push_str(&format!("  Warning: {warning}\n"));
                }
                output.push_str(&format!("  Auth method: {}\n", config.ai.auth_method));
                // The resolved route's endpoint (the Codex backend under a
                // subscription), as scheme, host and port: the configured
                // string may hold credentials.
                if let Some(shown) = route.shown_endpoint() {
                    if route.genai_endpoint().is_err() {
                        output.push_str(&format!(
                            "  Endpoint: {shown} (invalid: requests are refused; set an http:// or https:// URL)\n"
                        ));
                    } else if route.endpoint_is_ignored() {
                        output.push_str(&format!(
                            "  Endpoint: {shown} (ignored: {} requests for this model use the provider's own endpoint)\n",
                            route.adapter.as_str()
                        ));
                    } else if route.source == crate::ai::route::RouteSource::Subscription {
                        output.push_str(&format!("  Endpoint: {shown} (Codex backend)\n"));
                    } else {
                        output.push_str(&format!("  Endpoint: {shown}\n"));
                    }
                }
                output.push_str(&format!("  Execution mode: {}\n", config.ai.execution_mode));
                output.push_str(&format!("  Streaming: {}\n", config.ai.streaming));
                output.push_str(&format!("  History length: {}\n", config.ai.history_length));

                // Check credential status for the active auth method
                if config.ai.auth_method == crate::ai::config::AiAuthMethod::ChatgptSubscription {
                    match crate::ai::chatgpt_auth::load_tokens() {
                        Some(tokens) => {
                            output.push_str(&format!(
                                "  ChatGPT: signed in (account {})\n",
                                tokens.account_id
                            ));
                        }
                        None => match crate::ai::chatgpt_auth::load_codex_tokens() {
                            Ok(tokens) => output.push_str(&format!(
                                "  ChatGPT: signed in via Codex auth file (account {})\n",
                                tokens.account_id
                            )),
                            Err(_) => output.push_str(
                                "  ChatGPT: NOT signed in (run \\ai login or mount ~/.codex/auth.json)\n",
                            ),
                        },
                    }
                } else {
                    let lookup = crate::ai::key_storage::find_key(&route);
                    output.push_str(&format!(
                        "  {}\n",
                        crate::ai::key_storage::key_status_line(&route, &lookup)
                    ));
                }

                output.push_str(
                    "\nUsage: Type ?? followed by a natural language query to generate SQL",
                );
                Ok(CommandResult::Output(output))
            }

            #[cfg(feature = "ai")]
            Command::AiSetup => {
                // This is handled interactively in cli_core.rs
                // Return a marker that cli_core should handle
                Ok(CommandResult::Output("__AI_SETUP__".to_string()))
            }

            #[cfg(feature = "ai")]
            Command::AiSelectProvider { provider } => {
                // This is handled interactively in cli_core.rs
                match provider {
                    Some(p) => Ok(CommandResult::Output(format!("__AI_PROVIDER__{p}"))),
                    None => Ok(CommandResult::Output("__AI_PROVIDER__".to_string())),
                }
            }

            #[cfg(feature = "ai")]
            Command::AiSelectModel { model } => match model {
                Some(m) => Ok(CommandResult::Output(format!("__AI_MODEL__{m}"))),
                None => Ok(CommandResult::Output("__AI_MODEL__".to_string())),
            },

            #[cfg(feature = "ai")]
            Command::AiToggle { state } => match state {
                Some(true) => {
                    config.ai.enabled = true;
                    config.save_with_documentation().ok();
                    Ok(CommandResult::Output("AI assistant enabled.".to_string()))
                }
                Some(false) => {
                    config.ai.enabled = false;
                    config.save_with_documentation().ok();
                    Ok(CommandResult::Output("AI assistant disabled.".to_string()))
                }
                None => {
                    config.ai.enabled = !config.ai.enabled;
                    config.save_with_documentation().ok();
                    let status = if config.ai.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    };
                    Ok(CommandResult::Output(format!("AI assistant {status}.")))
                }
            },

            #[cfg(feature = "ai")]
            Command::AiClearHistory => {
                // Handled in cli_core.rs where conversation state lives
                Ok(CommandResult::Output("__AI_CLEAR_HISTORY__".to_string()))
            }

            #[cfg(feature = "ai")]
            Command::AiLogin => {
                // Browser + local callback server — handled in cli_core.rs
                Ok(CommandResult::Output("__AI_LOGIN__".to_string()))
            }

            #[cfg(feature = "ai")]
            Command::AiLogout => {
                crate::ai::chatgpt_auth::delete_tokens();
                if config.ai.auth_method == crate::ai::config::AiAuthMethod::ChatgptSubscription {
                    config.ai.auth_method = crate::ai::config::AiAuthMethod::ApiKey;
                    config.save_with_documentation().ok();
                }
                Ok(CommandResult::Output(
                    "Signed out of ChatGPT; auth method is back to api_key.".to_string(),
                ))
            }

            #[cfg(feature = "ai")]
            Command::AiGenerateSql { .. } => {
                // Handled via ?? prefix in cli_core.rs REPL loop
                Ok(CommandResult::Continue)
            }
        }
    }

    fn description(&self) -> &'static str {
        match self {
            Command::Quit => "Quit the application",
            Command::Help => "Show help information",
            Command::ListDatabases => "List all databases",
            Command::ListTables => "List tables in current database",
            Command::DescribeTable { .. } => "Describe table structure",
            Command::DumpDdl { .. } => "Dump compact schema DDL (all tables by default)",
            Command::ConnectDatabase { .. } => "Connect to a different database",
            Command::ToggleExpandedDisplay => "Toggle expanded/vertical display mode",
            Command::ToggleExplainMode => "Toggle automatic EXPLAIN for queries",
            Command::ToggleExplainTuiMode => "Toggle TUI explain visualizer mode",
            Command::ShowConfig => "Show current configuration",
            Command::ConfigMenu => "Interactive configuration menu",
            Command::ConfigGet { .. } => "Print configuration value(s)",
            Command::ConfigSet { .. } => "Set a configuration value",
            Command::ConfigEdit => "Open config.toml in $EDITOR and reload",
            Command::ListSessions => "List saved sessions",
            Command::SaveSession { .. } => "Save current connection as a session",
            Command::DeleteSession { .. } => "Delete a saved session",
            Command::ConnectSession { .. } => "Connect to a saved session",
            Command::ListRecentConnections => "List recent connections",
            Command::ClearRecentConnections => "Clear recent connection history",
            Command::ClearSessionHistory { .. } => "Clear session command history",
            Command::ListNamedQueries => "List named queries",
            Command::SaveNamedQuery { .. } => "Save a named query",
            Command::DeleteNamedQuery { .. } => "Delete a named query",
            Command::ExecuteNamedQuery { .. } => "Execute a named query",
            Command::WriteScript { .. } => {
                "Write the edited or loaded script (\\ed, \\i) to a file"
            }
            Command::LoadScript { .. } => "Load script from file",
            Command::EditMultiline => "Enter multiline edit mode",
            Command::ListUsers => "List database users",
            Command::ListIndexes => "List database indexes",
            Command::ListPragmas => "List database pragmas (SQLite)",
            Command::ShowPgpass => "Show PostgreSQL .pgpass file info",
            Command::ShowMyconf => "Show MySQL .my.cnf file info",
            Command::ListDockerContainers => "List available database containers",
            Command::CopyExplainPlan => "Copy EXPLAIN plan to clipboard",
            Command::ExplainRaw { .. } => "Execute EXPLAIN query (raw output)",
            Command::ExplainFormatted { .. } => {
                "Execute EXPLAIN query (same as explain mode, supports \\ecopy)"
            }
            Command::ExplainExport { .. } => "Execute EXPLAIN query and export to file",
            Command::SetMultilineIndicator { .. } => "Set custom multiline prompt indicator",
            Command::TogglePager => "Toggle pager for long output",
            Command::ToggleBanner => "Toggle startup banner display",
            Command::ToggleServerInfo => "Toggle server info display on connection",
            Command::ToggleAutocomplete => "Toggle autocomplete functionality",
            Command::ToggleColumnSelection => "Toggle forced column selection mode (on/off)",
            Command::SetColumnSelectionThreshold { .. } => "Set column selection threshold",
            Command::ClearColumnViews => "Clear saved column views",
            Command::ResetView => "Reset all view settings to defaults",
            // Vector display commands
            Command::SetVectorDisplayMode { .. } => {
                "Set vector display mode (full, truncated, summary, viz)"
            }
            Command::ShowVectorDisplayConfig => "Show current vector display configuration",
            Command::ToggleVectorStatistics => "Toggle vector statistics display",
            Command::ShowPoolStats => "Show connection pool statistics",
            // Complex display commands
            Command::ComplexDisplayMode { .. } => "Set complex data display mode",
            Command::ComplexDisplayJsonToggle => "Toggle JSON pretty printing",
            // Vault credential cache commands
            Command::VaultCacheStatus => "Show vault credential cache status",
            Command::VaultCacheClear => "Clear all cached vault credentials",
            Command::VaultCacheRefresh { .. } => "Refresh vault credential cache",
            Command::VaultCacheExpired => "Show expired vault credentials",
            // Password management commands
            Command::SavePassword { .. } => "Save password to the secure store (interactive)",
            Command::ListPasswords => "List stored passwords (without showing passwords)",
            Command::DeletePassword { .. } => "Delete stored password (interactive)",
            // MongoDB-specific commands
            Command::ListCollections => "List collections in current database",
            Command::DescribeCollection { .. } => "Describe collection structure",
            Command::ListMongoIndexes => "List MongoDB indexes",
            Command::CreateMongoIndex { .. } => "Create MongoDB index",
            Command::DropMongoIndex { .. } => "Drop MongoDB index",
            Command::MongoStats => "Show MongoDB database statistics",
            Command::MongoFind { .. } => "Execute MongoDB find query",
            Command::MongoAggregate { .. } => "Execute MongoDB aggregation pipeline",
            Command::MongoTextSearch { .. } => "Execute MongoDB text search",
            // Schema viewer
            Command::SchemaViewer => "Interactive schema viewer (TUI)",
            // AI assistant commands
            Command::AiStatus => "Show AI assistant configuration and status",
            Command::AiSetup => "Interactive AI assistant setup wizard",
            Command::AiSelectProvider { .. } => "Select AI provider",
            Command::AiSelectModel { .. } => "Select AI model",
            Command::AiToggle { .. } => "Enable/disable AI assistant",
            Command::AiClearHistory => "Clear AI conversation history",
            Command::AiLogin => {
                "Sign in with ChatGPT (use your subscription instead of an API key)"
            }
            Command::AiLogout => "Sign out of ChatGPT and return to API-key auth",
            Command::AiGenerateSql { .. } => "Generate SQL from natural language",
        }
    }

    fn usage(&self) -> &'static str {
        match self {
            Command::Quit => "\\q",
            Command::Help => "\\h",
            Command::ListDatabases => "\\l",
            Command::ListTables => "\\dt",
            Command::DescribeTable { .. } => "\\d [table_name]",
            Command::DumpDdl { .. } => "\\ddl [table ...]",
            Command::ConnectDatabase { .. } => "\\c <database_name>",
            Command::ToggleExpandedDisplay => "\\x",
            Command::ToggleExplainMode => "\\e",
            Command::ToggleExplainTuiMode => "\\ev",
            Command::ShowConfig => "\\config show",
            Command::ConfigMenu => "\\config",
            Command::ConfigGet { .. } => "\\config get [key]",
            Command::ConfigSet { .. } => "\\config set <key> <value>",
            Command::ConfigEdit => "\\config edit",
            Command::WriteScript { .. } => "\\w <filename>",
            Command::LoadScript { .. } => "\\i <filename>",
            Command::EditMultiline => "\\ed",
            Command::SaveNamedQuery { .. } => {
                "\\ns [-g|--global|--postgres|--mysql|--sqlite] <name> <query> [--scope]"
            }
            Command::DeleteNamedQuery { .. } => "\\nd <name>",
            Command::ExecuteNamedQuery { .. } => "\\n <name> [args...]",
            Command::ListNamedQueries => "\\n",
            Command::ListSessions => "\\s",
            Command::SaveSession { .. } => "\\ss <name> [--password-command <command>]",
            Command::DeleteSession { .. } => "\\sd <name>",
            Command::ConnectSession { .. } => "\\s <name>",
            Command::ListRecentConnections => "\\r",
            Command::ClearRecentConnections => "\\rc",
            Command::ClearSessionHistory { .. } => "\\hc [session_hash]",
            Command::ListUsers => "\\du",
            Command::ListIndexes => "\\di",
            Command::ListPragmas => "\\dp",
            Command::ShowPgpass => "\\pgpass",
            Command::ShowMyconf => "\\myconf",
            Command::ListDockerContainers => "\\docker",
            Command::CopyExplainPlan => "\\ecopy",
            Command::ExplainRaw { .. } => "\\er <query>",
            Command::ExplainFormatted { .. } => "\\ef <query>",
            Command::ExplainExport { .. } => "\\ex <query> <filename>",
            Command::SetMultilineIndicator { .. } => "\\setmulti <indicator>",
            Command::TogglePager => "\\pager",
            Command::ToggleBanner => "\\banner",
            Command::ToggleServerInfo => "\\serverinfo",
            Command::ToggleAutocomplete => "\\a",
            Command::ToggleColumnSelection => "\\cs",
            Command::SetColumnSelectionThreshold { .. } => "\\csthreshold <number>",
            Command::ClearColumnViews => "\\clrcs",
            Command::ResetView => "\\resetview",
            // Vector display commands
            Command::SetVectorDisplayMode { .. } => "\\vd <mode>",
            Command::ShowVectorDisplayConfig => "\\vdc",
            Command::ToggleVectorStatistics => "\\vs",
            Command::ShowPoolStats => "\\ps",
            // Complex display commands
            Command::ComplexDisplayMode { .. } => "\\cd [mode]",
            Command::ComplexDisplayJsonToggle => "\\cdj",
            // Vault credential cache commands
            Command::VaultCacheStatus => "\\vc",
            Command::VaultCacheClear => "\\vcc",
            Command::VaultCacheRefresh { .. } => "\\vcr [role]",
            Command::VaultCacheExpired => "\\vce",
            // Password management commands
            Command::SavePassword { .. } => "\\savepass",
            Command::ListPasswords => "\\listpass",
            Command::DeletePassword { .. } => "\\deletepass",
            // MongoDB-specific commands
            Command::ListCollections => "\\collections",
            Command::DescribeCollection { .. } => "\\dc <collection_name>",
            Command::ListMongoIndexes => "\\dmi",
            Command::CreateMongoIndex { .. } => "\\cmi <collection> <field> [type]",
            Command::DropMongoIndex { .. } => "\\ddmi <collection> <index_name>",
            Command::MongoStats => "\\mstats",
            Command::MongoFind { .. } => "\\find <collection> [filter] [projection] [limit]",
            Command::MongoAggregate { .. } => "\\aggregate <collection> <pipeline>",
            Command::MongoTextSearch { .. } => "\\search <collection> <search_term>",
            // Schema viewer
            Command::SchemaViewer => "\\sv",
            // AI assistant commands
            Command::AiStatus => "\\ai [status]",
            Command::AiSetup => "\\ai setup",
            Command::AiSelectProvider { .. } => "\\ai provider [name]",
            Command::AiSelectModel { .. } => "\\ai model [name]",
            Command::AiToggle { .. } => "\\ai toggle|on|off",
            Command::AiClearHistory => "\\ai clear",
            Command::AiLogin => "\\ai login",
            Command::AiLogout => "\\ai logout",
            Command::AiGenerateSql { .. } => "?? <natural language query>",
        }
    }

    fn category(&self) -> CommandCategory {
        match self {
            Command::Quit | Command::Help => CommandCategory::Core,
            Command::ListDatabases
            | Command::ListTables
            | Command::DescribeTable { .. }
            | Command::DumpDdl { .. }
            | Command::ConnectDatabase { .. } => CommandCategory::DatabaseNavigation,
            Command::ToggleExpandedDisplay
            | Command::ToggleExplainMode
            | Command::ToggleExplainTuiMode
            | Command::ShowConfig
            | Command::ConfigMenu
            | Command::ConfigGet { .. }
            | Command::ConfigSet { .. }
            | Command::ConfigEdit => CommandCategory::DisplayOptions,
            Command::WriteScript { .. }
            | Command::LoadScript { .. }
            | Command::EditMultiline
            | Command::CopyExplainPlan => CommandCategory::ScriptHandling,
            Command::ListNamedQueries
            | Command::SaveNamedQuery { .. }
            | Command::DeleteNamedQuery { .. }
            | Command::ExecuteNamedQuery { .. } => CommandCategory::NamedQueries,
            Command::ListSessions
            | Command::SaveSession { .. }
            | Command::DeleteSession { .. }
            | Command::ConnectSession { .. } => CommandCategory::SessionManagement,
            Command::ListRecentConnections | Command::ClearRecentConnections => {
                CommandCategory::ConnectionHistory
            }
            Command::ClearSessionHistory { .. } => CommandCategory::HistoryManagement,
            Command::ListUsers
            | Command::ListIndexes
            | Command::ListPragmas
            | Command::ShowPgpass
            | Command::ShowMyconf
            | Command::ListDockerContainers => CommandCategory::DatabaseSpecific,
            Command::ExplainRaw { .. }
            | Command::ExplainFormatted { .. }
            | Command::ExplainExport { .. }
            | Command::ShowPoolStats => CommandCategory::Advanced,
            // Complex display commands
            Command::ComplexDisplayMode { .. } | Command::ComplexDisplayJsonToggle => {
                CommandCategory::DisplayOptions
            }
            Command::SetMultilineIndicator { .. }
            | Command::TogglePager
            | Command::ToggleBanner
            | Command::ToggleServerInfo
            | Command::ToggleAutocomplete
            | Command::ToggleColumnSelection
            | Command::SetColumnSelectionThreshold { .. }
            | Command::ClearColumnViews
            | Command::ResetView => CommandCategory::DisplayOptions,
            // Vector display commands
            Command::SetVectorDisplayMode { .. }
            | Command::ShowVectorDisplayConfig
            | Command::ToggleVectorStatistics => CommandCategory::DisplayOptions,
            Command::VaultCacheStatus
            | Command::VaultCacheClear
            | Command::VaultCacheRefresh { .. }
            | Command::VaultCacheExpired => CommandCategory::VaultManagement,
            // Password management commands
            Command::SavePassword { .. }
            | Command::ListPasswords
            | Command::DeletePassword { .. } => CommandCategory::PasswordManagement,
            // MongoDB-specific commands
            Command::ListCollections => CommandCategory::DatabaseNavigation,
            Command::DescribeCollection { .. } => CommandCategory::DatabaseNavigation,
            Command::ListMongoIndexes => CommandCategory::DatabaseSpecific,
            Command::CreateMongoIndex { .. } => CommandCategory::DatabaseSpecific,
            Command::DropMongoIndex { .. } => CommandCategory::DatabaseSpecific,
            Command::MongoStats => CommandCategory::DatabaseSpecific,
            Command::MongoFind { .. } => CommandCategory::DatabaseSpecific,
            Command::MongoAggregate { .. } => CommandCategory::DatabaseSpecific,
            Command::MongoTextSearch { .. } => CommandCategory::DatabaseSpecific,
            // Schema viewer
            Command::SchemaViewer => CommandCategory::DatabaseNavigation,
            // AI assistant commands
            Command::AiStatus
            | Command::AiSetup
            | Command::AiSelectProvider { .. }
            | Command::AiSelectModel { .. }
            | Command::AiToggle { .. }
            | Command::AiClearHistory
            | Command::AiLogin
            | Command::AiLogout
            | Command::AiGenerateSql { .. } => CommandCategory::AiAssistant,
        }
    }
}

fn generate_help_text() -> String {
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

/// One saved password as listed by `\listpass` / `\deletepass`: a secure
/// store record, or a legacy `~/.dbcrust` entry.
struct SavedPasswordEntry {
    /// Store record id (non-legacy) or the `.dbcrust` coordinates.
    kind: SavedPasswordKind,
    description: String,
    legacy: bool,
}

enum SavedPasswordKind {
    Store {
        id: String,
    },
    Legacy {
        db_type: crate::dbcrust_pass::DatabaseType,
        host: String,
        port: u16,
        database: String,
        username: String,
    },
}

impl SavedPasswordEntry {
    fn label(&self) -> String {
        if self.legacy {
            format!("{} (legacy)", self.description)
        } else {
            self.description.clone()
        }
    }

    fn delete(&self) -> Result<bool, String> {
        match &self.kind {
            SavedPasswordKind::Store { id } => crate::secrets::default_store()
                .delete(id)
                .map_err(|e| e.to_string()),
            SavedPasswordKind::Legacy {
                db_type,
                host,
                port,
                database,
                username,
            } => crate::dbcrust_pass::delete_password(
                db_type.clone(),
                host,
                *port,
                database,
                username,
            )
            .map_err(|e| e.to_string()),
        }
    }
}

fn saved_password_entries() -> Vec<SavedPasswordEntry> {
    use crate::secrets::RecordKind;
    let mut entries = Vec::new();
    for record in crate::secrets::default_store().indexed().records {
        if record.kind != RecordKind::Connection {
            continue;
        }
        entries.push(SavedPasswordEntry {
            description: format!(
                "{}:{}@{}:{}/{}",
                record.engine.as_deref().unwrap_or("?"),
                record.user.as_deref().unwrap_or(""),
                record.host.as_deref().unwrap_or(""),
                record
                    .port
                    .map_or_else(|| "-".to_string(), |p| p.to_string()),
                record.database.as_deref().unwrap_or("")
            ),
            kind: SavedPasswordKind::Store { id: record.id },
            legacy: false,
        });
    }
    if let Ok(legacy) = crate::dbcrust_pass::list_entries() {
        for (db_type, host, port_str, database, username) in legacy {
            // A `*` port is a wildcard entry: deletion matches it with any port
            let port = if port_str == "*" {
                0
            } else if let Ok(port) = port_str.parse::<u16>() {
                port
            } else {
                continue;
            };
            entries.push(SavedPasswordEntry {
                description: format!(
                    "{}:{}@{}:{}/{}",
                    db_type.as_str(),
                    username,
                    host,
                    port_str,
                    database
                ),
                kind: SavedPasswordKind::Legacy {
                    db_type,
                    host,
                    port,
                    database,
                    username,
                },
                legacy: true,
            });
        }
    }
    entries
}

/// The port `\savepass` offers for an Oracle listener: the one a URL without a
/// port means, so the saved password is found by it.
fn oracle_default_port(tls: bool) -> &'static str {
    if tls { "2484" } else { "1521" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_parsing() {
        // Test core commands
        assert_eq!(CommandParser::parse("\\q").unwrap(), Command::Quit);
        assert_eq!(CommandParser::parse("\\h").unwrap(), Command::Help);

        // Test database navigation
        assert_eq!(CommandParser::parse("\\l").unwrap(), Command::ListDatabases);
        assert_eq!(CommandParser::parse("\\dt").unwrap(), Command::ListTables);
        assert_eq!(
            CommandParser::parse("\\ddl").unwrap(),
            Command::DumpDdl { tables: vec![] }
        );
        assert_eq!(
            CommandParser::parse("\\ddl users orders").unwrap(),
            Command::DumpDdl {
                tables: vec!["users".to_string(), "orders".to_string()]
            }
        );
        assert_eq!(
            CommandParser::parse("\\d").unwrap(),
            Command::DescribeTable { table_name: None }
        );
        assert_eq!(
            CommandParser::parse("\\d users").unwrap(),
            Command::DescribeTable {
                table_name: Some("users".to_string())
            }
        );

        // Test commands with arguments
        assert_eq!(
            CommandParser::parse("\\c testdb").unwrap(),
            Command::ConnectDatabase {
                database_name: "testdb".to_string()
            }
        );
        assert_eq!(
            CommandParser::parse("\\w script.sql").unwrap(),
            Command::WriteScript {
                filename: "script.sql".to_string()
            }
        );

        // Test named queries
        assert_eq!(
            CommandParser::parse("\\ns test SELECT 1").unwrap(),
            Command::SaveNamedQuery {
                name: "test".to_string(),
                query: "SELECT 1".to_string(),
                global: false,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );
    }

    #[test]
    fn test_individual_command_categories() {
        assert_eq!(Command::Quit.category(), CommandCategory::Core);
        assert_eq!(
            Command::ListDatabases.category(),
            CommandCategory::DatabaseNavigation
        );
        assert_eq!(
            Command::ToggleExpandedDisplay.category(),
            CommandCategory::DisplayOptions
        );
    }

    #[test]
    fn test_get_command_names() {
        let names = CommandParser::get_command_names();
        assert!(names.contains(&"\\q"));
        assert!(names.contains(&"\\h"));
        assert!(names.contains(&"\\l"));
        assert!(names.contains(&"\\dt"));
        // Test our new complex display commands
        assert!(
            names.contains(&"\\cd"),
            "\\cd command should be in autocomplete"
        );
        assert!(
            names.contains(&"\\cdj"),
            "\\cdj command should be in autocomplete"
        );
        assert!(names.len() > 20); // Should have all our commands
    }

    /// The MongoDB commands are registered like every other command, so help
    /// and completion list them and say they are MongoDB's.
    #[rstest::rstest]
    #[case("\\collections")]
    #[case("\\dc")]
    #[case("\\dmi")]
    #[case("\\cmi")]
    #[case("\\ddmi")]
    #[case("\\mstats")]
    #[case("\\find")]
    #[case("\\aggregate")]
    #[case("\\search")]
    fn test_mongodb_commands_are_registered_shortcuts(#[case] name: &str) {
        assert!(CommandParser::get_command_names().contains(&name));
        let help = generate_help_text();
        let line = help
            .lines()
            .find(|l| l.trim_start().starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{name} missing from help:\n{help}"));
        assert!(line.contains("(MongoDB)"), "{line}");
        // the parser knows the word (a missing argument is not "unknown")
        assert!(
            !matches!(
                CommandParser::parse(name),
                Err(CommandError::UnknownCommand(_))
            ),
            "{name} is unknown to the parser"
        );
        assert!(
            crate::cli_core::CliCore::get_command_completions(&name[..3])
                .contains(&name.to_string())
        );
    }

    #[test]
    fn test_command_categories() {
        let categories = CommandParser::get_commands_by_category();
        assert!(categories.len() >= 6); // We have 6+ categories

        // Verify each category has commands
        for (category, commands) in categories {
            assert!(
                !commands.is_empty(),
                "Category {category:?} should have commands"
            );
        }
    }

    #[test]
    fn test_command_descriptions_and_usage() {
        let test_commands = vec![
            Command::Quit,
            Command::Help,
            Command::ListDatabases,
            Command::ListTables,
            Command::DescribeTable {
                table_name: Some("test".to_string()),
            },
            Command::SaveSession {
                name: "test".to_string(),
                password_command: None,
            },
            Command::ListNamedQueries,
        ];

        for command in test_commands {
            // Verify descriptions and usage are not default
            assert_ne!(command.description(), "Command description not available");
            assert_ne!(command.usage(), "Usage not available");

            // Verify they have content
            assert!(!command.description().is_empty());
            assert!(!command.usage().is_empty());
        }
    }

    #[test]
    fn test_session_commands_parsing() {
        // Test session listing
        assert_eq!(CommandParser::parse("\\s").unwrap(), Command::ListSessions);

        // Test session connection
        assert_eq!(
            CommandParser::parse("\\s production").unwrap(),
            Command::ConnectSession {
                name: "production".to_string()
            }
        );

        // Test session saving
        assert_eq!(
            CommandParser::parse("\\ss staging").unwrap(),
            Command::SaveSession {
                name: "staging".to_string(),
                password_command: None
            }
        );

        assert_eq!(
            CommandParser::parse("\\ss staging --password-command vault kv get secret/db").unwrap(),
            Command::SaveSession {
                name: "staging".to_string(),
                password_command: Some("vault kv get secret/db".to_string())
            }
        );

        // Test session deletion
        assert_eq!(
            CommandParser::parse("\\sd old_session").unwrap(),
            Command::DeleteSession {
                name: "old_session".to_string()
            }
        );
    }

    #[test]
    fn test_named_query_commands() {
        // Test named query listing
        assert_eq!(
            CommandParser::parse("\\n").unwrap(),
            Command::ListNamedQueries
        );

        // Test named query execution
        assert_eq!(
            CommandParser::parse("\\n get_users").unwrap(),
            Command::ExecuteNamedQuery {
                name: "get_users".to_string(),
                args: vec![]
            }
        );

        // Quoted arguments stay whole
        assert_eq!(
            CommandParser::parse("\\n show \"two words\" 3").unwrap(),
            Command::ExecuteNamedQuery {
                name: "show".to_string(),
                args: vec!["\"two words\"".to_string(), "3".to_string()]
            }
        );

        // Test named query execution with args
        assert_eq!(
            CommandParser::parse("\\n get_user_by_id 123").unwrap(),
            Command::ExecuteNamedQuery {
                name: "get_user_by_id".to_string(),
                args: vec!["123".to_string()]
            }
        );

        // Test named query saving
        assert_eq!(
            CommandParser::parse("\\ns get_all SELECT * FROM users").unwrap(),
            Command::SaveNamedQuery {
                name: "get_all".to_string(),
                query: "SELECT * FROM users".to_string(),
                global: false,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );

        // Test named query deletion
        assert_eq!(
            CommandParser::parse("\\nd old_query").unwrap(),
            Command::DeleteNamedQuery {
                name: "old_query".to_string()
            }
        );

        // Test named query saving with global scope
        assert_eq!(
            CommandParser::parse("\\ns -g global_query SELECT 1").unwrap(),
            Command::SaveNamedQuery {
                name: "global_query".to_string(),
                query: "SELECT 1".to_string(),
                global: true,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );

        // Test named query saving with database type scope
        assert_eq!(
            CommandParser::parse("\\ns --postgres pg_query SELECT version()").unwrap(),
            Command::SaveNamedQuery {
                name: "pg_query".to_string(),
                query: "SELECT version()".to_string(),
                global: false,
                postgres: true,
                mysql: false,
                sqlite: false,
            }
        );
    }

    #[test]
    fn test_named_query_trailing_scope_flags() {
        // Trailing --global after query
        assert_eq!(
            CommandParser::parse("\\ns myquery SELECT 1 --global").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT 1".to_string(),
                global: true,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );

        // Trailing --postgres after query
        assert_eq!(
            CommandParser::parse("\\ns myquery SELECT * FROM users --postgres").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT * FROM users".to_string(),
                global: false,
                postgres: true,
                mysql: false,
                sqlite: false,
            }
        );

        // Trailing --mysql after query
        assert_eq!(
            CommandParser::parse("\\ns myquery SELECT 1 --mysql").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT 1".to_string(),
                global: false,
                postgres: false,
                mysql: true,
                sqlite: false,
            }
        );

        // Trailing --sqlite after query
        assert_eq!(
            CommandParser::parse("\\ns myquery SELECT name FROM sqlite_master --sqlite").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT name FROM sqlite_master".to_string(),
                global: false,
                postgres: false,
                mysql: false,
                sqlite: true,
            }
        );

        // Trailing -g (short form) after query
        assert_eq!(
            CommandParser::parse("\\ns myquery SELECT 1 -g").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT 1".to_string(),
                global: true,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );

        // Long query with trailing flag (matches documented usage)
        assert_eq!(
            CommandParser::parse(
                "\\ns today_records SELECT * FROM $1 WHERE DATE(created_at) = CURRENT_DATE --global"
            )
            .unwrap(),
            Command::SaveNamedQuery {
                name: "today_records".to_string(),
                query: "SELECT * FROM $1 WHERE DATE(created_at) = CURRENT_DATE".to_string(),
                global: true,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );

        // Multiple trailing flags
        assert_eq!(
            CommandParser::parse("\\ns myquery SELECT 1 --global --postgres").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT 1".to_string(),
                global: true,
                postgres: true,
                mysql: false,
                sqlite: false,
            }
        );
    }

    #[test]
    fn test_named_query_middle_scope_flags() {
        // Flag between name and query
        assert_eq!(
            CommandParser::parse("\\ns myquery --global SELECT 1").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT 1".to_string(),
                global: true,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );

        // --mysql between name and query
        assert_eq!(
            CommandParser::parse("\\ns myquery --mysql SELECT 1").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT 1".to_string(),
                global: false,
                postgres: false,
                mysql: true,
                sqlite: false,
            }
        );

        // -g between name and query
        assert_eq!(
            CommandParser::parse("\\ns myquery -g SELECT 1").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT 1".to_string(),
                global: true,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );
    }

    #[test]
    fn test_named_query_flag_not_consumed_from_sql() {
        // Quoted flag in SQL should NOT be consumed
        assert_eq!(
            CommandParser::parse("\\ns myquery SELECT '--global' FROM t").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT '--global' FROM t".to_string(),
                global: false,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );

        // Flag-like text in middle of SQL is preserved (not trailing)
        assert_eq!(
            CommandParser::parse("\\ns myquery SELECT --global FROM t").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT --global FROM t".to_string(),
                global: false,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );
    }

    #[test]
    fn test_named_query_error_cases() {
        // Empty args
        assert!(matches!(
            CommandParser::parse("\\ns"),
            Err(CommandError::MissingArgument(_))
        ));

        // Just name, no query
        assert!(matches!(
            CommandParser::parse("\\ns myquery"),
            Err(CommandError::MissingArgument(_))
        ));

        // Just flag and name, no query
        assert!(matches!(
            CommandParser::parse("\\ns --global myquery"),
            Err(CommandError::MissingArgument(_))
        ));

        // Just flag, no name or query
        assert!(matches!(
            CommandParser::parse("\\ns --global"),
            Err(CommandError::MissingArgument(_))
        ));

        // Name with only trailing flag (no actual query)
        assert!(matches!(
            CommandParser::parse("\\ns myquery --global"),
            Err(CommandError::MissingArgument(_))
        ));
    }

    #[test]
    fn test_named_query_complex_queries() {
        // Multi-word query preserved
        assert_eq!(
            CommandParser::parse(
                "\\ns report SELECT u.*, COUNT(o.id) FROM users u LEFT JOIN orders o ON u.id = o.user_id GROUP BY u.id"
            )
            .unwrap(),
            Command::SaveNamedQuery {
                name: "report".to_string(),
                query: "SELECT u.*, COUNT(o.id) FROM users u LEFT JOIN orders o ON u.id = o.user_id GROUP BY u.id".to_string(),
                global: false,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );

        // Query with parameters and trailing flag
        assert_eq!(
            CommandParser::parse(
                "\\ns user_search SELECT * FROM users WHERE name = '$1' AND age > $2 --global"
            )
            .unwrap(),
            Command::SaveNamedQuery {
                name: "user_search".to_string(),
                query: "SELECT * FROM users WHERE name = '$1' AND age > $2".to_string(),
                global: true,
                postgres: false,
                mysql: false,
                sqlite: false,
            }
        );

        // Query with SQL comment containing flag-like text (trailing)
        assert_eq!(
            CommandParser::parse("\\ns myquery SELECT 1 -- this is a comment --postgres").unwrap(),
            Command::SaveNamedQuery {
                name: "myquery".to_string(),
                query: "SELECT 1 -- this is a comment".to_string(),
                global: false,
                postgres: true,
                mysql: false,
                sqlite: false,
            }
        );
    }

    #[test]
    fn test_database_specific_commands() {
        assert_eq!(CommandParser::parse("\\du").unwrap(), Command::ListUsers);
        assert_eq!(CommandParser::parse("\\di").unwrap(), Command::ListIndexes);
        assert_eq!(
            CommandParser::parse("\\pgpass").unwrap(),
            Command::ShowPgpass
        );
        assert_eq!(
            CommandParser::parse("\\myconf").unwrap(),
            Command::ShowMyconf
        );
    }

    #[test]
    fn test_script_commands() {
        assert_eq!(
            CommandParser::parse("\\w script.sql").unwrap(),
            Command::WriteScript {
                filename: "script.sql".to_string()
            }
        );

        assert_eq!(
            CommandParser::parse("\\i load.sql").unwrap(),
            Command::LoadScript {
                filename: "load.sql".to_string()
            }
        );

        assert_eq!(
            CommandParser::parse("\\ed").unwrap(),
            Command::EditMultiline
        );
        assert_eq!(
            CommandParser::parse("\\ecopy").unwrap(),
            Command::CopyExplainPlan
        );
    }

    #[test]
    fn test_error_cases() {
        // Missing required arguments
        assert!(matches!(
            CommandParser::parse("\\c"),
            Err(CommandError::MissingArgument(_))
        ));
        assert!(matches!(
            CommandParser::parse("\\w"),
            Err(CommandError::MissingArgument(_))
        ));
        assert!(matches!(
            CommandParser::parse("\\ss"),
            Err(CommandError::MissingArgument(_))
        ));
        assert!(matches!(
            CommandParser::parse("\\ns test"),
            Err(CommandError::MissingArgument(_))
        ));

        // Invalid command syntax
        assert!(matches!(
            CommandParser::parse("not_a_command"),
            Err(CommandError::InvalidSyntax(_))
        ));
        assert!(matches!(
            CommandParser::parse("regular text"),
            Err(CommandError::InvalidSyntax(_))
        ));

        // Unknown commands
        assert!(matches!(
            CommandParser::parse("\\unknown"),
            Err(CommandError::UnknownCommand(_))
        ));
        assert!(matches!(
            CommandParser::parse("\\xyz"),
            Err(CommandError::UnknownCommand(_))
        ));
    }

    #[test]
    fn test_advanced_commands() {
        // Test EXPLAIN variants
        assert_eq!(
            CommandParser::parse("\\er SELECT 1").unwrap(),
            Command::ExplainRaw {
                query: "SELECT 1".to_string()
            }
        );

        assert_eq!(
            CommandParser::parse("\\ef SELECT 1").unwrap(),
            Command::ExplainFormatted {
                query: "SELECT 1".to_string()
            }
        );

        assert_eq!(
            CommandParser::parse("\\ex SELECT 1 output.txt").unwrap(),
            Command::ExplainExport {
                query: "SELECT 1".to_string(),
                filename: "output.txt".to_string()
            }
        );

        // Test threshold setting
        assert_eq!(
            CommandParser::parse("\\csthreshold 50").unwrap(),
            Command::SetColumnSelectionThreshold { threshold: 50 }
        );

        // Test multiline indicator
        assert_eq!(
            CommandParser::parse("\\setmulti >").unwrap(),
            Command::SetMultilineIndicator {
                indicator: ">".to_string()
            }
        );
    }

    #[test]
    fn test_display_option_commands() {
        assert_eq!(
            CommandParser::parse("\\x").unwrap(),
            Command::ToggleExpandedDisplay
        );
        assert_eq!(
            CommandParser::parse("\\e").unwrap(),
            Command::ToggleExplainMode
        );
        assert_eq!(
            CommandParser::parse("\\ev").unwrap(),
            Command::ToggleExplainTuiMode
        );
        assert_eq!(
            CommandParser::parse("\\config").unwrap(),
            Command::ConfigMenu
        );
    }

    #[rstest::rstest]
    #[case("\\config show", Command::ShowConfig)]
    #[case("\\config get", Command::ConfigGet { key: None })]
    #[case(
        "\\config get logging.level",
        Command::ConfigGet { key: Some("logging.level".to_string()) }
    )]
    #[case(
        "\\config set logging.level debug",
        Command::ConfigSet { key: "logging.level".to_string(), value: "debug".to_string() }
    )]
    // The value is the remainder of the line — spaces are preserved.
    #[case(
        "\\config set pager_command less -RFX",
        Command::ConfigSet { key: "pager_command".to_string(), value: "less -RFX".to_string() }
    )]
    #[case("\\config edit", Command::ConfigEdit)]
    fn test_config_subcommand_parsing(#[case] input: &str, #[case] expected: Command) {
        assert_eq!(CommandParser::parse(input).unwrap(), expected);
    }

    #[test]
    fn test_config_subcommand_errors() {
        assert!(matches!(
            CommandParser::parse("\\config set"),
            Err(CommandError::MissingArgument(_))
        ));
        assert!(matches!(
            CommandParser::parse("\\config set default_limit"),
            Err(CommandError::MissingArgument(_))
        ));
        assert!(matches!(
            CommandParser::parse("\\config bogus"),
            Err(CommandError::InvalidSyntax(_))
        ));
    }

    #[test]
    fn test_connection_history_commands() {
        assert_eq!(
            CommandParser::parse("\\r").unwrap(),
            Command::ListRecentConnections
        );
        assert_eq!(
            CommandParser::parse("\\rc").unwrap(),
            Command::ClearRecentConnections
        );
    }

    #[test]
    fn test_history_management_commands() {
        assert_eq!(
            CommandParser::parse("\\hc").unwrap(),
            Command::ClearSessionHistory { session_hash: None }
        );
        assert_eq!(
            CommandParser::parse("\\hc abc123").unwrap(),
            Command::ClearSessionHistory {
                session_hash: Some("abc123".to_string())
            }
        );
    }

    #[test]
    fn test_toggle_commands() {
        assert_eq!(
            CommandParser::parse("\\pager").unwrap(),
            Command::TogglePager
        );
        assert_eq!(
            CommandParser::parse("\\banner").unwrap(),
            Command::ToggleBanner
        );
        assert_eq!(
            CommandParser::parse("\\serverinfo").unwrap(),
            Command::ToggleServerInfo
        );
        assert_eq!(
            CommandParser::parse("\\a").unwrap(),
            Command::ToggleAutocomplete
        );
        assert_eq!(
            CommandParser::parse("\\cs").unwrap(),
            Command::ToggleColumnSelection
        );
        assert_eq!(
            CommandParser::parse("\\clrcs").unwrap(),
            Command::ClearColumnViews
        );
        assert_eq!(
            CommandParser::parse("\\resetview").unwrap(),
            Command::ResetView
        );
    }

    #[test]
    fn test_column_threshold_error() {
        assert!(matches!(
            CommandParser::parse("\\csthreshold abc"),
            Err(CommandError::InvalidSyntax(_))
        ));
    }

    #[test]
    fn test_vector_display_commands() {
        assert_eq!(
            CommandParser::parse("\\vd full").unwrap(),
            Command::SetVectorDisplayMode {
                mode: "full".to_string()
            }
        );
        assert_eq!(
            CommandParser::parse("\\vdc").unwrap(),
            Command::ShowVectorDisplayConfig
        );
        assert_eq!(
            CommandParser::parse("\\vs").unwrap(),
            Command::ToggleVectorStatistics
        );
    }

    #[test]
    fn test_pool_stats_command() {
        assert_eq!(
            CommandParser::parse("\\ps").unwrap(),
            Command::ShowPoolStats
        );
    }

    #[test]
    fn test_complex_display_commands() {
        assert_eq!(
            CommandParser::parse("\\cd").unwrap(),
            Command::ComplexDisplayMode { mode: None }
        );
        assert_eq!(
            CommandParser::parse("\\cd table").unwrap(),
            Command::ComplexDisplayMode {
                mode: Some("table".to_string())
            }
        );
        assert_eq!(
            CommandParser::parse("\\cdj").unwrap(),
            Command::ComplexDisplayJsonToggle
        );
    }

    #[test]
    fn test_vault_cache_commands() {
        assert_eq!(
            CommandParser::parse("\\vc").unwrap(),
            Command::VaultCacheStatus
        );
        assert_eq!(
            CommandParser::parse("\\vcc").unwrap(),
            Command::VaultCacheClear
        );
        assert_eq!(
            CommandParser::parse("\\vcr").unwrap(),
            Command::VaultCacheRefresh { role: None }
        );
        assert_eq!(
            CommandParser::parse("\\vcr myrole").unwrap(),
            Command::VaultCacheRefresh {
                role: Some("myrole".to_string())
            }
        );
        assert_eq!(
            CommandParser::parse("\\vce").unwrap(),
            Command::VaultCacheExpired
        );
    }

    #[test]
    fn test_password_management_commands() {
        assert_eq!(
            CommandParser::parse("\\savepass").unwrap(),
            Command::SavePassword {
                db_type: None,
                host: None,
                port: None,
                database: None,
                username: None,
                encrypt: true,
            }
        );
        assert_eq!(
            CommandParser::parse("\\listpass").unwrap(),
            Command::ListPasswords
        );
        assert_eq!(
            CommandParser::parse("\\deletepass").unwrap(),
            Command::DeletePassword {
                db_type: None,
                host: None,
                port: None,
                database: None,
                username: None,
            }
        );
    }

    #[test]
    fn test_additional_database_specific_commands() {
        assert_eq!(CommandParser::parse("\\dp").unwrap(), Command::ListPragmas);
        assert_eq!(
            CommandParser::parse("\\docker").unwrap(),
            Command::ListDockerContainers
        );
    }

    #[test]
    fn test_mongodb_commands() {
        // List collections
        assert_eq!(
            CommandParser::parse("\\collections").unwrap(),
            Command::ListCollections
        );

        // Describe collection
        assert_eq!(
            CommandParser::parse("\\dc mycoll").unwrap(),
            Command::DescribeCollection {
                collection_name: "mycoll".to_string()
            }
        );

        // List MongoDB indexes
        assert_eq!(
            CommandParser::parse("\\dmi").unwrap(),
            Command::ListMongoIndexes
        );

        // Create index without type
        assert_eq!(
            CommandParser::parse("\\cmi users email").unwrap(),
            Command::CreateMongoIndex {
                collection: "users".to_string(),
                field: "email".to_string(),
                index_type: None,
            }
        );

        // Create index with type
        assert_eq!(
            CommandParser::parse("\\cmi users email text").unwrap(),
            Command::CreateMongoIndex {
                collection: "users".to_string(),
                field: "email".to_string(),
                index_type: Some("text".to_string()),
            }
        );

        // Drop index
        assert_eq!(
            CommandParser::parse("\\ddmi users idx_email").unwrap(),
            Command::DropMongoIndex {
                collection: "users".to_string(),
                index_name: "idx_email".to_string(),
            }
        );

        // Stats
        assert_eq!(
            CommandParser::parse("\\mstats").unwrap(),
            Command::MongoStats
        );

        // Find with collection only
        assert_eq!(
            CommandParser::parse("\\find users").unwrap(),
            Command::MongoFind {
                collection: "users".to_string(),
                filter: None,
                projection: None,
                limit: None,
            }
        );

        // Find with filter
        assert_eq!(
            CommandParser::parse("\\find users {\"active\":true}").unwrap(),
            Command::MongoFind {
                collection: "users".to_string(),
                filter: Some("{\"active\":true}".to_string()),
                projection: None,
                limit: None,
            }
        );

        // Aggregate
        assert_eq!(
            CommandParser::parse("\\aggregate orders [{\"$group\":{\"_id\":\"$status\"}}]")
                .unwrap(),
            Command::MongoAggregate {
                collection: "orders".to_string(),
                pipeline: "[{\"$group\":{\"_id\":\"$status\"}}]".to_string(),
            }
        );

        // Text search
        assert_eq!(
            CommandParser::parse("\\search products laptop computer").unwrap(),
            Command::MongoTextSearch {
                collection: "products".to_string(),
                search_term: "laptop computer".to_string(),
            }
        );
    }

    #[rstest::rstest]
    // Spaces inside the JSON, a projection and a limit
    #[case(
        r#"\find users {"name": "Ada Lovelace", "age": {"$gt": 3}} {"name": 1} 5"#,
        "users",
        Some(r#"{"name": "Ada Lovelace", "age": {"$gt": 3}}"#),
        Some(r#"{"name": 1}"#),
        Some(5)
    )]
    #[case(
        r#"\find users {"a": 1} 7"#,
        "users",
        Some(r#"{"a": 1}"#),
        None,
        Some(7)
    )]
    #[case(r#"\find users 7"#, "users", None, None, Some(7))]
    fn test_mongodb_find_arguments(
        #[case] input: &str,
        #[case] collection: &str,
        #[case] filter: Option<&str>,
        #[case] projection: Option<&str>,
        #[case] limit: Option<i64>,
    ) {
        assert_eq!(
            CommandParser::parse(input).unwrap(),
            Command::MongoFind {
                collection: collection.to_string(),
                filter: filter.map(str::to_string),
                projection: projection.map(str::to_string),
                limit,
            }
        );
    }

    #[rstest::rstest]
    #[case(r#"\find users {"a": 1"#)] // unbalanced
    #[case(r#"\find users {"a": 1} {"b": 1} {"c": 1}"#)] // third object
    #[case(r#"\find users {"a": 1} 0"#)] // limit 0 means unlimited in MongoDB
    #[case(r#"\find users {"a": 1} ten"#)] // not a number
    #[case(r#"\find users {"a": 1} 5 6"#)] // leftover text
    #[case(r#"\find users [1]"#)] // not an object
    #[case(r#"\find us..ers"#)] // empty collection segment
    #[case(r#"\aggregate orders {"$match": {}}"#)] // not an array
    #[case(r#"\aggregate orders [{"$match": {}, "$sort": {}}]"#)] // two stages in one document
    #[case(r#"\aggregate orders [1]"#)]
    fn test_mongodb_bad_find_and_aggregate_arguments_are_rejected(#[case] input: &str) {
        assert!(
            matches!(
                CommandParser::parse(input),
                Err(CommandError::InvalidSyntax(_))
            ),
            "{input} was accepted"
        );
    }

    #[test]
    fn test_mongodb_error_cases() {
        // Missing collection name for describe
        assert!(matches!(
            CommandParser::parse("\\dc"),
            Err(CommandError::MissingArgument(_))
        ));

        // Missing collection and field for create index
        assert!(matches!(
            CommandParser::parse("\\cmi"),
            Err(CommandError::MissingArgument(_))
        ));

        // Missing field for create index (only collection)
        assert!(matches!(
            CommandParser::parse("\\cmi users"),
            Err(CommandError::MissingArgument(_))
        ));

        // Missing collection and index name for drop index
        assert!(matches!(
            CommandParser::parse("\\ddmi"),
            Err(CommandError::MissingArgument(_))
        ));

        // Missing index name (only collection)
        assert!(matches!(
            CommandParser::parse("\\ddmi users"),
            Err(CommandError::MissingArgument(_))
        ));

        // Missing collection for find
        assert!(matches!(
            CommandParser::parse("\\find"),
            Err(CommandError::MissingArgument(_))
        ));

        // Missing collection and pipeline for aggregate
        assert!(matches!(
            CommandParser::parse("\\aggregate"),
            Err(CommandError::MissingArgument(_))
        ));

        // Missing pipeline (only collection)
        assert!(matches!(
            CommandParser::parse("\\aggregate orders"),
            Err(CommandError::MissingArgument(_))
        ));

        // Missing collection and search term for search
        assert!(matches!(
            CommandParser::parse("\\search"),
            Err(CommandError::MissingArgument(_))
        ));

        // Missing search term (only collection)
        assert!(matches!(
            CommandParser::parse("\\search products"),
            Err(CommandError::MissingArgument(_))
        ));
    }

    #[test]
    fn test_explain_error_cases() {
        assert!(matches!(
            CommandParser::parse("\\er"),
            Err(CommandError::MissingArgument(_))
        ));
        assert!(matches!(
            CommandParser::parse("\\ef"),
            Err(CommandError::MissingArgument(_))
        ));
        assert!(matches!(
            CommandParser::parse("\\ex"),
            Err(CommandError::MissingArgument(_))
        ));
        // \ex with query but no filename
        assert!(matches!(
            CommandParser::parse("\\ex SELECT_1"),
            Err(CommandError::MissingArgument(_))
        ));
    }

    #[test]
    fn test_load_script_error_case() {
        assert!(matches!(
            CommandParser::parse("\\i"),
            Err(CommandError::MissingArgument(_))
        ));
    }

    #[test]
    fn test_delete_session_error_case() {
        assert!(matches!(
            CommandParser::parse("\\sd"),
            Err(CommandError::MissingArgument(_))
        ));
    }

    #[test]
    fn test_delete_named_query_error_case() {
        assert!(matches!(
            CommandParser::parse("\\nd"),
            Err(CommandError::MissingArgument(_))
        ));
    }

    #[test]
    fn test_command_shortcut_completeness() {
        // Verify ALL CommandShortcut variants have valid mappings
        for shortcut in CommandShortcut::iter() {
            let cmd = shortcut.command();
            assert!(
                cmd.starts_with('\\'),
                "Shortcut {:?} command should start with \\, got: {}",
                shortcut,
                cmd
            );
            assert!(
                !shortcut.description().is_empty(),
                "Shortcut {:?} should have non-empty description",
                shortcut
            );

            // Verify each shortcut's bare command can be parsed
            // (some need arguments, so we just check it doesn't panic on UnknownCommand)
            let result = CommandParser::parse(cmd);
            match result {
                Ok(_) => {}                                 // Command parsed successfully
                Err(CommandError::MissingArgument(_)) => {} // Expected for commands needing args
                Err(CommandError::InvalidSyntax(_)) => {}   // Possible for some edge cases
                Err(CommandError::UnknownCommand(unknown)) => {
                    panic!(
                        "Shortcut {:?} maps to command '{}' which is unknown to the parser: {}",
                        shortcut, cmd, unknown
                    );
                }
                Err(e) => {
                    panic!(
                        "Shortcut {:?} maps to command '{}' which produced unexpected error: {}",
                        shortcut, cmd, e
                    );
                }
            }
        }
    }

    #[test]
    fn test_ai_commands() {
        // \ai with no args → status
        assert_eq!(CommandParser::parse("\\ai").unwrap(), Command::AiStatus);

        // \ai status
        assert_eq!(
            CommandParser::parse("\\ai status").unwrap(),
            Command::AiStatus
        );

        // \ai setup
        assert_eq!(
            CommandParser::parse("\\ai setup").unwrap(),
            Command::AiSetup
        );

        // \ai provider
        assert_eq!(
            CommandParser::parse("\\ai provider").unwrap(),
            Command::AiSelectProvider { provider: None }
        );

        // \ai provider anthropic
        assert_eq!(
            CommandParser::parse("\\ai provider anthropic").unwrap(),
            Command::AiSelectProvider {
                provider: Some("anthropic".to_string())
            }
        );

        // \ai model
        assert_eq!(
            CommandParser::parse("\\ai model").unwrap(),
            Command::AiSelectModel { model: None }
        );

        // \ai model gpt-4o
        assert_eq!(
            CommandParser::parse("\\ai model gpt-4o").unwrap(),
            Command::AiSelectModel {
                model: Some("gpt-4o".to_string())
            }
        );

        // \ai login / logout
        assert_eq!(
            CommandParser::parse("\\ai login").unwrap(),
            Command::AiLogin
        );
        assert_eq!(
            CommandParser::parse("\\ai logout").unwrap(),
            Command::AiLogout
        );

        // \ai toggle
        assert_eq!(
            CommandParser::parse("\\ai toggle").unwrap(),
            Command::AiToggle { state: None }
        );

        // \ai on
        assert_eq!(
            CommandParser::parse("\\ai on").unwrap(),
            Command::AiToggle { state: Some(true) }
        );

        // \ai off
        assert_eq!(
            CommandParser::parse("\\ai off").unwrap(),
            Command::AiToggle { state: Some(false) }
        );

        // \ai clear
        assert_eq!(
            CommandParser::parse("\\ai clear").unwrap(),
            Command::AiClearHistory
        );

        // \ai unknown → error
        assert!(CommandParser::parse("\\ai unknown").is_err());
    }

    // -- add-ons a build may leave out (see `crate::features`) --------------

    /// Run `command` against a throw-away SQLite database.
    #[cfg(feature = "sqlite")]
    #[allow(dead_code)] // unused in a build that has every add-on
    async fn run_on_sqlite(command: Command) -> CommandResult {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("addons.db");
        std::fs::File::create(&path).unwrap();
        let database = Database::from_url(&format!("sqlite://{}", path.display()), None, None)
            .await
            .expect("sqlite database");
        let database = Arc::new(Mutex::new(database));
        let mut config = DbCrustConfig::default();
        let mut script = String::new();
        let interrupt = Arc::new(AtomicBool::new(false));
        let mut prompt = DbPrompt::new("user".to_string(), "addons.db".to_string());
        command
            .execute(&database, &mut config, &mut script, &interrupt, &mut prompt)
            .await
            .expect("command runs")
    }

    /// `\\s <name>` hands the CLI a typed switch request (no text sentinel) for
    /// a saved session and reports an unknown one as an error.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn test_connect_session_returns_typed_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("switch.db");
        std::fs::File::create(&path).unwrap();
        let database = Database::from_url(&format!("sqlite://{}", path.display()), None, None)
            .await
            .expect("sqlite database");
        let database = Arc::new(Mutex::new(database));
        let mut config = DbCrustConfig::default();
        let info = dbcrust_core::database::ConnectionInfo::parse_url(&format!(
            "sqlite://{}",
            path.display()
        ))
        .unwrap();
        config
            .save_session_from_connection_info("typed_switch", &info)
            .unwrap();
        let mut script = String::new();
        let interrupt = Arc::new(AtomicBool::new(false));
        let mut prompt = DbPrompt::new("user".to_string(), "switch.db".to_string());

        let found = Command::ConnectSession {
            name: "typed_switch".to_string(),
        }
        .execute(&database, &mut config, &mut script, &interrupt, &mut prompt)
        .await
        .unwrap();
        assert!(matches!(&found, CommandResult::ConnectSession(name) if name == "typed_switch"));

        let missing = Command::ConnectSession {
            name: "no_such_session".to_string(),
        }
        .execute(&database, &mut config, &mut script, &interrupt, &mut prompt)
        .await
        .unwrap();
        assert!(matches!(&missing, CommandResult::Error(message) if message.contains("not found")));
    }

    #[allow(dead_code)] // unused in a build that has every add-on
    fn assert_not_compiled(result: CommandResult, feature: &str) {
        match result {
            CommandResult::Error(message) => {
                assert!(
                    message.contains("not compiled into this build"),
                    "{message}"
                );
                assert!(
                    message.contains(&format!("`{feature}` cargo feature")),
                    "{message}"
                );
            }
            other => panic!("expected the not-compiled error, got {other:?}"),
        }
    }

    #[cfg(all(feature = "sqlite", not(feature = "ai")))]
    #[tokio::test]
    async fn ai_commands_say_ai_is_not_compiled() {
        for command in [
            Command::AiStatus,
            Command::AiSetup,
            Command::AiLogin,
            Command::AiToggle { state: None },
            Command::AiGenerateSql {
                natural_language: "all users".to_string(),
            },
        ] {
            assert_not_compiled(run_on_sqlite(command).await, "ai");
        }
    }

    #[cfg(all(feature = "sqlite", not(feature = "docker")))]
    #[tokio::test]
    async fn the_docker_command_says_docker_is_not_compiled() {
        assert_not_compiled(run_on_sqlite(Command::ListDockerContainers).await, "docker");
    }

    #[cfg(all(feature = "sqlite", not(feature = "explain-tui")))]
    #[tokio::test]
    async fn the_tui_commands_say_the_tui_is_not_compiled() {
        assert_not_compiled(
            run_on_sqlite(Command::ToggleExplainTuiMode).await,
            "explain-tui",
        );
        assert_not_compiled(run_on_sqlite(Command::SchemaViewer).await, "explain-tui");
    }

    #[cfg(all(feature = "sqlite", not(feature = "clipboard")))]
    #[tokio::test]
    async fn ecopy_says_the_clipboard_is_not_compiled() {
        assert_not_compiled(run_on_sqlite(Command::CopyExplainPlan).await, "clipboard");
    }

    /// `\n name args` against a SQLite file with one saved query; the table
    /// shows whether anything reached the database.
    #[cfg(feature = "sqlite")]
    async fn call_saved_query(saved: &str, args: &[&str]) -> (CommandResult, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved.db");
        std::fs::File::create(&path).unwrap();
        let mut database = Database::from_url(&format!("sqlite://{}", path.display()), None, None)
            .await
            .expect("sqlite database");
        database
            .execute_query("CREATE TABLE pets (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .expect("create table");
        database
            .execute_query("INSERT INTO pets (name) VALUES ('Rex'), ('Mia')")
            .await
            .expect("insert");
        let database = Arc::new(Mutex::new(database));
        let mut config = DbCrustConfig::default();
        config
            .add_named_query_with_scope("saved", saved, NamedQueryScope::Global)
            .unwrap();
        let mut script = String::new();
        let interrupt = Arc::new(AtomicBool::new(false));
        let mut prompt = DbPrompt::new("user".to_string(), "saved.db".to_string());
        let result = Command::ExecuteNamedQuery {
            name: "saved".to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
        }
        .execute(&database, &mut config, &mut script, &interrupt, &mut prompt)
        .await
        .expect("command runs");
        let remaining = database
            .lock()
            .unwrap()
            .execute_query("SELECT count(*) FROM pets")
            .await
            .expect("count")
            .pop()
            .map(|rows| format!("{rows:?}"))
            .unwrap_or_default();
        (result, remaining)
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_saved_query_with_too_few_arguments_never_reaches_the_database() {
        let (result, remaining) =
            call_saved_query("DELETE FROM pets WHERE name = '$1' AND id > $2", &["Rex"]).await;
        match result {
            CommandResult::Error(message) => assert_eq!(
                message,
                "saved needs 2 arguments, got 1. Usage: saved <$1> <$2>"
            ),
            other => panic!("expected an error, got {other:?}"),
        }
        assert!(
            remaining.contains('2'),
            "both pets are still there: {remaining}"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_saved_query_with_too_many_arguments_never_reaches_the_database() {
        let (result, remaining) = call_saved_query("DELETE FROM pets", &["x"]).await;
        match result {
            CommandResult::Error(message) => {
                assert_eq!(message, "saved takes no arguments, got 1.")
            }
            other => panic!("expected an error, got {other:?}"),
        }
        assert!(
            remaining.contains('2'),
            "both pets are still there: {remaining}"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_quoted_argument_reaches_a_quoted_parameter_as_its_value() {
        let (result, _) =
            call_saved_query("SELECT id FROM pets WHERE name = '$1'", &[r#""Rex""#]).await;
        match result {
            CommandResult::Output(out) => assert!(out.contains('1'), "{out}"),
            other => panic!("expected rows, got {other:?}"),
        }
    }

    /// `\ddl` is not an AI feature: it works without `ai` too.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn ddl_dumps_tables_in_every_build() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ddl.db");
        std::fs::File::create(&path).unwrap();
        let mut database = Database::from_url(&format!("sqlite://{}", path.display()), None, None)
            .await
            .expect("sqlite database");
        database
            .execute_query("CREATE TABLE pets (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .await
            .expect("create table");
        database
            .execute_query(
                "CREATE TABLE \"Order Items\" (\"select\" INTEGER PRIMARY KEY, \"unit price\" REAL NOT NULL)",
            )
            .await
            .expect("create quoted table");
        let database = Arc::new(Mutex::new(database));
        let mut config = DbCrustConfig::default();
        let mut script = String::new();
        let interrupt = Arc::new(AtomicBool::new(false));
        let mut prompt = DbPrompt::new("user".to_string(), "ddl.db".to_string());
        let result = Command::DumpDdl { tables: vec![] }
            .execute(&database, &mut config, &mut script, &interrupt, &mut prompt)
            .await
            .expect("command runs");
        match result {
            CommandResult::Output(ddl) => {
                assert!(ddl.contains("CREATE TABLE pets ("), "{ddl}");
                assert!(ddl.contains("name TEXT NOT NULL"), "{ddl}");
                assert!(ddl.contains("CREATE TABLE \"Order Items\" ("), "{ddl}");
                assert!(ddl.contains("\"select\" INTEGER"), "{ddl}");
                assert!(ddl.contains("\"unit price\" REAL NOT NULL"), "{ddl}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn savepass_offers_the_port_a_url_without_one_means() {
        for (url, tls) in [
            ("oracle://scott@db/X", false),
            ("oracle+tcps://scott@db/X", true),
        ] {
            let info = crate::database::ConnectionInfo::parse_url(url).expect("url");
            assert_eq!(
                info.port.map(|port| port.to_string()).as_deref(),
                Some(super::oracle_default_port(tls))
            );
        }
    }
}
