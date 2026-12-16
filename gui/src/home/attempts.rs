//! Connection attempts and their panels. An attempt belongs to the list
//! entry (or the form) that started it: it shows its phases while it runs,
//! and its test result or failure stays there until retried or dismissed.

use crate::app::App;
use crate::icons;
use crate::widgets;
use dbcrust_gui_core::docker::DockerFailure;
use dbcrust_gui_core::launcher::{self, EnvTag, PhaseLog, TargetIdentity};
use dbcrust_gui_core::worker::{ConnectCancel, ConnectPhase};
use dbcrust_gui_core::{ConnectRequest, ConnectionHandle, GuiError};
use rune::{El, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit, Spinner};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptKind {
    Connect,
    Test,
}

pub enum State {
    Running {
        phases: PhaseLog,
        cancel: ConnectCancel,
    },
    Tested {
        server: String,
        route: Option<String>,
        elapsed: Duration,
    },
    Failed {
        message: String,
        docker: Option<DockerFailure>,
    },
}

pub struct Attempt {
    pub target: String,
    pub kind: AttemptKind,
    pub subject: String,
    pub started: Instant,
    pub state: State,
    pub request: ConnectRequest,
    pub identity: Option<TargetIdentity>,
    pub env: Option<EnvTag>,
    generation: u64,
}

impl Attempt {
    pub fn is_running(&self) -> bool {
        matches!(self.state, State::Running { .. })
    }
}

/// A failed attempt on `target`, without a backend (headless scenes).
pub fn preview_failed(
    s: &mut App,
    target: &str,
    subject: &str,
    message: String,
    docker: Option<DockerFailure>,
) {
    s.home.attempts.retain(|a| a.target != target);
    s.home.attempts.push(Attempt {
        target: target.to_string(),
        kind: AttemptKind::Connect,
        subject: subject.to_string(),
        started: Instant::now(),
        state: State::Failed { message, docker },
        request: ConnectRequest::url(String::new()),
        identity: None,
        env: None,
        generation: 0,
    });
}

/// The attempt key of a test of `key`.
pub fn test_target(key: &str) -> String {
    format!("{key}#test")
}

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn start(
    s: &mut App,
    kind: AttemptKind,
    target: String,
    subject: String,
    request: ConnectRequest,
    identity: Option<TargetIdentity>,
    env: Option<EnvTag>,
) {
    if s.home
        .attempts
        .iter()
        .any(|a| a.target == target && a.is_running())
    {
        return;
    }
    crate::secrets::before_connect(s, kind, target, subject, request, identity, env);
}

/// Start a connection or test attempt directly (secret store already checked or
/// skipped by the user).
pub(crate) fn start_unlocked(
    s: &mut App,
    kind: AttemptKind,
    target: String,
    subject: String,
    request: ConnectRequest,
    identity: Option<TargetIdentity>,
    env: Option<EnvTag>,
) {
    if s.home
        .attempts
        .iter()
        .any(|a| a.target == target && a.is_running())
    {
        return;
    }
    s.home.attempts.retain(|a| a.target != target);
    let store = s.store.clone();
    let attempt = match kind {
        AttemptKind::Connect => ConnectionHandle::start_connect(request.clone(), store),
        AttemptKind::Test => ConnectionHandle::start_test(request.clone(), store),
    };
    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let started = attempt.started;
    let mut phases_rx = attempt.phases;
    s.home.attempts.push(Attempt {
        target: target.clone(),
        kind,
        subject,
        started,
        state: State::Running {
            phases: PhaseLog::default(),
            cancel: attempt.cancel,
        },
        request,
        identity,
        env,
        generation,
    });
    // Phases as they change.
    let poster = s.tasks.poster();
    let t = target.clone();
    s.tasks.spawn(
        async move {
            loop {
                let phase: ConnectPhase = *phases_rx.borrow_and_update();
                let at = started.elapsed();
                let t2 = t.clone();
                poster.post(move |s: &mut App, _| {
                    if let Some(a) = s
                        .home
                        .attempts
                        .iter_mut()
                        .find(|a| a.target == t2 && a.generation == generation)
                    {
                        if let State::Running { phases, .. } = &mut a.state {
                            phases.record(phase, at);
                        }
                    }
                });
                if phases_rx.changed().await.is_err() {
                    break;
                }
            }
        },
        |_, (), _| {},
    );
    s.tasks.spawn(attempt.outcome, move |s, outcome, _| {
        finish(s, &target, generation, outcome)
    });
}

fn finish(
    s: &mut App,
    target: &str,
    generation: u64,
    outcome: Result<dbcrust_gui_core::worker::Connected, dbcrust_gui_core::worker::ConnectFailure>,
) {
    let Some(pos) = s
        .home
        .attempts
        .iter()
        .position(|a| a.target == target && a.generation == generation)
    else {
        // Dismissed meanwhile: close what opened.
        if let Ok(c) = outcome {
            if let Some(h) = c.handle {
                h.close();
            }
        }
        return;
    };
    let elapsed = s.home.attempts[pos].started.elapsed();
    match outcome {
        Ok(connected) => match connected.handle {
            Some(handle) => {
                let a = s.home.attempts.remove(pos);
                // The form did its job: ⌘N starts a fresh one
                if a.target == s.home.form.attempt_key() {
                    s.home.form.touched = false;
                }
                crate::conns::register(s, Some(handle), connected.summary, a.identity, a.env);
            }
            None => {
                let server = format!(
                    "{} · {}",
                    connected.summary.type_name(),
                    connected.summary.target()
                );
                let route = connected.route.map(|r| route_text(&r));
                s.home.attempts[pos].state = State::Tested {
                    server,
                    route,
                    elapsed,
                };
            }
        },
        Err(failure) => {
            if matches!(failure.error, GuiError::Cancelled { .. }) {
                s.home.attempts.remove(pos);
                return;
            }
            let message = failure.error.to_string();
            let message = message
                .strip_prefix("Connection failed: ")
                .unwrap_or(&message)
                .to_string();
            // A recent the list does not show has no panel to fail in
            if target.starts_with("recent:") && !super::is_listed(s, target) {
                let subject = s.home.attempts.remove(pos).subject;
                s.notices
                    .error(format!("Couldn't connect to {subject}"), message);
                return;
            }
            s.home.attempts[pos].state = State::Failed {
                message,
                docker: failure.docker,
            };
        }
    }
}

fn route_text(r: &dbcrust_gui_core::dbcrust_docker::docker_route::DockerRoute) -> String {
    match &r.helper {
        Some(helper) => format!("{} · {helper} relay", r.kind.label()),
        None => format!("{} · {}:{}", r.kind.label(), r.host, r.port),
    }
}

/// Cancel the running attempt of `target`; true if there was one.
pub fn cancel_running(s: &mut App, target: &str) -> bool {
    let mut any = false;
    for a in &s.home.attempts {
        if (a.target == target || a.target == test_target(target)) && a.is_running() {
            if let State::Running { cancel, .. } = &a.state {
                cancel.cancel();
                any = true;
            }
        }
    }
    any
}

pub fn dismiss(s: &mut App, target: &str) {
    s.home
        .attempts
        .retain(|a| a.target != target || a.is_running());
}

pub fn retry(s: &mut App, target: &str) {
    let Some(a) = s.home.attempts.iter().find(|a| a.target == target) else {
        return;
    };
    let (kind, subject, request, identity, env) = (
        a.kind,
        a.subject.clone(),
        a.request.clone(),
        a.identity.clone(),
        a.env.clone(),
    );
    start(s, kind, target.to_string(), subject, request, identity, env);
}

/// Cancel running attempts under `prefix` except `keep` (the form changed).
pub fn retire(s: &mut App, prefix: &str, keep: &[String]) {
    for a in &s.home.attempts {
        if a.target.starts_with(prefix) && !keep.contains(&a.target) {
            if let State::Running { cancel, .. } = &a.state {
                cancel.cancel();
            }
        }
    }
    // Forgetting a cancelled attempt makes `finish` close what it still opens
    s.home
        .attempts
        .retain(|a| !a.target.starts_with(prefix) || keep.contains(&a.target));
}

/// The panels of the attempts of `key` (and its test).
pub fn panels(s: &App, key: &str, k: &Kit, on_edit: Option<String>) -> El {
    let mut column = col().w_full().gap(10.0);
    for target in [key.to_string(), test_target(key)] {
        if let Some(a) = s.home.attempt(&target) {
            column = column.child(panel(a, k, on_edit.clone()));
        }
    }
    column
}

fn panel(a: &Attempt, k: &Kit, on_edit: Option<String>) -> El {
    let c = &k.c;
    let target = a.target.clone();
    let card = |e: El, fill: rune::Color, border: rune::Color| {
        e.w_full()
            .padding(14.0)
            .gap(10.0)
            .radius(10.0)
            .fill(fill)
            .border(1.0, border)
    };
    match &a.state {
        State::Running { phases, .. } => {
            let verb = if a.kind == AttemptKind::Test {
                "Testing"
            } else {
                "Connecting to"
            };
            let elapsed = a.started.elapsed();
            let t = target.clone();
            let mut steps = col().gap(4.0).pl(26.0);
            for step in phases.steps(elapsed) {
                if step.phase == ConnectPhase::Starting {
                    continue;
                }
                steps = steps.child(
                    row()
                        .gap(8.0)
                        .center_y()
                        .child(
                            icon(
                                if step.done {
                                    &icons::CIRCLE_CHECK
                                } else {
                                    &icons::CHEVRON_RIGHT
                                },
                                12.0,
                            )
                            .color(if step.done {
                                c.success.icon
                            } else {
                                c.icon_muted
                            }),
                        )
                        .child(
                            text(launcher::phase_label(step.phase))
                                .font(k.ty.text_small)
                                .color(if step.done { c.text_muted } else { c.text_base })
                                .grow(1.0),
                        )
                        .child(
                            text(launcher::elapsed_label(step.took))
                                .font(TextStyle {
                                    size: 11.5,
                                    ..k.ty.mono
                                })
                                .color(c.text_faint),
                        ),
                );
            }
            card(col(), c.layer_01, c.border_weak)
                .child(
                    row()
                        .gap(10.0)
                        .center_y()
                        .child(Spinner::new().size(16.0).build(k))
                        .child(
                            text(format!("{verb} {}…", a.subject))
                                .font(k.ty.ui_medium)
                                .color(c.text_base)
                                .grow(1.0)
                                .truncate(),
                        )
                        .child(
                            text(launcher::elapsed_label(elapsed))
                                .font(TextStyle {
                                    size: 12.0,
                                    ..k.ty.mono
                                })
                                .color(c.text_muted),
                        )
                        .child(
                            Button::new("Cancel")
                                .variant(ButtonVariant::Ghost)
                                .control_size(ControlSize::Small)
                                .help("Esc")
                                .on_press(move |s: &mut App| {
                                    cancel_running(s, &t);
                                })
                                .build(k),
                        ),
                )
                .child(steps)
        }
        State::Tested {
            server,
            route,
            elapsed,
        } => {
            let mut detail = server.clone();
            if let Some(r) = route {
                detail.push_str(&format!(" · {r}"));
            }
            detail.push_str(&format!(" · {}", launcher::elapsed_label(*elapsed)));
            let t = target.clone();
            card(row(), c.success.bg, c.success.border)
                .center_y()
                .child(icon(&icons::CIRCLE_CHECK, 16.0).color(c.success.icon))
                .child(
                    col()
                        .grow(1.0)
                        .gap(2.0)
                        .child(
                            text("Connection works")
                                .font(k.ty.ui_medium)
                                .color(c.text_base),
                        )
                        .child(
                            text(detail)
                                .font(k.ty.text_small)
                                .color(c.text_muted)
                                .wrap(),
                        ),
                )
                .child(widgets::icon_button(
                    k,
                    &icons::X,
                    "Dismiss",
                    move |s: &mut App, _| dismiss(s, &t),
                ))
        }
        State::Failed { message, docker } => {
            let title = match docker {
                Some(d) => d.headline.clone(),
                None if a.kind == AttemptKind::Test => format!("Test of {} failed", a.subject),
                None => format!("Couldn't connect to {}", a.subject),
            };
            let body = docker
                .as_ref()
                .map(|d| d.explanation.clone())
                .unwrap_or_else(|| message.clone());
            let (t1, t2, t3) = (target.clone(), target.clone(), target.clone());
            let mut actions = row().gap(6.0).child(
                Button::new("Retry")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .icon(&icons::REFRESH)
                    .on_press(move |s: &mut App| retry(s, &t1))
                    .build(k),
            );
            if let Some(key) = on_edit {
                actions = actions.child(
                    Button::new("Edit connection")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App| super::form::edit_entry(s, &key, false))
                        .build(k),
                );
            }
            if docker.is_some() {
                actions = actions.child(
                    Button::new("Connection details")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App| s.home.details_of = Some(t3.clone()))
                        .build(k),
                );
            }
            let copy_message = message.clone();
            actions = actions.child(el().grow(1.0)).child(
                Button::new("Copy error")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App, tx: &mut Tx| {
                        tx.copy(copy_message.clone());
                        s.notices.copied("Copied the error");
                    })
                    .build(k),
            );
            card(col(), c.danger.bg, c.danger.border)
                .child(
                    row()
                        .gap(10.0)
                        .items_start()
                        .child(icon(&icons::CIRCLE_X, 16.0).color(c.danger.icon).mt(1.0))
                        .child(
                            col()
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0)
                                .gap(4.0)
                                .child(text(title).font(k.ty.ui_medium).color(c.text_base).wrap())
                                .child(
                                    text(body)
                                        .font(k.ty.text_small)
                                        .color(c.text_muted)
                                        .wrap()
                                        .selectable(true),
                                ),
                        )
                        .child(widgets::icon_button(
                            k,
                            &icons::X,
                            "Dismiss",
                            move |s: &mut App, _| dismiss(s, &t2),
                        )),
                )
                .child(actions.pl(26.0))
        }
    }
}

/// "Connection details" of a Docker failure: the routes tried and how to
/// publish the port.
pub fn details_dialog(s: &App, k: &Kit, layer: &mut Vec<El>) {
    let c = &k.c;
    let Some(target) = &s.home.details_of else {
        return;
    };
    let Some(a) = s.home.attempt(target) else {
        return;
    };
    let State::Failed {
        docker: Some(d), ..
    } = &a.state
    else {
        return;
    };
    let mono = TextStyle {
        size: 12.0,
        line_height: 18.0,
        ..k.ty.mono
    };
    let mut tried = col()
        .gap(8.0)
        .child(crate::widgets::eyebrow(k, "What was tried", None));
    if d.attempts.is_empty() {
        tried = tried.child(
            text("No route detail was reported for this attempt.")
                .font(k.ty.text_small)
                .color(c.text_muted),
        );
    }
    for r in &d.attempts {
        tried = tried.child(
            text(format!("{} · {}\n{}", r.route.label(), r.target, r.reason))
                .font(mono)
                .color(c.text_base)
                .wrap()
                .padding(10.0)
                .radius(6.0)
                .fill(c.layer_01)
                .w_full(),
        );
    }
    let compose = d.compose_example.clone();
    let body = col().w_full().gap(16.0).child(tried).child(
        col()
            .gap(8.0)
            .child(crate::widgets::eyebrow(
                k,
                "Publish the port on localhost only",
                None,
            ))
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .padding(10.0)
                    .radius(6.0)
                    .fill(c.layer_01)
                    .child(
                        text(d.compose_example.clone())
                            .font(mono)
                            .color(c.text_base)
                            .grow(1.0)
                            .selectable(true),
                    )
                    .child(crate::widgets::icon_button(
                        k,
                        &icons::COPY,
                        "Copy",
                        move |s: &mut App, tx: &mut Tx| {
                            tx.copy(compose.clone());
                            s.notices.copied("Copied the ports line");
                        },
                    )),
            )
            .child(
                text(format!(
                    "Add it to the database service in compose.yaml. {}",
                    d.compose_note
                ))
                .font(k.ty.text_small)
                .color(c.text_muted)
                .wrap(),
            ),
    );
    Dialog::new("docker-details", d.headline.clone())
        .open(true)
        .width(560.0)
        .child(
            col()
                .max_h(480.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(body),
        )
        .on_close(|s: &mut App| s.home.details_of = None)
        .build(k, layer);
}
