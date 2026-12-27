//-----------------------------------------------------------------------------
// break_handle.rs
//
// Added by DBCrust (see DBCRUST_PATCH.md); not part of the upstream crate.
//
// Interrupts the call that is running on a connection from another thread.
//-----------------------------------------------------------------------------

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// How often a waiting read looks at the handle.
pub(crate) const BREAK_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long the server has to acknowledge an interrupt sent because the call
/// timeout expired.
pub(crate) const DEFAULT_RECOVERY_GRACE: Duration = Duration::from_secs(10);

/// Interrupts the call that is running on one connection, obtained from
/// [Connection::break_handle()](`crate::Connection::break_handle`).
///
/// The handle never touches the socket and never takes the connection's lock:
/// it only leaves a request that the thread waiting for the server picks up.
/// That thread sends the interrupt marker itself, so a TLS stream is used by
/// one thread only. The call fails with
/// [ErrorKind::CallInterrupted](`crate::ErrorKind::CallInterrupted`) and the
/// connection stays usable; if the server does not answer the interrupt within
/// the grace period, the connection is closed.
#[derive(Clone, Debug, Default)]
pub struct BreakHandle(Arc<AtomicU64>);

impl BreakHandle {
    /// Asks for the running call to be interrupted. A request made while no
    /// call is waiting for the server applies to the next one, so
    /// [clear()](`BreakHandle::clear`) it before starting unrelated work.
    pub fn interrupt(&self, grace: Duration) {
        let millis = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
        self.0.store(millis.max(1), Ordering::SeqCst);
    }

    /// Drops a request that has not been picked up.
    pub fn clear(&self) {
        self.0.store(0, Ordering::SeqCst);
    }

    /// Takes a pending request, returning its grace period.
    pub(crate) fn take(&self) -> Option<Duration> {
        match self.0.swap(0, Ordering::SeqCst) {
            0 => None,
            millis => Some(Duration::from_millis(millis)),
        }
    }
}
