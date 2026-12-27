//! Where to connect: a validated [`Target`] from a [`ConnectionInfo`].
//!
//! The client library panics on some malformed input, and release builds abort
//! on a panic, so every part is checked here again (the URL parser already did,
//! but a `ConnectionInfo` can also be built by other code). The library only
//! ever gets a full `(DESCRIPTION=…)` descriptor: its Easy Connect parser cuts
//! names at a `-`.

use dbcrust_core::database::{
    ConnectionInfo, DatabaseError, ORACLE_SID_OPTION, ORACLE_TCP_PORT, ORACLE_TCPS_PORT,
    connection_read_only, validate_oracle_host, validate_oracle_name,
};
use std::time::Duration;

/// Rows kept from one result unless `max_rows` says otherwise.
pub(crate) const DEFAULT_MAX_ROWS: usize = 100_000;
/// The bound on a whole connection attempt unless `connect_timeout` says
/// otherwise.
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub host: String,
    pub port: u16,
    /// Service name, or SID when `sid`.
    pub service: String,
    pub sid: bool,
    pub tcps: bool,
    pub user: String,
    pub password: String,
    /// Folder of an `ewallet.pem`.
    pub wallet: Option<String>,
    pub wallet_password: Option<String>,
    pub connect_timeout: Duration,
    pub max_rows: usize,
    pub autocommit: bool,
    pub read_only: bool,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("descriptor", &self.descriptor())
            .field("user", &self.user)
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

impl Target {
    pub(crate) fn from_info(info: &ConnectionInfo) -> Result<Self, DatabaseError> {
        let option = |key: &str| {
            info.options
                .get(key)
                .map(String::as_str)
                .filter(|value| !value.is_empty())
        };
        let invalid = |message: &str| DatabaseError::InvalidUrl(message.to_string());

        let host = info.host.as_deref().unwrap_or_default();
        let host = if host.contains(':') && !host.starts_with('[') {
            validate_oracle_host(&format!("[{host}]"))?
        } else {
            validate_oracle_host(host)?
        };
        let sid = option(ORACLE_SID_OPTION) == Some("true");
        let service = validate_oracle_name(
            info.database.as_deref().unwrap_or_default(),
            if sid { "SID" } else { "service name" },
        )?;
        let tcps = info.use_tls || option("tls") == Some("tcps");
        if tcps && rustls::pki_types::ServerName::try_from(host.as_str()).is_err() {
            return Err(invalid(
                "this host name cannot be checked against a TLS certificate",
            ));
        }
        let port = info.port.unwrap_or(if tcps {
            ORACLE_TCPS_PORT
        } else {
            ORACLE_TCP_PORT
        });

        let user = info.username.clone().unwrap_or_default();
        if user.is_empty() {
            return Err(DatabaseError::ConnectionError(
                "Oracle needs a user name (oracle://user@host/SERVICE)".to_string(),
            ));
        }
        if user.trim_matches('"').eq_ignore_ascii_case("sys") {
            return Err(invalid(
                "connecting as SYS (SYSDBA) is not supported: use an ordinary database user",
            ));
        }
        let password = info.password.clone().unwrap_or_default();
        if password.is_empty() {
            return Err(DatabaseError::ConnectionError(
                "Oracle needs a password: put it in the URL, save the session or use `vault://`"
                    .to_string(),
            ));
        }

        let connect_timeout = match option("connect_timeout") {
            Some(value) => value
                .parse::<u64>()
                .ok()
                .filter(|secs| (1..=600).contains(secs))
                .map(Duration::from_secs)
                .ok_or_else(|| invalid("connect_timeout is 1 to 600 seconds"))?,
            None => DEFAULT_CONNECT_TIMEOUT,
        };
        let max_rows = match option("max_rows") {
            Some(value) => value
                .parse::<usize>()
                .map_err(|_| invalid("max_rows is a number of rows (0 = no limit)"))?,
            None => DEFAULT_MAX_ROWS,
        };

        Ok(Self {
            host,
            port,
            service,
            sid,
            tcps,
            user,
            password,
            wallet: option("wallet").map(str::to_string),
            wallet_password: option("wallet_password").map(str::to_string),
            connect_timeout,
            max_rows,
            autocommit: option("autocommit") != Some("false"),
            read_only: connection_read_only(&info.options),
        })
    }

    /// The connect descriptor.
    pub(crate) fn descriptor(&self) -> String {
        format!(
            "(DESCRIPTION=(ADDRESS=(PROTOCOL={})(HOST={})(PORT={}))(CONNECT_DATA=({}={})))",
            if self.tcps { "TCPS" } else { "TCP" },
            self.host,
            self.port,
            if self.sid { "SID" } else { "SERVICE_NAME" },
            self.service
        )
    }
}
