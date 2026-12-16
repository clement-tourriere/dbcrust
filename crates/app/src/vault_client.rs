use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::process::Stdio;

use futures_util::stream::{FuturesUnordered, StreamExt};
use regex::Regex;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Deserializer};
use thiserror::Error;
use url::Url;

use tracing::debug;

// Parse a vault:// URL and extract vault parameters
// Format: vault://<role_name>@<mount_path:database>/<vault_db_name>
// All components are optional:
// - If role_name is not specified, user will be prompted to select one
// - If mount_path is not specified, defaults to "database"
// - If vault_db_name is not specified, user will be prompted to select one
pub fn parse_vault_url(url_str: &str) -> Option<(Option<String>, String, Option<String>)> {
    if !url_str.starts_with("vault://") {
        return None;
    }

    // Remove the protocol prefix
    let url_without_prefix = &url_str["vault://".len()..];

    // Extract role_name and mount_path from the user/host part
    let (user_host_part, db_part) = match url_without_prefix.find('/') {
        Some(idx) => (
            &url_without_prefix[..idx],
            Some(&url_without_prefix[idx + 1..]),
        ),
        None => (url_without_prefix, None),
    };

    // Parse the user/host part: <role_name>@<mount_path>
    let (role_name, mount_path) = {
        if let Some(at_pos) = user_host_part.find('@') {
            let role = &user_host_part[..at_pos];
            let mount = &user_host_part[at_pos + 1..];

            (
                if role.is_empty() {
                    None
                } else {
                    Some(role.to_string())
                },
                if mount.is_empty() {
                    "database".to_string()
                } else {
                    mount.to_string()
                },
            )
        } else {
            (
                None, // No role specified
                if user_host_part.is_empty() {
                    "database".to_string()
                } else {
                    user_host_part.to_string()
                },
            )
        }
    };

    // Extract vault_db_name from the path part
    let vault_db_name = db_part.map(|s| s.to_string()).filter(|s| !s.is_empty());

    Some((role_name, mount_path, vault_db_name))
}

#[derive(Error, Debug)]
pub enum VaultError {
    #[error("Vault address not set (explicit override or VAULT_ADDR environment variable)")]
    AddressError,
    #[error(
        "Vault token not found. Set VAULT_TOKEN environment variable or place token in ~/.vault-token"
    )]
    TokenError,
    #[error("Failed to read token file ~/.vault-token: {0}")]
    TokenFileError(String),
    #[error("Vault API error: {}", dbcrust_core::password_sanitizer::redact_text(.0))]
    ApiError(String),
    #[error("Connection URL parsing error: {0}")]
    UrlParseError(#[from] url::ParseError),
    #[error("Database configuration '{0}' not found or not accessible at {1}/config/{0}")]
    DbConfigNotFound(String, String),
    #[error(
        "Role '{0}' not found or not allowed for database configuration '{1}' (path: {2}/creds/{0})"
    )]
    RoleNotFound(String, String, String),
    #[error("No roles available for database configuration: {0}")]
    NoRolesAvailable(String),
    #[error("Missing 'connection_url' in Vault database configuration for '{0}'")]
    MissingConnectionUrl(String),
    #[error(
        "Failed to parse Vault connection URL template: {}",
        dbcrust_core::password_sanitizer::redact_text(.0)
    )]
    InvalidConnectionUrl(String),
    #[error("HTTP request error: {0}")]
    RequestError(#[from] reqwest::Error),
    #[error("JSON parsing error: {0}")]
    JsonError(#[from] serde_json::Error),
    #[error("Vault credential process failed: {}", dbcrust_core::password_sanitizer::redact_text(.0))]
    CredentialProcessError(String),
}

/// Resolved Vault authentication material for one connection attempt.
///
/// The token is deliberately omitted from `Debug`; callers should pass this
/// value directly to the Vault client rather than publishing it through the
/// process environment.
#[derive(Clone)]
pub struct VaultAuth {
    addr: String,
    token: String,
}

impl std::fmt::Debug for VaultAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultAuth")
            .field("addr", &self.addr)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl VaultAuth {
    pub fn new(addr: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            token: token.into(),
        }
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }
}

#[derive(Deserialize)]
struct VaultCredentialProcessOutput {
    #[serde(alias = "Token", alias = "vault_token", alias = "VAULT_TOKEN")]
    token: String,
    #[serde(
        default,
        alias = "address",
        alias = "addr",
        alias = "VaultAddr",
        alias = "VAULT_ADDR"
    )]
    vault_addr: Option<String>,
}

#[derive(Deserialize)]
pub struct VaultDbConfigConnectionDetails {
    pub connection_url: Option<String>,
}

// The connection URL template may embed a static password
impl std::fmt::Debug for VaultDbConfigConnectionDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultDbConfigConnectionDetails")
            .field(
                "connection_url",
                &self
                    .connection_url
                    .as_deref()
                    .map(dbcrust_core::password_sanitizer::redact_url),
            )
            .finish()
    }
}

fn deserialize_allowed_roles<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum AllowedRolesField {
        Roles(Vec<String>),
        Csv(String),
    }

    let parsed = Option::<AllowedRolesField>::deserialize(deserializer)?;

    let roles = match parsed {
        Some(AllowedRolesField::Roles(roles)) => roles,
        Some(AllowedRolesField::Csv(csv)) => csv
            .split(',')
            .map(str::trim)
            .filter(|role| !role.is_empty())
            .map(|role| role.to_string())
            .collect(),
        None => Vec::new(),
    };

    if roles.is_empty() {
        Ok(None)
    } else {
        Ok(Some(roles))
    }
}

#[derive(Deserialize, Debug)]
pub struct VaultDbConfigData {
    pub connection_details: VaultDbConfigConnectionDetails,
    #[serde(default, deserialize_with = "deserialize_allowed_roles")]
    pub allowed_roles: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct VaultDynamicCredentialsData {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for VaultDynamicCredentialsData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultDynamicCredentialsData")
            .field("username", &self.username)
            .field("password", &"***")
            .finish()
    }
}

/// The lease Vault attached to dynamic credentials. Every field is optional on
/// the wire: absent or null means "not told", never a made-up value.
#[derive(Deserialize)]
struct VaultDynamicReadResponse {
    data: VaultDynamicCredentialsData,
    #[serde(default)]
    lease_id: Option<String>,
    #[serde(default)]
    lease_duration: Option<u64>,
    #[serde(default)]
    renewable: Option<bool>,
}

/// Dynamic credentials with exactly the lease metadata the server returned.
pub(crate) struct DynamicLease {
    credentials: VaultDynamicCredentialsData,
    /// Empty when Vault sent none.
    lease_id: String,
    /// Seconds; 0 when Vault sent none.
    lease_duration: u64,
    /// `false` when Vault sent none.
    renewable: bool,
}

impl DynamicLease {
    fn info(&self) -> VaultLeaseInfo {
        VaultLeaseInfo {
            lease_id: self.lease_id.clone(),
            lease_duration: self.lease_duration,
            renewable: self.renewable,
        }
    }
}

#[derive(Deserialize, Debug)]
struct VaultListResponse {
    pub data: VaultListData,
}

#[derive(Deserialize, Debug)]
struct VaultListData {
    pub keys: Vec<String>,
}

#[derive(Deserialize, Debug)]
struct VaultReadResponse<T> {
    pub data: T,
}

#[derive(Deserialize, Debug)]
pub struct VaultResultantAclData {
    pub exact_paths: std::collections::HashMap<String, VaultPathCapabilities>,
    pub glob_paths: std::collections::HashMap<String, VaultPathCapabilities>,
}

#[derive(Deserialize, Debug)]
pub struct VaultPathCapabilities {
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DetectedVaultAddr {
    pub addr: String,
    pub source: String,
}

pub fn detect_vault_addr() -> Option<DetectedVaultAddr> {
    env::var("VAULT_ADDR")
        .ok()
        .map(|vault_addr| vault_addr.trim().to_string())
        .filter(|vault_addr| !vault_addr.is_empty())
        .map(|addr| DetectedVaultAddr {
            addr,
            source: "process environment (VAULT_ADDR)".to_string(),
        })
}

pub fn get_vault_addr_with_override(
    vault_addr_override: Option<&str>,
) -> Result<String, VaultError> {
    if let Some(override_addr) = vault_addr_override.map(str::trim)
        && !override_addr.is_empty()
    {
        return Ok(override_addr.to_string());
    }

    detect_vault_addr()
        .map(|detected| detected.addr)
        .ok_or(VaultError::AddressError)
}

pub fn get_vault_addr() -> Result<String, VaultError> {
    get_vault_addr_with_override(None)
}

fn vault_token_from_environment() -> Option<String> {
    env::var("VAULT_TOKEN")
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

fn vault_token_from_file() -> Result<String, VaultError> {
    let token_path = dirs::home_dir()
        .ok_or_else(|| VaultError::TokenFileError("Home directory not found".to_string()))?
        .join(".vault-token");

    let token = fs::read_to_string(token_path)
        .map_err(|e| VaultError::TokenFileError(format!("{e}")))?
        .trim()
        .to_string();
    if token.is_empty() {
        return Err(VaultError::TokenError);
    }
    Ok(token)
}

pub fn get_vault_token() -> Result<String, VaultError> {
    vault_token_from_environment().map_or_else(vault_token_from_file, Ok)
}

fn parse_credential_process_output(output: &str) -> Result<(String, Option<String>), VaultError> {
    let output = output.trim();
    if output.is_empty() {
        return Err(VaultError::CredentialProcessError(
            "command produced no output".to_string(),
        ));
    }

    if output.starts_with('{') {
        let credentials: VaultCredentialProcessOutput =
            serde_json::from_str(output).map_err(|e| {
                VaultError::CredentialProcessError(format!("command returned invalid JSON: {e}"))
            })?;
        let token = credentials.token.trim().to_string();
        if token.is_empty() {
            return Err(VaultError::CredentialProcessError(
                "JSON response contains an empty token".to_string(),
            ));
        }
        let addr = credentials
            .vault_addr
            .map(|addr| addr.trim().to_string())
            .filter(|addr| !addr.is_empty());
        return Ok((token, addr));
    }

    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let dotenv_output = lines
        .iter()
        .any(|line| line.starts_with("VAULT_TOKEN=") || line.starts_with("VAULT_ADDR="));
    if dotenv_output {
        let mut dotenv_token = None;
        let mut dotenv_addr = None;
        for line in &lines {
            if let Some(value) = line.strip_prefix("VAULT_TOKEN=") {
                dotenv_token = Some(value.trim().to_string());
            } else if let Some(value) = line.strip_prefix("VAULT_ADDR=") {
                dotenv_addr = Some(value.trim().to_string());
            } else {
                return Err(VaultError::CredentialProcessError(
                    "dotenv output may contain only VAULT_TOKEN and VAULT_ADDR".to_string(),
                ));
            }
        }
        let token = dotenv_token
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                VaultError::CredentialProcessError(
                    "command output is missing VAULT_TOKEN".to_string(),
                )
            })?;
        return Ok((token, dotenv_addr.filter(|addr| !addr.is_empty())));
    }

    if lines.len() != 1 {
        return Err(VaultError::CredentialProcessError(
            "plain-token output must contain exactly one line".to_string(),
        ));
    }
    Ok((lines[0].to_string(), None))
}

async fn run_credential_process(command_str: &str) -> Result<(String, Option<String>), VaultError> {
    let command_str = command_str.trim();
    if command_str.is_empty() {
        return Err(VaultError::CredentialProcessError(
            "command is empty".to_string(),
        ));
    }

    let mut command = if cfg!(target_os = "windows") {
        let mut command = tokio::process::Command::new("cmd");
        command.args(["/C", command_str]);
        crate::process::suppress_console_window_tokio(&mut command);
        command
    } else {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", command_str]);
        command
    };
    let output = command
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .stdout(Stdio::piped())
        .output()
        .await
        .map_err(|e| {
            VaultError::CredentialProcessError(format!("failed to execute command: {e}"))
        })?;

    if !output.status.success() {
        return Err(VaultError::CredentialProcessError(format!(
            "command exited with status {}",
            output.status.code().unwrap_or(-1)
        )));
    }

    let stdout = String::from_utf8(output.stdout).map_err(|_| {
        VaultError::CredentialProcessError("command output is not valid UTF-8".to_string())
    })?;
    parse_credential_process_output(&stdout)
}

fn resolve_vault_addr(
    vault_addr_override: Option<&str>,
    process_addr: Option<&str>,
) -> Result<String, VaultError> {
    if let Some(addr) = vault_addr_override
        .map(str::trim)
        .filter(|addr| !addr.is_empty())
    {
        return Ok(addr.to_string());
    }
    if let Some(addr) = process_addr.map(str::trim).filter(|addr| !addr.is_empty()) {
        return Ok(addr.to_string());
    }
    get_vault_addr_with_override(None)
}

/// Resolve Vault authentication lazily.
///
/// An explicit `VAULT_TOKEN` wins. If none is present and a credential process
/// is configured, DBCrust executes it and accepts either a plain token, JSON
/// (`{"token":"…","vault_addr":"…"}`), or `VAULT_TOKEN=`/`VAULT_ADDR=`
/// lines. The legacy `~/.vault-token` file is the final fallback.
pub async fn resolve_vault_auth(
    vault_addr_override: Option<&str>,
    credential_process: Option<&str>,
) -> Result<VaultAuth, VaultError> {
    if let Some(token) = vault_token_from_environment() {
        return Ok(VaultAuth {
            addr: resolve_vault_addr(vault_addr_override, None)?,
            token,
        });
    }

    if let Some(process) = credential_process
        .map(str::trim)
        .filter(|process| !process.is_empty())
    {
        let (token, process_addr) = run_credential_process(process).await?;
        return Ok(VaultAuth {
            addr: resolve_vault_addr(vault_addr_override, process_addr.as_deref())?,
            token,
        });
    }

    Ok(VaultAuth {
        addr: resolve_vault_addr(vault_addr_override, None)?,
        token: vault_token_from_file()?,
    })
}

fn create_vault_client_with_auth(
    auth: &VaultAuth,
) -> Result<(reqwest::Client, String), VaultError> {
    let mut headers = HeaderMap::new();
    let header_value = auth
        .token
        .parse()
        .map_err(|e| VaultError::ApiError(format!("Invalid token header value: {e}")))?;
    headers.insert("X-Vault-Token", header_value);

    let client = reqwest::Client::builder()
        .default_headers(headers)
        .build()?;

    Ok((client, auth.addr.clone()))
}

// Create an HTTP client from the legacy ambient token sources.
async fn create_vault_client_with_addr(
    vault_addr_override: Option<&str>,
) -> Result<(reqwest::Client, String), VaultError> {
    let auth = resolve_vault_auth(vault_addr_override, None).await?;
    create_vault_client_with_auth(&auth)
}

async fn create_vault_client() -> Result<(reqwest::Client, String), VaultError> {
    create_vault_client_with_addr(None).await
}

pub async fn list_vault_databases(mount_path: &str) -> Result<Vec<String>, VaultError> {
    list_vault_databases_with_addr(mount_path, None).await
}

pub async fn list_vault_databases_with_addr(
    mount_path: &str,
    vault_addr_override: Option<&str>,
) -> Result<Vec<String>, VaultError> {
    let auth = resolve_vault_auth(vault_addr_override, None).await?;
    list_vault_databases_with_auth(mount_path, &auth).await
}

pub async fn list_vault_databases_with_auth(
    mount_path: &str,
    auth: &VaultAuth,
) -> Result<Vec<String>, VaultError> {
    let (client, vault_addr) = create_vault_client_with_auth(auth)?;
    let list_path = format!("{vault_addr}/v1/{mount_path}/config?list=true");

    let response = client.get(&list_path).send().await?;

    if !response.status().is_success() {
        let status = response.status();
        let error_text = response.text().await?;

        if status.as_u16() == 404 {
            return Err(VaultError::ApiError(format!(
                "Path {mount_path}/config not found (404). Ensure DB secrets engine is mounted at '{mount_path}' and that your token can list it."
            )));
        } else if status.as_u16() == 403 {
            return Err(VaultError::ApiError(format!(
                "Vault API error (403 Forbidden): {error_text}"
            )));
        }

        return Err(VaultError::ApiError(format!(
            "Vault API error ({status}): {error_text}"
        )));
    }

    let list_response: VaultListResponse = response.json().await?;
    Ok(list_response.data.keys)
}

async fn fetch_vault_database_config(
    client: &reqwest::Client,
    vault_addr: &str,
    mount_path: &str,
    db_config_name: &str,
) -> Result<VaultDbConfigData, VaultError> {
    let path = format!("{vault_addr}/v1/{mount_path}/config/{db_config_name}");

    let response = client.get(&path).send().await?;

    if !response.status().is_success() {
        let status = response.status();
        if status.as_u16() == 404 {
            return Err(VaultError::DbConfigNotFound(
                db_config_name.to_string(),
                mount_path.to_string(),
            ));
        }
        let error_text = response.text().await?;
        return Err(VaultError::ApiError(format!(
            "Vault API error ({status}): {error_text}"
        )));
    }

    let config_response: VaultReadResponse<VaultDbConfigData> = response.json().await?;
    Ok(config_response.data)
}

fn role_creds_path(mount_path: &str, role_name: &str) -> String {
    format!("{mount_path}/creds/{role_name}")
}

fn parse_capabilities_value(value: &serde_json::Value) -> Vec<String> {
    if let Some(array) = value.as_array() {
        return array
            .iter()
            .filter_map(|entry| entry.as_str().map(|entry| entry.to_string()))
            .collect();
    }

    if let Some(object) = value.as_object()
        && let Some(capabilities) = object.get("capabilities")
    {
        return parse_capabilities_value(capabilities);
    }

    Vec::new()
}

fn has_read_access(capabilities: &[String]) -> bool {
    capabilities
        .iter()
        .any(|capability| capability == "read" || capability == "root")
}

async fn get_capabilities_for_paths(
    client: &reqwest::Client,
    vault_addr: &str,
    paths: &[String],
) -> Result<HashMap<String, Vec<String>>, VaultError> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }

    let response = client
        .post(format!("{vault_addr}/v1/sys/capabilities-self"))
        .json(&serde_json::json!({ "paths": paths }))
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status();
        let error_text = response.text().await?;
        return Err(VaultError::ApiError(format!(
            "Failed to retrieve path capabilities ({status}): {error_text}"
        )));
    }

    let payload: serde_json::Value = response.json().await?;
    let data = payload
        .get("data")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let mut capabilities_by_path = HashMap::new();

    if paths.len() == 1 {
        if let Some(capabilities) = data.get("capabilities") {
            capabilities_by_path.insert(paths[0].clone(), parse_capabilities_value(capabilities));
            return Ok(capabilities_by_path);
        }
    }

    if let Some(object) = data.as_object() {
        for path in paths {
            let capabilities = object
                .get(path)
                .map(parse_capabilities_value)
                .unwrap_or_default();
            capabilities_by_path.insert(path.clone(), capabilities);
        }
    }

    Ok(capabilities_by_path)
}

pub async fn get_vault_database_config(
    mount_path: &str,
    db_config_name: &str,
) -> Result<VaultDbConfigData, VaultError> {
    get_vault_database_config_with_addr(mount_path, db_config_name, None).await
}

pub async fn get_vault_database_config_with_addr(
    mount_path: &str,
    db_config_name: &str,
    vault_addr_override: Option<&str>,
) -> Result<VaultDbConfigData, VaultError> {
    let auth = resolve_vault_auth(vault_addr_override, None).await?;
    get_vault_database_config_with_auth(mount_path, db_config_name, &auth).await
}

pub async fn get_vault_database_config_with_auth(
    mount_path: &str,
    db_config_name: &str,
    auth: &VaultAuth,
) -> Result<VaultDbConfigData, VaultError> {
    let (client, vault_addr) = create_vault_client_with_auth(auth)?;
    fetch_vault_database_config(&client, &vault_addr, mount_path, db_config_name).await
}

pub async fn get_dynamic_credentials(
    mount_path: &str,
    db_config_name: &str,
    role_name: &str,
) -> Result<VaultDynamicCredentialsData, VaultError> {
    let (client, vault_addr) = create_vault_client().await?;
    // The correct path format is just: {mount_path}/creds/{role_name}
    // The db_config_name is not part of the credentials path
    let path = format!("{vault_addr}/v1/{mount_path}/creds/{role_name}");

    let response = client.get(&path).send().await?;

    if !response.status().is_success() {
        let status = response.status();
        if status.as_u16() == 404 {
            return Err(VaultError::RoleNotFound(
                role_name.to_string(),
                db_config_name.to_string(),
                mount_path.to_string(),
            ));
        }
        let error_text = response.text().await?;
        return Err(VaultError::ApiError(format!(
            "Vault API error ({status}): {error_text}"
        )));
    }

    let creds_response: VaultReadResponse<VaultDynamicCredentialsData> = response.json().await?;
    Ok(creds_response.data)
}

/// Get dynamic credentials with caching support
/// Returns (credentials, lease_info) where lease_info contains lease_id, duration, etc.
pub async fn get_dynamic_credentials_with_caching(
    mount_path: &str,
    db_config_name: &str,
    role_name: &str,
    config: &mut crate::config::Config,
) -> Result<(VaultDynamicCredentialsData, VaultLeaseInfo), VaultError> {
    get_dynamic_credentials_with_caching_with_addr(
        mount_path,
        db_config_name,
        role_name,
        config,
        None,
    )
    .await
}

pub async fn get_dynamic_credentials_with_caching_with_addr(
    mount_path: &str,
    db_config_name: &str,
    role_name: &str,
    config: &mut crate::config::Config,
    vault_addr_override: Option<&str>,
) -> Result<(VaultDynamicCredentialsData, VaultLeaseInfo), VaultError> {
    let auth = resolve_vault_auth(vault_addr_override, None).await?;
    get_dynamic_credentials_with_caching_with_auth(
        mount_path,
        db_config_name,
        role_name,
        config,
        &auth,
    )
    .await
}

/// One uncached `GET {mount}/creds/{role}`: the credentials and the lease
/// Vault issued with them. Non-success statuses and malformed bodies map to
/// errors that never echo the response (it may hold credentials).
pub(crate) async fn fetch_dynamic_lease(
    auth: &VaultAuth,
    mount_path: &str,
    db_config_name: &str,
    role_name: &str,
) -> Result<DynamicLease, VaultError> {
    let (client, vault_addr) = create_vault_client_with_auth(auth)?;
    let path = format!("{vault_addr}/v1/{mount_path}/creds/{role_name}");

    let response = client.get(&path).send().await?;
    let status = response.status();
    if !status.is_success() {
        if status.as_u16() == 404 {
            return Err(VaultError::RoleNotFound(
                role_name.to_string(),
                db_config_name.to_string(),
                mount_path.to_string(),
            ));
        }
        return Err(VaultError::ApiError(format!(
            "Vault API error ({status}) reading credentials for role '{role_name}'"
        )));
    }

    let body = response.bytes().await?;
    parse_dynamic_lease(&body, role_name)
}

/// Decode a `creds/{role}` response body. A malformed body, a missing `data`
/// or a lease field of the wrong type is one fixed error: serde's own
/// messages can quote the offending value, which may be a credential.
fn parse_dynamic_lease(body: &[u8], role_name: &str) -> Result<DynamicLease, VaultError> {
    let parsed: VaultDynamicReadResponse = serde_json::from_slice(body).map_err(|_| {
        VaultError::ApiError(format!(
            "Vault returned a malformed credentials response for role '{role_name}'"
        ))
    })?;
    Ok(DynamicLease {
        credentials: parsed.data,
        lease_id: parsed.lease_id.unwrap_or_default(),
        lease_duration: parsed.lease_duration.unwrap_or(0),
        renewable: parsed.renewable.unwrap_or(false),
    })
}

/// Why a lease is served once but not written to the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Uncacheable {
    NoLeaseId,
    NoTtl,
    TtlOutOfRange,
    AlreadyExpired,
    BelowMinimum,
}

impl std::fmt::Display for Uncacheable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoLeaseId => "Vault returned no lease id",
            Self::NoTtl => "Vault returned no lease duration",
            Self::TtlOutOfRange => "the lease duration is out of range",
            Self::AlreadyExpired => "the lease is already expired",
            Self::BelowMinimum => "the lease is shorter than vault_cache_min_ttl_seconds",
        })
    }
}

/// The cache record for a fresh lease. `issued_at` is the instant the request
/// started (conservative: the server issued the lease no earlier), `now` the
/// instant it is judged. Nothing is invented: a lease without id or TTL, one
/// whose expiry overflows or has passed, or one under the configured minimum
/// is not cacheable.
pub(crate) fn cache_record_for(
    lease: &DynamicLease,
    issued_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
    min_ttl_seconds: u64,
    (mount_path, database_name, role_name): (&str, &str, &str),
) -> Result<crate::config::CachedVaultCredentials, Uncacheable> {
    if lease.lease_id.trim().is_empty() {
        return Err(Uncacheable::NoLeaseId);
    }
    if lease.lease_duration == 0 {
        return Err(Uncacheable::NoTtl);
    }
    let seconds = i64::try_from(lease.lease_duration).map_err(|_| Uncacheable::TtlOutOfRange)?;
    let duration = chrono::Duration::try_seconds(seconds).ok_or(Uncacheable::TtlOutOfRange)?;
    let expire_time = issued_at
        .checked_add_signed(duration)
        .ok_or(Uncacheable::TtlOutOfRange)?;
    if now >= expire_time {
        return Err(Uncacheable::AlreadyExpired);
    }
    let remaining = (expire_time - now).num_seconds();
    if u64::try_from(remaining).map_or(true, |remaining| remaining < min_ttl_seconds) {
        return Err(Uncacheable::BelowMinimum);
    }
    Ok(crate::config::CachedVaultCredentials {
        username: lease.credentials.username.clone(),
        password: lease.credentials.password.clone(),
        lease_id: lease.lease_id.clone(),
        lease_duration: lease.lease_duration,
        issue_time: issued_at,
        expire_time,
        renewable: lease.renewable,
        mount_path: mount_path.to_string(),
        database_name: database_name.to_string(),
        role_name: role_name.to_string(),
    })
}

/// The cached credentials an ordinary lookup may reuse at `now` (see
/// `Config::get_cached_vault_credentials_at`), with the lease they carry.
pub(crate) fn reusable_cached_credentials_at(
    config: &crate::config::Config,
    mount_path: &str,
    db_config_name: &str,
    role_name: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<(VaultDynamicCredentialsData, VaultLeaseInfo)> {
    let cached =
        config.get_cached_vault_credentials_at(mount_path, db_config_name, role_name, now)?;
    Some((
        VaultDynamicCredentialsData {
            username: cached.username.clone(),
            password: cached.password.clone(),
        },
        VaultLeaseInfo {
            lease_id: cached.lease_id.clone(),
            lease_duration: cached.lease_duration,
            renewable: cached.renewable,
        },
    ))
}

/// Dynamic credentials for a role, from the cache when it holds a valid lease
/// that is not due for renewal, otherwise freshly issued by Vault (one request,
/// no stale fallback). The returned lease is what the server said: an absent id
/// is empty, an absent duration 0, an absent `renewable` false.
///
/// Near-expiry renewable leases are replaced by a fresh issuance at the next
/// lookup; there is no renewal request and no background worker. A fresh lease
/// that cannot be cached (no id or TTL, too short, cache locked) still serves
/// this connection.
pub async fn get_dynamic_credentials_with_caching_with_auth(
    mount_path: &str,
    db_config_name: &str,
    role_name: &str,
    config: &mut crate::config::Config,
    auth: &VaultAuth,
) -> Result<(VaultDynamicCredentialsData, VaultLeaseInfo), VaultError> {
    if config.vault_credential_cache_enabled {
        config.reload_vault_credentials_with_token(auth.token());
        if let Some(hit) = reusable_cached_credentials_at(
            config,
            mount_path,
            db_config_name,
            role_name,
            chrono::Utc::now(),
        ) {
            debug!(
                "Using cached vault credentials for {}/{}/{}",
                mount_path, db_config_name, role_name
            );
            return Ok(hit);
        }
        debug!(
            "No reusable cached vault credentials for {}/{}/{}, fetching from Vault",
            mount_path, db_config_name, role_name
        );
    }

    let issued_at = chrono::Utc::now();
    let lease = fetch_dynamic_lease(auth, mount_path, db_config_name, role_name).await?;

    if config.vault_credential_cache_enabled {
        match cache_record_for(
            &lease,
            issued_at,
            chrono::Utc::now(),
            config.vault_cache_min_ttl_seconds,
            (mount_path, db_config_name, role_name),
        ) {
            Ok(record) => {
                // Vault has just accepted this token. If the cache on disk does
                // not decrypt with it, the token rotated (a new `vault login`, a
                // credential process minting one per run): nothing in the old
                // file can be read again, so start a fresh cache and let this
                // write replace the file. Any other reason the cache is locked
                // (no token, newer format, unreadable, malformed) keeps the file
                // and the write is refused below.
                if config.start_fresh_vault_cache_after_token_change() {
                    debug!("Vault cache was written with another token: starting a fresh one");
                }
                if let Err(e) = config.cache_vault_credentials_with_token(
                    mount_path,
                    db_config_name,
                    role_name,
                    record,
                    auth.token(),
                ) {
                    eprintln!(
                        "Warning: Vault credentials were not cached: {}",
                        dbcrust_core::password_sanitizer::redact_error(&*e)
                    );
                }
            }
            Err(why) => debug!(
                "Vault credentials for {}/{}/{} are not cached: {why}",
                mount_path, db_config_name, role_name
            ),
        }
    }

    let info = lease.info();
    Ok((lease.credentials, info))
}

/// Lease information returned with dynamic credentials, exactly as the server
/// sent it (see [`get_dynamic_credentials_with_caching_with_auth`]).
#[derive(Clone)]
pub struct VaultLeaseInfo {
    pub lease_id: String,
    pub lease_duration: u64,
    pub renewable: bool,
}

impl std::fmt::Debug for VaultLeaseInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultLeaseInfo")
            .field(
                "lease_id",
                &if self.lease_id.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field("lease_duration", &self.lease_duration)
            .field("renewable", &self.renewable)
            .finish()
    }
}

/// One cached role chosen by [`select_cached_role`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectedRole {
    /// The exact cache key.
    pub key: String,
    pub mount_path: String,
    pub database_name: String,
    pub role_name: String,
}

/// Pick the cached role `selector` names: the exact full cache key
/// (`mount/database/role`, the mount may itself contain slashes) first, else the
/// one stored record whose role name equals it (case-sensitive; expired records
/// count). The key is never split on slashes: the stored tuple is used, after
/// checking that it reproduces the key. Unknown and ambiguous selectors are
/// errors that list candidate keys, never credentials.
pub(crate) fn select_cached_role(
    records: &[(String, crate::config::CachedVaultCredentials)],
    selector: &str,
) -> Result<SelectedRole, String> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err("name a cached role or its full key (database/orders/reader)".to_string());
    }
    let chosen = if let Some((key, record)) = records.iter().find(|(key, _)| key == selector) {
        (key, record)
    } else {
        let mut matches: Vec<_> = records
            .iter()
            .filter(|(_, record)| record.role_name == selector)
            .map(|(key, record)| (key, record))
            .collect();
        match matches.len() {
            0 => {
                return Err(format!(
                    "no cached Vault role matches '{selector}' (see \\vc for the cached keys)"
                ));
            }
            1 => matches.remove(0),
            _ => {
                let mut keys: Vec<_> = matches.iter().map(|(key, _)| key.as_str()).collect();
                keys.sort_unstable();
                return Err(format!(
                    "'{selector}' is ambiguous; use the full key: {}",
                    keys.join(", ")
                ));
            }
        }
    };
    let (key, record) = chosen;
    if crate::config::Config::vault_cache_key(
        &record.mount_path,
        &record.database_name,
        &record.role_name,
    ) != *key
    {
        return Err(format!(
            "the cache entry '{key}' is inconsistent; clear it with \\vcc"
        ));
    }
    Ok(SelectedRole {
        key: key.clone(),
        mount_path: record.mount_path.clone(),
        database_name: record.database_name.clone(),
        role_name: record.role_name.clone(),
    })
}

/// `1h02m`, `5m03s`, `42s`.
fn format_remaining(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3600, (seconds % 3600) / 60),
    }
}

/// The core of `\vcr <role>`, with the network and the disk injected.
///
/// Selects one cached role (no request if it is unknown or ambiguous), asks
/// `fetch` for exactly one fresh lease (a cache hit is never used), requires it
/// to be cacheable under the configured minimum TTL, and replaces only that
/// key: staged on a copy, persisted by `save`, published in memory only after
/// `save` succeeded. Returns a line naming the refreshed key and its remaining
/// TTL; credentials are never part of it.
pub(crate) async fn refresh_selected_role<F, Fut>(
    config: &mut crate::config::Config,
    selector: &str,
    fetch: F,
    save: impl FnOnce(&crate::config::VaultCredentialStorage) -> Result<(), Box<dyn std::error::Error>>,
    now: impl Fn() -> chrono::DateTime<chrono::Utc>,
) -> Result<String, String>
where
    F: FnOnce(SelectedRole) -> Fut,
    Fut: std::future::Future<Output = Result<DynamicLease, VaultError>>,
{
    let records: Vec<_> = config
        .list_cached_vault_credentials()
        .into_iter()
        .map(|(key, record)| (key, record.clone()))
        .collect();
    let role = select_cached_role(&records, selector)?;

    let issued_at = now();
    let lease = fetch(role.clone()).await.map_err(|e| e.to_string())?;
    let record = cache_record_for(
        &lease,
        issued_at,
        now(),
        config.vault_cache_min_ttl_seconds,
        (&role.mount_path, &role.database_name, &role.role_name),
    )
    .map_err(|why| {
        format!(
            "Vault issued new credentials for '{}' but they cannot be cached ({why}); the cache was left unchanged",
            role.key
        )
    })?;
    let remaining = u64::try_from((record.expire_time - now()).num_seconds()).unwrap_or(0);
    config
        .replace_cached_vault_credentials_with(&role.key, record, save)
        .map_err(|e| {
            format!(
                "the cache could not be updated ({}); it was left unchanged",
                dbcrust_core::password_sanitizer::redact_error(&*e)
            )
        })?;
    Ok(format!(
        "Refreshed Vault credentials for {} (valid for {}).",
        role.key,
        format_remaining(remaining)
    ))
}

/// Why `\vcr <role>` cannot select from the cache.
fn unreadable_cache_message(lock: crate::config::VaultCacheLock) -> String {
    match lock {
        // No record can be read to select from; a connection starts anew
        crate::config::VaultCacheLock::WrongToken => "the Vault credential cache was written \
            with a different Vault token (for example before a new `vault login`), so none of \
            its roles can be read and there is nothing to refresh. Connect with vault:// to \
            start a fresh cache with the current token, or clear it with \\vcc"
            .to_string(),
        other => format!(
            "the Vault credential cache is unreadable ({}) and was left untouched (\\vcc \
             clears it)",
            other.reason()
        ),
    }
}

/// `\vcr <role>`: force fresh credentials for one cached role and store them,
/// leaving every other cache entry (even expired ones) as it is.
///
/// Authentication is resolved once, like a `vault://` connection (environment,
/// then the configured credential process, then the token file); the cache is
/// read with that token. `role` is a full cache key (`database/orders/reader`)
/// or a role name that identifies exactly one cached entry. The live
/// connection is not touched. Fails before any request when caching is
/// disabled, the cache is unreadable, or the role is unknown or ambiguous.
pub async fn refresh_cached_role(
    config: &mut crate::config::Config,
    role: &str,
) -> Result<String, String> {
    if !config.vault_credential_cache_enabled {
        return Err(
            "Vault credential caching is disabled (vault_credential_cache_enabled = false)"
                .to_string(),
        );
    }
    let process = config.vault_credential_process.clone();
    let auth = resolve_vault_auth(
        None,
        (!process.trim().is_empty()).then_some(process.as_str()),
    )
    .await
    .map_err(|e| format!("Vault authentication failed: {e}"))?;

    if let Err(lock) = config.try_reload_vault_credentials_with_token(auth.token()) {
        return Err(unreadable_cache_message(lock));
    }
    refresh_selected_role(
        config,
        role,
        |selected| {
            let auth = auth.clone();
            async move {
                fetch_dynamic_lease(
                    &auth,
                    &selected.mount_path,
                    &selected.database_name,
                    &selected.role_name,
                )
                .await
            }
        },
        |staged| crate::config::Config::save_vault_storage_with_token(staged, auth.token()),
        chrono::Utc::now,
    )
    .await
}

/// A resolved Vault database login ready to connect with.
#[derive(Clone)]
pub struct ResolvedVaultLogin {
    pub connection_url: String,
    pub connection_info: dbcrust_core::database::ConnectionInfo,
    pub lease: VaultLeaseInfo,
}

impl std::fmt::Debug for ResolvedVaultLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The URL carries the issued password
        f.debug_struct("ResolvedVaultLogin")
            .field(
                "connection_url",
                &dbcrust_core::password_sanitizer::redact_url(&self.connection_url),
            )
            .field("connection_info", &self.connection_info)
            .field("lease", &self.lease)
            .finish()
    }
}

/// Resolve a Vault database login for `(mount_path, db_config_name, role_name)`.
///
/// Obtains dynamic credentials (using the credential cache when `config` is
/// `Some`, or issuing an uncached lease without persisting when `config` is
/// `None`), fetches the Vault database config's connection URL template, and
/// returns both the concrete connection URL and a `ConnectionInfo` that keeps
/// the template's host, port, TLS setting, and connection options (`sslmode`,
/// …) alongside `vault_mount`, `vault_database`, and `vault_role`.
pub async fn resolve_vault_login(
    mount_path: &str,
    db_config_name: &str,
    role_name: &str,
    auth: &VaultAuth,
    config: Option<&mut crate::config::Config>,
) -> Result<ResolvedVaultLogin, VaultError> {
    let (credentials, lease) = match config {
        Some(config) => {
            get_dynamic_credentials_with_caching_with_auth(
                mount_path,
                db_config_name,
                role_name,
                config,
                auth,
            )
            .await?
        }
        None => {
            let dynamic = fetch_dynamic_lease(auth, mount_path, db_config_name, role_name).await?;
            let lease = dynamic.info();
            (dynamic.credentials, lease)
        }
    };

    let db_config = get_vault_database_config_with_auth(mount_path, db_config_name, auth).await?;
    let template = db_config
        .connection_details
        .connection_url
        .as_deref()
        .ok_or_else(|| VaultError::MissingConnectionUrl(db_config_name.to_string()))?;

    build_vault_login(
        mount_path,
        db_config_name,
        role_name,
        template,
        credentials,
        lease,
    )
}

fn build_vault_login(
    mount_path: &str,
    db_config_name: &str,
    role_name: &str,
    template: &str,
    credentials: VaultDynamicCredentialsData,
    lease: VaultLeaseInfo,
) -> Result<ResolvedVaultLogin, VaultError> {
    let connection_url =
        construct_postgres_url(template, &credentials.username, &credentials.password)?;
    let template_info = dbcrust_core::database::ConnectionInfo::parse_url(template)
        .map_err(|e| VaultError::InvalidConnectionUrl(e.to_string()))?;

    // Preserve the template's connection options (sslmode, …) so saved
    // sessions and sibling connections do not drop TLS or driver settings.
    let mut options = template_info.options.clone();
    options.insert("vault_mount".to_string(), mount_path.to_string());
    options.insert("vault_database".to_string(), db_config_name.to_string());
    options.insert("vault_role".to_string(), role_name.to_string());

    let connection_info = dbcrust_core::database::ConnectionInfo {
        database_type: dbcrust_core::database::DatabaseType::PostgreSQL,
        host: template_info.host.clone(),
        port: template_info.port,
        username: Some(credentials.username),
        password: Some(credentials.password),
        database: template_info.database.clone(),
        options,
        use_tls: template_info.use_tls,
        ..Default::default()
    };

    Ok(ResolvedVaultLogin {
        connection_url,
        connection_info,
        lease,
    })
}

pub fn construct_postgres_url(
    template_url_str: &str,
    dynamic_user: &str,
    dynamic_pass: &str,
) -> Result<String, VaultError> {
    let mut parsed_url = Url::parse(template_url_str)?;
    parsed_url
        .set_username(dynamic_user)
        .map_err(|_| VaultError::UrlParseError(url::ParseError::InvalidDomainCharacter))?;
    parsed_url
        .set_password(Some(dynamic_pass))
        .map_err(|_| VaultError::UrlParseError(url::ParseError::InvalidDomainCharacter))?;
    Ok(parsed_url.to_string())
}

/// Get available roles for a specific database mount path and configuration name.
/// Only roles that the current token can read from <mount>/creds/<role> are returned.
pub async fn get_available_roles_for_user(
    mount_path: &str,
    db_config_name: &str,
) -> Result<Vec<String>, VaultError> {
    get_available_roles_for_user_with_addr(mount_path, db_config_name, None).await
}

pub async fn get_available_roles_for_user_with_addr(
    mount_path: &str,
    db_config_name: &str,
    vault_addr_override: Option<&str>,
) -> Result<Vec<String>, VaultError> {
    let auth = resolve_vault_auth(vault_addr_override, None).await?;
    get_available_roles_for_user_with_auth(mount_path, db_config_name, &auth).await
}

pub async fn get_available_roles_for_user_with_auth(
    mount_path: &str,
    db_config_name: &str,
    auth: &VaultAuth,
) -> Result<Vec<String>, VaultError> {
    let (client, vault_addr) = create_vault_client_with_auth(auth)?;
    let db_config =
        fetch_vault_database_config(&client, &vault_addr, mount_path, db_config_name).await?;

    let Some(allowed_roles) = db_config.allowed_roles else {
        debug!("No roles defined for database {}", db_config_name);
        return Ok(Vec::new());
    };

    let role_paths: Vec<String> = allowed_roles
        .iter()
        .map(|role_name| role_creds_path(mount_path, role_name))
        .collect();
    let capabilities = get_capabilities_for_paths(&client, &vault_addr, &role_paths).await?;

    let available_roles: Vec<String> = allowed_roles
        .into_iter()
        .filter(|role_name| {
            let creds_path = role_creds_path(mount_path, role_name);
            capabilities
                .get(&creds_path)
                .map(|capabilities| has_read_access(capabilities))
                .unwrap_or(false)
        })
        .collect();

    debug!(
        "Roles available for database {} after capability checks: {:?}",
        db_config_name, available_roles
    );

    Ok(available_roles)
}

/// Filter a list of database configurations to only include those that expose
/// at least one readable role for the current token.
pub async fn filter_databases_with_available_roles(
    mount_path: &str,
    db_configs: Vec<String>,
) -> Result<Vec<String>, VaultError> {
    filter_databases_with_available_roles_with_addr(mount_path, db_configs, None).await
}

pub async fn filter_databases_with_available_roles_with_addr(
    mount_path: &str,
    db_configs: Vec<String>,
    vault_addr_override: Option<&str>,
) -> Result<Vec<String>, VaultError> {
    let auth = resolve_vault_auth(vault_addr_override, None).await?;
    filter_databases_with_available_roles_with_auth(mount_path, db_configs, &auth).await
}

pub async fn filter_databases_with_available_roles_with_auth(
    mount_path: &str,
    db_configs: Vec<String>,
    auth: &VaultAuth,
) -> Result<Vec<String>, VaultError> {
    let (client, vault_addr) = create_vault_client_with_auth(auth)?;

    let mut tasks = FuturesUnordered::new();
    for db_name in db_configs {
        let client = client.clone();
        let vault_addr = vault_addr.clone();
        let mount_path = mount_path.to_string();
        tasks.push(async move {
            let result =
                fetch_vault_database_config(&client, &vault_addr, &mount_path, &db_name).await;
            (db_name, result)
        });
    }

    let mut roles_by_database: Vec<(String, Vec<String>)> = Vec::new();
    let mut role_paths = HashSet::new();

    while let Some((db_name, config_result)) = tasks.next().await {
        let db_config = match config_result {
            Ok(config) => config,
            Err(error) => {
                debug!(
                    "Skipping Vault database config {} because it could not be read: {}",
                    db_name, error
                );
                continue;
            }
        };

        let allowed_roles = db_config.allowed_roles.unwrap_or_default();
        if allowed_roles.is_empty() {
            debug!("Database {} has no allowed roles configured", db_name);
            continue;
        }

        for role_name in &allowed_roles {
            role_paths.insert(role_creds_path(mount_path, role_name));
        }
        roles_by_database.push((db_name, allowed_roles));
    }

    let role_paths: Vec<String> = role_paths.into_iter().collect();
    let capabilities = get_capabilities_for_paths(&client, &vault_addr, &role_paths).await?;

    let accessible_dbs: Vec<String> = roles_by_database
        .into_iter()
        .filter_map(|(db_name, allowed_roles)| {
            let readable_roles: Vec<String> = allowed_roles
                .into_iter()
                .filter(|role_name| {
                    let creds_path = role_creds_path(mount_path, role_name);
                    capabilities
                        .get(&creds_path)
                        .map(|capabilities| has_read_access(capabilities))
                        .unwrap_or(false)
                })
                .collect();

            if readable_roles.is_empty() {
                debug!(
                    "User does NOT have access to any allowed roles for database {}",
                    db_name
                );
                None
            } else {
                debug!(
                    "User has access to database {} via roles {:?}",
                    db_name, readable_roles
                );
                Some(db_name)
            }
        })
        .collect();

    debug!("Accessible databases after filtering: {:?}", accessible_dbs);
    Ok(accessible_dbs)
}

/// Checks if the user has the required capabilities for a specific path
pub fn has_path_permission(
    acl_data: &VaultResultantAclData,
    path: &str,
    required_capabilities: &[&str],
) -> bool {
    // First check exact paths
    if let Some(path_capabilities) = acl_data.exact_paths.get(path)
        && has_capabilities(&path_capabilities.capabilities, required_capabilities)
    {
        debug!("Found exact path match: {}", path);
        return true;
    }

    // Then check glob paths
    for (glob_path, capabilities) in &acl_data.glob_paths {
        if glob_matches(glob_path, path) {
            debug!("Found glob path match: {} for path {}", glob_path, path);
            if has_capabilities(&capabilities.capabilities, required_capabilities) {
                return true;
            }
        }
    }

    debug!("No permission found for path: {}", path);
    false
}

// Helper function to check if a Vault glob pattern matches a path.
// Vault uses:
// - * for a glob-style wildcard
// - + for a single path segment wildcard
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    if pattern == path {
        return true;
    }

    if let Some(prefix) = pattern.strip_suffix('/')
        && (path == prefix || path.starts_with(&format!("{prefix}/")))
    {
        return true;
    }

    let mut regex_pattern = String::from("^");
    for ch in pattern.chars() {
        match ch {
            '*' => regex_pattern.push_str(".*"),
            '+' => regex_pattern.push_str("[^/]+"),
            _ => regex_pattern.push_str(&regex::escape(&ch.to_string())),
        }
    }
    regex_pattern.push('$');

    Regex::new(&regex_pattern)
        .map(|regex| regex.is_match(path))
        .unwrap_or(false)
}

/// Helper function to check if the user has all required capabilities
pub fn has_capabilities(user_capabilities: &[String], required_capabilities: &[&str]) -> bool {
    // Must have ALL required capabilities
    required_capabilities
        .iter()
        .all(|required| user_capabilities.iter().any(|cap| cap == required))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("hvs.plain-token\n", "hvs.plain-token", None)]
    #[case(
        r#"{"token":"hvs.json-token","vault_addr":"https://vault.example"}"#,
        "hvs.json-token",
        Some("https://vault.example")
    )]
    #[case(
        "VAULT_TOKEN=hvs.env-token\nVAULT_ADDR=https://vault.internal\n",
        "hvs.env-token",
        Some("https://vault.internal")
    )]
    fn test_parse_credential_process_output(
        #[case] output: &str,
        #[case] expected_token: &str,
        #[case] expected_addr: Option<&str>,
    ) {
        let (token, addr) = parse_credential_process_output(output).unwrap();
        assert_eq!(token, expected_token);
        assert_eq!(addr.as_deref(), expected_addr);
    }

    #[rstest]
    #[case("")]
    #[case("VAULT_ADDR=https://vault.example")]
    #[case("token\nunexpected")]
    #[case("PATH=/usr/bin\nVAULT_TOKEN=hvs.token")]
    #[case(r#"{"token":""}"#)]
    fn test_rejects_invalid_credential_process_output(#[case] output: &str) {
        assert!(matches!(
            parse_credential_process_output(output),
            Err(VaultError::CredentialProcessError(_))
        ));
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn test_runs_credential_process() {
        let (token, addr) = run_credential_process(
            "printf 'VAULT_TOKEN=hvs.helper\\nVAULT_ADDR=https://vault.helper\\n'",
        )
        .await
        .unwrap();
        assert_eq!(token, "hvs.helper");
        assert_eq!(addr.as_deref(), Some("https://vault.helper"));
    }

    #[test]
    fn test_vault_auth_debug_redacts_token() {
        let auth = VaultAuth {
            addr: "https://vault.example".to_string(),
            token: "hvs.must-not-leak".to_string(),
        };
        let debug = format!("{auth:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("hvs.must-not-leak"));
    }

    #[test]
    fn test_has_path_permission() {
        // Create a mock ACL data structure
        let acl_data = VaultResultantAclData {
            exact_paths: {
                let mut map = std::collections::HashMap::new();
                map.insert(
                    "path/to/exact".to_string(),
                    VaultPathCapabilities {
                        capabilities: vec!["read".to_string(), "list".to_string()],
                    },
                );
                map
            },
            glob_paths: {
                let mut map = std::collections::HashMap::new();
                map.insert(
                    "path/to/glob/*".to_string(),
                    VaultPathCapabilities {
                        capabilities: vec!["read".to_string(), "list".to_string()],
                    },
                );
                map
            },
        };

        // Test exact path match with required capabilities
        assert!(has_path_permission(&acl_data, "path/to/exact", &["read"]));

        // Test exact path match without required capabilities
        assert!(!has_path_permission(
            &acl_data,
            "path/to/exact",
            &["delete"]
        ));

        // Test glob path match with required capabilities
        assert!(has_path_permission(
            &acl_data,
            "path/to/glob/subpath",
            &["read"]
        ));

        // Test glob path match without required capabilities
        assert!(!has_path_permission(
            &acl_data,
            "path/to/glob/subpath",
            &["delete"]
        ));

        // Test path that doesn't match any permissions
        assert!(!has_path_permission(
            &acl_data,
            "non/existent/path",
            &["read"]
        ));

        // Test that ALL required capabilities must be present (not just any)
        assert!(has_path_permission(
            &acl_data,
            "path/to/exact",
            &["read", "list"]
        ));
        assert!(!has_path_permission(
            &acl_data,
            "path/to/exact",
            &["read", "delete"]
        ));
    }

    #[test]
    fn test_glob_matches() {
        assert!(glob_matches("path", "path"));
        assert!(glob_matches("path/", "path"));
        assert!(glob_matches("path/", "path/subpath"));
        assert!(glob_matches("path/*", "path/subpath"));
        assert!(glob_matches("path/+", "path/anything"));
        assert!(glob_matches(
            "database/creds/app-*",
            "database/creds/app-reader"
        ));
        assert!(!glob_matches("path", "non/existent/path"));
        assert!(!glob_matches("database/+", "database/creds/app-reader"));
        assert!(!glob_matches(
            "database/creds/+",
            "database/creds/app/reader"
        ));
    }

    #[test]
    fn test_has_capabilities() {
        let user_caps = vec!["read".to_string(), "list".to_string()];

        // User has all required capabilities
        assert!(has_capabilities(&user_caps, &["read"]));
        assert!(has_capabilities(&user_caps, &["list"]));
        assert!(has_capabilities(&user_caps, &["read", "list"]));

        // User lacks some required capabilities
        assert!(!has_capabilities(&user_caps, &["read", "create"]));
        assert!(!has_capabilities(&user_caps, &["write"]));
    }

    #[test]
    fn test_parse_vault_url() {
        // Test complete URL
        let result = parse_vault_url("vault://role@mount/database");
        assert_eq!(
            result,
            Some((
                Some("role".to_string()),
                "mount".to_string(),
                Some("database".to_string())
            ))
        );

        // Test URL with default mount path
        let result = parse_vault_url("vault:///database");
        assert_eq!(
            result,
            Some((None, "database".to_string(), Some("database".to_string())))
        );

        // Test URL without role
        let result = parse_vault_url("vault://mount/database");
        assert_eq!(
            result,
            Some((None, "mount".to_string(), Some("database".to_string())))
        );

        // Test URL with role but no database
        let result = parse_vault_url("vault://role@mount");
        assert_eq!(
            result,
            Some((Some("role".to_string()), "mount".to_string(), None))
        );

        // Test URL with empty components
        let result = parse_vault_url("vault://@/");
        assert_eq!(result, Some((None, "database".to_string(), None)));

        // Test invalid URL
        let result = parse_vault_url("postgres://user@host/db");
        assert_eq!(result, None);

        // Test minimal vault URL
        let result = parse_vault_url("vault://");
        assert_eq!(result, Some((None, "database".to_string(), None)));
    }

    // -- leases: what the server said, nothing invented ---------------------

    const CANARY: &str = "canary-secret-xyz";

    fn creds_body(lease_fields: &str) -> String {
        format!(r#"{{"data":{{"username":"v-reader","password":"{CANARY}"}}{lease_fields}}}"#)
    }

    #[rstest]
    #[case::real_lease(
        r#","lease_id":"database/creds/reader/opaque","lease_duration":73,"renewable":false"#,
        "database/creds/reader/opaque",
        73,
        false
    )]
    #[case::renewable(
        r#","lease_id":"id","lease_duration":3600,"renewable":true"#,
        "id",
        3600,
        true
    )]
    #[case::absent("", "", 0, false)]
    #[case::nulls(
        r#","lease_id":null,"lease_duration":null,"renewable":null"#,
        "",
        0,
        false
    )]
    #[case::zero_duration(r#","lease_id":"id","lease_duration":0"#, "id", 0, false)]
    fn test_dynamic_lease_keeps_exactly_what_vault_sent(
        #[case] lease_fields: &str,
        #[case] id: &str,
        #[case] duration: u64,
        #[case] renewable: bool,
    ) {
        let lease = parse_dynamic_lease(creds_body(lease_fields).as_bytes(), "reader").unwrap();
        assert_eq!(lease.credentials.username, "v-reader");
        assert_eq!(
            (
                lease.lease_id.as_str(),
                lease.lease_duration,
                lease.renewable
            ),
            (id, duration, renewable)
        );
    }

    #[rstest]
    #[case::string_duration(r#","lease_duration":"73""#)]
    #[case::negative_duration(r#","lease_duration":-5"#)]
    #[case::float_duration(r#","lease_duration":1.5"#)]
    #[case::overflowing_duration(r#","lease_duration":18446744073709551616"#)]
    #[case::numeric_id(r#","lease_id":12"#)]
    #[case::string_renewable(r#","renewable":"yes""#)]
    fn test_dynamic_lease_rejects_bad_types_without_echoing_the_payload(
        #[case] lease_fields: &str,
    ) {
        let error = parse_dynamic_lease(creds_body(lease_fields).as_bytes(), "reader")
            .err()
            .expect("malformed lease");
        let text = format!("{error} {error:?}");
        assert!(
            !text.contains(CANARY) && !text.contains("v-reader"),
            "{text}"
        );
    }

    #[test]
    fn test_dynamic_lease_rejects_missing_data_without_echoing_it() {
        let body = format!(r#"{{"password":"{CANARY}"}}"#);
        let error = parse_dynamic_lease(body.as_bytes(), "reader")
            .err()
            .unwrap();
        assert!(!format!("{error} {error:?}").contains(CANARY));
        assert!(parse_dynamic_lease(b"not json", "reader").is_err());
    }

    fn lease(id: &str, duration: u64, renewable: bool) -> DynamicLease {
        DynamicLease {
            credentials: VaultDynamicCredentialsData {
                username: "v-reader".into(),
                password: CANARY.into(),
            },
            lease_id: id.into(),
            lease_duration: duration,
            renewable,
        }
    }

    fn utc(rfc3339: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    const ROLE: (&str, &str, &str) = ("database", "orders", "reader");

    #[test]
    fn test_cache_record_is_issue_plus_the_servers_duration() {
        let issued = utc("2030-01-01T00:00:00Z");
        let record =
            cache_record_for(&lease("opaque", 73, false), issued, issued, 10, ROLE).unwrap();
        assert_eq!(record.lease_id, "opaque");
        assert_eq!(record.lease_duration, 73);
        assert!(!record.renewable);
        assert_eq!(record.issue_time, issued);
        assert_eq!(record.expire_time, utc("2030-01-01T00:01:13Z"));
        // A non-renewable lease is still a valid, cacheable lease
    }

    #[rstest]
    #[case::no_id("", 3600, 0, Uncacheable::NoLeaseId)]
    #[case::blank_id("  ", 3600, 0, Uncacheable::NoLeaseId)]
    #[case::no_ttl("id", 0, 0, Uncacheable::NoTtl)]
    #[case::u64_overflow("id", u64::MAX, 0, Uncacheable::TtlOutOfRange)]
    #[case::i64_max("id", i64::MAX as u64, 0, Uncacheable::TtlOutOfRange)]
    #[case::below_minimum("id", 299, 300, Uncacheable::BelowMinimum)]
    fn test_uncacheable_leases(
        #[case] id: &str,
        #[case] duration: u64,
        #[case] min_ttl: u64,
        #[case] why: Uncacheable,
    ) {
        let issued = utc("2030-01-01T00:00:00Z");
        let error = cache_record_for(&lease(id, duration, true), issued, issued, min_ttl, ROLE)
            .expect_err("not cacheable");
        assert_eq!(error, why);
    }

    #[test]
    fn test_cache_record_minimum_and_expiry_boundaries() {
        let issued = utc("2030-01-01T00:00:00Z");
        // Equal to the minimum is usable; one second under is not
        assert!(cache_record_for(&lease("id", 300, true), issued, issued, 300, ROLE).is_ok());
        assert_eq!(
            cache_record_for(
                &lease("id", 300, true),
                issued,
                issued + chrono::Duration::seconds(1),
                300,
                ROLE
            )
            .err(),
            Some(Uncacheable::BelowMinimum)
        );
        // Already expired by the time the response was judged
        assert_eq!(
            cache_record_for(
                &lease("id", 60, true),
                issued,
                issued + chrono::Duration::seconds(60),
                0,
                ROLE
            )
            .err(),
            Some(Uncacheable::AlreadyExpired)
        );
        // An expiry past the representable range overflows instead of wrapping
        let far = chrono::DateTime::<chrono::Utc>::MAX_UTC - chrono::Duration::seconds(5);
        assert_eq!(
            cache_record_for(&lease("id", 3600, true), far, far, 0, ROLE).err(),
            Some(Uncacheable::TtlOutOfRange)
        );
    }

    #[test]
    fn test_lease_and_cache_debug_never_print_the_lease_id_or_password() {
        let info = lease("secret-lease-id", 60, true).info();
        assert!(!format!("{info:?}").contains("secret-lease-id"));
        let issued = utc("2030-01-01T00:00:00Z");
        let record = cache_record_for(
            &lease("secret-lease-id", 600, true),
            issued,
            issued,
            0,
            ROLE,
        )
        .unwrap();
        let debug = format!("{record:?}");
        assert!(
            !debug.contains("secret-lease-id") && !debug.contains(CANARY),
            "{debug}"
        );
        let data = format!("{:?}", lease("id", 1, true).credentials);
        assert!(!data.contains(CANARY));
    }

    // -- a loopback Vault: request counts, real HTTP ------------------------

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A one-route fake Vault: answers every request with `status`/`body` and
    /// counts them. Returns the base URL and the counter.
    async fn fake_vault(status: u16, body: String) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let (counter, body) = (counter.clone(), body.clone());
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 8192];
                    let mut read = 0;
                    // Read until the end of the request head
                    while !buffer[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buffer[read..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => read += n,
                        }
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (format!("http://{address}"), hits)
    }

    const TOKEN: &str = "hvs.test-token";

    fn loopback_auth(addr: &str) -> VaultAuth {
        VaultAuth {
            addr: addr.to_string(),
            token: TOKEN.to_string(),
        }
    }

    fn fresh_config() -> crate::config::Config {
        let mut config = crate::config::Config::default();
        config.vault_credential_cache_enabled = true;
        config.vault_cache_min_ttl_seconds = 10;
        config.vault_cache_renewal_threshold = 0.25;
        config
    }

    /// The first lookup issues (one request) and caches exactly the server's
    /// lease; the second is a cache hit with no request at all.
    #[allow(clippy::await_holding_lock)] // serializes the one real cache file
    #[tokio::test]
    async fn test_lookup_issues_once_then_hits_the_cache() {
        let _guard = crate::config::VAULT_CACHE_FILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut config = fresh_config();
        config.clear_vault_credentials().unwrap();
        let (addr, hits) = fake_vault(
            200,
            creds_body(
                r#","lease_id":"database/creds/reader/one","lease_duration":3600,"renewable":true"#,
            ),
        )
        .await;
        let auth = loopback_auth(&addr);

        let (creds, info) = get_dynamic_credentials_with_caching_with_auth(
            "database",
            "orders",
            "reader",
            &mut config,
            &auth,
        )
        .await
        .unwrap();
        assert_eq!(creds.username, "v-reader");
        assert_eq!(
            (info.lease_id.as_str(), info.lease_duration, info.renewable),
            ("database/creds/reader/one", 3600, true)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let (_, again) = get_dynamic_credentials_with_caching_with_auth(
            "database",
            "orders",
            "reader",
            &mut config,
            &auth,
        )
        .await
        .unwrap();
        assert_eq!(again.lease_id, "database/creds/reader/one");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "cache hit: no HTTP");
        config.clear_vault_credentials().unwrap();
    }

    /// A lease the server gave without id/TTL serves the connection but is
    /// never cached or invented; disabled caching does no cache I/O.
    #[allow(clippy::await_holding_lock)] // serializes the one real cache file
    #[tokio::test]
    async fn test_incomplete_and_uncached_leases_are_served_but_not_stored() {
        let _guard = crate::config::VAULT_CACHE_FILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut config = fresh_config();
        config.clear_vault_credentials().unwrap();
        let (addr, hits) = fake_vault(200, creds_body("")).await;
        let auth = loopback_auth(&addr);

        for _ in 0..2 {
            let (creds, info) = get_dynamic_credentials_with_caching_with_auth(
                "database",
                "orders",
                "reader",
                &mut config,
                &auth,
            )
            .await
            .unwrap();
            assert_eq!(creds.password, CANARY);
            assert_eq!(
                (info.lease_id.as_str(), info.lease_duration, info.renewable),
                ("", 0, false)
            );
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "nothing was cached, so each lookup issues"
        );
        assert!(
            !crate::config::Config::get_vault_credentials_path()
                .unwrap()
                .exists()
        );

        // Disabled: no cache file is read or written
        let (addr, _) = fake_vault(
            200,
            creds_body(r#","lease_id":"id","lease_duration":3600,"renewable":true"#),
        )
        .await;
        config.vault_credential_cache_enabled = false;
        get_dynamic_credentials_with_caching_with_auth(
            "database",
            "orders",
            "reader",
            &mut config,
            &loopback_auth(&addr),
        )
        .await
        .unwrap();
        assert!(
            !crate::config::Config::get_vault_credentials_path()
                .unwrap()
                .exists()
        );
    }

    /// A renewable lease near its end is replaced by one fresh issuance; a
    /// failing request is an error, never the stale credentials.
    #[allow(clippy::await_holding_lock)] // serializes the one real cache file
    #[tokio::test]
    async fn test_near_expiry_lease_is_reissued_once_and_failure_has_no_stale_fallback() {
        let _guard = crate::config::VAULT_CACHE_FILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut config = fresh_config();
        config.clear_vault_credentials().unwrap();
        let (addr, hits) = fake_vault(200, creds_body(r#","lease_id":"database/creds/reader/fresh","lease_duration":3600,"renewable":true"#)).await;
        let auth = loopback_auth(&addr);

        // Seed the cache with a renewable lease that is 90% spent
        let now = chrono::Utc::now();
        let stale = crate::config::CachedVaultCredentials {
            username: "v-old".into(),
            password: "old".into(),
            lease_id: "database/creds/reader/old".into(),
            lease_duration: 1000,
            issue_time: now - chrono::Duration::seconds(900),
            expire_time: now + chrono::Duration::seconds(100),
            renewable: true,
            mount_path: "database".into(),
            database_name: "orders".into(),
            role_name: "reader".into(),
        };
        config
            .cache_vault_credentials_with_token(
                "database",
                "orders",
                "reader",
                stale.clone(),
                TOKEN,
            )
            .unwrap();

        let (creds, info) = get_dynamic_credentials_with_caching_with_auth(
            "database",
            "orders",
            "reader",
            &mut config,
            &auth,
        )
        .await
        .unwrap();
        assert_eq!(
            (creds.username.as_str(), info.lease_id.as_str()),
            ("v-reader", "database/creds/reader/fresh")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "exactly one fresh issuance");

        // Next lookup reuses the new lease; a failing Vault yields an error
        get_dynamic_credentials_with_caching_with_auth(
            "database",
            "orders",
            "reader",
            &mut config,
            &auth,
        )
        .await
        .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        config.clear_vault_credentials().unwrap();
        config
            .cache_vault_credentials_with_token("database", "orders", "reader", stale, TOKEN)
            .unwrap();
        let (failing, _) = fake_vault(500, format!("{{\"errors\":[\"{CANARY}\"]}}")).await;
        let error = get_dynamic_credentials_with_caching_with_auth(
            "database",
            "orders",
            "reader",
            &mut config,
            &loopback_auth(&failing),
        )
        .await
        .expect_err("no stale fallback");
        let text = format!("{error} {error:?}");
        assert!(!text.contains(CANARY) && text.contains("500"), "{text}");
        config.clear_vault_credentials().unwrap();
    }

    // -- \vcr <role>: one forced issuance for one cached role ---------------

    fn cached(
        mount: &str,
        database: &str,
        role: &str,
        lease_id: &str,
        issued: chrono::DateTime<chrono::Utc>,
        seconds: i64,
    ) -> crate::config::CachedVaultCredentials {
        crate::config::CachedVaultCredentials {
            username: format!("v-{role}-old"),
            password: "old-secret".into(),
            lease_id: lease_id.into(),
            lease_duration: seconds.max(0) as u64,
            issue_time: issued,
            expire_time: issued + chrono::Duration::seconds(seconds),
            renewable: true,
            mount_path: mount.into(),
            database_name: database.into(),
            role_name: role.into(),
        }
    }

    fn records(
        entries: Vec<crate::config::CachedVaultCredentials>,
    ) -> Vec<(String, crate::config::CachedVaultCredentials)> {
        entries
            .into_iter()
            .map(|c| {
                (
                    crate::config::Config::vault_cache_key(
                        &c.mount_path,
                        &c.database_name,
                        &c.role_name,
                    ),
                    c,
                )
            })
            .collect()
    }

    #[test]
    fn test_selecting_a_cached_role() {
        let t = utc("2030-01-01T00:00:00Z");
        let all = records(vec![
            cached("database", "orders", "reader", "l1", t, 3600),
            cached("database", "billing", "reader", "l2", t, 3600),
            cached("kv/team/database", "orders", "writer", "l3", t, 3600),
            // An expired entry from a legacy cache is selectable like any other
            cached("database", "orders", "legacy", "", t, 0),
        ]);
        // The full key wins, also for a nested mount: never split on slashes
        let nested = select_cached_role(&all, "kv/team/database/orders/writer").unwrap();
        assert_eq!(
            (
                nested.mount_path.as_str(),
                nested.database_name.as_str(),
                nested.role_name.as_str()
            ),
            ("kv/team/database", "orders", "writer")
        );
        assert_eq!(
            select_cached_role(&all, "database/billing/reader")
                .unwrap()
                .key,
            "database/billing/reader"
        );
        // A unique role name works, even for an expired entry; case matters
        assert_eq!(
            select_cached_role(&all, "writer").unwrap().key,
            "kv/team/database/orders/writer"
        );
        assert_eq!(
            select_cached_role(&all, "legacy").unwrap().key,
            "database/orders/legacy"
        );
        assert!(select_cached_role(&all, "Writer").is_err());
        // Ambiguous: sorted candidates, no guess
        let error = select_cached_role(&all, "reader").unwrap_err();
        assert!(
            error.contains("database/billing/reader, database/orders/reader"),
            "{error}"
        );
        // Unknown, blank, and a partial key are errors
        assert!(select_cached_role(&all, "nobody").is_err());
        assert!(select_cached_role(&all, "  ").is_err());
        assert!(select_cached_role(&all, "orders/reader").is_err());
        // An entry whose tuple does not reproduce its key is refused
        let mut broken = all.clone();
        broken[0].0 = "database/orders/other".into();
        assert!(
            select_cached_role(&broken, "database/orders/other")
                .unwrap_err()
                .contains("inconsistent")
        );
    }

    fn fresh_lease(id: &str) -> Result<DynamicLease, VaultError> {
        Ok(lease(id, 3600, true))
    }

    fn seeded_config(now: chrono::DateTime<chrono::Utc>) -> crate::config::Config {
        let mut config = fresh_config();
        // A fresh entry (would be a cache hit), plus unrelated ones, one expired
        config.insert_vault_credentials_for_test(cached(
            "database",
            "orders",
            "reader",
            "database/creds/reader/old",
            now,
            3600,
        ));
        config.insert_vault_credentials_for_test(cached(
            "database",
            "orders",
            "writer",
            "database/creds/writer/keep",
            now - chrono::Duration::days(2),
            60,
        ));
        config
    }

    /// A cache hit is forcibly replaced by exactly one fresh issuance; only that
    /// key changes, other (even expired) entries stay; the output names the key
    /// and TTL and nothing secret.
    #[tokio::test]
    async fn test_refresh_replaces_only_the_selected_key_with_one_request() {
        let now = chrono::Utc::now();
        let mut config = seeded_config(now);
        let calls = AtomicUsize::new(0);
        let saved = std::cell::RefCell::new(Vec::new());
        let message = refresh_selected_role(
            &mut config,
            "reader",
            |role| {
                calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(role.key, "database/orders/reader");
                async { fresh_lease("database/creds/reader/new") }
            },
            |staged| {
                saved.borrow_mut().push(
                    staged
                        .cached_credentials
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>(),
                );
                Ok(())
            },
            chrono::Utc::now,
        )
        .await
        .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            message.contains("database/orders/reader") && message.contains("59m")
                || message.contains("1h00m"),
            "{message}"
        );
        assert!(
            !message.contains(CANARY) && !message.contains("old-secret"),
            "{message}"
        );
        let replaced = config
            .cached_vault_credentials_entry("database/orders/reader")
            .unwrap();
        assert_eq!(replaced.lease_id, "database/creds/reader/new");
        assert_eq!(replaced.password, CANARY);
        let expired = config
            .cached_vault_credentials_entry("database/orders/writer")
            .unwrap();
        assert_eq!(
            expired.lease_id, "database/creds/writer/keep",
            "unrelated expired entry untouched"
        );
        assert_eq!(saved.borrow().len(), 1, "persisted once");
        assert_eq!(saved.borrow()[0].len(), 2);
    }

    /// Nothing is requested for an unknown or ambiguous role; every failure
    /// (request, uncacheable lease, save) keeps the cache as it was and does
    /// not persist.
    #[tokio::test]
    async fn test_refresh_failures_change_nothing() {
        let now = chrono::Utc::now();
        let before = |config: &crate::config::Config| {
            let reader = config
                .cached_vault_credentials_entry("database/orders/reader")
                .unwrap();
            (
                reader.lease_id.clone(),
                config.list_cached_vault_credentials().len(),
            )
        };
        let fetched = AtomicUsize::new(0);
        let saved = AtomicUsize::new(0);

        macro_rules! refresh {
            ($config:expr, $selector:expr, $lease:expr, $save_ok:expr) => {
                refresh_selected_role(
                    &mut $config,
                    $selector,
                    |_| {
                        fetched.fetch_add(1, Ordering::SeqCst);
                        async { $lease }
                    },
                    |_| {
                        saved.fetch_add(1, Ordering::SeqCst);
                        if $save_ok {
                            Ok(())
                        } else {
                            Err("disk full".into())
                        }
                    },
                    chrono::Utc::now,
                )
                .await
            };
        }

        let mut config = seeded_config(now);
        config.insert_vault_credentials_for_test(cached(
            "database",
            "billing",
            "reader",
            "database/creds/reader/b",
            now,
            3600,
        ));
        let snapshot = before(&config);

        // Unknown / ambiguous / blank: no request, no write
        for selector in ["nobody", "reader", ""] {
            assert!(refresh!(config, selector, fresh_lease("x"), true).is_err());
        }
        assert_eq!(
            (fetched.load(Ordering::SeqCst), saved.load(Ordering::SeqCst)),
            (0, 0)
        );

        // Request fails (404/HTTP error): error, unchanged, nothing saved
        let error = refresh!(
            config,
            "database/orders/reader",
            Err::<DynamicLease, _>(VaultError::ApiError(
                "Vault API error (500) reading credentials for role 'reader'".into()
            )),
            true
        )
        .unwrap_err();
        assert!(error.contains("500") && !error.contains(CANARY), "{error}");
        // A lease that cannot be cached (no id): explicit error
        let error = refresh!(
            config,
            "database/orders/reader",
            Ok(lease("", 3600, true)),
            true
        )
        .unwrap_err();
        assert!(
            error.contains("cannot be cached") && error.contains("no lease id"),
            "{error}"
        );
        // A lease under the minimum TTL
        let error = refresh!(
            config,
            "database/orders/reader",
            Ok(lease("id", 5, true)),
            true
        )
        .unwrap_err();
        assert!(error.contains("cannot be cached"), "{error}");
        assert_eq!(saved.load(Ordering::SeqCst), 0);

        // Persistence fails: not a success, memory untouched
        let error = refresh!(
            config,
            "database/orders/reader",
            fresh_lease("database/creds/reader/new"),
            false
        )
        .unwrap_err();
        assert!(
            error.contains("disk full") && error.contains("unchanged"),
            "{error}"
        );
        assert_eq!(saved.load(Ordering::SeqCst), 1);
        assert_eq!(before(&config), snapshot);
        assert_eq!(
            fetched.load(Ordering::SeqCst),
            4,
            "exactly one request per attempt that got that far"
        );
    }

    #[tokio::test]
    async fn test_refresh_is_refused_before_authentication_when_caching_is_off() {
        let mut config = fresh_config();
        config.vault_credential_cache_enabled = false;
        let error = refresh_cached_role(&mut config, "reader")
            .await
            .unwrap_err();
        assert!(error.contains("disabled"), "{error}");
    }

    /// End to end over a loopback Vault and the real encrypted file: one
    /// request even though the entry was a valid hit, the new lease is on disk
    /// under the same token, the unrelated entry is still there.
    #[allow(clippy::await_holding_lock)] // serializes the one real cache file
    #[tokio::test]
    async fn test_refresh_persists_encrypted_and_reloads() {
        let _guard = crate::config::VAULT_CACHE_FILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut config = fresh_config();
        config.clear_vault_credentials().unwrap();
        let now = chrono::Utc::now();
        for entry in [
            cached(
                "database",
                "orders",
                "reader",
                "database/creds/reader/old",
                now,
                3600,
            ),
            cached(
                "database",
                "orders",
                "writer",
                "database/creds/writer/keep",
                now - chrono::Duration::days(2),
                60,
            ),
        ] {
            let key = crate::config::Config::vault_cache_key(
                &entry.mount_path,
                &entry.database_name,
                &entry.role_name,
            );
            config
                .replace_cached_vault_credentials_with(&key, entry, |s| {
                    crate::config::Config::save_vault_storage_with_token(s, TOKEN)
                })
                .unwrap();
        }
        let (addr, hits) = fake_vault(
            200,
            creds_body(
                r#","lease_id":"database/creds/reader/new","lease_duration":7200,"renewable":true"#,
            ),
        )
        .await;
        let auth = loopback_auth(&addr);

        let message = refresh_selected_role(
            &mut config,
            "database/orders/reader",
            |role| {
                let auth = auth.clone();
                async move {
                    fetch_dynamic_lease(
                        &auth,
                        &role.mount_path,
                        &role.database_name,
                        &role.role_name,
                    )
                    .await
                }
            },
            |staged| crate::config::Config::save_vault_storage_with_token(staged, TOKEN),
            chrono::Utc::now,
        )
        .await
        .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(
            message.contains("database/orders/reader") && !message.contains(CANARY),
            "{message}"
        );

        // A fresh process view of the file, with the same token
        let mut reloaded = fresh_config();
        assert!(
            reloaded
                .try_reload_vault_credentials_with_token(TOKEN)
                .is_ok()
        );
        assert_eq!(
            reloaded
                .cached_vault_credentials_entry("database/orders/reader")
                .unwrap()
                .lease_id,
            "database/creds/reader/new"
        );
        assert_eq!(
            reloaded
                .cached_vault_credentials_entry("database/orders/writer")
                .unwrap()
                .lease_id,
            "database/creds/writer/keep"
        );

        // Another token cannot read it, and refuses to overwrite it
        let mut other = fresh_config();
        assert_eq!(
            other.try_reload_vault_credentials_with_token("hvs.other"),
            Err(crate::config::VaultCacheLock::WrongToken)
        );
        assert!(other.list_cached_vault_credentials().is_empty());
        let on_disk =
            std::fs::read(crate::config::Config::get_vault_credentials_path().unwrap()).unwrap();
        assert!(
            reloaded
                .try_reload_vault_credentials_with_token(TOKEN)
                .is_ok()
        );
        assert_eq!(
            on_disk,
            std::fs::read(crate::config::Config::get_vault_credentials_path().unwrap()).unwrap()
        );
        config.clear_vault_credentials().unwrap();
    }

    // -- token rotation -----------------------------------------------------

    fn write_cache_with(token: &str, role: &str) -> Vec<u8> {
        let mut config = fresh_config();
        config.insert_vault_credentials_for_test(cached(
            "database",
            "orders",
            role,
            "database/creds/old/lease",
            chrono::Utc::now(),
            3600,
        ));
        let storage = {
            let mut sink = None;
            config
                .replace_cached_vault_credentials_with(
                    &format!("database/orders/{role}"),
                    cached(
                        "database",
                        "orders",
                        role,
                        "database/creds/old/lease",
                        chrono::Utc::now(),
                        3600,
                    ),
                    |staged| {
                        sink = Some(staged.clone());
                        Ok(())
                    },
                )
                .unwrap();
            sink.unwrap()
        };
        crate::config::Config::save_vault_storage_with_token(&storage, token).unwrap();
        std::fs::read(crate::config::Config::get_vault_credentials_path().unwrap()).unwrap()
    }

    fn cache_bytes() -> Vec<u8> {
        std::fs::read(crate::config::Config::get_vault_credentials_path().unwrap()).unwrap()
    }

    /// After a new `vault login` the old file no longer decrypts. The next
    /// connection issues one lease, starts a fresh cache with the new token and
    /// the one after that is a cache hit.
    #[allow(clippy::await_holding_lock)] // serializes the one real cache file
    #[tokio::test]
    async fn test_rotated_token_starts_a_fresh_cache_then_hits_it() {
        let _guard = crate::config::VAULT_CACHE_FILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut config = fresh_config();
        config.clear_vault_credentials().unwrap();
        let old_file = write_cache_with("hvs.previous-login", "writer");
        let (addr, hits) = fake_vault(
            200,
            creds_body(
                r#","lease_id":"database/creds/reader/new","lease_duration":3600,"renewable":true"#,
            ),
        )
        .await;
        let auth = loopback_auth(&addr);

        for expected_hits in [1, 1] {
            let (_, info) = get_dynamic_credentials_with_caching_with_auth(
                "database",
                "orders",
                "reader",
                &mut config,
                &auth,
            )
            .await
            .unwrap();
            assert_eq!(info.lease_id, "database/creds/reader/new");
            assert_eq!(
                hits.load(Ordering::SeqCst),
                expected_hits,
                "one lease, then a hit"
            );
        }
        let new_file = cache_bytes();
        assert_ne!(new_file, old_file, "the file was replaced");
        let mut reread = fresh_config();
        assert!(
            reread
                .try_reload_vault_credentials_with_token(TOKEN)
                .is_ok()
        );
        assert!(
            reread
                .cached_vault_credentials_entry("database/orders/reader")
                .is_some()
        );
        assert!(
            reread
                .cached_vault_credentials_entry("database/orders/writer")
                .is_none(),
            "the old token's entries are gone with the old file"
        );
        config.clear_vault_credentials().unwrap();
    }

    /// If Vault rejects the request the old file is not touched, and the next
    /// attempt (with a Vault that works) still finds it as it was.
    #[allow(clippy::await_holding_lock)] // serializes the one real cache file
    #[tokio::test]
    async fn test_failed_request_leaves_a_rotated_cache_file_alone() {
        let _guard = crate::config::VAULT_CACHE_FILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut config = fresh_config();
        config.clear_vault_credentials().unwrap();
        let old_file = write_cache_with("hvs.previous-login", "writer");
        let (addr, hits) = fake_vault(403, r#"{"errors":["permission denied"]}"#.to_string()).await;

        let result = get_dynamic_credentials_with_caching_with_auth(
            "database",
            "orders",
            "reader",
            &mut config,
            &loopback_auth(&addr),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            cache_bytes(),
            old_file,
            "a rejected token never replaces the file"
        );
        assert_eq!(
            config.vault_cache_lock(),
            Some(crate::config::VaultCacheLock::WrongToken)
        );
        config.clear_vault_credentials().unwrap();
    }

    /// The rotation shortcut is for "does not decrypt" only: a newer-format file
    /// (right token) and an unparsable one are kept and the write is refused,
    /// while the connection itself still gets its credentials.
    #[allow(clippy::await_holding_lock)] // serializes the one real cache file
    #[tokio::test]
    async fn test_other_lock_reasons_are_never_replaced() {
        let _guard = crate::config::VAULT_CACHE_FILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path = crate::config::Config::get_vault_credentials_path().unwrap();
        let encrypt = |plain: &str| {
            dbcrust_secrets::legacy::vault_encryption::encrypt_data_with_token(
                plain.as_bytes(),
                TOKEN,
            )
            .unwrap()
        };
        let cases = [
            ("newer format", encrypt("lease_format = 2\n")),
            ("malformed content", encrypt("this is = = not toml")),
            ("too short to be a cache", b"short".to_vec()),
        ];
        let (addr, _) = fake_vault(
            200,
            creds_body(
                r#","lease_id":"database/creds/reader/x","lease_duration":3600,"renewable":true"#,
            ),
        )
        .await;
        for (name, bytes) in cases {
            let mut config = fresh_config();
            config.clear_vault_credentials().unwrap();
            std::fs::write(&path, &bytes).unwrap();
            let (creds, _) = get_dynamic_credentials_with_caching_with_auth(
                "database",
                "orders",
                "reader",
                &mut config,
                &loopback_auth(&addr),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: the connection must still work: {e}"));
            assert_eq!(creds.username, "v-reader");
            assert_eq!(cache_bytes(), bytes, "{name}: the file must stay as it was");
            assert!(config.vault_cache_is_locked(), "{name}");
        }
        fresh_config().clear_vault_credentials().unwrap();
    }

    #[test]
    fn test_vcr_explains_an_unreadable_cache_without_inventing_a_selection() {
        use crate::config::VaultCacheLock::*;
        let rotated = unreadable_cache_message(WrongToken);
        assert!(
            rotated.contains("different Vault token") && rotated.contains("vault://"),
            "{rotated}"
        );
        for other in [Unreadable, Malformed, NewerFormat, NoToken] {
            let text = unreadable_cache_message(other);
            assert!(
                text.contains(other.reason()) && text.contains("left untouched"),
                "{text}"
            );
        }
    }

    #[test]
    fn test_status_message_matches_the_reason() {
        use crate::config::VaultCacheLock::*;
        // No token known yet: no advice to clear anything
        let waiting = NoToken.status_message();
        assert!(!waiting.contains("vcc"), "{waiting}");
        assert!(waiting.contains("no Vault token"), "{waiting}");
        assert!(WrongToken.status_message().contains("vcc"));
        assert!(Malformed.status_message().contains("vcc"));
    }

    /// A two-route fake Vault serving `/v1/{mount}/creds/{role}` and
    /// `/v1/{mount}/config/{db}` so `resolve_vault_login` can be tested end to end.
    async fn fake_vault_login_server(creds_json: String, config_json: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let creds_json = creds_json.clone();
                let config_json = config_json.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("");
                    let (status, body) = if path.contains("/creds/") {
                        (200, creds_json)
                    } else if path.contains("/config/") {
                        (200, config_json)
                    } else {
                        (404, r#"{"errors":["not found"]}"#.to_string())
                    };
                    let response = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{address}")
    }

    #[allow(clippy::await_holding_lock)] // serializes the one real cache file
    #[tokio::test]
    async fn test_resolve_vault_login_preserves_template_options_and_respects_no_persist() {
        let _guard = crate::config::VAULT_CACHE_FILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut config = fresh_config();
        config.clear_vault_credentials().unwrap();

        let creds = creds_body(
            r#","lease_id":"database/creds/ro/lease-1","lease_duration":3600,"renewable":true"#,
        );
        let db_cfg = r#"{"data":{"connection_details":{"connection_url":"postgresql://{{username}}:{{password}}@db.prod.internal:5433/orders?sslmode=verify-full&connect_timeout=10"}}}"#
            .to_string();
        let addr = fake_vault_login_server(creds, db_cfg).await;
        let auth = loopback_auth(&addr);

        // No-persist mode (GUI "test connection") must return full ConnectionInfo
        // including template options, without writing the credential cache.
        let test_login = resolve_vault_login("database", "orders", "ro", &auth, None)
            .await
            .unwrap();
        assert_eq!(
            test_login.connection_url,
            format!(
                "postgresql://v-reader:{CANARY}@db.prod.internal:5433/orders?sslmode=verify-full&connect_timeout=10"
            )
        );
        assert_eq!(
            test_login.connection_info.host.as_deref(),
            Some("db.prod.internal")
        );
        assert_eq!(test_login.connection_info.port, Some(5433));
        assert_eq!(
            test_login.connection_info.database.as_deref(),
            Some("orders")
        );
        assert_eq!(
            test_login.connection_info.username.as_deref(),
            Some("v-reader")
        );
        assert_eq!(test_login.connection_info.password.as_deref(), Some(CANARY));
        assert!(test_login.connection_info.use_tls);
        assert_eq!(
            test_login
                .connection_info
                .options
                .get("sslmode")
                .map(String::as_str),
            Some("verify-full")
        );
        assert_eq!(
            test_login
                .connection_info
                .options
                .get("connect_timeout")
                .map(String::as_str),
            Some("10")
        );
        assert_eq!(
            test_login
                .connection_info
                .options
                .get("vault_mount")
                .map(String::as_str),
            Some("database")
        );
        assert_eq!(
            test_login
                .connection_info
                .options
                .get("vault_database")
                .map(String::as_str),
            Some("orders")
        );
        assert_eq!(
            test_login
                .connection_info
                .options
                .get("vault_role")
                .map(String::as_str),
            Some("ro")
        );
        let cache_path = crate::config::Config::get_vault_credentials_path().unwrap();
        assert!(
            !cache_path.exists(),
            "no-persist mode must not create the Vault credential cache"
        );

        // Normal mode (with config) persists the credentials and keeps the same ConnectionInfo.
        let open_login = resolve_vault_login("database", "orders", "ro", &auth, Some(&mut config))
            .await
            .unwrap();
        assert_eq!(
            open_login.connection_info.options.get("sslmode"),
            Some(&"verify-full".to_string())
        );
        assert!(cache_path.exists(), "open mode caches the lease");
        config.clear_vault_credentials().unwrap();
    }

    #[test]
    fn a_resolved_login_never_prints_its_password() {
        let url = "postgres://v-user:s3cret-pw@db.example/shop";
        let login = ResolvedVaultLogin {
            connection_url: url.into(),
            connection_info: dbcrust_core::database::ConnectionInfo::parse_url(url).unwrap(),
            lease: VaultLeaseInfo {
                lease_id: String::new(),
                lease_duration: 60,
                renewable: false,
            },
        };
        assert!(!format!("{login:?}").contains("s3cret-pw"));
    }
}
