//! [`Backend`] on the vendored `oracledb` thin client.

use crate::backend::{Backend, Cells, Failure, FailureKind, Interrupt, Limits, Opened, Outcome};
use crate::target::Target;
use crate::value;
use oracledb::{BreakHandle, Config, Connection, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Rows asked for in one round trip.
const FETCH_ROWS: usize = 500;

/// Open a session. Blocks, with no overall limit: the caller bounds it.
pub(crate) fn connect(target: &Target) -> Result<Opened, Failure> {
    dbcrust_core::tls::install_default_crypto_provider();
    let mut config = Config::default()
        .set_credentials(&target.user, &target.password)
        .set_connect_string(&target.descriptor())
        .map_err(failure)?
        .set_program("dbcrust")
        .map_err(failure)?
        .set_driver_name("dbcrust")
        .set_transport_connect_timeout(Some(target.connect_timeout));
    if let Some(wallet) = &target.wallet {
        config = config.set_wallet_location(wallet.as_str());
    }
    if let Some(password) = &target.wallet_password {
        config = config.set_wallet_password(password);
    }
    let connection = oracledb::connect(config).map_err(failure)?;
    let handle = connection.break_handle().map_err(failure)?;
    let server_version = connection.version().map_err(failure)?.to_string();
    let mut thin = Thin {
        connection,
        handle: handle.clone(),
    };
    if target.read_only {
        // A second line behind the guard and the per-statement read-only
        // transaction, on the servers that have it (23ai); older ones refuse
        // the parameter
        if let Err(failure) = thin.execute("ALTER SESSION SET READ_ONLY = TRUE") {
            if failure.kind == FailureKind::Lost {
                return Err(failure);
            }
            tracing::debug!(
                "[Oracle] no read-only session on this server: {}",
                failure.message
            );
        }
    }
    Ok(Opened {
        backend: Box::new(thin),
        interrupt: Arc::new(Handle(handle)),
        server_version,
    })
}

struct Handle(BreakHandle);

impl Interrupt for Handle {
    fn interrupt(&self, grace: Duration) {
        self.0.interrupt(grace);
    }
}

struct Thin {
    connection: Connection,
    handle: BreakHandle,
}

impl Backend for Thin {
    fn statement(
        &mut self,
        sql: &str,
        limits: Limits,
        cancel: &AtomicBool,
    ) -> Result<Outcome, Failure> {
        // one row past the limit is enough to know there are more
        let batch = match limits.rows {
            0 => FETCH_ROWS,
            rows => rows.saturating_add(1).min(FETCH_ROWS),
        };
        let batch = u32::try_from(batch).unwrap_or(1);
        let mut statement = self
            .connection
            .statement(sql)
            .map_err(failure)?
            .fetch_array_size(batch)
            .prefetch_rows(batch)
            .fetch_lobs()
            .build()
            .map_err(failure)?;
        if let Some(name) = statement.bind_names().first() {
            return Err(Failure::statement(format!(
                "bind variables are not supported (:{name}): write the value in the statement"
            )));
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(Failure::interrupted());
        }
        if !statement.is_query() {
            let dml = statement.is_dml();
            let result = statement.execute(&[]).map_err(failure)?;
            return Ok(Outcome {
                rows_affected: dml.then(|| result.rows_affected()),
                ..Outcome::default()
            });
        }

        let mut cursor = statement.query(&[]).map_err(failure)?;
        let metadata = cursor.columns().to_vec();
        let mut outcome = Outcome {
            columns: metadata
                .iter()
                .map(|column| column.name().to_string())
                .collect(),
            ..Outcome::default()
        };
        let mut read_lobs = Vec::new();
        loop {
            if limits.rows > 0 && outcome.rows.len() == limits.rows {
                if limits.report_cut {
                    outcome.cut = cursor.next().transpose().map_err(failure)?.is_some();
                }
                break;
            }
            if cancel.load(Ordering::SeqCst) {
                return Err(Failure::interrupted());
            }
            let Some(row) = cursor.next() else {
                break;
            };
            let mut row = row.map_err(failure)?;
            let cells = metadata
                .iter()
                .enumerate()
                .map(|(index, column)| {
                    value::cell(&mut row, index, column, limits.lob_bytes, &mut read_lobs)
                })
                .collect::<Result<Cells, _>>()?;
            outcome.rows.push(cells);
        }
        Ok(outcome)
    }

    fn query(
        &mut self,
        sql: &str,
        params: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Cells>, Failure> {
        let params: Vec<&dyn oracledb::ToDbValue> = params
            .iter()
            .map(|param| param as &dyn oracledb::ToDbValue)
            .collect();
        let cursor = self.connection.query(sql, &params).map_err(failure)?;
        let metadata = cursor.columns().to_vec();
        let mut rows = Vec::new();
        let mut read_lobs = Vec::new();
        for row in cursor {
            if cancel.load(Ordering::SeqCst) {
                return Err(Failure::interrupted());
            }
            let mut row = row.map_err(failure)?;
            rows.push(
                metadata
                    .iter()
                    .enumerate()
                    .map(|(index, column)| {
                        value::cell(
                            &mut row,
                            index,
                            column,
                            value::SCREEN_LOB_BYTES,
                            &mut read_lobs,
                        )
                    })
                    .collect::<Result<Cells, _>>()?,
            );
        }
        Ok(rows)
    }

    fn parse(&mut self, sql: &str) -> Result<(), Failure> {
        let mut statement = self
            .connection
            .statement(sql)
            .map_err(failure)?
            .exclude_from_cache()
            .build()
            .map_err(failure)?;
        // Parsing DDL or PL/SQL runs it, and the client does not know every
        // such statement (RENAME, PURGE, FLASHBACK…): allow what it knows to
        // be a query or DML
        if !(statement.is_query() || statement.is_dml()) {
            return Err(Failure::statement(crate::NOT_CHECKABLE));
        }
        statement.ensure_fully_parsed().map_err(failure)
    }

    fn execute(&mut self, sql: &str) -> Result<(), Failure> {
        self.connection
            .execute(sql, &[])
            .map(|_| ())
            .map_err(failure)
    }

    fn commit(&mut self) -> Result<(), Failure> {
        self.connection.commit().map_err(failure)
    }

    fn rollback(&mut self) -> Result<(), Failure> {
        self.connection.rollback().map_err(failure)
    }

    fn reset_interrupt(&mut self) {
        self.handle.clear();
    }

    fn close(&mut self) {
        self.handle.clear();
        if let Err(error) = self.connection.close() {
            tracing::debug!("[Oracle] closing the session failed: {error}");
        }
    }
}

/// Database errors after which the session is gone.
fn ends_the_session(code: usize) -> bool {
    matches!(
        code,
        // killed, logged off, not connected, lost contact, idle limit
        28 | 1012 | 1092 | 2396 | 3113 | 3114 | 3135
    )
}

/// What the client reported, and what it leaves of the session.
pub(crate) fn failure(error: oracledb::Error) -> Failure {
    let (kind, message) = match error.kind() {
        ErrorKind::DbError(db) => (
            if ends_the_session(db.code()) {
                FailureKind::Lost
            } else {
                FailureKind::Statement
            },
            with_position(db.message().trim_end(), db.offset()),
        ),
        ErrorKind::CallInterrupted | ErrorKind::CallTimeoutExceeded => {
            (FailureKind::Interrupted, error.to_string())
        }
        ErrorKind::ServerVersionNotSupported => (
            FailureKind::Lost,
            "server older than Oracle 12.1; DBCrust's Oracle connector supports 19c and later"
                .to_string(),
        ),
        // the client gave up in the middle of an answer: the session with it
        ErrorKind::NotImplemented(what) => (FailureKind::Lost, not_implemented(what)),
        // refused before anything was sent
        ErrorKind::EmptyStatement
        | ErrorKind::MissingBindValue(_)
        | ErrorKind::WrongNumPositionalBinds(..)
        | ErrorKind::ParseError(..)
        | ErrorKind::UnsupportedConversion(..)
        | ErrorKind::InvalidColumnIndex(_)
        | ErrorKind::InvalidColumnName(_)
        | ErrorKind::ValueWasNull => (FailureKind::Statement, error.to_string()),
        ErrorKind::UnsupportedDbType(db_type) => (
            FailureKind::Lost,
            format!(
                "the Oracle thin client cannot read {db_type:?} columns: convert the column in \
                 the query (XMLSERIALIZE(col AS CLOB) for XMLTYPE)"
            ),
        ),
        // an unknown state: the session is not used again
        _ => (FailureKind::Lost, with_causes(&error)),
    };
    Failure {
        message,
        kind,
        in_doubt: false,
    }
}

/// What the client cannot do, and what to do about it where that is known.
fn not_implemented(what: &str) -> String {
    let advice = if what.contains("Network Encryption") {
        " (a server that requires it needs oracle+tcps:// instead)"
    } else if what.contains("time zone") {
        " (CAST a TIMESTAMP WITH LOCAL TIME ZONE column to TIMESTAMP WITH TIME ZONE)"
    } else {
        ""
    };
    format!("not supported by the Oracle thin client: {what}{advice}")
}

/// The client names only the step that failed (`stream operation failed`); the
/// cause says why (connection refused, certificate not trusted).
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        let text = next.to_string();
        if !message.contains(&text) {
            message = format!("{message}: {text}");
        }
        cause = next.source();
    }
    message
}

/// Oracle reports where in the statement an error is; say it when it is not
/// the first character.
fn with_position(message: &str, offset: usize) -> String {
    if offset == 0 {
        message.to_string()
    } else {
        format!("{message} (at character {})", offset + 1)
    }
}
