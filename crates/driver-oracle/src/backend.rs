//! What the session needs from an Oracle client library.
//!
//! [`thin`](crate::thin) implements it with the `oracledb` thin client. Another
//! implementation (ODPI-C over Oracle Instant Client, for Oracle 11g or Native
//! Network Encryption) would plug in here; the session, the transaction rules
//! and the catalog queries do not know which one they talk to.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// One catalog or result row, NULL as `None`.
pub(crate) type Cells = Vec<Option<String>>;

/// How a statement failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// The statement failed; the session is fine.
    Statement,
    /// The call was interrupted; the session is fine.
    Interrupted,
    /// The session cannot be used any more.
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failure {
    pub message: String,
    pub kind: FailureKind,
    /// A commit was sent and its outcome is not known.
    pub in_doubt: bool,
}

impl Failure {
    pub(crate) fn statement(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: FailureKind::Statement,
            in_doubt: false,
        }
    }

    pub(crate) fn interrupted() -> Self {
        Self {
            message: "the call was interrupted".to_string(),
            kind: FailureKind::Interrupted,
            in_doubt: false,
        }
    }

    pub(crate) fn lost(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: FailureKind::Lost,
            in_doubt: false,
        }
    }
}

/// How much of a result is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// Stop after this many rows (0 = read them all).
    pub rows: usize,
    /// Say whether there were more rows than `rows` (false when the caller
    /// finds out by itself).
    pub report_cut: bool,
    /// Bytes kept of one LOB value.
    pub lob_bytes: usize,
}

/// What a statement did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// Empty for a statement without a result set.
    pub columns: Vec<String>,
    pub rows: Vec<Cells>,
    /// `Limits::rows` stopped the read and there were more.
    pub cut: bool,
    /// Rows changed by an INSERT, UPDATE, DELETE or MERGE.
    pub rows_affected: Option<u64>,
}

pub(crate) trait Backend {
    /// Run one statement of the user's. `cancel` is looked at between rows.
    fn statement(
        &mut self,
        sql: &str,
        limits: Limits,
        cancel: &AtomicBool,
    ) -> Result<Outcome, Failure>;

    /// A query of DBCrust's own with `:1`, `:2`… parameters; every row.
    fn query(
        &mut self,
        sql: &str,
        params: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Cells>, Failure>;

    /// Have the server parse a statement without running it.
    fn parse(&mut self, sql: &str) -> Result<(), Failure>;

    /// A statement of DBCrust's own without a result.
    fn execute(&mut self, sql: &str) -> Result<(), Failure>;

    fn commit(&mut self) -> Result<(), Failure>;

    fn rollback(&mut self) -> Result<(), Failure>;

    /// Forget an interrupt that arrived after its call ended.
    fn reset_interrupt(&mut self);

    fn close(&mut self);
}

/// Stops the running call from another thread.
pub(crate) trait Interrupt: Send + Sync {
    /// The server has `grace` to acknowledge before the session is closed.
    fn interrupt(&self, grace: Duration);
}

/// An open session, as the worker thread gets it.
pub(crate) struct Opened {
    pub backend: Box<dyn Backend>,
    pub interrupt: Arc<dyn Interrupt>,
    /// `19.3.0.0.0`
    pub server_version: String,
}

/// Opens a session. Blocks; runs on the worker thread.
pub(crate) type Connector = Arc<dyn Fn() -> Result<Opened, Failure> + Send + Sync>;
