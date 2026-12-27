//! When a statement is committed.
//!
//! * By default DBCrust commits after every statement, like its other engines:
//!   what was typed is done. `SET TRANSACTION …` and `SAVEPOINT` suspend that
//!   until the next `COMMIT` or full `ROLLBACK` (or a DDL statement that
//!   succeeds, which Oracle commits by itself).
//! * `autocommit=false` leaves the transaction to the user, as SQL*Plus does;
//!   what is not committed is rolled back when the session closes.
//! * A statement that was cancelled is never committed afterwards, and a
//!   commit that was not confirmed ends the session: nobody knows its outcome.
//! * Read-only sessions run every statement in its own `SET TRANSACTION READ
//!   ONLY` transaction and roll it back.

use crate::backend::{Backend, Failure, FailureKind, Limits, Outcome};
use dbcrust_core::oracle_script::{TokenKind, lex};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// What a statement does to the transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Control {
    Commit,
    /// A full `ROLLBACK`.
    Rollback,
    /// `SET TRANSACTION …` or `SAVEPOINT …`.
    Begin,
    /// `ROLLBACK TO …`.
    Partial,
    /// Oracle commits before and after it.
    Ddl,
    /// A query or `SET ROLE`, `ALTER SESSION`…: leaves nothing to commit.
    Harmless,
    /// DML, PL/SQL and everything else.
    Change,
}

pub(crate) fn control(sql: &str) -> Control {
    let (tokens, _) = lex(sql);
    let mut words = tokens
        .iter()
        .filter(|token| token.kind != TokenKind::Comment && !token.is_punct('('));
    let Some(first) = words.next() else {
        return Control::Harmless;
    };
    let second = words.next();
    let next_is = |word: &str| second.is_some_and(|token| token.is_word(word));
    let is = |list: &[&str]| list.iter().any(|word| first.is_word(word));
    if first.is_word("commit") {
        Control::Commit
    } else if first.is_word("rollback") {
        // `ROLLBACK [WORK] TO [SAVEPOINT] name`
        if tokens.iter().any(|token| token.is_word("to")) {
            Control::Partial
        } else {
            Control::Rollback
        }
    } else if first.is_word("savepoint") || (first.is_word("set") && next_is("transaction")) {
        Control::Begin
    } else if first.is_word("set") || (first.is_word("alter") && next_is("session")) {
        Control::Harmless
    } else if first.is_word("alter") && next_is("system") {
        // Oracle does not commit for it, except to set the encryption key
        if tokens.iter().any(|token| token.is_word("encryption")) {
            Control::Ddl
        } else {
            Control::Harmless
        }
    } else if is(&[
        "create",
        "alter",
        "drop",
        "truncate",
        "grant",
        "revoke",
        "rename",
        "comment",
        "analyze",
        "audit",
        "noaudit",
        "purge",
        "flashback",
    ]) {
        Control::Ddl
    } else if is(&["select", "with"]) {
        Control::Harmless
    } else {
        Control::Change
    }
}

/// What the session has to know about the worker's transaction when it stops
/// hearing from it.
#[derive(Debug, Default)]
pub(crate) struct TransactionState {
    /// An explicit transaction is open or there are uncommitted changes.
    pub open: AtomicBool,
    /// A commit was sent and not answered.
    pub committing: AtomicBool,
    /// The last statement ran and may have changed something.
    pub changed: AtomicBool,
}

/// What is said when the answer to a commit never came.
pub(crate) const COMMIT_UNKNOWN: &str = "the commit was not confirmed: the change may or may not \
                                         have been applied, check before running it again";

#[derive(Debug, Clone)]
pub(crate) struct Transactions {
    autocommit: bool,
    read_only: bool,
    /// A `SET TRANSACTION` or `SAVEPOINT` is open under autocommit.
    suspended: bool,
    /// There may be uncommitted changes.
    pending: bool,
    state: Arc<TransactionState>,
}

fn stop_if(cancel: &AtomicBool) -> Result<(), Failure> {
    if cancel.load(Ordering::SeqCst) {
        Err(Failure::interrupted())
    } else {
        Ok(())
    }
}

/// Roll back after a statement. An interrupt that came too late for the
/// statement must not stop this.
fn roll_back(backend: &mut dyn Backend) -> Result<(), Failure> {
    backend.reset_interrupt();
    backend.rollback()
}

/// The transaction could not be ended: its state is unknown, so the session is
/// not used again. Closing it rolls back.
fn stuck(first: Option<&Failure>, rollback: &Failure) -> Failure {
    let first = first.map_or_else(String::new, |failure| format!("{}; ", failure.message));
    Failure::lost(format!("{first}the rollback failed: {}", rollback.message))
}

fn unconfirmed(cause: &Failure) -> Failure {
    Failure {
        in_doubt: true,
        ..Failure::lost(format!("{COMMIT_UNKNOWN} ({})", cause.message))
    }
}

impl Transactions {
    pub(crate) fn new(autocommit: bool, read_only: bool, state: Arc<TransactionState>) -> Self {
        Self {
            autocommit,
            read_only,
            suspended: false,
            pending: false,
            state,
        }
    }

    /// Run one statement of the user's and end its transaction.
    pub(crate) fn run(
        &mut self,
        backend: &mut dyn Backend,
        sql: &str,
        limits: Limits,
        cancel: &AtomicBool,
    ) -> Result<Outcome, Failure> {
        self.state.changed.store(false, Ordering::SeqCst);
        stop_if(cancel)?;
        let result = if self.read_only {
            Self::run_read_only(backend, sql, limits, cancel)
        } else {
            self.run_read_write(backend, sql, limits, cancel)
        };
        self.state
            .open
            .store(self.suspended || self.pending, Ordering::SeqCst);
        result
    }

    fn run_read_only(
        backend: &mut dyn Backend,
        sql: &str,
        limits: Limits,
        cancel: &AtomicBool,
    ) -> Result<Outcome, Failure> {
        roll_back(backend).map_err(|failure| stuck(None, &failure))?;
        stop_if(cancel)?;
        backend.execute("SET TRANSACTION READ ONLY")?;
        let result = stop_if(cancel).and_then(|()| backend.statement(sql, limits, cancel));
        if matches!(&result, Err(failure) if failure.kind == FailureKind::Lost) {
            return result;
        }
        match roll_back(backend) {
            Ok(()) => result,
            Err(rollback) => Err(stuck(result.as_ref().err(), &rollback)),
        }
    }

    fn run_read_write(
        &mut self,
        backend: &mut dyn Backend,
        sql: &str,
        limits: Limits,
        cancel: &AtomicBool,
    ) -> Result<Outcome, Failure> {
        let control = control(sql);
        // Oracle commits the open changes before it runs DDL
        let commits = control == Control::Commit
            || (control == Control::Ddl && (self.suspended || self.pending));
        self.state.committing.store(commits, Ordering::SeqCst);
        let mut result = backend.statement(sql, limits, cancel);
        self.state.committing.store(false, Ordering::SeqCst);

        match &result {
            Ok(_) => {
                // a rollback that ran late took nothing the user wanted kept
                self.state.changed.store(
                    matches!(control, Control::Commit | Control::Ddl | Control::Change),
                    Ordering::SeqCst,
                );
                match control {
                    Control::Commit | Control::Rollback | Control::Ddl => {
                        self.suspended = false;
                        self.pending = false;
                    }
                    Control::Begin => self.suspended = true,
                    Control::Change | Control::Partial => self.pending = true,
                    Control::Harmless => {}
                }
            }
            // no answer to a commit: interrupted, or the connection with it.
            // DDL that was only interrupted keeps its own note below
            Err(failure)
                if commits
                    && (failure.kind == FailureKind::Lost
                        || (control == Control::Commit
                            && failure.kind == FailureKind::Interrupted)) =>
            {
                return Err(unconfirmed(failure));
            }
            Err(_) => {}
        }
        // Oracle commits before DDL it could parse, so failed DDL may or may
        // not have ended the transaction: keep it, never roll it back unasked
        if control == Control::Ddl
            && (self.suspended || self.pending)
            && let Err(failure) = &mut result
            && failure.kind != FailureKind::Lost
        {
            failure.message.push_str(
                " (the transaction is left open; if Oracle got as far as running this statement, \
                 it committed the earlier changes first)",
            );
        }

        if !self.autocommit || self.suspended {
            return result;
        }
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(failure) => {
                if failure.kind != FailureKind::Lost {
                    // nothing of the failed statement is kept
                    roll_back(backend).map_err(|rollback| stuck(Some(&failure), &rollback))?;
                    self.pending = false;
                }
                return Err(failure);
            }
        };
        let changes = matches!(control, Control::Change | Control::Partial);
        if cancel.load(Ordering::SeqCst) {
            if changes {
                let cancelled = Failure::interrupted();
                roll_back(backend).map_err(|rollback| stuck(Some(&cancelled), &rollback))?;
                self.pending = false;
                return Err(cancelled);
            }
            // nothing to undo: let the commit through
            backend.reset_interrupt();
        }
        // also ends the transaction a query can open (`FOR UPDATE`, a
        // database link)
        self.state.committing.store(changes, Ordering::SeqCst);
        let committed = backend.commit();
        self.state.committing.store(false, Ordering::SeqCst);
        match committed {
            Ok(()) => {
                self.pending = false;
                Ok(outcome)
            }
            // the server refused it (a deferred constraint): rolled back
            Err(failure) if failure.kind == FailureKind::Statement => {
                roll_back(backend).map_err(|rollback| stuck(Some(&failure), &rollback))?;
                self.pending = false;
                Err(failure)
            }
            Err(failure) if changes => Err(unconfirmed(&failure)),
            Err(failure) => Err(Failure::lost(failure.message)),
        }
    }

    /// Roll back before the session closes; true when that may have lost
    /// uncommitted changes.
    pub(crate) fn close(&mut self, backend: &mut dyn Backend) -> bool {
        let lost = self.pending;
        let _ = roll_back(backend);
        self.pending = false;
        self.suspended = false;
        lost
    }
}
