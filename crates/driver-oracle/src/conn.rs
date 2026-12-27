//! The session: one OS thread that owns the Oracle connection.
//!
//! The client is synchronous and one call runs at a time, so a dedicated thread
//! holds the connection (temporary tables, `ALTER SESSION` and open
//! transactions persist, as in SQL*Plus) and the async side talks to it over a
//! channel. Ctrl-C and the query timeout interrupt the running call; a server
//! that does not answer gets its connection closed. The client has no time
//! limit on a whole connection attempt, so this side bounds it too: an attempt
//! that hangs is left behind on its thread.

use crate::backend::{Cells, Connector, Failure, FailureKind, Interrupt, Limits, Opened, Outcome};
use crate::transaction::{COMMIT_UNKNOWN, TransactionState, Transactions};
use dbcrust_core::database::{DatabaseError, interrupt_flag, query_timeout};
use dbcrust_core::password_sanitizer::redact_text;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tracing::warn;

/// How often a waiting request looks at Ctrl-C and the deadline.
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long the server has to acknowledge an interrupt.
pub(crate) const INTERRUPT_GRACE: Duration = Duration::from_secs(5);
/// The most the caller waits beyond that for the worker to report back.
const GIVE_UP_MARGIN: Duration = Duration::from_secs(2);
/// The bound on a catalog query (it is not subject to the user's timeout).
const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
/// How long closing may take.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// What is added to the error when the session did not survive it.
const SESSION_LOST: &str = "the session was closed (what was not committed is rolled back); \
                            the next statement reconnects";
/// What the next statement gets when a transaction was lost without the user
/// having seen it.
const LOST_TRANSACTION: &str = "the previous Oracle session was lost with a transaction open: its \
                                uncommitted changes were rolled back. Nothing was run: run the \
                                statement again to go on in a new session";
/// Run on every new session, before anything else.
const CURRENT_SCHEMA: &str = "SELECT SYS_CONTEXT('USERENV','CURRENT_SCHEMA') FROM dual";

#[derive(Debug, Clone)]
pub(crate) struct Settings {
    /// `host:port/service`, for messages.
    pub place: String,
    pub autocommit: bool,
    pub read_only: bool,
    pub connect_timeout: Duration,
    /// The broker's hardening timeout.
    pub hardened_timeout: Option<Duration>,
    /// [`INTERRUPT_GRACE`].
    pub interrupt_grace: Duration,
}

enum Work {
    Statement { sql: String, limits: Limits },
    Query { sql: String, params: Vec<String> },
    Parse(String),
}

enum Reply {
    Statement(Outcome),
    Rows(Vec<Cells>),
    Parsed,
}

struct Job {
    work: Work,
    cancel: Arc<AtomicBool>,
    reply: oneshot::Sender<Result<Reply, Failure>>,
}

enum Message {
    Run(Job),
    Close(oneshot::Sender<()>),
}

type Answer = oneshot::Receiver<Result<Reply, Failure>>;

struct Worker {
    jobs: Sender<Message>,
    interrupt: Arc<dyn Interrupt>,
    /// The answer of the running request. It stays here until it is read, so
    /// the next request waits for one whose future was dropped.
    pending: Option<Answer>,
    transaction: Arc<TransactionState>,
}

/// What a new session reports.
struct Hello {
    interrupt: Arc<dyn Interrupt>,
    server_version: String,
    current_schema: String,
}

type Ready = oneshot::Sender<Result<Hello, Failure>>;

pub(crate) struct Session {
    connector: Connector,
    settings: Settings,
    /// Held for the whole of a request: one call runs at a time, and an
    /// interrupt always belongs to the request that sends it.
    worker: tokio::sync::Mutex<Option<Worker>>,
    closed: AtomicBool,
    /// A transaction was lost and nobody was told yet.
    lost_transaction: AtomicBool,
    server_version: StdMutex<String>,
    current_schema: StdMutex<String>,
}

/// Stops the request when the future waiting for it is dropped.
struct Abandon {
    interrupt: Arc<dyn Interrupt>,
    cancel: Arc<AtomicBool>,
    grace: Duration,
    armed: bool,
}

impl Drop for Abandon {
    fn drop(&mut self) {
        if self.armed {
            // before the interrupt: the worker reads it after forgetting one
            self.cancel.store(true, Ordering::SeqCst);
            self.interrupt.interrupt(self.grace);
        }
    }
}

/// Why a request was stopped from this side.
#[derive(Clone, Copy)]
enum Stop {
    Interrupted,
    TimedOut(Duration),
}

impl Stop {
    /// `lost`: the session did not survive; `committing`: and a commit was on
    /// its way.
    fn error(self, lost: bool, committing: bool) -> DatabaseError {
        let suffix = match (lost, committing) {
            (false, _) => String::new(),
            (true, false) => format!("; {SESSION_LOST}"),
            (true, true) => format!("; {COMMIT_UNKNOWN}; {SESSION_LOST}"),
        };
        match self {
            Self::Interrupted => DatabaseError::QueryError(format!("query interrupted{suffix}")),
            Self::TimedOut(limit) => DatabaseError::Timeout(format!(
                "query timed out after {}s and was cancelled{suffix}",
                limit.as_secs()
            )),
        }
    }
}

fn database_error(failure: Failure) -> DatabaseError {
    let message = redact_text(&failure.message);
    match failure.kind {
        FailureKind::Statement => DatabaseError::QueryError(message),
        FailureKind::Interrupted => DatabaseError::QueryError("query interrupted".to_string()),
        FailureKind::Lost => DatabaseError::ConnectionError(format!("{message}; {SESSION_LOST}")),
    }
}

fn gone() -> DatabaseError {
    DatabaseError::ConnectionError(format!("the Oracle session stopped; {SESSION_LOST}"))
}

impl Session {
    /// Connect now.
    pub(crate) async fn open(
        connector: Connector,
        settings: Settings,
    ) -> Result<Self, DatabaseError> {
        let session = Self {
            connector,
            settings,
            worker: tokio::sync::Mutex::new(None),
            closed: AtomicBool::new(false),
            lost_transaction: AtomicBool::new(false),
            server_version: StdMutex::new(String::new()),
            current_schema: StdMutex::new(String::new()),
        };
        let worker = session.spawn().await?;
        *session.worker.lock().await = Some(worker);
        Ok(session)
    }

    pub(crate) fn settings(&self) -> &Settings {
        &self.settings
    }

    pub(crate) fn server_version(&self) -> String {
        lock(&self.server_version).clone()
    }

    /// The schema unqualified names mean, as last read.
    pub(crate) fn current_schema(&self) -> String {
        lock(&self.current_schema).clone()
    }

    pub(crate) fn set_current_schema(&self, schema: String) {
        *lock(&self.current_schema) = schema;
    }

    async fn spawn(&self) -> Result<Worker, DatabaseError> {
        let (jobs, inbox) = channel();
        let (ready, mut opened) = oneshot::channel();
        let connector = self.connector.clone();
        let transaction = Arc::new(TransactionState::default());
        let transactions = Transactions::new(
            self.settings.autocommit,
            self.settings.read_only,
            transaction.clone(),
        );
        std::thread::Builder::new()
            .name("dbcrust-oracle".to_string())
            .spawn(move || worker(connector, transactions, inbox, ready))
            .map_err(|error| {
                DatabaseError::ConnectionError(format!(
                    "could not start the Oracle thread: {error}"
                ))
            })?;

        let interrupt = interrupt_flag();
        // only a Ctrl-C from now on counts
        let was_interrupted = interrupt.load(Ordering::Relaxed);
        let started = tokio::time::Instant::now();
        let limit = self.settings.connect_timeout;
        let outcome = loop {
            tokio::select! {
                outcome = &mut opened => break outcome,
                () = tokio::time::sleep(POLL_INTERVAL) => {
                    if !was_interrupted && interrupt.load(Ordering::Relaxed) {
                        return Err(DatabaseError::ConnectionError(
                            "connection interrupted".to_string(),
                        ));
                    }
                    if started.elapsed() >= limit {
                        return Err(DatabaseError::ConnectionError(format!(
                            "could not connect to {} within {}s (option connect_timeout)",
                            self.settings.place,
                            limit.as_secs()
                        )));
                    }
                }
            }
        };
        match outcome {
            Ok(Ok(hello)) => {
                *lock(&self.server_version) = hello.server_version;
                *lock(&self.current_schema) = hello.current_schema;
                Ok(Worker {
                    jobs,
                    interrupt: hello.interrupt,
                    pending: None,
                    transaction,
                })
            }
            Ok(Err(failure)) => Err(DatabaseError::ConnectionError(redact_text(
                &failure.message,
            ))),
            Err(_) => Err(DatabaseError::ConnectionError(
                "the Oracle thread stopped while connecting".to_string(),
            )),
        }
    }

    fn deadline(&self) -> Option<Duration> {
        match (query_timeout(), self.settings.hardened_timeout) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Run the user's statement: row limit, timeout and Ctrl-C apply.
    pub(crate) async fn run(&self, sql: &str, limits: Limits) -> Result<Outcome, DatabaseError> {
        let work = Work::Statement {
            sql: sql.to_string(),
            limits,
        };
        match self.dispatch(work, self.deadline(), true).await? {
            Reply::Statement(outcome) => Ok(outcome),
            _ => Err(gone()),
        }
    }

    /// Run a catalog query with `:1`… parameters: a fixed deadline, not cut by
    /// Ctrl-C.
    pub(crate) async fn query(
        &self,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Cells>, DatabaseError> {
        let work = Work::Query {
            sql: sql.to_string(),
            params: params.iter().map(|param| (*param).to_string()).collect(),
        };
        match self.dispatch(work, Some(METADATA_TIMEOUT), false).await {
            Ok(Reply::Rows(rows)) => Ok(rows),
            Ok(_) => Err(gone()),
            Err(DatabaseError::QueryError(message)) => Err(DatabaseError::MetadataError(message)),
            Err(error) => Err(error),
        }
    }

    /// Have the server parse a statement without running it.
    pub(crate) async fn parse(&self, sql: &str) -> Result<(), DatabaseError> {
        self.dispatch(Work::Parse(sql.to_string()), self.deadline(), true)
            .await
            .map(|_| ())
    }

    /// How long an interrupted request has to report back.
    fn give_up(&self) -> Duration {
        let grace = self.settings.interrupt_grace;
        grace + grace.min(GIVE_UP_MARGIN)
    }

    /// Forget a session that cannot be used any more. `told`: the caller gets
    /// an error that says so.
    fn discard(&self, slot: &mut Option<Worker>, told: bool) {
        if let Some(worker) = slot.take()
            && !told
            && worker.transaction.open.load(Ordering::SeqCst)
        {
            self.lost_transaction.store(true, Ordering::SeqCst);
        }
    }

    /// Wait for a request whose caller went away: it was told to stop, and the
    /// session is used again only if it did.
    async fn settle(&self, slot: &mut Option<Worker>) {
        let Some(answer) = slot.as_mut().and_then(|worker| worker.pending.as_mut()) else {
            return;
        };
        let survived = matches!(
            tokio::time::timeout(self.give_up(), answer).await,
            Ok(Ok(result)) if !matches!(&result, Err(failure) if failure.kind == FailureKind::Lost)
        );
        match slot.as_mut() {
            Some(worker) if survived => worker.pending = None,
            _ => self.discard(slot, false),
        }
    }

    async fn dispatch(
        &self,
        work: Work,
        deadline: Option<Duration>,
        interruptible: bool,
    ) -> Result<Reply, DatabaseError> {
        let mut slot = self.worker.lock().await;
        if self.closed.load(Ordering::Relaxed) {
            return Err(DatabaseError::ConnectionError(
                "the Oracle session is closed".to_string(),
            ));
        }
        self.settle(&mut slot).await;
        // a catalog query leaves the news for the user's own statement
        let users = matches!(work, Work::Statement { .. });
        if users && self.lost_transaction.swap(false, Ordering::SeqCst) {
            return Err(DatabaseError::ConnectionError(LOST_TRANSACTION.to_string()));
        }
        if slot.is_none() {
            let worker = self.spawn().await?;
            warn!("[Oracle] reconnected; settings made with ALTER SESSION are gone");
            *slot = Some(worker);
        }
        let Some(worker) = slot.as_mut() else {
            return Err(gone());
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let (reply, answer) = oneshot::channel();
        let job = Job {
            work,
            cancel: cancel.clone(),
            reply,
        };
        if worker.jobs.send(Message::Run(job)).is_err() {
            self.discard(&mut slot, users);
            return Err(gone());
        }
        let mut abandon = Abandon {
            interrupt: worker.interrupt.clone(),
            cancel,
            grace: self.settings.interrupt_grace,
            armed: true,
        };
        let transaction = worker.transaction.clone();
        let answer = worker.pending.insert(answer);
        let interrupt = interrupt_flag();
        let started = tokio::time::Instant::now();
        let finished = loop {
            tokio::select! {
                done = &mut *answer => break Ok(done),
                () = tokio::time::sleep(POLL_INTERVAL) => {
                    if interruptible && interrupt.load(Ordering::Relaxed) {
                        break Err(Stop::Interrupted);
                    }
                    if let Some(limit) = deadline {
                        if started.elapsed() >= limit {
                            break Err(Stop::TimedOut(limit));
                        }
                    }
                }
            }
        };

        let (result, lost) = match finished {
            Ok(Ok(Ok(reply))) => (Ok(reply), false),
            Ok(Ok(Err(failure))) => {
                let lost = failure.kind == FailureKind::Lost;
                (Err(database_error(failure)), lost)
            }
            Ok(Err(_)) => (Err(gone()), true),
            Err(stop) => {
                abandon.cancel.store(true, Ordering::SeqCst);
                abandon.interrupt.interrupt(self.settings.interrupt_grace);
                match tokio::time::timeout(self.give_up(), answer).await {
                    // it finished all the same: say what happened
                    Ok(Ok(Ok(reply))) => (Ok(reply), false),
                    Ok(Ok(Err(failure))) if failure.kind != FailureKind::Lost => {
                        (Err(stop.error(false, false)), false)
                    }
                    Ok(Ok(Err(failure))) => (
                        // the worker knows why, a commit in doubt included
                        Err(DatabaseError::ConnectionError(format!(
                            "{}; {}",
                            stop.error(false, false),
                            database_error(failure)
                        ))),
                        true,
                    ),
                    _ => {
                        let committing = transaction.committing.load(Ordering::SeqCst);
                        (Err(stop.error(true, committing)), true)
                    }
                }
            }
        };
        abandon.armed = false;
        if let Some(worker) = slot.as_mut() {
            worker.pending = None;
        }
        if lost {
            self.discard(&mut slot, users);
        }
        result
    }

    /// Roll back what is not committed and log off.
    pub(crate) async fn close(&self) {
        let mut slot = self.worker.lock().await;
        self.closed.store(true, Ordering::Relaxed);
        if let Some(worker) = slot.take() {
            let (reply, done) = oneshot::channel();
            if worker.jobs.send(Message::Close(reply)).is_ok() {
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, done).await;
            }
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

fn lock(mutex: &StdMutex<String>) -> std::sync::MutexGuard<'_, String> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The thread that owns the connection until the session is closed, dropped or
/// lost.
fn worker(
    connector: Connector,
    mut transactions: Transactions,
    inbox: Receiver<Message>,
    ready: Ready,
) {
    let opened = connector().and_then(|mut opened| {
        // part of connecting, so within `connect_timeout`
        let rows = opened
            .backend
            .query(CURRENT_SCHEMA, &[], &AtomicBool::new(false))?;
        let schema = rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next());
        Ok((opened, schema.flatten().unwrap_or_default()))
    });
    let mut backend = match opened {
        Ok((
            Opened {
                mut backend,
                interrupt,
                server_version,
            },
            current_schema,
        )) => {
            let hello = Hello {
                interrupt,
                server_version,
                current_schema,
            };
            // Nobody waits any more when the attempt took too long
            if ready.send(Ok(hello)).is_err() {
                backend.close();
                return;
            }
            backend
        }
        Err(failure) => {
            let _ = ready.send(Err(failure));
            return;
        }
    };

    let mut closing = None;
    while let Ok(message) = inbox.recv() {
        let job = match message {
            Message::Run(job) => job,
            Message::Close(reply) => {
                closing = Some(reply);
                break;
            }
        };
        backend.reset_interrupt();
        let cancel = job.cancel;
        let result = catch_unwind(AssertUnwindSafe(|| match job.work {
            // a request given up while it waited for the worker never runs
            _ if cancel.load(Ordering::SeqCst) => Err(Failure::interrupted()),
            Work::Statement { sql, limits } => transactions
                .run(&mut *backend, &sql, limits, &cancel)
                .map(Reply::Statement),
            Work::Query { sql, params } => backend.query(&sql, &params, &cancel).map(Reply::Rows),
            Work::Parse(sql) => backend.parse(&sql).map(|()| Reply::Parsed),
        }))
        .unwrap_or_else(|_| Err(Failure::lost("the Oracle client failed unexpectedly")));
        let lost = matches!(&result, Err(failure) if failure.kind == FailureKind::Lost);
        let _ = job.reply.send(result);
        if lost {
            // nothing to roll back or to say goodbye to
            return;
        }
    }
    if transactions.close(&mut *backend) {
        warn!("[Oracle] uncommitted changes were rolled back when the session closed");
    }
    backend.close();
    if let Some(reply) = closing {
        let _ = reply.send(());
    }
}
