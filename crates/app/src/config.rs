use chrono::{DateTime, Utc};
use dbcrust_core::database::{ConnectionInfo, DatabaseType, DatabaseTypeExt};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::debug;
use url::Url;

// Option-key helpers live in `dbcrust_core::options`; re-exported for the paths that
// predate the split (`crate::config::is_dbcrust_internal_connection_option`).
use dbcrust_core::options::PASSWORD_COMMAND_OPTION_KEYS;
pub use dbcrust_core::options::{
    is_dbcrust_internal_connection_option, is_password_command_option_key,
};

fn append_connection_options(url: &str, options: &HashMap<String, String>) -> String {
    let filtered_options: Vec<_> = options
        .iter()
        .filter(|(key, _)| !is_dbcrust_internal_connection_option(key))
        .collect();

    if filtered_options.is_empty() {
        return url.to_string();
    }

    let Ok(mut parsed_url) = Url::parse(url) else {
        return url.to_string();
    };

    {
        let mut query_pairs = parsed_url.query_pairs_mut();
        for (key, value) in filtered_options {
            query_pairs.append_pair(key, value);
        }
    }

    parsed_url.to_string()
}

/// Extract a configured password command from URL/session options, if present.
pub fn password_command_from_options(options: &HashMap<String, String>) -> Option<&str> {
    for key in PASSWORD_COMMAND_OPTION_KEYS {
        if let Some(value) = options.get(key)
            && !value.trim().is_empty()
        {
            return Some(value.as_str());
        }
    }

    options
        .iter()
        .find(|(key, value)| is_password_command_option_key(key) && !value.trim().is_empty())
        .map(|(_, value)| value.as_str())
}

/// Execute a password command and return stdout with trailing line endings removed.
pub fn resolve_password_command(command_str: &str) -> Result<String, String> {
    use std::process::Command;

    let command_str = command_str.trim();
    if command_str.is_empty() {
        return Err("Password command is empty".to_string());
    }

    let output = if cfg!(target_os = "windows") {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", command_str]);
        crate::process::suppress_console_window(&mut cmd);
        cmd.output()
    } else {
        Command::new("sh").args(["-c", command_str]).output()
    }
    .map_err(|e| format!("Failed to execute password command: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.lines().next().unwrap_or("").trim();
        let detail = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        return Err(format!(
            "Password command failed with exit code {}{}",
            output.status.code().unwrap_or(-1),
            detail
        ));
    }

    let password = String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(&['\r', '\n'][..])
        .to_string();

    if password.is_empty() {
        return Err("Password command produced no output".to_string());
    }

    Ok(password)
}

/// Remove password command control options from a connection URL before driver use.
pub fn strip_password_command_options_from_url(url: &str) -> Result<String, String> {
    let mut parsed_url = Url::parse(url).map_err(|e| {
        format!(
            "Failed to parse connection URL '{}': {e}",
            dbcrust_core::password_sanitizer::redact_url(url)
        )
    })?;

    let mut removed_password_command = false;
    let retained_query_pairs: Vec<(String, String)> = parsed_url
        .query_pairs()
        .filter_map(|(key, value)| {
            if is_password_command_option_key(key.as_ref()) {
                removed_password_command = true;
                None
            } else {
                Some((key.into_owned(), value.into_owned()))
            }
        })
        .collect();

    if !removed_password_command {
        return Ok(url.to_string());
    }

    parsed_url.set_query(None);
    if !retained_query_pairs.is_empty() {
        let mut query_pairs = parsed_url.query_pairs_mut();
        for (key, value) in retained_query_pairs {
            query_pairs.append_pair(&key, &value);
        }
    }

    Ok(parsed_url.to_string())
}

/// The URL of a stored AWS-connector target (S3, DynamoDB) with its secrets put
/// back: the access key id and secret access key as user and password, secret
/// options (the session token) as query parameters. Built from the typed
/// connection, so the bucket or table, key prefix, endpoint, region and
/// transport come back exactly.
fn aws_url_with_credentials(
    database_type: &DatabaseType,
    host: Option<&str>,
    port: Option<u16>,
    user: &str,
    bucket: &str,
    prefix: Option<&str>,
    options: &HashMap<String, String>,
    secret: Option<&str>,
) -> Result<String, String> {
    let use_tls = options
        .get("tls")
        .is_none_or(|value| !value.eq_ignore_ascii_case("false"));
    let info = dbcrust_core::database::ConnectionInfo {
        database_type: database_type.clone(),
        host: host.map(str::to_string),
        port,
        use_tls,
        username: (!user.is_empty()).then(|| user.to_string()),
        database: (!bucket.is_empty()).then(|| bucket.to_string()),
        file_path: prefix.filter(|p| !p.is_empty()).map(str::to_string),
        options: options
            .iter()
            .filter(|(key, _)| !dbcrust_core::password_sanitizer::is_secret_option_key(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        ..Default::default()
    };
    let mut url = Url::parse(&info.to_url())
        .map_err(|e| format!("Failed to build the {database_type} connection URL: {e}"))?;
    if let Some(secret) = secret {
        dbcrust_core::password_sanitizer::set_url_password(&mut url, secret)
            .map_err(|_| "Failed to set the secret access key".to_string())?;
    }
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in options {
            if dbcrust_core::password_sanitizer::is_secret_option_key(key) && !value.is_empty() {
                query.append_pair(key, value);
            }
        }
    }
    Ok(url.to_string())
}

/// The URL of a stored Oracle target with its secrets put back: the password
/// and the secret options (`wallet_password`, `password_command`).
fn oracle_url_with_credentials(
    host: &str,
    port: u16,
    user: &str,
    dbname: &str,
    options: &HashMap<String, String>,
    password: Option<&str>,
) -> Result<String, String> {
    let info = dbcrust_core::database::ConnectionInfo {
        database_type: DatabaseType::Oracle,
        host: Some(host.to_string()),
        port: Some(port),
        username: (!user.is_empty()).then(|| user.to_string()),
        database: (!dbname.is_empty()).then(|| dbname.to_string()),
        use_tls: options.get("tls").is_some_and(|tls| tls == "tcps"),
        options: options.clone(),
        ..Default::default()
    };
    // `to_url` leaves every secret out: they are added back here
    let mut url = Url::parse(&info.to_url())
        .map_err(|e| format!("Failed to build the Oracle connection URL: {e}"))?;
    if let Some(password) = password {
        dbcrust_core::password_sanitizer::set_url_password(&mut url, password)
            .map_err(|_| "Failed to set session password".to_string())?;
    }
    let mut hidden: Vec<(&String, &String)> = options
        .iter()
        .filter(|(key, value)| {
            !value.is_empty()
                && (dbcrust_core::password_sanitizer::is_secret_option_key(key)
                    || dbcrust_core::options::is_dbcrust_internal_connection_option(key))
        })
        .collect();
    hidden.sort();
    if !hidden.is_empty() {
        url.query_pairs_mut().extend_pairs(hidden);
    }
    Ok(url.to_string())
}

/// The URL of a saved or recent Oracle target with everything stored for it:
/// the password and the secret options the URL was saved without.
fn oracle_url_from_store(
    host: &str,
    port: u16,
    user: &str,
    dbname: &str,
    options: &HashMap<String, String>,
) -> Result<String, String> {
    let credentials = lookup_connection_credentials(
        &DatabaseType::Oracle,
        host,
        port,
        dbname,
        user,
        tls_mode_from_options(options).as_deref(),
    );
    let password = match password_command_from_options(options) {
        Some(command) => Some(resolve_password_command(command)?),
        None => credentials.password,
    };
    let mut options = options.clone();
    for (key, value) in credentials.secret_options {
        if key != SSH_PASSWORD_SECRET_OPTION {
            options.entry(key).or_insert(value);
        }
    }
    oracle_url_with_credentials(host, port, user, dbname, &options, password.as_deref())
}

/// `url` with the stored secret options of its target that it does not name,
/// for a connection typed without them (Oracle's `wallet_password`).
pub fn add_stored_secret_options(
    url: &str,
    info: &dbcrust_core::database::ConnectionInfo,
) -> String {
    add_stored_options(url, info, |key| key != SSH_PASSWORD_SECRET_OPTION)
}

/// `url` that names an Oracle wallet but not its password, with the one stored
/// for the target. A wallet that cannot be opened is not a login failure, so
/// no password retry follows: it has to be there on the first attempt.
pub fn add_stored_wallet_password(
    url: &str,
    info: &dbcrust_core::database::ConnectionInfo,
) -> String {
    if !info.options.contains_key("wallet") {
        return url.to_string();
    }
    add_stored_options(url, info, |key| key == "wallet_password")
}

/// `url` with the stored secret options of its target that `wanted` accepts
/// and the URL does not name (Oracle only).
fn add_stored_options(
    url: &str,
    info: &dbcrust_core::database::ConnectionInfo,
    wanted: impl Fn(&str) -> bool,
) -> String {
    let unchanged = || url.to_string();
    if info.database_type != DatabaseType::Oracle {
        return unchanged();
    }
    let (host, port) = secret_address(info);
    let credentials = lookup_connection_credentials(
        &info.database_type,
        &host,
        port,
        info.database.as_deref().unwrap_or(""),
        info.username.as_deref().unwrap_or(""),
        tls_mode_from_options(&info.options).as_deref(),
    );
    let missing: Vec<(String, String)> = credentials
        .secret_options
        .into_iter()
        .filter(|(key, _)| wanted(key) && !info.options.contains_key(key))
        .collect();
    let Ok(mut parsed) = Url::parse(url) else {
        return unchanged();
    };
    if missing.is_empty() {
        return unchanged();
    }
    parsed.query_pairs_mut().extend_pairs(missing);
    parsed.to_string()
}

/// Option key under which a saved session's SSH password is kept in the
/// store record (`secret_options`).
pub const SSH_PASSWORD_SECRET_OPTION: &str = "ssh_password";

/// The `.dbcrust`-file database type of a network engine; `None` for
/// file-based and keyless engines (no password to store or look up).
fn legacy_database_type(
    database_type: &DatabaseType,
) -> Option<dbcrust_secrets::legacy::dbcrust_pass::DatabaseType> {
    use dbcrust_secrets::legacy::dbcrust_pass::DatabaseType as Legacy;
    match database_type {
        DatabaseType::PostgreSQL => Some(Legacy::PostgreSQL),
        DatabaseType::MySQL => Some(Legacy::MySQL),
        DatabaseType::MongoDB => Some(Legacy::MongoDB),
        DatabaseType::Elasticsearch => Some(Legacy::Elasticsearch),
        DatabaseType::ClickHouse => Some(Legacy::ClickHouse),
        DatabaseType::SQLite
        | DatabaseType::Parquet
        | DatabaseType::CSV
        | DatabaseType::JSON
        | DatabaseType::DuckDB
        | DatabaseType::WhiteDragon
        // Redis, SQL Server, Redshift, libSQL and InfluxDB have no legacy `.dbcrust` entries:
        // their secrets live in the store only, bound through `binding_engine`
        | DatabaseType::Redis
        | DatabaseType::SqlServer
        | DatabaseType::Redshift
        | DatabaseType::LibSql
        | DatabaseType::InfluxDB
        | DatabaseType::Oracle
        | DatabaseType::S3
        | DatabaseType::DynamoDB
        | DatabaseType::CloudWatchLogs => None,
    }
}

/// The engine name a stored secret is bound to (`TargetBinding.engine`):
/// the legacy file's name where one exists, so existing records keep
/// matching, and the engine's own name for engines that never had one.
fn binding_engine(database_type: &DatabaseType) -> Option<&'static str> {
    match database_type {
        DatabaseType::Redis => Some("redis"),
        DatabaseType::SqlServer => Some("mssql"),
        DatabaseType::Redshift => Some("redshift"),
        DatabaseType::LibSql => Some("libsql"),
        DatabaseType::InfluxDB => Some("influxdb"),
        DatabaseType::Oracle => Some("oracle"),
        DatabaseType::S3 => Some("s3"),
        DatabaseType::DynamoDB => Some("dynamodb"),
        DatabaseType::CloudWatchLogs => Some("cloudwatch"),
        other => legacy_database_type(other).map(|legacy| legacy.as_str()),
    }
}

/// The store binding of a connection target (`None` for engines without a
/// password).
pub fn connection_binding(
    database_type: &DatabaseType,
    host: &str,
    port: u16,
    dbname: &str,
    user: &str,
    tls_mode: Option<&str>,
) -> Option<dbcrust_secrets::TargetBinding> {
    let engine = binding_engine(database_type)?;
    Some(dbcrust_secrets::TargetBinding::new(
        engine,
        host,
        (port != 0).then_some(port),
        dbname,
        user,
        tls_mode,
    ))
}

/// Host and port a connection is stored under when it names none: the AWS
/// connectors have no host (AWS) and no port unless a custom endpoint is given,
/// everything else is `localhost` on the engine's port.
fn stored_address(info: &dbcrust_core::database::ConnectionInfo) -> (String, u16) {
    let aws = info.database_type.is_aws();
    let host = info
        .host
        .clone()
        .unwrap_or_else(|| if aws { "" } else { "localhost" }.to_string());
    let port = info
        .port
        .or_else(|| info.default_port())
        .unwrap_or(if aws { 0 } else { 5432 });
    (host, port)
}

/// The host a secret is bound to. A Redis server on a unix socket is its socket
/// path: every socket (and TCP on localhost) is a target of its own, so a
/// password saved for one is never sent to another.
fn secret_host(database_type: &DatabaseType, host: &str, file_path: Option<&str>) -> String {
    match file_path {
        Some(socket) if *database_type == DatabaseType::Redis => format!("unix:{socket}"),
        _ => host.to_string(),
    }
}

/// Host and port that the secrets of a parsed connection are bound to.
pub fn secret_address(info: &dbcrust_core::database::ConnectionInfo) -> (String, u16) {
    let (host, port) = stored_address(info);
    let host = secret_host(&info.database_type, &host, info.file_path.as_deref());
    (host, port)
}

/// The store binding of a parsed connection: the one a session saved from it,
/// or its entry in the recent connections, looks its password up with.
/// `None` for Docker containers and engines without a password.
pub fn binding_for_connection_info(
    info: &dbcrust_core::database::ConnectionInfo,
) -> Option<dbcrust_secrets::TargetBinding> {
    if info.is_docker_connection() {
        return None;
    }
    let (host, port) = secret_address(info);
    connection_binding(
        &info.database_type,
        &host,
        port,
        info.database.as_deref().unwrap_or(""),
        info.username.as_deref().unwrap_or(""),
        tls_mode_from_options(&info.options).as_deref(),
    )
}

/// TLS mode named by connection options (`sslmode`, `ssl`, `tls`, `secure`).
///
/// SQL Server (`encrypt`, always present once a URL is parsed) also puts into
/// the mode what decides *which* server answers and how far it is trusted: a
/// named instance and the opt-out of certificate verification. A stored
/// password is therefore never handed to another instance of the same host,
/// nor to a connection that stopped verifying the certificate. InfluxDB does
/// the same with its API generation, TLS, certificate opt-out and `org`.
pub fn tls_mode_from_options(options: &HashMap<String, String>) -> Option<String> {
    let find = |key: &str| {
        options
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.trim().to_lowercase())
            .filter(|value| !value.is_empty())
    };
    if let Some(encrypt) = find("encrypt") {
        let mut mode = encrypt;
        if dbcrust_core::database::sqlserver_trusts_any_certificate(options) {
            mode.push_str("+trust-cert");
        }
        if let Some(instance) = find("instance") {
            mode.push_str(&format!("@{instance}"));
        }
        return Some(mode);
    }
    // Oracle (`tls` is `tcp` or `tcps` once a URL is parsed): a service and a
    // SID of one name are two databases, so a password saved for one is never
    // sent to the other, nor over plain TCP when it was saved for TCPS
    if let Some(transport) = find("tls").filter(|tls| matches!(tls.as_str(), "tcp" | "tcps")) {
        return Some(match find("sid").as_deref() {
            Some("true") => format!("{transport}@sid"),
            _ => transport,
        });
    }
    // InfluxDB (`version` is always present once a URL is parsed): the API
    // generation, the transport, the certificate opt-out and the organization
    // decide *which* server and tenant a stored token is handed to
    if let Some(version) = find("version").filter(|v| matches!(v.as_str(), "1" | "2" | "3")) {
        let mut mode = format!("v{version}");
        if find("tls").is_some_and(|tls| matches!(tls.as_str(), "true" | "1" | "yes" | "on")) {
            mode.push_str("+tls");
        }
        if dbcrust_core::database::influxdb_skips_certificate_verification(options) {
            mode.push_str("+insecure");
        }
        if let Some(org) = find("org") {
            mode.push_str(&format!("@{org}"));
        }
        return Some(mode);
    }
    // S3, DynamoDB (`region` is only ever set by AWS connections): the transport and the
    // region decide which endpoint a stored secret access key signs for, so it
    // is never offered to a plain-HTTP endpoint or another region
    if let (Some(region), Some(tls)) = (find("region"), find("tls")) {
        return Some(format!("{tls}@{region}"));
    }
    ["sslmode", "ssl", "tls", "secure"].iter().find_map(|key| {
        options
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.trim().to_lowercase())
            .filter(|value| !value.is_empty())
    })
}

/// The TLS mode an Oracle target's secrets are kept under, for a target
/// described by hand (`\savepass`): the same one its URL would name.
pub fn oracle_secret_mode(tls: bool, sid: bool) -> Option<String> {
    let mut options = HashMap::from([(
        "tls".to_string(),
        if tls { "tcps" } else { "tcp" }.to_string(),
    )]);
    if sid {
        options.insert("sid".to_string(), "true".to_string());
    }
    tls_mode_from_options(&options)
}

/// What was found for a connection target.
#[derive(Default)]
struct ConnectionLookup {
    password: Option<String>,
    /// Secret connection options saved with the session (`sslpassword`…).
    secret_options: Vec<(String, String)>,
}

/// Resolve credentials for a connection target.
///
/// Order: the secret store (by target binding) → the legacy `.dbcrust`
/// file (read-only; `enc:` values via the legacy reader) → `.pgpass` /
/// `.my.cnf` (unchanged, read-only). A record bound to a different target
/// is never used (fail closed). A locked or unavailable store is reported
/// once and does not stop the read-only fallbacks above.
fn lookup_connection_credentials(
    database_type: &DatabaseType,
    host: &str,
    port: u16,
    dbname: &str,
    user: &str,
    tls_mode: Option<&str>,
) -> ConnectionLookup {
    let mut found = ConnectionLookup::default();

    if let Some(binding) = connection_binding(database_type, host, port, dbname, user, tls_mode) {
        match dbcrust_secrets::default_store().get_connection_secret(&binding) {
            Ok(Some(record)) => {
                if !record.secret.is_empty() {
                    found.password = Some(record.secret.to_string());
                }
                found.secret_options = record
                    .secret_options
                    .iter()
                    .map(|(key, value)| (key.clone(), value.to_string()))
                    .collect();
            }
            Ok(None) => {}
            Err(dbcrust_secrets::SecretError::TargetMismatch(detail)) => {
                eprintln!(
                    "Refusing to use a stored credential for {host}:{port}: {detail}. \
                     Save the password again to rebind it."
                );
                return ConnectionLookup::default();
            }
            Err(e) => dbcrust_secrets::hints::warn_store_problem(&e),
        }
    }

    if found.password.is_some() {
        return found;
    }

    if let Some(legacy_type) = legacy_database_type(database_type) {
        if let Ok(Some(password)) = dbcrust_secrets::legacy::dbcrust_pass::lookup_password(
            legacy_type,
            host,
            port,
            dbname,
            user,
        ) {
            dbcrust_secrets::hints::hint_legacy_secret_used();
            found.password = Some(password);
            return found;
        }
    }

    found.password = match database_type {
        DatabaseType::PostgreSQL => crate::pgpass::lookup_password(host, port, dbname, user),
        DatabaseType::MySQL => crate::myconf::lookup_mysql_password(host, port, dbname, user),
        _ => None,
    };
    found
}

/// Password only (kept for callers that need nothing else).
pub fn lookup_connection_password(
    database_type: &DatabaseType,
    host: &str,
    port: u16,
    dbname: &str,
    user: &str,
    tls_mode: Option<&str>,
) -> Option<String> {
    lookup_connection_credentials(database_type, host, port, dbname, user, tls_mode).password
}

/// Save a password for a target into the secret store (never to
/// `.dbcrust`). Existing secret options of the record are kept.
pub fn save_connection_password(
    database_type: &DatabaseType,
    host: &str,
    port: u16,
    dbname: &str,
    user: &str,
    tls_mode: Option<&str>,
    password: &str,
) -> Result<(), dbcrust_secrets::SecretError> {
    let binding = connection_binding(database_type, host, port, dbname, user, tls_mode)
        .ok_or_else(|| {
            dbcrust_secrets::SecretError::Io(format!(
                "{} connections have no password to store",
                database_type.display_name()
            ))
        })?;
    dbcrust_secrets::default_store()
        .put_connection_secret(&binding, password, Default::default())
        .map(|_| ())
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct SSHTunnelConfig {
    pub enabled: bool,
    pub ssh_host: String,
    /// `None` = no `-p`: ssh uses its own `Port` (~/.ssh/config), then 22
    #[serde(default)]
    pub ssh_port: Option<u16>,
    pub ssh_username: Option<String>,
    pub ssh_password: Option<String>,
    pub ssh_key_path: Option<String>,
}

impl std::fmt::Debug for SSHTunnelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SSHTunnelConfig")
            .field("enabled", &self.enabled)
            .field("ssh_host", &self.ssh_host)
            .field("ssh_port", &self.ssh_port)
            .field("ssh_username", &self.ssh_username)
            .field(
                "ssh_password",
                &dbcrust_core::password_sanitizer::mask_secret(&self.ssh_password),
            )
            .field("ssh_key_path", &self.ssh_key_path)
            .finish()
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct RecentConnection {
    pub connection_url: String, // Full URL with all details except password
    pub display_name: String,   // Human-readable description for selection
    pub timestamp: DateTime<Utc>,
    pub database_type: DatabaseType,
    pub success: bool,
    // Additional connection options (includes vault metadata and password commands)
    #[serde(default)]
    pub options: HashMap<String, String>,
}

impl std::fmt::Debug for RecentConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecentConnection")
            .field(
                "connection_url",
                &dbcrust_core::password_sanitizer::redact_url(&self.connection_url),
            )
            .field("display_name", &self.display_name)
            .field("timestamp", &self.timestamp)
            .field("database_type", &self.database_type)
            .field("success", &self.success)
            .field(
                "options",
                &dbcrust_core::password_sanitizer::redact_options(&self.options),
            )
            .finish()
    }
}

impl RecentConnection {
    /// A copy that is safe to persist: no URL password, no secret-looking
    /// query value or option, whatever the caller passed in.
    fn scrubbed(&self) -> Self {
        use dbcrust_core::password_sanitizer::{
            redact_text, scrub_options_for_storage, strip_url_secrets,
        };
        let mut scrubbed = self.clone();
        scrubbed.connection_url = strip_url_secrets(&self.connection_url);
        scrubbed.display_name = redact_text(&self.display_name);
        scrub_options_for_storage(&mut scrubbed.options);
        scrubbed
    }

    /// The connection this entry names: its URL plus the options kept beside it.
    fn target_info(&self) -> Result<dbcrust_core::database::ConnectionInfo, String> {
        let mut info = dbcrust_core::database::ConnectionInfo::parse_url(&self.connection_url)
            .map_err(|e| {
                format!(
                    "Failed to parse recent connection URL '{}': {e}",
                    dbcrust_core::password_sanitizer::redact_url(&self.connection_url)
                )
            })?;
        info.options.extend(
            self.options
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        Ok(info)
    }

    /// The stored secret that reopening this entry reads, if it reads one.
    pub fn secret_binding(&self) -> Option<dbcrust_secrets::TargetBinding> {
        if ["docker://", "vault://"]
            .iter()
            .any(|scheme| self.connection_url.starts_with(scheme))
            || self.display_name.contains("Docker:")
            || self.database_type.is_file_based()
        {
            return None;
        }
        let info = self.target_info().ok()?;
        if password_command_from_options(&info.options).is_some() {
            return None;
        }
        binding_for_connection_info(&info)
    }

    pub fn reconstruct_connection_url(&self) -> Result<String, String> {
        let original_url = &self.connection_url;

        if original_url.starts_with("docker://") {
            return Ok(original_url.clone());
        }

        if original_url.starts_with("vault://") {
            if let (Some(vault_mount), Some(vault_database), Some(vault_role)) = (
                self.options.get("vault_mount"),
                self.options.get("vault_database"),
                self.options.get("vault_role"),
            ) {
                return Ok(if vault_role.is_empty() {
                    format!("vault://{vault_mount}/{vault_database}")
                } else {
                    format!("vault://{vault_role}@{vault_mount}/{vault_database}")
                });
            }

            return Ok(original_url.clone());
        }

        if self.display_name.contains("Docker:")
            && let Some(docker_part) = self.display_name.split("Docker:").nth(1)
        {
            let container_name = docker_part.trim().trim_end_matches(')');
            return Ok(format!("docker://{container_name}"));
        }

        if self.database_type.is_file_based() {
            return Ok(original_url.clone());
        }

        // S3, DynamoDB: the host of the URL is the bucket or the region, so the
        // generic lookup below would bind the secret to the wrong target
        if self.database_type.is_aws() {
            let info = self.target_info()?;
            let user = info.username.clone().unwrap_or_default();
            let bucket = info.database.clone().unwrap_or_default();
            let credentials = lookup_connection_credentials(
                &self.database_type,
                info.host.as_deref().unwrap_or(""),
                info.port.unwrap_or(0),
                &bucket,
                &user,
                tls_mode_from_options(&info.options).as_deref(),
            );
            let mut options = info.options.clone();
            for (key, value) in credentials.secret_options {
                options.entry(key).or_insert(value);
            }
            return aws_url_with_credentials(
                &self.database_type,
                info.host.as_deref(),
                info.port,
                &user,
                &bucket,
                info.file_path.as_deref(),
                &options,
                credentials.password.as_deref(),
            );
        }

        if self.database_type == DatabaseType::Oracle {
            let info = self.target_info()?;
            let (host, port) = secret_address(&info);
            return oracle_url_from_store(
                &host,
                port,
                info.username.as_deref().unwrap_or(""),
                info.database.as_deref().unwrap_or(""),
                &info.options,
            );
        }

        let mut parsed_url = Url::parse(original_url).map_err(|e| {
            format!(
                "Failed to parse recent connection URL '{}': {e}",
                dbcrust_core::password_sanitizer::redact_url(original_url)
            )
        })?;

        if self.database_type.default_port().is_none() {
            return Ok(original_url.clone());
        }
        let info = self.target_info()?;
        let password_command = password_command_from_options(&self.options)
            .map(str::to_string)
            .or_else(|| {
                parsed_url
                    .query_pairs()
                    .find(|(key, value)| {
                        is_password_command_option_key(key.as_ref()) && !value.trim().is_empty()
                    })
                    .map(|(_, value)| value.into_owned())
            });

        let password = if let Some(command) = password_command {
            Some(resolve_password_command(&command)?)
        } else {
            let (host, port) = secret_address(&info);
            lookup_connection_password(
                &self.database_type,
                &host,
                port,
                info.database.as_deref().unwrap_or(""),
                info.username.as_deref().unwrap_or(""),
                tls_mode_from_options(&info.options).as_deref(),
            )
        };

        // A unix socket URL has no authority: its password is a query value
        let socket = self.database_type == DatabaseType::Redis && info.file_path.is_some();
        if let Some(password) = password {
            if socket {
                parsed_url.query_pairs_mut().append_pair("pass", &password);
            } else {
                dbcrust_core::password_sanitizer::set_url_password(&mut parsed_url, &password)
                    .map_err(|_| {
                        format!(
                            "Failed to reconstruct credentials for '{}'",
                            dbcrust_core::password_sanitizer::redact_url(original_url)
                        )
                    })?;
            }
        } else if parsed_url.password().is_some() {
            parsed_url.set_password(None).map_err(|_| {
                format!(
                    "Failed to sanitize reconstructed URL for '{}'",
                    dbcrust_core::password_sanitizer::redact_url(original_url)
                )
            })?;
        }

        strip_password_command_options_from_url(parsed_url.as_str())
    }
}

/// Recent connections storage - stored in a separate file
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct RecentConnectionsStorage {
    #[serde(default)]
    pub connections: Vec<RecentConnection>,
}

/// Saved sessions storage - stored in a separate file
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct SavedSessionsStorage {
    #[serde(default)]
    pub sessions: HashMap<String, SavedSession>,
}

/// Cached Vault credentials - stored in encrypted file
#[derive(Serialize, Deserialize, Clone)]
pub struct CachedVaultCredentials {
    pub username: String,
    pub password: String, // Encrypted at rest in the file
    pub lease_id: String,
    pub lease_duration: u64, // Original TTL in seconds
    pub issue_time: DateTime<Utc>,
    pub expire_time: DateTime<Utc>,
    pub renewable: bool,
    pub mount_path: String,
    pub database_name: String,
    pub role_name: String,
}

impl std::fmt::Debug for CachedVaultCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedVaultCredentials")
            .field("username", &self.username)
            .field("password", &"***")
            .field(
                "lease_id",
                &if self.lease_id.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field("lease_duration", &self.lease_duration)
            .field("issue_time", &self.issue_time)
            .field("expire_time", &self.expire_time)
            .field("renewable", &self.renewable)
            .field("mount_path", &self.mount_path)
            .field("database_name", &self.database_name)
            .field("role_name", &self.role_name)
            .finish()
    }
}

/// Version of the lease metadata stored in `vault_credentials.enc`.
///
/// Files without a `lease_format` (written before the cache kept the lease the
/// server actually issued) read as 0: their ids, TTLs and renewability were
/// invented, so they are never reused (see [`parse_vault_storage`]).
const VAULT_LEASE_FORMAT: u8 = 1;

/// Why the Vault credential cache could not be read. A locked cache is never
/// written, except for [`VaultCacheLock::WrongToken`] after Vault has accepted
/// the token we hold (see [`Config::start_fresh_vault_cache_after_token_change`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultCacheLock {
    /// No Vault token is known yet (a lazy credential process has not run).
    NoToken,
    /// The file does not decrypt with the token we hold: it was written with
    /// another one (a new `vault login`, a token minted per run) or is damaged.
    /// The two cannot be told apart.
    WrongToken,
    /// The file could not be read from disk.
    Unreadable,
    /// It decrypts, but is not a cache we can parse (or too short to be one).
    Malformed,
    /// Written by a newer version.
    NewerFormat,
}

impl VaultCacheLock {
    /// Short reason, safe to print.
    pub fn reason(self) -> &'static str {
        match self {
            Self::NoToken => "no Vault token is available yet",
            Self::WrongToken => {
                "it was written with a different Vault token (for example before a new \
                 `vault login`) or is damaged"
            }
            Self::Unreadable => "the file could not be read",
            Self::Malformed => "its content is malformed",
            Self::NewerFormat => "it was written by a newer version",
        }
    }

    /// What `\vc` says, with the way out that fits the reason.
    pub fn status_message(self) -> String {
        match self {
            Self::NoToken => "The Vault credential cache is not open yet: no Vault token is \
                 known. It opens at the first vault:// connection."
                .to_string(),
            Self::WrongToken => "The Vault credential cache was written with a different Vault \
                 token and was left untouched. The next vault:// connection starts a fresh \
                 cache with the current token; \\vcc clears it now."
                .to_string(),
            other => format!(
                "The Vault credential cache is unreadable ({}) and was left untouched \
                 (\\vcc clears it).",
                other.reason()
            ),
        }
    }
}

/// Vault credential storage - stored in a separate encrypted file
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct VaultCredentialStorage {
    /// Runtime cache-read status, never serialized or exposed as a setting.
    /// A locked cache is never written: its ciphertext stays as it is.
    #[serde(skip)]
    lock: Option<VaultCacheLock>,
    /// Provenance of the lease metadata; absent (0) in files from before 1.0.
    #[serde(default)]
    pub lease_format: u8,
    // Key: "mount_path/database_name/role_name"
    #[serde(default)]
    pub cached_credentials: HashMap<String, CachedVaultCredentials>,
}

impl Default for VaultCredentialStorage {
    fn default() -> Self {
        Self {
            lock: None,
            lease_format: VAULT_LEASE_FORMAT,
            cached_credentials: HashMap::new(),
        }
    }
}

impl VaultCredentialStorage {
    /// The cache file exists but cannot be read: no Vault token is available,
    /// the token differs from the one it was written with, or the file is
    /// malformed or from a newer version. It is never modified in that state.
    pub fn is_locked(&self) -> bool {
        self.lock.is_some()
    }

    /// Why the cache is locked, if it is.
    pub fn lock_reason(&self) -> Option<VaultCacheLock> {
        self.lock
    }

    fn locked(lock: VaultCacheLock) -> Self {
        Self {
            lock: Some(lock),
            ..Self::default()
        }
    }
}

/// Parse a decrypted cache. Entries written before `lease_format` existed keep
/// their key, user and password (listing, role selection) but lose every lease
/// claim: no id, TTL 0, not renewable, already expired. `None` for a file from
/// a newer version, which must be left alone.
fn parse_vault_storage(data: &[u8]) -> Result<Option<VaultCredentialStorage>, toml::de::Error> {
    let mut storage = toml::from_slice::<VaultCredentialStorage>(data)?;
    if storage.lease_format > VAULT_LEASE_FORMAT {
        return Ok(None);
    }
    if storage.lease_format < VAULT_LEASE_FORMAT {
        for credentials in storage.cached_credentials.values_mut() {
            credentials.lease_id.clear();
            credentials.lease_duration = 0;
            credentials.renewable = false;
            credentials.expire_time = credentials.issue_time;
        }
        storage.lease_format = VAULT_LEASE_FORMAT;
    }
    Ok(Some(storage))
}

/// How the cache file read.
enum VaultCacheRead {
    Missing,
    Loaded(VaultCredentialStorage),
    /// Present but unusable now.
    Locked(VaultCacheLock),
}

/// Serializes the tests that read or write the real (test-isolated) Vault cache
/// file: it is one path per process.
#[cfg(test)]
pub(crate) static VAULT_CACHE_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What `\vc` shows for a cached lease, and what an ordinary lookup decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultCacheStatus {
    /// Past its expiry (or inconsistent): never reused.
    Expired,
    /// Unexpired but not reusable: under the minimum TTL, or due for renewal.
    ExpiringSoon,
    /// Reusable as is.
    Valid,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SavedSession {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub dbname: String,
    // No password here - passwords are stored in database-specific credential files:
    // - PostgreSQL: ~/.pgpass file
    // - MySQL: ~/.my.cnf file
    // - SQLite: no password needed (file-based)
    #[serde(default)]
    pub ssh_tunnel: Option<SSHTunnelConfig>,
    // Database type for multi-database support
    #[serde(default = "default_database_type")]
    pub database_type: DatabaseType,
    // File path for SQLite databases
    #[serde(default)]
    pub file_path: Option<String>,
    // Additional connection options (query parameters plus DBCrust-only password_command)
    #[serde(default)]
    pub options: HashMap<String, String>,
    /// `file_path` was saved by a version that keeps it exact: the session
    /// reopens that file and nothing else. An entry written by 0.40.0 (the
    /// absolute path `/shop.db` of a `sqlite:///shop.db`) lacks it and may
    /// still fall back to the file in the current directory.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact_path: bool,
}

impl std::fmt::Debug for SavedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavedSession")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("dbname", &self.dbname)
            .field("ssh_tunnel", &self.ssh_tunnel)
            .field("database_type", &self.database_type)
            .field("file_path", &self.file_path)
            .field(
                "options",
                &dbcrust_core::password_sanitizer::redact_options(&self.options),
            )
            .finish()
    }
}

impl SavedSession {
    /// A copy that is safe to persist: no secret-looking option and no SSH
    /// password (the tunnel authenticates with keys, never with it).
    /// Move the secret-looking options (and an SSH password, if present)
    /// of this session into the secret store, bound to the session's
    /// target. A store that cannot be written is reported on stderr; the
    /// session itself is still saved without them.
    pub(crate) fn store_secret_options(&self) {
        use zeroize::Zeroizing;
        let mut secrets: std::collections::BTreeMap<String, Zeroizing<String>> = self
            .options
            .iter()
            .filter(|(key, value)| {
                dbcrust_core::password_sanitizer::is_secret_option_key(key) && !value.is_empty()
            })
            .map(|(key, value)| (key.clone(), Zeroizing::new(value.clone())))
            .collect();
        if let Some(password) = self
            .ssh_tunnel
            .as_ref()
            .and_then(|tunnel| tunnel.ssh_password.as_ref())
            .filter(|password| !password.is_empty())
        {
            secrets.insert(
                SSH_PASSWORD_SECRET_OPTION.to_string(),
                Zeroizing::new(password.clone()),
            );
        }
        if secrets.is_empty() {
            return;
        }
        let Some(binding) = self.target_binding() else {
            return;
        };
        if let Err(e) = dbcrust_secrets::default_store().merge_connection_options(&binding, secrets)
        {
            eprintln!("Warning: the session was saved without its secret connection options: {e}");
        }
    }

    /// Whether `other` names the same server, database and engine (the tunnel
    /// and options do not count): a saved tunnel only belongs to such a target.
    fn same_target(&self, other: &SavedSession) -> bool {
        self.database_type == other.database_type
            && self.host == other.host
            && self.port == other.port
            && self.user == other.user
            && self.dbname == other.dbname
            && self.file_path == other.file_path
    }

    /// The stored secret that opening this session reads, if it reads one.
    pub fn secret_binding(&self) -> Option<dbcrust_secrets::TargetBinding> {
        if self.options.contains_key("vault_mount")
            || self.database_type.is_file_based()
            || password_command_from_options(&self.options).is_some()
        {
            return None;
        }
        self.target_binding()
    }

    fn secret_host(&self) -> String {
        secret_host(&self.database_type, &self.host, self.file_path.as_deref())
    }

    /// What the secrets of this session are bound to (`None` for a container).
    pub fn target_binding(&self) -> Option<dbcrust_secrets::TargetBinding> {
        if self.host.starts_with("DOCKER:") {
            return None;
        }
        connection_binding(
            &self.database_type,
            &self.secret_host(),
            self.port,
            &self.dbname,
            &self.user,
            tls_mode_from_options(&self.options).as_deref(),
        )
    }

    /// The enabled SSH tunnel saved with this session, if any.
    pub fn enabled_ssh_tunnel(&self) -> Option<&SSHTunnelConfig> {
        self.ssh_tunnel
            .as_ref()
            .filter(|tunnel| tunnel.enabled && !tunnel.ssh_host.trim().is_empty())
    }

    /// A copy fit for `sessions.toml`: secret options and the SSH password removed.
    pub fn scrubbed(&self) -> Self {
        let mut scrubbed = self.clone();
        dbcrust_core::password_sanitizer::scrub_options_for_storage(&mut scrubbed.options);
        if let Some(tunnel) = scrubbed.ssh_tunnel.as_mut() {
            tunnel.ssh_password = None;
        }
        scrubbed
    }

    pub fn reconnect_target(&self) -> String {
        if self.host.starts_with("DOCKER:") {
            let container_name = self.host.strip_prefix("DOCKER:").unwrap_or(&self.host);
            return format!("Docker: {container_name}");
        }

        if self.database_type.is_file_based() {
            return self
                .file_path
                .clone()
                .unwrap_or_else(|| format!("{} (no path)", self.database_type.display_name()));
        }

        if let (Some(vault_mount), Some(vault_database), Some(vault_role)) = (
            self.options.get("vault_mount"),
            self.options.get("vault_database"),
            self.options.get("vault_role"),
        ) {
            return if vault_role.is_empty() {
                format!("vault://{vault_mount}/{vault_database}")
            } else {
                format!("vault://{vault_role}@{vault_mount}/{vault_database}")
            };
        }

        if self.database_type == DatabaseType::S3 {
            return format!(
                "s3://{}{}",
                self.dbname,
                self.file_path
                    .as_deref()
                    .map(|prefix| format!("/{prefix}"))
                    .unwrap_or_default()
            );
        }
        if matches!(
            self.database_type,
            DatabaseType::DynamoDB | DatabaseType::CloudWatchLogs
        ) {
            return format!(
                "{}://{}{}",
                self.database_type.url_scheme(),
                self.options.get("region").map_or("", String::as_str),
                if self.dbname.is_empty() {
                    String::new()
                } else if self.dbname.starts_with("/aws/") {
                    // written without the first slash, like the URL
                    self.dbname.clone()
                } else {
                    format!("/{}", self.dbname)
                }
            );
        }

        format!("{}@{}:{}/{}", self.user, self.host, self.port, self.dbname)
    }

    pub fn reconstruct_connection_url(&self) -> Result<String, String> {
        if let Some(container) = self.host.strip_prefix("DOCKER:") {
            // Keep the saved user, database, TLS and options (never a password)
            let mut options: std::collections::BTreeMap<String, String> = self
                .options
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            let use_tls = options
                .remove("ssl")
                .is_some_and(|value| value.eq_ignore_ascii_case("true"));
            let target = dbcrust_core::docker_target::DockerTarget {
                user: Some(self.user.clone()).filter(|user| !user.is_empty()),
                container: container.to_string(),
                database: Some(self.dbname.clone()).filter(|db| !db.is_empty()),
                options,
                use_tls,
                ..Default::default()
            };
            return Ok(target.render());
        }

        if let (Some(vault_mount), Some(vault_database), Some(vault_role)) = (
            self.options.get("vault_mount"),
            self.options.get("vault_database"),
            self.options.get("vault_role"),
        ) {
            return Ok(if vault_role.is_empty() {
                format!("vault://{vault_mount}/{vault_database}")
            } else {
                format!("vault://{vault_role}@{vault_mount}/{vault_database}")
            });
        }

        if self.database_type.is_file_based() {
            let file_path = self.file_path.as_ref().ok_or_else(|| {
                format!(
                    "{} session missing file path",
                    self.database_type.display_name()
                )
            })?;
            // `sqlite:///x` may fall back to the current directory; an exact
            // absolute path is spelled with four slashes, which never does
            let exact = self.exact_path
                && self.database_type == DatabaseType::SQLite
                && file_path.starts_with('/');
            let url = format!(
                "{}://{}{file_path}",
                self.database_type.url_scheme(),
                if exact { "/" } else { "" }
            );
            return Ok(append_connection_options(&url, &self.options));
        }

        // A Redis server on a unix socket: the socket path is the target and
        // the credentials ride in the query (`user`, `pass`)
        if self.database_type == DatabaseType::Redis {
            if let Some(socket) = &self.file_path {
                let mut url = Url::parse("redis+unix:///")
                    .map_err(|e| format!("Failed to build session URL: {e}"))?;
                url.set_path(socket);
                {
                    let mut query = url.query_pairs_mut();
                    if !self.dbname.is_empty() {
                        query.append_pair("db", &self.dbname);
                    }
                    if !self.user.is_empty() {
                        query.append_pair("user", &self.user);
                    }
                    let password = lookup_connection_password(
                        &self.database_type,
                        &self.secret_host(),
                        self.port,
                        &self.dbname,
                        &self.user,
                        tls_mode_from_options(&self.options).as_deref(),
                    );
                    if let Some(password) = password {
                        query.append_pair("pass", &password);
                    }
                }
                return Ok(url.to_string());
            }
        }

        // Oracle: the scheme carries TCPS and `?sid=` says the name is a SID,
        // so the URL is rebuilt from the typed connection
        if self.database_type == DatabaseType::Oracle {
            return oracle_url_from_store(
                &self.host,
                self.port,
                &self.user,
                &self.dbname,
                &self.options,
            );
        }

        // S3, DynamoDB: the bucket or region is where a host usually is, the
        // endpoint (if any) a query parameter; the URL is rebuilt from the typed
        // connection
        if self.database_type.is_aws() {
            let credentials = lookup_connection_credentials(
                &self.database_type,
                &self.host,
                self.port,
                &self.dbname,
                &self.user,
                tls_mode_from_options(&self.options).as_deref(),
            );
            let mut options = self.options.clone();
            for (key, value) in credentials.secret_options {
                options.entry(key).or_insert(value);
            }
            return aws_url_with_credentials(
                &self.database_type,
                (!self.host.is_empty()).then_some(self.host.as_str()),
                (self.port != 0).then_some(self.port),
                &self.user,
                &self.dbname,
                self.file_path.as_deref(),
                &options,
                credentials.password.as_deref(),
            );
        }

        let url_scheme = self.database_type.url_scheme();
        let credentials = lookup_connection_credentials(
            &self.database_type,
            &self.host,
            self.port,
            &self.dbname,
            &self.user,
            tls_mode_from_options(&self.options).as_deref(),
        );
        let password = if let Some(command) = password_command_from_options(&self.options) {
            Some(resolve_password_command(command)?)
        } else {
            credentials.password
        };

        // Secret options saved with the session (sslpassword…) come back
        // from the store; options stored in the session itself win.
        let mut options = self.options.clone();
        for (key, value) in credentials.secret_options {
            if key != SSH_PASSWORD_SECRET_OPTION {
                options.entry(key).or_insert(value);
            }
        }

        // A named SQL Server instance is found through SQL Browser: no port
        let authority = if self.database_type == DatabaseType::SqlServer
            && self.options.contains_key("instance")
        {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let mut parsed_url = Url::parse(&format!("{url_scheme}://{authority}/"))
            .map_err(|e| format!("Failed to build session URL: {e}"))?;
        if !self.user.is_empty() {
            parsed_url
                .set_username(&self.user)
                .map_err(|_| "Failed to set session username".to_string())?;
        }
        if let Some(password) = password {
            dbcrust_core::password_sanitizer::set_url_password(&mut parsed_url, &password)
                .map_err(|_| "Failed to set session password".to_string())?;
        }
        if !self.dbname.is_empty() {
            parsed_url.set_path(&self.dbname);
        }

        Ok(append_connection_options(parsed_url.as_str(), &options))
    }
}

/// Scope for named queries
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum NamedQueryScope {
    Global,
    DatabaseType(DatabaseType),
    Session(String), // session identifier from SessionId
}

impl NamedQueryScope {
    /// Resolution rank of a saved query for the active connection context,
    /// where lower ranks win: `0` = matching session, `1` = matching engine,
    /// `2` = global, `3` = legacy unscoped entry.
    ///
    /// Returns `None` when the scope does not apply to the context.
    pub fn precedence_for(
        &self,
        is_legacy: bool,
        current_database_type: Option<&DatabaseType>,
        current_session_id: Option<&str>,
    ) -> Option<u8> {
        if is_legacy {
            return Some(3);
        }
        match self {
            NamedQueryScope::Session(id) => (Some(id.as_str()) == current_session_id).then_some(0),
            NamedQueryScope::DatabaseType(db_type) => {
                (Some(db_type) == current_database_type).then_some(1)
            }
            NamedQueryScope::Global => Some(2),
        }
    }

    /// Scopes to probe in descending precedence order (session → engine →
    /// global) when looking up a name in [`NamedQueriesStorage`].
    pub fn lookup_order(
        current_database_type: Option<&DatabaseType>,
        current_session_id: Option<&str>,
    ) -> Vec<NamedQueryScope> {
        let mut scopes = Vec::with_capacity(3);
        if let Some(session_id) = current_session_id {
            scopes.push(NamedQueryScope::Session(session_id.to_string()));
        }
        if let Some(db_type) = current_database_type {
            scopes.push(NamedQueryScope::DatabaseType(db_type.clone()));
        }
        scopes.push(NamedQueryScope::Global);
        scopes
    }
}

/// Pick one winning entry per name using [`NamedQueryScope::precedence_for`]
/// (session → engine → global → legacy), preserving the order of first-seen
/// names.
pub fn resolve_by_scope_precedence<'a, T>(
    entries: impl IntoIterator<Item = &'a T>,
    name_of: impl Fn(&T) -> &str,
    scope_of: impl Fn(&T) -> (&NamedQueryScope, bool),
    current_database_type: Option<&DatabaseType>,
    current_session_id: Option<&str>,
) -> Vec<&'a T> {
    let mut winners: Vec<(u8, &'a T)> = Vec::new();
    for entry in entries {
        let (scope, is_legacy) = scope_of(entry);
        let Some(rank) = scope.precedence_for(is_legacy, current_database_type, current_session_id)
        else {
            continue;
        };
        let name = name_of(entry);
        match winners.iter_mut().find(|(_, w)| name_of(w) == name) {
            Some(held) if rank < held.0 => *held = (rank, entry),
            Some(_) => {}
            None => winners.push((rank, entry)),
        }
    }
    winners.into_iter().map(|(_, entry)| entry).collect()
}

/// A named query with scope and metadata
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct NamedQuery {
    pub query: String,
    pub scope: NamedQueryScope,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub description: Option<String>,
}

/// A user-data file the `Config` helpers write themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageFile {
    /// `sessions.toml`
    SavedSessions,
    /// `recent.toml`
    RecentConnections,
    /// `vault_credentials.enc`
    VaultCredentials,
}

/// Named queries storage - stored in a separate file
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct NamedQueriesStorage {
    #[serde(default)]
    pub queries: HashMap<String, NamedQuery>,
    /// Why `named_queries.toml` exists but could not be read or parsed.
    /// Such a file is never overwritten: the queries it holds would be lost.
    #[serde(skip)]
    unreadable: Option<String>,
}

impl NamedQueriesStorage {
    /// Generate a unique key for a named query based on name and scope
    pub fn generate_key(name: &str, scope: &NamedQueryScope) -> String {
        match scope {
            NamedQueryScope::Global => format!("global::{name}"),
            NamedQueryScope::DatabaseType(db_type) => {
                format!("{}::{}", db_type.to_string().to_lowercase(), name)
            }
            NamedQueryScope::Session(session_id) => format!("session::{session_id}::{name}"),
        }
    }

    /// Insert a named query with proper scoped key
    pub fn insert(&mut self, name: &str, query: NamedQuery) {
        let key = Self::generate_key(name, &query.scope);
        self.queries.insert(key, query);
    }

    /// Get a named query by name and scope
    pub fn get(&self, name: &str, scope: &NamedQueryScope) -> Option<&NamedQuery> {
        let key = Self::generate_key(name, scope);
        self.queries.get(&key)
    }

    /// Remove a named query by name and scope
    pub fn remove(&mut self, name: &str, scope: &NamedQueryScope) -> Option<NamedQuery> {
        let key = Self::generate_key(name, scope);
        self.queries.remove(&key)
    }

    /// Get all queries that match the given criteria
    pub fn get_available_queries(
        &self,
        current_database_type: Option<&DatabaseType>,
        current_session_id: Option<&str>,
    ) -> Vec<(String, &NamedQuery)> {
        self.queries
            .iter()
            .filter_map(|(key, query)| {
                query
                    .scope
                    .precedence_for(false, current_database_type, current_session_id)
                    .map(|_| (Self::name_in_key(key, &query.scope).to_string(), query))
            })
            .collect()
    }

    /// Find a query by name, trying different scopes in priority order
    pub fn find_by_name(
        &self,
        name: &str,
        current_database_type: Option<&DatabaseType>,
        current_session_id: Option<&str>,
    ) -> Option<&NamedQuery> {
        NamedQueryScope::lookup_order(current_database_type, current_session_id)
            .iter()
            .find_map(|scope| self.get(name, scope))
    }

    /// Delete a query by name and scope, returns true if query existed
    pub fn delete_by_name_and_scope(&mut self, name: &str, scope: &NamedQueryScope) -> bool {
        self.remove(name, scope).is_some()
    }

    /// The name part of a key built by [`Self::generate_key`] for `scope`.
    /// Names may contain `::`, so the scope prefix is stripped rather than
    /// splitting on the separator.
    pub fn name_in_key<'a>(key: &'a str, scope: &NamedQueryScope) -> &'a str {
        let prefix = Self::generate_key("", scope);
        key.strip_prefix(prefix.as_str()).unwrap_or(key)
    }

    /// Insert a query (`old_key: None`) or edit, rename and re-scope the one
    /// stored at `old_key`, in memory and in one step: the old key is removed
    /// and the new one inserted together, so a rename can never lose the
    /// query. A rename keeps the original `created_at`. Refuses to overwrite
    /// another query. Returns the new key.
    pub fn replace(
        &mut self,
        old_key: Option<&str>,
        name: &str,
        entry: NamedQuery,
    ) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Enter a name for the saved query.".to_string());
        }
        if entry.query.trim().is_empty() {
            return Err("Write SQL for the saved query.".to_string());
        }
        let key = Self::generate_key(name, &entry.scope);
        if old_key != Some(key.as_str()) && self.queries.contains_key(&key) {
            return Err(match &entry.scope {
                NamedQueryScope::Global => {
                    format!("A global saved query named “{name}” already exists.")
                }
                NamedQueryScope::DatabaseType(engine) => format!(
                    "A saved query named “{name}” already exists for {}.",
                    engine.display_name()
                ),
                NamedQueryScope::Session(session) => {
                    format!("A saved query named “{name}” already exists for session “{session}”.")
                }
            });
        }
        let entry = match old_key {
            Some(old_key) => {
                let old = self
                    .queries
                    .remove(old_key)
                    .ok_or_else(|| "This saved query no longer exists.".to_string())?;
                NamedQuery {
                    created_at: old.created_at,
                    ..entry
                }
            }
            None => entry,
        };
        self.queries.insert(key.clone(), entry);
        Ok(key)
    }

    /// Write `named_queries.toml` atomically (a failed write leaves the
    /// previous file in place).
    pub fn save_to_disk(&self) -> Result<(), Box<dyn Error>> {
        self.save_to(&Config::get_named_queries_path()?)
    }

    fn save_to(&self, path: &Path) -> Result<(), Box<dyn Error>> {
        if let Some(reason) = &self.unreadable {
            return Err(format!(
                "{} could not be read ({reason}). Fix or move it, then reload: \
                 saving now would replace the queries it holds.",
                path.display()
            )
            .into());
        }
        let content = toml::to_string_pretty(self)?;
        write_file_atomically(path, content.as_bytes())?;
        Ok(())
    }

    /// Read `path`; a missing file is an empty storage. A file that exists
    /// but cannot be read or parsed gives an empty storage that refuses to
    /// be saved ([`Self::is_unreadable`]).
    fn load_from(path: &Path) -> Self {
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                eprintln!("Error reading named queries file: {e}");
                return Self::unreadable(e.to_string());
            }
        };
        toml::from_str(&content).unwrap_or_else(|e| {
            eprintln!("Error parsing named queries file: {e}");
            Self::unreadable(e.to_string())
        })
    }

    fn unreadable(reason: String) -> Self {
        Self {
            unreadable: Some(reason),
            ..Self::default()
        }
    }

    /// `named_queries.toml` exists but could not be read: saving is refused.
    pub fn is_unreadable(&self) -> bool {
        self.unreadable.is_some()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub enum LogLevel {
    #[serde(rename = "trace")]
    Trace,
    #[serde(rename = "debug")]
    Debug,
    #[serde(rename = "info")]
    #[default]
    Info,
    #[serde(rename = "warn")]
    Warn,
    #[serde(rename = "error")]
    Error,
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogLevel::Trace => write!(f, "trace"),
            LogLevel::Debug => write!(f, "debug"),
            LogLevel::Info => write!(f, "info"),
            LogLevel::Warn => write!(f, "warn"),
            LogLevel::Error => write!(f, "error"),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct LoggingConfig {
    #[serde(default)]
    pub level: LogLevel,
    #[serde(default = "default_console_output")]
    pub console_output: bool,
    #[serde(default = "default_file_output")]
    pub file_output: bool,
    #[serde(default = "default_log_file_path")]
    pub file_path: String,
    #[serde(default = "default_max_file_size")]
    pub max_file_size_mb: u64,
    #[serde(default = "default_max_files")]
    pub max_files: usize,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        LoggingConfig {
            level: LogLevel::Info,
            console_output: default_console_output(),
            file_output: default_file_output(),
            file_path: default_log_file_path(),
            max_file_size_mb: default_max_file_size(),
            max_files: default_max_files(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HistoryConfig {
    /// Enable per-session history (default: true)
    #[serde(default = "default_per_session_enabled")]
    pub per_session_enabled: bool,
    /// Maximum number of history files to keep (default: 50)
    #[serde(default = "default_max_history_files")]
    pub max_history_files: usize,
    /// Clean up old unused history files after N days (default: 90)
    #[serde(default = "default_cleanup_after_days")]
    pub cleanup_after_days: u64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        HistoryConfig {
            per_session_enabled: default_per_session_enabled(),
            max_history_files: default_max_history_files(),
            cleanup_after_days: default_cleanup_after_days(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Config {
    #[serde(default = "default_default_limit")]
    pub default_limit: usize,
    #[serde(default = "default_expanded_display_default")]
    pub expanded_display_default: bool,
    #[serde(default = "default_autocomplete_enabled")]
    pub autocomplete_enabled: bool,
    #[serde(default = "default_explain_mode_default")]
    pub explain_mode_default: bool,
    #[serde(default = "default_read_only_default")]
    pub read_only_default: bool,
    #[serde(default = "default_column_selection_threshold")]
    pub column_selection_threshold: usize,
    #[serde(default = "default_column_selection_default_all")]
    pub column_selection_default_all: bool,
    #[serde(default = "default_test_named_query_before_saving")]
    pub test_named_query_before_saving: bool,
    /// Frozen legacy field — real named queries live in `named_queries.toml`
    /// (`named_queries_storage`). Kept only so old config files still parse;
    /// `save_with_documentation` intentionally does not write it.
    #[serde(default)]
    pub named_queries: HashMap<String, String>,
    #[serde(default)]
    pub ssh_tunnel_patterns: HashMap<String, String>,
    #[serde(default = "default_max_recent_connections")]
    pub max_recent_connections: usize,

    #[serde(default = "default_pager_enabled")]
    pub pager_enabled: bool,
    #[serde(default = "default_pager_command")]
    pub pager_command: String,
    #[serde(default = "default_pager_threshold_lines")]
    pub pager_threshold_lines: usize, // 0 means use terminal height

    #[serde(default)]
    pub logging: LoggingConfig,

    #[serde(default)]
    pub history: HistoryConfig,

    /// Where DBCrust keeps saved passwords, API keys and tokens.
    #[serde(default)]
    pub secrets: dbcrust_secrets::SecretsConfig,

    #[serde(default = "default_show_banner")]
    pub show_banner: bool,

    #[serde(default = "default_show_server_info")]
    pub show_server_info: bool,

    #[serde(default = "default_multiline_prompt_indicator")]
    pub multiline_prompt_indicator: String,

    // Vault credential caching settings
    #[serde(default = "default_vault_cache_enabled")]
    pub vault_credential_cache_enabled: bool,
    #[serde(default = "default_vault_renewal_threshold")]
    pub vault_cache_renewal_threshold: f64, // 0.25 = 25%
    #[serde(default = "default_vault_min_ttl")]
    pub vault_cache_min_ttl_seconds: u64, // 300 = 5 minutes
    /// Optional AWS-style credential process invoked lazily for `vault://`
    /// connections when `VAULT_TOKEN` is not already present.
    #[serde(default)]
    pub vault_credential_process: String,

    // Query timeout settings
    #[serde(default = "default_query_timeout")]
    pub query_timeout_seconds: u64, // 30 = 30 seconds
    #[serde(default = "default_metadata_timeout")]
    pub metadata_timeout_seconds: u64, // 10 = 10 seconds

    // Vector display configuration
    #[serde(default)]
    pub vector_display: dbcrust_core::vector_display::VectorDisplayConfig,

    // Complex data display configuration
    #[serde(default)]
    pub complex_display: dbcrust_core::complex_display::ComplexDisplayConfig,

    // AI assistant configuration
    #[serde(default)]
    pub ai: dbcrust_core::ai_config::AiConfig,

    // Recent connections - not serialized with main config, stored separately
    #[serde(skip)]
    recent_connections_storage: RecentConnectionsStorage,

    // Saved sessions - not serialized with main config, stored separately
    #[serde(skip)]
    saved_sessions_storage: SavedSessionsStorage,

    // Vault credentials - not serialized with main config, stored separately in encrypted file
    #[serde(skip)]
    vault_credential_storage: VaultCredentialStorage,
    // Named queries - not serialized with main config, stored separately
    #[serde(skip)]
    named_queries_storage: NamedQueriesStorage,
}

impl Default for Config {
    fn default() -> Self {
        Self::defaults_with_storage(!is_test_mode())
    }
}

impl Config {
    /// Default settings with empty user-data stores and no filesystem access.
    /// Suitable for reset controls and non-blocking UI initialization.
    pub fn default_settings() -> Self {
        Self::defaults_with_storage(false)
    }

    fn defaults_with_storage(load_storage: bool) -> Self {
        Config {
            default_limit: 100,
            expanded_display_default: false,
            autocomplete_enabled: true,
            explain_mode_default: false,
            read_only_default: false,
            column_selection_threshold: default_column_selection_threshold(),
            column_selection_default_all: default_column_selection_default_all(),
            test_named_query_before_saving: default_test_named_query_before_saving(),
            named_queries: HashMap::new(),
            ssh_tunnel_patterns: HashMap::new(),
            max_recent_connections: default_max_recent_connections(),
            pager_enabled: default_pager_enabled(),
            pager_command: default_pager_command(),
            pager_threshold_lines: default_pager_threshold_lines(),
            logging: LoggingConfig::default(),
            history: HistoryConfig::default(),
            secrets: dbcrust_secrets::SecretsConfig::default(),
            show_banner: default_show_banner(),
            show_server_info: default_show_server_info(),
            multiline_prompt_indicator: default_multiline_prompt_indicator(),
            vault_credential_cache_enabled: default_vault_cache_enabled(),
            vault_cache_renewal_threshold: default_vault_renewal_threshold(),
            vault_cache_min_ttl_seconds: default_vault_min_ttl(),
            vault_credential_process: String::new(),
            query_timeout_seconds: default_query_timeout(),
            metadata_timeout_seconds: default_metadata_timeout(),
            vector_display: dbcrust_core::vector_display::VectorDisplayConfig::default(),
            complex_display: dbcrust_core::complex_display::ComplexDisplayConfig::default(),
            ai: dbcrust_core::ai_config::AiConfig::default(),
            recent_connections_storage: if load_storage {
                Self::load_recent_connections()
            } else {
                RecentConnectionsStorage::default()
            },
            saved_sessions_storage: if load_storage {
                Self::load_saved_sessions()
            } else {
                SavedSessionsStorage::default()
            },
            vault_credential_storage: if load_storage {
                Self::load_vault_credentials()
            } else {
                VaultCredentialStorage::default()
            },
            named_queries_storage: if load_storage {
                Self::load_named_queries()
            } else {
                NamedQueriesStorage::default()
            },
        }
    }
}

fn default_default_limit() -> usize {
    100
}

fn default_expanded_display_default() -> bool {
    false
}

fn default_autocomplete_enabled() -> bool {
    true
}

fn default_explain_mode_default() -> bool {
    false
}

fn default_read_only_default() -> bool {
    false
}

fn default_column_selection_threshold() -> usize {
    10
}

fn default_column_selection_default_all() -> bool {
    false // Default to no columns pre-selected (opt-in behavior)
}
fn default_test_named_query_before_saving() -> bool {
    true // Default to testing queries before saving
}

fn default_max_recent_connections() -> usize {
    10
}

fn default_pager_enabled() -> bool {
    true
}

fn default_pager_command() -> String {
    "less -R".to_string()
}

fn default_pager_threshold_lines() -> usize {
    0 // 0 interpreted as: use terminal height if available, else default to 25-30 lines
}

fn default_console_output() -> bool {
    true
}

fn default_file_output() -> bool {
    false
}

/// `text` as a TOML string, quotes included: a Windows path is full of
/// backslashes, which a plain `"…"` reads as escapes.
fn toml_string(text: &str) -> String {
    toml::Value::String(text.to_string()).to_string()
}

fn default_log_file_path() -> String {
    // Use config directory + logs/dbcrust.log
    if let Ok(config_dir) = Config::get_config_dir() {
        let log_dir = config_dir.join("logs");
        log_dir.join("dbcrust.log").to_string_lossy().to_string()
    } else {
        "dbcrust.log".to_string()
    }
}

fn default_max_file_size() -> u64 {
    10 // 10 MB
}

fn default_max_files() -> usize {
    5 // Keep 5 rotated files
}

fn default_show_banner() -> bool {
    false
}

fn default_show_server_info() -> bool {
    true
}

fn default_multiline_prompt_indicator() -> String {
    String::new() // Empty string by default (no indicator)
}

fn default_vault_cache_enabled() -> bool {
    true
}

fn default_vault_renewal_threshold() -> f64 {
    0.25 // Renew when 25% of TTL remains
}

fn default_vault_min_ttl() -> u64 {
    300 // Don't cache credentials with less than 5 minutes TTL
}

fn default_query_timeout() -> u64 {
    30 // 30 seconds default query timeout
}

fn default_metadata_timeout() -> u64 {
    crate::metadata_timeout::DEFAULT_METADATA_TIMEOUT_SECONDS
}

fn default_per_session_enabled() -> bool {
    true // Enable per-session history by default
}

fn default_max_history_files() -> usize {
    50 // Keep up to 50 history files
}

fn default_cleanup_after_days() -> u64 {
    90 // Clean up history files older than 90 days
}

fn default_database_type() -> DatabaseType {
    DatabaseType::PostgreSQL
}

// Global config loading lock to prevent simultaneous config loads during error recovery
static CONFIG_LOADING_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

// Global config saving lock to prevent recursive config saves during error recovery
static CONFIG_SAVING_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

impl Config {
    /// Get the configuration directory path - single source of truth for all config files.
    ///
    /// Every user file of DBCrust resolves its directory here. By default
    /// this is `~/.config/dbcrust`. Set `DBCRUST_CONFIG_DIR` to force
    /// a specific directory (useful when the Python/Django process runs with a
    /// different `HOME`, such as Docker, systemd, or IDE-launched servers).
    /// Tests still use an isolated temp directory unless explicitly overridden.
    pub fn get_config_directory() -> Result<PathBuf, Box<dyn Error>> {
        dbcrust_secrets::paths::config_directory()
    }

    /// Get the path to the main configuration file.
    pub fn get_config_file_path() -> Result<PathBuf, Box<dyn Error>> {
        Ok(Self::get_config_directory()?.join("config.toml"))
    }

    /// DEPRECATED: Use get_config_directory() instead
    pub fn get_config_dir() -> Result<PathBuf, Box<dyn Error>> {
        Self::get_config_directory()
    }

    /// Get the path to the recent connections file
    pub fn get_recent_connections_path() -> Result<PathBuf, Box<dyn Error>> {
        Ok(Self::get_config_directory()?.join("recent.toml"))
    }

    /// Get the path to the saved sessions file
    pub fn get_saved_sessions_path() -> Result<PathBuf, Box<dyn Error>> {
        Ok(Self::get_config_directory()?.join("sessions.toml"))
    }

    /// Get the path to the vault credentials file (encrypted)
    pub fn get_vault_credentials_path() -> Result<PathBuf, Box<dyn Error>> {
        Ok(Self::get_config_directory()?.join("vault_credentials.enc"))
    }
    /// Get the path to the named queries file
    pub fn get_named_queries_path() -> Result<PathBuf, Box<dyn Error>> {
        Ok(Self::get_config_directory()?.join("named_queries.toml"))
    }

    /// Load recent connections from separate file
    fn load_recent_connections() -> RecentConnectionsStorage {
        let mut storage = match Self::get_recent_connections_path() {
            Ok(path) => {
                if path.exists() {
                    match fs::read_to_string(&path) {
                        Ok(content) => match toml::from_str(&content) {
                            Ok(storage) => storage,
                            Err(e) => {
                                eprintln!(
                                    "Error parsing recent connections file: {}",
                                    dbcrust_core::password_sanitizer::redact_error(&e)
                                );
                                RecentConnectionsStorage::default()
                            }
                        },
                        Err(e) => {
                            eprintln!("Error reading recent connections file: {e}");
                            RecentConnectionsStorage::default()
                        }
                    }
                } else {
                    // File doesn't exist, check if we need to migrate from old config format
                    let migrated_connections = Self::migrate_recent_connections_if_needed();
                    if !migrated_connections.is_empty() {
                        let storage = RecentConnectionsStorage {
                            connections: migrated_connections,
                        };
                        // Save the migrated connections to the new file
                        if let Ok(content) = toml::to_string_pretty(&storage) {
                            if let Err(e) = fs::write(&path, content) {
                                eprintln!("Error saving migrated recent connections: {e}");
                            }
                        }
                        storage
                    } else {
                        RecentConnectionsStorage::default()
                    }
                }
            }
            Err(e) => {
                eprintln!("Error getting recent connections path: {e}");
                RecentConnectionsStorage::default()
            }
        };

        // Deduplicate: keep only the first (most recent) entry per connection_url
        let mut seen = std::collections::HashSet::new();
        storage
            .connections
            .retain(|c| seen.insert(c.connection_url.clone()));

        storage
    }

    /// What `recent.toml` holds: every entry scrubbed of credentials, no
    /// matter what a caller put in the in-memory list.
    fn recent_connections_toml(&self) -> Result<String, Box<dyn Error>> {
        let storage = RecentConnectionsStorage {
            connections: self
                .recent_connections_storage
                .connections
                .iter()
                .map(RecentConnection::scrubbed)
                .collect(),
        };
        Ok(toml::to_string_pretty(&storage)?)
    }

    /// Save recent connections to separate file
    fn save_recent_connections(&self) -> Result<(), Box<dyn Error>> {
        let path = Self::get_recent_connections_path()?;
        let content = self.recent_connections_toml()?;
        write_file_atomically(&path, content.as_bytes())?;
        Ok(())
    }

    /// Load saved sessions from separate file
    fn load_saved_sessions() -> SavedSessionsStorage {
        match Self::get_saved_sessions_path() {
            Ok(path) => {
                if path.exists() {
                    match fs::read_to_string(&path) {
                        Ok(content) => match toml::from_str(&content) {
                            Ok(storage) => storage,
                            Err(e) => {
                                eprintln!(
                                    "Error parsing saved sessions file: {}",
                                    dbcrust_core::password_sanitizer::redact_error(&e)
                                );
                                SavedSessionsStorage::default()
                            }
                        },
                        Err(e) => {
                            eprintln!("Error reading saved sessions file: {e}");
                            SavedSessionsStorage::default()
                        }
                    }
                } else {
                    // File doesn't exist, check if we need to migrate from old config format
                    let migrated_sessions = Self::migrate_saved_sessions_if_needed();
                    if !migrated_sessions.is_empty() {
                        let storage = SavedSessionsStorage {
                            sessions: migrated_sessions,
                        };
                        // Save the migrated sessions to the new file
                        if let Ok(content) = toml::to_string_pretty(&storage) {
                            if let Err(e) = fs::write(&path, content) {
                                eprintln!("Error saving migrated saved sessions: {e}");
                            }
                        }
                        storage
                    } else {
                        SavedSessionsStorage::default()
                    }
                }
            }
            Err(e) => {
                eprintln!("Error getting saved sessions path: {e}");
                SavedSessionsStorage::default()
            }
        }
    }

    /// What `sessions.toml` holds: every session scrubbed of credentials.
    fn saved_sessions_toml(&self) -> Result<String, Box<dyn Error>> {
        let storage = SavedSessionsStorage {
            sessions: self
                .saved_sessions_storage
                .sessions
                .iter()
                .map(|(name, session)| (name.clone(), session.scrubbed()))
                .collect(),
        };
        Ok(toml::to_string_pretty(&storage)?)
    }

    /// Save saved sessions to separate file
    fn save_saved_sessions(&self) -> Result<(), Box<dyn Error>> {
        let path = Self::get_saved_sessions_path()?;
        let content = self.saved_sessions_toml()?;
        write_file_atomically(&path, content.as_bytes())?;
        Ok(())
    }

    /// Load Vault credentials using the ambient token sources.
    fn load_vault_credentials() -> VaultCredentialStorage {
        Self::load_vault_credentials_with_optional_token(None)
    }

    fn load_vault_credentials_with_optional_token(
        vault_token: Option<&str>,
    ) -> VaultCredentialStorage {
        match Self::get_vault_credentials_path() {
            Ok(path) => Self::load_vault_credentials_from(&path, vault_token),
            Err(e) => {
                eprintln!("Error getting vault credentials path: {e}");
                VaultCredentialStorage::default()
            }
        }
    }

    /// Read the cache without ever changing it: a file that cannot be
    /// decrypted or parsed (wrong or missing token, corruption, a newer
    /// format) is reported as locked and kept, so a later run with the right
    /// token still finds it. `vault_token: None` uses the ambient sources.
    fn read_vault_cache(path: &Path, vault_token: Option<&str>) -> VaultCacheRead {
        let encrypted = match fs::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return VaultCacheRead::Missing,
            Err(_) => return VaultCacheRead::Locked(VaultCacheLock::Unreadable),
        };
        let decrypted = match vault_token {
            Some(token) => dbcrust_secrets::legacy::vault_encryption::decrypt_data_with_token(
                &encrypted, token,
            ),
            None => dbcrust_secrets::legacy::vault_encryption::decrypt_data(&encrypted),
        };
        match decrypted {
            Ok(data) => match parse_vault_storage(&data) {
                Ok(Some(storage)) => VaultCacheRead::Loaded(storage),
                Ok(None) => VaultCacheRead::Locked(VaultCacheLock::NewerFormat),
                Err(_) => VaultCacheRead::Locked(VaultCacheLock::Malformed),
            },
            // A missing ambient token is expected when a lazy credential
            // process is configured: the cache is unlocked once it returns one
            Err(dbcrust_secrets::legacy::vault_encryption::EncryptionError::NoVaultToken) => {
                VaultCacheRead::Locked(VaultCacheLock::NoToken)
            }
            // Too short to be a cache at all: not "another token"
            Err(dbcrust_secrets::legacy::vault_encryption::EncryptionError::InvalidFormat) => {
                VaultCacheRead::Locked(VaultCacheLock::Malformed)
            }
            Err(_) => VaultCacheRead::Locked(VaultCacheLock::WrongToken),
        }
    }

    /// The loader: [`Self::read_vault_cache`] with a missing file as an empty
    /// cache. Never deletes or rewrites the file.
    fn load_vault_credentials_from(
        path: &Path,
        vault_token: Option<&str>,
    ) -> VaultCredentialStorage {
        match Self::read_vault_cache(path, vault_token) {
            VaultCacheRead::Missing => VaultCredentialStorage::default(),
            VaultCacheRead::Loaded(storage) => storage,
            VaultCacheRead::Locked(lock) => {
                debug!("Vault credential cache left untouched: {}", lock.reason());
                VaultCredentialStorage::locked(lock)
            }
        }
    }

    fn save_vault_credentials_with_optional_token(
        &self,
        vault_token: Option<&str>,
    ) -> Result<(), Box<dyn Error>> {
        Self::write_vault_storage(&self.vault_credential_storage, vault_token)
    }

    /// Encrypt `storage` with the Vault token (`None`: the ambient sources) and
    /// replace the cache file atomically (mode `0600`). A cache that could
    /// not be read is never overwritten: its entries would be lost and the file
    /// may belong to another token or version.
    fn write_vault_storage(
        storage: &VaultCredentialStorage,
        vault_token: Option<&str>,
    ) -> Result<(), Box<dyn Error>> {
        if let Some(lock) = storage.lock {
            return Err(format!(
                "the Vault credential cache is locked ({}) and was left untouched \
                 (use \\vcc to clear it)",
                lock.reason()
            )
            .into());
        }
        let path = Self::get_vault_credentials_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let content = toml::to_string_pretty(storage)?;
        let encrypted_data = match vault_token {
            Some(token) => dbcrust_secrets::legacy::vault_encryption::encrypt_data_with_token(
                content.as_bytes(),
                token,
            ),
            None => dbcrust_secrets::legacy::vault_encryption::encrypt_data(content.as_bytes()),
        }
        .map_err(|e| Box::new(e) as Box<dyn Error>)?;
        write_file_atomically(&path, &encrypted_data)?;
        Ok(())
    }

    /// Persist an already staged cache with an explicit Vault token.
    pub fn save_vault_storage_with_token(
        storage: &VaultCredentialStorage,
        vault_token: &str,
    ) -> Result<(), Box<dyn Error>> {
        Self::write_vault_storage(storage, Some(vault_token))
    }

    /// Save Vault credentials using the ambient token sources.
    fn save_vault_credentials(&self) -> Result<(), Box<dyn Error>> {
        self.save_vault_credentials_with_optional_token(None)
    }

    /// Migrate recent connections from main config file to separate file
    /// This reads the old config format and extracts recent_connections
    fn migrate_recent_connections_if_needed() -> Vec<RecentConnection> {
        if let Some(config_path) = get_config_path() {
            if let Ok(content) = fs::read_to_string(&config_path) {
                // Check if the config file contains recent_connections
                if content.contains("[[recent_connections]]") {
                    // Try to parse it as a TOML value to extract just the recent connections
                    if let Ok(toml_value) = toml::from_str::<toml::Value>(&content) {
                        if let Some(table) = toml_value.as_table() {
                            if let Some(recent_array) = table.get("recent_connections") {
                                if let Some(connections) = recent_array.as_array() {
                                    let mut migrated_connections = Vec::new();
                                    for conn_value in connections {
                                        if let Ok(connection) =
                                            conn_value.clone().try_into::<RecentConnection>()
                                        {
                                            migrated_connections.push(connection);
                                        }
                                    }
                                    if !migrated_connections.is_empty() {
                                        eprintln!(
                                            "📦 Migrating {} recent connections to separate file",
                                            migrated_connections.len()
                                        );
                                        return migrated_connections;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Vec::new()
    }

    /// Migrate saved sessions from main config file to separate file
    /// This reads the old config format and extracts saved_sessions
    fn migrate_saved_sessions_if_needed() -> HashMap<String, SavedSession> {
        if let Some(config_path) = get_config_path() {
            if let Ok(content) = fs::read_to_string(&config_path) {
                // Check if the config file contains saved_sessions
                if content.contains("[saved_sessions") || content.contains("saved_sessions") {
                    // Try to parse it as a TOML value to extract just the saved sessions
                    if let Ok(toml_value) = toml::from_str::<toml::Value>(&content) {
                        if let Some(table) = toml_value.as_table() {
                            if let Some(sessions_table) = table.get("saved_sessions") {
                                if let Some(sessions) = sessions_table.as_table() {
                                    let mut migrated_sessions = HashMap::new();
                                    for (name, session_value) in sessions {
                                        if let Ok(session) =
                                            session_value.clone().try_into::<SavedSession>()
                                        {
                                            migrated_sessions.insert(name.clone(), session);
                                        }
                                    }
                                    if !migrated_sessions.is_empty() {
                                        eprintln!(
                                            "📦 Migrating {} saved sessions to separate file",
                                            migrated_sessions.len()
                                        );
                                        return migrated_sessions;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        HashMap::new()
    }

    pub fn load() -> Self {
        // Check if another config load is already in progress
        if CONFIG_LOADING_IN_PROGRESS
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Another config load is in progress, return default config silently
            return Config {
                recent_connections_storage: Self::load_recent_connections(),
                saved_sessions_storage: Self::load_saved_sessions(),
                vault_credential_storage: Self::load_vault_credentials(),
                named_queries_storage: Self::load_named_queries(),
                ..Default::default()
            };
        }

        // We now own the lock, proceed with normal loading
        // Use a guard pattern to ensure the lock is released even if there's a panic
        struct LockGuard;
        impl Drop for LockGuard {
            fn drop(&mut self) {
                CONFIG_LOADING_IN_PROGRESS.store(false, Ordering::Release);
            }
        }
        let _guard = LockGuard;

        Self::load_with_retry_count(0)
    }

    fn load_with_retry_count(retry_count: u32) -> Self {
        const MAX_RETRIES: u32 = 3;

        if retry_count >= MAX_RETRIES {
            eprintln!(
                "Maximum config load retries ({MAX_RETRIES}) exceeded. Using default configuration."
            );
            eprintln!(
                "Please check your config file manually or delete it to regenerate: ~/.config/dbcrust/config.toml"
            );
            return Config {
                recent_connections_storage: Self::load_recent_connections(),
                saved_sessions_storage: Self::load_saved_sessions(),
                vault_credential_storage: Self::load_vault_credentials(),
                named_queries_storage: Self::load_named_queries(),
                ..Default::default()
            };
        }

        if retry_count > 0 {
            eprintln!("Config load retry attempt {retry_count}/{MAX_RETRIES}");
        }

        if let Some(config_path) = get_config_path() {
            match fs::read_to_string(&config_path) {
                Ok(content) => {
                    let config_result: Result<Config, toml::de::Error> = toml::from_str(&content);

                    // Debug: If parsing fails, show detailed information about the error
                    if let Err(ref e) = config_result {
                        eprintln!("TOML parsing error details:");
                        eprintln!(
                            "  Error: {}",
                            dbcrust_core::password_sanitizer::redact_error(&e)
                        );

                        // Check if it's specifically about autocomplete_enabled
                        if e.to_string().contains("autocomplete_enabled") {
                            eprintln!("  This is an autocomplete_enabled field type issue");

                            // Show the line content for debugging
                            if let Some(line_num) = e
                                .to_string()
                                .lines()
                                .next()
                                .and_then(|l| l.split("line ").nth(1))
                                .and_then(|l| l.split(',').next())
                                .and_then(|l| l.parse::<usize>().ok())
                            {
                                if let Some(line) = content.lines().nth(line_num - 1) {
                                    eprintln!(
                                        "  Problem line {}: {}",
                                        line_num,
                                        dbcrust_core::password_sanitizer::redact_text(line.trim())
                                    );
                                }
                            }
                        }
                    }

                    match config_result {
                        Ok(mut config) => {
                            // Load recent connections, saved sessions, and vault credentials from separate files
                            config.recent_connections_storage = Self::load_recent_connections();
                            config.saved_sessions_storage = Self::load_saved_sessions();
                            config.vault_credential_storage = Self::load_vault_credentials();
                            config.named_queries_storage = Self::load_named_queries();

                            // Move legacy queries before a documented save can omit the old map.
                            let had_legacy = !config.named_queries.is_empty();
                            if let Err(error) = config.migrate_legacy_named_queries() {
                                tracing::warn!(%error, "Could not migrate legacy saved queries");
                                return config;
                            }
                            // Also remove migrated entries from config.toml so a deleted query
                            // cannot be resurrected by a later reload.
                            if had_legacy || !config.has_all_fields(&content) {
                                if let Err(e) = config.save_with_documentation() {
                                    // Silent fallback - don't spam user with config save errors
                                    eprintln!(
                                        "Warning: Could not update config file with missing fields: {e}"
                                    );
                                    eprintln!("Continuing with existing configuration...");
                                }
                            }

                            config
                        }
                        Err(e) => {
                            if retry_count == 0 {
                                eprintln!(
                                    "Error parsing config file ({}), backing up and creating fresh config",
                                    dbcrust_core::password_sanitizer::redact_error(&e)
                                );

                                // Backup corrupted file and extract SSH tunnel patterns safely
                                let backup_path = config_path.with_extension("toml.backup");
                                if let Err(backup_err) = std::fs::copy(&config_path, &backup_path) {
                                    eprintln!(
                                        "Warning: Could not backup corrupted config: {backup_err}"
                                    );
                                } else {
                                    eprintln!(
                                        "Backed up corrupted config to: {}",
                                        backup_path.display()
                                    );
                                }

                                // Extract SSH tunnel patterns using regex (safer than TOML parsing)
                                let mut config = Config::default();

                                // Use regex to safely extract SSH tunnel patterns from corrupted file
                                let ssh_section_regex =
                                    regex::Regex::new(r"(?m)^\[ssh_tunnel_patterns\]$").unwrap();
                                let pattern_regex = regex::Regex::new(
                                    r#"(?m)^"([^"]+(?:\\.[^"]*)*)" = "([^"]+(?:\\.[^"]*)*)"$"#,
                                )
                                .unwrap();

                                if let Some(ssh_match) = ssh_section_regex.find(&content) {
                                    let ssh_section_start = ssh_match.end();

                                    // Find the next section or end of file
                                    let next_section_regex =
                                        regex::Regex::new(r"(?m)^\[[^\]]+\]$").unwrap();
                                    let ssh_section_end = next_section_regex
                                        .find_at(&content, ssh_section_start)
                                        .map(|m| m.start())
                                        .unwrap_or(content.len());

                                    let ssh_section = &content[ssh_section_start..ssh_section_end];

                                    // Extract only valid SSH tunnel patterns (skip corrupted config fields)
                                    for cap in pattern_regex.captures_iter(ssh_section) {
                                        let pattern = &cap[1];
                                        let tunnel_config = &cap[2];

                                        // Only accept patterns that look like SSH tunnel patterns
                                        // Valid patterns contain dots, backslashes, or tunnel configs contain '@'
                                        if (pattern.contains('.') || pattern.contains("\\\\"))
                                            && tunnel_config.contains('@')
                                        {
                                            // Unescape the pattern for internal storage
                                            let unescaped_pattern = pattern.replace("\\\\", "\\");
                                            config.ssh_tunnel_patterns.insert(
                                                unescaped_pattern,
                                                tunnel_config.to_string(),
                                            );
                                            eprintln!(
                                                "Preserved SSH tunnel pattern: {pattern} -> {}",
                                                dbcrust_core::password_sanitizer::sanitize_ssh_tunnel_string(
                                                    tunnel_config
                                                )
                                            );
                                        } else {
                                            eprintln!(
                                                "Skipping invalid SSH tunnel pattern: {pattern} -> {}",
                                                dbcrust_core::password_sanitizer::sanitize_ssh_tunnel_string(
                                                    tunnel_config
                                                )
                                            );
                                        }
                                    }
                                }

                                // Create fresh config with preserved SSH tunnel patterns
                                if let Err(save_err) = config.save_with_documentation() {
                                    eprintln!("Unable to create fresh config file: {save_err}");
                                    eprintln!("Using default configuration in memory...");

                                    // If save fails, return default config to prevent infinite loop
                                    config.recent_connections_storage =
                                        Self::load_recent_connections();
                                    config.saved_sessions_storage = Self::load_saved_sessions();
                                    config.vault_credential_storage =
                                        Self::load_vault_credentials();
                                    config.named_queries_storage = Self::load_named_queries();

                                    return config;
                                }

                                // Load separate storage files
                                config.recent_connections_storage = Self::load_recent_connections();
                                config.saved_sessions_storage = Self::load_saved_sessions();
                                config.vault_credential_storage = Self::load_vault_credentials();
                                config.named_queries_storage = Self::load_named_queries();

                                // Retry loading the freshly created config
                                eprintln!("Retrying config load after creating fresh config...");
                                Self::load_with_retry_count(retry_count + 1)
                            } else {
                                // On subsequent retries, show detailed error and fail
                                eprintln!(
                                    "Config parsing failed again on retry {retry_count}: {}",
                                    dbcrust_core::password_sanitizer::redact_error(&e)
                                );
                                eprintln!(
                                    "This suggests a persistent issue with the config structure."
                                );

                                // Return default config to prevent further retries
                                Config {
                                    recent_connections_storage: Self::load_recent_connections(),
                                    saved_sessions_storage: Self::load_saved_sessions(),
                                    vault_credential_storage: Self::load_vault_credentials(),
                                    named_queries_storage: Self::load_named_queries(),
                                    ..Default::default()
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    // Config file doesn't exist, create it with comprehensive documentation
                    let config = Config {
                        recent_connections_storage: Self::load_recent_connections(),
                        saved_sessions_storage: Self::load_saved_sessions(),
                        vault_credential_storage: Self::load_vault_credentials(),
                        named_queries_storage: Self::load_named_queries(),
                        ..Default::default()
                    };

                    // Create the config file with comprehensive documentation
                    if let Err(e) = config.save_with_documentation() {
                        eprintln!("Warning: Could not create config file: {e}");
                        eprintln!("Continuing with default configuration...");
                    }

                    config
                }
            }
        } else {
            // No config path available, return default config without creating file
            Config {
                recent_connections_storage: Self::load_recent_connections(),
                saved_sessions_storage: Self::load_saved_sessions(),
                vault_credential_storage: Self::load_vault_credentials(),
                named_queries_storage: Self::load_named_queries(),
                ..Default::default()
            }
        }
    }

    /// Write the config as bare TOML, WITHOUT the documentation comments.
    /// Prefer `save_with_documentation()` — this variant flattens the
    /// user-facing documented config file.
    pub fn save(&self) -> io::Result<()> {
        if let Some(config_path) = get_config_path() {
            ensure_config_dir(&config_path)?;

            let toml = toml::to_string(self)
                .map_err(|e| io::Error::other(format!("Serialization error: {e}")))?;

            write_file_atomically(&config_path, toml.as_bytes())?;
        }
        Ok(())
    }

    /// Save config with comprehensive documentation for all options
    pub fn save_with_documentation(&self) -> io::Result<()> {
        // Check if another config save is already in progress
        if CONFIG_SAVING_IN_PROGRESS
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Another config save is in progress, return error to prevent recursion
            return Err(io::Error::other(
                "Config save already in progress - preventing recursion",
            ));
        }

        // Use a guard pattern to ensure the lock is released even if there's a panic
        struct SaveGuard;
        impl Drop for SaveGuard {
            fn drop(&mut self) {
                CONFIG_SAVING_IN_PROGRESS.store(false, Ordering::Release);
            }
        }
        let _guard = SaveGuard;

        if let Some(config_path) = get_config_path() {
            ensure_config_dir(&config_path)?;
            let content = self.render_documented_config();
            write_file_atomically(&config_path, content.as_bytes())?;
        }
        Ok(())
    }

    /// Render the fully-documented config file content (what
    /// `save_with_documentation` writes). Separate from the save itself so
    /// tests can verify field completeness without touching the filesystem.
    pub fn render_documented_config(&self) -> String {
        {
            let mut content = String::new();

            // Header
            content.push_str("# DBCrust Configuration File\n");
            content.push_str("# This file contains all available configuration options with their current values.\n");
            content.push_str("# Lines starting with '#' are comments. Uncomment and modify values as needed.\n\n");

            // ROOT LEVEL FIELDS FIRST (to avoid TOML structure issues)
            // ================================================================================

            // Display Settings
            content.push_str("# ================================================================================\n");
            content.push_str("# DISPLAY SETTINGS\n");
            content.push_str("# Control how query results and interface elements are displayed\n");
            content.push_str("# ================================================================================\n\n");

            content.push_str("# Default row limit for query results (default: 100)\n");
            content.push_str(&format!("default_limit = {}\n\n", self.default_limit));

            content.push_str("# Use expanded display mode by default (default: false)\n");
            content.push_str(&format!(
                "expanded_display_default = {}\n\n",
                self.expanded_display_default
            ));

            content.push_str("# Show banner on startup (default: false)\n");
            content.push_str(&format!("show_banner = {}\n\n", self.show_banner));

            content.push_str("# Show server info on connection (default: true)\n");
            content.push_str(&format!("show_server_info = {}\n\n", self.show_server_info));

            content.push_str("# Indicator for multiline prompts (default: empty)\n");
            content.push_str(&format!(
                "multiline_prompt_indicator = {}\n\n",
                toml_string(&self.multiline_prompt_indicator)
            ));

            content.push_str(
                "# Number of columns to trigger interactive column selection (default: 10)\n",
            );
            content.push_str("# Set to 0 to disable automatic column selection\n");
            content.push_str(&format!(
                "column_selection_threshold = {}\n\n",
                self.column_selection_threshold
            ));

            content.push_str("# Default all columns selected in column selection (true = opt-out, false = opt-in) (default: false)\n");
            content.push_str(&format!(
                "column_selection_default_all = {}\n\n",
                self.column_selection_default_all
            ));

            content.push_str("# Test named queries before saving them (default: true)\n");
            content.push_str(
                "# When enabled, queries are validated by running EXPLAIN before saving\n",
            );
            content.push_str(&format!(
                "test_named_query_before_saving = {}\n\n",
                self.test_named_query_before_saving
            ));

            // Pager Settings
            content.push_str("# ================================================================================\n");
            content.push_str("# PAGER SETTINGS\n");
            content.push_str("# Configure output paging for large result sets\n");
            content.push_str("# ================================================================================\n\n");

            content.push_str("# Enable pager for large outputs (default: true)\n");
            content.push_str(&format!("pager_enabled = {}\n\n", self.pager_enabled));

            content.push_str("# Pager command (default: \"less -R\")\n");
            content.push_str(&format!(
                "pager_command = {}\n\n",
                toml_string(&self.pager_command)
            ));

            content.push_str("# Lines before triggering pager, 0 = terminal height (default: 0)\n");
            content.push_str(&format!(
                "pager_threshold_lines = {}\n\n",
                self.pager_threshold_lines
            ));

            // Features
            content.push_str("# ================================================================================\n");
            content.push_str("# FEATURES\n");
            content.push_str("# Enable or disable various features\n");
            content.push_str("# ================================================================================\n\n");

            content.push_str("# Enable SQL autocomplete (default: true)\n");
            content.push_str(&format!(
                "autocomplete_enabled = {}\n\n",
                self.autocomplete_enabled
            ));

            content.push_str("# Enable EXPLAIN mode by default (default: false)\n");
            content.push_str(&format!(
                "explain_mode_default = {}\n\n",
                self.explain_mode_default
            ));

            content.push_str(
                "# Reject write statements by default (best-effort guard; per-run override: --read-only[=false]) (default: false)\n",
            );
            content.push_str(&format!(
                "read_only_default = {}\n\n",
                self.read_only_default
            ));

            content.push_str("# Maximum number of recent connections to remember (default: 10)\n");
            content.push_str(&format!(
                "max_recent_connections = {}\n\n",
                self.max_recent_connections
            ));

            // Query Timeouts
            content.push_str("# ================================================================================\n");
            content.push_str("# TIMEOUT SETTINGS\n");
            content.push_str("# Configure query and metadata operation timeouts\n");
            content.push_str("# ================================================================================\n\n");

            content.push_str("# Query execution timeout in seconds (default: 30)\n");
            content.push_str(&format!(
                "query_timeout_seconds = {}\n\n",
                self.query_timeout_seconds
            ));

            content.push_str("# Time limit for each schema lookup made by autocomplete, in seconds (default: 10);\n");
            content.push_str(
                "# \\d, \\dt, the schema browser and the desktop app wait at least 60 seconds.\n",
            );
            content.push_str("# Takes effect on the next connection.\n");
            content.push_str(&format!(
                "metadata_timeout_seconds = {}\n\n",
                self.metadata_timeout_seconds
            ));

            // Vault Settings — root-level keys, MUST stay above the first
            // [table] section or TOML re-parents them into that table.
            content.push_str("# ================================================================================\n");
            content.push_str("# VAULT INTEGRATION\n");
            content.push_str("# HashiCorp Vault credential caching settings\n");
            content.push_str("# ================================================================================\n\n");

            content.push_str("# Enable Vault credential caching (default: true)\n");
            content.push_str(&format!(
                "vault_credential_cache_enabled = {}\n\n",
                self.vault_credential_cache_enabled
            ));

            content.push_str(
                "# Fetch fresh credentials at the next connection once less than this fraction of a\n# renewable lease remains (default: 0.25 = 25%). No renewal request is sent.\n",
            );
            content.push_str(&format!(
                "vault_cache_renewal_threshold = {}\n\n",
                self.vault_cache_renewal_threshold
            ));

            content.push_str(
                "# Don't cache or reuse a lease with less than this many seconds left (default: 300)\n",
            );
            content.push_str(&format!(
                "vault_cache_min_ttl_seconds = {}\n\n",
                self.vault_cache_min_ttl_seconds
            ));

            content.push_str(
                "# Optional command that prints a Vault token, JSON, or VAULT_TOKEN/VAULT_ADDR lines.\n",
            );
            content.push_str(
                "# It runs lazily only for vault:// targets when VAULT_TOKEN is absent.\n",
            );
            let escaped_vault_credential_process = self
                .vault_credential_process
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t");
            content.push_str(&format!(
                "vault_credential_process = \"{escaped_vault_credential_process}\"\n\n"
            ));

            // Vector Display Settings
            content.push_str("# ================================================================================\n");
            content.push_str("# VECTOR DISPLAY SETTINGS\n");
            content.push_str(
                "# Configure how PostgreSQL vectors (pgvector, embeddings) are displayed\n",
            );
            content.push_str("# ================================================================================\n\n");

            content
                .push_str("# Display mode: full, truncated, summary, viz (default: truncated)\n");
            content.push_str("[vector_display]\n");
            content.push_str(&format!(
                "display_mode = \"{}\"\n\n",
                self.vector_display.display_mode
            ));

            content.push_str(
                "# Number of elements to show at start/end when truncated (default: 5)\n",
            );
            content.push_str(&format!(
                "truncation_length = {}\n\n",
                self.vector_display.truncation_length
            ));

            content.push_str("# Width of ASCII viz visualization (default: 40)\n");
            content.push_str(&format!(
                "viz_width = {}\n\n",
                self.vector_display.viz_width
            ));

            content.push_str("# Show summary statistics with other modes (default: false)\n");
            content.push_str(&format!(
                "show_statistics = {}\n\n",
                self.vector_display.show_statistics
            ));

            content.push_str(
                "# Auto-switch to truncated mode above this dimension count (default: 20)\n",
            );
            content.push_str(&format!(
                "dimension_threshold = {}\n\n",
                self.vector_display.dimension_threshold
            ));

            content.push_str("# Show dimension count in all display modes (default: true)\n");
            content.push_str(&format!(
                "show_dimensions = {}\n\n",
                self.vector_display.show_dimensions
            ));

            content.push_str("# Elements per row in full-mode matrix layout (default: 8)\n");
            content.push_str(&format!(
                "full_elements_per_row = {}\n\n",
                self.vector_display.full_elements_per_row
            ));

            content.push_str("# Show row numbers in full-mode matrix layout (default: true)\n");
            content.push_str(&format!(
                "full_show_row_numbers = {}\n\n",
                self.vector_display.full_show_row_numbers
            ));

            // Complex Data Display Settings
            content.push_str("# ================================================================================\n");
            content.push_str("# COMPLEX DATA DISPLAY SETTINGS\n");
            content.push_str(
                "# Configure how arrays, JSON, and other composite values are displayed\n",
            );
            content.push_str("# ================================================================================\n\n");

            content
                .push_str("# Display mode: full, truncated, summary, viz (default: truncated)\n");
            content.push_str("[complex_display]\n");
            content.push_str(&format!(
                "display_mode = \"{}\"\n\n",
                self.complex_display.display_mode
            ));

            content.push_str("# Maximum elements to show in truncated mode (default: 5)\n");
            content.push_str(&format!(
                "truncation_length = {}\n\n",
                self.complex_display.truncation_length
            ));

            content.push_str("# Width of visualization modes (default: 40)\n");
            content.push_str(&format!(
                "viz_width = {}\n\n",
                self.complex_display.viz_width
            ));

            content.push_str("# Show metadata/statistics (default: false)\n");
            content.push_str(&format!(
                "show_metadata = {}\n\n",
                self.complex_display.show_metadata
            ));

            content.push_str(
                "# Auto-switch to truncated mode above this element count (default: 20)\n",
            );
            content.push_str(&format!(
                "size_threshold = {}\n\n",
                self.complex_display.size_threshold
            ));

            content.push_str("# Show size/dimension information (default: true)\n");
            content.push_str(&format!(
                "show_dimensions = {}\n\n",
                self.complex_display.show_dimensions
            ));

            content.push_str("# Elements per row in full mode (default: 8)\n");
            content.push_str(&format!(
                "full_elements_per_row = {}\n\n",
                self.complex_display.full_elements_per_row
            ));

            content.push_str("# Maximum display width (default: 80)\n");
            content.push_str(&format!(
                "max_width = {}\n\n",
                self.complex_display.max_width
            ));

            content.push_str("# Show row/field numbers in full mode (default: true)\n");
            content.push_str(&format!(
                "full_show_numbers = {}\n\n",
                self.complex_display.full_show_numbers
            ));

            content.push_str("# Pretty-print JSON values, false = compact (default: false)\n");
            content.push_str(&format!(
                "json_pretty_print = {}\n\n",
                self.complex_display.json_pretty_print
            ));

            // AI Assistant Settings
            content.push_str("# ================================================================================\n");
            content.push_str("# AI ASSISTANT\n");
            content.push_str("# Configure AI-powered text-to-SQL and query assistance\n");
            content.push_str("# Prefix queries with ?? to generate SQL from natural language\n");
            content.push_str("# ================================================================================\n\n");
            content.push_str("[ai]\n");
            content.push_str(
                "# Enable AI assistant features (default: false — opt in with \\ai setup)\n",
            );
            content.push_str(&format!("enabled = {}\n\n", self.ai.enabled));
            content.push_str(
                "# Provider: \"auto\" infers it from the model name (claude-* -> Anthropic,\n",
            );
            content.push_str(
                "# gpt-* -> OpenAI, ...). Set a genai provider key (anthropic, openai,\n",
            );
            content
                .push_str("# gemini, ollama, groq, ...) to force one regardless of the model.\n");
            content.push_str(&format!(
                "provider = {}\n\n",
                toml_string(&self.ai.provider)
            ));
            content.push_str(
                "# Model identifier. With provider = \"auto\" the provider is inferred\n",
            );
            content.push_str(
                "# from this name; provider::model syntax also works (groq::llama-3.1-70b).\n",
            );
            content.push_str(
                "# Powered by the genai crate — 25+ providers, no hardcoded model lists.\n",
            );
            content.push_str(&format!("model = {}\n\n", toml_string(&self.ai.model)));
            content
                .push_str("# Authentication: api_key (default), or chatgpt_subscription to use\n");
            content.push_str(
                "# your ChatGPT plan instead of an API key (OpenAI only — run \\ai login).\n",
            );
            content.push_str(&format!("auth_method = \"{}\"\n\n", self.ai.auth_method));
            content
                .push_str("# Optional custom endpoint base URL (self-hosted, Ollama, LM Studio,\n");
            content.push_str(
                "# or any OpenAI-compatible gateway). Empty uses the provider default.\n",
            );
            match &self.ai.endpoint {
                Some(url) if !url.is_empty() => {
                    content.push_str(&format!("endpoint = {}\n\n", toml_string(url)))
                }
                _ => content.push_str("# endpoint = \"http://localhost:11434\"\n\n"),
            }
            content.push_str("# Max output tokens (default: 4096)\n");
            content.push_str(&format!("max_tokens = {}\n\n", self.ai.max_tokens));
            content.push_str("# Sampling temperature, 0.0 = deterministic (default: 0.0)\n");
            content.push_str(&format!("temperature = {}\n\n", self.ai.temperature));
            content.push_str("# Enable streaming responses (default: true)\n");
            content.push_str(&format!("streaming = {}\n\n", self.ai.streaming));
            content.push_str("# Max tables to include in schema context (default: 50)\n");
            content.push_str(&format!(
                "max_schema_tables = {}\n\n",
                self.ai.max_schema_tables
            ));
            content.push_str("# Show generated SQL before execution (default: true)\n");
            content.push_str(&format!(
                "show_generated_sql = {}\n\n",
                self.ai.show_generated_sql
            ));
            content.push_str(
                "# Execution mode after SQL generation: confirm, auto_select, auto_execute\n",
            );
            content.push_str(&format!(
                "execution_mode = \"{}\"\n\n",
                self.ai.execution_mode
            ));
            content.push_str(
                "# Number of conversation exchanges to keep (0 = stateless) (default: 5)\n",
            );
            content.push_str(&format!("history_length = {}\n\n", self.ai.history_length));
            content.push_str(
                "# Maximum tool-call turns for the ??? agentic investigation loop (default: 8)\n",
            );
            content.push_str(&format!(
                "agentic_max_iterations = {}\n\n",
                self.ai.agentic_max_iterations
            ));
            content.push_str(
                "# Maximum rows from one agentic tool query fed back to the model (default: 50)\n",
            );
            content.push_str(&format!(
                "agentic_max_rows_per_tool = {}\n\n",
                self.ai.agentic_max_rows_per_tool
            ));

            // NOW ADD TABLE SECTIONS AFTER ALL ROOT-LEVEL FIELDS
            // ================================================================================

            // SSH Tunnel Patterns
            content.push_str("# ================================================================================\n");
            content.push_str("# SSH TUNNEL PATTERNS\n");
            content
                .push_str("# Automatically open SSH tunnels for hosts matching these patterns\n");
            content.push_str("# Format: \"regex_pattern\" = \"user@ssh_host:port\"\n");
            content.push_str("# Supports command substitution with backticks: \"pattern\" = \"user@`command`\"\n");
            content.push_str("# When several patterns match a host, the longest pattern wins, then the alphabetically first\n");
            content.push_str("# Without a :port, ssh uses the Port of ~/.ssh/config (else 22); a password in the target is ignored\n");
            content.push_str("# ================================================================================\n\n");
            content.push_str("[ssh_tunnel_patterns]\n");
            if self.ssh_tunnel_patterns.is_empty() {
                content.push_str("# Example patterns:\n");
                content
                    .push_str("# \".*\\.rds\\.amazonaws\\.com\" = \"user@bastion.example.com\"\n");
                content.push_str("# \"prod-.*\\.internal\" = \"user@`get-bastion-ip.sh`\"\n");
            } else {
                for (pattern, tunnel_config) in &self.ssh_tunnel_patterns {
                    // Properly escape strings for TOML format
                    let escaped_pattern = pattern.replace('\\', "\\\\").replace('"', "\\\"");
                    let escaped_config = tunnel_config.replace('\\', "\\\\").replace('"', "\\\"");
                    content.push_str(&format!("\"{escaped_pattern}\" = \"{escaped_config}\"\n"));
                }
            }
            content.push('\n');

            // Logging Configuration
            content.push_str("# ================================================================================\n");
            content.push_str("# LOGGING CONFIGURATION\n");
            content.push_str("# Configure application logging for debugging\n");
            content.push_str("# ================================================================================\n\n");
            content.push_str("[logging]\n");
            content.push_str("# Log level: \"trace\", \"debug\", \"info\", \"warn\", \"error\" (default: info)\n");
            content.push_str(&format!("level = \"{}\"\n\n", self.logging.level));
            content.push_str("# Output logs to console (default: true)\n");
            content.push_str(&format!(
                "console_output = {}\n\n",
                self.logging.console_output
            ));
            content.push_str("# Output logs to file (default: false)\n");
            content.push_str(&format!("file_output = {}\n\n", self.logging.file_output));
            content.push_str("# Log file path (default: ~/.config/dbcrust/logs/dbcrust.log)\n");
            content.push_str(&format!(
                "file_path = {}\n\n",
                toml_string(&self.logging.file_path)
            ));
            content.push_str("# Maximum log file size in MB before rotation (default: 10)\n");
            content.push_str(&format!(
                "max_file_size_mb = {}\n\n",
                self.logging.max_file_size_mb
            ));
            content.push_str("# Number of rotated log files to keep (default: 5)\n");
            content.push_str(&format!("max_files = {}\n\n", self.logging.max_files));

            // History Configuration
            content.push_str("# ================================================================================\n");
            content.push_str("# HISTORY CONFIGURATION\n");
            content.push_str("# Configure per-session command history management\n");
            content.push_str("# ================================================================================\n\n");
            content.push_str("[history]\n");
            content.push_str(
                "# Enable per-session history (separate history per connection) (default: true)\n",
            );
            content.push_str(&format!(
                "per_session_enabled = {}\n\n",
                self.history.per_session_enabled
            ));
            content.push_str("# Maximum number of history files to keep (default: 50)\n");
            content.push_str(&format!(
                "max_history_files = {}\n\n",
                self.history.max_history_files
            ));
            content.push_str("# Clean up old unused history files after N days (default: 90)\n");
            content.push_str(&format!(
                "cleanup_after_days = {}\n\n",
                self.history.cleanup_after_days
            ));

            // Secret storage
            content.push_str("# ================================================================================\n");
            content.push_str("# SECRET STORAGE\n");
            content.push_str("# Where saved passwords, AI API keys and OAuth tokens are kept.\n");
            content.push_str("# Inspect with `dbcrust secrets status`; move old data with `dbcrust secrets migrate`.\n");
            content.push_str("# ================================================================================\n\n");
            content.push_str("[secrets]\n");
            content.push_str(
                "# Backend: \"auto\" (OS keychain on macOS/Windows, passphrase-encrypted file on\n",
            );
            content.push_str("# Linux), \"keychain\" or \"file\". A locked or unavailable backend is an error,\n");
            content.push_str("# never a silent fallback to a weaker store. (default: auto)\n");
            content.push_str(&format!(
                "backend = \"{}\"\n\n",
                self.secrets.backend.as_str()
            ));
            content.push_str(
                "# Remember the unlocked file key for the login session (Linux keyutils session\n",
            );
            content.push_str(
                "# keyring) so the passphrase is asked once; `dbcrust secrets lock` clears it.\n",
            );
            content.push_str("# Only used by the \"file\" backend. (default: true)\n");
            content.push_str(&format!(
                "file_unlock_cache = {}\n\n",
                self.secrets.file_unlock_cache
            ));

            // Legacy unscoped saved queries move to named_queries.toml when
            // the config loads. If that write failed they are still in
            // memory: keep them here so saving settings never drops them.
            if !self.named_queries.is_empty() {
                let legacy: std::collections::BTreeMap<_, _> = self.named_queries.iter().collect();
                if let Ok(table) = toml::to_string(&legacy) {
                    content
                        .push_str("# Saved queries from an older DBCrust version. They move to\n");
                    content
                        .push_str("# named_queries.toml the next time the configuration loads.\n");
                    content.push_str("[named_queries]\n");
                    content.push_str(&table);
                    content.push('\n');
                }
            }

            content
        }
    }

    /// Check if the config file contains all expected fields
    /// This helps detect when a config needs to be upgraded with missing options
    fn has_all_fields(&self, file_content: &str) -> bool {
        // List of key fields/sections that should exist in a complete config
        let required_fields = [
            "default_limit",
            "expanded_display_default",
            "autocomplete_enabled",
            "explain_mode_default",
            "read_only_default",
            "column_selection_threshold",
            "pager_enabled",
            "pager_command",
            "pager_threshold_lines",
            "show_banner",
            "show_server_info",
            "multiline_prompt_indicator",
            "vault_credential_cache_enabled",
            "vault_cache_renewal_threshold",
            "vault_cache_min_ttl_seconds",
            "vault_credential_process",
            "query_timeout_seconds",
            "metadata_timeout_seconds",
            "max_recent_connections",
            "[logging]",
            "[history]",
            "[secrets]",
            "file_unlock_cache",
            "per_session_enabled",
            "max_history_files",
            "cleanup_after_days",
            // NOTE: every entry here must actually be written by
            // save_with_documentation(), otherwise the config file is
            // regenerated on every launch (and user comments wiped).
            "[vector_display]",
            "[complex_display]",
            "[ai]",
            // Triggers a one-time regeneration for configs written before the
            // [vector_display] gap + vault-keys-inside-[ai] placement fixes.
            "full_show_row_numbers",
        ];

        // Check if all required fields are present in the file content
        required_fields
            .iter()
            .all(|field| file_content.contains(field))
    }

    /// Migrate old unscoped queries before rewriting config.toml. A scoped
    /// global with the same name wins. Memory changes only after persistence.
    fn migrate_legacy_named_queries(&mut self) -> Result<(), Box<dyn Error>> {
        if self.named_queries.is_empty() {
            return Ok(());
        }
        self.migrate_legacy_named_queries_to(&Self::get_named_queries_path()?)
    }

    fn migrate_legacy_named_queries_to(&mut self, path: &Path) -> Result<(), Box<dyn Error>> {
        // An existing file that could not be read is left alone (and the
        // legacy queries stay in config.toml): `save_to` refuses it
        let mut storage = self.named_queries_storage.clone();
        for (name, sql) in &self.named_queries {
            let key = NamedQueriesStorage::generate_key(name, &NamedQueryScope::Global);
            storage.queries.entry(key).or_insert_with(|| NamedQuery {
                query: sql.clone(),
                scope: NamedQueryScope::Global,
                created_at: Utc::now(),
                description: None,
            });
        }
        storage.save_to(path)?;
        self.named_queries_storage = storage;
        self.named_queries.clear();
        Ok(())
    }

    /// Save a global query using the dedicated storage file.
    pub fn add_named_query(&mut self, name: &str, query: &str) -> Result<(), Box<dyn Error>> {
        self.add_named_query_with_scope(name, query, NamedQueryScope::Global)
    }

    /// Save a query, preserving its creation date and description on overwrite.
    pub fn add_named_query_with_scope(
        &mut self,
        name: &str,
        query: &str,
        scope: NamedQueryScope,
    ) -> Result<(), Box<dyn Error>> {
        let key = NamedQueriesStorage::generate_key(name, &scope);
        let old = self.named_queries_storage.queries.get(&key);
        let entry = NamedQuery {
            query: query.to_string(),
            scope,
            created_at: old.map_or_else(Utc::now, |entry| entry.created_at),
            description: old.and_then(|entry| entry.description.clone()),
        };
        self.replace_named_query(old.map(|_| key.as_str()), name, entry)?;
        self.named_queries.remove(name);
        Ok(())
    }

    /// Delete a legacy in-memory entry or a migrated global query.
    pub fn delete_named_query(&mut self, name: &str) -> Result<bool, Box<dyn Error>> {
        let existed = self.delete_named_query_with_scope(name, &NamedQueryScope::Global)?;
        let legacy = self.named_queries.remove(name).is_some();
        if legacy {
            self.save_with_documentation()?;
        }
        Ok(existed || legacy)
    }

    /// Insert, rename or re-scope in one transaction (see
    /// [`NamedQueriesStorage::replace`]) and persist `named_queries.toml`.
    /// Memory changes only once the file is written, so a failed write
    /// leaves the original entry intact.
    pub fn replace_named_query(
        &mut self,
        old_key: Option<&str>,
        name: &str,
        entry: NamedQuery,
    ) -> Result<String, Box<dyn Error>> {
        let mut storage = self.named_queries_storage.clone();
        let key = storage.replace(old_key, name, entry)?;
        storage.save_to_disk()?;
        self.named_queries_storage = storage;
        Ok(key)
    }

    /// Update the optional description without changing SQL or identity.
    pub fn set_named_query_description(
        &mut self,
        key: &str,
        description: Option<String>,
    ) -> Result<(), Box<dyn Error>> {
        let mut entry = self
            .get_named_query_with_scope(key)
            .cloned()
            .ok_or("This saved query no longer exists.")?;
        entry.description = description;
        let name = NamedQueriesStorage::name_in_key(key, &entry.scope).to_string();
        self.replace_named_query(Some(key), &name, entry)?;
        Ok(())
    }

    /// Replace this config's copy of one user-data file's content with
    /// `other`'s. The desktop app changes sessions, recents and the Vault
    /// cache on a copy of its config (the helpers write their file), then
    /// publishes the result this way, so its store lock is never held for
    /// file I/O.
    pub fn copy_storage_from(&mut self, other: &Config, file: StorageFile) {
        match file {
            StorageFile::SavedSessions => {
                self.saved_sessions_storage = other.saved_sessions_storage.clone();
            }
            StorageFile::RecentConnections => {
                self.recent_connections_storage = other.recent_connections_storage.clone();
            }
            StorageFile::VaultCredentials => {
                self.vault_credential_storage = other.vault_credential_storage.clone();
            }
        }
    }

    /// The scoped saved queries (`named_queries.toml`).
    pub fn named_queries_storage(&self) -> &NamedQueriesStorage {
        &self.named_queries_storage
    }

    /// Mutable access to the scoped saved queries, for callers that change
    /// them in memory and persist a copy with
    /// [`NamedQueriesStorage::save_to_disk`] themselves (the desktop app
    /// writes outside its config lock).
    pub fn named_queries_storage_mut(&mut self) -> &mut NamedQueriesStorage {
        &mut self.named_queries_storage
    }

    /// Delete a named query from the new storage (new API)
    pub fn delete_named_query_with_scope(
        &mut self,
        name: &str,
        scope: &NamedQueryScope,
    ) -> Result<bool, Box<dyn Error>> {
        let mut storage = self.named_queries_storage.clone();
        let existed = storage.delete_by_name_and_scope(name, scope);
        if existed {
            storage.save_to_disk()?;
            self.named_queries_storage = storage;
        }
        Ok(existed)
    }

    pub fn get_named_query(&self, name: &str) -> Option<&String> {
        self.named_queries.get(name).or_else(|| {
            self.named_queries_storage
                .get(name, &NamedQueryScope::Global)
                .map(|entry| &entry.query)
        })
    }

    /// Get a named query from the new storage (new API)
    pub fn get_named_query_with_scope(&self, name: &str) -> Option<&NamedQuery> {
        self.named_queries_storage.queries.get(name)
    }

    /// Get a named query that's available in the current context
    pub fn get_available_named_query(
        &self,
        name: &str,
        current_database_type: Option<&DatabaseType>,
        current_session_id: Option<&str>,
    ) -> Option<&NamedQuery> {
        self.named_queries_storage
            .find_by_name(name, current_database_type, current_session_id)
    }

    pub fn list_named_queries(&self) -> Vec<(String, String)> {
        self.named_queries
            .iter()
            .map(|(name, query)| (name.clone(), query.clone()))
            .collect()
    }

    /// List all named queries with scope information (new API)
    pub fn list_named_queries_with_scope(&self) -> Vec<(String, String, NamedQueryScope)> {
        self.named_queries_storage
            .queries
            .iter()
            .map(|(name, query)| (name.clone(), query.query.clone(), query.scope.clone()))
            .collect()
    }

    /// List named queries available in current context (filtered by scope)
    pub fn list_available_named_queries(
        &self,
        current_database_type: Option<&DatabaseType>,
        current_session_id: Option<&str>,
    ) -> Vec<(String, String, NamedQueryScope)> {
        self.named_queries_storage
            .get_available_queries(current_database_type, current_session_id)
            .into_iter()
            .map(|(name, query)| (name, query.query.clone(), query.scope.clone()))
            .collect()
    }

    /// Get available named query names only (for autocomplete)
    pub fn get_available_named_queries(&self) -> Vec<(String, String)> {
        // For autocomplete, we don't have access to current context, so return all
        self.named_queries_storage
            .queries
            .iter()
            .map(|(key, query)| {
                let name = NamedQueriesStorage::name_in_key(key, &query.scope);
                (name.to_string(), query.query.clone())
            })
            .collect()
    }

    // Session management methods

    /// Save session from actual connection info (for Docker and other resolved connections)
    pub fn save_session_from_connection_info(
        &mut self,
        name: &str,
        connection_info: &dbcrust_core::database::ConnectionInfo,
    ) -> Result<(), Box<dyn Error>> {
        self.save_session_from_connection_info_with_password_command(name, connection_info, None)
    }

    /// Save session from actual connection info with an optional password retrieval command.
    pub fn save_session_from_connection_info_with_password_command(
        &mut self,
        name: &str,
        connection_info: &dbcrust_core::database::ConnectionInfo,
        password_command: Option<&str>,
    ) -> Result<(), Box<dyn Error>> {
        self.save_session_with_ssh_tunnel(name, connection_info, password_command, None)
    }

    /// [`Self::save_session_from_connection_info_with_password_command`] that
    /// also stores the SSH tunnel the connection was opened through.
    ///
    /// `ssh_tunnel` is the explicit or saved tunnel of the live connection (see
    /// `Database::ssh_tunnel_settings`); its password is never stored. Without
    /// one, the tunnel of an existing session of the same name is kept only if
    /// the new session targets the same server, never copied to another target.
    pub fn save_session_with_ssh_tunnel(
        &mut self,
        name: &str,
        connection_info: &dbcrust_core::database::ConnectionInfo,
        password_command: Option<&str>,
        ssh_tunnel: Option<&SSHTunnelConfig>,
    ) -> Result<(), Box<dyn Error>> {
        // For Docker connections, we want to save a special marker that can be re-resolved
        let (host, port, user, dbname) = if connection_info.is_docker_connection() {
            // For Docker connections, save a special format that can be re-resolved
            (
                format!(
                    "DOCKER:{}",
                    connection_info
                        .docker_container
                        .as_ref()
                        .unwrap_or(&"unknown".to_string())
                ),
                0, // Port 0 indicates Docker connection
                connection_info
                    .username
                    .as_ref()
                    .unwrap_or(&"".to_string())
                    .clone(),
                connection_info
                    .database
                    .as_ref()
                    .unwrap_or(&"".to_string())
                    .clone(),
            )
        } else {
            // For regular connections, use the actual connection details
            let (host, port) = stored_address(connection_info);
            (
                host,
                port,
                connection_info
                    .username
                    .as_ref()
                    .unwrap_or(&"".to_string())
                    .clone(),
                connection_info
                    .database
                    .as_ref()
                    .unwrap_or(&"".to_string())
                    .clone(),
            )
        };

        // Normalize SQLite file paths to absolute paths
        let normalized_file_path = if connection_info.database_type.is_file_based() {
            match &connection_info.file_path {
                Some(path) => Some(Self::normalize_sqlite_path(path)?),
                None => None,
            }
        } else {
            connection_info.file_path.clone()
        };

        let mut options = connection_info.options.clone();
        if connection_info.is_docker_connection() {
            // The daemon pin belongs to one live connection; TLS is part of
            // the saved target (`ssl=true`, like in `docker://` URLs)
            options.remove(dbcrust_core::docker_target::PINNED_DAEMON_OPTION);
            if connection_info.use_tls {
                options.insert("ssl".to_string(), "true".to_string());
            }
        }
        if let Some(command) = password_command
            .map(str::trim)
            .filter(|command| !command.is_empty())
        {
            options.retain(|key, _| !is_password_command_option_key(key));
            options.insert("password_command".to_string(), command.to_string());
        }

        let mut session = SavedSession {
            host,
            port,
            user,
            dbname,
            ssh_tunnel: None,
            database_type: connection_info.database_type.clone(),
            file_path: normalized_file_path,
            options,
            exact_path: connection_info.database_type.is_file_based(),
        };
        session.ssh_tunnel = ssh_tunnel
            .filter(|tunnel| tunnel.enabled && !tunnel.ssh_host.trim().is_empty())
            .cloned()
            .or_else(|| {
                self.saved_sessions_storage
                    .sessions
                    .get(name)
                    .filter(|existing| existing.same_target(&session))
                    .and_then(|existing| existing.ssh_tunnel.clone())
            });
        // Secret-looking options (sslpassword…) move into the secret store,
        // bound to this target, instead of being dropped by the scrub below.
        session.store_secret_options();
        let session = session.scrubbed();

        self.saved_sessions_storage
            .sessions
            .insert(name.to_string(), session);
        self.save_saved_sessions()?;
        Ok(())
    }

    pub fn delete_session(&mut self, name: &str) -> Result<bool, Box<dyn Error>> {
        let existed = self.saved_sessions_storage.sessions.remove(name).is_some();
        if existed {
            self.save_saved_sessions()?;
        }
        Ok(existed)
    }

    pub fn get_session(&self, name: &str) -> Option<&SavedSession> {
        self.saved_sessions_storage.sessions.get(name)
    }

    pub fn list_sessions(&self) -> Vec<(String, SavedSession)> {
        self.saved_sessions_storage
            .sessions
            .iter()
            .map(|(name, session)| (name.clone(), session.clone()))
            .collect()
    }

    pub fn parse_ssh_tunnel_string(&self, ssh_tunnel_str: &str) -> Option<SSHTunnelConfig> {
        // Format: [user[:password]@]ssh_host[:ssh_port]
        let mut ssh_config = SSHTunnelConfig {
            enabled: true,
            ..Default::default()
        };

        // Check if string is empty
        if ssh_tunnel_str.trim().is_empty() {
            return None;
        }

        // Parse the string
        if ssh_tunnel_str.contains('@') {
            let parts: Vec<&str> = ssh_tunnel_str.split('@').collect();
            if parts.len() == 2 {
                // Parse user[:password] part
                let credentials = parts[0];
                if credentials.contains(':') {
                    let cred_parts: Vec<&str> = credentials.split(':').collect();
                    ssh_config.ssh_username = Some(cred_parts[0].to_string());
                    ssh_config.ssh_password = Some(cred_parts[1].to_string());
                } else {
                    ssh_config.ssh_username = Some(credentials.to_string());
                }

                // Parse host[:port] part
                let host_port = parts[1];
                if host_port.contains(':') {
                    let hp_parts: Vec<&str> = host_port.split(':').collect();
                    ssh_config.ssh_host = hp_parts[0].to_string();
                    if let Ok(port) = hp_parts[1].parse::<u16>() {
                        ssh_config.ssh_port = Some(port);
                    }
                } else {
                    ssh_config.ssh_host = host_port.to_string();
                }
            }
        } else {
            // Only hostname[:port] provided
            if ssh_tunnel_str.contains(':') {
                let parts: Vec<&str> = ssh_tunnel_str.split(':').collect();
                ssh_config.ssh_host = parts[0].to_string();
                if let Ok(port) = parts[1].parse::<u16>() {
                    ssh_config.ssh_port = Some(port);
                }
            } else {
                ssh_config.ssh_host = ssh_tunnel_str.to_string();
            }
        }

        Some(ssh_config)
    }

    fn resolve_command_in_tunnel_config(
        &self,
        tunnel_config: &str,
    ) -> Result<String, Box<dyn Error>> {
        use std::process::Command;

        let mut result = tunnel_config.to_string();

        // Find all command patterns between backticks
        let mut start = 0;
        while let Some(start_pos) = result[start..].find('`') {
            let absolute_start = start + start_pos;
            if let Some(end_pos) = result[absolute_start + 1..].find('`') {
                let absolute_end = absolute_start + 1 + end_pos;

                // Extract the command between backticks
                let command_str = &result[absolute_start + 1..absolute_end];

                // Execute the command
                let output = if cfg!(target_os = "windows") {
                    let mut cmd = Command::new("cmd");
                    cmd.args(["/C", command_str]);
                    crate::process::suppress_console_window(&mut cmd);
                    cmd.output()
                        .map_err(|e| format!("Failed to execute command '{command_str}': {e}"))?
                } else {
                    Command::new("sh")
                        .args(["-c", command_str])
                        .output()
                        .map_err(|e| format!("Failed to execute command '{command_str}': {e}"))?
                };

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(format!(
                        "Command '{}' failed with exit code {}: {}",
                        command_str,
                        output.status.code().unwrap_or(-1),
                        stderr
                    )
                    .into());
                }

                // Get the command output and trim whitespace
                let command_output = String::from_utf8_lossy(&output.stdout).trim().to_string();

                // Replace the command pattern with the output
                result.replace_range(absolute_start..=absolute_end, &command_output);

                // Continue searching from the end of the replacement
                start = absolute_start + command_output.len();
            } else {
                // No matching closing backtick found
                return Err("Unmatched backtick in SSH tunnel pattern".into());
            }
        }

        Ok(result)
    }

    /// The tunnel for `host`. When several patterns match, the longest pattern
    /// wins, then the alphabetically first (the map's own order is random).
    pub fn get_ssh_tunnel_for_host(&self, host: &str) -> Option<SSHTunnelConfig> {
        let mut patterns: Vec<(&String, &String)> = self.ssh_tunnel_patterns.iter().collect();
        patterns.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
        for (pattern, tunnel_config) in patterns {
            if let Ok(regex) = Regex::new(pattern) {
                if regex.is_match(host) {
                    // Check if tunnel_config contains command syntax with backticks
                    let resolved_config = if tunnel_config.contains('`') {
                        match self.resolve_command_in_tunnel_config(tunnel_config) {
                            Ok(resolved) => resolved,
                            Err(e) => {
                                eprintln!(
                                    "Error executing command in SSH tunnel pattern: {}",
                                    dbcrust_core::password_sanitizer::redact_text(&e.to_string())
                                );
                                return None;
                            }
                        }
                    } else {
                        tunnel_config.clone()
                    };
                    return self.parse_ssh_tunnel_string(&resolved_config);
                }
            }
        }
        None
    }

    // Helper function to convert SQLite file paths to absolute paths for storage
    // This function expects relative paths (from sqlite:/// URLs) and converts them to absolute
    fn normalize_sqlite_path(file_path: &str) -> Result<String, Box<dyn Error>> {
        // The in-memory database (`duckdb://:memory:`) is not a path
        if file_path == dbcrust_core::database::DUCKDB_MEMORY_PATH {
            return Ok(file_path.to_string());
        }
        let path = Path::new(file_path);

        // Make the relative path absolute based on current directory
        let current_dir = std::env::current_dir()?;
        // (`components` drops the `.` segments: `/cwd/./x.db` is `/cwd/x.db`)
        let absolute_path: std::path::PathBuf = current_dir.join(path).components().collect();

        // Try to canonicalize, fall back to the absolute path if that fails (e.g., file doesn't exist)
        match absolute_path.canonicalize() {
            Ok(canonical) => Ok(dbcrust_core::database::native_file_path(
                canonical.to_string_lossy().to_string(),
            )),
            Err(_) => Ok(absolute_path.to_string_lossy().to_string()),
        }
    }

    /// A SQLite URL as stored in the recent list: always the absolute path
    /// (`sqlite:////abs/x.db`). `sqlite:///abs/x.db` is already absolute (it
    /// used to be joined to the current directory a second time), `./x.db` and
    /// `../x.db` are resolved against it, anything else (`:memory:`, other
    /// schemes) is kept as typed.
    fn normalize_sqlite_recent_url(connection_url: String) -> Result<String, Box<dyn Error>> {
        // the scheme is case-insensitive: `SQLITE:///x.db` is stored as `sqlite:`
        let connection_url = match connection_url.get(.."sqlite://".len()) {
            Some(head) if head.eq_ignore_ascii_case("sqlite://") && head != "sqlite://" => {
                format!("sqlite://{}", &connection_url["sqlite://".len()..])
            }
            _ => connection_url,
        };
        let Some(rest) = connection_url.strip_prefix("sqlite://") else {
            return Ok(connection_url);
        };
        let relative = if rest.starts_with("./") || rest.starts_with("../") {
            Some(rest)
        } else {
            rest.strip_prefix('/')
                .filter(|r| r.starts_with("./") || r.starts_with("../"))
        };
        if let Some(relative) = relative {
            // the query/fragment stay as they were: they are part of the target
            let cut = relative.find(['?', '#']).unwrap_or(relative.len());
            let (path, suffix) = relative.split_at(cut);
            return Ok(format!(
                "sqlite:///{}{suffix}",
                Self::normalize_sqlite_path(path)?
            ));
        }
        if rest.starts_with('/') && !rest.starts_with("//") && rest != "/:memory:" {
            // sqlite:///abs/x.db -> sqlite:////abs/x.db
            return Ok(format!("sqlite:///{rest}"));
        }
        Ok(connection_url)
    }

    // Helper function to generate display name from connection URL
    fn generate_display_name_from_url(url: &str, _database_type: &DatabaseType) -> String {
        // Extract meaningful parts from the URL for display
        if url.starts_with("sqlite://") {
            // For SQLite, show just the file path without the scheme
            let path = url.strip_prefix("sqlite://").unwrap_or(url);
            // Handle absolute paths: sqlite:////Users/... becomes //Users/..., strip one slash
            if path.starts_with("//") {
                path[1..].to_string()
            } else {
                path.to_string()
            }
        } else if url.starts_with("session://") {
            // For session URLs, show the session name
            url.strip_prefix("session://").unwrap_or(url).to_string()
        } else if url.starts_with("vault://") {
            // For vault URLs, show the vault path
            url.to_string()
        } else {
            // For standard database URLs (including Docker-resolved ones), extract user@host:port/database
            if let Some(scheme_end) = url.find("://") {
                let after_scheme = &url[scheme_end + 3..];

                // Check for Docker suffix and extract main URL part
                let main_part = if let Some(docker_pos) = after_scheme.find(" # Docker: ") {
                    &after_scheme[..docker_pos]
                } else {
                    after_scheme
                };

                if let Some(at_pos) = main_part.find('@') {
                    let user = &main_part[..at_pos];
                    let after_user = &main_part[at_pos + 1..];

                    if let Some(slash_pos) = after_user.find('/') {
                        let host_port = &after_user[..slash_pos];
                        let database = &after_user[slash_pos + 1..];
                        // Remove query parameters
                        let database = database.split('?').next().unwrap_or(database);

                        // Include Docker container info if present
                        if let Some(docker_pos) = url.find(" # Docker: ") {
                            let container = &url[docker_pos + 11..]; // Skip " # Docker: "
                            format!("{user}@{host_port}/{database} (Docker: {container})")
                        } else {
                            format!("{user}@{host_port}/{database}")
                        }
                    } else {
                        // No database in URL, just user@host:port
                        if let Some(docker_pos) = url.find(" # Docker: ") {
                            let container = &url[docker_pos + 11..];
                            format!("{user}@{after_user} (Docker: {container})")
                        } else {
                            format!("{user}@{after_user}")
                        }
                    }
                } else {
                    // No user in URL, show host:port/database or just the main part
                    if let Some(docker_pos) = url.find(" # Docker: ") {
                        let container = &url[docker_pos + 11..];
                        format!("{main_part} (Docker: {container})")
                    } else {
                        main_part.to_string()
                    }
                }
            } else {
                // No scheme found, return as-is
                url.to_string()
            }
        }
    }

    // Recent connection history methods
    pub fn add_recent_connection(
        &mut self,
        connection_url: String,
        display_name: String,
        database_type: DatabaseType,
        success: bool,
    ) -> Result<(), Box<dyn Error>> {
        // Normalize SQLite URLs to use absolute paths
        let normalized_url = if database_type.is_file_based() {
            Self::normalize_sqlite_recent_url(connection_url)?
        } else {
            connection_url
        };

        let connection = RecentConnection {
            connection_url: normalized_url.clone(),
            display_name,
            timestamp: Utc::now(),
            database_type: database_type.clone(),
            success,
            options: HashMap::new(),
        }
        .scrubbed();
        let normalized_url = connection.connection_url.clone();

        // Remove existing entries with the same URL to avoid duplicates.
        // Different users on the same host have different URLs so they are preserved.
        self.recent_connections_storage
            .connections
            .retain(|c| c.connection_url != normalized_url);

        // Add to the beginning of the list (most recent first)
        self.recent_connections_storage
            .connections
            .insert(0, connection);

        // Keep only the configured number of recent connections
        if self.recent_connections_storage.connections.len() > self.max_recent_connections {
            self.recent_connections_storage
                .connections
                .truncate(self.max_recent_connections);
        }

        // Save recent connections to separate file
        self.save_recent_connections()?;
        Ok(())
    }

    // Convenience method that auto-generates display name from URL
    pub fn add_recent_connection_auto_display(
        &mut self,
        connection_url: String,
        database_type: DatabaseType,
        success: bool,
    ) -> Result<(), Box<dyn Error>> {
        // Normalize SQLite URLs to use absolute paths
        let normalized_url = if database_type.is_file_based() {
            Self::normalize_sqlite_recent_url(connection_url)?
        } else {
            connection_url
        };

        let display_name = Self::generate_display_name_from_url(&normalized_url, &database_type);
        self.add_recent_connection(normalized_url, display_name, database_type, success)
    }

    /// Add a recent connection with vault metadata (for vault connections)
    pub fn add_recent_connection_with_options(
        &mut self,
        connection_url: String,
        database_type: DatabaseType,
        success: bool,
        options: HashMap<String, String>,
    ) -> Result<(), Box<dyn Error>> {
        let display_name = Self::generate_display_name_from_url(&connection_url, &database_type);

        let connection = RecentConnection {
            connection_url: connection_url.clone(),
            display_name,
            timestamp: Utc::now(),
            database_type,
            success,
            options,
        }
        .scrubbed();
        let connection_url = connection.connection_url.clone();

        // Remove existing entries with the same URL to avoid duplicates
        self.recent_connections_storage
            .connections
            .retain(|c| c.connection_url != connection_url);

        // Add to the beginning of the list (most recent first)
        self.recent_connections_storage
            .connections
            .insert(0, connection);

        // Keep only the configured number of recent connections
        if self.recent_connections_storage.connections.len() > self.max_recent_connections {
            self.recent_connections_storage
                .connections
                .truncate(self.max_recent_connections);
        }

        self.save_recent_connections()?;
        Ok(())
    }

    pub fn get_recent_connections(&self) -> &Vec<RecentConnection> {
        &self.recent_connections_storage.connections
    }

    /// Record an opened connection in the recent connections list.
    ///
    /// Shared by the CLI and desktop app so both record the same canonical URL,
    /// display name, and options for Vault, Docker, SQLite, and standard
    /// connections.
    pub fn record_connection(
        &mut self,
        url: &str,
        database_type: DatabaseType,
        connection_info: Option<&ConnectionInfo>,
    ) -> Result<(), Box<dyn Error>> {
        if url.starts_with("vault://") {
            return match connection_info {
                Some(info) => self.add_recent_connection_with_options(
                    complete_vault_url(info, url),
                    DatabaseType::PostgreSQL,
                    true,
                    info.options.clone(),
                ),
                None => Ok(()),
            };
        }

        if let Some(target) = connection_info
            .and_then(dbcrust_core::docker_target::DockerTarget::from_connection_info)
        {
            let db_type = connection_info
                .map(|info| info.database_type.clone())
                .unwrap_or(database_type);
            return self.add_recent_connection(
                target.render(),
                docker_display_name(&target),
                db_type,
                true,
            );
        }

        if let Some(info) = connection_info {
            return self.add_recent_connection_auto_display(
                dbcrust_core::password_sanitizer::sanitize_connection_url(&info.to_url()),
                info.database_type.clone(),
                true,
            );
        }

        let resolved = resolved_sqlite_history_url(url);
        self.add_recent_connection_auto_display(
            dbcrust_core::password_sanitizer::sanitize_connection_url(&resolved),
            database_type,
            true,
        )
    }

    /// Remove the recent connection stored under exactly `connection_url`
    /// and persist the list. `Ok(false)` when there is no such entry.
    pub fn remove_recent_connection(
        &mut self,
        connection_url: &str,
    ) -> Result<bool, Box<dyn Error>> {
        let before = self.recent_connections_storage.connections.len();
        self.recent_connections_storage
            .connections
            .retain(|recent| recent.connection_url != connection_url);
        if self.recent_connections_storage.connections.len() == before {
            return Ok(false);
        }
        self.save_recent_connections()?;
        Ok(true)
    }

    pub fn clear_recent_connections(&mut self) -> Result<(), Box<dyn Error>> {
        self.recent_connections_storage.connections.clear();
        self.save_recent_connections()?;
        Ok(())
    }

    // Vault credential caching methods

    /// Generate cache key for vault credentials
    pub fn vault_cache_key(mount_path: &str, database_name: &str, role_name: &str) -> String {
        format!("{mount_path}/{database_name}/{role_name}")
    }

    /// The renewal threshold as a fraction of the lease, with a hand-written
    /// value that is not a finite fraction in `0..=1` replaced by the default.
    fn effective_vault_renewal_threshold(&self) -> f64 {
        let threshold = self.vault_cache_renewal_threshold;
        if threshold.is_finite() && (0.0..=1.0).contains(&threshold) {
            threshold
        } else {
            default_vault_renewal_threshold()
        }
    }

    /// Whole seconds a lease still has at `now`, or `None` when it is expired
    /// (checked before any conversion, so an old expiry cannot underflow) or
    /// its record is inconsistent: no lease id or TTL, an expiry before the
    /// issue time, or an expiry later than the lease it came from.
    fn vault_remaining_at(credentials: &CachedVaultCredentials, now: DateTime<Utc>) -> Option<u64> {
        if now >= credentials.expire_time
            || credentials.expire_time < credentials.issue_time
            || credentials.lease_id.trim().is_empty()
            || credentials.lease_duration == 0
        {
            return None;
        }
        let lease = i64::try_from(credentials.lease_duration).ok()?;
        if (credentials.expire_time - credentials.issue_time).num_seconds() > lease {
            return None;
        }
        u64::try_from((credentials.expire_time - now).num_seconds()).ok()
    }

    /// Whether an unexpired renewable lease is due for a fresh one: less than
    /// `lease_duration * threshold` left (strictly below; equal is usable).
    /// Only enabled caches and valid, unexpired, renewable leases are ever due.
    pub fn vault_lease_due_for_renewal_at(
        &self,
        credentials: &CachedVaultCredentials,
        now: DateTime<Utc>,
    ) -> bool {
        if !self.vault_credential_cache_enabled
            || !credentials.renewable
            || Self::vault_remaining_at(credentials, now).is_none()
        {
            return false;
        }
        let remaining = (credentials.expire_time - now).num_milliseconds() as f64 / 1000.0;
        remaining < credentials.lease_duration as f64 * self.effective_vault_renewal_threshold()
    }

    /// The decision shown by `\vc` and applied by ordinary lookups.
    pub fn vault_cache_status_at(
        &self,
        credentials: &CachedVaultCredentials,
        now: DateTime<Utc>,
    ) -> VaultCacheStatus {
        match Self::vault_remaining_at(credentials, now) {
            None => VaultCacheStatus::Expired,
            Some(remaining)
                if remaining < self.vault_cache_min_ttl_seconds
                    || self.vault_lease_due_for_renewal_at(credentials, now) =>
            {
                VaultCacheStatus::ExpiringSoon
            }
            Some(_) => VaultCacheStatus::Valid,
        }
    }

    /// Cached credentials an ordinary lookup may reuse at `now`: the cache is
    /// enabled, the lease valid and unexpired with at least the minimum TTL
    /// left, and not due for renewal. Never extends an expiry.
    pub fn get_cached_vault_credentials_at(
        &self,
        mount_path: &str,
        database_name: &str,
        role_name: &str,
        now: DateTime<Utc>,
    ) -> Option<&CachedVaultCredentials> {
        if !self.vault_credential_cache_enabled {
            return None;
        }
        let key = Self::vault_cache_key(mount_path, database_name, role_name);
        let credentials = self.vault_credential_storage.cached_credentials.get(&key)?;
        (self.vault_cache_status_at(credentials, now) == VaultCacheStatus::Valid)
            .then_some(credentials)
    }

    /// [`Self::get_cached_vault_credentials_at`] now.
    pub fn get_cached_vault_credentials(
        &self,
        mount_path: &str,
        database_name: &str,
        role_name: &str,
    ) -> Option<&CachedVaultCredentials> {
        self.get_cached_vault_credentials_at(mount_path, database_name, role_name, Utc::now())
    }

    /// Cache Vault credentials using the ambient token sources.
    pub fn cache_vault_credentials(
        &mut self,
        mount_path: &str,
        database_name: &str,
        role_name: &str,
        credentials: CachedVaultCredentials,
    ) -> Result<(), Box<dyn Error>> {
        self.cache_vault_credentials_with_optional_token(
            mount_path,
            database_name,
            role_name,
            credentials,
            None,
        )
    }

    /// Cache Vault credentials using token material returned by a credential process.
    pub fn cache_vault_credentials_with_token(
        &mut self,
        mount_path: &str,
        database_name: &str,
        role_name: &str,
        credentials: CachedVaultCredentials,
        vault_token: &str,
    ) -> Result<(), Box<dyn Error>> {
        self.cache_vault_credentials_with_optional_token(
            mount_path,
            database_name,
            role_name,
            credentials,
            Some(vault_token),
        )
    }

    fn cache_vault_credentials_with_optional_token(
        &mut self,
        mount_path: &str,
        database_name: &str,
        role_name: &str,
        credentials: CachedVaultCredentials,
        vault_token: Option<&str>,
    ) -> Result<(), Box<dyn Error>> {
        if !self.vault_credential_cache_enabled {
            return Ok(());
        }

        let key = Self::vault_cache_key(mount_path, database_name, role_name);
        self.remove_expired_vault_credentials();
        self.vault_credential_storage
            .cached_credentials
            .insert(key, credentials);

        const MAX_CACHE_SIZE: usize = 50;
        if self.vault_credential_storage.cached_credentials.len() > MAX_CACHE_SIZE
            && let Some(oldest_key) = self
                .vault_credential_storage
                .cached_credentials
                .iter()
                .min_by_key(|(_, creds)| creds.issue_time)
                .map(|(key, _)| key.clone())
        {
            self.vault_credential_storage
                .cached_credentials
                .remove(&oldest_key);
        }

        self.save_vault_credentials_with_optional_token(vault_token)
    }

    /// Whether the cached lease for this role is due for a fresh one.
    pub fn vault_credentials_need_renewal(
        &self,
        mount_path: &str,
        database_name: &str,
        role_name: &str,
    ) -> bool {
        self.vault_credentials_need_renewal_at(mount_path, database_name, role_name, Utc::now())
    }

    /// [`Self::vault_credentials_need_renewal`] at a given instant.
    pub fn vault_credentials_need_renewal_at(
        &self,
        mount_path: &str,
        database_name: &str,
        role_name: &str,
        now: DateTime<Utc>,
    ) -> bool {
        let key = Self::vault_cache_key(mount_path, database_name, role_name);
        self.vault_credential_storage
            .cached_credentials
            .get(&key)
            .is_some_and(|credentials| self.vault_lease_due_for_renewal_at(credentials, now))
    }

    fn remove_expired_vault_credentials(&mut self) -> usize {
        let now = chrono::Utc::now();
        let initial_count = self.vault_credential_storage.cached_credentials.len();
        self.vault_credential_storage
            .cached_credentials
            .retain(|_, creds| now < creds.expire_time);
        initial_count - self.vault_credential_storage.cached_credentials.len()
    }

    /// Clean up expired Vault credentials.
    pub fn cleanup_expired_vault_credentials(&mut self) -> usize {
        let removed_count = self.remove_expired_vault_credentials();
        if removed_count > 0
            && let Err(e) = self.save_vault_credentials()
        {
            eprintln!("Error saving vault credentials after cleanup: {e}");
        }
        removed_count
    }

    /// Clear all cached vault credentials
    pub fn clear_vault_credentials(&mut self) -> Result<(), Box<dyn Error>> {
        // Removing a cache does not require the token that encrypted it.
        let path = Self::get_vault_credentials_path()?;
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.vault_credential_storage.cached_credentials.clear();
        self.vault_credential_storage.lock = None;
        Ok(())
    }

    /// Load named queries from separate file
    fn load_named_queries() -> NamedQueriesStorage {
        match Self::get_named_queries_path() {
            Ok(path) => NamedQueriesStorage::load_from(&path),
            Err(e) => {
                eprintln!("Error getting named queries path: {e}");
                NamedQueriesStorage::unreadable(e.to_string())
            }
        }
    }

    /// Look at the encrypted Vault credential cache with the ambient Vault
    /// token, for display. Unlike the loader used at startup it never
    /// changes the file: a cache it cannot decrypt (no token, or a token
    /// other than the one it was saved with) is reported as locked and kept.
    pub fn inspect_vault_credential_cache() -> VaultCredentialStorage {
        match Self::get_vault_credentials_path() {
            Ok(path) => Self::inspect_vault_credential_cache_at(&path, None),
            Err(_) => VaultCredentialStorage::default(),
        }
    }

    /// `vault_token: None` uses the ambient token sources.
    fn inspect_vault_credential_cache_at(
        path: &Path,
        vault_token: Option<&str>,
    ) -> VaultCredentialStorage {
        Self::load_vault_credentials_from(path, vault_token)
    }

    /// Replace the cached lease stored under exactly `key` and nothing else:
    /// the change is staged on a copy, `save` persists it, and only when that
    /// succeeded is it published in memory. No cleanup, no eviction: even
    /// expired unrelated entries stay. A locked cache is never written.
    pub fn replace_cached_vault_credentials_with(
        &mut self,
        key: &str,
        credentials: CachedVaultCredentials,
        save: impl FnOnce(&VaultCredentialStorage) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        if let Some(lock) = self.vault_credential_storage.lock {
            return Err(format!(
                "the Vault credential cache is locked ({}) and was left untouched \
                 (use \\vcc to clear it)",
                lock.reason()
            )
            .into());
        }
        let mut staged = self.vault_credential_storage.clone();
        staged
            .cached_credentials
            .insert(key.to_string(), credentials);
        save(&staged)?;
        self.vault_credential_storage = staged;
        Ok(())
    }

    /// Put an entry straight into the in-memory cache (no file I/O).
    #[cfg(test)]
    pub(crate) fn insert_vault_credentials_for_test(
        &mut self,
        credentials: CachedVaultCredentials,
    ) {
        let key = Self::vault_cache_key(
            &credentials.mount_path,
            &credentials.database_name,
            &credentials.role_name,
        );
        self.vault_credential_storage
            .cached_credentials
            .insert(key, credentials);
    }

    /// The cache entry stored under `key`, if any.
    pub fn cached_vault_credentials_entry(&self, key: &str) -> Option<&CachedVaultCredentials> {
        self.vault_credential_storage.cached_credentials.get(key)
    }

    /// Whether the cache file could not be read (see
    /// [`VaultCredentialStorage::is_locked`]).
    pub fn vault_cache_is_locked(&self) -> bool {
        self.vault_credential_storage.is_locked()
    }

    /// Why the cache could not be read, if it could not.
    pub fn vault_cache_lock(&self) -> Option<VaultCacheLock> {
        self.vault_credential_storage.lock_reason()
    }

    /// The Vault token rotated: the file in place does not decrypt with the
    /// token Vault has just accepted, so nothing in it can be used again.
    /// Call this only **after** a request made with that token succeeded.
    /// Starts an empty cache in memory (the file is replaced, atomically, by
    /// the next write) and returns `true`; for every other lock reason (no
    /// token, newer format, unreadable, malformed content) it does nothing.
    pub fn start_fresh_vault_cache_after_token_change(&mut self) -> bool {
        if self.vault_credential_storage.lock != Some(VaultCacheLock::WrongToken) {
            return false;
        }
        self.vault_credential_storage = VaultCredentialStorage::default();
        true
    }

    /// Get all cached vault credentials (for display/debugging)
    pub fn list_cached_vault_credentials(&self) -> Vec<(String, &CachedVaultCredentials)> {
        self.vault_credential_storage
            .cached_credentials
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect()
    }

    /// Force refresh Vault credential storage from file using ambient auth.
    pub fn reload_vault_credentials(&mut self) {
        self.vault_credential_storage = Self::load_vault_credentials();
    }

    /// Reload the encrypted Vault cache with an explicit token, but adopt it
    /// only if it could be read: a locked or unreadable cache leaves the
    /// in-memory cache as it was and says why.
    pub fn try_reload_vault_credentials_with_token(
        &mut self,
        vault_token: &str,
    ) -> Result<(), VaultCacheLock> {
        let loaded = Self::load_vault_credentials_with_optional_token(Some(vault_token));
        if let Some(lock) = loaded.lock_reason() {
            return Err(lock);
        }
        self.vault_credential_storage = loaded;
        Ok(())
    }

    /// Unlock and reload the encrypted Vault cache with an explicit token.
    pub fn reload_vault_credentials_with_token(&mut self, vault_token: &str) {
        self.vault_credential_storage =
            Self::load_vault_credentials_with_optional_token(Some(vault_token));
    }

    /// Reload named queries from file (for development/testing)
    pub fn reload_named_queries(&mut self) {
        self.named_queries_storage = Self::load_named_queries();
    }
}

// The config-directory resolution, test-mode detection and atomic writer live
// in `secrets::paths` (they must be shared with the secret store, which has no
// dependency on this module); these re-exports keep the historical paths.
pub use dbcrust_secrets::paths::{is_test_mode, set_config_dir_override, write_file_atomically};

/// Rebuild a `vault://role@mount/database` URL from resolved Vault metadata in
/// `info`, falling back to `fallback` when the metadata is absent.
pub fn complete_vault_url(info: &ConnectionInfo, fallback: &str) -> String {
    match (
        info.options.get("vault_mount"),
        info.options.get("vault_database"),
        info.options.get("vault_role"),
    ) {
        (Some(mount), Some(database), Some(role)) if role.is_empty() => {
            format!("vault://{mount}/{database}")
        }
        (Some(mount), Some(database), Some(role)) => format!("vault://{role}@{mount}/{database}"),
        _ => fallback.to_string(),
    }
}

/// `user@container/database (Docker: container)`: the display name a Docker
/// recent connection is listed under.
pub fn docker_display_name(target: &dbcrust_core::docker_target::DockerTarget) -> String {
    let mut name = String::new();
    if let Some(user) = target.user.as_deref().filter(|u| !u.is_empty()) {
        name.push_str(user);
        name.push('@');
    }
    name.push_str(&target.container);
    if let Some(database) = target.database.as_deref().filter(|d| !d.is_empty()) {
        name.push('/');
        name.push_str(database);
    }
    format!("{name} (Docker: {})", target.container)
}

/// `sqlite:///shop.db` may have opened `./shop.db`: the recent connection must
/// name the file that was opened, not the typed text.
pub fn resolved_sqlite_history_url(url: &str) -> String {
    if dbcrust_core::database::sqlite_three_slash_paths(url).is_none() {
        return url.to_string();
    }
    ConnectionInfo::parse_url(url)
        .map(|info| info.to_url())
        .unwrap_or_else(|_| url.to_string())
}

fn get_config_path() -> Option<PathBuf> {
    Config::get_config_file_path().ok()
}

fn ensure_config_dir(config_path: &Path) -> io::Result<()> {
    if let Some(parent) = config_path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod no_stdout_tests {
    /// Loading and recovering the configuration may only write to standard
    /// error: stdout is the caller's data (`-o json`, a library user's own
    /// output), and `Config::load` runs inside every connection.
    #[test]
    fn config_never_writes_to_stdout() {
        let source = include_str!("config.rs");
        let production = source
            .split("#[cfg(test)]\nmod no_stdout_tests")
            .next()
            .unwrap();
        let offenders: Vec<&str> = production
            .lines()
            .filter(|line| {
                let line = line.trim_start();
                !line.starts_with("//")
                    && (line.contains("println!(") || line.contains("print!("))
                    && !line.contains("eprintln!(")
                    && !line.contains("eprint!(")
            })
            .collect();
        assert!(offenders.is_empty(), "stdout writes: {offenders:#?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbcrust_core::database::ConnectionInfo;
    use rstest::rstest;
    use std::env;

    use std::ffi::OsString;
    use std::fs;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_documented_config_with_backslashes_and_quotes_reads_back() {
        let mut config = Config::default_settings();
        config.logging.file_path = r"C:\Users\me\.config\dbcrust\logs\dbcrust.log".to_string();
        config.pager_command = r#""C:\Program Files\less.exe" -R 'x'"#.to_string();
        config.multiline_prompt_indicator = "\\".to_string();
        let read: Config = toml::from_str(&config.render_documented_config()).unwrap();
        assert_eq!(read.logging.file_path, config.logging.file_path);
        assert_eq!(read.pager_command, config.pager_command);
        assert_eq!(
            read.multiline_prompt_indicator,
            config.multiline_prompt_indicator
        );
    }

    #[test]
    fn test_config_legacy_queries_migrate_without_overwriting_global_queries() {
        let mut config = Config::default_settings();
        config
            .named_queries
            .insert("legacy-migrate-new".into(), "SELECT 1".into());
        config
            .named_queries
            .insert("legacy-migrate-duplicate".into(), "SELECT old".into());
        let global = NamedQuery {
            query: "SELECT newer".into(),
            scope: NamedQueryScope::Global,
            created_at: Utc::now(),
            description: Some("Keep this".into()),
        };
        config
            .named_queries_storage
            .insert("legacy-migrate-duplicate", global.clone());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("named_queries.toml");
        config.migrate_legacy_named_queries_to(&path).unwrap();
        assert!(config.named_queries.is_empty());
        assert_eq!(
            config
                .named_queries_storage
                .get("legacy-migrate-new", &NamedQueryScope::Global)
                .unwrap()
                .query,
            "SELECT 1"
        );
        let preserved = config
            .named_queries_storage
            .get("legacy-migrate-duplicate", &NamedQueryScope::Global)
            .unwrap();
        assert_eq!(preserved.query, global.query);
        assert_eq!(preserved.description, global.description);
        assert_eq!(preserved.created_at, global.created_at);
        let reloaded: NamedQueriesStorage =
            toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert!(
            reloaded
                .get("legacy-migrate-new", &NamedQueryScope::Global)
                .is_some()
        );
    }

    #[test]
    fn test_config_failed_migration_keeps_legacy_queries() {
        let mut config = Config::default_settings();
        config
            .named_queries
            .insert("keep-me".into(), "SELECT 1".into());
        let directory = tempfile::tempdir().unwrap();
        // An occupied directory cannot be atomically replaced by a file.
        assert!(
            config
                .migrate_legacy_named_queries_to(directory.path())
                .is_err()
        );
        assert_eq!(
            config.named_queries.get("keep-me").map(String::as_str),
            Some("SELECT 1")
        );
        assert!(config.named_queries_storage.queries.is_empty());
    }

    #[test]
    fn test_config_documented_save_keeps_unmigrated_legacy_queries() {
        let mut config = Config::default_settings();
        assert!(
            !config
                .render_documented_config()
                .contains("[named_queries]")
        );
        config
            .named_queries
            .insert("legacy \"quoted\"".into(), "SELECT 1\nFROM t".into());
        let rendered = config.render_documented_config();
        let reparsed: Config = toml::from_str(&rendered).expect("valid TOML");
        assert_eq!(reparsed.named_queries, config.named_queries);
        // Root-level keys still parse as root keys
        assert_eq!(reparsed.default_limit, config.default_limit);
    }

    #[test]
    fn test_config_replacing_a_named_query_is_atomic_in_memory() {
        let mut storage = NamedQueriesStorage::default();
        let entry = |sql: &str, scope: NamedQueryScope| NamedQuery {
            query: sql.into(),
            scope,
            created_at: Utc::now(),
            description: None,
        };
        let first = storage
            .replace(None, " a::b ", entry("SELECT 1", NamedQueryScope::Global))
            .unwrap();
        assert_eq!(first, "global::a::b");
        assert_eq!(
            NamedQueriesStorage::name_in_key(&first, &NamedQueryScope::Global),
            "a::b"
        );
        let created = storage.queries[&first].created_at;
        storage
            .replace(None, "other", entry("SELECT 2", NamedQueryScope::Global))
            .unwrap();
        // Collision: nothing changes
        let error = storage
            .replace(
                Some(&first),
                "other",
                entry("SELECT 3", NamedQueryScope::Global),
            )
            .unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(storage.queries[&first].query, "SELECT 1");
        // Rename + re-scope keeps the creation date
        let scope = NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL);
        let moved = storage
            .replace(Some(&first), "a::b", entry("SELECT 4", scope.clone()))
            .unwrap();
        assert!(!storage.queries.contains_key(&first));
        assert_eq!(storage.queries[&moved].created_at, created);
        assert_eq!(storage.queries[&moved].scope, scope);
        // A missing source is an error, not an insert
        assert!(
            storage
                .replace(
                    Some(&first),
                    "x",
                    entry("SELECT 5", NamedQueryScope::Global)
                )
                .is_err()
        );
        assert_eq!(storage.queries.len(), 2);
    }

    #[test]
    fn test_config_dir_override_pins_every_user_file_for_the_process() {
        // The directory the other tests in this process already use (an
        // explicit DBCRUST_CONFIG_DIR, else the one the test heuristic picks),
        // so they are unaffected
        let dir = std::env::var_os(dbcrust_secrets::paths::CONFIG_DIR_ENV)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("dbcrust_test_{}", std::process::id()))
            });
        assert!(set_config_dir_override(dir.clone()));
        assert!(
            !set_config_dir_override(dir.join("elsewhere")),
            "the first call wins"
        );
        let paths = std::thread::spawn(|| {
            [
                Config::get_config_directory().unwrap(),
                Config::get_config_file_path().unwrap(),
                Config::get_recent_connections_path().unwrap(),
                Config::get_saved_sessions_path().unwrap(),
                Config::get_named_queries_path().unwrap(),
                Config::get_vault_credentials_path().unwrap(),
                Config::get_config_dir().unwrap(),
            ]
        })
        .join()
        .unwrap();
        for path in paths {
            assert!(path.starts_with(&dir), "{}", path.display());
        }
    }

    #[test]
    fn test_config_unreadable_named_queries_file_is_never_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("named_queries.toml");
        let broken = "[queries.\"global::kept\"\nquery = ";
        fs::write(&path, broken).unwrap();
        let storage = NamedQueriesStorage::load_from(&path);
        assert!(storage.is_unreadable());
        assert!(storage.queries.is_empty());

        // Migration keeps the legacy queries in memory and the file intact
        let mut config = Config::default_settings();
        config.named_queries_storage = storage.clone();
        config
            .named_queries
            .insert("legacy".into(), "SELECT 1".into());
        assert!(config.migrate_legacy_named_queries_to(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
        assert!(config.named_queries.contains_key("legacy"));
        // ...and so does any other save
        let mut edited = storage;
        edited
            .replace(
                None,
                "new",
                NamedQuery {
                    query: "SELECT 2".into(),
                    scope: NamedQueryScope::Global,
                    created_at: Utc::now(),
                    description: None,
                },
            )
            .unwrap();
        assert!(edited.save_to(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);

        // A missing file is simply empty, and can be written
        let missing = directory.path().join("missing.toml");
        let fresh = NamedQueriesStorage::load_from(&missing);
        assert!(!fresh.is_unreadable());
        fresh.save_to(&missing).unwrap();
    }

    #[test]
    fn test_config_inspecting_the_vault_cache_never_deletes_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vault_credentials.enc");
        // A valid cache, saved with token A (e.g. from a credential process)
        let mut cache = VaultCredentialStorage::default();
        cache.cached_credentials.insert(
            "database/orders/reader".into(),
            CachedVaultCredentials {
                username: "v-reader".into(),
                password: "secret".into(),
                lease_id: "lease".into(),
                lease_duration: 3600,
                issue_time: Utc::now(),
                expire_time: Utc::now() + chrono::Duration::hours(1),
                renewable: true,
                mount_path: "database".into(),
                database_name: "orders".into(),
                role_name: "reader".into(),
            },
        );
        let plaintext = toml::to_string_pretty(&cache).unwrap();
        let encrypted = dbcrust_secrets::legacy::vault_encryption::encrypt_data_with_token(
            plaintext.as_bytes(),
            "token-A",
        )
        .unwrap();
        fs::write(&path, &encrypted).unwrap();

        // Settings looks at it while token B is the one available
        let seen = Config::inspect_vault_credential_cache_at(&path, Some("token-B"));
        assert!(seen.is_locked());
        assert!(seen.cached_credentials.is_empty());
        assert_eq!(
            fs::read(&path).unwrap(),
            encrypted,
            "the cache is kept as is"
        );
        // ...and it is still readable with its own token
        let readable = Config::inspect_vault_credential_cache_at(&path, Some("token-A"));
        assert!(!readable.is_locked());
        assert_eq!(readable.cached_credentials.len(), 1);

        // No cache at all is not locked
        let missing = Config::inspect_vault_credential_cache_at(
            &directory.path().join("none"),
            Some("token-B"),
        );
        assert!(!missing.is_locked());
    }

    #[test]
    fn test_config_legacy_helpers_preserve_documented_settings() {
        let mut config = Config::default_settings();
        // The legacy helpers must touch named_queries.toml only.
        config.add_named_query("legacy-helper", "SELECT 1").unwrap();
        assert_eq!(
            config.get_named_query("legacy-helper").map(String::as_str),
            Some("SELECT 1")
        );
        assert!(config.named_queries.is_empty());
        assert!(config.delete_named_query("legacy-helper").unwrap());
        assert!(config.get_named_query("legacy-helper").is_none());
    }

    // Test helper function to get a clean config for tests
    fn get_test_config() -> Config {
        // Start with a default config, don't load from disk
        let mut config = Config::default();

        // Add some test data that we can verify is preserved
        config.ssh_tunnel_patterns.insert(
            "^test-pattern$".to_string(),
            "user@testhost:2222".to_string(),
        );

        config
    }

    fn env_lock() -> &'static Mutex<()> {
        static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        ENV_LOCK.get_or_init(|| Mutex::new(()))
    }

    struct ScopedEnvVar {
        key: &'static str,
        original: Option<OsString>,
    }

    impl ScopedEnvVar {
        fn set_path(key: &'static str, value: &Path) -> Self {
            let original = env::var_os(key);
            unsafe {
                env::set_var(key, value);
            }

            Self { key, original }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            unsafe {
                match &self.original {
                    Some(value) => env::set_var(self.key, value),
                    None => env::remove_var(self.key),
                }
            }
        }
    }

    #[rstest]
    fn test_save_and_get_session() {
        let mut config = get_test_config();

        // Set up test session data
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("testhost".to_string()),
            port: Some(5433),
            username: Some("testuser".to_string()),
            database: Some("testdb".to_string()),
            ..Default::default()
        };

        // Save session
        config
            .save_session_from_connection_info("test_session", &connection_info)
            .unwrap();

        // Verify session was saved
        let sessions = config.list_sessions();
        assert_eq!(sessions.len(), 1);

        // Verify session can be retrieved
        let session = config.get_session("test_session").unwrap();
        assert_eq!(session.host, "testhost");
        assert_eq!(session.port, 5433);
        assert_eq!(session.user, "testuser");
        assert_eq!(session.dbname, "testdb");
        assert_eq!(session.database_type, DatabaseType::PostgreSQL);
        assert_eq!(session.file_path, None);
        assert_eq!(session.options.len(), 0);
    }

    /// One binding per target, however it is reopened: the password saved for
    /// a URL is found by the session saved from it and by its recent entry.
    #[rstest]
    #[case("postgres://alice@db.example/shop")]
    #[case("postgres://alice@db.example:6000/shop?sslmode=require")]
    #[case("postgres://al%40ice@db.example/shop")]
    #[case("mysql://root@db.example/shop")]
    #[case("rediss://app@cache.example/2")]
    #[case("redis+unix:///run/redis.sock?db=2&user=app")]
    #[case("mssql://sa@sql.example/master?trustServerCertificate=true")]
    #[case("libsql://db.example")]
    #[case("influxdb2://h.example/bucket?org=acme")]
    #[case("s3://AKIAEXAMPLE@bucket/prefix?region=eu-west-1")]
    fn a_saved_password_is_found_again_by_session_and_recent(#[case] url: &str) {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store.clone(), || {
            let info = ConnectionInfo::parse_url(url).unwrap();
            let binding = binding_for_connection_info(&info).expect("binding");
            store
                .put_connection_secret(&binding, "s3cret-pw", Default::default())
                .unwrap();

            let mut config = get_test_config();
            config
                .save_session_from_connection_info("again", &info)
                .unwrap();
            let session = config.get_session("again").unwrap();
            assert_eq!(session.secret_binding().as_ref(), Some(&binding));
            let reopened = session.reconstruct_connection_url().unwrap();
            let reopened = ConnectionInfo::parse_url(&reopened).unwrap();
            assert_eq!(reopened.password.as_deref(), Some("s3cret-pw"));

            let recent = RecentConnection {
                connection_url: url.to_string(),
                display_name: "x".into(),
                timestamp: Utc::now(),
                database_type: info.database_type.clone(),
                success: true,
                options: HashMap::new(),
            }
            .scrubbed();
            assert_eq!(recent.secret_binding().as_ref(), Some(&binding));
            let reopened = recent.reconstruct_connection_url().unwrap();
            let reopened = ConnectionInfo::parse_url(&reopened).unwrap();
            assert_eq!(reopened.password.as_deref(), Some("s3cret-pw"));
        });
    }

    /// A password goes to the socket it was saved for, and nowhere else.
    #[test]
    fn redis_sockets_and_tcp_are_separate_secret_targets() {
        let binding = |url: &str| {
            binding_for_connection_info(&ConnectionInfo::parse_url(url).unwrap()).unwrap()
        };
        let a = binding("redis+unix:///run/redis-a.sock?db=2&user=app");
        for other in [
            "redis+unix:///run/redis-b.sock?db=2&user=app",
            "redis+unix:///run/Redis-a.sock?db=2&user=app",
            "redis://app@localhost:6379/2",
        ] {
            assert!(!a.matches(&binding(other)), "{other}");
            assert_ne!(a.record_id(), binding(other).record_id(), "{other}");
        }
    }

    #[rstest]
    fn redis_sessions_keep_tls_database_and_the_stored_password() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            // rediss:// carries its TLS in the scheme: the session must too
            let connection_info =
                ConnectionInfo::parse_url("rediss://app@cache.example/2").unwrap();
            assert!(connection_info.use_tls);
            config
                .save_session_from_connection_info("cache", &connection_info)
                .unwrap();

            let session = config.get_session("cache").unwrap();
            assert_eq!(session.host, "cache.example");
            assert_eq!(session.port, 6379, "the default port, not PostgreSQL's");
            assert_eq!(session.user, "app");
            assert_eq!(session.dbname, "2");
            assert_eq!(session.database_type, DatabaseType::Redis);
            let tls_mode = tls_mode_from_options(&session.options);
            assert_eq!(tls_mode.as_deref(), Some("true"));

            // The password (saved once, e.g. by the connect prompt) lives in the
            // store under the target binding and comes back with the session
            save_connection_password(
                &DatabaseType::Redis,
                "cache.example",
                6379,
                "2",
                "app",
                tls_mode.as_deref(),
                "redis-secret",
            )
            .unwrap();
            let url = session.reconstruct_connection_url().unwrap();
            assert!(
                url.starts_with("redis://app:redis-secret@cache.example:6379/2"),
                "{url}"
            );
            let reparsed = ConnectionInfo::parse_url(&url).unwrap();
            assert!(reparsed.use_tls, "{url}");
            assert_eq!(reparsed.password.as_deref(), Some("redis-secret"));
            assert_eq!(reparsed.database.as_deref(), Some("2"));

            // the session file itself never holds the password
            assert!(!format!("{session:?}").contains("redis-secret"));
            assert!(!session.options.values().any(|v| v == "redis-secret"));
        });
    }

    #[rstest]
    fn redis_password_is_not_given_to_another_target_or_tls_mode() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            save_connection_password(
                &DatabaseType::Redis,
                "cache.example",
                6379,
                "0",
                "app",
                Some("true"),
                "plain-secret",
            )
            .unwrap();
            // other database, other host, other user, other TLS mode: no password
            for (host, db, user, tls) in [
                ("cache.example", "1", "app", Some("true")),
                ("evil.example", "0", "app", Some("true")),
                ("cache.example", "0", "other", Some("true")),
                ("cache.example", "0", "app", Some("false")),
            ] {
                assert_eq!(
                    lookup_connection_password(&DatabaseType::Redis, host, 6379, db, user, tls),
                    None,
                    "{host}/{db}/{user}/{tls:?}"
                );
            }
            assert_eq!(
                lookup_connection_password(
                    &DatabaseType::Redis,
                    "cache.example",
                    6379,
                    "0",
                    "app",
                    Some("true")
                )
                .as_deref(),
                Some("plain-secret")
            );
        });
    }

    #[rstest]
    fn sql_server_sessions_keep_the_security_posture_and_the_stored_password() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            let connection_info = ConnectionInfo::parse_url(
                "mssql://app@srv%5CSQLEXPRESS/Sales?trustServerCertificate=true",
            )
            .unwrap();
            config
                .save_session_from_connection_info("erp", &connection_info)
                .unwrap();

            let session = config.get_session("erp").unwrap();
            assert_eq!(session.host, "srv");
            assert_eq!(session.port, 1433, "the default port, not PostgreSQL's");
            assert_eq!(session.user, "app");
            assert_eq!(session.dbname, "Sales");
            assert_eq!(session.database_type, DatabaseType::SqlServer);
            // encryption, the instance and the certificate opt-out all survive
            assert_eq!(
                session.options.get("instance").map(String::as_str),
                Some("SQLEXPRESS")
            );
            assert_eq!(
                session.options.get("encrypt").map(String::as_str),
                Some("true")
            );
            let tls_mode = tls_mode_from_options(&session.options);
            assert_eq!(tls_mode.as_deref(), Some("true+trust-cert@sqlexpress"));

            // The password lives in the store under the target binding and
            // comes back with the session, on the instance's own URL (no port)
            save_connection_password(
                &DatabaseType::SqlServer,
                "srv",
                1433,
                "Sales",
                "app",
                tls_mode.as_deref(),
                "mssql-secret",
            )
            .unwrap();
            let url = session.reconstruct_connection_url().unwrap();
            assert!(
                url.starts_with("mssql://app:mssql-secret@srv/Sales?"),
                "{url}"
            );
            let reparsed = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(reparsed.password.as_deref(), Some("mssql-secret"));
            assert_eq!(reparsed.host.as_deref(), Some("srv"));
            assert_eq!(reparsed.port, None);
            assert_eq!(
                reparsed.options.get("instance").map(String::as_str),
                Some("SQLEXPRESS")
            );
            assert!(dbcrust_core::database::sqlserver_trusts_any_certificate(
                &reparsed.options
            ));
            assert!(reparsed.use_tls);

            // the session file itself never holds the password
            assert!(!format!("{session:?}").contains("mssql-secret"));
            assert!(!session.options.values().any(|v| v == "mssql-secret"));
        });
    }

    #[rstest]
    fn sql_server_password_is_not_given_to_another_instance_or_a_weaker_connection() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mode = |url: &str| {
                tls_mode_from_options(&ConnectionInfo::parse_url(url).unwrap().options).unwrap()
            };
            let verified = mode("mssql://app@db.example/Sales");
            let lookup = |host: &str, db: &str, user: &str, mode: &str| {
                lookup_connection_password(
                    &DatabaseType::SqlServer,
                    host,
                    1433,
                    db,
                    user,
                    Some(mode),
                )
            };
            save_connection_password(
                &DatabaseType::SqlServer,
                "db.example",
                1433,
                "Sales",
                "app",
                Some(&verified),
                "plain-secret",
            )
            .unwrap();
            assert_eq!(
                lookup("db.example", "Sales", "app", &verified).as_deref(),
                Some("plain-secret")
            );
            // other database, host, login: no password
            assert_eq!(lookup("db.example", "Other", "app", &verified), None);
            assert_eq!(lookup("evil.example", "Sales", "app", &verified), None);
            assert_eq!(lookup("db.example", "Sales", "sa", &verified), None);
            // a connection that stopped verifying the certificate, stopped
            // encrypting, or reaches another instance of the host
            for url in [
                "mssql://app@db.example/Sales?trustServerCertificate=true",
                "mssql://app@db.example/Sales?encrypt=false",
                "mssql://app@db.example/Sales?encrypt=strict",
                "mssql://app@db.example%5CDEV/Sales",
            ] {
                assert_eq!(
                    lookup("db.example", "Sales", "app", &mode(url)),
                    None,
                    "{url}"
                );
            }
        });
    }

    #[rstest]
    fn sql_server_sessions_without_an_instance_keep_their_port_and_plaintext_choice() {
        let mut config = get_test_config();
        let connection_info =
            ConnectionInfo::parse_url("mssql://sa@db.example:14330/master?encrypt=false").unwrap();
        config
            .save_session_from_connection_info("plain", &connection_info)
            .unwrap();
        let session = config.get_session("plain").unwrap();
        assert_eq!(session.port, 14330);
        let url = session.reconstruct_connection_url().unwrap();
        assert!(
            url.starts_with("mssql://sa@db.example:14330/master"),
            "{url}"
        );
        let again = ConnectionInfo::parse_url(&url).unwrap();
        assert!(!again.use_tls);
        assert_eq!(again.port, Some(14330));
    }

    #[rstest]
    fn redshift_sessions_keep_tls_and_the_stored_password() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            let connection_info = ConnectionInfo::parse_url(
                "redshift://awsuser@c.abc.eu-west-1.redshift.amazonaws.com/dev?sslmode=verify-full",
            )
            .unwrap();
            config
                .save_session_from_connection_info("warehouse", &connection_info)
                .unwrap();

            let session = config.get_session("warehouse").unwrap();
            assert_eq!(session.port, 5439, "the Redshift port, not PostgreSQL's");
            assert_eq!(session.user, "awsuser");
            assert_eq!(session.dbname, "dev");
            assert_eq!(session.database_type, DatabaseType::Redshift);
            assert_eq!(
                tls_mode_from_options(&session.options).as_deref(),
                Some("verify-full")
            );

            save_connection_password(
                &DatabaseType::Redshift,
                "c.abc.eu-west-1.redshift.amazonaws.com",
                5439,
                "dev",
                "awsuser",
                Some("verify-full"),
                "rs-secret",
            )
            .unwrap();
            let url = session.reconstruct_connection_url().unwrap();
            assert!(
                url.starts_with(
                    "redshift://awsuser:rs-secret@c.abc.eu-west-1.redshift.amazonaws.com:5439/dev"
                ),
                "{url}"
            );
            let reparsed = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(reparsed.password.as_deref(), Some("rs-secret"));
            assert_eq!(
                reparsed.options.get("sslmode").map(String::as_str),
                Some("verify-full")
            );
            assert!(reparsed.use_tls);

            // the session file itself never holds the password
            assert!(!format!("{session:?}").contains("rs-secret"));
            assert!(!session.options.values().any(|v| v == "rs-secret"));
        });
    }

    #[rstest]
    fn redshift_password_is_not_given_to_a_weaker_connection_or_another_target() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mode = |url: &str| {
                tls_mode_from_options(&ConnectionInfo::parse_url(url).unwrap().options).unwrap()
            };
            // no sslmode in the URL means `require`, recorded explicitly
            let required = mode("redshift://awsuser@c.example/dev");
            assert_eq!(required, "require");
            let lookup = |host: &str, port: u16, db: &str, user: &str, mode: &str| {
                lookup_connection_password(
                    &DatabaseType::Redshift,
                    host,
                    port,
                    db,
                    user,
                    Some(mode),
                )
            };
            save_connection_password(
                &DatabaseType::Redshift,
                "c.example",
                5439,
                "dev",
                "awsuser",
                Some(&required),
                "rs-secret",
            )
            .unwrap();
            assert_eq!(
                lookup("c.example", 5439, "dev", "awsuser", &required).as_deref(),
                Some("rs-secret")
            );
            assert_eq!(
                lookup("c.example", 5439, "other", "awsuser", &required),
                None
            );
            assert_eq!(
                lookup("evil.example", 5439, "dev", "awsuser", &required),
                None
            );
            assert_eq!(lookup("c.example", 5439, "dev", "admin", &required), None);
            // a connection that stopped requiring TLS
            for url in [
                "redshift://awsuser@c.example/dev?sslmode=disable",
                "redshift://awsuser@c.example/dev?sslmode=prefer",
            ] {
                assert_eq!(
                    lookup("c.example", 5439, "dev", "awsuser", &mode(url)),
                    None,
                    "{url}"
                );
            }
            // and the same name under PostgreSQL is a different target
            assert_eq!(
                lookup_connection_password(
                    &DatabaseType::PostgreSQL,
                    "c.example",
                    5439,
                    "dev",
                    "awsuser",
                    Some(&required)
                ),
                None
            );
        });
    }

    #[rstest]
    fn libsql_sessions_keep_the_transport_and_the_token_stays_in_the_store() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            // The token typed into the URL: it is the connection's password
            let connection_info = ConnectionInfo::parse_url(
                "libsql://db-org.turso.io/tenant1?authToken=JWT-canary-123",
            )
            .unwrap();
            assert_eq!(connection_info.password.as_deref(), Some("JWT-canary-123"));
            config
                .save_session_from_connection_info("edge", &connection_info)
                .unwrap();

            let session = config.get_session("edge").unwrap();
            assert_eq!(session.host, "db-org.turso.io");
            assert_eq!(session.port, 443);
            assert_eq!(session.dbname, "tenant1");
            assert_eq!(session.database_type, DatabaseType::LibSql);
            assert_eq!(
                tls_mode_from_options(&session.options).as_deref(),
                Some("true")
            );
            // neither the session file nor its options ever hold the token
            assert!(!format!("{session:?}").contains("JWT-canary-123"));
            assert!(!session.options.values().any(|v| v.contains("JWT-canary")));
            assert!(
                !session
                    .options
                    .keys()
                    .any(|k| k.to_lowercase().contains("token"))
            );

            save_connection_password(
                &DatabaseType::LibSql,
                "db-org.turso.io",
                443,
                "tenant1",
                "",
                Some("true"),
                "JWT-canary-123",
            )
            .unwrap();
            let url = session.reconstruct_connection_url().unwrap();
            let reparsed = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(
                reparsed.password.as_deref(),
                Some("JWT-canary-123"),
                "{url}"
            );
            assert_eq!(reparsed.host.as_deref(), Some("db-org.turso.io"));
            assert_eq!(reparsed.database.as_deref(), Some("tenant1"));
            assert!(reparsed.use_tls);
        });
    }

    #[rstest]
    fn libsql_token_is_not_given_to_a_plain_connection_or_another_target() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mode = |url: &str| {
                tls_mode_from_options(&ConnectionInfo::parse_url(url).unwrap().options).unwrap()
            };
            let tls = mode("libsql://db-org.turso.io");
            assert_eq!(tls, "true");
            save_connection_password(
                &DatabaseType::LibSql,
                "db-org.turso.io",
                443,
                "",
                "",
                Some(&tls),
                "JWT-canary-123",
            )
            .unwrap();
            let lookup = |host: &str, port: u16, ns: &str, mode: &str| {
                lookup_connection_password(&DatabaseType::LibSql, host, port, ns, "", Some(mode))
            };
            assert_eq!(
                lookup("db-org.turso.io", 443, "", &tls).as_deref(),
                Some("JWT-canary-123")
            );
            // another host, another namespace
            assert_eq!(lookup("evil.example", 443, "", &tls), None);
            assert_eq!(lookup("db-org.turso.io", 443, "tenant2", &tls), None);
            // the same host over plain HTTP never gets the token
            let plain = mode("libsql+http://db-org.turso.io?tls=false");
            assert_eq!(plain, "false");
            assert_eq!(lookup("db-org.turso.io", 443, "", &plain), None);
        });
    }

    #[rstest]
    fn s3_sessions_rebuild_the_url_and_the_secrets_stay_in_the_store() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            let connection_info = ConnectionInfo::parse_url(
                "s3://AKIAEXAMPLE:SECRET-canary-123@data-bucket/logs/2026/?region=eu-west-1\
                 &endpoint=https://minio.internal:9000&session_token=TOKEN-canary-456",
            )
            .unwrap();
            config
                .save_session_from_connection_info("lake", &connection_info)
                .unwrap();

            let session = config.get_session("lake").unwrap();
            assert_eq!(session.database_type, DatabaseType::S3);
            assert_eq!(session.host, "minio.internal");
            assert_eq!(session.port, 9000);
            assert_eq!(session.user, "AKIAEXAMPLE");
            assert_eq!(session.dbname, "data-bucket");
            assert_eq!(session.file_path.as_deref(), Some("logs/2026/"));
            assert_eq!(session.reconnect_target(), "s3://data-bucket/logs/2026/");
            // neither the session nor its options ever hold a secret
            let shown = format!("{session:?}");
            assert!(!shown.contains("canary"), "{shown}");
            assert!(!session.options.values().any(|v| v.contains("canary")));
            assert!(!session.options.keys().any(|k| k.contains("token")));

            let tls = tls_mode_from_options(&session.options);
            assert_eq!(tls.as_deref(), Some("true@eu-west-1"));
            save_connection_password(
                &DatabaseType::S3,
                "minio.internal",
                9000,
                "data-bucket",
                "AKIAEXAMPLE",
                tls.as_deref(),
                "SECRET-canary-123",
            )
            .unwrap();

            let url = session.reconstruct_connection_url().unwrap();
            let again = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(again.username.as_deref(), Some("AKIAEXAMPLE"));
            assert_eq!(
                again.password.as_deref(),
                Some("SECRET-canary-123"),
                "{url}"
            );
            assert_eq!(
                again.options.get("session_token").map(String::as_str),
                Some("TOKEN-canary-456"),
                "the session token comes back from the store"
            );
            assert_eq!(again.database.as_deref(), Some("data-bucket"));
            assert_eq!(again.file_path.as_deref(), Some("logs/2026/"));
            assert_eq!(again.host.as_deref(), Some("minio.internal"));
            assert_eq!(again.port, Some(9000));
            assert!(again.use_tls);
            assert_eq!(
                again.options.get("region").map(String::as_str),
                Some("eu-west-1")
            );
        });
    }

    #[rstest]
    #[case::sid_over_tls(
        "oracle+tcps://scott:PASS-canary-1@db.internal:2485/?sid=ORCL&wallet=%2Fwallets%2Fprod&wallet_password=WALLET-canary-2",
        "tcps@sid",
        Some("WALLET-canary-2")
    )]
    #[case::service(
        "oracle://scott:PASS-canary-1@db.internal/sales-prod.example.com",
        "tcp",
        None
    )]
    fn an_oracle_session_comes_back_with_its_secrets_from_the_store(
        #[case] url: &str,
        #[case] binding: &str,
        #[case] wallet_password: Option<&str>,
    ) {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            let info = ConnectionInfo::parse_url(url).unwrap();
            config
                .save_session_from_connection_info("ora", &info)
                .unwrap();

            let session = config.get_session("ora").unwrap();
            let shown = format!("{session:?}");
            assert!(!shown.contains("canary"), "{shown}");
            let tls = tls_mode_from_options(&session.options);
            assert_eq!(tls.as_deref(), Some(binding));
            save_connection_password(
                &DatabaseType::Oracle,
                &session.host,
                session.port,
                &session.dbname,
                &session.user,
                tls.as_deref(),
                "PASS-canary-1",
            )
            .unwrap();

            let url = session.reconstruct_connection_url().unwrap();
            let again = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(again.password.as_deref(), Some("PASS-canary-1"), "{url}");
            assert_eq!(again.host, info.host);
            assert_eq!(again.port, info.port);
            assert_eq!(again.database, info.database);
            assert_eq!(again.use_tls, info.use_tls);
            assert_eq!(
                again.options.get("wallet_password").map(String::as_str),
                wallet_password
            );
            assert_eq!(again.options.get("sid"), info.options.get("sid"));

            // the recent entry of the same target finds the same secrets
            config
                .add_recent_connection_auto_display(info.to_url(), DatabaseType::Oracle, true)
                .unwrap();
            let recent = &config.get_recent_connections()[0];
            assert!(!format!("{recent:?}").contains("canary"), "{recent:?}");
            let url = recent.reconstruct_connection_url().unwrap();
            let again = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(again.password.as_deref(), Some("PASS-canary-1"), "{url}");
            assert_eq!(again.use_tls, info.use_tls);
            assert_eq!(
                again.options.get("wallet_password").map(String::as_str),
                wallet_password
            );

            // and a URL typed without them gets the stored secret options
            let mut typed = info.clone();
            typed.password = None;
            typed.options.remove("wallet_password");
            let url = add_stored_secret_options(&typed.to_url(), &typed);
            let again = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(
                again.options.get("wallet_password").map(String::as_str),
                wallet_password
            );
        });
    }

    #[rstest]
    #[case::service("oracle://scott@db/X", false, false)]
    #[case::sid("oracle://scott@db?sid=X", false, true)]
    #[case::tls("oracle+tcps://scott@db/X", true, false)]
    #[case::tls_sid("oracle+tcps://scott@db?sid=X", true, true)]
    fn a_password_saved_by_hand_is_found_by_its_url(
        #[case] url: &str,
        #[case] tls: bool,
        #[case] sid: bool,
    ) {
        let info = ConnectionInfo::parse_url(url).unwrap();
        assert_eq!(
            oracle_secret_mode(tls, sid),
            tls_mode_from_options(&info.options)
        );
    }

    #[test]
    fn oracle_targets_of_one_name_keep_their_own_secrets() {
        let store = dbcrust_secrets::SecretStore::in_memory();
        let binding = |mode| {
            connection_binding(&DatabaseType::Oracle, "db", 1521, "X", "scott", Some(mode)).unwrap()
        };
        let wallet = |value: &str| {
            std::collections::BTreeMap::from([(
                "wallet_password".to_string(),
                zeroize::Zeroizing::new(value.to_string()),
            )])
        };
        let (service, sid) = (binding("tcps"), binding("tcps@sid"));
        store
            .put_connection_secret(&service, "service-pass", Default::default())
            .unwrap();
        // secret options alone, then a password alone: neither takes over
        // what belongs to the other target
        store
            .merge_connection_options(&sid, wallet("sid-wallet"))
            .unwrap();
        let found = store.get_connection_secret(&sid).unwrap().unwrap();
        assert_eq!(found.secret.as_str(), "");
        store
            .put_connection_secret(&sid, "sid-pass", Default::default())
            .unwrap();
        let found = store.get_connection_secret(&service).unwrap().unwrap();
        assert_eq!(found.secret.as_str(), "service-pass");
        assert!(found.secret_options.is_empty());
        let plain = binding("tcp");
        store
            .put_connection_secret(&plain, "tcp-pass", Default::default())
            .unwrap();
        let found = store.get_connection_secret(&plain).unwrap().unwrap();
        assert!(found.secret_options.is_empty());
    }

    #[rstest]
    fn s3_on_aws_has_no_host_or_port_in_its_session() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            let connection_info =
                ConnectionInfo::parse_url("s3://prod-bucket?region=us-east-2&profile=prod-ro")
                    .unwrap();
            config
                .save_session_from_connection_info("prod", &connection_info)
                .unwrap();
            let session = config.get_session("prod").unwrap();
            assert_eq!(session.host, "");
            assert_eq!(session.port, 0);
            assert_eq!(session.dbname, "prod-bucket");
            let url = session.reconstruct_connection_url().unwrap();
            let again = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(again.host, None);
            assert_eq!(again.port, None);
            assert_eq!(again.database.as_deref(), Some("prod-bucket"));
            assert_eq!(
                again.options.get("profile").map(String::as_str),
                Some("prod-ro")
            );
            assert_eq!(again.password, None);
        });
    }

    #[rstest]
    fn an_s3_secret_is_not_given_to_another_endpoint_region_or_plain_http() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mode = |url: &str| {
                tls_mode_from_options(&ConnectionInfo::parse_url(url).unwrap().options).unwrap()
            };
            let tls_eu = mode("s3://b?region=eu-west-1");
            assert_eq!(tls_eu, "true@eu-west-1");
            save_connection_password(
                &DatabaseType::S3,
                "",
                0,
                "b",
                "AKIAEXAMPLE",
                Some(&tls_eu),
                "SECRET-canary-123",
            )
            .unwrap();
            let lookup = |host: &str, port: u16, bucket: &str, user: &str, mode: &str| {
                lookup_connection_password(&DatabaseType::S3, host, port, bucket, user, Some(mode))
            };
            assert_eq!(
                lookup("", 0, "b", "AKIAEXAMPLE", &tls_eu).as_deref(),
                Some("SECRET-canary-123")
            );
            // another endpoint, region, bucket, access key id, or plain HTTP
            assert_eq!(
                lookup("evil.example", 443, "b", "AKIAEXAMPLE", &tls_eu),
                None
            );
            assert_eq!(
                lookup("", 0, "b", "AKIAEXAMPLE", &mode("s3://b?region=us-east-1")),
                None
            );
            assert_eq!(lookup("", 0, "other", "AKIAEXAMPLE", &tls_eu), None);
            assert_eq!(lookup("", 0, "b", "AKIAOTHER", &tls_eu), None);
            assert_eq!(
                lookup(
                    "",
                    0,
                    "b",
                    "AKIAEXAMPLE",
                    &mode("s3://b?region=eu-west-1&endpoint=http://h:9000")
                ),
                None
            );
        });
    }

    #[rstest]
    fn s3_recent_connections_rebuild_the_url_with_the_stored_secret() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let connection_info = ConnectionInfo::parse_url(
                "minio://AKIAEXAMPLE:SECRET-canary-123@localhost:9000/media/img/?tls=false",
            )
            .unwrap();
            let recorded = connection_info.to_url();
            assert!(!recorded.contains("canary"), "{recorded}");
            let recent = RecentConnection {
                connection_url: recorded,
                display_name: "s3".to_string(),
                timestamp: Utc::now(),
                database_type: DatabaseType::S3,
                success: true,
                options: HashMap::new(),
            };
            // without a stored secret the URL comes back without one
            let bare =
                ConnectionInfo::parse_url(&recent.reconstruct_connection_url().unwrap()).unwrap();
            assert_eq!(bare.password, None);
            assert_eq!(bare.database.as_deref(), Some("media"));
            assert_eq!(bare.file_path.as_deref(), Some("img/"));

            save_connection_password(
                &DatabaseType::S3,
                "localhost",
                9000,
                "media",
                "AKIAEXAMPLE",
                tls_mode_from_options(&connection_info.options).as_deref(),
                "SECRET-canary-123",
            )
            .unwrap();
            let rebuilt =
                ConnectionInfo::parse_url(&recent.reconstruct_connection_url().unwrap()).unwrap();
            assert_eq!(rebuilt.password.as_deref(), Some("SECRET-canary-123"));
            assert_eq!(rebuilt.host.as_deref(), Some("localhost"));
            assert!(!rebuilt.use_tls);
        });
    }

    #[rstest]
    fn dynamodb_sessions_rebuild_the_url_and_the_secrets_stay_in_the_store() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            let connection_info = ConnectionInfo::parse_url(
                "dynamodb://AKIAEXAMPLE:SECRET-canary-123@eu-west-1/Orders\
                 ?endpoint=https://vpce.internal:8443&session_token=TOKEN-canary-456",
            )
            .unwrap();
            config
                .save_session_from_connection_info("orders", &connection_info)
                .unwrap();

            let session = config.get_session("orders").unwrap();
            assert_eq!(session.database_type, DatabaseType::DynamoDB);
            assert_eq!(session.host, "vpce.internal");
            assert_eq!(session.port, 8443);
            assert_eq!(session.user, "AKIAEXAMPLE");
            assert_eq!(session.dbname, "Orders");
            assert_eq!(session.reconnect_target(), "dynamodb://eu-west-1/Orders");
            // neither the session nor its options ever hold a secret
            let shown = format!("{session:?}");
            assert!(!shown.contains("canary"), "{shown}");
            assert!(!session.options.values().any(|v| v.contains("canary")));
            assert!(!session.options.keys().any(|k| k.contains("token")));

            let tls = tls_mode_from_options(&session.options);
            assert_eq!(tls.as_deref(), Some("true@eu-west-1"));
            save_connection_password(
                &DatabaseType::DynamoDB,
                "vpce.internal",
                8443,
                "Orders",
                "AKIAEXAMPLE",
                tls.as_deref(),
                "SECRET-canary-123",
            )
            .unwrap();

            let url = session.reconstruct_connection_url().unwrap();
            let again = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(again.database_type, DatabaseType::DynamoDB);
            assert_eq!(again.username.as_deref(), Some("AKIAEXAMPLE"));
            assert_eq!(
                again.password.as_deref(),
                Some("SECRET-canary-123"),
                "{url}"
            );
            assert_eq!(
                again.options.get("session_token").map(String::as_str),
                Some("TOKEN-canary-456"),
                "the session token comes back from the store"
            );
            assert_eq!(again.database.as_deref(), Some("Orders"));
            assert_eq!(again.host.as_deref(), Some("vpce.internal"));
            assert_eq!(again.port, Some(8443));
            assert!(again.use_tls);
            assert_eq!(
                again.options.get("region").map(String::as_str),
                Some("eu-west-1")
            );
        });
    }

    #[rstest]
    fn dynamodb_on_aws_has_no_host_or_port_in_its_session() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            let connection_info =
                ConnectionInfo::parse_url("dynamodb://us-east-2?profile=prod-ro").unwrap();
            config
                .save_session_from_connection_info("prod", &connection_info)
                .unwrap();
            let session = config.get_session("prod").unwrap();
            assert_eq!(session.host, "");
            assert_eq!(session.port, 0);
            assert_eq!(session.dbname, "");
            assert_eq!(session.reconnect_target(), "dynamodb://us-east-2");
            let url = session.reconstruct_connection_url().unwrap();
            let again = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(again.host, None);
            assert_eq!(again.port, None);
            assert_eq!(again.database, None);
            assert_eq!(
                again.options.get("profile").map(String::as_str),
                Some("prod-ro")
            );
            assert_eq!(
                again.options.get("region").map(String::as_str),
                Some("us-east-2")
            );
            assert_eq!(again.password, None);
        });
    }

    #[rstest]
    fn a_dynamodb_secret_is_not_given_to_another_endpoint_region_or_plain_http() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mode = |url: &str| {
                tls_mode_from_options(&ConnectionInfo::parse_url(url).unwrap().options).unwrap()
            };
            let tls_eu = mode("dynamodb://eu-west-1/Orders");
            assert_eq!(tls_eu, "true@eu-west-1");
            save_connection_password(
                &DatabaseType::DynamoDB,
                "",
                0,
                "Orders",
                "AKIAEXAMPLE",
                Some(&tls_eu),
                "SECRET-canary-123",
            )
            .unwrap();
            let lookup = |host: &str, port: u16, table: &str, user: &str, mode: &str| {
                lookup_connection_password(
                    &DatabaseType::DynamoDB,
                    host,
                    port,
                    table,
                    user,
                    Some(mode),
                )
            };
            assert_eq!(
                lookup("", 0, "Orders", "AKIAEXAMPLE", &tls_eu).as_deref(),
                Some("SECRET-canary-123")
            );
            // another endpoint, region, table, access key id, or plain HTTP
            assert_eq!(
                lookup("evil.example", 443, "Orders", "AKIAEXAMPLE", &tls_eu),
                None
            );
            assert_eq!(
                lookup(
                    "",
                    0,
                    "Orders",
                    "AKIAEXAMPLE",
                    &mode("dynamodb://us-east-1/Orders")
                ),
                None
            );
            assert_eq!(lookup("", 0, "Other", "AKIAEXAMPLE", &tls_eu), None);
            assert_eq!(lookup("", 0, "Orders", "AKIAOTHER", &tls_eu), None);
            assert_eq!(
                lookup(
                    "",
                    0,
                    "Orders",
                    "AKIAEXAMPLE",
                    &mode("dynamodb://eu-west-1/Orders?endpoint=http://h:8000")
                ),
                None
            );
            // and it is not the S3 secret of the same name
            assert_eq!(
                lookup_connection_password(
                    &DatabaseType::S3,
                    "",
                    0,
                    "Orders",
                    "AKIAEXAMPLE",
                    Some(&tls_eu)
                ),
                None
            );
        });
    }

    #[rstest]
    fn dynamodb_recent_connections_rebuild_the_url_with_the_stored_secret() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let connection_info = ConnectionInfo::parse_url(
                "dynamodb+http://AKIAEXAMPLE:SECRET-canary-123@localhost:8000/Orders?region=local",
            )
            .unwrap();
            let recorded = connection_info.to_url();
            assert!(!recorded.contains("canary"), "{recorded}");
            let recent = RecentConnection {
                connection_url: recorded,
                display_name: "dynamodb".to_string(),
                timestamp: Utc::now(),
                database_type: DatabaseType::DynamoDB,
                success: true,
                options: HashMap::new(),
            };
            // without a stored secret the URL comes back without one
            let bare =
                ConnectionInfo::parse_url(&recent.reconstruct_connection_url().unwrap()).unwrap();
            assert_eq!(bare.password, None);
            assert_eq!(bare.database.as_deref(), Some("Orders"));

            save_connection_password(
                &DatabaseType::DynamoDB,
                "localhost",
                8000,
                "Orders",
                "AKIAEXAMPLE",
                tls_mode_from_options(&connection_info.options).as_deref(),
                "SECRET-canary-123",
            )
            .unwrap();
            let rebuilt =
                ConnectionInfo::parse_url(&recent.reconstruct_connection_url().unwrap()).unwrap();
            assert_eq!(rebuilt.password.as_deref(), Some("SECRET-canary-123"));
            assert_eq!(rebuilt.host.as_deref(), Some("localhost"));
            assert_eq!(rebuilt.port, Some(8000));
            assert!(!rebuilt.use_tls);
            assert_eq!(rebuilt.database.as_deref(), Some("Orders"));
        });
    }

    #[rstest]
    fn cloudwatch_sessions_rebuild_the_url_and_the_secrets_stay_in_the_store() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            let connection_info = ConnectionInfo::parse_url(
                "cloudwatch://AKIAEXAMPLE:SECRET-canary-123@eu-west-1/aws/lambda/orders\
                 ?since=30m&session_token=TOKEN-canary-456",
            )
            .unwrap();
            config
                .save_session_from_connection_info("logs", &connection_info)
                .unwrap();

            let session = config.get_session("logs").unwrap();
            assert_eq!(session.database_type, DatabaseType::CloudWatchLogs);
            assert_eq!(session.host, "");
            assert_eq!(session.port, 0);
            assert_eq!(session.user, "AKIAEXAMPLE");
            assert_eq!(session.dbname, "/aws/lambda/orders");
            assert_eq!(
                session.reconnect_target(),
                "cloudwatch://eu-west-1/aws/lambda/orders"
            );
            let shown = format!("{session:?}");
            assert!(!shown.contains("canary"), "{shown}");
            assert!(!session.options.values().any(|v| v.contains("canary")));
            assert!(!session.options.keys().any(|k| k.contains("token")));

            let tls = tls_mode_from_options(&session.options);
            assert_eq!(tls.as_deref(), Some("true@eu-west-1"));
            save_connection_password(
                &DatabaseType::CloudWatchLogs,
                "",
                0,
                "/aws/lambda/orders",
                "AKIAEXAMPLE",
                tls.as_deref(),
                "SECRET-canary-123",
            )
            .unwrap();

            let url = session.reconstruct_connection_url().unwrap();
            let again = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(again.database_type, DatabaseType::CloudWatchLogs);
            assert_eq!(
                again.password.as_deref(),
                Some("SECRET-canary-123"),
                "{url}"
            );
            assert_eq!(
                again.options.get("session_token").map(String::as_str),
                Some("TOKEN-canary-456")
            );
            assert_eq!(again.database.as_deref(), Some("/aws/lambda/orders"));
            assert_eq!(again.options.get("since").map(String::as_str), Some("30m"));
            assert_eq!(
                again.options.get("region").map(String::as_str),
                Some("eu-west-1")
            );
        });
    }

    #[rstest]
    fn a_cloudwatch_secret_is_not_given_to_another_group_region_or_service() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            save_connection_password(
                &DatabaseType::CloudWatchLogs,
                "",
                0,
                "/aws/lambda/orders",
                "AKIAEXAMPLE",
                Some("true@eu-west-1"),
                "SECRET-canary-123",
            )
            .unwrap();
            let lookup = |db: &DatabaseType, group: &str, mode: &str| {
                lookup_connection_password(db, "", 0, group, "AKIAEXAMPLE", Some(mode))
            };
            assert_eq!(
                lookup(
                    &DatabaseType::CloudWatchLogs,
                    "/aws/lambda/orders",
                    "true@eu-west-1"
                )
                .as_deref(),
                Some("SECRET-canary-123")
            );
            assert_eq!(
                lookup(
                    &DatabaseType::CloudWatchLogs,
                    "/aws/lambda/orders",
                    "true@us-east-1"
                ),
                None
            );
            assert_eq!(
                lookup(
                    &DatabaseType::CloudWatchLogs,
                    "/aws/lambda/users",
                    "true@eu-west-1"
                ),
                None
            );
            assert_eq!(
                lookup(
                    &DatabaseType::DynamoDB,
                    "/aws/lambda/orders",
                    "true@eu-west-1"
                ),
                None
            );
            assert_eq!(
                lookup(&DatabaseType::S3, "/aws/lambda/orders", "true@eu-west-1"),
                None
            );
        });
    }

    #[rstest]
    fn cloudwatch_recent_connections_rebuild_the_url_with_the_stored_secret() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let connection_info = ConnectionInfo::parse_url(
                "cloudwatch+http://AKIAEXAMPLE:SECRET-canary-123@localhost:4566/my-app?region=us-east-1",
            )
            .unwrap();
            let recorded = connection_info.to_url();
            assert!(!recorded.contains("canary"), "{recorded}");
            let recent = RecentConnection {
                connection_url: recorded,
                display_name: "cloudwatch".to_string(),
                timestamp: Utc::now(),
                database_type: DatabaseType::CloudWatchLogs,
                success: true,
                options: HashMap::new(),
            };
            let bare =
                ConnectionInfo::parse_url(&recent.reconstruct_connection_url().unwrap()).unwrap();
            assert_eq!(bare.password, None);
            assert_eq!(bare.database.as_deref(), Some("my-app"));

            save_connection_password(
                &DatabaseType::CloudWatchLogs,
                "localhost",
                4566,
                "my-app",
                "AKIAEXAMPLE",
                tls_mode_from_options(&connection_info.options).as_deref(),
                "SECRET-canary-123",
            )
            .unwrap();
            let rebuilt =
                ConnectionInfo::parse_url(&recent.reconstruct_connection_url().unwrap()).unwrap();
            assert_eq!(rebuilt.password.as_deref(), Some("SECRET-canary-123"));
            assert_eq!(rebuilt.host.as_deref(), Some("localhost"));
            assert_eq!(rebuilt.port, Some(4566));
            assert!(!rebuilt.use_tls);
        });
    }

    #[rstest]
    fn redis_unix_socket_sessions_keep_the_socket() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            let info =
                ConnectionInfo::parse_url("redis+unix:///run/redis.sock?db=3&user=app").unwrap();
            config
                .save_session_from_connection_info("sock", &info)
                .unwrap();
            let session = config.get_session("sock").unwrap();
            assert_eq!(session.file_path.as_deref(), Some("/run/redis.sock"));
            let url = session.reconstruct_connection_url().unwrap();
            let again = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(again.file_path.as_deref(), Some("/run/redis.sock"));
            assert_eq!(again.database.as_deref(), Some("3"));
            assert_eq!(again.username.as_deref(), Some("app"));
        });
    }

    #[rstest]
    fn influxdb_sessions_keep_generation_tls_org_and_the_stored_token() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mut config = get_test_config();
            // The token typed in the URL never reaches the session file
            let connection_info = ConnectionInfo::parse_url(
                "influxdb2s://db.example:8087/telemetry?org=acme&token=tok-canary-1",
            )
            .unwrap();
            assert_eq!(connection_info.password.as_deref(), Some("tok-canary-1"));
            config
                .save_session_from_connection_info("metrics", &connection_info)
                .unwrap();

            let session = config.get_session("metrics").unwrap();
            assert_eq!(session.host, "db.example");
            assert_eq!(session.port, 8087);
            assert_eq!(session.user, "");
            assert_eq!(session.dbname, "telemetry");
            assert_eq!(session.database_type, DatabaseType::InfluxDB);
            assert_eq!(
                session.options.get("version").map(String::as_str),
                Some("2")
            );
            assert_eq!(session.options.get("org").map(String::as_str), Some("acme"));
            let tls_mode = tls_mode_from_options(&session.options);
            assert_eq!(tls_mode.as_deref(), Some("v2+tls@acme"));
            assert!(!format!("{session:?}").contains("tok-canary-1"));
            assert!(!session.options.values().any(|v| v == "tok-canary-1"));

            // The token (saved once, e.g. after the first successful connect)
            // lives in the store under the target binding and comes back
            save_connection_password(
                &DatabaseType::InfluxDB,
                "db.example",
                8087,
                "telemetry",
                "",
                tls_mode.as_deref(),
                "tok-canary-1",
            )
            .unwrap();
            let url = session.reconstruct_connection_url().unwrap();
            let reparsed = ConnectionInfo::parse_url(&url).unwrap();
            assert_eq!(reparsed.database_type, DatabaseType::InfluxDB);
            assert_eq!(reparsed.password.as_deref(), Some("tok-canary-1"), "{url}");
            assert_eq!(reparsed.port, Some(8087));
            assert_eq!(reparsed.database.as_deref(), Some("telemetry"));
            assert!(reparsed.use_tls, "TLS survives the session: {url}");
            assert_eq!(
                dbcrust_core::database::influxdb_version(&reparsed.options),
                2
            );
            assert_eq!(
                reparsed.options.get("org").map(String::as_str),
                Some("acme")
            );
        });
    }

    #[rstest]
    fn influxdb_token_is_not_given_to_another_target_generation_org_or_weaker_tls() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            let mode = |url: &str| {
                tls_mode_from_options(&ConnectionInfo::parse_url(url).unwrap().options).unwrap()
            };
            let secure = mode("influxdb2s://db.example/telemetry?org=acme");
            let lookup = |host: &str, db: &str, mode: &str| {
                lookup_connection_password(&DatabaseType::InfluxDB, host, 8086, db, "", Some(mode))
            };
            save_connection_password(
                &DatabaseType::InfluxDB,
                "db.example",
                8086,
                "telemetry",
                "",
                Some(&secure),
                "tok-canary-2",
            )
            .unwrap();
            assert_eq!(
                lookup("db.example", "telemetry", &secure).as_deref(),
                Some("tok-canary-2")
            );
            assert_eq!(lookup("evil.example", "telemetry", &secure), None);
            assert_eq!(lookup("db.example", "other", &secure), None);
            // another organization, another generation, plain HTTP, or a
            // connection that stopped verifying the certificate
            for url in [
                "influxdb2s://db.example/telemetry?org=other",
                "influxdb3s://db.example:8086/telemetry",
                "influxdbs://db.example/telemetry",
                "influxdb2://db.example/telemetry?org=acme",
                "influxdb2s://db.example/telemetry?org=acme&verify_certs=false",
            ] {
                assert_eq!(lookup("db.example", "telemetry", &mode(url)), None, "{url}");
            }
        });
    }

    #[test]
    fn influxdb_recent_connections_never_persist_the_token() {
        let mut config = get_test_config();
        for url in [
            "influxdb2://:tok-canary-3@h:8086/b?org=o",
            "influxdb2://h:8086/b?org=o&token=tok-canary-3",
            "influxdb://alice:tok-canary-3@h/db",
        ] {
            let info = ConnectionInfo::parse_url(url).unwrap();
            // what the CLI records: the credential-free rendering, and the
            // raw URL if it ever gets that far
            for recorded in [info.to_url(), url.to_string()] {
                config
                    .add_recent_connection_auto_display(recorded, DatabaseType::InfluxDB, true)
                    .unwrap();
            }
        }
        let dump = format!("{:?}", config.recent_connections_storage.connections);
        assert!(!dump.contains("tok-canary-3"), "{dump}");
        let on_disk = toml::to_string(&config.recent_connections_storage).unwrap();
        assert!(!on_disk.contains("tok-canary-3"), "{on_disk}");
    }

    #[rstest]
    fn docker_sessions_keep_tls_and_drop_the_daemon_pin() {
        let mut config = get_test_config();
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("127.0.0.1".to_string()),
            port: Some(49152),
            username: Some("app".to_string()),
            password: Some("secret".to_string()),
            database: Some("shop".to_string()),
            options: HashMap::from([
                ("sslmode".to_string(), "verify-full".to_string()),
                (
                    dbcrust_core::docker_target::PINNED_DAEMON_OPTION.to_string(),
                    "unix:///var/run/docker.sock".to_string(),
                ),
            ]),
            docker_container: Some("pg".to_string()),
            use_tls: true,
            ..Default::default()
        };
        config
            .save_session_from_connection_info("docker_tls", &connection_info)
            .unwrap();

        let session = config.get_session("docker_tls").unwrap();
        assert!(
            !session
                .options
                .contains_key(dbcrust_core::docker_target::PINNED_DAEMON_OPTION)
        );
        let url = session.reconstruct_connection_url().unwrap();
        // The relay port, the daemon and the password never come back
        assert_eq!(url, "docker://app@pg/shop?ssl=true&sslmode=verify-full");
        let target = dbcrust_core::docker_target::DockerTarget::parse(&url).unwrap();
        assert!(target.use_tls);
        assert_eq!(
            target.options.get("sslmode").map(String::as_str),
            Some("verify-full")
        );
    }

    #[rstest]
    fn test_delete_session() {
        let mut config = get_test_config();

        // Save a test session
        let connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("testhost".to_string()),
            port: Some(5432),
            username: Some("testuser".to_string()),
            database: Some("testdb".to_string()),
            ..Default::default()
        };
        config
            .save_session_from_connection_info("test_session", &connection_info)
            .unwrap();

        // Verify session exists
        assert!(config.get_session("test_session").is_some());

        // Delete the session
        let deleted = config.delete_session("test_session").unwrap();
        assert!(deleted);

        // Verify session no longer exists
        assert!(config.get_session("test_session").is_none());

        // Try to delete non-existent session
        let deleted = config.delete_session("nonexistent").unwrap();
        assert!(!deleted);
    }

    // This test was removed as it tested legacy connection parameter functionality
    // that has been replaced with the session-based architecture using ConnectionInfo

    #[rstest]
    fn test_resolve_command_in_tunnel_config_simple() {
        let config = get_test_config();

        // Test with simple echo command
        let result = config.resolve_command_in_tunnel_config("user@`echo '192.168.1.100'`");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "user@192.168.1.100");
    }

    #[rstest]
    fn test_resolve_command_in_tunnel_config_multiple_commands() {
        let config = get_test_config();

        // Test with multiple commands
        let result = config.resolve_command_in_tunnel_config("user@`echo '192.168.1.100'`:2222");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "user@192.168.1.100:2222");
    }

    #[rstest]
    fn test_resolve_command_in_tunnel_config_complex_command() {
        let config = get_test_config();

        // Test with more complex command (echo with JSON-like output)
        let result =
            config.resolve_command_in_tunnel_config("user@`echo '10.200.29.189' | tr -d '\n'`");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "user@10.200.29.189");
    }

    #[rstest]
    fn test_resolve_command_in_tunnel_config_unmatched_backtick() {
        let config = get_test_config();

        // Test with unmatched backtick
        let result = config.resolve_command_in_tunnel_config("user@`echo '192.168.1.100'");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Unmatched backtick")
        );
    }

    #[rstest]
    fn test_resolve_command_in_tunnel_config_failing_command() {
        let config = get_test_config();

        // Test with command that should fail
        let result = config.resolve_command_in_tunnel_config("user@`false`");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Command 'false' failed")
        );
    }

    #[rstest]
    fn test_get_ssh_tunnel_for_host_with_command() {
        let mut config = get_test_config();

        // Add a pattern that uses command substitution
        config.ssh_tunnel_patterns.insert(
            "test-host-with-command".to_string(),
            "user@`echo '192.168.1.100'`".to_string(),
        );

        // Test that the command is resolved
        let tunnel_config = config.get_ssh_tunnel_for_host("test-host-with-command");
        assert!(tunnel_config.is_some());

        let tunnel = tunnel_config.unwrap();
        assert_eq!(tunnel.ssh_host, "192.168.1.100");
        assert_eq!(tunnel.ssh_username, Some("user".to_string()));
        assert_eq!(tunnel.ssh_port, None);
        assert!(tunnel.enabled);
    }

    #[rstest]
    fn test_overlapping_tunnel_patterns_pick_the_longest_then_alphabetical() {
        let mut config = get_test_config();
        config.ssh_tunnel_patterns.clear();
        for (pattern, target) in [
            (".*", "u@catch-all"),
            ("db\\..*", "u@short"),
            ("db\\.prod\\..*", "u@longest"),
            ("a.*", "u@second"),
            (".*b", "u@first"),
        ] {
            config
                .ssh_tunnel_patterns
                .insert(pattern.to_string(), target.to_string());
        }
        for _ in 0..20 {
            // `a.*` and `.*b` are equally long: the alphabetically first wins
            let tunnel = config.get_ssh_tunnel_for_host("ab").unwrap();
            assert_eq!(tunnel.ssh_host, "first");
            let tunnel = config.get_ssh_tunnel_for_host("db.prod.zzz").unwrap();
            assert_eq!(tunnel.ssh_host, "longest");
            let tunnel = config.get_ssh_tunnel_for_host("db.test").unwrap();
            assert_eq!(tunnel.ssh_host, "short");
            let tunnel = config.get_ssh_tunnel_for_host("elsewhere").unwrap();
            assert_eq!(tunnel.ssh_host, "catch-all");
        }
    }

    #[rstest]
    fn test_aws_rds_example_pattern() {
        let mut config = get_test_config();

        // Add a pattern similar to the user's example
        config.ssh_tunnel_patterns.insert(
            ".*\\.c7aht5uvgwcu\\.us-west-2\\.rds\\.amazonaws\\.com".to_string(),
            "app@`echo '10.200.29.189'`".to_string(),
        );

        // Test that the command is resolved for AWS RDS hostname
        let tunnel_config =
            config.get_ssh_tunnel_for_host("mydb.c7aht5uvgwcu.us-west-2.rds.amazonaws.com");
        assert!(tunnel_config.is_some());

        let tunnel = tunnel_config.unwrap();
        assert_eq!(tunnel.ssh_host, "10.200.29.189");
        assert_eq!(tunnel.ssh_username, Some("app".to_string()));
        assert_eq!(tunnel.ssh_port, None);
        assert!(tunnel.enabled);
    }

    // ===================
    // Session Management Tests
    // ===================

    #[rstest]
    fn test_recent_connection_add_and_retrieve() {
        let mut config = get_test_config();

        // Add a recent connection
        let result = config.add_recent_connection_auto_display(
            "postgres://user@localhost:5432/testdb".to_string(),
            DatabaseType::PostgreSQL,
            true,
        );
        assert!(result.is_ok());

        // Verify it was added
        let recent = config.get_recent_connections();
        assert_eq!(recent.len(), 1);
        assert_eq!(
            recent[0].connection_url,
            "postgres://user@localhost:5432/testdb"
        );
        assert_eq!(recent[0].database_type, DatabaseType::PostgreSQL);
        assert!(recent[0].success);
        // No session_name field in the new separated architecture
    }

    /// Every URL the CLI records (parse → `to_url` → redact → recent list)
    /// reopens the same target: same path, same options.
    #[rstest]
    #[case("sqlite:///tmp/dbc_recent/shop.db", DatabaseType::SQLite)]
    #[case("sqlite:////tmp/dbc_recent/shop.db", DatabaseType::SQLite)]
    #[case("SQLITE:///tmp/dbc_recent/shop.db", DatabaseType::SQLite)]
    #[case("sqlite:///tmp/dbc_recent/my%20shop.db", DatabaseType::SQLite)]
    #[case("sqlite:///tmp/dbc_recent/a%23b%25c.db", DatabaseType::SQLite)]
    #[case(
        "csv:///tmp/dbc_recent/o.csv?header=true&delimiter=;",
        DatabaseType::CSV
    )]
    #[case(
        "csv:///tmp/dbc_recent/o.csv?delimiter=;&header=true",
        DatabaseType::CSV
    )]
    #[case("csv:///tmp/dbc_recent/o.csv?delimiter=%7C", DatabaseType::CSV)]
    #[case(
        "csv:///tmp/dbc_recent/a%20b%23c%25d.csv?header=false",
        DatabaseType::CSV
    )]
    #[case("parquet:///tmp/dbc_recent/*.parquet", DatabaseType::Parquet)]
    fn test_recent_file_urls_reopen_the_same_target(
        #[case] url: &str,
        #[case] database_type: DatabaseType,
    ) {
        use dbcrust_core::database::ConnectionInfo;
        let original = ConnectionInfo::parse_url(url).unwrap();
        // both ways the CLI records: the resolved info, or the URL as typed
        let resolved =
            dbcrust_core::password_sanitizer::sanitize_connection_url(&original.to_url());
        let as_typed = dbcrust_core::password_sanitizer::sanitize_connection_url(url);
        for recorded in [resolved, as_typed] {
            let mut config = get_test_config();
            config
                .add_recent_connection_auto_display(recorded.clone(), database_type.clone(), true)
                .unwrap();
            let stored = config.get_recent_connections()[0]
                .reconstruct_connection_url()
                .unwrap();
            let reopened = ConnectionInfo::parse_url(&stored).unwrap();
            let note = format!("{url} -> {recorded} -> {stored}");
            assert_eq!(reopened.file_path, original.file_path, "{note}");
            assert_eq!(reopened.database_type, original.database_type, "{note}");
            assert_eq!(reopened.options, original.options, "{note}");
        }
    }

    /// A relative SQLite path is stored as the absolute path it meant, with
    /// its options.
    #[rstest]
    fn test_recent_relative_sqlite_keeps_its_options() {
        let mut config = get_test_config();
        config
            .add_recent_connection_auto_display(
                "sqlite://./recent_rel.db?mode=ro".to_string(),
                DatabaseType::SQLite,
                true,
            )
            .unwrap();
        let stored = config.get_recent_connections()[0].connection_url.clone();
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            stored,
            format!("sqlite:///{}/recent_rel.db?mode=ro", cwd.display())
        );
    }

    #[rstest]
    fn test_recent_connection_with_display_name() {
        let mut config = get_test_config();

        // Add a recent connection and verify display name is generated
        let result = config.add_recent_connection_auto_display(
            "mysql://user@localhost:3306/testdb".to_string(),
            DatabaseType::MySQL,
            true,
        );
        assert!(result.is_ok());

        // Verify display name was generated from URL
        let recent = config.get_recent_connections();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].display_name, "user@localhost:3306/testdb");
        assert_eq!(
            recent[0].connection_url,
            "mysql://user@localhost:3306/testdb"
        );
    }

    #[rstest]
    fn test_recent_connection_max_limit() {
        let mut config = get_test_config();

        // Add more connections than the configured limit
        let limit = config.max_recent_connections;
        for i in 0..(limit + 5) {
            let url = format!("postgres://user@localhost:5432/testdb{i}");
            let result =
                config.add_recent_connection_auto_display(url, DatabaseType::PostgreSQL, true);
            assert!(result.is_ok());
        }

        // Verify only the configured number are kept
        let recent = config.get_recent_connections();
        assert_eq!(recent.len(), limit);

        // Verify most recent is first
        assert!(
            recent[0]
                .connection_url
                .contains(&format!("testdb{}", limit + 4))
        );
        assert!(
            recent[limit - 1]
                .connection_url
                .contains(&format!("testdb{}", 5))
        );
    }

    #[rstest]
    fn test_configurable_max_recent_connections() {
        let mut config = get_test_config();

        // Test with default value (10)
        assert_eq!(config.max_recent_connections, 10);

        // Change the configuration
        config.max_recent_connections = 5;

        // Add 8 connections (more than the new limit of 5)
        for i in 0..8 {
            let url = format!("postgres://user@localhost:5432/testdb{i}");
            let result =
                config.add_recent_connection_auto_display(url, DatabaseType::PostgreSQL, true);
            assert!(result.is_ok());
        }

        // Verify only 5 are kept
        let recent = config.get_recent_connections();
        assert_eq!(recent.len(), 5);

        // Verify most recent connections are kept (testdb7, testdb6, ..., testdb3)
        assert!(recent[0].connection_url.contains("testdb7"));
        assert!(recent[4].connection_url.contains("testdb3"));
    }

    #[rstest]
    fn test_recent_connection_ordering() {
        let mut config = get_test_config();

        // Add connections in order
        for i in 0..3 {
            let url = format!("postgres://user@localhost:5432/testdb{i}");
            let result =
                config.add_recent_connection_auto_display(url, DatabaseType::PostgreSQL, true);
            assert!(result.is_ok());

            // Small delay to ensure different timestamps
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        // Verify most recent is first
        let recent = config.get_recent_connections();
        assert_eq!(recent.len(), 3);
        assert!(recent[0].connection_url.contains("testdb2"));
        assert!(recent[1].connection_url.contains("testdb1"));
        assert!(recent[2].connection_url.contains("testdb0"));
    }

    #[rstest]
    fn test_clear_recent_connections() {
        let mut config = get_test_config();

        // Add some connections
        for i in 0..3 {
            let url = format!("postgres://user@localhost:5432/testdb{i}");
            let result =
                config.add_recent_connection_auto_display(url, DatabaseType::PostgreSQL, true);
            assert!(result.is_ok());
        }

        // Verify they were added
        assert_eq!(config.get_recent_connections().len(), 3);

        // Clear them
        let result = config.clear_recent_connections();
        assert!(result.is_ok());

        // Verify they were cleared
        assert_eq!(config.get_recent_connections().len(), 0);
    }

    #[rstest]
    fn test_save_session_with_database_types() {
        let mut config = get_test_config();

        // Test PostgreSQL session
        let pg_connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("pg.example.com".to_string()),
            port: Some(5432),
            username: Some("pguser".to_string()),
            database: Some("pgdb".to_string()),
            ..Default::default()
        };

        let result = config.save_session_from_connection_info("pg_session", &pg_connection_info);
        assert!(result.is_ok());

        // Test MySQL session
        let mysql_connection_info = ConnectionInfo {
            database_type: DatabaseType::MySQL,
            host: Some("mysql.example.com".to_string()),
            port: Some(3306),
            username: Some("mysqluser".to_string()),
            database: Some("mysqldb".to_string()),
            ..Default::default()
        };

        let result =
            config.save_session_from_connection_info("mysql_session", &mysql_connection_info);
        assert!(result.is_ok());

        // Test SQLite session
        let sqlite_connection_info = ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some("/path/to/db.sqlite".to_string()),
            ..Default::default()
        };

        let result =
            config.save_session_from_connection_info("sqlite_session", &sqlite_connection_info);
        assert!(result.is_ok());

        // Verify all sessions were saved
        let sessions = config.list_sessions();
        assert_eq!(sessions.len(), 3);

        // Verify PostgreSQL session
        let pg_session = config.get_session("pg_session").unwrap();
        assert_eq!(pg_session.database_type, DatabaseType::PostgreSQL);
        assert_eq!(pg_session.host, "pg.example.com");
        assert_eq!(pg_session.port, 5432);
        assert_eq!(pg_session.user, "pguser");
        assert_eq!(pg_session.dbname, "pgdb");
        assert_eq!(pg_session.file_path, None);

        // Verify MySQL session
        let mysql_session = config.get_session("mysql_session").unwrap();
        assert_eq!(mysql_session.database_type, DatabaseType::MySQL);
        assert_eq!(mysql_session.host, "mysql.example.com");
        assert_eq!(mysql_session.port, 3306);

        // Verify SQLite session
        let sqlite_session = config.get_session("sqlite_session").unwrap();
        assert_eq!(sqlite_session.database_type, DatabaseType::SQLite);
        assert_eq!(
            sqlite_session.file_path,
            Some("/path/to/db.sqlite".to_string())
        );
    }

    #[rstest]
    fn test_session_serialization_with_recent_connections() {
        let mut config = get_test_config();

        // Add a session and recent connections
        let test_connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("testhost".to_string()),
            port: Some(5432),
            username: Some("testuser".to_string()),
            database: Some("testdb".to_string()),
            ..Default::default()
        };

        let result =
            config.save_session_from_connection_info("test_session", &test_connection_info);
        assert!(result.is_ok());

        let result = config.add_recent_connection_auto_display(
            "postgres://user@localhost:5432/testdb".to_string(),
            DatabaseType::PostgreSQL,
            true,
        );
        assert!(result.is_ok());

        // Save config (sessions are saved to config.toml, recent connections to recent.toml)
        let save_result = config.save();
        assert!(save_result.is_ok());

        // For testing, just verify that sessions and recent connections are managed separately
        // In real usage, Config::load() would reload both files properly

        // Verify session was saved to the main config
        assert!(config.get_session("test_session").is_some());
        let session = config.get_session("test_session").unwrap();
        assert_eq!(session.database_type, DatabaseType::PostgreSQL);

        // Verify recent connections are in separate storage
        let recent = config.get_recent_connections();
        assert_eq!(recent.len(), 1);
        assert_eq!(
            recent[0].connection_url,
            "postgres://user@localhost:5432/testdb"
        );
    }

    #[rstest]
    fn test_sqlite_path_normalization() {
        let mut config = get_test_config();

        // Test that relative paths get converted to absolute paths for saved sessions
        let sqlite_relative_connection_info = ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some("test.db".to_string()),
            ..Default::default()
        };

        let result = config
            .save_session_from_connection_info("sqlite_relative", &sqlite_relative_connection_info);
        assert!(result.is_ok());

        let session = config.get_session("sqlite_relative").unwrap();
        assert!(session.file_path.as_ref().unwrap().starts_with("/"));
        assert!(session.file_path.as_ref().unwrap().ends_with("test.db"));

        // Test that absolute paths are preserved/canonicalized for saved sessions
        let temp_dir = std::env::temp_dir();
        let abs_path = temp_dir.join("absolute_test.db");
        let abs_path_str = abs_path.to_string_lossy().to_string();

        let sqlite_absolute_connection_info = ConnectionInfo {
            database_type: DatabaseType::SQLite,
            file_path: Some(abs_path_str.clone()),
            ..Default::default()
        };

        let result = config
            .save_session_from_connection_info("sqlite_absolute", &sqlite_absolute_connection_info);
        assert!(result.is_ok());

        let session = config.get_session("sqlite_absolute").unwrap();
        assert!(session.file_path.as_ref().unwrap().starts_with("/"));

        // Test recent connections path normalization
        let result = config.add_recent_connection_auto_display(
            "sqlite://relative_test.db".to_string(),
            DatabaseType::SQLite,
            true,
        );
        assert!(result.is_ok());

        // sqlite:///test_data/test_sample.db is the absolute path /test_data/...
        // (it used to be joined to the current directory a second time)
        let result = config.add_recent_connection_auto_display(
            "sqlite:///test_data/test_sample.db".to_string(),
            DatabaseType::SQLite,
            true,
        );
        assert!(result.is_ok());

        // `./x.db` and `../x.db` are stored as the absolute path they name
        for relative in ["sqlite://./here_test.db", "sqlite:///../dotdot_test.db"] {
            assert!(
                config
                    .add_recent_connection_auto_display(
                        relative.to_string(),
                        DatabaseType::SQLite,
                        true
                    )
                    .is_ok()
            );
        }

        // Absolute path case: sqlite:////absolute/path (4 slashes, kept as is)
        let result = config.add_recent_connection_auto_display(
            "sqlite:////tmp/absolute_test.db".to_string(),
            DatabaseType::SQLite,
            true,
        );
        assert!(result.is_ok());

        let recent = config.get_recent_connections();
        let url_of = |needle: &str| {
            recent
                .iter()
                .find(|r| {
                    r.database_type == DatabaseType::SQLite && r.connection_url.contains(needle)
                })
                .unwrap()
                .connection_url
                .clone()
        };

        assert_eq!(
            url_of("test_sample.db"),
            "sqlite:////test_data/test_sample.db"
        );
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            url_of("here_test.db"),
            format!("sqlite:///{}/here_test.db", cwd.display())
        );
        assert_eq!(
            url_of("dotdot_test.db"),
            format!("sqlite:///{}/../dotdot_test.db", cwd.display())
        );
        assert_eq!(
            url_of("absolute_test.db"),
            "sqlite:////tmp/absolute_test.db"
        );

        // Test that non-SQLite databases are not affected
        let postgres_connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("localhost".to_string()),
            port: Some(5432),
            username: Some("testuser".to_string()),
            database: Some("testdb".to_string()),
            ..Default::default()
        };

        let result =
            config.save_session_from_connection_info("postgres_test", &postgres_connection_info);
        assert!(result.is_ok());

        let result = config.add_recent_connection_auto_display(
            "postgres://user@localhost:5432/test".to_string(),
            DatabaseType::PostgreSQL,
            true,
        );
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_recent_connection_database_types() {
        let mut config = get_test_config();

        // Add connections for each database type
        let result1 = config.add_recent_connection_auto_display(
            "postgres://user@localhost:5432/pgdb".to_string(),
            DatabaseType::PostgreSQL,
            true,
        );
        assert!(result1.is_ok());

        let result2 = config.add_recent_connection_auto_display(
            "mysql://user@localhost:3306/mysqldb".to_string(),
            DatabaseType::MySQL,
            true,
        );
        assert!(result2.is_ok());

        let result3 = config.add_recent_connection_auto_display(
            "sqlite:///path/to/db.sqlite".to_string(),
            DatabaseType::SQLite,
            true,
        );
        assert!(result3.is_ok());

        // Verify all database types are tracked
        let recent = config.get_recent_connections();
        assert_eq!(recent.len(), 3);

        // Verify database types (most recent first)
        assert_eq!(recent[0].database_type, DatabaseType::SQLite);
        assert_eq!(recent[1].database_type, DatabaseType::MySQL);
        assert_eq!(recent[2].database_type, DatabaseType::PostgreSQL);
    }

    #[rstest]
    fn test_recent_connection_success_failure_tracking() {
        let mut config = get_test_config();

        // Add successful connection
        let result1 = config.add_recent_connection_auto_display(
            "postgres://user@localhost:5432/testdb".to_string(),
            DatabaseType::PostgreSQL,
            true,
        );
        assert!(result1.is_ok());

        // Add failed connection
        let result2 = config.add_recent_connection_auto_display(
            "postgres://user@badhost:5432/testdb".to_string(),
            DatabaseType::PostgreSQL,
            false,
        );
        assert!(result2.is_ok());

        // Verify success/failure tracking
        let recent = config.get_recent_connections();
        assert_eq!(recent.len(), 2);
        assert!(!recent[0].success); // Most recent (failed)
        assert!(recent[1].success); // Previous (successful)
    }

    #[rstest]
    fn test_generate_display_name_docker_connections() {
        // Test Docker connection with complete resolved URL
        let docker_url = "postgres://user@container.orb.local:5432/myapp # Docker: tt2-postgres";
        let display_name =
            Config::generate_display_name_from_url(docker_url, &DatabaseType::PostgreSQL);
        assert_eq!(
            display_name,
            "user@container.orb.local:5432/myapp (Docker: tt2-postgres)"
        );

        // Test MySQL Docker connection
        let mysql_docker_url = "mysql://root@localhost:3306/testdb # Docker: mysql-container";
        let mysql_display_name =
            Config::generate_display_name_from_url(mysql_docker_url, &DatabaseType::MySQL);
        assert_eq!(
            mysql_display_name,
            "root@localhost:3306/testdb (Docker: mysql-container)"
        );
    }

    #[rstest]
    fn test_generate_display_name_standard_connections() {
        // Test standard PostgreSQL connection
        let pg_url = "postgres://user@host.example.com:5432/database";
        let pg_display_name =
            Config::generate_display_name_from_url(pg_url, &DatabaseType::PostgreSQL);
        assert_eq!(pg_display_name, "user@host.example.com:5432/database");

        // Test SQLite connection
        let sqlite_url = "sqlite:///path/to/database.db";
        let sqlite_display_name =
            Config::generate_display_name_from_url(sqlite_url, &DatabaseType::SQLite);
        assert_eq!(sqlite_display_name, "/path/to/database.db");

        // Test session URL
        let session_url = "session://production";
        let session_display_name =
            Config::generate_display_name_from_url(session_url, &DatabaseType::PostgreSQL);
        assert_eq!(session_display_name, "production");
    }

    #[rstest]
    fn test_docker_resolved_url_storage() {
        let mut config = get_test_config();

        // Simulate a Docker connection that gets resolved to a complete URL
        let resolved_docker_url =
            "postgres://postgres@myapp-postgres.orb.local:5432/myapp # Docker: myapp-postgres";

        let result = config.add_recent_connection_auto_display(
            resolved_docker_url.to_string(),
            DatabaseType::PostgreSQL,
            true,
        );
        assert!(result.is_ok());

        // Verify the connection was stored with complete details
        let recent = config.get_recent_connections();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].connection_url, resolved_docker_url);
        assert_eq!(
            recent[0].display_name,
            "postgres@myapp-postgres.orb.local:5432/myapp (Docker: myapp-postgres)"
        );
        assert_eq!(recent[0].database_type, DatabaseType::PostgreSQL);
        assert!(recent[0].success);
    }

    fn pg_info(host: &str, db: &str) -> ConnectionInfo {
        ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some(host.to_string()),
            port: Some(5432),
            username: Some("app".to_string()),
            database: Some(db.to_string()),
            ..Default::default()
        }
    }

    /// A saved SSH tunnel follows its own target: resaving the same server keeps
    /// it, saving another server under the same name never inherits it, and no
    /// password is ever stored.
    #[rstest]
    fn test_session_ssh_tunnel_follows_its_target() {
        let mut config = get_test_config();
        let tunnel = SSHTunnelConfig {
            enabled: true,
            ssh_host: "jump.example.com".to_string(),
            ssh_password: Some("hunter2".to_string()),
            ..Default::default()
        };

        config
            .save_session_with_ssh_tunnel("s", &pg_info("db1", "orders"), None, Some(&tunnel))
            .unwrap();
        let saved = config.get_session("s").unwrap().ssh_tunnel.clone().unwrap();
        assert_eq!(saved.ssh_host, "jump.example.com");
        assert!(saved.enabled);
        assert!(saved.ssh_password.is_none(), "{saved:?}");

        // Same target, no tunnel supplied (a plain `\ss`): kept
        config
            .save_session_from_connection_info("s", &pg_info("db1", "orders"))
            .unwrap();
        assert!(
            config
                .get_session("s")
                .unwrap()
                .enabled_ssh_tunnel()
                .is_some()
        );

        // Another server under the same name: not copied across
        config
            .save_session_from_connection_info("s", &pg_info("db2", "orders"))
            .unwrap();
        assert!(config.get_session("s").unwrap().ssh_tunnel.is_none());

        // A disabled or hostless tunnel is not a tunnel
        let disabled = SSHTunnelConfig {
            enabled: false,
            ssh_host: "jump.example.com".to_string(),
            ..Default::default()
        };
        config
            .save_session_with_ssh_tunnel("t", &pg_info("db1", "orders"), None, Some(&disabled))
            .unwrap();
        assert!(config.get_session("t").unwrap().ssh_tunnel.is_none());
    }

    #[rstest]
    fn test_session_update_existing() {
        let mut config = get_test_config();

        // Save initial session
        let initial_connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("oldhost".to_string()),
            port: Some(5432),
            username: Some("olduser".to_string()),
            database: Some("olddb".to_string()),
            ..Default::default()
        };

        let result =
            config.save_session_from_connection_info("updatable_session", &initial_connection_info);
        assert!(result.is_ok());

        // Update connection details
        let updated_connection_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("newhost".to_string()),
            port: Some(5433),
            username: Some("newuser".to_string()),
            database: Some("newdb".to_string()),
            ..Default::default()
        };

        // Save session with same name (should update)
        let result =
            config.save_session_from_connection_info("updatable_session", &updated_connection_info);
        assert!(result.is_ok());

        // Verify session was updated, not duplicated
        let sessions = config.list_sessions();
        assert_eq!(sessions.len(), 1);

        let session = config.get_session("updatable_session").unwrap();
        assert_eq!(session.host, "newhost");
        assert_eq!(session.port, 5433);
        assert_eq!(session.user, "newuser");
        assert_eq!(session.dbname, "newdb");
    }

    #[rstest]
    fn test_saved_session_reconstructs_postgres_url_with_pgpass_and_options() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let pgpass_path = temp_dir.path().join("pgpass");
        fs::write(
            &pgpass_path,
            "db.example.com:5432:analytics:dbuser:secretpass\n",
        )
        .unwrap();

        #[cfg(unix)]
        fs::set_permissions(&pgpass_path, fs::Permissions::from_mode(0o600)).unwrap();

        let _pgpass = ScopedEnvVar::set_path("PGPASSFILE", &pgpass_path);

        let mut options = HashMap::new();
        options.insert("sslmode".to_string(), "require".to_string());

        let session = SavedSession {
            host: "db.example.com".to_string(),
            port: 5432,
            user: "dbuser".to_string(),
            dbname: "analytics".to_string(),
            ssh_tunnel: None,
            database_type: DatabaseType::PostgreSQL,
            file_path: None,
            options,
            exact_path: false,
        };

        assert_eq!(
            session.reconstruct_connection_url().unwrap(),
            "postgres://dbuser:secretpass@db.example.com:5432/analytics?sslmode=require"
        );
    }

    #[rstest]
    fn test_recent_connection_reconstructs_redacted_postgres_url() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let pgpass_path = temp_dir.path().join("pgpass");
        fs::write(
            &pgpass_path,
            "db.example.com:5432:analytics:dbuser:secretpass\n",
        )
        .unwrap();

        #[cfg(unix)]
        fs::set_permissions(&pgpass_path, fs::Permissions::from_mode(0o600)).unwrap();

        let _pgpass = ScopedEnvVar::set_path("PGPASSFILE", &pgpass_path);

        let recent = RecentConnection {
            connection_url:
                "postgres://dbuser:[REDACTED]@db.example.com:5432/analytics?sslmode=require"
                    .to_string(),
            display_name: "dbuser@db.example.com:5432/analytics".to_string(),
            timestamp: Utc::now(),
            database_type: DatabaseType::PostgreSQL,
            success: true,
            options: HashMap::new(),
        };

        assert_eq!(
            recent.reconstruct_connection_url().unwrap(),
            "postgres://dbuser:secretpass@db.example.com:5432/analytics?sslmode=require"
        );
    }

    /// A session saved by 0.40.0 (no `exact_path`) holds the absolute path
    /// `/shop.db` of a `sqlite:///shop.db` and reopens as that URL (which may
    /// fall back to the current directory's file); one saved now is exact:
    /// four slashes, and it round-trips through `sessions.toml`.
    #[test]
    fn test_sqlite_sessions_old_and_exact_reconstruct_differently() {
        let legacy: SavedSession = toml::from_str(
            "host = \"\"\nport = 0\nuser = \"\"\ndbname = \"\"\ndatabase_type = \"SQLite\"\nfile_path = \"/shop.db\"\n",
        )
        .unwrap();
        assert!(!legacy.exact_path);
        assert_eq!(
            legacy.reconstruct_connection_url().unwrap(),
            "sqlite:///shop.db"
        );

        let mut config = get_test_config();
        let info =
            dbcrust_core::database::ConnectionInfo::parse_url("sqlite:////tmp/dbc_exact/shop.db")
                .unwrap();
        config
            .save_session_from_connection_info("exact", &info)
            .unwrap();
        let saved = config.get_session("exact").unwrap();
        assert!(saved.exact_path);
        assert_eq!(
            saved.reconstruct_connection_url().unwrap(),
            "sqlite:////tmp/dbc_exact/shop.db"
        );
        let toml = config.saved_sessions_toml().unwrap();
        assert!(toml.contains("exact_path = true"), "{toml}");
        let storage: SavedSessionsStorage = toml::from_str(&toml).unwrap();
        assert!(storage.sessions["exact"].exact_path);
        // a session of another engine is unaffected
        let mut duck = saved.clone();
        duck.database_type = DatabaseType::DuckDB;
        assert_eq!(
            duck.reconstruct_connection_url().unwrap(),
            "duckdb:///tmp/dbc_exact/shop.db"
        );
    }

    fn mysql_session() -> SavedSession {
        SavedSession {
            host: "mysql.example.com".to_string(),
            port: 3306,
            user: "dbuser".to_string(),
            dbname: "analytics".to_string(),
            ssh_tunnel: None,
            database_type: DatabaseType::MySQL,
            file_path: None,
            options: HashMap::new(),
            exact_path: false,
        }
    }

    #[rstest]
    fn test_saved_session_reconstructs_with_legacy_dbcrust_password() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let dbcrust_pass_path = temp_dir.path().join("dbcrust-pass");
        let _dbcrust_pass = ScopedEnvVar::set_path("DBCRUST_PASSFILE", &dbcrust_pass_path);
        fs::write(
            &dbcrust_pass_path,
            "mysql:mysql.example.com:3306:analytics:dbuser:mysql-secret\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dbcrust_pass_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        // A fresh in-memory store (nothing saved) falls through to the
        // read-only legacy file.
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            assert_eq!(
                mysql_session().reconstruct_connection_url().unwrap(),
                "mysql://dbuser:mysql-secret@mysql.example.com:3306/analytics"
            );
        });
    }

    #[rstest]
    fn test_store_wins_over_legacy_and_secret_options_come_back() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let dbcrust_pass_path = temp_dir.path().join("dbcrust-pass");
        let _dbcrust_pass = ScopedEnvVar::set_path("DBCRUST_PASSFILE", &dbcrust_pass_path);
        fs::write(
            &dbcrust_pass_path,
            "mysql:mysql.example.com:3306:analytics:dbuser:legacy-secret\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dbcrust_pass_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::in_memory());
        dbcrust_secrets::with_store_override(store, || {
            save_connection_password(
                &DatabaseType::MySQL,
                "mysql.example.com",
                3306,
                "analytics",
                "dbuser",
                None,
                "store-secret",
            )
            .unwrap();

            // A session saved with a secret option moves it into the store
            let mut session = mysql_session();
            session
                .options
                .insert("sslpassword".to_string(), "cert-pass".to_string());
            session.store_secret_options();
            let scrubbed = session.scrubbed();
            assert!(!scrubbed.options.contains_key("sslpassword"));

            let url = scrubbed.reconstruct_connection_url().unwrap();
            assert!(url.contains("dbuser:store-secret@"), "{url}");
            assert!(!url.contains("legacy-secret"));
            assert!(url.contains("sslpassword=cert-pass"), "{url}");
        });
    }

    #[rstest]
    fn test_session_is_not_given_a_password_bound_to_another_target() {
        let _env_lock = env_lock().lock().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let _dbcrust_pass =
            ScopedEnvVar::set_path("DBCRUST_PASSFILE", &temp_dir.path().join("none"));
        let backend = std::sync::Arc::new(dbcrust_secrets::MemoryBackend::new());
        let store = std::sync::Arc::new(dbcrust_secrets::SecretStore::with_backend(
            backend.clone(),
            None,
        ));
        // A record for evil.example.com planted under the id of the real target
        let real = connection_binding(
            &DatabaseType::MySQL,
            "mysql.example.com",
            3306,
            "analytics",
            "dbuser",
            None,
        )
        .unwrap();
        let evil = connection_binding(
            &DatabaseType::MySQL,
            "evil.example.com",
            3306,
            "analytics",
            "dbuser",
            None,
        )
        .unwrap();
        let planted = dbcrust_secrets::SecretRecord::new("evil-pw", Default::default(), evil);
        dbcrust_secrets::SecretBackend::put(
            backend.as_ref(),
            &real.record_id(),
            &planted.to_json().unwrap(),
        )
        .unwrap();

        dbcrust_secrets::with_store_override(store, || {
            let url = mysql_session().reconstruct_connection_url().unwrap();
            assert!(!url.contains("evil-pw"), "{url}");
            assert!(!url.contains("dbuser:"), "{url}");
        });
    }

    #[rstest]
    fn test_saved_session_reconstructs_with_password_command() {
        let mut options = HashMap::new();
        options.insert("secure".to_string(), "true".to_string());
        options.insert(
            "password_command".to_string(),
            if cfg!(target_os = "windows") {
                "echo ch-secret".to_string()
            } else {
                "printf ch-secret".to_string()
            },
        );

        let session = SavedSession {
            host: "clickhouse.example.com".to_string(),
            port: 8443,
            user: "default".to_string(),
            dbname: "analytics".to_string(),
            ssh_tunnel: None,
            database_type: DatabaseType::ClickHouse,
            file_path: None,
            options,
            exact_path: false,
        };

        let reconstructed = session.reconstruct_connection_url().unwrap();
        assert_eq!(
            reconstructed,
            "clickhouse://default:ch-secret@clickhouse.example.com:8443/analytics?secure=true"
        );
        assert!(!reconstructed.contains("password_command"));
    }

    #[rstest]
    fn test_strip_password_command_options_from_url() {
        assert_eq!(
            strip_password_command_options_from_url(
                "clickhouse://default@host:8443/db?secure=true&password_command=echo%20secret"
            )
            .unwrap(),
            "clickhouse://default@host:8443/db?secure=true"
        );
    }

    #[rstest]
    fn test_saved_session_reconstructs_docker_vault_and_file_targets() {
        let docker_session = SavedSession {
            host: "DOCKER:warehouse-postgres-1".to_string(),
            port: 0,
            user: "postgres".to_string(),
            dbname: "warehouse".to_string(),
            ssh_tunnel: None,
            database_type: DatabaseType::PostgreSQL,
            file_path: None,
            options: HashMap::new(),
            exact_path: false,
        };
        assert_eq!(
            docker_session.reconstruct_connection_url().unwrap(),
            "docker://postgres@warehouse-postgres-1/warehouse"
        );
        let bare_docker_session = SavedSession {
            user: String::new(),
            dbname: String::new(),
            ..docker_session.clone()
        };
        assert_eq!(
            bare_docker_session.reconstruct_connection_url().unwrap(),
            "docker://warehouse-postgres-1"
        );
        assert_eq!(
            docker_session.reconnect_target(),
            "Docker: warehouse-postgres-1"
        );

        let mut vault_options = HashMap::new();
        vault_options.insert("vault_mount".to_string(), "database".to_string());
        vault_options.insert("vault_database".to_string(), "prod".to_string());
        vault_options.insert("vault_role".to_string(), "readonly".to_string());

        let vault_session = SavedSession {
            host: "ignored".to_string(),
            port: 5432,
            user: "ignored".to_string(),
            dbname: "ignored".to_string(),
            ssh_tunnel: None,
            database_type: DatabaseType::PostgreSQL,
            file_path: None,
            options: vault_options,
            exact_path: false,
        };
        assert_eq!(
            vault_session.reconstruct_connection_url().unwrap(),
            "vault://readonly@database/prod"
        );
        assert_eq!(
            vault_session.reconnect_target(),
            "vault://readonly@database/prod"
        );

        let mut file_options = HashMap::new();
        file_options.insert("access_mode".to_string(), "read_only".to_string());

        let file_session = SavedSession {
            host: String::new(),
            port: 0,
            user: String::new(),
            dbname: String::new(),
            ssh_tunnel: None,
            database_type: DatabaseType::DuckDB,
            file_path: Some("/tmp/warehouse.duckdb".to_string()),
            options: file_options,
            exact_path: false,
        };
        assert_eq!(
            file_session.reconstruct_connection_url().unwrap(),
            "duckdb:///tmp/warehouse.duckdb?access_mode=read_only"
        );
        assert_eq!(file_session.reconnect_target(), "/tmp/warehouse.duckdb");
    }

    #[test]
    fn test_duckdb_memory_database_is_never_turned_into_a_path() {
        // `normalize_sqlite_path` makes saved file targets absolute; the
        // in-memory database is not a file
        assert_eq!(
            Config::normalize_sqlite_path(":memory:").unwrap(),
            ":memory:"
        );
        let relative = Config::normalize_sqlite_path("warehouse.duckdb").unwrap();
        assert!(Path::new(&relative).is_absolute(), "{relative}");
    }

    #[rstest]
    fn test_recent_connection_reconstructs_docker_url_from_display_name() {
        let recent = RecentConnection {
            connection_url: "postgres://postgres@localhost:5432/postgres".to_string(),
            display_name: "postgres@localhost:5432/postgres (Docker: dev-postgres-1)".to_string(),
            timestamp: Utc::now(),
            database_type: DatabaseType::PostgreSQL,
            success: true,
            options: HashMap::new(),
        };

        assert_eq!(
            recent.reconstruct_connection_url().unwrap(),
            "docker://dev-postgres-1"
        );
    }

    // ==================== Named Queries Storage Tests ====================

    fn make_named_query(query: &str, scope: NamedQueryScope) -> NamedQuery {
        NamedQuery {
            query: query.to_string(),
            scope,
            created_at: chrono::Utc::now(),
            description: None,
        }
    }

    #[rstest]
    fn test_named_queries_generate_key() {
        assert_eq!(
            NamedQueriesStorage::generate_key("myquery", &NamedQueryScope::Global),
            "global::myquery"
        );
        assert_eq!(
            NamedQueriesStorage::generate_key(
                "pgquery",
                &NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL)
            ),
            "postgresql::pgquery"
        );
        assert_eq!(
            NamedQueriesStorage::generate_key(
                "myquery",
                &NamedQueryScope::DatabaseType(DatabaseType::MySQL)
            ),
            "mysql::myquery"
        );
        assert_eq!(
            NamedQueriesStorage::generate_key(
                "myquery",
                &NamedQueryScope::Session("localhost_5432_testdb_user".to_string())
            ),
            "session::localhost_5432_testdb_user::myquery"
        );
    }

    #[rstest]
    fn test_named_queries_insert_and_get() {
        let mut storage = NamedQueriesStorage::default();

        // Insert global query
        let query = make_named_query("SELECT 1", NamedQueryScope::Global);
        storage.insert("test", query);

        // Retrieve it
        let result = storage.get("test", &NamedQueryScope::Global);
        assert!(result.is_some());
        assert_eq!(result.unwrap().query, "SELECT 1");

        // Try to get with wrong scope
        let result = storage.get(
            "test",
            &NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL),
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_named_query_scope_precedence_and_lookup_order_agree() {
        let pg = DatabaseType::PostgreSQL;
        let mysql = DatabaseType::MySQL;
        let session = "PostgreSQL:localhost:5432:u:db";

        let order = NamedQueryScope::lookup_order(Some(&pg), Some(session));
        let ranks: Vec<Option<u8>> = order
            .iter()
            .map(|scope| scope.precedence_for(false, Some(&pg), Some(session)))
            .collect();
        assert_eq!(ranks, vec![Some(0), Some(1), Some(2)]);
        assert_eq!(
            NamedQueryScope::Global.precedence_for(true, Some(&pg), Some(session)),
            Some(3)
        );
        assert_eq!(
            NamedQueryScope::DatabaseType(mysql.clone()).precedence_for(
                false,
                Some(&pg),
                Some(session)
            ),
            None
        );
        assert_eq!(
            NamedQueryScope::Session("other".into()).precedence_for(
                false,
                Some(&pg),
                Some(session)
            ),
            None
        );

        #[derive(Debug)]
        struct Entry {
            name: &'static str,
            sql: &'static str,
            scope: NamedQueryScope,
            legacy: bool,
        }
        let entries = vec![
            Entry {
                name: "q",
                sql: "legacy",
                scope: NamedQueryScope::Global,
                legacy: true,
            },
            Entry {
                name: "q",
                sql: "global",
                scope: NamedQueryScope::Global,
                legacy: false,
            },
            Entry {
                name: "q",
                sql: "pg",
                scope: NamedQueryScope::DatabaseType(pg.clone()),
                legacy: false,
            },
            Entry {
                name: "q",
                sql: "session",
                scope: NamedQueryScope::Session(session.into()),
                legacy: false,
            },
            Entry {
                name: "mysql_only",
                sql: "mysql",
                scope: NamedQueryScope::DatabaseType(mysql.clone()),
                legacy: false,
            },
            Entry {
                name: "legacy_only",
                sql: "legacy_only",
                scope: NamedQueryScope::Global,
                legacy: true,
            },
        ];
        let pick = |db: Option<&DatabaseType>, sess: Option<&str>| -> Vec<(&str, &str)> {
            resolve_by_scope_precedence(&entries, |e| e.name, |e| (&e.scope, e.legacy), db, sess)
                .into_iter()
                .map(|e| (e.name, e.sql))
                .collect()
        };
        assert_eq!(
            pick(Some(&pg), Some(session)),
            vec![("q", "session"), ("legacy_only", "legacy_only")]
        );
        assert_eq!(
            pick(Some(&pg), None),
            vec![("q", "pg"), ("legacy_only", "legacy_only")]
        );
        assert_eq!(
            pick(Some(&mysql), None),
            vec![
                ("q", "global"),
                ("mysql_only", "mysql"),
                ("legacy_only", "legacy_only")
            ]
        );
        assert_eq!(
            pick(None, None),
            vec![("q", "global"), ("legacy_only", "legacy_only")]
        );
    }

    #[rstest]
    fn test_named_queries_insert_multiple_scopes() {
        let mut storage = NamedQueriesStorage::default();

        // Insert same name with different scopes
        storage.insert(
            "count",
            make_named_query(
                "SELECT COUNT(*) FROM pg_tables",
                NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL),
            ),
        );
        storage.insert(
            "count",
            make_named_query(
                "SELECT COUNT(*) FROM information_schema.tables",
                NamedQueryScope::DatabaseType(DatabaseType::MySQL),
            ),
        );
        storage.insert(
            "count",
            make_named_query("SELECT COUNT(*) FROM any_table", NamedQueryScope::Global),
        );

        // Each scope returns correct query
        assert_eq!(
            storage
                .get(
                    "count",
                    &NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL)
                )
                .unwrap()
                .query,
            "SELECT COUNT(*) FROM pg_tables"
        );
        assert_eq!(
            storage
                .get("count", &NamedQueryScope::DatabaseType(DatabaseType::MySQL))
                .unwrap()
                .query,
            "SELECT COUNT(*) FROM information_schema.tables"
        );
        assert_eq!(
            storage
                .get("count", &NamedQueryScope::Global)
                .unwrap()
                .query,
            "SELECT COUNT(*) FROM any_table"
        );
    }

    #[rstest]
    fn test_named_queries_find_by_name_priority() {
        let mut storage = NamedQueriesStorage::default();
        let session_id = "localhost_5432_testdb_user";

        // Insert at all three scopes
        storage.insert(
            "myquery",
            make_named_query("global version", NamedQueryScope::Global),
        );
        storage.insert(
            "myquery",
            make_named_query(
                "postgres version",
                NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL),
            ),
        );
        storage.insert(
            "myquery",
            make_named_query(
                "session version",
                NamedQueryScope::Session(session_id.to_string()),
            ),
        );

        // Session scope takes priority
        let result =
            storage.find_by_name("myquery", Some(&DatabaseType::PostgreSQL), Some(session_id));
        assert_eq!(result.unwrap().query, "session version");

        // Without session, database type takes priority
        let result = storage.find_by_name("myquery", Some(&DatabaseType::PostgreSQL), None);
        assert_eq!(result.unwrap().query, "postgres version");

        // Without session or db type, global is returned
        let result = storage.find_by_name("myquery", None, None);
        assert_eq!(result.unwrap().query, "global version");

        // Non-existent query returns None
        let result = storage.find_by_name("nonexistent", None, None);
        assert!(result.is_none());
    }

    #[rstest]
    fn test_named_queries_delete() {
        let mut storage = NamedQueriesStorage::default();

        storage.insert(
            "deleteme",
            make_named_query("SELECT 1", NamedQueryScope::Global),
        );
        assert!(storage.get("deleteme", &NamedQueryScope::Global).is_some());

        // Delete it
        let deleted = storage.delete_by_name_and_scope("deleteme", &NamedQueryScope::Global);
        assert!(deleted);
        assert!(storage.get("deleteme", &NamedQueryScope::Global).is_none());

        // Delete non-existent returns false
        let deleted = storage.delete_by_name_and_scope("deleteme", &NamedQueryScope::Global);
        assert!(!deleted);
    }

    #[rstest]
    fn test_named_queries_get_available_queries() {
        let mut storage = NamedQueriesStorage::default();
        let session_id = "localhost_5432_testdb_user";

        storage.insert(
            "global_q",
            make_named_query("SELECT 1", NamedQueryScope::Global),
        );
        storage.insert(
            "pg_q",
            make_named_query(
                "SELECT 2",
                NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL),
            ),
        );
        storage.insert(
            "mysql_q",
            make_named_query(
                "SELECT 3",
                NamedQueryScope::DatabaseType(DatabaseType::MySQL),
            ),
        );
        storage.insert(
            "session_q",
            make_named_query("SELECT 4", NamedQueryScope::Session(session_id.to_string())),
        );

        // PostgreSQL context: should see global + pg + session
        let available =
            storage.get_available_queries(Some(&DatabaseType::PostgreSQL), Some(session_id));
        let names: Vec<String> = available.iter().map(|(n, _)| n.clone()).collect();
        assert!(names.contains(&"global_q".to_string()));
        assert!(names.contains(&"pg_q".to_string()));
        assert!(names.contains(&"session_q".to_string()));
        assert!(!names.contains(&"mysql_q".to_string()));

        // No context: should only see global
        let available = storage.get_available_queries(None, None);
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].0, "global_q");
    }

    #[rstest]
    fn test_named_queries_overwrite() {
        let mut storage = NamedQueriesStorage::default();

        storage.insert(
            "myquery",
            make_named_query("SELECT 1", NamedQueryScope::Global),
        );
        assert_eq!(
            storage
                .get("myquery", &NamedQueryScope::Global)
                .unwrap()
                .query,
            "SELECT 1"
        );

        // Overwrite with new query
        storage.insert(
            "myquery",
            make_named_query("SELECT 2", NamedQueryScope::Global),
        );
        assert_eq!(
            storage
                .get("myquery", &NamedQueryScope::Global)
                .unwrap()
                .query,
            "SELECT 2"
        );

        // Only one entry should exist
        let count = storage
            .queries
            .keys()
            .filter(|k| k.contains("myquery"))
            .count();
        assert_eq!(count, 1);
    }

    #[rstest]
    fn test_named_queries_toml_roundtrip() {
        let mut storage = NamedQueriesStorage::default();

        storage.insert(
            "global_q",
            make_named_query("SELECT * FROM users", NamedQueryScope::Global),
        );
        storage.insert(
            "pg_q",
            make_named_query(
                "SELECT version()",
                NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL),
            ),
        );
        storage.insert(
            "session_q",
            make_named_query(
                "SELECT COUNT(*) FROM orders",
                NamedQueryScope::Session("my_session".to_string()),
            ),
        );

        // Serialize to TOML
        let toml_str = toml::to_string_pretty(&storage).unwrap();

        // Deserialize back
        let deserialized: NamedQueriesStorage = toml::from_str(&toml_str).unwrap();

        // Verify all queries round-tripped correctly
        assert_eq!(
            deserialized
                .get("global_q", &NamedQueryScope::Global)
                .unwrap()
                .query,
            "SELECT * FROM users"
        );
        assert_eq!(
            deserialized
                .get(
                    "pg_q",
                    &NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL)
                )
                .unwrap()
                .query,
            "SELECT version()"
        );
        assert_eq!(
            deserialized
                .get(
                    "session_q",
                    &NamedQueryScope::Session("my_session".to_string())
                )
                .unwrap()
                .query,
            "SELECT COUNT(*) FROM orders"
        );

        // Verify scopes were preserved
        assert_eq!(
            deserialized
                .get("global_q", &NamedQueryScope::Global)
                .unwrap()
                .scope,
            NamedQueryScope::Global
        );
        assert_eq!(
            deserialized
                .get(
                    "pg_q",
                    &NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL)
                )
                .unwrap()
                .scope,
            NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL)
        );
    }

    fn utc(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// A lease issued at 2030-01-01T00:00:00Z with `lease` seconds, judged
    /// `elapsed_ms` after the issue.
    fn lease_at(lease: u64, renewable: bool) -> (CachedVaultCredentials, DateTime<Utc>) {
        let issued = utc("2030-01-01T00:00:00Z");
        (
            CachedVaultCredentials {
                username: "v-reader".into(),
                password: "s3cret".into(),
                lease_id: "database/creds/reader/abc".into(),
                lease_duration: lease,
                issue_time: issued,
                expire_time: issued + chrono::Duration::seconds(lease as i64),
                renewable,
                mount_path: "database".into(),
                database_name: "orders".into(),
                role_name: "reader".into(),
            },
            issued,
        )
    }

    fn lease_config(min_ttl: u64, threshold: f64) -> Config {
        let mut config = get_test_config();
        config.vault_credential_cache_enabled = true;
        config.vault_cache_min_ttl_seconds = min_ttl;
        config.vault_cache_renewal_threshold = threshold;
        config
    }

    /// The one decision behind `\vc` and ordinary lookups, at fixed instants:
    /// minimum TTL and renewal-threshold boundaries (equality is usable), a
    /// fractional threshold, non-renewable leases, expiry and bad thresholds.
    #[rstest]
    #[case::above_threshold(1000, true, 250_001, 0.25, 0, VaultCacheStatus::Valid)]
    #[case::equal_to_threshold_is_usable(1000, true, 250_000, 0.25, 0, VaultCacheStatus::Valid)]
    #[case::below_threshold_is_due(1000, true, 249_999, 0.25, 0, VaultCacheStatus::ExpiringSoon)]
    #[case::non_renewable_is_never_due(1000, false, 100_000, 0.25, 0, VaultCacheStatus::Valid)]
    #[case::equal_to_min_ttl_is_usable(1000, false, 300_000, 0.25, 300, VaultCacheStatus::Valid)]
    #[case::just_below_min_ttl(1000, false, 299_000, 0.25, 300, VaultCacheStatus::ExpiringSoon)]
    #[case::fractional_threshold_is_not_zero(3, true, 1_000, 0.25, 0, VaultCacheStatus::Valid)]
    #[case::fractional_threshold_due(3, true, 500, 0.25, 0, VaultCacheStatus::ExpiringSoon)]
    #[case::nan_threshold_means_default(
        1000,
        true,
        249_000,
        f64::NAN,
        0,
        VaultCacheStatus::ExpiringSoon
    )]
    #[case::huge_threshold_means_default(1000, true, 251_000, 1e300, 0, VaultCacheStatus::Valid)]
    #[case::negative_threshold_means_default(1000, true, 249_000, -1.0, 0, VaultCacheStatus::ExpiringSoon)]
    fn test_vault_cache_status_boundaries(
        #[case] lease: u64,
        #[case] renewable: bool,
        #[case] remaining_ms: i64,
        #[case] threshold: f64,
        #[case] min_ttl: u64,
        #[case] expected: VaultCacheStatus,
    ) {
        let config = lease_config(min_ttl, threshold);
        let (credentials, _) = lease_at(lease, renewable);
        let now = credentials.expire_time - chrono::Duration::milliseconds(remaining_ms);
        assert_eq!(config.vault_cache_status_at(&credentials, now), expected);
    }

    #[test]
    fn test_vault_cache_expiry_never_underflows_or_extends() {
        let config = lease_config(0, 0.25);
        let (credentials, _) = lease_at(60, true);
        for now in [
            credentials.expire_time,
            credentials.expire_time + chrono::Duration::seconds(1),
            credentials.expire_time + chrono::Duration::days(36_500),
        ] {
            assert_eq!(
                config.vault_cache_status_at(&credentials, now),
                VaultCacheStatus::Expired
            );
            assert!(
                !config.vault_lease_due_for_renewal_at(&credentials, now),
                "expired is never due"
            );
        }

        // Records that are not trustworthy leases are never reusable
        let issued = credentials.issue_time;
        for broken in [
            CachedVaultCredentials {
                lease_id: " ".into(),
                ..credentials.clone()
            },
            CachedVaultCredentials {
                lease_duration: 0,
                ..credentials.clone()
            },
            // expires after the lease it came from allows
            CachedVaultCredentials {
                expire_time: issued + chrono::Duration::seconds(61),
                ..credentials.clone()
            },
            // expires before it was issued
            CachedVaultCredentials {
                expire_time: issued - chrono::Duration::seconds(1),
                ..credentials.clone()
            },
        ] {
            assert_eq!(
                config.vault_cache_status_at(&broken, issued),
                VaultCacheStatus::Expired
            );
        }
    }

    #[test]
    fn test_vault_cache_lookup_requires_enabled_and_valid_lease() {
        let mut config = lease_config(10, 0.25);
        let (credentials, issued) = lease_at(1000, true);
        let key = Config::vault_cache_key("database", "orders", "reader");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key, credentials);
        let hit = config.get_cached_vault_credentials_at("database", "orders", "reader", issued);
        assert!(hit.is_some());
        // Due for renewal: not reusable, even though unexpired
        let late = issued + chrono::Duration::seconds(800);
        assert!(
            config
                .get_cached_vault_credentials_at("database", "orders", "reader", late)
                .is_none()
        );
        assert!(config.vault_credentials_need_renewal_at("database", "orders", "reader", late));
        // Disabled: no hit and nothing due
        config.vault_credential_cache_enabled = false;
        assert!(
            config
                .get_cached_vault_credentials_at("database", "orders", "reader", issued)
                .is_none()
        );
        assert!(!config.vault_credentials_need_renewal_at("database", "orders", "reader", late));
    }

    fn encrypted_cache(toml: &str, token: &str) -> Vec<u8> {
        dbcrust_secrets::legacy::vault_encryption::encrypt_data_with_token(toml.as_bytes(), token)
            .unwrap()
    }

    const LEGACY_CACHE: &str = r#"
[cached_credentials."database/orders/reader"]
username = "v-reader"
password = "s3cret"
lease_id = "database/creds/reader/1700000000"
lease_duration = 3600
issue_time = "2030-01-01T00:00:00Z"
expire_time = "2030-01-01T01:00:00Z"
renewable = true
mount_path = "database"
database_name = "orders"
role_name = "reader"
"#;

    /// A cache written before `lease_format` kept its entries for listing but
    /// none of their (invented) lease claims, and a rewrite never promotes them.
    #[test]
    fn test_legacy_vault_cache_loses_its_synthetic_leases_and_stays_lost() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vault_credentials.enc");
        fs::write(&path, encrypted_cache(LEGACY_CACHE, "token-A")).unwrap();

        let storage = Config::load_vault_credentials_from(&path, Some("token-A"));
        assert!(!storage.is_locked());
        assert_eq!(storage.lease_format, VAULT_LEASE_FORMAT);
        let entry = &storage.cached_credentials["database/orders/reader"];
        assert_eq!(entry.username, "v-reader");
        assert_eq!(entry.password, "s3cret");
        assert!(entry.lease_id.is_empty() && entry.lease_duration == 0 && !entry.renewable);
        assert_eq!(entry.expire_time, entry.issue_time);

        let mut config = lease_config(0, 0.25);
        config.vault_credential_storage = storage;
        for now in [
            utc("2030-01-01T00:00:00Z"),
            utc("2030-01-01T00:30:00Z"),
            utc("2029-12-31T00:00:00Z"),
        ] {
            assert!(
                config
                    .get_cached_vault_credentials_at("database", "orders", "reader", now)
                    .is_none()
            );
        }

        // Rewritten and reread: still not a lease
        let rewritten = toml::to_string_pretty(&config.vault_credential_storage).unwrap();
        let reread = parse_vault_storage(rewritten.as_bytes()).unwrap().unwrap();
        config.vault_credential_storage = reread;
        assert_eq!(
            config.vault_credential_storage.lease_format,
            VAULT_LEASE_FORMAT
        );
        assert!(
            config
                .get_cached_vault_credentials_at(
                    "database",
                    "orders",
                    "reader",
                    utc("2030-01-01T00:00:00Z")
                )
                .is_none()
        );
        assert!(!config.vault_lease_due_for_renewal_at(
            &config.vault_credential_storage.cached_credentials["database/orders/reader"],
            utc("2030-01-01T00:00:00Z")
        ));
    }

    /// A cache that decrypts but cannot be used (newer format), or that is not
    /// a cache at all, is never deleted, never rewritten, and reported as
    /// locked with its reason.
    #[test]
    fn test_unreadable_vault_cache_is_kept_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vault_credentials.enc");

        let newer = encrypted_cache("lease_format = 2\n", "token-A");
        let malformed = encrypted_cache("this is = = not toml", "token-A");
        let too_short = b"short".to_vec();
        for (bytes, token, reason) in [
            (newer, "token-A", VaultCacheLock::NewerFormat),
            (malformed, "token-A", VaultCacheLock::Malformed),
            (too_short, "token-A", VaultCacheLock::Malformed),
        ] {
            fs::write(&path, &bytes).unwrap();
            let storage = Config::load_vault_credentials_from(&path, Some(token));
            assert_eq!(storage.lock_reason(), Some(reason));
            assert!(storage.cached_credentials.is_empty());
            assert_eq!(fs::read(&path).unwrap(), bytes, "the file is not touched");

            // ...and a locked cache refuses to be overwritten, even after Vault
            // accepted the token: only "another token" may start over
            let mut config = lease_config(0, 0.25);
            config.vault_credential_storage = storage;
            assert!(!config.start_fresh_vault_cache_after_token_change());
            let (credentials, _) = lease_at(1000, true);
            let error = config
                .cache_vault_credentials_with_token(
                    "database",
                    "orders",
                    "reader",
                    credentials,
                    token,
                )
                .unwrap_err();
            assert!(error.to_string().contains("left untouched"), "{error}");
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        // Absent file: an empty, unlocked cache
        fs::remove_file(&path).unwrap();
        assert!(!Config::load_vault_credentials_from(&path, Some("token-A")).is_locked());
    }

    /// A file that does not decrypt with the token we hold is "another token"
    /// (a new `vault login`). Reading keeps it; only after Vault accepted the
    /// token may a fresh cache replace it, and nothing is written before that.
    #[test]
    fn test_other_token_cache_is_kept_until_the_token_is_accepted() {
        // The write below goes to the (test-isolated) cache file of the config
        // directory, which the Vault client tests share
        let _guard = VAULT_CACHE_FILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path = Config::get_vault_credentials_path().unwrap();
        let old = encrypted_cache(LEGACY_CACHE, "token-A");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &old).unwrap();

        let storage = Config::load_vault_credentials_from(&path, Some("token-B"));
        assert_eq!(storage.lock_reason(), Some(VaultCacheLock::WrongToken));
        assert_eq!(fs::read(&path).unwrap(), old, "reading never touches it");

        // Locked until the caller says Vault accepted the token
        let mut config = lease_config(0, 0.25);
        config.vault_credential_storage = storage;
        let (credentials, _) = lease_at(1000, true);
        assert!(
            config
                .cache_vault_credentials_with_token(
                    "database",
                    "orders",
                    "reader",
                    credentials.clone(),
                    "token-B",
                )
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), old);

        assert!(config.start_fresh_vault_cache_after_token_change());
        assert!(!config.vault_cache_is_locked());
        assert_eq!(fs::read(&path).unwrap(), old, "still nothing written");
        config
            .cache_vault_credentials_with_token(
                "database",
                "orders",
                "reader",
                credentials,
                "token-B",
            )
            .unwrap();
        let fresh = Config::load_vault_credentials_from(&path, Some("token-B"));
        assert!(!fresh.is_locked());
        assert_eq!(fresh.cached_credentials.len(), 1);
        // The old token's file is gone for good
        assert!(Config::load_vault_credentials_from(&path, Some("token-A")).is_locked());
        let _ = fs::remove_file(&path);
    }

    // Helper to create a CachedVaultCredentials for testing
    fn make_test_vault_credential(
        mount_path: &str,
        database_name: &str,
        role_name: &str,
        ttl_seconds: i64,
        renewable: bool,
    ) -> CachedVaultCredentials {
        let now = chrono::Utc::now();
        CachedVaultCredentials {
            username: format!("v-token-{role_name}-test"),
            password: "s3cret".to_string(),
            lease_id: format!("{mount_path}/creds/{role_name}/lease-abc123"),
            lease_duration: ttl_seconds as u64,
            issue_time: now,
            expire_time: now + chrono::Duration::seconds(ttl_seconds),
            renewable,
            mount_path: mount_path.to_string(),
            database_name: database_name.to_string(),
            role_name: role_name.to_string(),
        }
    }

    #[rstest]
    fn test_vault_credential_storage_store_and_retrieve() {
        let mut config = get_test_config();
        config.vault_credential_cache_enabled = true;

        let cred = make_test_vault_credential("database", "mydb", "readonly", 3600, true);
        let key = Config::vault_cache_key("database", "mydb", "readonly");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key, cred);

        // Retrieve the credential through the public API
        let retrieved = config.get_cached_vault_credentials("database", "mydb", "readonly");
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.username, "v-token-readonly-test");
        assert_eq!(retrieved.password, "s3cret");
        assert_eq!(retrieved.mount_path, "database");
        assert_eq!(retrieved.database_name, "mydb");
        assert_eq!(retrieved.role_name, "readonly");
        assert_eq!(retrieved.lease_duration, 3600);
        assert!(retrieved.renewable);

        // Non-existent credential should return None
        let missing = config.get_cached_vault_credentials("database", "mydb", "nonexistent");
        assert!(missing.is_none());
    }

    #[rstest]
    fn test_vault_credential_storage_ttl_check() {
        let mut config = get_test_config();
        config.vault_credential_cache_enabled = true;
        // Renew when less than 25% of TTL remains
        config.vault_cache_renewal_threshold = 0.25;

        // Credential with 3600s TTL, issued now — plenty of time left, no renewal needed
        let cred_fresh = make_test_vault_credential("db", "mydb", "fresh_role", 3600, true);
        let key_fresh = Config::vault_cache_key("db", "mydb", "fresh_role");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key_fresh, cred_fresh);

        assert!(
            !config.vault_credentials_need_renewal("db", "mydb", "fresh_role"),
            "Fresh credential (100% TTL remaining) should NOT need renewal"
        );

        // Credential that expires very soon (10 seconds left on a 3600s lease) — needs renewal
        let now = chrono::Utc::now();
        let cred_expiring = CachedVaultCredentials {
            username: "v-token-expiring-test".to_string(),
            password: "s3cret".to_string(),
            lease_id: "db/creds/expiring_role/lease-xyz".to_string(),
            lease_duration: 3600,
            issue_time: now - chrono::Duration::seconds(3590),
            expire_time: now + chrono::Duration::seconds(10),
            renewable: true,
            mount_path: "db".to_string(),
            database_name: "mydb".to_string(),
            role_name: "expiring_role".to_string(),
        };
        let key_expiring = Config::vault_cache_key("db", "mydb", "expiring_role");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key_expiring, cred_expiring);

        assert!(
            config.vault_credentials_need_renewal("db", "mydb", "expiring_role"),
            "Credential with only 10s left on 3600s lease should need renewal"
        );

        // Non-renewable credential should never need renewal even if almost expired
        let cred_nonrenewable = CachedVaultCredentials {
            username: "v-token-nonrenewable-test".to_string(),
            password: "s3cret".to_string(),
            lease_id: "db/creds/nonrenew/lease-000".to_string(),
            lease_duration: 3600,
            issue_time: now - chrono::Duration::seconds(3590),
            expire_time: now + chrono::Duration::seconds(10),
            renewable: false,
            mount_path: "db".to_string(),
            database_name: "mydb".to_string(),
            role_name: "nonrenew".to_string(),
        };
        let key_nonrenew = Config::vault_cache_key("db", "mydb", "nonrenew");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key_nonrenew, cred_nonrenewable);

        assert!(
            !config.vault_credentials_need_renewal("db", "mydb", "nonrenew"),
            "Non-renewable credential should NOT need renewal"
        );
    }

    #[rstest]
    fn test_vault_credential_storage_cleanup_expired() {
        let mut config = get_test_config();
        config.vault_credential_cache_enabled = true;

        let now = chrono::Utc::now();

        // Insert an already-expired credential
        let expired_cred = CachedVaultCredentials {
            username: "v-token-expired-test".to_string(),
            password: "old_secret".to_string(),
            lease_id: "mount/creds/role_expired/lease-old".to_string(),
            lease_duration: 3600,
            issue_time: now - chrono::Duration::seconds(7200),
            expire_time: now - chrono::Duration::seconds(3600),
            renewable: true,
            mount_path: "mount".to_string(),
            database_name: "mydb".to_string(),
            role_name: "role_expired".to_string(),
        };
        let key_expired = Config::vault_cache_key("mount", "mydb", "role_expired");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key_expired, expired_cred);

        // Insert a valid (non-expired) credential
        let valid_cred = make_test_vault_credential("mount", "mydb", "role_valid", 3600, true);
        let key_valid = Config::vault_cache_key("mount", "mydb", "role_valid");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key_valid, valid_cred);

        assert_eq!(config.vault_credential_storage.cached_credentials.len(), 2);

        // Cleanup expired credentials
        let removed = config.cleanup_expired_vault_credentials();
        assert_eq!(
            removed, 1,
            "Should have removed exactly 1 expired credential"
        );
        assert_eq!(
            config.vault_credential_storage.cached_credentials.len(),
            1,
            "Should have 1 credential remaining"
        );

        // The valid credential should still be retrievable
        let remaining = config.get_cached_vault_credentials("mount", "mydb", "role_valid");
        assert!(
            remaining.is_some(),
            "Valid credential should survive cleanup"
        );

        // The expired one should be gone
        let gone = config.get_cached_vault_credentials("mount", "mydb", "role_expired");
        assert!(gone.is_none(), "Expired credential should be removed");
    }

    #[rstest]
    fn test_vault_credential_storage_list() {
        let mut config = get_test_config();
        config.vault_credential_cache_enabled = true;

        // Start empty
        assert!(
            config.list_cached_vault_credentials().is_empty(),
            "Should start with no cached credentials"
        );

        // Insert multiple credentials
        let cred1 = make_test_vault_credential("mount_a", "db1", "role1", 3600, true);
        let key1 = Config::vault_cache_key("mount_a", "db1", "role1");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key1.clone(), cred1);

        let cred2 = make_test_vault_credential("mount_b", "db2", "role2", 7200, false);
        let key2 = Config::vault_cache_key("mount_b", "db2", "role2");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key2.clone(), cred2);

        let cred3 = make_test_vault_credential("mount_a", "db1", "role3", 1800, true);
        let key3 = Config::vault_cache_key("mount_a", "db1", "role3");
        config
            .vault_credential_storage
            .cached_credentials
            .insert(key3.clone(), cred3);

        let listed = config.list_cached_vault_credentials();
        assert_eq!(listed.len(), 3, "Should list all 3 credentials");

        // Verify all keys are present
        let listed_keys: Vec<String> = listed.iter().map(|(k, _)| k.clone()).collect();
        assert!(listed_keys.contains(&key1));
        assert!(listed_keys.contains(&key2));
        assert!(listed_keys.contains(&key3));

        // Verify credential details are accessible
        for (key, cred) in &listed {
            if key == &key2 {
                assert_eq!(cred.database_name, "db2");
                assert_eq!(cred.lease_duration, 7200);
                assert!(!cred.renewable);
            }
        }
    }

    #[rstest]
    fn test_vault_credential_storage_clear() {
        let mut config = get_test_config();
        config.vault_credential_cache_enabled = true;

        // Insert several credentials
        for i in 0..5 {
            let cred = make_test_vault_credential(
                "mount",
                &format!("db{i}"),
                &format!("role{i}"),
                3600,
                true,
            );
            let key = Config::vault_cache_key("mount", &format!("db{i}"), &format!("role{i}"));
            config
                .vault_credential_storage
                .cached_credentials
                .insert(key, cred);
        }
        assert_eq!(
            config.vault_credential_storage.cached_credentials.len(),
            5,
            "Should have 5 credentials before clear"
        );

        // Clear all credentials directly on the storage (avoids file I/O)
        config.vault_credential_storage.cached_credentials.clear();

        assert!(
            config
                .vault_credential_storage
                .cached_credentials
                .is_empty(),
            "Should have no credentials after clear"
        );
        assert!(
            config.list_cached_vault_credentials().is_empty(),
            "list_cached_vault_credentials should return empty after clear"
        );

        // Verify retrieval returns None for previously stored credentials
        for i in 0..5 {
            let result = config.get_cached_vault_credentials(
                "mount",
                &format!("db{i}"),
                &format!("role{i}"),
            );
            assert!(
                result.is_none(),
                "Credential db{i}/role{i} should not be retrievable after clear"
            );
        }
    }

    const CANARY: &str = "Cnry-7f3a9";

    #[test]
    fn debug_output_of_credential_types_never_contains_a_password() {
        let options: HashMap<String, String> = [
            ("sslmode", "require"),
            ("password", CANARY),
            ("sslpassword", CANARY),
            ("password_command", CANARY),
            ("endpoint", "https://u:Cnry-7f3a9@h/x"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let tunnel = SSHTunnelConfig {
            enabled: true,
            ssh_host: "jump".to_string(),
            ssh_port: Some(22),
            ssh_username: Some("me".to_string()),
            ssh_password: Some(CANARY.to_string()),
            ssh_key_path: None,
        };
        let session = SavedSession {
            host: "h".to_string(),
            port: 5432,
            user: "u".to_string(),
            dbname: "db".to_string(),
            ssh_tunnel: Some(tunnel.clone()),
            database_type: DatabaseType::PostgreSQL,
            file_path: None,
            options: options.clone(),
            exact_path: false,
        };
        let recent = RecentConnection {
            connection_url: format!("postgres://u:{CANARY}@h/db?token={CANARY}"),
            display_name: "u@h/db".to_string(),
            timestamp: Utc::now(),
            database_type: DatabaseType::PostgreSQL,
            success: true,
            options: options.clone(),
        };
        let cached = CachedVaultCredentials {
            username: "v-user".to_string(),
            password: CANARY.to_string(),
            lease_id: "lease".to_string(),
            lease_duration: 60,
            issue_time: Utc::now(),
            expire_time: Utc::now(),
            renewable: true,
            mount_path: "database".to_string(),
            database_name: "db".to_string(),
            role_name: "role".to_string(),
        };
        let mut storage = VaultCredentialStorage::default();
        storage
            .cached_credentials
            .insert("database/db/role".to_string(), cached.clone());
        let info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("h".to_string()),
            port: Some(5432),
            username: Some("u".to_string()),
            password: Some(CANARY.to_string()),
            database: Some("db".to_string()),
            options,
            ..Default::default()
        };
        let docker_target = dbcrust_core::docker_target::DockerTarget::parse(&format!(
            "docker://u:{CANARY}@pg/db?sslpassword={CANARY}"
        ))
        .unwrap();
        #[cfg_attr(not(feature = "docker"), allow(unused_mut))]
        let mut printed = vec![
            ("SSHTunnelConfig", format!("{tunnel:?} {tunnel:#?}")),
            ("SavedSession", format!("{session:?} {session:#?}")),
            ("RecentConnection", format!("{recent:?} {recent:#?}")),
            ("CachedVaultCredentials", format!("{cached:?} {cached:#?}")),
            ("VaultCredentialStorage", format!("{storage:?}")),
            ("ConnectionInfo", format!("{info:?} {info:#?}")),
            (
                "DockerTarget",
                format!("{docker_target:?} {docker_target:#?}"),
            ),
        ];
        #[cfg(feature = "docker")]
        {
            let docker_connection = dbcrust_docker::docker::DockerDatabaseConnection {
                container_name: "pg".to_string(),
                database_type: DatabaseType::PostgreSQL,
                host: "127.0.0.1".to_string(),
                port: 5432,
                username: Some("u".to_string()),
                password: Some(CANARY.to_string()),
                database_name: None,
            };
            printed.push(("DockerDatabaseConnection", format!("{docker_connection:?}")));
        }
        for (name, shown) in printed {
            assert!(!shown.contains(CANARY), "{name} leaks: {shown}");
        }
        // Passwords print as Some("***"), absence as None
        assert!(format!("{tunnel:?}").contains(r#"ssh_password: Some("***")"#));
        assert!(format!("{info:?}").contains(r#"password: Some("***")"#));
        let no_password = ConnectionInfo {
            password: None,
            ..info
        };
        assert!(format!("{no_password:?}").contains("password: None"));
        // …and what is not secret is still there
        assert!(format!("{session:?}").contains("sslmode"));
    }

    #[test]
    fn recent_and_session_saves_never_persist_a_password() {
        // Tests run against an isolated config dir (never the real one)
        let mut config = get_test_config();
        config
            .add_recent_connection(
                format!(
                    "postgres://u:{CANARY}@h:5432/db?sslmode=require&password={CANARY}&application_name=app"
                ),
                format!("u:{CANARY}@h:5432/db"),
                DatabaseType::PostgreSQL,
                true,
            )
            .unwrap();
        let options: HashMap<String, String> = [
            ("vault_role", "ro"),
            ("token", CANARY),
            ("sslpassword", CANARY),
            ("password_command", "pass show db"),
            ("endpoint", &format!("https://u:{CANARY}@h/x")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        config
            .add_recent_connection_with_options(
                format!("mysql://u:{CANARY}@h:3306/db?secret={CANARY}"),
                DatabaseType::MySQL,
                true,
                options.clone(),
            )
            .unwrap();
        let info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("h".to_string()),
            port: Some(5432),
            username: Some("u".to_string()),
            password: Some(CANARY.to_string()),
            database: Some("db".to_string()),
            options,
            ..Default::default()
        };
        config
            .save_session_from_connection_info("canary", &info)
            .unwrap();
        // A session handed in with an SSH password is stripped on write too
        config.saved_sessions_storage.sessions.insert(
            "tunnel".to_string(),
            SavedSession {
                host: "h".to_string(),
                port: 5432,
                user: "u".to_string(),
                dbname: "db".to_string(),
                ssh_tunnel: Some(SSHTunnelConfig {
                    enabled: true,
                    ssh_host: "jump".to_string(),
                    ssh_password: Some(CANARY.to_string()),
                    ..Default::default()
                }),
                database_type: DatabaseType::PostgreSQL,
                file_path: None,
                options: HashMap::new(),
                exact_path: false,
            },
        );

        let recent_toml = config.recent_connections_toml().unwrap();
        let sessions_toml = config.saved_sessions_toml().unwrap();
        for (name, content) in [
            ("recent.toml", &recent_toml),
            ("sessions.toml", &sessions_toml),
        ] {
            assert!(
                !content.contains(CANARY),
                "{name} stores the canary:\n{content}"
            );
        }
        // Non-secret data and the password command survive
        assert!(recent_toml.contains("sslmode=require"), "{recent_toml}");
        assert!(
            recent_toml.contains("application_name=app"),
            "{recent_toml}"
        );
        assert!(recent_toml.contains("pass show db"), "{recent_toml}");
        assert!(sessions_toml.contains("vault_role"), "{sessions_toml}");
        assert!(sessions_toml.contains("pass show db"), "{sessions_toml}");
        // In-memory entries are scrubbed too
        for recent in config.get_recent_connections() {
            assert!(!recent.connection_url.contains(CANARY));
            assert!(!recent.options.contains_key("token"));
        }
        let session = config.get_session("canary").unwrap();
        assert!(!session.options.contains_key("sslpassword"));
    }

    /// A config written by a full build must load in a slim one: `[ai]` and
    /// sessions for engines the build leaves out keep parsing (the engines are
    /// `DatabaseType` variants in every build).
    #[test]
    fn test_config_with_ai_and_disabled_engines_parses_in_every_build() {
        let config: Config =
            toml::from_str("[ai]\nenabled = true\nprovider = \"openai\"\nmodel = \"gpt-5\"\n")
                .expect("[ai] section");
        assert!(config.ai.enabled);
        assert_eq!(config.ai.provider, "openai");

        #[derive(serde::Deserialize)]
        struct Row {
            database_type: DatabaseType,
        }
        for (name, expected) in [
            ("MongoDB", DatabaseType::MongoDB),
            ("ClickHouse", DatabaseType::ClickHouse),
            ("Elasticsearch", DatabaseType::Elasticsearch),
            ("WhiteDragon", DatabaseType::WhiteDragon),
            ("Redis", DatabaseType::Redis),
            ("SqlServer", DatabaseType::SqlServer),
            ("Redshift", DatabaseType::Redshift),
            ("LibSql", DatabaseType::LibSql),
            ("Parquet", DatabaseType::Parquet),
            ("DuckDB", DatabaseType::DuckDB),
        ] {
            let row: Row = toml::from_str(&format!("database_type = \"{name}\"")).unwrap();
            assert_eq!(row.database_type, expected);
        }
    }

    #[test]
    fn test_complete_vault_url_rebuilds_from_metadata() {
        let with_role = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            options: HashMap::from([
                ("vault_mount".to_string(), "database".to_string()),
                ("vault_database".to_string(), "orders".to_string()),
                ("vault_role".to_string(), "ro".to_string()),
            ]),
            ..Default::default()
        };
        assert_eq!(
            complete_vault_url(&with_role, "vault://database"),
            "vault://ro@database/orders"
        );

        let empty_role = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            options: HashMap::from([
                ("vault_mount".to_string(), "database".to_string()),
                ("vault_database".to_string(), "orders".to_string()),
                ("vault_role".to_string(), String::new()),
            ]),
            ..Default::default()
        };
        assert_eq!(
            complete_vault_url(&empty_role, "vault://database"),
            "vault://database/orders"
        );

        let missing = ConnectionInfo::default();
        assert_eq!(
            complete_vault_url(&missing, "vault://fallback"),
            "vault://fallback"
        );
    }

    #[test]
    fn test_record_connection_handles_vault_docker_and_standard_uniformly() {
        let mut config = Config::default();

        // Vault: rebuilt URL + preserved options (including sslmode)
        let vault_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            options: HashMap::from([
                ("vault_mount".to_string(), "db".to_string()),
                ("vault_database".to_string(), "app".to_string()),
                ("vault_role".to_string(), "reader".to_string()),
                ("sslmode".to_string(), "verify-full".to_string()),
            ]),
            ..Default::default()
        };
        config
            .record_connection("vault://db", DatabaseType::PostgreSQL, Some(&vault_info))
            .unwrap();
        let vault_recent = &config.get_recent_connections()[0];
        assert_eq!(vault_recent.connection_url, "vault://reader@db/app");
        assert_eq!(
            vault_recent.options.get("sslmode").map(String::as_str),
            Some("verify-full")
        );

        // Docker: canonical docker:// URL (no password, no relay port) + display name
        let docker_info = ConnectionInfo {
            database_type: DatabaseType::PostgreSQL,
            host: Some("127.0.0.1".to_string()),
            port: Some(54321),
            username: Some("app".to_string()),
            password: Some("secret-pw".to_string()),
            database: Some("analytics".to_string()),
            docker_container: Some("pg-dev".to_string()),
            options: HashMap::from([("sslmode".to_string(), "require".to_string())]),
            ..Default::default()
        };
        config
            .record_connection(
                "docker://app:secret-pw@pg-dev",
                DatabaseType::PostgreSQL,
                Some(&docker_info),
            )
            .unwrap();
        let docker_recent = &config.get_recent_connections()[0];
        assert_eq!(
            docker_recent.connection_url,
            "docker://app@pg-dev/analytics?sslmode=require"
        );
        assert_eq!(
            docker_recent.display_name,
            "app@pg-dev/analytics (Docker: pg-dev)"
        );
        assert!(!docker_recent.connection_url.contains("secret-pw"));
        assert!(!docker_recent.connection_url.contains("54321"));

        // Standard URL without ConnectionInfo: password scrubbed
        config
            .record_connection(
                "postgres://alice:hunter2@db.example.com:5432/shop",
                DatabaseType::PostgreSQL,
                None,
            )
            .unwrap();
        let pg_recent = &config.get_recent_connections()[0];
        assert!(!pg_recent.connection_url.contains("hunter2"));
        assert_eq!(
            pg_recent.connection_url,
            "postgres://alice@db.example.com:5432/shop"
        );
    }
}
