//! When a statement is committed.
//!
//! * By default DBCrust commits after every statement, like its other engines:
//!   what was typed is done. `SET TRANSACTION …` and `SAVEPOINT` suspend that
//!   until the next `COMMIT` or full `ROLLBACK` (or a DDL statement, which
//!   Oracle commits by itself).
//! * `autocommit=false` leaves the transaction to the user, as SQL*Plus does;
//!   what is not committed is rolled back when the session closes.
//! * Read-only sessions run every statement in its own `SET TRANSACTION READ
//!   ONLY` transaction and roll it back.

use crate::backend::{Backend, Failure, FailureKind, Limits, Outcome};
use dbcrust_core::oracle_script::{TokenKind, lex};
use std::sync::atomic::AtomicBool;

/// What a statement does to the transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Control {
    /// `COMMIT` or a full `ROLLBACK`.
    End,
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
        Control::End
    } else if first.is_word("rollback") {
        // `ROLLBACK [WORK] TO [SAVEPOINT] name`
        if tokens.iter().any(|token| token.is_word("to")) {
            Control::Partial
        } else {
            Control::End
        }
    } else if first.is_word("savepoint") || (first.is_word("set") && next_is("transaction")) {
        Control::Begin
    } else if first.is_word("set") || (first.is_word("alter") && next_is("session")) {
        Control::Harmless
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

#[derive(Debug, Clone)]
pub(crate) struct Transactions {
    autocommit: bool,
    read_only: bool,
    /// A `SET TRANSACTION` or `SAVEPOINT` is open under autocommit.
    suspended: bool,
    /// There may be uncommitted changes.
    pending: bool,
}

impl Transactions {
    pub(crate) fn new(autocommit: bool, read_only: bool) -> Self {
        Self {
            autocommit,
            read_only,
            suspended: false,
            pending: false,
        }
    }

    pub(crate) fn run(
        &mut self,
        backend: &mut dyn Backend,
        sql: &str,
        limits: Limits,
        cancel: &AtomicBool,
    ) -> Result<Outcome, Failure> {
        if self.read_only {
            backend.rollback()?;
            backend.execute("SET TRANSACTION READ ONLY")?;
            let result = backend.statement(sql, limits, cancel);
            return match (result, backend.rollback()) {
                (Ok(outcome), Ok(())) => Ok(outcome),
                (Ok(_), Err(failure)) | (Err(failure), _) => Err(failure),
            };
        }

        let control = control(sql);
        let result = backend.statement(sql, limits, cancel);
        match &result {
            Ok(_) => match control {
                Control::End | Control::Ddl => {
                    self.suspended = false;
                    self.pending = false;
                }
                Control::Begin => self.suspended = true,
                Control::Change | Control::Partial => self.pending = true,
                Control::Harmless => {}
            },
            // The server commits before it runs DDL, even DDL that then fails
            Err(failure) if control == Control::Ddl && failure.kind == FailureKind::Statement => {
                self.suspended = false;
                self.pending = false;
            }
            Err(_) => {}
        }

        if self.autocommit && !self.suspended {
            match &result {
                // also ends the transaction a query can open (`FOR UPDATE`, a
                // database link)
                Ok(_) => backend.commit()?,
                Err(failure) if failure.kind != FailureKind::Lost => {
                    // nothing of the failed statement is kept
                    let _ = backend.rollback();
                }
                Err(_) => {}
            }
            self.pending = false;
        }
        result
    }

    /// Roll back before the session closes; true when that may have lost
    /// uncommitted changes.
    pub(crate) fn close(&mut self, backend: &mut dyn Backend) -> bool {
        let lost = self.pending;
        let _ = backend.rollback();
        self.pending = false;
        self.suspended = false;
        lost
    }
}
