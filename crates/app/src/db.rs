use crate::config::SSHTunnelConfig;
use crate::metadata_timeout::{
    Bounded, TimedMetadata, effective_metadata_timeout, explicit_metadata_timeout,
};
use crate::pgpass;
use crate::terminal_ui::{self, TerminalUi};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseType, DatabaseTypeExt, DisplayRows, MetadataProvider,
    NullMask,
};
use dbcrust_core::sql_buffer::words_outside_quotes_and_comments;
#[cfg(feature = "docker")]
use dbcrust_docker::docker::DockerPhase;
#[cfg(feature = "docker")]
use dbcrust_docker::docker_route::DockerRoute;
#[cfg(feature = "docker")]
use dbcrust_docker::docker_tunnel::DockerTunnel;
use dbcrust_drivers::create_database_client;

use std::collections::HashMap;
use std::error::Error as StdError;
#[cfg(feature = "docker")]
use std::sync::Arc;
use tracing::{debug, info};

// Metadata DTOs live in `dbcrust_core::model`; re-exported so `db::TableDetails`
// (`dbcrust::db::…` in the CLI, `dbcrust_app::db::…` in the GUI) keeps resolving.
pub use dbcrust_core::model::*;

#[derive(Debug)]
pub struct ColumnSelectionAborted;

impl std::fmt::Display for ColumnSelectionAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Column selection aborted by user")
    }
}

impl StdError for ColumnSelectionAborted {}

/// Connection pool statistics for monitoring and debugging
#[derive(Debug, Clone)]
pub struct PoolStats {
    pub max_connections: u32,
    pub total_connections: u32,
    pub active_connections: u32,
    pub idle_connections: u32,
    pub acquire_timeout_seconds: u64,
}

/// The error of a command that belongs to another engine (`\collections` on
/// SQLite): a failure, never a one-row result.
fn only_for(needs: &str, connected: &dbcrust_core::database::DatabaseType) -> Box<dyn StdError> {
    format!("This command is only available for {needs} databases (connected to {connected})")
        .into()
}

/// The error of a command this engine has no implementation of.
fn unsupported_for(
    command: &str,
    connected: &dbcrust_core::database::DatabaseType,
) -> Box<dyn StdError> {
    format!("{command} is not supported for {connected} databases").into()
}

/// Query results with optional column filtering information
#[derive(Debug)]
pub struct QueryResultsWithInfo {
    pub data: Vec<Vec<String>>,
    pub column_info: Option<ColumnFilteringInfo>,
    /// Which data cells are SQL NULL (row 0 = first row after the header).
    /// Only `-o json|jsonl` and the Python API read it; tables and CSV show
    /// the engine's NULL text already in `data`. Empty when the result went
    /// through column selection or EXPLAIN, which only tables display.
    pub nulls: NullMask,
    /// The automatic row limit (`--max-rows`) cut this result: the engine had
    /// at least one more row. Known, not guessed: the statement is run with
    /// one row of headroom. A statement with its own `LIMIT` never sets it.
    /// Also set when the engine's own ceiling (`DisplayRows::cut`) stopped the
    /// result short.
    pub more_rows: bool,
    /// The columns of a result set that came back with no row, when the engine
    /// knows them (`data` is empty then). See `DisplayRows::empty_columns`.
    pub empty_columns: Vec<String>,
}

impl QueryResultsWithInfo {
    /// A result with no NULL information that nothing cut.
    pub fn plain(data: Vec<Vec<String>>) -> Self {
        Self {
            data,
            column_info: None,
            nulls: NullMask::default(),
            more_rows: false,
            empty_columns: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontendMode {
    Cli,
    Gui,
    /// An embedding program (the Python API): no prompts or viewers, and
    /// nothing written to standard output on its own — not the server-info
    /// banner on connect, not status lines.
    Library,
}

impl FrontendMode {
    /// The prompts and viewers the CLI installed ([`terminal_ui::install`]);
    /// `None` in GUI and library mode, or when no front end installed any.
    fn terminal_ui(self) -> Option<&'static dyn TerminalUi> {
        match self {
            Self::Cli => terminal_ui::installed(),
            Self::Gui | Self::Library => None,
        }
    }

    fn allows_stdout_status(self) -> bool {
        matches!(self, Self::Cli)
    }
}

/// A connected Docker container: the database, what to record for it, and
/// how it is reached.
#[cfg(feature = "docker")]
pub struct DockerConnection {
    pub database: Database,
    /// The resolved connection (stable: for a relayed connection the host is
    /// the container, not the relay's ephemeral local port).
    pub connection_info: ConnectionInfo,
    pub route: DockerRoute,
}

pub struct Database {
    // Database abstraction layer client
    database_client: Option<Box<dyn DatabaseClient>>,

    // Connection info override for special cases like Vault connections
    connection_info_override: Option<dbcrust_core::database::ConnectionInfo>,

    // SSH tunnel management
    ssh_tunnel: Option<crate::ssh_tunnel::SSHTunnel>,
    // The tunnel the caller asked for (`--ssh-tunnel` or a saved session), minus
    // any password, so `\ss` can save it again. Never set for tunnels derived
    // from host patterns: their settings are not ours to persist.
    ssh_tunnel_settings: Option<SSHTunnelConfig>,

    // `docker exec` relay for Docker connections the host cannot route to.
    // Owned here so it lives (and dies) with the connection: dropping the
    // Database aborts the relay and every exec it started.
    #[cfg(feature = "docker")]
    docker_tunnel: Option<Arc<DockerTunnel>>,
    #[cfg(feature = "docker")]
    docker_route: Option<DockerRoute>,
    // The Docker daemon this connection was made through (see
    // `docker_daemon_pin`)
    #[cfg(feature = "docker")]
    docker_daemon: Option<String>,

    // Application settings and state
    expanded_display: bool,
    output_format: dbcrust_core::output_format::OutputFormat,
    read_only: bool,
    default_limit: usize,
    /// `--max-rows N` was given: `default_limit` is then a promise about the
    /// printed result (cut on the rows where the SQL is not rewritten), not
    /// just the automatic LIMIT
    explicit_row_limit: bool,
    /// Rows kept of the last structured result, when it was cut while read
    structured_cut: Option<usize>,
    autocomplete_enabled: bool,
    explain_mode: bool,
    explain_tui_mode: bool, // TUI-based explain visualizer mode
    column_select_mode: bool,
    banner_enabled: bool,
    column_selection_threshold: usize,
    column_selection_default_all: bool,
    column_views: HashMap<String, Vec<String>>, // Map of column view name -> selected columns
    last_view_key: Option<String>,
    last_json_plan: Option<String>, // Store the last EXPLAIN JSON plan for copying
    frontend_mode: FrontendMode,
    // Limits for each catalog request, read when the connection is created (a
    // changed setting applies to the next connection): completion runs on the
    // configured `metadata_timeout_seconds`; everything the user asked for
    // explicitly (`\d`, `\dt`, the schema browser, the desktop app) on
    // `explicit_metadata_timeout`, never below `EXPLICIT_METADATA_TIMEOUT`.
    metadata_timeout: std::time::Duration,
    explicit_metadata_timeout: std::time::Duration,
}

impl Database {
    /// Create a new Database instance from a database URL
    pub async fn from_url(
        url: &str,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
    ) -> std::result::Result<Self, Box<dyn StdError>> {
        Self::from_url_with_mode(
            url,
            default_limit,
            expanded_display_default,
            FrontendMode::Cli,
        )
        .await
    }

    pub async fn from_url_with_mode(
        url: &str,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
        frontend_mode: FrontendMode,
    ) -> std::result::Result<Self, Box<dyn StdError>> {
        // Docker targets don't need (and mustn't wait for) the config files
        if url.starts_with("docker://") {
            #[cfg(feature = "docker")]
            {
                let (database, _) = Self::from_docker_url_with_mode(
                    url,
                    default_limit,
                    expanded_display_default,
                    frontend_mode,
                )
                .await?;
                return Ok(database);
            }
            #[cfg(not(feature = "docker"))]
            return Err(Box::new(crate::features::FeatureNotCompiled::Docker));
        }
        let config = crate::config::Config::load();
        Self::from_url_with_config(
            url,
            &config,
            default_limit,
            expanded_display_default,
            frontend_mode,
        )
        .await
    }

    /// [`Database::from_url_with_mode`] with the settings supplied by the
    /// caller instead of loaded from the config files: constructing a
    /// `Database` then touches no shared state besides the process-wide
    /// read-only request.
    pub async fn from_url_with_config(
        url: &str,
        config: &crate::config::Config,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
        frontend_mode: FrontendMode,
    ) -> std::result::Result<Self, Box<dyn StdError>> {
        debug!("[Database::from_url] Creating database from URL");
        let step_start = std::time::Instant::now();

        // Handle Docker URLs specially
        if url.starts_with("docker://") {
            #[cfg(feature = "docker")]
            {
                let (database, _) = Self::from_docker_url_with_mode(
                    url,
                    default_limit,
                    expanded_display_default,
                    frontend_mode,
                )
                .await?;
                return Ok(database);
            }
            #[cfg(not(feature = "docker"))]
            return Err(Box::new(crate::features::FeatureNotCompiled::Docker));
        }

        // Parse the connection info from URL
        let config_start = std::time::Instant::now();
        debug!("📋 Parsing connection URL...");
        let connection_info = ConnectionInfo::parse_url(url)?;
        debug!(
            "[Database::from_url] Parsed URL in {:?}",
            step_start.elapsed()
        );

        // For SQLite, we don't need SSH tunneling
        if connection_info.database_type.is_file_based() {
            return Self::from_connection_info_with_config(
                connection_info,
                default_limit,
                expanded_display_default,
                None,
                frontend_mode,
                config,
            )
            .await;
        }

        // For PostgreSQL/MySQL, check for SSH tunnel patterns
        debug!("🔍 Checking for SSH tunnel patterns...");
        let ssh_tunnel_config = if let Some(ref host) = connection_info.host {
            config.get_ssh_tunnel_for_host(host)
        } else {
            None
        };
        debug!(
            "[Database::from_url] Config check took {:?}",
            config_start.elapsed()
        );

        if ssh_tunnel_config.is_some() {
            info!(
                "✓ SSH tunnel pattern found for host: {:?}",
                connection_info.host
            );
            debug!(
                "[Database::from_url] SSH tunnel configuration found for host: {:?}",
                connection_info.host
            );
        } else {
            debug!(
                "⚠️  No SSH tunnel pattern found for host: {:?}",
                connection_info.host
            );
        }

        debug!("🔧 Creating database connection...");
        let conn_start = std::time::Instant::now();
        let result = Self::from_connection_info_with_config(
            connection_info,
            default_limit,
            expanded_display_default,
            ssh_tunnel_config,
            frontend_mode,
            config,
        )
        .await;
        debug!(
            "[Database::from_url] from_connection_info took {:?}",
            conn_start.elapsed()
        );
        result
    }
}

// Docker connection flow: needs the `docker` feature (`dbcrust-docker`). A
// build without it answers `docker://` URLs with
// `FeatureNotCompiled::Docker` (see `from_url_with_config`).
#[cfg(feature = "docker")]
impl Database {
    /// Create a new Database instance from a Docker URL
    pub async fn from_docker_url(
        url: &str,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
    ) -> std::result::Result<(Self, Option<ConnectionInfo>), Box<dyn StdError>> {
        Self::from_docker_url_with_mode(
            url,
            default_limit,
            expanded_display_default,
            FrontendMode::Cli,
        )
        .await
    }

    pub async fn from_docker_url_with_mode(
        url: &str,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
        frontend_mode: FrontendMode,
    ) -> std::result::Result<(Self, Option<ConnectionInfo>), Box<dyn StdError>> {
        debug!("[Database::from_docker_url] Creating database from Docker URL");

        // Parse Docker URL (container, credentials, database, options)
        let mut template = dbcrust_core::docker_target::DockerTarget::parse(url)
            .ok_or("Invalid Docker URL format")?
            .to_connection_info();

        // If the container name is empty, provide interactive selection
        let container_name = template
            .docker_container
            .clone()
            .ok_or("Docker container name not found in URL")?;
        if container_name.is_empty() {
            let Some(ui) = frontend_mode.terminal_ui() else {
                return Err("Interactive Docker container selection is not available in GUI mode. Provide an explicit container name.".into());
            };
            template.docker_container = Some(Self::select_docker_container(ui).await?);
        }

        let connected = Self::connect_docker_container(
            &template,
            |_| {},
            |info| {
                Self::from_connection_info_with_mode(
                    info,
                    default_limit,
                    expanded_display_default,
                    None,
                    frontend_mode,
                )
            },
        )
        .await?;

        if connected.route.is_forwarded()
            && frontend_mode.allows_stdout_status()
            && !dbcrust_core::database::one_shot_mode()
        {
            println!(
                "🐳 '{}' is not reachable from this machine directly: connected through a `docker exec` relay ({}).",
                template.docker_container.as_deref().unwrap_or_default(),
                connected.route.helper.as_deref().unwrap_or("relay"),
            );
        }
        Ok((connected.database, Some(connected.connection_info)))
    }

    /// Connect to a database container by the first route that works (see
    /// [`dbcrust_docker::docker::DockerClient::connect_via_routes`]).
    ///
    /// `template` is the parsed `docker://` target: the container name plus
    /// any credentials/database/options given explicitly (they win over the
    /// container's environment). `progress` is told each [`DockerPhase`];
    /// `build` constructs the `Database` from the resolved address — it is
    /// where callers serialise construction and set up read-only mode, so
    /// the Docker work around it never waits on anything. The whole thing,
    /// container lookup included, runs under one deadline. The returned
    /// `Database` owns the relay (if any): dropping it tears the relay down,
    /// and so does dropping this future.
    ///
    /// Which daemon: the current one, unless `template.options` carries
    /// [`dbcrust_core::docker_target::PINNED_DAEMON_OPTION`] (as the siblings of an open
    /// Docker connection do: see [`Database::docker_daemon_pin`]), in which
    /// case that very daemon is used, whatever context is current by now.
    pub async fn connect_docker_container<P, B, Fut>(
        template: &ConnectionInfo,
        progress: P,
        mut build: B,
    ) -> std::result::Result<DockerConnection, Box<dyn StdError>>
    where
        P: FnMut(DockerPhase),
        B: FnMut(ConnectionInfo) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<Self, Box<dyn StdError>>>,
    {
        let container_name = template
            .docker_container
            .as_deref()
            .filter(|name| !name.is_empty())
            .ok_or("Docker container name not found in URL")?;

        // The pin is routing information, not a database option
        let mut template = template.clone();
        let pinned = template
            .options
            .remove(dbcrust_core::docker_target::PINNED_DAEMON_OPTION);
        let docker_client = match pinned {
            Some(pin) => dbcrust_docker::docker::DockerClient::with_endpoint(
                dbcrust_docker::docker::DockerEndpoint::from_pinned(&pin)?,
            )?,
            None => dbcrust_docker::docker::DockerClient::new()?,
        };

        let connected = docker_client
            .connect_container(container_name, progress, |docker_connection| {
                let resolved = Self::resolve_docker_connection_info(&template, docker_connection);
                let attempt = build(resolved.clone());
                async move { attempt.await.map(|database| (database, resolved)) }
            })
            .await?;

        let (mut database, resolved_info) = connected.value;
        debug!(
            "[Database::from_docker_url] Resolved Docker connection: {}@{}:{}/{} ({})",
            resolved_info.username.as_deref().unwrap_or(""),
            resolved_info.host.as_deref().unwrap_or(""),
            resolved_info.port.unwrap_or(0),
            resolved_info.database.as_deref().unwrap_or(""),
            connected.route.detail
        );
        // What recents/history record must not change with every connection:
        // a relay's ephemeral local port is not part of the container's identity.
        let connection_info = if connected.route.is_forwarded() {
            ConnectionInfo {
                host: Some(connected.container_name.clone()),
                port: Some(connected.database_port),
                ..resolved_info
            }
        } else {
            resolved_info
        };
        database.docker_tunnel = connected.tunnel;
        database.docker_route = Some(connected.route.clone());
        database.docker_daemon = Some(docker_client.endpoint().pinned_value());
        Ok(DockerConnection {
            database,
            connection_info,
            route: connected.route,
        })
    }

    /// For a Docker connection: the identity of the daemon it was made
    /// through. Put it under [`dbcrust_core::docker_target::PINNED_DAEMON_OPTION`] in the
    /// options of a follow-up request (another database of the same
    /// container) so it reaches the same daemon even if the user switched
    /// docker contexts meanwhile.
    pub fn docker_daemon_pin(&self) -> Option<&str> {
        self.docker_daemon.as_deref()
    }

    /// Merge the `docker://` target with the address and credentials found
    /// for the container: explicit values from the URL win.
    fn resolve_docker_connection_info(
        template: &ConnectionInfo,
        docker_connection: dbcrust_docker::docker::DockerDatabaseConnection,
    ) -> ConnectionInfo {
        ConnectionInfo {
            database_type: docker_connection.database_type,
            host: Some(docker_connection.host),
            port: Some(docker_connection.port),
            username: template
                .username
                .clone()
                .filter(|u| !u.is_empty())
                .or(docker_connection.username),
            password: template
                .password
                .clone()
                .filter(|p| !p.is_empty())
                .or(docker_connection.password),
            database: template
                .database
                .clone()
                .or(docker_connection.database_name),
            options: template.options.clone(),
            docker_container: template.docker_container.clone(),
            use_tls: template.use_tls,
            ..Default::default()
        }
    }

    /// The route of a Docker connection: direct, or through a `docker exec`
    /// relay owned by this `Database`.
    pub fn docker_route(&self) -> Option<&DockerRoute> {
        self.docker_route.as_ref()
    }

    /// Interactive Docker container selection
    async fn select_docker_container(
        ui: &dyn TerminalUi,
    ) -> std::result::Result<String, Box<dyn StdError>> {
        println!("🐳 Discovering Docker database containers...");

        // Create Docker client
        let docker_client = dbcrust_docker::docker::DockerClient::new()
            .map_err(|e| format!("Failed to create Docker client: {e}"))?;

        // List all database containers
        let containers = docker_client
            .list_database_containers()
            .await
            .map_err(|e| format!("Failed to list Docker containers: {e}"))?;

        if containers.is_empty() {
            return Err(
                "No database containers found. Make sure you have database containers running."
                    .into(),
            );
        }

        // Separate running and stopped containers
        let running_containers: Vec<_> = containers
            .iter()
            .filter(|c| c.status.contains("running") || c.status.contains("Up"))
            .collect();
        let stopped_containers: Vec<_> = containers
            .iter()
            .filter(|c| !(c.status.contains("running") || c.status.contains("Up")))
            .collect();

        // Show summary of stopped containers if any exist
        if !stopped_containers.is_empty() {
            println!(
                "ℹ️  Found {} stopped database container(s):",
                stopped_containers.len()
            );
            for container in &stopped_containers {
                let db_type = container
                    .database_type
                    .as_ref()
                    .map(|dt| format!("{dt}"))
                    .unwrap_or("Unknown".to_string());
                println!(
                    "   🔴 {} ({}) - {}",
                    container.name, db_type, container.status
                );
            }
            println!();
        }

        // Check if we have any running containers
        if running_containers.is_empty() {
            return Err(
                "No running database containers found. Please start a database container first."
                    .into(),
            );
        }

        // Create selection options only for running containers
        let mut options = Vec::new();
        for container in &running_containers {
            let db_type = container
                .database_type
                .as_ref()
                .map(|dt| format!("{dt}"))
                .unwrap_or("Unknown".to_string());

            let port_info = if let Some(port) = container.host_port {
                format!(" | Port: {port}")
            } else {
                " (no exposed port)".to_string()
            };

            let option = format!(
                "🟢 {} ({}) - {}{}",
                container.name, db_type, container.status, port_info
            );
            options.push(option);
        }

        // Show interactive selection and get the index
        let container_index = ui
            .select_one("Select a database container:", &options)
            .map_err(|e| format!("Selection cancelled: {e}"))?;

        // Get the selected container by index (from running containers only)
        let selected_container = *running_containers
            .get(container_index)
            .ok_or("Invalid selection")?;

        println!(
            "📦 Selected container: {} ({})",
            selected_container.name,
            selected_container
                .database_type
                .as_ref()
                .map(|dt| format!("{dt}"))
                .unwrap_or("Unknown".to_string())
        );

        Ok(selected_container.name.clone())
    }

    /// Create a new Database instance from a Docker URL and return connection info for tracking
    pub async fn from_docker_url_with_tracking(
        url: &str,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
    ) -> std::result::Result<(Self, Option<ConnectionInfo>), Box<dyn StdError>> {
        Self::from_docker_url_with_tracking_mode(
            url,
            default_limit,
            expanded_display_default,
            FrontendMode::Cli,
        )
        .await
    }

    pub async fn from_docker_url_with_tracking_mode(
        url: &str,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
        frontend_mode: FrontendMode,
    ) -> std::result::Result<(Self, Option<ConnectionInfo>), Box<dyn StdError>> {
        Self::from_docker_url_with_mode(url, default_limit, expanded_display_default, frontend_mode)
            .await
    }
}

impl Database {
    /// Create a new Database instance from ConnectionInfo
    pub async fn from_connection_info(
        connection_info: ConnectionInfo,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
        ssh_tunnel_config: Option<SSHTunnelConfig>,
    ) -> std::result::Result<Self, Box<dyn StdError>> {
        Self::from_connection_info_with_mode(
            connection_info,
            default_limit,
            expanded_display_default,
            ssh_tunnel_config,
            FrontendMode::Cli,
        )
        .await
    }

    pub async fn from_connection_info_with_mode(
        connection_info: ConnectionInfo,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
        ssh_tunnel_config: Option<SSHTunnelConfig>,
        frontend_mode: FrontendMode,
    ) -> std::result::Result<Self, Box<dyn StdError>> {
        let config = crate::config::Config::load();
        Self::from_connection_info_with_config(
            connection_info,
            default_limit,
            expanded_display_default,
            ssh_tunnel_config,
            frontend_mode,
            &config,
        )
        .await
    }

    /// [`Database::from_connection_info_with_mode`] with the settings
    /// supplied by the caller (no config files are read).
    pub async fn from_connection_info_with_config(
        connection_info: ConnectionInfo,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
        ssh_tunnel_config: Option<SSHTunnelConfig>,
        frontend_mode: FrontendMode,
        config: &crate::config::Config,
    ) -> std::result::Result<Self, Box<dyn StdError>> {
        debug!("[Database::from_connection_info] Creating database from connection info");

        let original_connection_info = connection_info.clone();

        // For SSH tunnel scenarios, we need to create a modified connection info
        let (final_connection_info, ssh_tunnel) = if let Some(ref tunnel_config) = ssh_tunnel_config
        {
            if tunnel_config.enabled {
                // The tunnel's address would take the database's place in the
                // certificate check, and the Oracle client has no way to name
                // the server it expects
                if connection_info.database_type == DatabaseType::Oracle && connection_info.use_tls
                {
                    return Err("Oracle over TLS (oracle+tcps://) cannot go through an SSH tunnel yet: the server certificate would be checked against 127.0.0.1. Connect directly, or use oracle:// through the tunnel.".into());
                }
                // Establish SSH tunnel
                let mut ssh_tunnel =
                    crate::ssh_tunnel::SSHTunnel::new().ok_or("Failed to create SSH tunnel")?;

                let original_host = connection_info
                    .host
                    .as_ref()
                    .ok_or("Host is required for SSH tunnel")?;
                let original_port = connection_info
                    .port
                    .or_else(|| connection_info.default_port())
                    .ok_or("Port is required for SSH tunnel")?;

                let local_port = ssh_tunnel
                    .establish(tunnel_config, original_host, original_port)
                    .await
                    .map_err(|e| format!("Failed to establish SSH tunnel: {e}"))?;

                // Create modified connection info to use the local tunnel port
                let mut modified_connection_info = connection_info.clone();
                modified_connection_info.host = Some("127.0.0.1".to_string());
                modified_connection_info.port = Some(local_port);

                (modified_connection_info, Some(ssh_tunnel))
            } else {
                (connection_info, None)
            }
        } else {
            (connection_info, None)
        };

        // Create database client using the new abstraction layer
        debug!("[Database::from_connection_info] Creating database client");
        let database_client = create_database_client(final_connection_info)
            .await
            .map_err(|e| format!("Failed to create database client: {e}"))?;
        let connection_info_override = ssh_tunnel.as_ref().map(|_| original_connection_info);

        let db = Self {
            database_client: Some(database_client),
            connection_info_override,
            ssh_tunnel,
            ssh_tunnel_settings: None,
            #[cfg(feature = "docker")]
            docker_tunnel: None,
            #[cfg(feature = "docker")]
            docker_route: None,
            #[cfg(feature = "docker")]
            docker_daemon: None,
            expanded_display: expanded_display_default.unwrap_or(false),
            output_format: dbcrust_core::output_format::OutputFormat::Table,
            // Every construction path (direct URL, docker, vault, session)
            // picks up --read-only from the process-wide request
            read_only: dbcrust_core::database::read_only_requested(),
            default_limit: default_limit.unwrap_or(100),
            explicit_row_limit: false,
            structured_cut: None,
            autocomplete_enabled: config.autocomplete_enabled,
            explain_mode: config.explain_mode_default,
            explain_tui_mode: false,
            column_select_mode: false,
            banner_enabled: config.show_banner,
            column_selection_threshold: config.column_selection_threshold,
            column_selection_default_all: config.column_selection_default_all,
            column_views: HashMap::new(),
            last_view_key: None,
            last_json_plan: None,
            frontend_mode,
            metadata_timeout: effective_metadata_timeout(config.metadata_timeout_seconds),
            explicit_metadata_timeout: explicit_metadata_timeout(config.metadata_timeout_seconds),
        };

        // Validate the connection before returning
        debug!("[Database::from_connection_info] Validating connection");
        db.validate_connection().await?;

        // Display server info if enabled in config and supported by this
        // frontend — never in one-shot mode, where stdout must stay parseable.
        if config.show_server_info
            && frontend_mode.allows_stdout_status()
            && !dbcrust_core::database::one_shot_mode()
        {
            db.display_server_info().await;
        }

        Ok(db)
    }

    pub async fn new(
        host: &str,
        port: u16,
        user: &str,
        password_param: &str,
        dbname: &str,
        default_limit: Option<usize>,
        expanded_display_default: Option<bool>,
        ssh_tunnel_config: Option<SSHTunnelConfig>,
    ) -> std::result::Result<Self, Box<dyn StdError>> {
        // Legacy method - convert parameters to ConnectionInfo and use from_connection_info
        let password = if password_param.is_empty() {
            pgpass::lookup_password(host, port, dbname, user)
        } else {
            Some(password_param.to_string())
        };

        let connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some(host.to_string()),
            port: Some(port),
            username: Some(user.to_string()),
            password,
            database: Some(dbname.to_string()),
            ..Default::default()
        };

        Self::from_connection_info(
            connection_info,
            default_limit,
            expanded_display_default,
            ssh_tunnel_config,
        )
        .await
    }

    /// Prefetch metadata asynchronously to warm up autocompletion cache
    pub async fn connect_to_db(
        &mut self,
        dbname: &str,
    ) -> std::result::Result<(), Box<dyn StdError>> {
        // Use new database abstraction layer
        if let Some(ref mut database_client) = self.database_client {
            debug!("Using database abstraction layer for connect_to_db");
            return database_client
                .connect_to_database(dbname)
                .await
                .map_err(|e| e.into());
        } else {
            Err("No database client available".into())
        }
    }

    pub async fn list_databases(
        &mut self,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        // Use new database abstraction layer
        if let Some(ref database_client) = self.database_client {
            debug!("Using database abstraction layer for list_databases");
            return database_client.list_databases().await.map_err(|e| e.into());
        } else {
            Err("No database client available".into())
        }
    }

    /// List users (database-specific implementation)
    pub async fn list_users(&mut self) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        debug!("[Database::list_users] Listing database users");

        if let Some(ref database_client) = self.database_client {
            debug!("Using database abstraction layer for list_users");

            let connection_info = database_client.get_connection_info();

            if connection_info.database_type.is_file_based() {
                // File-based engines have no users concept
                Err(format!(
                    "{} is file-based and has no user accounts (access control is the file system's)",
                    connection_info.database_type
                )
                .into())
            } else {
                match connection_info.database_type {
                    dbcrust_core::database::DatabaseType::MySQL => self
                        .execute_query(
                            "SELECT User, Host, account_locked FROM mysql.user ORDER BY User",
                        )
                        .await
                        .map_err(|e| format!("Error listing MySQL users: {e}").into()),
                    dbcrust_core::database::DatabaseType::PostgreSQL => self
                        .execute_query(
                            "SELECT usename, usesuper, usecreatedb FROM pg_user ORDER BY usename",
                        )
                        .await
                        .map_err(|e| format!("Error listing PostgreSQL users: {e}").into()),
                    dbcrust_core::database::DatabaseType::Oracle => self
                        .catalogue_rows(
                            "SELECT username, TO_CHAR(created, 'YYYY-MM-DD') AS created, \
                             oracle_maintained FROM all_users ORDER BY username",
                        )
                        .await
                        .map_err(|e| format!("Error listing Oracle users: {e}").into()),
                    dbcrust_core::database::DatabaseType::SqlServer => self
                        .execute_query(
                            "SELECT name, type_desc AS type, is_disabled \
                             FROM sys.server_principals \
                             WHERE type IN ('S', 'U', 'G') AND name NOT LIKE '##%' \
                             ORDER BY name",
                        )
                        .await
                        .map_err(|e| format!("Error listing SQL Server logins: {e}").into()),
                    _ => Err(unsupported_for("\\du", &connection_info.database_type)),
                }
            }
        } else {
            Err("No database client available".into())
        }
    }

    /// List indexes (primarily for SQLite)
    pub async fn list_indexes(
        &mut self,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        debug!("[Database::list_indexes] Listing database indexes");

        // Try using the new database abstraction layer first
        if let Some(ref database_client) = self.database_client {
            debug!("Using database abstraction layer for list_indexes");

            let connection_info = database_client.get_connection_info();

            if connection_info.database_type == dbcrust_core::database::DatabaseType::DuckDB {
                let query = r#"
                    SELECT
                        index_name AS "Index Name",
                        table_name AS "Table",
                        CASE WHEN is_unique THEN 'UNIQUE' ELSE 'NON-UNIQUE' END AS "Type"
                    FROM duckdb_indexes()
                    WHERE database_name = current_database()
                    ORDER BY table_name, index_name
                "#;
                return self
                    .catalogue_rows(query)
                    .await
                    .map_err(|e| format!("Error listing DuckDB indexes: {e}").into());
            } else if connection_info.database_type.is_file_based() {
                let query = r#"
                    SELECT
                        name as 'Index Name',
                        tbl_name as 'Table',
                        CASE
                            WHEN "unique" = 1 THEN 'UNIQUE'
                            ELSE 'NON-UNIQUE'
                        END as 'Type'
                    FROM sqlite_master
                    WHERE type = 'index'
                      AND name NOT LIKE 'sqlite_%'
                    ORDER BY tbl_name, name
                "#;
                match self.catalogue_rows(query).await {
                    Ok(results) => return Ok(results),
                    Err(e) => return Err(format!("Error listing SQLite indexes: {e}").into()),
                }
            } else {
                match connection_info.database_type {
                    dbcrust_core::database::DatabaseType::MySQL => {
                        return self
                            .catalogue_rows(
                                "SELECT table_name AS `Table`, index_name AS `Index`, \
                                 GROUP_CONCAT(column_name ORDER BY seq_in_index) AS `Columns`, \
                                 CASE WHEN index_name = 'PRIMARY' THEN 'PRIMARY KEY' \
                                      WHEN MIN(non_unique) = 0 THEN 'UNIQUE' \
                                      ELSE 'NON-UNIQUE' END AS `Kind` \
                                 FROM information_schema.statistics \
                                 WHERE table_schema = DATABASE() \
                                 GROUP BY table_name, index_name \
                                 ORDER BY table_name, index_name",
                            )
                            .await
                            .map_err(|e| format!("Error listing MySQL indexes: {e}").into());
                    }
                    dbcrust_core::database::DatabaseType::PostgreSQL => {
                        return Ok(vec![
                            vec!["Note".to_string()],
                            vec!["Use PostgreSQL's \\di command or".to_string()],
                            vec!["Query pg_indexes system view".to_string()],
                        ]);
                    }
                    dbcrust_core::database::DatabaseType::Oracle => {
                        return self
                            .catalogue_rows(
                                "SELECT table_name, index_name, uniqueness FROM all_indexes \
                                 WHERE owner = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') \
                                 AND index_type <> 'LOB' ORDER BY table_name, index_name",
                            )
                            .await
                            .map_err(|e| format!("Error listing Oracle indexes: {e}").into());
                    }
                    dbcrust_core::database::DatabaseType::SqlServer => {
                        return self
                            .catalogue_rows(
                                "SELECT s.name AS [Schema], t.name AS [Table], i.name AS [Index], \
                                 i.type_desc AS [Type], \
                                 CASE WHEN i.is_primary_key = 1 THEN 'PRIMARY KEY' \
                                      WHEN i.is_unique = 1 THEN 'UNIQUE' ELSE 'NON-UNIQUE' END AS [Kind] \
                                 FROM sys.indexes AS i \
                                 JOIN sys.tables AS t ON t.object_id = i.object_id \
                                 JOIN sys.schemas AS s ON s.schema_id = t.schema_id \
                                 WHERE i.type > 0 AND t.is_ms_shipped = 0 \
                                 ORDER BY s.name, t.name, i.name",
                            )
                            .await
                            .map_err(|e| format!("Error listing SQL Server indexes: {e}").into());
                    }
                    _ => {
                        return Err(unsupported_for("\\di", &connection_info.database_type));
                    }
                }
            }
        }

        // Default response for when database abstraction layer is not available
        Ok(vec![
            vec!["Note".to_string()],
            vec!["Index listing not available for this database type".to_string()],
        ])
    }

    /// A catalogue query (`\di`, `\pragmas`): run on the client as it is. It
    /// is not a statement of the user's, so the automatic LIMIT, `--max-rows`
    /// and EXPLAIN mode never touch it.
    async fn catalogue_rows(
        &self,
        sql: &str,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        match self.database_client {
            Some(ref client) => Ok(client.execute_query(sql).await?),
            None => Err("No database client available".into()),
        }
    }

    /// List pragmas (SQLite-specific)
    pub async fn list_pragmas(
        &mut self,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        debug!("[Database::list_pragmas] Listing database pragmas");

        // Try using the new database abstraction layer first
        if let Some(ref database_client) = self.database_client {
            debug!("Using database abstraction layer for list_pragmas");

            let connection_info = database_client.get_connection_info();

            match connection_info.database_type {
                dbcrust_core::database::DatabaseType::SQLite => {
                    // Get common SQLite pragma values
                    let mut results = Vec::new();
                    results.push(vec!["Pragma".to_string(), "Value".to_string()]);

                    let pragmas = vec![
                        "PRAGMA journal_mode",
                        "PRAGMA synchronous",
                        "PRAGMA cache_size",
                        "PRAGMA foreign_keys",
                        "PRAGMA auto_vacuum",
                        "PRAGMA encoding",
                        "PRAGMA page_size",
                        "PRAGMA temp_store",
                        "PRAGMA locking_mode",
                        "PRAGMA wal_autocheckpoint",
                    ];

                    for pragma in pragmas {
                        match self.catalogue_rows(pragma).await {
                            Ok(pragma_results) => {
                                if pragma_results.len() > 1 && !pragma_results[1].is_empty() {
                                    let pragma_name = pragma.replace("PRAGMA ", "");
                                    let value = &pragma_results[1][0];
                                    results.push(vec![pragma_name, value.clone()]);
                                }
                            }
                            Err(_) => {
                                // Skip pragmas that fail
                            }
                        }
                    }

                    return Ok(results);
                }
                _ => {
                    return Err(only_for("SQLite", &connection_info.database_type));
                }
            }
        }

        // Default response for when database abstraction layer is not available
        Err("No database client available".into())
    }

    /// List MongoDB collections
    pub async fn list_collections(
        &mut self,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        debug!("[Database::list_collections] Listing MongoDB collections");

        if let Some(ref database_client) = self.database_client {
            let connection_info = database_client.get_connection_info();

            match connection_info.database_type {
                dbcrust_core::database::DatabaseType::MongoDB => {
                    mongo_collection_rows(database_client.get_metadata_provider())
                        .await
                        .map_err(|e| format!("Error listing MongoDB collections: {e}").into())
                }
                _ => Err(only_for("MongoDB", &connection_info.database_type)),
            }
        } else {
            Err("No database client available".into())
        }
    }

    /// The limit of each completion lookup (`metadata_timeout_seconds`).
    pub fn completion_metadata_limit(&self) -> std::time::Duration {
        self.metadata_timeout
    }

    /// Put a fake client with short metadata limits into a database built by
    /// [`Database::new_for_test`]. Tests only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn install_client_for_test(
        &mut self,
        client: Box<dyn DatabaseClient>,
        completion_limit: std::time::Duration,
        explicit_limit: std::time::Duration,
    ) {
        self.database_client = Some(client);
        self.metadata_timeout = completion_limit;
        self.explicit_metadata_timeout = explicit_limit;
    }

    /// The connection's metadata provider for what the user asked for
    /// explicitly (`\d`, `\dt`, the schema browser): each request gets
    /// `max(metadata_timeout_seconds, 60 s)`. Prefer it over
    /// `get_database_client().get_metadata_provider()`, which waits forever.
    pub fn metadata_provider(&self) -> Option<TimedMetadata<'_>> {
        self.database_client.as_ref().map(|client| {
            TimedMetadata::new(
                client.get_metadata_provider(),
                self.explicit_metadata_timeout,
            )
        })
    }

    /// Like [`Database::metadata_provider`], for background lookups that must
    /// not hold up typing (completion): each request gets exactly the
    /// configured `metadata_timeout_seconds`.
    pub fn completion_metadata_provider(&self) -> Option<TimedMetadata<'_>> {
        self.database_client
            .as_ref()
            .map(|client| TimedMetadata::new(client.get_metadata_provider(), self.metadata_timeout))
    }

    /// Describe MongoDB collection
    pub async fn describe_collection(
        &mut self,
        collection_name: &str,
    ) -> std::result::Result<crate::db::TableDetails, Box<dyn StdError>> {
        debug!(
            "[Database::describe_collection] Describing MongoDB collection: {}",
            collection_name
        );

        if let Some(ref database_client) = self.database_client {
            let connection_info = database_client.get_connection_info();

            match connection_info.database_type {
                dbcrust_core::database::DatabaseType::MongoDB => {
                    // Get collection metadata from MongoDB
                    TimedMetadata::new(
                        database_client.get_metadata_provider(),
                        self.explicit_metadata_timeout,
                    )
                    .get_table_details(collection_name, None)
                    .await
                    .map_err(|e| format!("Error describing MongoDB collection: {e}").into())
                }
                _ => Err(only_for("MongoDB", &connection_info.database_type)),
            }
        } else {
            Err("No database client available".into())
        }
    }

    /// List MongoDB indexes
    pub async fn list_mongo_indexes(
        &mut self,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        debug!("[Database::list_mongo_indexes] Listing MongoDB indexes");

        if let Some(ref database_client) = self.database_client {
            let connection_info = database_client.get_connection_info();

            match connection_info.database_type {
                dbcrust_core::database::DatabaseType::MongoDB => {
                    mongo_index_rows(database_client.get_metadata_provider())
                        .await
                        .map_err(|e| format!("Error listing MongoDB indexes: {e}").into())
                }
                _ => Err(only_for("MongoDB", &connection_info.database_type)),
            }
        } else {
            Err("No database client available".into())
        }
    }

    /// Create a MongoDB index on one field (`\cmi <collection> <field>
    /// [desc|text|hash]`) and return its name. Refused in read-only mode.
    pub async fn create_mongo_index(
        &mut self,
        collection: &str,
        field: &str,
        index_type: Option<&str>,
    ) -> std::result::Result<String, Box<dyn StdError>> {
        debug!(
            "[Database::create_mongo_index] Creating MongoDB index on {}.{}",
            collection, field
        );
        if self.is_read_only() {
            return Err("read-only mode: index creation is disabled".into());
        }
        let Some(ref database_client) = self.database_client else {
            return Err("No database client available".into());
        };
        if database_client.get_connection_info().database_type
            != dbcrust_core::database::DatabaseType::MongoDB
        {
            return Err(only_for(
                "MongoDB",
                &database_client.get_connection_info().database_type,
            ));
        }
        Ok(database_client
            .create_field_index(collection, field, index_type)
            .await?)
    }

    /// Drop a MongoDB index by name (`\ddmi <collection> <index>`). Refused
    /// in read-only mode.
    pub async fn drop_mongo_index(
        &mut self,
        collection: &str,
        index_name: &str,
    ) -> std::result::Result<(), Box<dyn StdError>> {
        debug!(
            "[Database::drop_mongo_index] Dropping MongoDB index {} from {}",
            index_name, collection
        );
        if self.is_read_only() {
            return Err("read-only mode: index removal is disabled".into());
        }
        let Some(ref database_client) = self.database_client else {
            return Err("No database client available".into());
        };
        if database_client.get_connection_info().database_type
            != dbcrust_core::database::DatabaseType::MongoDB
        {
            return Err(only_for(
                "MongoDB",
                &database_client.get_connection_info().database_type,
            ));
        }
        Ok(database_client.drop_index(collection, index_name).await?)
    }

    /// Get MongoDB database statistics
    pub async fn mongo_stats(
        &mut self,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        debug!("[Database::mongo_stats] Getting MongoDB database statistics");

        if let Some(ref database_client) = self.database_client {
            let connection_info = database_client.get_connection_info();

            match connection_info.database_type {
                dbcrust_core::database::DatabaseType::MongoDB => {
                    // Get database statistics using MongoDB command
                    let query = "db.runCommand({ dbStats: 1 })";

                    self.catalogue_rows(query)
                        .await
                        .map_err(|e| format!("Error getting MongoDB stats: {e}").into())
                }
                _ => Err(only_for("MongoDB", &connection_info.database_type)),
            }
        } else {
            Err("No database client available".into())
        }
    }

    /// Execute MongoDB find query
    pub async fn mongo_find(
        &mut self,
        collection: &str,
        filter: Option<&str>,
        projection: Option<&str>,
        limit: Option<i64>,
    ) -> std::result::Result<QueryResultsWithInfo, Box<dyn StdError>> {
        debug!(
            "[Database::mongo_find] Executing MongoDB find on collection: {}",
            collection
        );

        if let Some(ref database_client) = self.database_client {
            let connection_info = database_client.get_connection_info();

            match connection_info.database_type {
                dbcrust_core::database::DatabaseType::MongoDB => {
                    let query = mongo_find_command(collection, filter, projection, limit)?;

                    // With the NULL mask: a BSON null stays `null` in -o json
                    self.execute_query_with_interrupt_and_info(
                        &query,
                        &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    )
                    .await
                }
                _ => Err(only_for("MongoDB", &connection_info.database_type)),
            }
        } else {
            Err("No database client available".into())
        }
    }

    /// Execute MongoDB aggregation pipeline
    pub async fn mongo_aggregate(
        &mut self,
        collection: &str,
        pipeline: &str,
    ) -> std::result::Result<QueryResultsWithInfo, Box<dyn StdError>> {
        debug!(
            "[Database::mongo_aggregate] Executing MongoDB aggregation on collection: {}",
            collection
        );

        if let Some(ref database_client) = self.database_client {
            let connection_info = database_client.get_connection_info();

            match connection_info.database_type {
                dbcrust_core::database::DatabaseType::MongoDB => {
                    // Execute aggregation pipeline
                    let query = format!("db.{collection}.aggregate({pipeline})");

                    self.execute_query_with_interrupt_and_info(
                        &query,
                        &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    )
                    .await
                }
                _ => Err(only_for("MongoDB", &connection_info.database_type)),
            }
        } else {
            Err("No database client available".into())
        }
    }

    /// Execute MongoDB text search
    pub async fn mongo_text_search(
        &mut self,
        collection: &str,
        search_term: &str,
    ) -> std::result::Result<QueryResultsWithInfo, Box<dyn StdError>> {
        debug!(
            "[Database::mongo_text_search] Executing text search on collection: {}",
            collection
        );
        if let Some(ref database_client) = self.database_client {
            let connection_info = database_client.get_connection_info();
            match connection_info.database_type {
                dbcrust_core::database::DatabaseType::MongoDB => {
                    // Execute MongoDB text search using $text operator
                    // The term goes through a JSON serializer: quotes and
                    // backslashes in it must not change the filter.
                    let filter = serde_json::json!({ "$text": { "$search": search_term } });
                    self.mongo_find(collection, Some(&filter.to_string()), None, Some(10))
                        .await
                        .map_err(|e| format!("Error executing text search: {e}").into())
                }
                _ => Err(only_for("MongoDB", &connection_info.database_type)),
            }
        } else {
            Err("No database client available".into())
        }
    }

    pub fn get_current_db(&self) -> String {
        if let Some(ref client) = self.database_client {
            client.get_current_database()
        } else {
            "unknown".to_string()
        }
    }

    pub fn get_username(&self) -> String {
        if let Some(ref client) = self.database_client {
            client
                .get_connection_info()
                .username
                .clone()
                .unwrap_or_else(|| "unknown".to_string())
        } else {
            "unknown".to_string()
        }
    }

    pub fn get_host(&self) -> String {
        if let Some(ref client) = self.database_client {
            client
                .get_connection_info()
                .host
                .clone()
                .unwrap_or_else(|| "unknown".to_string())
        } else {
            "unknown".to_string()
        }
    }

    pub fn get_port(&self) -> u16 {
        if let Some(ref client) = self.database_client {
            client.get_connection_info().port.unwrap_or(0)
        } else {
            0
        }
    }

    pub fn get_database_client(&self) -> Option<&dyn DatabaseClient> {
        self.database_client.as_deref()
    }

    pub async fn is_connected(&self) -> bool {
        if let Some(ref client) = self.database_client {
            client.is_connected().await
        } else {
            false
        }
    }

    /// Check if we have a valid database connection
    /// This is used by completion system to determine if metadata queries are possible
    pub fn has_database_connection(&self) -> bool {
        self.database_client.is_some()
    }

    /// Check if this is a test database instance (used by completion system for mock data)
    /// This is separate from has_database_connection to cleanly separate test vs production logic
    pub fn is_test_instance(&self) -> bool {
        // Test instances have no database client (created with new_for_test)
        self.database_client.is_none()
    }

    /// Get the current connection information
    /// The `--read-only` statement guard for this connection: InfluxDB is judged
    /// in the language its connection speaks (InfluxQL, Flux or SQL), every
    /// other engine by its engine-wide classifier.
    fn check_read_only_query(
        &self,
        query: &str,
    ) -> std::result::Result<(), dbcrust_core::safety::ReadOnlyViolation> {
        let database_type = self.get_database_type();
        if database_type == dbcrust_core::database::DatabaseType::InfluxDB
            && let Some(info) = self.get_connection_info()
        {
            return dbcrust_core::safety::check_influxdb_read_only(
                query,
                dbcrust_core::database::InfluxLanguage::from_options(&info.options),
            );
        }
        dbcrust_core::safety::check_read_only(query, &database_type)
    }

    /// EXPLAIN mode explains `SELECT`/`WITH`; any other statement used to fall
    /// through and run, so an `UPDATE` typed in that mode changed data although
    /// the user believed it was only being explained. A statement that cannot
    /// be explained and is not a read is refused; reads (`SHOW`, `PRAGMA`,
    /// engine commands) run as they are.
    fn refuse_unexplainable_write(
        &self,
        query: &str,
    ) -> std::result::Result<(), Box<dyn StdError>> {
        if self.explain_active()
            && !is_query_explainable(query)
            && !is_harmless_unexplainable(query, &self.get_database_type())
            && self.check_read_only_query(query).is_err()
        {
            return Err(
                "EXPLAIN mode is on and this statement cannot be explained, so it was not run; turn the mode off with \\e to run it"
                    .into(),
            );
        }
        Ok(())
    }

    pub fn get_connection_info(&self) -> Option<&dbcrust_core::database::ConnectionInfo> {
        // Check override first (for Vault connections), then fall back to database client
        if let Some(ref override_info) = self.connection_info_override {
            Some(override_info)
        } else {
            self.database_client
                .as_ref()
                .map(|client| client.get_connection_info())
        }
    }

    /// Get the current database type
    pub fn get_database_type(&self) -> DatabaseType {
        self.get_connection_info()
            .map(|info| info.database_type.clone())
            .unwrap_or(DatabaseType::PostgreSQL)
    }

    /// Set or override the connection information for this database
    /// This is useful for cases like Vault connections where the connection info
    /// needs to be set after database creation
    pub fn set_connection_info_override(
        &mut self,
        connection_info: dbcrust_core::database::ConnectionInfo,
    ) {
        self.connection_info_override = Some(connection_info);
    }

    pub async fn list_tables(
        &mut self,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        // Use the new database abstraction layer
        if let Some(ref database_client) = self.database_client {
            let provider = TimedMetadata::new(
                database_client.get_metadata_provider(),
                self.explicit_metadata_timeout,
            );
            let tables = provider.get_tables(None).await?;

            let mut results = Vec::new();
            // Add header row
            results.push(vec![
                "Schema".to_string(),
                "Name".to_string(),
                "Type".to_string(),
                "Owner".to_string(),
            ]);

            // Add table/collection rows. Providers may qualify objects outside
            // the default schema (for example `analytics.orders` in PostgreSQL).
            // Engines whose objects are not all tables (Redis key types)
            // name each one's kind; an engine that says nothing keeps the
            // "table"/"collection" labels below
            let kinds = provider.get_table_kinds(&tables).await.unwrap_or_default();

            // MySQL and ClickHouse: a typed `USE name` moves the session
            // without telling the client, so the server is asked which database
            // is current (the same answer `\d` gives), falling back to the
            // client's own idea of it
            let live_database = match database_client.get_connection_info().database_type {
                dbcrust_core::database::DatabaseType::MySQL => {
                    current_database_from(&**database_client, "SELECT DATABASE()").await
                }
                dbcrust_core::database::DatabaseType::ClickHouse => {
                    current_database_from(&**database_client, "SELECT currentDatabase()").await
                }
                _ => None,
            };

            for table_reference in tables {
                let conn_info = database_client.get_connection_info();
                let (explicit_schema, table) = if matches!(
                    conn_info.database_type,
                    dbcrust_core::database::DatabaseType::PostgreSQL
                        | dbcrust_core::database::DatabaseType::SqlServer
                        | dbcrust_core::database::DatabaseType::Redshift
                        | dbcrust_core::database::DatabaseType::Oracle
                ) {
                    metadata_table_parts(&table_reference, &conn_info.database_type)
                } else if matches!(
                    conn_info.database_type,
                    dbcrust_core::database::DatabaseType::Redis
                        | dbcrust_core::database::DatabaseType::S3
                        | dbcrust_core::database::DatabaseType::DynamoDB
                        | dbcrust_core::database::DatabaseType::CloudWatchLogs
                ) {
                    // A key name is not an identifier: keep quotes and brackets
                    (None, table_reference.clone())
                } else {
                    (None, unquote_metadata_identifier(&table_reference))
                };
                let schema_name =
                    if conn_info.database_type == dbcrust_core::database::DatabaseType::MongoDB {
                        "".to_string() // MongoDB doesn't have schemas
                    } else {
                        explicit_schema.unwrap_or_else(|| {
                            // MySQL and ClickHouse keep their tables in
                            // databases: the current one, not `main`/`default`
                            if matches!(
                                conn_info.database_type,
                                dbcrust_core::database::DatabaseType::MySQL
                                    | dbcrust_core::database::DatabaseType::ClickHouse
                            ) {
                                return live_database
                                    .clone()
                                    .unwrap_or_else(|| database_client.get_current_database());
                            }
                            provider
                                .default_schema()
                                .unwrap_or_else(|| "main".to_string())
                        })
                    };

                let object_type = if let Some(kind) = kinds.get(&table_reference) {
                    kind.clone()
                } else if conn_info.database_type == dbcrust_core::database::DatabaseType::MongoDB {
                    "collection".to_string()
                } else if matches!(
                    conn_info.database_type,
                    dbcrust_core::database::DatabaseType::Redis
                        | dbcrust_core::database::DatabaseType::S3
                ) {
                    "key".to_string()
                } else {
                    "table".to_string()
                };

                results.push(vec![schema_name, table, object_type, self.get_username()]);
            }

            Ok(results)
        } else {
            Err("No database client available".into())
        }
    }

    pub async fn execute_query(
        &mut self,
        query: &str,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        self.execute_query_with_interrupt(
            query,
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
    }

    /// Execute a query preserving per-cell NULL-ness (for structured
    /// consumers like the GUI). Shares the read-only guard, explain mode,
    /// and auto-LIMIT with the display path, but never runs interactive
    /// column selection.
    pub async fn execute_query_structured(
        &mut self,
        query: &str,
    ) -> std::result::Result<dbcrust_core::database::StructuredQueryResult, Box<dyn StdError>> {
        if self.read_only {
            self.check_read_only_query(query)?;
        }

        self.refuse_unexplainable_write(query)?;
        if self.explain_active() && is_query_explainable(query) {
            let results = self.execute_explain_query(query).await?;
            return Ok(dbcrust_core::database::StructuredQueryResult::from_display_rows(results));
        }

        self.structured_cut = None;
        if let Some(ref database_client) = self.database_client {
            let query_with_limit = self.maybe_add_limit(query);
            // Oracle text is never rewritten: the engine is told what to keep,
            // and the probe row is cut here
            let mut keep = None;
            if self.get_database_type() == dbcrust_core::database::DatabaseType::Oracle {
                keep = self.cut_on_read(query);
                database_client.prepare_result(dbcrust_core::database::ResultRequest {
                    rows: self.default_limit,
                    machine: false,
                    keep,
                    explicit: self.explicit_row_limit,
                });
            }
            let (mut result, engine_cut) = database_client
                .execute_query_structured_cut(&query_with_limit)
                .await?;
            match keep {
                Some(keep) if result.rows.len() > keep => {
                    result.rows.truncate(keep);
                    self.structured_cut = Some(keep);
                }
                _ if engine_cut => self.structured_cut = Some(result.rows.len()),
                _ => {}
            }
            Ok(result)
        } else {
            Err("No database client available".into())
        }
    }

    /// The rows to keep of a result whose text got no `LIMIT`, or `None` to
    /// keep them all.
    fn cut_on_read(&self, query: &str) -> Option<usize> {
        let db_type = self.get_database_type();
        // An explicit `--max-rows N` bounds every result: whatever the text
        // was not rewritten for (a grouped `count(`, `WITH …`, PartiQL, a
        // LIMIT of the statement's own) is cut on the rows. Oracle has no
        // LIMIT clause: the word is a name there
        let explicit = self.explicit_row_limit
            && (db_type == dbcrust_core::database::DatabaseType::Oracle || !has_own_limit(query));
        (self.default_limit > 0
            && self.default_limit < PROBE_LIMIT_CEILING
            && (explicit || cut_on_the_rows(&db_type, query)))
        .then_some(self.default_limit)
    }

    /// The rows kept of the last [`Self::execute_query_structured`] result,
    /// when there were more: Oracle cuts while reading instead of adding a
    /// `LIMIT` to the text.
    pub fn structured_cut(&self) -> Option<usize> {
        self.structured_cut
    }

    /// Test query execution without side effects (for validating named queries before saving)
    pub async fn test_query_execution(
        &mut self,
        query: &str,
    ) -> std::result::Result<(), Box<dyn StdError>> {
        if let Some(ref database_client) = self.database_client {
            // For file-based databases (SQLite), we can't use transactions in the same way
            // so we'll just do a basic validation query execution
            database_client
                .test_query(query)
                .await
                .map_err(|e| e.into())
        } else {
            Err("No database client available".into())
        }
    }

    pub async fn execute_query_with_info(
        &mut self,
        query: &str,
    ) -> std::result::Result<QueryResultsWithInfo, Box<dyn StdError>> {
        self.execute_query_with_interrupt_and_info(
            query,
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
    }

    pub async fn execute_query_with_info_no_column_selection(
        &mut self,
        query: &str,
    ) -> std::result::Result<QueryResultsWithInfo, Box<dyn StdError>> {
        // Temporarily disable column selection
        let original_cs_mode = self.column_select_mode;
        let original_threshold = self.column_selection_threshold;

        self.column_select_mode = false;
        self.column_selection_threshold = usize::MAX; // Effectively disable auto-triggering

        let result = self
            .execute_query_with_interrupt_and_info(
                query,
                &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await;

        // Restore original settings
        self.column_select_mode = original_cs_mode;
        self.column_selection_threshold = original_threshold;

        result
    }

    pub async fn execute_query_with_interrupt(
        &mut self,
        query: &str,
        interrupt_flag: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        // Use the new method that returns metadata and extract just the data
        match self
            .execute_query_with_interrupt_and_info(query, interrupt_flag)
            .await
        {
            Ok(results_with_info) => Ok(results_with_info.data),
            Err(e) => Err(e),
        }
    }

    /// Like [`Database::execute_query_with_interrupt`], but with interactive
    /// column selection fully disabled (both the explicit mode and the
    /// auto-enable threshold) while preserving the interrupt flag. For
    /// non-interactive callers like the AI agent, which must never raise an
    /// `inquire` prompt mid-query (it would hang a background thread, and is wrong
    /// during an autonomous investigation in the REPL too).
    pub async fn execute_query_with_interrupt_no_column_selection(
        &mut self,
        query: &str,
        interrupt_flag: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        let original_cs_mode = self.column_select_mode;
        let original_threshold = self.column_selection_threshold;
        self.column_select_mode = false;
        self.column_selection_threshold = usize::MAX; // disable auto-triggering

        let result = self
            .execute_query_with_interrupt(query, interrupt_flag)
            .await;

        self.column_select_mode = original_cs_mode;
        self.column_selection_threshold = original_threshold;
        result
    }

    pub async fn execute_query_with_interrupt_and_info(
        &mut self,
        query: &str,
        interrupt_flag: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::result::Result<QueryResultsWithInfo, Box<dyn StdError>> {
        // --read-only guard: this is the single choke point every execution
        // path funnels through (-c/-f/stdin, REPL, named queries, AI run_sql,
        // Python API)
        if self.read_only {
            self.check_read_only_query(query)?;
        }

        // Check if we should EXPLAIN this query (applies to all database types)
        self.refuse_unexplainable_write(query)?;
        if self.explain_active() && is_query_explainable(query) {
            debug!("EXPLAIN mode is enabled, executing EXPLAIN query");

            // Check if TUI mode is enabled (PostgreSQL only for now) and the
            // front end has a plan viewer
            if self.explain_tui_mode
                && self.get_database_type() == DatabaseType::PostgreSQL
                && let Some(ui) = self.frontend_mode.terminal_ui()
                && ui.has_plan_viewer()
            {
                debug!("TUI mode is enabled, launching visualizer");
                return self.execute_explain_with_tui(ui, query).await;
            }

            let results = self.execute_explain_query(query).await?;
            return Ok(QueryResultsWithInfo::plain(results));
        }

        // Use new database abstraction layer
        if let Some(ref database_client) = self.database_client {
            debug!("Using database abstraction layer for execute_query");
            let query_with_limit = self.maybe_add_limit(query);
            debug!("[database_client] Original query: {}", query);
            debug!("[database_client] Query with limit: {}", query_with_limit);
            // When the automatic limit applied, ask for one row more: seeing
            // it is how we know the result was cut. The extra row is dropped
            // below, so the rows returned are exactly the limit's. A limit too
            // large to add one to (or for the engine to take) is no limit.
            let auto_limit = probe_limit(self.default_limit, query_with_limit != query);
            let query_to_run = match auto_limit {
                Some(limit) => {
                    add_engine_default_limit(&self.get_database_type(), query, limit + 1)
                }
                None => query_with_limit,
            };
            // A trailing clause the text cannot take a LIMIT after (FETCH FIRST,
            // FOR UPDATE, ClickHouse FORMAT/SETTINGS) is not rewritten; the cut
            // is made on the rows instead, with the same one-row probe
            let client_cut = auto_limit
                .is_none()
                .then(|| self.cut_on_read(query))
                .flatten();
            // What the engine may do with its own limits: a program reads
            // complete cells, and `--max-rows 0` (or a larger limit) is asked
            // for all of them
            database_client.prepare_result(dbcrust_core::database::ResultRequest {
                rows: self.default_limit,
                machine: self.frontend_mode == FrontendMode::Library
                    || matches!(
                        self.output_format(),
                        dbcrust_core::output_format::OutputFormat::Json
                            | dbcrust_core::output_format::OutputFormat::Jsonl
                            | dbcrust_core::output_format::OutputFormat::Csv
                    ),
                keep: client_cut,
                explicit: self.explicit_row_limit,
            });
            let run = database_client.execute_query_display(&query_to_run);
            let grace = database_client.timeout_grace(&query_to_run);
            let DisplayRows {
                rows: mut results,
                nulls,
                empty_columns,
                cut: engine_cut,
            } = match dbcrust_core::database::query_timeout()
                .and_then(|limit| backstop(limit, grace).map(|total| (limit, total)))
            {
                Some((limit, total)) => match tokio::time::timeout(total, run).await {
                    Ok(result) => result?,
                    Err(_) => {
                        return Err(Box::new(dbcrust_core::database::DatabaseError::Timeout(
                            format!(
                                "query timed out after {}s; the server may still be running it, \
                                 and a write may still commit",
                                limit.as_secs()
                            ),
                        )));
                    }
                },
                // no timeout, or one too long to count (saturated: never fires)
                None => run.await?,
            };
            // the engine's own ceiling cutting the result counts like ours
            let mut more_rows = engine_cut;
            if let Some(limit) = auto_limit
                && results.len() > limit + 1
            {
                results.truncate(limit + 1);
                more_rows = true;
            }
            if let Some(limit) = client_cut
                && results.len() > limit + 1
            {
                results.truncate(limit + 1);
                more_rows = true;
            }
            let mut with_info =
                self.apply_column_selection_if_needed_with_info(results, interrupt_flag)?;
            with_info.more_rows = more_rows;
            with_info.empty_columns = empty_columns;
            // Column selection rewrites the columns the mask indexes: only
            // an untouched result keeps its NULL information
            if with_info.column_info.is_none() {
                with_info.nulls = nulls;
            }
            Ok(with_info)
        } else {
            Err("No database client available".into())
        }
    }

    fn apply_column_selection_if_needed_with_info(
        &mut self,
        results: Vec<Vec<String>>,
        interrupt_flag: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::result::Result<QueryResultsWithInfo, Box<dyn StdError>> {
        if results.is_empty() {
            return Ok(QueryResultsWithInfo::plain(results));
        }

        let column_count = results[0].len();

        // Check if we should apply column selection
        let should_apply = self.frontend_mode.terminal_ui().is_some()
            && (self.column_select_mode || self.should_auto_enable_column_selection(column_count));

        if should_apply {
            debug!(
                "Applying column selection: cs_mode={}, columns={}, threshold={}",
                self.column_select_mode, column_count, self.column_selection_threshold
            );
            match self.interactive_column_selection_with_info(&results, interrupt_flag) {
                Ok(results_with_info) => Ok(results_with_info),
                Err(e) if e.to_string().contains("Column selection aborted") => {
                    // Re-throw the abort error to propagate it up
                    Err(e)
                }
                Err(e) => {
                    // For other errors, log and return original results
                    debug!("Column selection error: {e}");
                    Ok(QueryResultsWithInfo::plain(results))
                }
            }
        } else {
            Ok(QueryResultsWithInfo::plain(results))
        }
    }

    /// Execute an EXPLAIN query and display in the TUI visualizer
    async fn execute_explain_with_tui(
        &mut self,
        ui: &dyn TerminalUi,
        query: &str,
    ) -> std::result::Result<QueryResultsWithInfo, Box<dyn StdError>> {
        if let Some(ref database_client) = self.database_client {
            debug!("Executing EXPLAIN with TUI visualizer");

            // Get the raw JSON plan
            let raw_results = database_client.explain_query_raw(query).await?;

            // Parse the JSON from results
            if raw_results.len() > 1 && !raw_results[1].is_empty() {
                let json_str = &raw_results[1][0];

                // Store for \ecopy
                self.last_json_plan = Some(json_str.clone());

                // Parse the JSON
                let plan_json: serde_json::Value = serde_json::from_str(json_str)
                    .map_err(|e| format!("Failed to parse EXPLAIN JSON: {e}"))?;

                // Run the TUI visualizer
                match ui.show_plan(&plan_json) {
                    Ok(_) => {
                        // TUI exited normally, return empty result to indicate success
                        Ok(QueryResultsWithInfo::plain(vec![vec![
                            "Plan visualizer closed.".to_string(),
                        ]]))
                    }
                    Err(e) => {
                        // TUI failed, fall back to formatted output
                        eprintln!("TUI error: {e}. Falling back to text output.");
                        let results = database_client.explain_query(query).await?;
                        Ok(QueryResultsWithInfo::plain(results))
                    }
                }
            } else {
                Err("No EXPLAIN output received".into())
            }
        } else {
            Err("No database client available".into())
        }
    }

    pub async fn execute_explain_query(
        &mut self,
        query: &str,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        // Use new database abstraction layer for EXPLAIN queries
        if let Some(ref database_client) = self.database_client {
            debug!("Using database abstraction layer for execute_explain_query");

            // First get the raw JSON plan for \ecopy
            match database_client.explain_query_raw(query).await {
                Ok(raw_results) => {
                    // Store the raw JSON plan for \ecopy command
                    if raw_results.len() > 1 && !raw_results[1].is_empty() {
                        let json_plan = &raw_results[1][0]; // First data row, first column contains JSON
                        self.last_json_plan = Some(json_plan.clone());
                        debug!(
                            "Stored JSON plan for \\ecopy ({} characters)",
                            json_plan.len()
                        );
                    } else {
                        debug!("No JSON plan data found in raw results");
                    }
                }
                Err(e) => {
                    debug!("Failed to get raw JSON plan: {e}");
                    // Continue with formatted query even if raw JSON fails
                }
            }

            return database_client
                .explain_query(query)
                .await
                .map(|rows| self.plan_for_output(rows))
                .map_err(|e| e.into());
        } else {
            Err("No database client available".into())
        }
    }

    /// The plan as the terminal shows it (colours, emoji, grade) only when it
    /// is read on a terminal; a pipe, a file or an embedding program gets
    /// plain text.
    fn plan_for_output(&self, rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
        use std::io::IsTerminal;
        if self.frontend_mode == FrontendMode::Cli && std::io::stdout().is_terminal() {
            rows
        } else {
            dbcrust_core::performance_analyzer::plain_plan_rows(&rows)
        }
    }

    pub async fn execute_explain_query_raw(
        &mut self,
        query: &str,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        // Use new database abstraction layer for raw EXPLAIN queries
        if let Some(ref database_client) = self.database_client {
            debug!("Using database abstraction layer for execute_explain_query_raw");
            return database_client
                .explain_query_raw(query)
                .await
                .map_err(|e| e.into());
        } else {
            Err("No database client available".into())
        }
    }

    /// `EXPLAIN ANALYZE` returning the engine's raw plan (PostgreSQL JSON).
    /// Executes the statement, so it honours the read-only guard and refuses
    /// statements the guard classifies as writes even when the guard is off.
    pub async fn execute_explain_analyze_query_raw(
        &mut self,
        query: &str,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        self.check_read_only_query(query)?;
        match self.database_client {
            Some(ref database_client) => database_client
                .explain_analyze_query_raw(query)
                .await
                .map_err(|e| e.into()),
            None => Err("No database client available".into()),
        }
    }

    pub async fn execute_explain_query_formatted(
        &mut self,
        query: &str,
    ) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
        // Use new database abstraction layer for formatted EXPLAIN queries
        if let Some(ref database_client) = self.database_client {
            debug!("Using database abstraction layer for execute_explain_query_formatted");

            // First get the raw JSON plan for \ecopy
            match database_client.explain_query_raw(query).await {
                Ok(raw_results) => {
                    // Store the raw JSON plan for \ecopy command
                    if raw_results.len() > 1 && !raw_results[1].is_empty() {
                        let json_plan = &raw_results[1][0]; // First data row, first column contains JSON
                        self.last_json_plan = Some(json_plan.clone());
                        debug!(
                            "Stored JSON plan for \\ecopy ({} characters)",
                            json_plan.len()
                        );
                    } else {
                        debug!("No JSON plan data found in raw results");
                    }
                }
                Err(e) => {
                    debug!("Failed to get raw JSON plan: {e}");
                    // Continue with formatted query even if raw JSON fails
                }
            }

            // Then get the formatted output for display
            let results = database_client.explain_query(query).await?;
            Ok(self.plan_for_output(results))
        } else {
            Err("No database client available".into())
        }
    }

    pub async fn validate_connection(&self) -> std::result::Result<(), Box<dyn StdError>> {
        if let Some(ref database_client) = self.database_client {
            // Use the database client's connection validation
            if database_client.is_connected().await {
                Ok(())
            } else {
                Err("Database connection is not active".into())
            }
        } else {
            Err("No database client available".into())
        }
    }

    /// Display server information to the user (pgcli-style)
    pub async fn display_server_info(&self) {
        if !self.frontend_mode.allows_stdout_status() {
            return;
        }

        if let Some(ref database_client) = self.database_client {
            match database_client.get_server_info().await {
                Ok(server_info) => {
                    // Display server info in pgcli style
                    println!(
                        "Server: {} {}",
                        server_info.server_type, server_info.server_version
                    );
                    println!("Version: {}", server_info.client_version);

                    // Optionally show additional database-specific info in debug mode
                    if !server_info.additional_info.is_empty() {
                        debug!(
                            "[Database::display_server_info] Additional server info: {:?}",
                            server_info.additional_info
                        );
                    }
                }
                Err(e) => {
                    debug!(
                        "[Database::display_server_info] Failed to get server info: {}",
                        e
                    );
                    // Don't show error to user since this is not critical - just log it
                }
            }
        }
    }

    /// End of a one-shot run: let the engine finish what it has in flight (a
    /// `KILL QUERY` for a statement that was cancelled) and close its
    /// connection, never for more than a few seconds.
    pub async fn close_client(&mut self) {
        if let Some(client) = self.database_client.as_mut() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(8), client.close()).await;
        }
    }

    pub fn maybe_add_limit(&self, query: &str) -> String {
        add_engine_default_limit(&self.get_database_type(), query, self.default_limit)
    }

    pub fn is_autocomplete(&self) -> bool {
        self.autocomplete_enabled
    }

    pub fn set_autocomplete(&mut self, enabled: bool) {
        self.autocomplete_enabled = enabled;
    }

    pub fn is_expanded_display(&self) -> bool {
        self.expanded_display
    }

    pub fn toggle_expanded_display(&mut self) -> bool {
        self.expanded_display = !self.expanded_display;
        self.expanded_display
    }

    pub fn set_expanded_display(&mut self, enabled: bool) {
        self.expanded_display = enabled;
    }

    pub fn output_format(&self) -> dbcrust_core::output_format::OutputFormat {
        self.output_format
    }

    pub fn set_output_format(&mut self, format: dbcrust_core::output_format::OutputFormat) {
        self.output_format = format;
    }

    /// The explicit or saved SSH tunnel this connection was opened through
    /// (never its password), for saving the connection as a session again.
    pub fn ssh_tunnel_settings(&self) -> Option<&SSHTunnelConfig> {
        self.ssh_tunnel_settings.as_ref()
    }

    /// Record the explicit or saved SSH tunnel used to open this connection.
    /// Only enabled tunnels are kept, always without their password.
    pub fn set_ssh_tunnel_settings(&mut self, settings: Option<&SSHTunnelConfig>) {
        self.ssh_tunnel_settings = settings.filter(|tunnel| tunnel.enabled).map(|tunnel| {
            let mut tunnel = tunnel.clone();
            tunnel.ssh_password = None;
            tunnel
        });
    }

    /// Take over the display toggles of the connection this one replaces
    /// (`\x`, `\e`, `\ev`, `\cs`, the output format, the row limit, autocomplete
    /// and the column views): they are the user's, not the connection's.
    /// `--read-only` is handled by the caller.
    pub fn carry_display_state_from(&mut self, previous: &Database) {
        self.expanded_display = previous.expanded_display;
        self.output_format = previous.output_format;
        self.explain_mode = previous.explain_mode;
        self.explain_tui_mode = previous.explain_tui_mode;
        self.column_select_mode = previous.column_select_mode;
        self.column_selection_threshold = previous.column_selection_threshold;
        self.column_selection_default_all = previous.column_selection_default_all;
        self.column_views = previous.column_views.clone();
        self.last_view_key = previous.last_view_key.clone();
        self.default_limit = previous.default_limit;
        self.explicit_row_limit = previous.explicit_row_limit;
        self.autocomplete_enabled = previous.autocomplete_enabled;
    }

    /// Whether `--max-rows` set the row limit for this run.
    pub fn set_explicit_row_limit(&mut self, explicit: bool) {
        self.explicit_row_limit = explicit;
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn set_read_only(&mut self, enabled: bool) {
        self.read_only = enabled;
    }

    pub fn is_explain_mode(&self) -> bool {
        self.explain_mode
    }

    /// Whether the engine has a plan to show (`\e` is refused where it has
    /// none: every query would fail in explain mode).
    pub fn supports_explain(&self) -> bool {
        self.database_client
            .as_ref()
            .is_none_or(|client| client.get_metadata_provider().supports_explain())
    }

    /// Explain mode as it acts: on, and the engine can explain (the saved
    /// `explain_mode_default` may be on for an engine that cannot).
    fn explain_active(&self) -> bool {
        self.explain_mode && self.supports_explain()
    }

    pub fn toggle_explain_mode(&mut self) -> bool {
        self.explain_mode = !self.explain_mode;
        self.explain_mode
    }

    /// Check if TUI explain visualizer mode is enabled
    pub fn is_explain_tui_mode(&self) -> bool {
        self.explain_tui_mode
    }

    /// Toggle TUI explain visualizer mode
    pub fn toggle_explain_tui_mode(&mut self) -> bool {
        self.explain_tui_mode = !self.explain_tui_mode;
        // If enabling TUI mode, also enable explain mode
        if self.explain_tui_mode {
            self.explain_mode = true;
        }
        self.explain_tui_mode
    }

    /// Test network connectivity to a host:port combination with timeout
    pub async fn test_network_connectivity(
        host: &str,
        port: u16,
        timeout_secs: u64,
    ) -> std::result::Result<(), Box<dyn StdError>> {
        debug!(
            "[Database::test_network_connectivity] Testing connection to {}:{}",
            host, port
        );

        // Test DNS resolution first
        match tokio::net::lookup_host(format!("{host}:{port}")).await {
            Ok(mut addresses) => {
                if addresses.next().is_none() {
                    return Err(
                        format!("DNS resolution failed: no addresses found for {host}").into(),
                    );
                }
                debug!(
                    "[Database::test_network_connectivity] DNS resolution successful for {}",
                    host
                );
            }
            Err(e) => {
                return Err(format!("DNS resolution failed for {host}: {e}").into());
            }
        }

        // Test TCP connectivity with timeout
        let timeout = std::time::Duration::from_secs(timeout_secs);
        match tokio::time::timeout(
            timeout,
            tokio::net::TcpStream::connect(format!("{host}:{port}")),
        )
        .await
        {
            Ok(Ok(_)) => {
                debug!(
                    "[Database::test_network_connectivity] TCP connection successful to {}:{}",
                    host, port
                );
                Ok(())
            }
            Ok(Err(e)) => Err(format!("TCP connection failed to {host}:{port}: {e}").into()),
            Err(_) => Err(format!(
                "Connection timeout to {host}:{port} after {timeout_secs} seconds"
            )
            .into()),
        }
    }

    pub async fn get_table_details(
        &mut self,
        table_name: &str,
    ) -> std::result::Result<TableDetails, Box<dyn StdError>> {
        // Use the new database abstraction layer if available
        if let Some(ref database_client) = self.database_client {
            let database_type = &database_client.get_connection_info().database_type;
            let provider = TimedMetadata::new(
                database_client.get_metadata_provider(),
                self.explicit_metadata_timeout,
            );
            let (schema, table) = metadata_table_parts(table_name, database_type);
            let mut result = provider
                .table_details_bounded(&table, schema.as_deref())
                .await;

            // A dot inside a bare table name parses as `schema.table` above.
            // When that lookup fails (SQLite errors on the phantom schema) or
            // comes back empty (PostgreSQL returns zero columns), retry the
            // name verbatim in the default schema.
            //
            // A request that timed out is not retried: the second try would
            // wait just as long for the same stalled catalog.
            if schema.is_some()
                && !matches!(result, Ok(ref details) if !details.columns.is_empty())
                && !matches!(result, Err(ref e) if e.timed_out())
            {
                let verbatim = unquote_metadata_identifier(table_name);
                if let Ok(details) = provider.table_details_bounded(&verbatim, None).await {
                    if !details.columns.is_empty() {
                        result = Ok(details);
                    }
                }
            }

            match result {
                Ok(table_details) => Ok(table_details),
                Err(e) => {
                    let e = e.into_error();
                    debug!("Error using database client for get_table_details: {e}");
                    Err(Box::new(e))
                }
            }
        } else {
            Err("No database client available".into())
        }
    }

    /// Like [`Database::get_table_details`], but for an explicit schema (e.g. the
    /// agent's `describe_table` tool resolving `analytics.orders`). `None` schema
    /// uses the backend default (PostgreSQL: `public` / search_path).
    pub async fn get_table_details_in_schema(
        &mut self,
        table_name: &str,
        schema: Option<&str>,
    ) -> std::result::Result<TableDetails, Box<dyn StdError>> {
        if let Some(ref database_client) = self.database_client {
            let database_type = &database_client.get_connection_info().database_type;
            // Oracle looks a table up exactly as named: fold what was typed
            // as Oracle folds it
            let (table_name, schema) =
                if *database_type == dbcrust_core::database::DatabaseType::Oracle {
                    let fold = |name: &str| metadata_table_parts(name, database_type).1;
                    (fold(table_name), schema.map(fold))
                } else {
                    (table_name.to_string(), schema.map(str::to_string))
                };
            TimedMetadata::new(
                database_client.get_metadata_provider(),
                self.explicit_metadata_timeout,
            )
            .get_table_details(&table_name, schema.as_deref())
            .await
            .map_err(|e| Box::new(e) as Box<dyn StdError>)
        } else {
            Err("No database client available".into())
        }
    }

    /// Fetch details for many tables concurrently, preserving input order.
    ///
    /// `get_table_details` is 5-6 catalog round-trips per table; doing them
    /// sequentially for a whole schema is painfully slow over an SSH tunnel.
    /// The connection pool allows several concurrent queries, so fan the
    /// per-table fetches out (bounded) instead. A table whose details fail to
    /// load comes back as `None` so callers can degrade gracefully rather than
    /// aborting the whole context build.
    pub async fn get_table_details_bulk(
        &self,
        table_names: &[String],
    ) -> Vec<(String, Option<TableDetails>)> {
        use futures_util::stream::StreamExt;

        let Some(ref database_client) = self.database_client else {
            return table_names
                .iter()
                .map(|name| (name.clone(), None))
                .collect();
        };

        // One wrapper shared by reference across the concurrent futures; the
        // limit applies to each request, not to the whole fan-out.
        let provider = TimedMetadata::new(
            database_client.get_metadata_provider(),
            self.explicit_metadata_timeout,
        );
        let provider = &provider;
        let database_type = &database_client.get_connection_info().database_type;
        // Bounded concurrency: stay within the pool's connection budget.
        const MAX_CONCURRENT: usize = 8;
        let mut indexed: Vec<(usize, String, Option<TableDetails>)> =
            futures_util::stream::iter(table_names.iter().enumerate())
                .map(|(idx, name)| async move {
                    // Accept schema-qualified and quoted names while preserving
                    // dots that are intrinsic to schemaless backend objects.
                    let (schema, table) = metadata_table_parts(name, database_type);
                    let first = provider
                        .table_details_bounded(&table, schema.as_deref())
                        .await;
                    let timed_out = matches!(first, Err(Bounded::TimedOut(_)));
                    let mut details = first.ok();
                    // Dotted bare names parse as schema.table; retry verbatim
                    // when that lookup finds nothing (never after a timeout).
                    if schema.is_some()
                        && !timed_out
                        && details.as_ref().is_none_or(|d| d.columns.is_empty())
                    {
                        if let Ok(fallback) = provider
                            .table_details_bounded(&unquote_metadata_identifier(name), None)
                            .await
                        {
                            if !fallback.columns.is_empty() {
                                details = Some(fallback);
                            }
                        }
                    }
                    (idx, name.clone(), details)
                })
                .buffer_unordered(MAX_CONCURRENT)
                .collect()
                .await;

        // buffer_unordered yields in completion order; restore input order so the
        // generated DDL is deterministic across runs.
        indexed.sort_by_key(|(idx, _, _)| *idx);
        indexed
            .into_iter()
            .map(|(_, name, details)| (name, details))
            .collect()
    }

    pub fn new_for_test() -> Self {
        Self::new_for_test_with_config(&crate::config::Config::load())
    }

    /// [`Database::new_for_test`] over a given config.
    pub fn new_for_test_with_config(config: &crate::config::Config) -> Self {
        Self {
            database_client: None, // No database client in test mode
            connection_info_override: None,
            ssh_tunnel: None, // No SSH tunnel in test mode
            ssh_tunnel_settings: None,
            #[cfg(feature = "docker")]
            docker_tunnel: None,
            #[cfg(feature = "docker")]
            docker_route: None,
            #[cfg(feature = "docker")]
            docker_daemon: None,
            expanded_display: false,
            output_format: dbcrust_core::output_format::OutputFormat::Table,
            read_only: false,
            default_limit: 100,
            explicit_row_limit: false,
            structured_cut: None,
            autocomplete_enabled: config.autocomplete_enabled,
            explain_mode: false,
            explain_tui_mode: false,
            column_select_mode: false,
            banner_enabled: config.show_banner,
            column_selection_threshold: config.column_selection_threshold,
            column_selection_default_all: config.column_selection_default_all,
            column_views: HashMap::new(),
            last_view_key: None,
            last_json_plan: None,
            frontend_mode: FrontendMode::Cli,
            metadata_timeout: effective_metadata_timeout(config.metadata_timeout_seconds),
            explicit_metadata_timeout: explicit_metadata_timeout(config.metadata_timeout_seconds),
        }
    }

    pub async fn list_database_names(
        &mut self,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        // Use new database abstraction layer
        if let Some(ref database_client) = self.database_client {
            let databases = database_client.list_databases().await?;
            // Extract just the database names (first column)
            let names: Vec<String> = databases
                .into_iter()
                .skip(1)
                .map(|row| row[0].clone())
                .collect();
            Ok(names)
        } else {
            Err("No database client available".into())
        }
    }

    pub async fn get_tables_and_views(
        &mut self,
        schema_filter: Option<&str>,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        let limit = self.explicit_metadata_timeout;
        self.get_tables_and_views_within(limit, schema_filter).await
    }

    /// Completion's table lookup: the configured metadata limit.
    pub async fn get_tables_and_views_for_completion(
        &mut self,
        schema_filter: Option<&str>,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        let limit = self.metadata_timeout;
        self.get_tables_and_views_within(limit, schema_filter).await
    }

    async fn get_tables_and_views_within(
        &mut self,
        limit: std::time::Duration,
        schema_filter: Option<&str>,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        let start_time = std::time::Instant::now();
        debug!(
            "[get_tables_and_views] Starting query for schema_filter: {:?}",
            schema_filter
        );

        // Use the new database abstraction layer if available
        if let Some(ref database_client) = self.database_client {
            debug!("[get_tables_and_views] Using new database abstraction layer");
            match TimedMetadata::new(database_client.get_metadata_provider(), limit)
                .get_tables(schema_filter)
                .await
            {
                Ok(tables) => {
                    let duration = start_time.elapsed();
                    debug!(
                        "[get_tables_and_views] Database abstraction layer returned {} tables in {:?}",
                        tables.len(),
                        duration
                    );
                    Ok(tables)
                }
                Err(e) => {
                    debug!(
                        "Error using database client for get_tables_and_views: {}",
                        e
                    );
                    Err(Box::new(e))
                }
            }
        } else {
            Err("No database client available".into())
        }
    }

    pub async fn get_schemas(&mut self) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        let limit = self.explicit_metadata_timeout;
        self.get_schemas_within(limit).await
    }

    /// Completion's schema lookup: the configured metadata limit.
    pub async fn get_schemas_for_completion(
        &mut self,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        let limit = self.metadata_timeout;
        self.get_schemas_within(limit).await
    }

    async fn get_schemas_within(
        &mut self,
        limit: std::time::Duration,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        let start_time = std::time::Instant::now();
        debug!("[get_schemas] Starting query");

        // Use the new database abstraction layer if available
        if let Some(ref database_client) = self.database_client {
            debug!("[get_schemas] Using new database abstraction layer");
            match TimedMetadata::new(database_client.get_metadata_provider(), limit)
                .get_schemas()
                .await
            {
                Ok(schemas) => {
                    let duration = start_time.elapsed();
                    debug!(
                        "[get_schemas] Database abstraction layer returned {} schemas in {:?}",
                        schemas.len(),
                        duration
                    );
                    Ok(schemas)
                }
                Err(e) => {
                    debug!("Error using database client for get_schemas: {e}");
                    Err(Box::new(e))
                }
            }
        } else {
            Err("No database client available".into())
        }
    }

    pub async fn get_functions(
        &mut self,
        schema_filter: Option<&str>,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        // Use new database abstraction layer
        if let Some(ref database_client) = self.database_client {
            let functions = TimedMetadata::new(
                database_client.get_metadata_provider(),
                self.explicit_metadata_timeout,
            )
            .get_functions(schema_filter)
            .await?;
            Ok(functions)
        } else {
            Err("No database client available".into())
        }
    }

    pub async fn get_columns_for_table(
        &mut self,
        table_name: &str,
        schema: Option<&str>,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        // Use new database abstraction layer
        if let Some(ref database_client) = self.database_client {
            let columns = TimedMetadata::new(
                database_client.get_metadata_provider(),
                self.explicit_metadata_timeout,
            )
            .get_columns(table_name, schema)
            .await?;
            Ok(columns)
        } else {
            Err("No database client available".into())
        }
    }

    /// [`Database::get_columns_for_table`] that says whether the request ran
    /// out of time.
    async fn columns_bounded(
        &self,
        limit: std::time::Duration,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<String>, Bounded> {
        match self
            .database_client
            .as_ref()
            .map(|client| TimedMetadata::new(client.get_metadata_provider(), limit))
        {
            Some(provider) => provider.columns_bounded(table_name, schema).await,
            None => Err(Bounded::Failed(
                dbcrust_core::database::DatabaseError::ConnectionError(
                    "No database client available".to_string(),
                ),
            )),
        }
    }

    /// Column names of `table_name`, which may be schema-qualified.
    pub async fn get_columns(
        &mut self,
        table_name: &str,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        let limit = self.explicit_metadata_timeout;
        self.get_columns_within(limit, table_name).await
    }

    /// Completion's column lookup: the configured metadata limit.
    pub async fn get_columns_for_completion(
        &mut self,
        table_name: &str,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        let limit = self.metadata_timeout;
        self.get_columns_within(limit, table_name).await
    }

    async fn get_columns_within(
        &mut self,
        limit: std::time::Duration,
        table_name: &str,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        let database_type = self.get_database_type();
        let (schema, table) = metadata_table_parts(table_name, &database_type);
        let primary = self.columns_bounded(limit, &table, schema.as_deref()).await;
        let result = match primary {
            Ok(columns) if !columns.is_empty() => Ok(columns),
            // A request that timed out is not retried under another spelling
            primary_result
                if schema.is_some() && !matches!(primary_result, Err(ref e) if e.timed_out()) =>
            {
                // A dot inside a bare table name parses as `schema.table`;
                // retry the name verbatim in the default schema.
                let verbatim = unquote_metadata_identifier(table_name);
                match self.columns_bounded(limit, &verbatim, None).await {
                    Ok(columns) if !columns.is_empty() => Ok(columns),
                    _ => primary_result,
                }
            }
            primary_result => primary_result,
        };
        result.map_err(|e| Box::new(e.into_error()) as Box<dyn StdError>)
    }

    pub fn is_column_select_mode(&self) -> bool {
        self.column_select_mode
    }

    pub fn toggle_column_select_mode(&mut self) -> bool {
        self.column_select_mode = !self.column_select_mode;
        self.column_select_mode
    }

    pub fn is_banner_enabled(&self) -> bool {
        self.banner_enabled
    }

    pub fn toggle_banner_enabled(&mut self) -> bool {
        self.banner_enabled = !self.banner_enabled;
        self.banner_enabled
    }

    pub fn save_column_view(&mut self, view_name: &str, columns: Vec<String>) {
        self.column_views.insert(view_name.to_string(), columns);
    }

    pub fn get_column_view(&self, view_name: &str) -> Option<&Vec<String>> {
        self.column_views.get(view_name)
    }

    pub fn generate_column_view_key(&self, headers: &[String]) -> String {
        headers.join(":")
    }

    // Note: interactive_column_selection method implementation is below

    // Utility methods for column view management

    pub fn get_last_json_plan(&self) -> Option<String> {
        self.last_json_plan.clone()
    }

    pub fn clear_column_views(&mut self) {
        self.column_views.clear();
        self.last_view_key = None;
    }

    pub fn reset_column_view(&mut self) {
        if let Some(last_view_key) = &self.last_view_key {
            self.column_views.remove(last_view_key);
        }
        self.last_view_key = None;
    }

    pub fn set_column_selection_threshold(&mut self, threshold: usize) {
        self.column_selection_threshold = threshold;
    }

    pub fn should_auto_enable_column_selection(&self, column_count: usize) -> bool {
        // Auto-enable column selection mode if there are more columns than the threshold
        column_count > self.column_selection_threshold
    }

    pub fn interactive_column_selection_with_info(
        &mut self,
        data: &[Vec<String>],
        interrupt_flag: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<QueryResultsWithInfo, Box<dyn StdError>> {
        if data.is_empty() {
            return Ok(QueryResultsWithInfo::plain(data.to_vec()));
        }

        // Get the headers from the first row
        let headers = &data[0];
        let view_key = self.generate_column_view_key(headers);

        // Check if we have a saved view for this column set
        let selected_columns = if let Some(saved_columns) = self.get_column_view(&view_key) {
            saved_columns.clone()
        } else {
            // Without a terminal front end there is nobody to ask: show all
            let Some(ui) = self.frontend_mode.terminal_ui() else {
                return Ok(QueryResultsWithInfo::plain(data.to_vec()));
            };

            // Build the prompt
            let prompt_message = format!(
                "Select columns to display ({} columns available):",
                headers.len()
            );

            // Pre-select columns based on configuration
            let all_indices: Vec<usize> = if self.column_selection_default_all {
                // Pre-select all columns (opt-out behavior)
                (0..headers.len()).collect()
            } else {
                // Start with no columns selected (opt-in behavior)
                Vec::new()
            };

            match ui.select_columns(&prompt_message, headers, &all_indices) {
                Some(selected) => {
                    if selected.is_empty() {
                        // If no columns selected, show all columns
                        headers.clone()
                    } else {
                        selected
                    }
                }
                None => {
                    // User cancelled with Ctrl-C or error occurred
                    if interrupt_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(Box::new(ColumnSelectionAborted));
                    }
                    // For other errors, return all columns
                    headers.clone()
                }
            }
        };

        // Save the selection for future use
        self.save_column_view(&view_key, selected_columns.clone());
        self.last_view_key = Some(view_key);

        // Get column indices for selected columns
        let column_indices: Vec<usize> = selected_columns
            .iter()
            .filter_map(|col| headers.iter().position(|h| h == col))
            .collect();

        if column_indices.is_empty() {
            // If no valid columns found, return all data
            return Ok(QueryResultsWithInfo::plain(data.to_vec()));
        }

        // Filter the data to include only selected columns
        let filtered_data: Vec<Vec<String>> = data
            .iter()
            .map(|row| {
                column_indices
                    .iter()
                    .map(|&idx| row.get(idx).cloned().unwrap_or_default())
                    .collect()
            })
            .collect();

        // Create column info for selected columns
        let column_info = Some(ColumnFilteringInfo {
            total_columns: headers.len(),
            displayed_columns: selected_columns.len(),
            filtered_column_names: selected_columns.clone(),
        });

        Ok(QueryResultsWithInfo {
            data: filtered_data,
            column_info,
            nulls: NullMask::default(),
            more_rows: false,
            empty_columns: Vec::new(),
        })
    }
}

// Helper function to determine if a query can be explained
fn is_query_explainable(query: &str) -> bool {
    // Only SELECT and WITH queries make sense to EXPLAIN; comments and opening
    // parentheses in front do not change what the statement is
    matches!(
        leading_statement_keyword(query).as_deref(),
        Some("select" | "with")
    )
}

/// The database the server says is current (`SELECT DATABASE()`), when it
/// answers with a name.
async fn current_database_from(client: &dyn DatabaseClient, sql: &str) -> Option<String> {
    let rows = client.execute_query(sql).await.ok()?;
    rows.get(1)?
        .first()
        .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("null"))
        .cloned()
}

/// One token of a statement, quoted text collapsed to a single token.
#[derive(Debug, PartialEq)]
enum StatementToken {
    Word(String),
    Quoted,
    Other(char),
}

/// A statement as words, quoted names/strings and single other characters;
/// comments are dropped (`--` only when MySQL would read it as one: followed
/// by a space). `None` for text it cannot tell apart safely: an unterminated
/// quote, or a `/*! … */` comment that MySQL executes.
fn statement_tokens(query: &str) -> Option<Vec<StatementToken>> {
    let chars: Vec<char> = query.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c == '-'
            && next == Some('-')
            && chars.get(i + 2).is_none_or(|c| c.is_whitespace())
        {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            // `/*!` (MySQL) and `/*M!` (MariaDB) are executed, not comments.
            if matches!(chars.get(i + 2..), Some(['!', ..] | ['M' | 'm', '!', ..])) {
                return None;
            }
            i += 2;
            while !(chars.get(i) == Some(&'*') && chars.get(i + 1) == Some(&'/')) {
                if i >= chars.len() {
                    return None;
                }
                i += 1;
            }
            i += 2;
        } else if matches!(c, '\'' | '"' | '`') {
            i += 1;
            loop {
                match chars.get(i) {
                    None => return None,
                    Some('\\') if c != '`' => i += 2,
                    Some(&q) if q == c => {
                        if chars.get(i + 1) == Some(&c) {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    }
                    Some(_) => i += 1,
                }
            }
            tokens.push(StatementToken::Quoted);
        } else if c.is_alphanumeric() || matches!(c, '_' | '$' | '@') {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || matches!(chars[i], '_' | '$' | '@'))
            {
                i += 1;
            }
            tokens.push(StatementToken::Word(
                chars[start..i].iter().collect::<String>().to_lowercase(),
            ));
        } else {
            tokens.push(StatementToken::Other(c));
            i += 1;
        }
    }
    Some(tokens)
}

/// What EXPLAIN mode lets through although it cannot explain it, on top of the
/// reads the safety check accepts. The WHOLE statement is judged, not its first
/// word: transaction control (`begin|commit|rollback [work|transaction|tran]`,
/// `start transaction`) on any engine; on MySQL/MariaDB also `use <name>`,
/// `desc|describe <table> [column]` and `table t …`/`values …` without any
/// `INTO` (`INTO OUTFILE`/`@var` write or assign). Anything else is refused as
/// before.
fn is_harmless_unexplainable(query: &str, database_type: &DatabaseType) -> bool {
    use StatementToken::{Other, Quoted, Word};
    let Some(mut tokens) = statement_tokens(query) else {
        return false;
    };
    if tokens.last() == Some(&Other(';')) {
        tokens.pop();
    }
    if tokens.contains(&Other(';')) {
        return false;
    }
    let words: Vec<Option<&str>> = tokens
        .iter()
        .map(|token| match token {
            Word(word) => Some(word.as_str()),
            _ => None,
        })
        .collect();
    let transaction_word =
        |word: Option<&str>| matches!(word, Some("work" | "transaction" | "tran"));
    match words.first().copied().flatten() {
        Some("begin" | "commit" | "rollback") => {
            tokens.len() == 1 || (tokens.len() == 2 && transaction_word(words[1]))
        }
        Some("start") => tokens.len() == 2 && words[1] == Some("transaction"),
        _ if *database_type != DatabaseType::MySQL => false,
        Some("use") => tokens.len() == 2 && matches!(tokens[1], Word(_) | Quoted),
        Some("desc" | "describe") => {
            let name = |token: &StatementToken| match token {
                Word(word) => !matches!(
                    word.as_str(),
                    "analyze"
                        | "format"
                        | "select"
                        | "insert"
                        | "update"
                        | "delete"
                        | "replace"
                        | "with"
                        | "table"
                        | "values"
                        | "for"
                        | "into"
                        | "explain"
                ),
                Quoted => true,
                Other(_) => false,
            };
            let any = |token: &StatementToken| matches!(token, Word(_) | Quoted);
            match tokens.as_slice() {
                [_, table] => name(table),
                [_, table, column] => name(table) && any(column),
                [_, schema, Other('.'), table] => name(schema) && any(table),
                [_, schema, Other('.'), table, column] => name(schema) && any(table) && any(column),
                _ => false,
            }
        }
        Some("table" | "values") => !words.contains(&Some("into")),
        _ => false,
    }
}

/// First keyword of a statement, lowercased, after whitespace, comments and
/// opening parentheses: `/* x */ select 1`, `-- x\nselect 1` and `(select 1)`
/// all start with `select`.
fn leading_statement_keyword(query: &str) -> Option<String> {
    dbcrust_core::sql_buffer::leading_statement_keyword(query).map(str::to_ascii_lowercase)
}

/// First SQL keyword of a statement, lowercased, skipping leading whitespace
/// and `--`/`/* */` comments.
fn leading_sql_keyword(query: &str) -> Option<String> {
    dbcrust_core::sql_buffer::leading_keyword(query).map(str::to_ascii_lowercase)
}

/// The auto-LIMIT of an engine's dialect.
/// When the client gives up on a statement: the limit plus the engine's
/// grace. A limit so long that the sum does not fit is no limit at all (it
/// would never fire), never an overflow.
fn backstop(limit: std::time::Duration, grace: std::time::Duration) -> Option<std::time::Duration> {
    limit.checked_add(grace)
}

/// The automatic limit to probe with one extra row, when there is one: the
/// limit is on, the statement actually got it, and `limit + 1` is a number
/// the engine takes.
fn probe_limit(default_limit: usize, limit_applied: bool) -> Option<usize> {
    (default_limit > 0 && limit_applied && default_limit < PROBE_LIMIT_CEILING)
        .then_some(default_limit)
}

/// The automatic limit is probed with one extra row (`limit + 1`): a limit at
/// or past this ceiling (the largest `bigint`) cannot be, and a limit that big
/// cuts nothing anyway.
const PROBE_LIMIT_CEILING: usize = i64::MAX as usize;

fn add_engine_default_limit(
    db_type: &dbcrust_core::database::DatabaseType,
    query: &str,
    default_limit: usize,
) -> String {
    // A limit past the largest bigint cuts nothing and is a syntax error or an
    // overflow for several engines (`LIMIT 18446744073709551615`): the limit
    // is clamped to "no limit". `--max-rows` takes any usize.
    if default_limit > PROBE_LIMIT_CEILING || limit_blocked_by_trailing_clause(db_type, query) {
        return query.to_string();
    }
    match db_type {
        dbcrust_core::database::DatabaseType::SqlServer => add_default_top(query, default_limit),
        dbcrust_core::database::DatabaseType::InfluxDB => {
            add_default_limit_influxql(query, default_limit)
        }
        // PartiQL for DynamoDB has no LIMIT clause (the service rejects it): the
        // driver bounds every read itself (`max_rows`, `max_pages`)
        dbcrust_core::database::DatabaseType::DynamoDB => query.to_string(),
        // Logs Insights queries are not SQL: they carry their own `limit` command
        // and the driver passes `max_rows` as the query's result limit
        dbcrust_core::database::DatabaseType::CloudWatchLogs => query.to_string(),
        // Oracle text is never rewritten: `FETCH FIRST` needs 12c, `ROWNUM`
        // limits before `ORDER BY`, and a wrapping subquery fails on two
        // columns of one name. The rows are cut as they are read
        dbcrust_core::database::DatabaseType::Oracle => query.to_string(),
        // Shell text takes `.limit(n)`; SQL goes through the SELECT path
        dbcrust_core::database::DatabaseType::MongoDB => {
            add_default_limit_mongodb(query, default_limit)
        }
        _ => add_default_limit(query, default_limit),
    }
}

/// A statement with a `LIMIT` of its own at the top level (parenthesis depth
/// 0, outside quotes and comments): that limit, not `--max-rows`, says how
/// many rows it wants. A `LIMIT` inside a CTE body, a subquery or `IN (…)`
/// bounds only that part.
fn has_own_limit(query: &str) -> bool {
    dbcrust_core::sql_buffer::top_level_words(query)
        .iter()
        .any(|t| t == "limit")
}

/// An Oracle query that says how many rows it wants: a `FETCH FIRST|NEXT` of
/// its own, or `ROWNUM` in its `WHERE`. Parentheses group conditions unless
/// they hold a subquery, whose bounds are not the query's.
fn bounds_its_own_rows_oracle(query: &str) -> bool {
    use dbcrust_core::oracle_script::{TokenKind, lex};
    let (mut tokens, _) = lex(query);
    tokens.retain(|token| token.kind != TokenKind::Comment);
    // one entry per open parenthesis: whether it is inside a subquery
    let mut subquery: Vec<bool> = Vec::new();
    let mut started = false;
    let mut after_where = false;
    for (at, token) in tokens.iter().enumerate() {
        let next_is = |word: &str| tokens.get(at + 1).is_some_and(|next| next.is_word(word));
        let nested = subquery.last().copied().unwrap_or(false);
        if token.is_punct('(') {
            // `(SELECT …) UNION ALL (SELECT …)` starts with one of its own
            subquery.push(nested || (started && (next_is("select") || next_is("with"))));
            continue;
        }
        if token.is_punct(')') {
            subquery.pop();
            continue;
        }
        started = true;
        if nested {
            continue;
        }
        after_where |= token.is_word("where");
        if after_where && token.is_word("rownum") {
            return true;
        }
        if token.is_word("fetch") {
            // `FETCH [APPROX | APPROXIMATE | EXACT] FIRST|NEXT` (vector search)
            let bound = tokens[at + 1..].iter().find(|next| {
                !["approx", "approximate", "exact"]
                    .iter()
                    .any(|word| next.is_word(word))
            });
            if bound.is_some_and(|next| next.is_word("first") || next.is_word("next")) {
                return true;
            }
        }
    }
    false
}

/// Statements whose automatic limit is applied to the rows the engine sends
/// back instead of to the text.
fn cut_on_the_rows(db_type: &dbcrust_core::database::DatabaseType, query: &str) -> bool {
    if *db_type == dbcrust_core::database::DatabaseType::Oracle {
        return !bounds_its_own_rows_oracle(query);
    }
    limit_blocked_by_trailing_clause(db_type, query)
        || (*db_type == dbcrust_core::database::DatabaseType::MongoDB
            && bare_mongodb_collection(query))
}

/// Whether a `SELECT` ends in a clause that must come after `LIMIT` (or that a
/// text `LIMIT` cannot sit before): `FETCH FIRST n ROWS`, `FOR UPDATE` / `FOR
/// SHARE` / `LOCK IN SHARE MODE`, and on ClickHouse `FORMAT` / `SETTINGS`.
/// Appending ` LIMIT n` to such a statement is a syntax error, so the limit is
/// applied to the rows instead (see `client_cut`). Tokens inside quotes or
/// comments do not count.
fn limit_blocked_by_trailing_clause(
    db_type: &dbcrust_core::database::DatabaseType,
    query: &str,
) -> bool {
    if leading_sql_keyword(query).as_deref() != Some("select") {
        return false;
    }
    let tokens = words_outside_quotes_and_comments(query);
    let has = |word: &str| tokens.iter().any(|t| t == word);
    if has("limit") {
        return false;
    }
    let clickhouse = matches!(db_type, dbcrust_core::database::DatabaseType::ClickHouse);
    has("fetch")
        || tokens
            .windows(2)
            .any(|w| w[0] == "for" && matches!(w[1].as_str(), "update" | "share" | "no" | "key"))
        || tokens
            .windows(3)
            .any(|w| w[0] == "lock" && w[1] == "in" && w[2] == "share")
        || (clickhouse && (has("format") || has("settings")))
}

/// MongoDB shell text without a `.limit()` of its own gets `.limit(n)` (a bare
/// `db.<collection>`, or a bare collection name, becomes a find); an
/// aggregation gets a final `{"$limit": n}` stage unless it writes (`$out`,
/// `$merge`: a limit would cut what is written); stats and anything the shell
/// grammar does not read are left alone. Anything that is not shell text is
/// SQL for the `SELECT` translation.
fn add_default_limit_mongodb(query: &str, default_limit: usize) -> String {
    use dbcrust_core::mongodb_command::{MongoCommand, is_shell_input, parse};
    if default_limit == 0 {
        return query.to_string();
    }
    if !is_shell_input(query) {
        return add_default_limit(query, default_limit);
    }
    let trimmed = query.trim_end().trim_end_matches(';').trim_end();
    match parse(query) {
        Ok(MongoCommand::Find(find)) if find.limit.is_none() => {
            format!("{trimmed}.limit({default_limit})")
        }
        Ok(MongoCommand::Collection(collection)) => {
            format!("db.{collection}.find({{}}).limit({default_limit})")
        }
        Ok(MongoCommand::Aggregate(aggregate)) if !aggregate.writes => {
            // the pipeline text stays as typed (key order matters in `$sort`):
            // the stage is added before its closing bracket
            let pipeline = aggregate.pipeline.trim_end();
            match pipeline.strip_suffix(']') {
                Some(body) => {
                    let stage = format!("{{\"$limit\": {default_limit}}}");
                    let separator = if body.trim_start().trim_start_matches('[').trim().is_empty() {
                        ""
                    } else {
                        ", "
                    };
                    format!(
                        "db.{}.aggregate({}{separator}{stage}])",
                        aggregate.collection,
                        body.trim_end()
                    )
                }
                None => query.to_string(),
            }
        }
        _ => query.to_string(),
    }
}

/// A bare collection name (`orders`): no whitespace, no call or document, not
/// shell text. The driver reads it as "every document, and say so if there is
/// no such collection", which no `.limit()` can be added to without losing the
/// second half: the cut is made on the rows (see `client_cut`).
fn bare_mongodb_collection(query: &str) -> bool {
    let name = query.trim().trim_end_matches(';').trim_end();
    !name.is_empty()
        && !dbcrust_core::mongodb_command::is_shell_input(query)
        && !name
            .chars()
            .any(|c| c.is_whitespace() || "(){}[]\"'".contains(c))
}

/// Append `LIMIT n` only to statements whose leading keyword is SELECT.
/// Anything that merely *contains* a SELECT (INSERT … SELECT, CREATE TABLE AS,
/// DELETE/UPDATE with subqueries) must stay untouched: a trailing LIMIT there
/// silently truncates writes or produces syntax errors.
fn add_default_limit(query: &str, default_limit: usize) -> String {
    if default_limit == 0 || leading_sql_keyword(query).as_deref() != Some("select") {
        return query.to_string();
    }
    let query_lower = query.to_lowercase();
    let has_limit_token = query_lower
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|token| token == "limit");
    if has_limit_token || query_lower.contains("count(") {
        return query.to_string();
    }
    let query_trimmed = query.trim_end();
    if query_trimmed.ends_with(';') {
        let without_semicolon = query_trimmed.trim_end_matches(';');
        format!("{} LIMIT {};", without_semicolon, default_limit)
    } else {
        format!("{} LIMIT {}", query, default_limit)
    }
}

/// InfluxQL (and v3 SQL) take a trailing `LIMIT`, but `LIMIT` must precede
/// `OFFSET` / `SLIMIT` / `SOFFSET` / `tz()` in InfluxQL: a query that already
/// has one of those, or writes with `INTO`, is left alone (the driver's
/// `max_rows` still caps what is read). Flux programs never start with
/// `SELECT`, so they are never touched.
fn add_default_limit_influxql(query: &str, default_limit: usize) -> String {
    let lower = query.to_lowercase();
    let has_clause = lower
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|token| {
            matches!(
                token,
                "offset" | "slimit" | "soffset" | "tz" | "into" | "fetch"
            )
        });
    if has_clause {
        return query.to_string();
    }
    add_default_limit(query, default_limit)
}

/// T-SQL has no `LIMIT`: cap a plain single `SELECT` with `TOP (n)` right after
/// `SELECT [DISTINCT|ALL]`. Anything that already bounds itself (TOP, FETCH,
/// OFFSET) or where a leading TOP would not bound the whole statement (UNION,
/// INTERSECT, EXCEPT, INTO, FOR XML/JSON, several statements) is left alone —
/// the driver's `max_rows` still caps what is read.
fn add_default_top(query: &str, default_limit: usize) -> String {
    const UNTOUCHED: [&str; 8] = [
        "top",
        "fetch",
        "offset",
        "union",
        "intersect",
        "except",
        "into",
        "for",
    ];
    let trimmed = query.trim_start();
    let starts_with_select = trimmed
        .get(..6)
        .is_some_and(|head| head.eq_ignore_ascii_case("select"))
        && trimmed[6..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '(' || c == '*');
    if default_limit == 0 || !starts_with_select {
        return query.to_string();
    }
    let lower = query.to_lowercase();
    let words = || {
        lower
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty())
    };
    if words().any(|word| UNTOUCHED.contains(&word))
        || lower.contains("count(")
        || query.trim_end().trim_end_matches(';').contains(';')
    {
        return query.to_string();
    }
    let select_end = query.len() - trimmed.len() + 6;
    let rest = &query[select_end..];
    let after_space = rest.trim_start();
    let next_word: String = after_space
        .chars()
        .take_while(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    let insert_at = if next_word == "distinct" || next_word == "all" {
        select_end + (rest.len() - after_space.len()) + next_word.len()
    } else {
        select_end
    };
    format!(
        "{} TOP ({default_limit}){}",
        &query[..insert_at],
        &query[insert_at..]
    )
}

/// The catalog lookups `\ddl` (and the AI assistant, through its own
/// adapter) use to list tables across schemas.
#[async_trait::async_trait(?Send)]
impl dbcrust_core::ddl::TableCatalog for Database {
    async fn catalog_schemas(&mut self) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        self.get_schemas().await
    }

    async fn catalog_tables(
        &mut self,
        schema_filter: Option<&str>,
    ) -> std::result::Result<Vec<String>, Box<dyn StdError>> {
        self.get_tables_and_views(schema_filter).await
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Some(_ssh_tunnel) = &mut self.ssh_tunnel {
            // The SSH tunnel will be automatically cleaned up when dropped
            // due to its internal Drop implementation
            debug!("Cleaning up SSH tunnel on Database drop");
        }
    }
}

/// `\collections`: the collection names from the metadata provider, without
/// the `system.*` ones, sorted.
async fn mongo_collection_rows(
    provider: &dyn dbcrust_core::database::MetadataProvider,
) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
    let mut names = provider.get_tables(None).await?;
    names.retain(|name| !name.starts_with("system."));
    names.sort();
    let mut rows = vec![vec!["Collection Name".to_string()]];
    rows.extend(names.into_iter().map(|name| vec![name]));
    Ok(rows)
}

/// `\dmi`: every index except the default `_id_` one, per collection. A
/// collection whose indexes cannot be read fails the whole listing: leaving
/// it out would read as "it has no indexes".
async fn mongo_index_rows(
    provider: &dyn dbcrust_core::database::MetadataProvider,
) -> std::result::Result<Vec<Vec<String>>, Box<dyn StdError>> {
    let mut names = provider.get_tables(None).await?;
    names.sort();
    let mut rows = vec![vec![
        "Collection".to_string(),
        "Index Name".to_string(),
        "Keys".to_string(),
    ]];
    for name in names {
        if name.starts_with("system.") {
            continue;
        }
        let details = provider.get_table_details(&name, None).await?;
        for index in details.indexes.iter().filter(|index| index.name != "_id_") {
            rows.push(vec![
                name.clone(),
                index.name.clone(),
                index.definition.clone(),
            ]);
        }
    }
    Ok(rows)
}

/// The shell text for a `\find`: `db.<collection>.find(filter, projection)`
/// with `.limit(n)`. The text is checked with the shared MongoDB grammar
/// before it is sent, so a bad collection, JSON or limit is an error here and
/// not a different query on the server.
fn mongo_find_command(
    collection: &str,
    filter: Option<&str>,
    projection: Option<&str>,
    limit: Option<i64>,
) -> std::result::Result<String, Box<dyn StdError>> {
    if let Some(limit) = limit
        && limit <= 0
    {
        return Err(format!(
            "limit must be a positive integer, got {limit} (MongoDB treats a limit of 0 as no limit)"
        )
        .into());
    }
    let mut arguments = filter.unwrap_or("{}").trim().to_string();
    if let Some(projection) = projection {
        arguments.push_str(", ");
        arguments.push_str(projection.trim());
    }
    let mut query = format!("db.{collection}.find({arguments})");
    if let Some(limit) = limit {
        query.push_str(&format!(".limit({limit})"));
    }
    dbcrust_core::mongodb_command::parse(&query)
        .map_err(|e| format!("Invalid MongoDB find: {e}"))?;
    Ok(query)
}

#[cfg(test)]
mod limit_and_timeout_tests {
    use super::*;
    use dbcrust_core::database::DatabaseType;
    use rstest::rstest;
    use std::time::Duration;

    #[rstest]
    #[case::shell_find("db.big.find({})", "db.big.find({}).limit(5)")]
    #[case::shell_find_terminated("db.big.find({\"a\": 1});", "db.big.find({\"a\": 1}).limit(5)")]
    #[case::bare_collection("db.big", "db.big.find({}).limit(5)")]
    #[case::own_limit("db.big.find({}).limit(2)", "db.big.find({}).limit(2)")]
    #[case::aggregate(
        "db.big.aggregate([{\"$match\": {}}])",
        "db.big.aggregate([{\"$match\": {}}, {\"$limit\": 5}])"
    )]
    #[case::aggregate_empty("db.big.aggregate([])", "db.big.aggregate([{\"$limit\": 5}])")]
    #[case::aggregate_keeps_key_order(
        "db.big.aggregate([{\"$sort\": {\"b\": 1, \"a\": -1}}]);",
        "db.big.aggregate([{\"$sort\": {\"b\": 1, \"a\": -1}}, {\"$limit\": 5}])"
    )]
    #[case::aggregate_out_is_left_alone(
        "db.big.aggregate([{\"$match\": {}}, {\"$out\": \"copy\"}])",
        "db.big.aggregate([{\"$match\": {}}, {\"$out\": \"copy\"}])"
    )]
    #[case::aggregate_merge_is_left_alone(
        "db.big.aggregate([{\"$merge\": {\"into\": \"copy\"}}])",
        "db.big.aggregate([{\"$merge\": {\"into\": \"copy\"}}])"
    )]
    #[case::stats("db.stats()", "db.stats()")]
    #[case::sql("SELECT * FROM big", "SELECT * FROM big LIMIT 5")]
    #[case::sql_own_limit("SELECT * FROM big LIMIT 2", "SELECT * FROM big LIMIT 2")]
    fn the_automatic_limit_reaches_mongodb_shell_text_and_sql(
        #[case] query: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(add_default_limit_mongodb(query, 5), expected);
        assert_eq!(add_default_limit_mongodb(query, 0), query, "0 = no limit");
    }

    /// A bare collection name is cut on the rows (the driver says when the
    /// collection does not exist, which a rewritten find would not).
    #[rstest]
    #[case::bare("big", true)]
    #[case::bare_terminated("big;", true)]
    #[case::dotted("system.views", true)]
    #[case::shell("db.big", false)]
    #[case::find("db.big.find({})", false)]
    #[case::aggregate("db.big.aggregate([])", false)]
    #[case::sql("SELECT * FROM big", false)]
    #[case::ddl("DROP COLLECTION big", false)]
    fn a_bare_mongodb_collection_is_cut_on_the_rows(#[case] query: &str, #[case] cut: bool) {
        assert_eq!(
            cut_on_the_rows(&DatabaseType::MongoDB, query),
            cut,
            "{query}"
        );
        assert!(!cut_on_the_rows(&DatabaseType::PostgreSQL, query));
    }

    #[rstest]
    #[case::plain("SELECT * FROM big", true)]
    #[case::fetch_first("SELECT * FROM big FETCH FIRST 500 ROWS ONLY", false)]
    #[case::fetch_next(
        "SELECT * FROM big OFFSET 1 ROWS FETCH /* c */ NEXT 500 ROWS ONLY",
        false
    )]
    #[case::rownum("SELECT * FROM big WHERE ROWNUM <= 200", false)]
    #[case::grouped_rownum("SELECT * FROM big WHERE (ROWNUM <= 200)", false)]
    #[case::grouped_twice("SELECT * FROM big WHERE ((a = 1) AND (ROWNUM <= 200))", false)]
    #[case::whole_query_in_parentheses("(SELECT * FROM big FETCH FIRST 5 ROWS ONLY)", false)]
    #[case::subquery_fetch(
        "SELECT * FROM big WHERE id IN (SELECT id FROM t FETCH FIRST 5 ROWS ONLY)",
        true
    )]
    #[case::subquery_rownum(
        "SELECT * FROM big WHERE EXISTS (SELECT 1 FROM t WHERE ROWNUM = 1)",
        true
    )]
    #[case::rownum_column("SELECT ROWNUM, a FROM big", true)]
    #[case::in_a_q_string("SELECT q'[it's fetch first]' FROM big", true)]
    #[case::in_a_q_string_rownum("SELECT q'{it's where rownum}' FROM big", true)]
    #[case::in_a_comment("SELECT * FROM big -- WHERE ROWNUM < 2", true)]
    fn an_oracle_query_that_bounds_itself_is_not_cut(#[case] query: &str, #[case] cut: bool) {
        assert_eq!(
            cut_on_the_rows(&DatabaseType::Oracle, query),
            cut,
            "{query}"
        );
    }

    /// `--max-rows` past the largest bigint is "no limit" on every engine: the
    /// statement is sent as typed, never with a `LIMIT` the engine rejects.
    #[rstest]
    #[case::sqlite(DatabaseType::SQLite)]
    #[case::postgres(DatabaseType::PostgreSQL)]
    #[case::mysql(DatabaseType::MySQL)]
    #[case::mongodb(DatabaseType::MongoDB)]
    #[case::clickhouse(DatabaseType::ClickHouse)]
    #[case::sql_server(DatabaseType::SqlServer)]
    fn a_limit_past_the_largest_bigint_adds_no_limit(#[case] db_type: DatabaseType) {
        let sql = "SELECT * FROM t";
        for limit in [usize::MAX, i64::MAX as usize + 1] {
            assert_eq!(add_engine_default_limit(&db_type, sql, limit), sql);
        }
        assert!(add_engine_default_limit(&db_type, sql, 100) != sql);
    }

    /// Extreme values never overflow: no probe past the largest bigint, and a
    /// timeout too long to count is no backstop.
    #[rstest]
    #[case::normal(100, true, Some(100))]
    #[case::off(0, true, None)]
    #[case::not_applied(100, false, None)]
    #[case::bigint_max(i64::MAX as usize, true, None)]
    #[case::usize_max(usize::MAX, true, None)]
    #[case::just_below(i64::MAX as usize - 1, true, Some(i64::MAX as usize - 1))]
    fn the_probe_limit_has_a_ceiling(
        #[case] limit: usize,
        #[case] applied: bool,
        #[case] expected: Option<usize>,
    ) {
        assert_eq!(probe_limit(limit, applied), expected);
        if let Some(limit) = probe_limit(limit, applied) {
            assert!(limit.checked_add(1).is_some_and(|n| n <= i64::MAX as usize));
        }
    }

    #[rstest]
    #[case::fetch_first(
        DatabaseType::PostgreSQL,
        "SELECT * FROM t ORDER BY a FETCH FIRST 3 ROWS ONLY",
        true
    )]
    #[case::for_update(DatabaseType::MySQL, "SELECT * FROM t WHERE id = 1 FOR UPDATE", true)]
    #[case::for_share(DatabaseType::PostgreSQL, "select * from t for share", true)]
    #[case::lock_in_share(DatabaseType::MySQL, "SELECT * FROM t LOCK IN SHARE MODE", true)]
    #[case::clickhouse_format(DatabaseType::ClickHouse, "SELECT * FROM t FORMAT JSON", true)]
    #[case::clickhouse_settings(
        DatabaseType::ClickHouse,
        "SELECT * FROM t SETTINGS max_threads = 1",
        true
    )]
    #[case::format_elsewhere(DatabaseType::PostgreSQL, "SELECT format('%s', a) FROM t", false)]
    #[case::plain(DatabaseType::PostgreSQL, "SELECT * FROM t", false)]
    #[case::own_limit(DatabaseType::PostgreSQL, "SELECT * FROM t LIMIT 3", false)]
    #[case::in_a_string(
        DatabaseType::PostgreSQL,
        "SELECT 'for update', \"fetch\" FROM t -- fetch first",
        false
    )]
    #[case::not_a_select(DatabaseType::PostgreSQL, "UPDATE t SET a = 1 -- for update", false)]
    fn a_trailing_clause_blocks_the_text_limit(
        #[case] db_type: DatabaseType,
        #[case] query: &str,
        #[case] blocked: bool,
    ) {
        assert_eq!(
            limit_blocked_by_trailing_clause(&db_type, query),
            blocked,
            "{query}"
        );
        if blocked {
            // and the text is left alone
            assert_eq!(add_engine_default_limit(&db_type, query, 5), query);
        }
    }

    #[test]
    fn a_huge_timeout_is_no_backstop_instead_of_an_overflow() {
        let grace = Duration::from_secs(3);
        assert_eq!(
            backstop(Duration::from_secs(2), grace),
            Some(Duration::from_secs(5))
        );
        assert_eq!(backstop(Duration::from_secs(u64::MAX), grace), None);
        assert_eq!(
            backstop(Duration::from_secs(2), Duration::ZERO),
            Some(Duration::from_secs(2))
        );
    }
}

#[cfg(test)]
mod mongo_command_tests {
    use super::*;
    use dbcrust_core::database::DatabaseError;
    use rstest::rstest;

    // -- MongoDB metadata commands ----------------------------------------

    type FakeIndexes = std::result::Result<Vec<&'static str>, &'static str>;

    struct FakeCatalog {
        /// collection -> its indexes, or the failure listIndexes gives
        collections: Vec<(&'static str, FakeIndexes)>,
    }

    #[async_trait::async_trait]
    impl dbcrust_core::database::MetadataProvider for FakeCatalog {
        async fn get_schemas(&self) -> std::result::Result<Vec<String>, DatabaseError> {
            Ok(Vec::new())
        }
        async fn get_tables(
            &self,
            _schema: Option<&str>,
        ) -> std::result::Result<Vec<String>, DatabaseError> {
            Ok(self
                .collections
                .iter()
                .map(|(n, _)| n.to_string())
                .collect())
        }
        async fn get_columns(
            &self,
            _table: &str,
            _schema: Option<&str>,
        ) -> std::result::Result<Vec<String>, DatabaseError> {
            Ok(Vec::new())
        }
        async fn get_functions(
            &self,
            _schema: Option<&str>,
        ) -> std::result::Result<Vec<String>, DatabaseError> {
            Ok(Vec::new())
        }
        async fn get_table_details(
            &self,
            table: &str,
            _schema: Option<&str>,
        ) -> std::result::Result<TableDetails, DatabaseError> {
            let (_, indexes) = self
                .collections
                .iter()
                .find(|(name, _)| *name == table)
                .unwrap();
            let indexes = indexes.clone().map_err(|message| {
                DatabaseError::MetadataError(format!(
                    "Failed to list indexes of '{table}': {message}"
                ))
            })?;
            Ok(TableDetails {
                name: table.to_string(),
                schema: String::new(),
                columns: Vec::new(),
                indexes: indexes
                    .into_iter()
                    .map(|name| dbcrust_core::model::IndexInfo {
                        name: name.to_string(),
                        index_type: "INDEX".to_string(),
                        is_primary: name == "_id_",
                        is_unique: name == "_id_",
                        predicate: None,
                        definition: format!("{{ \"{name}\": 1 }}"),
                        constraint_def: None,
                    })
                    .collect(),
                full_name: table.to_string(),
                check_constraints: Vec::new(),
                foreign_keys: Vec::new(),
                referenced_by: Vec::new(),
                nested_field_details: std::collections::HashMap::new(),
            })
        }
        fn supports_explain(&self) -> bool {
            false
        }
        fn default_schema(&self) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn mongo_collections_come_from_the_provider_sorted_without_system_ones() {
        let catalog = FakeCatalog {
            collections: vec![
                ("orders", Ok(vec!["_id_"])),
                ("system.views", Ok(vec![])),
                ("accounts", Ok(vec![])),
            ],
        };
        let rows = mongo_collection_rows(&catalog).await.unwrap();
        assert_eq!(
            rows,
            vec![
                vec!["Collection Name".to_string()],
                vec!["accounts".to_string()],
                vec!["orders".to_string()],
            ]
        );
    }

    #[tokio::test]
    async fn mongo_indexes_span_collections_and_skip_the_id_index() {
        let catalog = FakeCatalog {
            collections: vec![
                ("orders", Ok(vec!["_id_", "status_1", "user_1"])),
                ("accounts", Ok(vec!["_id_", "email_1"])),
                ("empty", Ok(vec!["_id_"])),
            ],
        };
        let rows = mongo_index_rows(&catalog).await.unwrap();
        let names: Vec<(&str, &str)> = rows
            .iter()
            .skip(1)
            .map(|row| (row[0].as_str(), row[1].as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("accounts", "email_1"),
                ("orders", "status_1"),
                ("orders", "user_1")
            ]
        );
        assert_eq!(rows[0], ["Collection", "Index Name", "Keys"]);
        assert_eq!(rows[1][2], r#"{ "email_1": 1 }"#);
    }

    #[tokio::test]
    async fn a_failing_index_lookup_fails_the_listing_instead_of_hiding_the_collection() {
        let catalog = FakeCatalog {
            collections: vec![
                ("orders", Ok(vec!["_id_", "status_1"])),
                ("locked", Err("not authorized")),
            ],
        };
        let error = mongo_index_rows(&catalog).await.unwrap_err().to_string();
        assert!(error.contains("locked"), "{error}");
        assert!(error.contains("not authorized"), "{error}");
    }

    // -- MongoDB command text --------------------------------------------

    #[rstest]
    #[case("orders", None, None, None, "db.orders.find({})")]
    #[case(
        "orders",
        Some(r#"{"a": 1}"#),
        None,
        Some(5),
        r#"db.orders.find({"a": 1}).limit(5)"#
    )]
    #[case(
        "orders",
        Some(r#"{"a": 1}"#),
        Some(r#"{"b": 1}"#),
        Some(2),
        r#"db.orders.find({"a": 1}, {"b": 1}).limit(2)"#
    )]
    fn mongo_find_text_limits_with_a_method_call(
        #[case] collection: &str,
        #[case] filter: Option<&str>,
        #[case] projection: Option<&str>,
        #[case] limit: Option<i64>,
        #[case] expected: &str,
    ) {
        let query = mongo_find_command(collection, filter, projection, limit).unwrap();
        assert_eq!(query, expected);
        // …and the driver's grammar reads it back as the same find
        let dbcrust_core::mongodb_command::MongoCommand::Find(find) =
            dbcrust_core::mongodb_command::parse(&query).unwrap()
        else {
            panic!("not a find: {query}");
        };
        assert_eq!(find.collection, collection);
        assert_eq!(find.limit, limit);
    }

    #[rstest]
    #[case("orders", None, None, Some(0))]
    #[case("orders", None, None, Some(-1))]
    #[case("orders", Some("{"), None, None)]
    #[case("orders", None, Some("[1]"), None)]
    #[case("orders.find({}).limit(1); db.other", None, None, None)]
    fn mongo_find_text_rejects_input_the_driver_would_misread(
        #[case] collection: &str,
        #[case] filter: Option<&str>,
        #[case] projection: Option<&str>,
        #[case] limit: Option<i64>,
    ) {
        assert!(mongo_find_command(collection, filter, projection, limit).is_err());
    }

    #[rstest]
    #[case(r#"db.runCommand({ createIndexes: "orders", indexes: [] })"#)]
    #[case(r#"db.runCommand({ dropIndexes: "orders", index: "x" })"#)]
    fn index_commands_are_not_silently_accepted(#[case] query: &str) {
        // The driver answers these with an error (they used to come back as a
        // successful table whose only cell said "Unsupported").
        assert!(dbcrust_core::mongodb_command::parse(query).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// A library (the Python API) never prompts and never writes to stdout by
    /// itself; the CLI does both.
    #[tokio::test]
    async fn oracle_over_tls_is_not_tunnelled() {
        let info = ConnectionInfo::parse_url("oracle+tcps://scott:pw@db.internal/ORCL").unwrap();
        let tunnel = SSHTunnelConfig {
            enabled: true,
            ssh_host: "bastion.invalid".to_string(),
            ..Default::default()
        };
        let error = Database::from_connection_info_with_config(
            info,
            None,
            None,
            Some(tunnel),
            FrontendMode::Gui,
            &crate::config::Config::default(),
        )
        .await
        .err()
        .expect("refused before anything connects");
        assert!(error.to_string().contains("SSH tunnel"), "{error}");
    }

    #[test]
    fn library_mode_has_no_prompts_and_no_stdout_status() {
        assert!(!FrontendMode::Library.allows_stdout_status());
        assert!(FrontendMode::Library.terminal_ui().is_none());
        assert!(!FrontendMode::Gui.allows_stdout_status());
        assert!(FrontendMode::Cli.allows_stdout_status());
    }

    // -- docker:// pinning (the connect flow lives here, the daemon code in
    // `dbcrust-docker`) ---------------------------------------------------

    #[test]
    fn ssh_tunnel_settings_drop_the_password_and_disabled_tunnels() {
        let mut db = Database::new_for_test();
        let tunnel = SSHTunnelConfig {
            enabled: true,
            ssh_host: "jump.example.com".to_string(),
            ssh_password: Some("hunter2".to_string()),
            ..Default::default()
        };
        db.set_ssh_tunnel_settings(Some(&tunnel));
        let kept = db.ssh_tunnel_settings().expect("enabled tunnel is kept");
        assert_eq!(kept.ssh_host, "jump.example.com");
        assert!(kept.ssh_password.is_none());

        let disabled = SSHTunnelConfig {
            enabled: false,
            ..tunnel
        };
        db.set_ssh_tunnel_settings(Some(&disabled));
        assert!(db.ssh_tunnel_settings().is_none());
    }

    // -- builds without an add-on or a connector ---------------------------

    #[cfg(not(feature = "docker"))]
    #[tokio::test]
    async fn docker_urls_say_docker_is_not_compiled() {
        let error = Database::from_url("docker://some-container/app", None, None)
            .await
            .err()
            .expect("docker:// cannot connect without the feature");
        assert_eq!(
            error.downcast_ref::<crate::features::FeatureNotCompiled>(),
            Some(&crate::features::FeatureNotCompiled::Docker)
        );
        assert!(error.to_string().contains("`docker` cargo feature"));
    }

    #[tokio::test]
    async fn a_disabled_engine_says_which_feature_provides_it() {
        // Engines are features of `dbcrust-drivers`, unified across the build
        if dbcrust_drivers::is_compiled(&DatabaseType::MongoDB) {
            return;
        }
        let error = Database::from_url("mongodb://localhost:27017/app", None, None)
            .await
            .err()
            .expect("MongoDB cannot connect without the feature");
        let text = error.to_string();
        assert!(
            text.contains("MongoDB support is not compiled into this build"),
            "{text}"
        );
        assert!(text.contains("`mongodb` cargo feature"), "{text}");
    }

    #[tokio::test]
    async fn file_formats_name_the_files_feature() {
        if dbcrust_drivers::is_compiled(&DatabaseType::CSV) {
            return;
        }
        let error = Database::from_url("csv:///tmp/does-not-matter.csv", None, None)
            .await
            .err()
            .expect("CSV cannot connect without the feature");
        assert!(
            error.to_string().contains("`files` cargo feature"),
            "{error}"
        );
    }

    #[cfg(feature = "docker")]
    #[tokio::test]
    async fn a_pinned_daemon_is_used_whatever_the_current_context_is() {
        // The current daemon (whatever it is here) is not consulted: the
        // pin names a socket that doesn't exist, and that is what fails.
        let mut template =
            dbcrust_core::docker_target::DockerTarget::parse("docker://some-container")
                .unwrap()
                .to_connection_info();
        template.options.insert(
            dbcrust_core::docker_target::PINNED_DAEMON_OPTION.to_string(),
            "unix:///nonexistent/dbcrust-pinned.sock".to_string(),
        );
        let error = match Database::connect_docker_container(
            &template,
            |_| {},
            |_| async { Err::<Database, _>("unreachable".into()) },
        )
        .await
        {
            Ok(_) => panic!("a missing daemon cannot connect"),
            Err(e) => e,
        };
        let text = error.to_string();
        assert!(text.contains("dbcrust-pinned.sock"), "{text}");
        assert!(matches!(
            error.downcast_ref::<dbcrust_docker::docker::DockerError>(),
            Some(dbcrust_docker::docker::DockerError::DaemonUnavailable { .. })
        ));
    }

    #[cfg(feature = "docker")]
    #[test]
    fn a_pin_that_cannot_be_used_is_an_error_not_a_fallback() {
        let mut template = dbcrust_core::docker_target::DockerTarget::parse("docker://c")
            .unwrap()
            .to_connection_info();
        template.options.insert(
            dbcrust_core::docker_target::PINNED_DAEMON_OPTION.to_string(),
            "ssh://me@host".to_string(),
        );
        let error = futures_util::FutureExt::now_or_never(Database::connect_docker_container(
            &template,
            |_| {},
            |_| async { Err::<Database, _>("unreachable".into()) },
        ))
        .expect("fails before any await")
        .err()
        .expect("error");
        assert!(matches!(
            error.downcast_ref::<dbcrust_docker::docker::DockerError>(),
            Some(dbcrust_docker::docker::DockerError::Endpoint(_))
        ));
    }

    #[rstest]
    fn test_is_query_explainable() {
        // Simple select statement - should be explainable
        assert!(is_query_explainable("SELECT * FROM users"));
        assert!(is_query_explainable("select * from users"));
        assert!(is_query_explainable("WITH t AS (SELECT 1) SELECT * FROM t"));

        // DDL and other commands - should not be explainable
        assert!(!is_query_explainable("CREATE TABLE users (id INT)"));
        assert!(!is_query_explainable("INSERT INTO users VALUES (1)"));
        assert!(!is_query_explainable("UPDATE users SET name='john'"));
        assert!(!is_query_explainable("DELETE FROM users"));
        assert!(!is_query_explainable("DROP TABLE users"));
        assert!(!is_query_explainable("TRUNCATE users"));
        assert!(!is_query_explainable("BEGIN"));
        assert!(!is_query_explainable("COMMIT"));
        assert!(!is_query_explainable("ROLLBACK"));
        assert!(!is_query_explainable("-- comment only"));
    }

    #[test]
    fn only_a_top_level_limit_is_the_statements_own() {
        for query in [
            "select * from t limit 5",
            "SELECT * FROM t ORDER BY a LIMIT 5 OFFSET 2",
            "with w as (select 1) select * from w limit 3",
            "select * from t -- limit\n limit 1",
        ] {
            assert!(has_own_limit(query), "{query}");
        }
        for query in [
            "with w as (select * from t limit 10) select * from w",
            "select * from t where a in (select a from u limit 3)",
            "select 'limit' as x from t",
            "select * from (select * from t limit 4) s",
            "select * from t /* limit 1 */",
        ] {
            assert!(!has_own_limit(query), "{query}");
        }
    }

    #[test]
    fn explain_mode_sees_through_comments_and_parentheses() {
        for query in [
            "/* x */ select 1",
            "-- x\nselect 1",
            "(select 1)",
            "  ( /* c */ select 1) union (select 2)",
            "/* a */ -- b\n WITH t AS (SELECT 1) SELECT * FROM t",
        ] {
            assert!(is_query_explainable(query), "{query}");
        }
        for query in [
            "/* select */ delete from t",
            "-- select\ninsert into t values (1)",
            "/* a /* b */ select */ delete from t",
            "/*!50000 select */ delete from t",
            "\u{feff}SELECT 1",
        ] {
            assert!(!is_query_explainable(query), "{query}");
        }
        // what runs although it cannot be explained
        let mysql = DatabaseType::MySQL;
        for query in [
            "desc t",
            "DESCRIBE t",
            "desc shop.t",
            "desc t name",
            "desc `my t`",
            "table t",
            "table t order by a limit 2",
            "values row(1, 'into')",
            "use shop",
            "use `my db`;",
            "begin",
            "commit work",
            "/* x */ rollback",
            "start transaction",
        ] {
            assert!(is_harmless_unexplainable(query, &mysql), "{query}");
        }
        for query in [
            "delete from t",
            "start slave",
            "insert into t values (1)",
            // only the first word is harmless: the rest is not
            "table t into outfile '/tmp/x'",
            "table t INTO @a",
            "values row(1) into outfile '/tmp/x'",
            "table t /*!50000 into outfile '/tmp/x' */",
            "values (1) /*M! into outfile '/tmp/x' */",
            "table t --into outfile '/tmp/x'",
            "table t; delete from t",
            "use db delete from t",
            "use a b",
            "commit delete from t",
            "begin delete from t end",
            "rollback to savepoint x",
            "desc analyze select 1",
            "desc analyze t",
            "desc select * from t",
            "desc t into outfile 'x'",
            "describe t; drop table t",
            "table t 'unterminated",
        ] {
            assert!(!is_harmless_unexplainable(query, &mysql), "{query}");
        }
        // other engines: transaction words only, and nothing after them
        for engine in [DatabaseType::SqlServer, DatabaseType::PostgreSQL] {
            for query in [
                "begin",
                "commit tran",
                "rollback transaction",
                "begin work;",
            ] {
                assert!(is_harmless_unexplainable(query, &engine), "{query}");
            }
            for query in [
                "begin delete from t end",
                "use db",
                "use db delete from t",
                "commit delete from t",
                "desc t",
                "table t",
                "values (1)",
            ] {
                assert!(!is_harmless_unexplainable(query, &engine), "{query}");
            }
        }
    }

    #[rstest]
    fn test_leading_sql_keyword() {
        assert_eq!(leading_sql_keyword("SELECT 1"), Some("select".into()));
        assert_eq!(
            leading_sql_keyword("  -- comment\n  select 1"),
            Some("select".into())
        );
        assert_eq!(
            leading_sql_keyword("/* block */ INSERT INTO t VALUES (1)"),
            Some("insert".into())
        );
        assert_eq!(leading_sql_keyword("-- only a comment"), None);
        assert_eq!(leading_sql_keyword("/* unterminated"), None);
        assert_eq!(
            leading_sql_keyword("/* a /* b */ select */ delete from t"),
            None
        );
        assert_eq!(
            leading_sql_keyword("/*!50000 select */ delete from t"),
            None
        );
        assert_eq!(leading_sql_keyword("\u{feff}SELECT 1"), None);
        assert_eq!(leading_sql_keyword("(SELECT 1)"), None);
        assert_eq!(leading_sql_keyword(""), None);
    }

    #[rstest]
    #[case("SELECT * FROM t", "SELECT TOP (100) * FROM t")]
    #[case(
        "select a, b from t where x = 1;",
        "select TOP (100) a, b from t where x = 1;"
    )]
    #[case("  SELECT DISTINCT a FROM t", "  SELECT DISTINCT TOP (100) a FROM t")]
    #[case("SELECT ALL a FROM t", "SELECT ALL TOP (100) a FROM t")]
    #[case("SELECT\n  a\nFROM t", "SELECT TOP (100)\n  a\nFROM t")]
    #[case("SELECT * FROM t -- note", "SELECT TOP (100) * FROM t -- note")]
    fn test_add_default_top_caps_plain_selects(#[case] query: &str, #[case] expected: &str) {
        assert_eq!(add_default_top(query, 100), expected);
    }

    #[rstest]
    #[case("SELECT TOP 5 * FROM t")]
    #[case("SELECT * FROM t ORDER BY a OFFSET 5 ROWS FETCH NEXT 5 ROWS ONLY")]
    #[case("SELECT a FROM t UNION SELECT a FROM u")]
    #[case("SELECT * INTO #copy FROM t")]
    #[case("SELECT * FROM t FOR JSON PATH")]
    #[case("SELECT COUNT(*) FROM t")]
    #[case("SELECT 1; SELECT 2")]
    #[case("WITH c AS (SELECT 1 AS n) SELECT n FROM c")]
    #[case("INSERT INTO t SELECT * FROM s")]
    #[case("SELECTED")]
    #[case("-- c\nSELECT * FROM t")]
    fn test_add_default_top_leaves_everything_else_alone(#[case] query: &str) {
        assert_eq!(add_default_top(query, 100), query);
        assert_eq!(add_default_top("SELECT * FROM t", 0), "SELECT * FROM t");
    }

    #[rstest]
    #[case("SELECT * FROM cpu", "SELECT * FROM cpu LIMIT 100")]
    #[case(
        "SELECT mean(usage) FROM cpu WHERE time > now() - 1h GROUP BY time(5m);",
        "SELECT mean(usage) FROM cpu WHERE time > now() - 1h GROUP BY time(5m) LIMIT 100;"
    )]
    #[case("SELECT * FROM cpu LIMIT 5", "SELECT * FROM cpu LIMIT 5")]
    #[case(
        "SELECT * FROM cpu LIMIT 5 OFFSET 5",
        "SELECT * FROM cpu LIMIT 5 OFFSET 5"
    )]
    #[case(
        "SELECT * FROM cpu GROUP BY * SLIMIT 2",
        "SELECT * FROM cpu GROUP BY * SLIMIT 2"
    )]
    #[case(
        "SELECT * FROM cpu tz('Europe/Paris')",
        "SELECT * FROM cpu tz('Europe/Paris')"
    )]
    #[case("SELECT * INTO copy FROM cpu", "SELECT * INTO copy FROM cpu")]
    #[case("SHOW MEASUREMENTS", "SHOW MEASUREMENTS")]
    #[case(
        "from(bucket: \"b\") |> range(start: -1h)",
        "from(bucket: \"b\") |> range(start: -1h)"
    )]
    fn test_influxql_default_limit_leaves_clauses_alone(
        #[case] query: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(add_default_limit_influxql(query, 100), expected);
    }

    #[test]
    fn test_dynamodb_partiql_gets_no_auto_limit() {
        use dbcrust_core::database::DatabaseType;
        let sql = "SELECT * FROM \"Orders\" WHERE customer = 'a'";
        assert_eq!(
            add_engine_default_limit(&DatabaseType::DynamoDB, sql, 100),
            sql
        );
        let insights = "fields @message | limit 5";
        assert_eq!(
            add_engine_default_limit(&DatabaseType::CloudWatchLogs, insights, 100),
            insights
        );
        assert_eq!(
            add_engine_default_limit(&DatabaseType::PostgreSQL, "SELECT 1", 100),
            "SELECT 1 LIMIT 100"
        );
    }

    #[rstest]
    fn test_add_default_limit_only_touches_plain_selects() {
        // Plain SELECTs get the limit
        assert_eq!(
            add_default_limit("SELECT * FROM users", 100),
            "SELECT * FROM users LIMIT 100"
        );
        assert_eq!(
            add_default_limit("SELECT * FROM users;", 100),
            "SELECT * FROM users LIMIT 100;"
        );
        // Word-boundary check: identifiers containing "limit" don't suppress it
        assert_eq!(
            add_default_limit("SELECT rate_limit FROM quotas", 100),
            "SELECT rate_limit FROM quotas LIMIT 100"
        );

        // Existing LIMIT, count(), or disabled limit leave the query alone
        assert_eq!(
            add_default_limit("SELECT * FROM users LIMIT 5", 100),
            "SELECT * FROM users LIMIT 5"
        );
        assert_eq!(
            add_default_limit("SELECT count(*) FROM users", 100),
            "SELECT count(*) FROM users"
        );
        assert_eq!(
            add_default_limit("SELECT * FROM users", 0),
            "SELECT * FROM users"
        );

        // DML/DDL containing a SELECT must never be rewritten
        for q in [
            "INSERT INTO archive SELECT * FROM big_table",
            "CREATE TABLE copy AS SELECT * FROM src",
            "DELETE FROM t WHERE id IN (SELECT id FROM dead)",
            "UPDATE t SET v = (SELECT max(v) FROM s)",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "EXPLAIN SELECT * FROM users",
        ] {
            assert_eq!(add_default_limit(q, 100), q, "must not rewrite: {q}");
        }
    }

    // -- metadata_timeout_seconds ------------------------------------------

    use crate::metadata_timeout::testing::{FakeClient, FakeMeta};

    const SHORT: std::time::Duration = std::time::Duration::from_millis(60);

    /// A database over a fake client whose catalog requests for the tables in
    /// `stall` never answer, with a short injected limit.
    fn oracle_answering(rows: usize, explicit: Option<usize>) -> Database {
        let mut db = Database::new_for_test();
        db.database_client = Some(Box::new(FakeClient::oracle(FakeMeta::default(), rows)));
        if let Some(limit) = explicit {
            db.default_limit = limit;
            db.explicit_row_limit = true;
        }
        db
    }

    /// Oracle text gets no `LIMIT`: the rows are cut here, on the path the
    /// desktop app uses and on the printed one, and both say so.
    #[rstest]
    #[case::more_than_the_default("select * from t", 101, None, Some(100))]
    #[case::exactly_the_default("select * from t", 100, None, None)]
    #[case::its_own_bound("select * from t fetch first 200 rows only", 200, None, None)]
    #[case::vector_search("select * from t fetch approx first 200 rows only", 200, None, None)]
    #[case::exact_search("select * from t FETCH EXACT NEXT 200 ROWS ONLY", 200, None, None)]
    #[case::explicit_over_fetch(
        "select q'[it's limit]' from big fetch first 200 rows only",
        200,
        Some(5),
        Some(5)
    )]
    #[case::exactly_the_explicit("select * from t", 5, Some(5), None)]
    #[case::one_past_the_explicit("select * from t", 6, Some(5), Some(5))]
    #[tokio::test]
    async fn an_oracle_result_is_cut_on_the_rows(
        #[case] query: &str,
        #[case] rows: usize,
        #[case] explicit: Option<usize>,
        #[case] cut: Option<usize>,
    ) {
        let mut db = oracle_answering(rows, explicit);
        let result = db.execute_query_structured(query).await.expect("rows");
        assert_eq!(db.structured_cut(), cut);
        assert_eq!(result.rows.len(), cut.unwrap_or(rows));

        let printed = db
            .execute_query_with_info(query)
            .await
            .expect("printed rows");
        assert_eq!(printed.more_rows, cut.is_some());
        // the header and the rows
        assert_eq!(printed.data.len(), cut.unwrap_or(rows) + 1);
    }

    /// What a caller typed is folded as Oracle folds it, quoted names apart.
    #[rstest]
    #[case("emp", Some("hr"), "details:HR.EMP")]
    #[case("\"emp\"", None, "details:-.emp")]
    #[tokio::test]
    async fn an_oracle_table_named_by_a_caller_is_folded(
        #[case] table: &str,
        #[case] schema: Option<&str>,
        #[case] call: &str,
    ) {
        let meta = FakeMeta::default();
        let mut db = Database::new_for_test();
        db.database_client = Some(Box::new(FakeClient::oracle(meta.clone(), 1)));
        db.get_table_details_in_schema(table, schema)
            .await
            .expect("details");
        assert_eq!(meta.calls(), [call]);
    }

    fn database_over(meta: &FakeMeta) -> Database {
        let mut db = Database::new_for_test();
        db.database_client = Some(Box::new(FakeClient::new(meta.clone())));
        db.metadata_timeout = SHORT;
        db.explicit_metadata_timeout = SHORT;
        db
    }

    async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(10), future)
            .await
            .expect("a stalled catalog request was not stopped by the metadata limit")
    }

    /// The setting is read from the config the database is built with, and
    /// only completion uses it as it is: explicit commands never get less than
    /// a minute.
    #[rstest::rstest]
    #[case(3, 3, 60)]
    #[case(10, 10, 60)]
    #[case(120, 120, 120)]
    #[case(0, 10, 60)] // handwritten zero: the default, then the floor
    fn the_limits_come_from_the_config_the_database_was_built_with(
        #[case] configured: u64,
        #[case] completion: u64,
        #[case] explicit: u64,
    ) {
        let mut config = crate::config::Config::default();
        config.metadata_timeout_seconds = configured;
        let db = Database::new_for_test_with_config(&config);
        assert_eq!(
            db.metadata_timeout,
            std::time::Duration::from_secs(completion)
        );
        assert_eq!(
            db.explicit_metadata_timeout,
            std::time::Duration::from_secs(explicit)
        );
    }

    /// A catalog that is slow but works: completion (short limit) gives up,
    /// everything asked for explicitly waits for the answer.
    #[tokio::test]
    async fn a_slow_catalog_fails_completion_but_not_explicit_commands() {
        let meta = FakeMeta {
            delay: Some(std::time::Duration::from_millis(250)),
            ..FakeMeta::default()
        };
        let mut db = database_over(&meta);
        db.metadata_timeout = SHORT;
        db.explicit_metadata_timeout = std::time::Duration::from_secs(5);

        assert!(
            bounded(db.get_tables_and_views_for_completion(None))
                .await
                .is_err()
        );
        assert!(bounded(db.get_schemas_for_completion()).await.is_err());
        assert!(
            bounded(db.get_columns_for_completion("orders"))
                .await
                .is_err()
        );
        assert!(
            bounded(
                db.completion_metadata_provider()
                    .unwrap()
                    .get_search_qualifiers()
            )
            .await
            .is_err()
        );

        assert_eq!(
            bounded(db.get_tables_and_views(None)).await.unwrap(),
            ["orders"]
        );
        assert_eq!(bounded(db.get_schemas()).await.unwrap(), ["public"]);
        assert_eq!(bounded(db.get_columns("orders")).await.unwrap(), ["id"]);
        assert_eq!(bounded(db.list_tables()).await.unwrap().len(), 2);
        assert!(bounded(db.get_table_details("orders")).await.is_ok());
        let schema_browser = db.metadata_provider().unwrap();
        assert_eq!(
            bounded(schema_browser.get_tables(None)).await.unwrap(),
            ["orders"]
        );
    }

    #[tokio::test]
    async fn stalled_catalog_reads_fail_instead_of_waiting_forever() {
        let meta = FakeMeta::stalling(&["*"]);
        let mut db = database_over(&meta);

        for error in [
            bounded(db.list_tables()).await.err().map(|e| e.to_string()),
            bounded(db.get_schemas()).await.err().map(|e| e.to_string()),
            bounded(db.get_tables_and_views(None))
                .await
                .err()
                .map(|e| e.to_string()),
            bounded(db.get_functions(None))
                .await
                .err()
                .map(|e| e.to_string()),
            bounded(db.get_columns_for_table("orders", None))
                .await
                .err()
                .map(|e| e.to_string()),
            bounded(db.get_table_details("orders"))
                .await
                .err()
                .map(|e| e.to_string()),
            bounded(db.get_table_details_in_schema("orders", Some("public")))
                .await
                .err()
                .map(|e| e.to_string()),
        ] {
            let text = error.expect("a stalled request must fail");
            assert!(
                text.contains("timed out") && text.contains("0.06 seconds"),
                "{text}"
            );
        }
    }

    /// The dotted-name retry is for "that table does not exist under the
    /// schema reading", not for a catalog that stopped answering.
    #[tokio::test]
    async fn a_timeout_is_not_retried_under_another_spelling() {
        // Control: the retry still happens when the first reading just misses
        let healthy = FakeMeta::default();
        let mut db = database_over(&healthy);
        let found = bounded(db.get_table_details("dotted.name")).await.unwrap();
        assert!(!found.columns.is_empty());
        assert_eq!(
            healthy.calls(),
            ["details:dotted.name", "details:-.dotted.name"]
        );
        let columns = bounded(db.get_columns("dotted.name")).await.unwrap();
        assert_eq!(columns, ["id"]);

        // The first reading stalls: one attempt, then the error
        let stalled = FakeMeta::stalling(&["name"]);
        let mut db = database_over(&stalled);
        assert!(bounded(db.get_table_details("dotted.name")).await.is_err());
        assert!(bounded(db.get_columns("dotted.name")).await.is_err());
        assert_eq!(
            stalled.calls(),
            ["details:dotted.name", "columns:dotted.name"]
        );
    }

    /// One stalled table costs one limit and comes back `None`; the others are
    /// answered and the order of the input is kept.
    #[tokio::test]
    async fn bulk_details_degrade_per_table_and_keep_order() {
        let meta = FakeMeta::stalling(&["stuck"]);
        let db = database_over(&meta);
        let names: Vec<String> = ["alpha", "stuck", "beta", "gamma"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        let started = std::time::Instant::now();
        let out = bounded(db.get_table_details_bulk(&names)).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let summary: Vec<(&str, bool)> =
            out.iter().map(|(n, d)| (n.as_str(), d.is_some())).collect();
        assert_eq!(
            summary,
            [
                ("alpha", true),
                ("stuck", false),
                ("beta", true),
                ("gamma", true)
            ]
        );
        assert_eq!(meta.dropped.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Statements are not metadata requests: they run at the same time as a
    /// catalog that never answers, and the limit never touches them.
    #[tokio::test]
    async fn the_metadata_limit_does_not_apply_to_queries() {
        let meta = FakeMeta::stalling(&["*"]);
        let mut db = database_over(&meta);
        db.metadata_timeout = std::time::Duration::from_millis(1);
        db.explicit_metadata_timeout = std::time::Duration::from_millis(1);
        let rows = bounded(db.execute_query("SELECT 1 AS one")).await.unwrap();
        assert_eq!(rows[0], ["one"]);
        assert!(meta.calls().is_empty(), "a query never reads the catalog");
    }

    #[test]
    fn the_accessor_is_none_without_a_connection() {
        assert!(Database::new_for_test().metadata_provider().is_none());
    }
}
