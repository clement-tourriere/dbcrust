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
use tokio::time::Instant;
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
/// What the next statement gets after a session was lost with a transaction
/// open.
const LOST_TRANSACTION: &str = "the previous Oracle session was lost with a transaction open: its \
                                uncommitted changes were rolled back. Nothing was run: run the \
                                statement again to go on in a new session";
/// What the next statement gets when a commit was not confirmed and nobody was
/// there to hear it.
const UNHEARD_COMMIT: &str = "the previous Oracle statement was stopped while its commit was on \
                              the way";
/// What the next statement gets when a cancelled one had run all the same.
const RAN_AFTER_CANCEL: &str = "the previous Oracle statement was cancelled too late: it had \
                                already run";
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

/// The answer of the running request.
struct Pending {
    answer: Answer,
    /// Since when a later request has been waiting for it.
    waited: Option<Instant>,
}

/// What the next statement of the user's is told, once, before anything runs.
/// Ordered by how much it matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Notice {
    LostTransaction,
    /// A cancelled statement ran; its changes are in the open transaction.
    RanInTransaction,
    /// A cancelled statement ran and was committed.
    RanAndCommitted,
    CommitUnknown,
}

impl Notice {
    fn error(self) -> DatabaseError {
        const AGAIN: &str = "Nothing was run: check, then run the statement again";
        match self {
            Self::LostTransaction => DatabaseError::ConnectionError(LOST_TRANSACTION.to_string()),
            Self::CommitUnknown => DatabaseError::ConnectionError(format!(
                "{UNHEARD_COMMIT}: {COMMIT_UNKNOWN}. {AGAIN}"
            )),
            Self::RanAndCommitted => {
                DatabaseError::QueryError(format!("{RAN_AFTER_CANCEL} and was committed. {AGAIN}"))
            }
            Self::RanInTransaction => DatabaseError::QueryError(format!(
                "{RAN_AFTER_CANCEL}, and its changes are in the open transaction (ROLLBACK \
                 undoes it). {AGAIN}"
            )),
        }
    }
}

/// When a request stops waiting: Ctrl-C, or its deadline.
#[derive(Clone)]
struct Watch {
    /// `None` for a request Ctrl-C does not cut.
    interrupt: Option<Arc<AtomicBool>>,
    started: Instant,
    limit: Option<Duration>,
}

impl Watch {
    fn new(limit: Option<Duration>, interruptible: bool) -> Self {
        Self {
            interrupt: interruptible.then(interrupt_flag),
            started: Instant::now(),
            limit,
        }
    }

    fn stop(&self) -> Option<Stop> {
        if self
            .interrupt
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            return Some(Stop::Interrupted);
        }
        self.limit
            .filter(|limit| self.started.elapsed() >= *limit)
            .map(Stop::TimedOut)
    }
}

/// What a connection attempt and the side that waits for it share, so that an
/// attempt given up after it logged on stops its first query.
#[derive(Default)]
struct Attempt {
    given_up: bool,
    interrupt: Option<Arc<dyn Interrupt>>,
}

struct Worker {
    jobs: Sender<Message>,
    interrupt: Arc<dyn Interrupt>,
    /// The answer of the running request. It stays here until it is read, so
    /// the next request waits for one whose future was dropped.
    pending: Option<Pending>,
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
    /// What the user's next statement has to be told first.
    notice: StdMutex<Option<Notice>>,
    server_version: StdMutex<String>,
    current_schema: StdMutex<String>,
    /// The schema a new session starts in.
    login_schema: StdMutex<String>,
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
    /// `details`: what became of the session and of a commit.
    fn with(self, details: &str) -> DatabaseError {
        let details = if details.is_empty() {
            String::new()
        } else {
            format!("; {details}")
        };
        match self {
            Self::Interrupted => DatabaseError::QueryError(format!("query interrupted{details}")),
            Self::TimedOut(limit) => DatabaseError::Timeout(format!(
                "query timed out after {}s and was cancelled{details}",
                limit.as_secs()
            )),
        }
    }

    fn error(self) -> DatabaseError {
        self.with("")
    }
}

/// What a failure says, with what became of the session.
fn lost_message(message: &str, in_doubt: bool) -> String {
    // nothing is said to be rolled back when a commit may have gone through
    let fate = if in_doubt {
        "the session was closed; the next statement reconnects"
    } else {
        SESSION_LOST
    };
    format!("{message}; {fate}")
}

fn database_error(failure: Failure) -> DatabaseError {
    let message = redact_text(&failure.message);
    match failure.kind {
        FailureKind::Statement => DatabaseError::QueryError(message),
        FailureKind::Interrupted => DatabaseError::QueryError("query interrupted".to_string()),
        FailureKind::Lost => {
            DatabaseError::ConnectionError(lost_message(&message, failure.in_doubt))
        }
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
            notice: StdMutex::new(None),
            server_version: StdMutex::new(String::new()),
            current_schema: StdMutex::new(String::new()),
            login_schema: StdMutex::new(String::new()),
        };
        let worker = session.spawn(None).await?;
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

    /// The schema of the session the next request runs on: the one cached is
    /// not it when that session has just been lost.
    pub(crate) async fn live_schema(&self) -> Result<String, DatabaseError> {
        let mut slot = self.worker.lock().await;
        self.check_open()?;
        let watch = Watch::new(Some(METADATA_TIMEOUT), false);
        self.ready(&mut slot, &watch).await?;
        Ok(self.current_schema())
    }

    /// `watch`: the request a reconnection is made for.
    async fn spawn(&self, watch: Option<&Watch>) -> Result<Worker, DatabaseError> {
        let (jobs, inbox) = channel();
        let (ready, mut opened) = oneshot::channel();
        let connector = self.connector.clone();
        let attempt = Arc::new(StdMutex::new(Attempt::default()));
        let shared = attempt.clone();
        let transaction = Arc::new(TransactionState::default());
        let transactions = Transactions::new(
            self.settings.autocommit,
            self.settings.read_only,
            transaction.clone(),
        );
        std::thread::Builder::new()
            .name("dbcrust-oracle".to_string())
            .spawn(move || worker(connector, transactions, inbox, ready, &shared))
            .map_err(|error| {
                DatabaseError::ConnectionError(format!(
                    "could not start the Oracle thread: {error}"
                ))
            })?;

        let interrupt = interrupt_flag();
        // only a Ctrl-C from now on counts
        let was_interrupted = interrupt.load(Ordering::Relaxed);
        let started = Instant::now();
        let limit = self.settings.connect_timeout;
        let outcome = loop {
            tokio::select! {
                outcome = &mut opened => break outcome,
                () = tokio::time::sleep(POLL_INTERVAL) => {
                    let error = if let Some(stop) = watch.and_then(Watch::stop) {
                        stop.error()
                    } else if !was_interrupted && interrupt.load(Ordering::Relaxed) {
                        DatabaseError::ConnectionError("connection interrupted".to_string())
                    } else if started.elapsed() >= limit {
                        DatabaseError::ConnectionError(format!(
                            "could not connect to {} within {}s (option connect_timeout)",
                            self.settings.place,
                            limit.as_secs()
                        ))
                    } else {
                        continue;
                    };
                    let mut attempt = lock(&attempt);
                    attempt.given_up = true;
                    if let Some(handle) = attempt.interrupt.take() {
                        handle.interrupt(self.settings.interrupt_grace);
                    }
                    return Err(error);
                }
            }
        };
        match outcome {
            Ok(Ok(hello)) => {
                *lock(&self.server_version) = hello.server_version;
                *lock(&self.login_schema) = hello.current_schema.clone();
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

    fn note(&self, notice: Notice) {
        let mut kept = lock(&self.notice);
        *kept = (*kept).max(Some(notice));
    }

    /// Forget a session that cannot be used any more, and keep what the next
    /// statement has to be told. `in_doubt`: a commit was not confirmed;
    /// `told`: the caller gets an error that says so.
    fn discard(&self, slot: &mut Option<Worker>, in_doubt: bool, told: bool) {
        let Some(worker) = slot.take() else {
            return;
        };
        // a new session starts over
        let login = lock(&self.login_schema).clone();
        self.set_current_schema(login);
        if in_doubt || worker.transaction.committing.load(Ordering::SeqCst) {
            if !told {
                self.note(Notice::CommitUnknown);
            }
        } else if worker.transaction.open.load(Ordering::SeqCst) {
            // told or not, the next statement must not run outside of the
            // transaction it belonged to
            self.note(Notice::LostTransaction);
        }
    }

    /// Wait for a request whose caller went away: it was told to stop, and the
    /// session is used again only if it did. `watch` is the request that waits.
    async fn settle(&self, slot: &mut Option<Worker>, watch: &Watch) -> Result<(), Stop> {
        let Some(pending) = slot.as_mut().and_then(|worker| worker.pending.as_mut()) else {
            return Ok(());
        };
        let since = *pending.waited.get_or_insert_with(Instant::now);
        let answer = loop {
            let left = self.give_up().saturating_sub(since.elapsed());
            tokio::select! {
                // an answer that is there counts, however late it is read
                biased;
                answer = &mut pending.answer => break answer.ok(),
                () = tokio::time::sleep(left.min(POLL_INTERVAL)) => {
                    if let Some(stop) = watch.stop() {
                        return Err(stop);
                    }
                    if left.is_zero() {
                        break None;
                    }
                }
            }
        };
        match answer {
            Some(Err(failure)) if failure.kind == FailureKind::Lost => {
                self.discard(slot, failure.in_doubt, false);
            }
            Some(answer) => {
                if let Some(worker) = slot.as_mut() {
                    worker.pending = None;
                    // nobody heard that it succeeded
                    if matches!(answer, Ok(Reply::Statement(_)))
                        && worker.transaction.changed.load(Ordering::SeqCst)
                    {
                        self.note(if worker.transaction.open.load(Ordering::SeqCst) {
                            Notice::RanInTransaction
                        } else {
                            Notice::RanAndCommitted
                        });
                    }
                }
            }
            None => self.discard(slot, false, false),
        }
        Ok(())
    }

    fn check_open(&self) -> Result<(), DatabaseError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(DatabaseError::ConnectionError(
                "the Oracle session is closed".to_string(),
            ));
        }
        Ok(())
    }

    /// Have a session that runs nothing, reconnecting if need be.
    async fn ready(&self, slot: &mut Option<Worker>, watch: &Watch) -> Result<(), DatabaseError> {
        self.settle(slot, watch).await.map_err(Stop::error)?;
        if slot.is_none() {
            let worker = self.spawn(Some(watch)).await?;
            warn!("[Oracle] reconnected; settings made with ALTER SESSION are gone");
            *slot = Some(worker);
        }
        Ok(())
    }

    async fn dispatch(
        &self,
        work: Work,
        deadline: Option<Duration>,
        interruptible: bool,
    ) -> Result<Reply, DatabaseError> {
        // the user's deadline and Ctrl-C count from here; a catalog query's
        // fixed one does not include waiting for the request before it
        let mut watch = Watch::new(deadline, interruptible);
        let mut slot = self.worker.lock().await;
        if !interruptible {
            watch.started = Instant::now();
        }
        self.check_open()?;
        self.settle(&mut slot, &watch).await.map_err(Stop::error)?;
        if let Some(stop) = watch.stop() {
            return Err(stop.error());
        }
        // a catalog query leaves the news for the user's own statement
        let users = matches!(work, Work::Statement { .. });
        if users && let Some(notice) = lock(&self.notice).take() {
            return Err(notice.error());
        }
        self.ready(&mut slot, &watch).await?;
        // nothing is sent for a request that is over already
        if let Some(stop) = watch.stop() {
            return Err(stop.error());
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
            self.discard(&mut slot, false, true);
            return Err(gone());
        }
        let mut abandon = Abandon {
            interrupt: worker.interrupt.clone(),
            cancel,
            grace: self.settings.interrupt_grace,
            armed: true,
        };
        let transaction = worker.transaction.clone();
        let answer = &mut worker
            .pending
            .insert(Pending {
                answer,
                waited: None,
            })
            .answer;
        let finished = loop {
            tokio::select! {
                done = &mut *answer => break Ok(done),
                () = tokio::time::sleep(POLL_INTERVAL) => {
                    if let Some(stop) = watch.stop() {
                        break Err(stop);
                    }
                }
            }
        };

        // `lost`: the session goes; the flag says a commit is in doubt
        let (result, lost) = match finished {
            Ok(Ok(Ok(reply))) => (Ok(reply), None),
            Ok(Ok(Err(failure))) => {
                let lost = (failure.kind == FailureKind::Lost).then_some(failure.in_doubt);
                (Err(database_error(failure)), lost)
            }
            Ok(Err(_)) => (Err(gone()), Some(false)),
            Err(stop) => {
                abandon.cancel.store(true, Ordering::SeqCst);
                abandon.interrupt.interrupt(self.settings.interrupt_grace);
                match tokio::time::timeout(self.give_up(), answer).await {
                    // it finished all the same: say what happened
                    Ok(Ok(Ok(reply))) => (Ok(reply), None),
                    Ok(Ok(Err(failure))) if failure.kind != FailureKind::Lost => {
                        (Err(stop.error()), None)
                    }
                    // the worker knows why, a commit in doubt included
                    Ok(Ok(Err(failure))) => (
                        Err(stop.with(&lost_message(
                            &redact_text(&failure.message),
                            failure.in_doubt,
                        ))),
                        Some(failure.in_doubt),
                    ),
                    _ => {
                        let committing = transaction.committing.load(Ordering::SeqCst);
                        let message = if committing {
                            lost_message(COMMIT_UNKNOWN, true)
                        } else {
                            SESSION_LOST.to_string()
                        };
                        (Err(stop.with(&message)), Some(committing))
                    }
                }
            }
        };
        abandon.armed = false;
        if let Some(worker) = slot.as_mut() {
            worker.pending = None;
        }
        if let Some(in_doubt) = lost {
            self.discard(&mut slot, in_doubt, true);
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

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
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
    attempt: &StdMutex<Attempt>,
) {
    let opened = connector().and_then(|mut opened| {
        {
            let mut attempt = lock(attempt);
            if attempt.given_up {
                opened.backend.close();
                return Err(Failure::interrupted());
            }
            attempt.interrupt = Some(opened.interrupt.clone());
        }
        // part of connecting, so within `connect_timeout`
        let schema = opened
            .backend
            .query(CURRENT_SCHEMA, &[], &AtomicBool::new(false));
        lock(attempt).interrupt = None;
        match schema {
            Ok(rows) => {
                let schema = rows
                    .into_iter()
                    .next()
                    .and_then(|row| row.into_iter().next());
                Ok((opened, schema.flatten().unwrap_or_default()))
            }
            Err(failure) => {
                opened.backend.close();
                Err(failure)
            }
        }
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
            // an interrupt that came after the first query is not for the next
            backend.reset_interrupt();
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
