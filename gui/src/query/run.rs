//! Running what the editor holds: the statement under the caret (or the
//! selection), every statement, or a plan. Statements of a batch run one
//! after the other and stop at the first error; Cancel reaches the one
//! running and drops the rest.

use super::{Failure, Outcome, Output, QueryTab, RunKind, Running};
use crate::app::App;
use crate::tabs::TabKind;
use dbcrust_gui_core::calls::{self, Expanded, Refused};
use dbcrust_gui_core::history::{HistoryEntry, HistoryOutcome};
use dbcrust_gui_core::{ConnectionId, DatabaseType, GuiError, RequestId, TabId};
use rune::Tx;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// ⌘↵: the statement under the caret, or the selection.
pub fn run_current(s: &mut App, tab: TabId, tx: &mut Tx) {
    if forward_to_page(s, tab, tx, false) {
        return;
    }
    let Some(q) = s.query(tab) else { return };
    let index = super::index_of(s, q);
    let sel = q.selection();
    let statements: Vec<String> = if !sel.is_empty() && index.count_in(sel.clone()) > 1 {
        index.all(sel).into_iter().map(|e| e.sql).collect()
    } else {
        index.resolve(sel).into_iter().map(|e| e.sql).collect()
    };
    start(s, tab, statements, RunKind::Statements, tx);
}

/// ⌘⇧↵: every statement of the selection, or of the editor.
pub fn run_all(s: &mut App, tab: TabId, tx: &mut Tx) {
    if forward_to_page(s, tab, tx, false) {
        return;
    }
    let Some(q) = s.query(tab) else { return };
    let index = super::index_of(s, q);
    let statements: Vec<String> = index
        .all(q.selection())
        .into_iter()
        .map(|e| e.sql)
        .collect();
    start(s, tab, statements, RunKind::Statements, tx);
}

/// ⌘E / ⌘⇧E: the plan of the statement under the caret.
pub fn explain(s: &mut App, tab: TabId, analyze: bool, tx: &mut Tx) {
    if forward_to_page(s, tab, tx, true) {
        return;
    }
    let Some(q) = s.query(tab) else { return };
    if q.is_running() {
        return;
    }
    if analyze
        && !q
            .conn
            .and_then(|c| s.conn(c))
            .is_some_and(|c| c.summary.supports_explain_analyze())
    {
        s.notices.warning(
            "Explain Analyze isn't available",
            "EXPLAIN ANALYZE runs the statement and returns a structured plan; it is only available for PostgreSQL connections.",
        );
        return;
    }
    let index = super::index_of(s, q);
    let sel = q.selection();
    if !sel.is_empty() && index.count_in(sel.clone()) > 1 {
        s.notices.warning(
            "Can't explain several statements",
            "Select one statement to explain.",
        );
        return;
    }
    let Some(exec) = index.resolve(sel) else {
        s.notices.info("Write a statement to explain", None);
        return;
    };
    start(s, tab, vec![exec.sql], RunKind::Explain { analyze }, tx);
}

/// On the Connections page ⌘↵ connects and ⌘E edits: not query commands.
fn forward_to_page(s: &mut App, tab: TabId, tx: &mut Tx, explain: bool) -> bool {
    match s.tab(tab).map(|t| &t.kind) {
        Some(TabKind::Home) => {
            if explain {
                crate::home::edit_selected(s);
            } else {
                crate::home::connect_primary(s, tx);
            }
            true
        }
        Some(TabKind::Query(_)) => false,
        _ => true,
    }
}

/// One statement to send, and the saved query it was filled in from.
struct Planned {
    sql: String,
    saved: Option<String>,
}

/// What the editor's statements send: a call of a saved query is replaced by
/// its text filled in, so the read-only guard, the history and the results
/// all see the SQL that runs. One call that cannot run refuses the whole
/// batch, before anything is sent.
fn expand(s: &App, q: &QueryTab, statements: Vec<String>) -> Result<Vec<Planned>, Failure> {
    let callable = super::callable(s, q);
    // Without saved queries nothing is a call: the SQL goes as written, not
    // lexed or parsed once more here.
    if callable.is_empty() {
        return Ok(statements
            .into_iter()
            .map(|sql| Planned { sql, saved: None })
            .collect());
    }
    let config = super::split_config(s, q);
    // No connection cannot happen here; an engine we cannot name is judged
    // by the strictest classifier.
    let db_type = super::db_type(s, q).unwrap_or(DatabaseType::PostgreSQL);
    let mut plans = Vec::new();
    for text in statements {
        match calls::expand_statement(&text, config, &callable, &db_type) {
            Ok(Expanded::Sql) => plans.push(Planned {
                sql: text,
                saved: None,
            }),
            Ok(Expanded::Calls(steps)) => plans.extend(steps.into_iter().map(|step| Planned {
                sql: step.sql,
                saved: Some(step.name),
            })),
            Err(refused) => {
                let message = match refused {
                    Refused::Arguments { message, sql } => format!("{message}\n\n{sql}"),
                    Refused::NotAlone { name } => {
                        dbcrust_gui_core::dbcrust_core::named_query::glued_call_message(&name)
                    }
                };
                return Err(Failure {
                    error: GuiError::SavedQuery(message),
                    sql: text,
                    saved: None,
                });
            }
        }
    }
    Ok(plans)
}

fn start(s: &mut App, tab: TabId, statements: Vec<String>, kind: RunKind, _tx: &mut Tx) {
    let Some(q) = s.query(tab) else { return };
    if q.is_running() {
        return;
    }
    let Some(conn) = q.conn else {
        s.notices.warning(
            "No connection",
            "Choose a connection in the toolbar to run this query.",
        );
        return;
    };
    let statements: Vec<String> = statements
        .into_iter()
        .filter(|sql| !sql.trim().is_empty())
        .collect();
    if statements.is_empty() {
        s.notices
            .info("Nothing to run", Some("Write a statement first.".into()));
        return;
    }
    let plans = match expand(s, q, statements) {
        Ok(plans) => plans,
        Err(failure) => {
            let ran = (q.text().to_string(), Some(conn));
            if let Some(q) = s.query_mut(tab) {
                q.completion.close();
                fail(q, failure, ran);
            }
            return;
        }
    };
    // A saved query that is only comments, or `$*` with nothing to put in
    // it, stands for no statement: nothing runs and nothing is cleared.
    if plans.is_empty() {
        s.notices.info(
            "Nothing to run",
            Some("The saved query holds no statement (only comments or blank text).".into()),
        );
        return;
    }
    let mut kind = kind;
    if matches!(kind, RunKind::Explain { .. }) {
        if plans.len() > 1 {
            s.notices.warning(
                "Can't explain several statements",
                "This saved query runs several statements: explain one of them by writing it out.",
            );
            return;
        }
        // Already an EXPLAIN: run it as written.
        let leading = dbcrust_gui_core::completion::leading_keyword(&plans[0].sql);
        if leading.as_deref() == Some("EXPLAIN") {
            kind = RunKind::Statements;
        }
    }
    let Some(live) = s.conn(conn) else { return };
    let Some(handle) = live.handle.clone() else {
        s.notices.info(
            "Demo connection",
            Some("This preview has no database to run on.".into()),
        );
        return;
    };
    let label = live.summary.label.clone();
    let text = q.text().to_string();
    let requests: Vec<RequestId> = plans.iter().map(|_| RequestId::next()).collect();
    let stop = Arc::new(AtomicBool::new(false));
    let Some(q) = s.query_mut(tab) else { return };
    q.generation += 1;
    let generation = q.generation;
    q.completion.close();
    q.failed = None;
    q.running = Some(Running {
        kind,
        started: Instant::now(),
        requests: requests.clone(),
        done: 0,
        total: plans.len(),
        cancel_requested: false,
        stop: stop.clone(),
        conn,
    });

    match kind {
        RunKind::Explain { analyze } => {
            let sql = plans[0].sql.clone();
            let saved = plans[0].saved.clone();
            let request = requests[0];
            s.tasks.spawn(
                handle.explain(request, sql.clone(), analyze),
                move |s, result, _| {
                    let Some(q) = live_tab(s, tab, generation) else {
                        return;
                    };
                    q.running = None;
                    let (outcome, elapsed) = match &result {
                        Ok(raw) => (HistoryOutcome::Ok, raw.elapsed),
                        Err(e) if e.is_cancelled() => (HistoryOutcome::Cancelled, Duration::ZERO),
                        Err(e) => (HistoryOutcome::Error(e.to_string()), Duration::ZERO),
                    };
                    match result {
                        Ok(raw) => {
                            q.plan = super::explain::PlanState::for_raw(&raw);
                            q.output = Output::Plan(Arc::new(raw));
                            q.ran = Some((text, Some(conn)));
                        }
                        Err(error) => {
                            let failure = Failure {
                                error,
                                sql: sql.clone(),
                                saved,
                            };
                            fail(q, failure, (text, Some(conn)));
                        }
                    }
                    s.history.push(HistoryEntry::finished(
                        format!("EXPLAIN {sql}"),
                        label,
                        elapsed,
                        None,
                        outcome,
                    ));
                },
            );
        }
        RunKind::Statements => {
            let poster = s.tasks.poster();
            let batch = async move {
                let started = Instant::now();
                let mut outcomes = Vec::new();
                let mut failure = None;
                let mut history = Vec::new();
                for (i, (Planned { sql, saved }, request)) in
                    plans.into_iter().zip(requests).enumerate()
                {
                    if stop.load(Ordering::SeqCst) {
                        failure = Some(Failure {
                            error: GuiError::Cancelled { abandoned: false },
                            sql,
                            saved,
                        });
                        break;
                    }
                    let t0 = Instant::now();
                    match handle
                        .execute_unless(request, sql.clone(), stop.clone())
                        .await
                    {
                        Ok(rs) => {
                            let rows = rs.columns.is_empty().then_some(0).or(Some(rs.row_count()));
                            history.push(HistoryEntry::finished(
                                sql.clone(),
                                label.clone(),
                                rs.elapsed,
                                rows,
                                HistoryOutcome::Ok,
                            ));
                            outcomes.push(if rs.columns.is_empty() {
                                Outcome::Done {
                                    sql,
                                    elapsed: rs.elapsed,
                                }
                            } else {
                                Outcome::Rows(Arc::new(rs))
                            });
                            let done = i + 1;
                            poster.post(move |s: &mut App, _| {
                                if let Some(q) = live_tab(s, tab, generation) {
                                    if let Some(r) = &mut q.running {
                                        r.done = done;
                                    }
                                }
                            });
                        }
                        Err(error) => {
                            let outcome = if error.is_cancelled() {
                                HistoryOutcome::Cancelled
                            } else {
                                HistoryOutcome::Error(error.to_string())
                            };
                            history.push(HistoryEntry::finished(
                                sql.clone(),
                                label.clone(),
                                t0.elapsed(),
                                None,
                                outcome,
                            ));
                            failure = Some(Failure { error, sql, saved });
                            break;
                        }
                    }
                }
                (outcomes, failure, started.elapsed(), history)
            };
            s.tasks
                .spawn(batch, move |s, (outcomes, failure, total, history), _| {
                    for entry in history {
                        s.history.push(entry);
                    }
                    let Some(q) = live_tab(s, tab, generation) else {
                        return;
                    };
                    q.running = None;
                    finish(q, outcomes, failure, total, (text, Some(conn)));
                });
        }
    }
}

/// A run that produced nothing: earlier results stay on screen, still marked
/// with what they came from, and the error shows above them.
fn fail(q: &mut QueryTab, failure: Failure, ran: (String, Option<ConnectionId>)) {
    match &mut q.output {
        Output::Results { failure: old, .. } => {
            *old = None;
            q.failed = Some(failure);
        }
        Output::Plan(_) => q.failed = Some(failure),
        Output::Nothing | Output::Failed(_) => {
            q.inspect_row = None;
            q.output = Output::Failed(failure);
            q.ran = Some(ran);
        }
    }
}

fn finish(
    q: &mut QueryTab,
    outcomes: Vec<Outcome>,
    failure: Option<Failure>,
    total: Duration,
    ran: (String, Option<ConnectionId>),
) {
    if outcomes.is_empty() {
        match failure {
            Some(f) => fail(q, f, ran),
            None => {
                q.inspect_row = None;
                q.output = Output::Nothing;
                q.ran = Some(ran);
            }
        }
        return;
    }
    q.inspect_row = None;
    q.ran = Some(ran);
    // Show the last statement that returned rows.
    let shown = outcomes
        .iter()
        .rposition(|o| matches!(o, Outcome::Rows(_)))
        .unwrap_or(outcomes.len() - 1);
    if let Outcome::Rows(rs) = &outcomes[shown] {
        q.grid.reset(rs);
    }
    q.output = Output::Results {
        outcomes,
        failure,
        shown,
        total_elapsed: total,
    };
}

/// The tab, if it still waits for the run numbered `generation`.
fn live_tab(s: &mut App, tab: TabId, generation: u64) -> Option<&mut QueryTab> {
    let q = s.query_mut(tab)?;
    (q.generation == generation).then_some(q)
}

/// ⌘. or the Cancel button.
pub fn cancel(s: &mut App, tab: TabId) {
    let Some(running) = s.query(tab).and_then(|q| q.running.as_ref()) else {
        return;
    };
    stop(s, running);
    if let Some(r) = s.query_mut(tab).and_then(|q| q.running.as_mut()) {
        r.cancel_requested = true;
    }
}

/// A tab closing: stop what it runs, without touching its (gone) state.
pub fn cancel_quietly(s: &App, q: &QueryTab) {
    if let Some(running) = &q.running {
        stop(s, running);
    }
}

/// Stop a run on the connection it was started on.
fn stop(s: &App, running: &Running) {
    // The flag first: a statement submitted from here on will not start.
    running.stop.store(true, Ordering::SeqCst);
    if let Some(handle) = s.conn(running.conn).and_then(|c| c.handle.as_ref()) {
        for request in &running.requests {
            handle.cancel(*request);
        }
    }
}

/// What Run would execute now, for the toolbar's label and hint.
pub struct RunTarget {
    pub label: &'static str,
    pub detail: Option<String>,
    pub enabled: bool,
}

pub fn target(s: &App, q: &QueryTab) -> RunTarget {
    use dbcrust_gui_core::statements::TargetKind;
    let config = super::split_config(s, q);
    let unsplit = config.unsplit;
    let index = super::index_of(s, q);
    let sel = q.selection();
    let blank = q.text().trim().is_empty();
    let Some((range, kind)) = index.target(sel.clone()) else {
        return RunTarget {
            label: if unsplit { "Run query" } else { "Run" },
            detail: None,
            enabled: false,
        };
    };
    // Counted on bytes: an offset here can sit inside a multibyte character.
    let line_of = |b: usize| {
        let text = q.text().as_bytes();
        text[..b.min(text.len())]
            .iter()
            .filter(|c| **c == b'\n')
            .count()
            + 1
    };
    let (label, detail) = match kind {
        TargetKind::Selection => {
            let (a, b) = (
                line_of(range.start),
                line_of(range.end.saturating_sub(1).max(range.start)),
            );
            (
                "Run selection",
                Some(if a == b {
                    format!("line {a}")
                } else {
                    format!("lines {a}–{b}")
                }),
            )
        }
        TargetKind::Statement { index, count } if count > 1 => {
            ("Run", Some(format!("{} of {count}", index + 1)))
        }
        TargetKind::Statement { .. } => ("Run", None),
        TargetKind::Document => ("Run query", None),
    };
    // The statement about to run is a call of a saved query: say so.
    let callable = super::callable(s, q);
    let known = |name: &str| callable.iter().any(|c| c.name == name);
    let body = q.text().get(range).unwrap_or("");
    let is_call = dbcrust_gui_core::dbcrust_core::named_query::parse_call_block(
        dbcrust_gui_core::statements::strip_leading_comments(body).trim(),
        &known,
    )
    .is_some();
    let detail = match (detail, is_call) {
        (Some(d), true) => Some(format!("{d} · saved query")),
        (None, true) => Some("saved query".to_string()),
        (d, false) => d,
    };
    RunTarget {
        label,
        detail,
        enabled: !blank && q.conn.is_some(),
    }
}
