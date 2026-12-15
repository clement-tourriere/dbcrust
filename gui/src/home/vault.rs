//! "Connect with Vault": address → database → role → connect, each step
//! asking Vault what the token can use. Replies of steps already left, and of
//! a wizard since closed, are dropped (and what they opened is closed).

use crate::app::App;
use crate::icons;
use dbcrust_gui_core::launcher::EnvTag;
use dbcrust_gui_core::types::ConnectionSummary;
use dbcrust_gui_core::url_builder::{self as urls, VaultSpec};
use dbcrust_gui_core::vault;
use dbcrust_gui_core::{ConnectRequest, ConnectionHandle, GuiResult};
use rune::{Cursor, El, ScrollSpec, TextEdit, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit, Spinner, TextInput};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Address,
    Database,
    Role,
    Confirm,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Load<T> {
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

pub struct Wizard {
    pub step: Step,
    pub addr: TextEdit,
    pub mount: TextEdit,
    pub detected: Option<String>,
    pub detecting: bool,
    pub token: bool,
    pub databases: Load<Vec<String>>,
    pub roles: Load<Vec<String>>,
    pub database: Option<String>,
    pub role: Option<String>,
    pub connecting: bool,
    pub error: Option<String>,
    pub read_only: bool,
    env: Option<EnvTag>,
    /// What the form's `vault://` URL already names.
    hint: VaultSpec,
    /// The connection form this was opened from.
    form: Option<u64>,
    /// This opening of the wizard.
    id: u64,
    /// Which request a reply belongs to: unique across every wizard.
    generation: u64,
}

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_generation() -> u64 {
    GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The wizard a reply to request `generation` belongs to, if still shown.
fn waiting(s: &mut App, generation: u64) -> Option<&mut Wizard> {
    s.home.vault.as_mut().filter(|w| w.generation == generation)
}

/// A choice is being changed: the connection asked for with the previous one
/// is no longer wanted (it is closed when it arrives).
fn abandon_connect(w: &mut Wizard) {
    if w.connecting {
        w.generation = next_generation();
        w.connecting = false;
    }
    w.error = None;
}

fn go_back(s: &mut App, step: Step) {
    if let Some(w) = s.home.vault.as_mut() {
        abandon_connect(w);
        w.step = step;
    }
}

fn pick_role(s: &mut App, role: String) {
    if let Some(w) = s.home.vault.as_mut() {
        abandon_connect(w);
        w.role = Some(role);
        w.step = Step::Confirm;
    }
}

/// Open the wizard. From the connection form, its Read-only switch,
/// environment and `vault://` fields apply.
pub fn open(s: &mut App) {
    let form = (s.home.pane == super::Pane::Form).then_some(&s.home.form);
    let selected = s.home.selected.as_ref().map(|k| s.home.meta(k));
    let read_only = match form {
        Some(form) => form.read_only,
        None => selected.as_ref().is_some_and(|m| m.read_only),
    } || super::forced_read_only(s);
    let env = match form {
        Some(form) => form.env.clone(),
        None => None,
    };
    let hint = form
        .filter(|form| form.kind == super::form::Kind::Vault)
        .and_then(|form| form.vault.clone())
        .unwrap_or_default();
    let form = form.map(|form| form.generation);
    let generation = next_generation();
    let addr = s.home.vault_addr.clone().unwrap_or_default();
    s.home.vault = Some(Wizard {
        step: Step::Address,
        addr: TextEdit::new(addr),
        mount: TextEdit::new(if hint.mount.is_empty() {
            "database"
        } else {
            &hint.mount
        }),
        detected: None,
        detecting: !s.demo,
        token: true,
        databases: Load::Idle,
        roles: Load::Idle,
        database: Some(hint.database.clone()).filter(|d| !d.is_empty()),
        role: None,
        connecting: false,
        error: None,
        read_only,
        env,
        hint,
        form,
        id: generation,
        generation,
    });
    // Headless demo and tests never look at the real environment
    if s.demo {
        return;
    }
    let store = s.store.clone();
    s.tasks.blocking(
        move || vault::detect_environment(&store),
        move |s, env, _| {
            // Only for the wizard that asked, whatever step it is on by now
            let Some(w) = s.home.vault.as_mut().filter(|w| w.id == generation) else {
                return;
            };
            w.detecting = false;
            w.token = env.token_available;
            w.detected = env.source.clone();
            if w.addr.text.trim().is_empty() {
                if let Some(a) = env.addr {
                    w.addr.replace_text(a);
                }
            }
        },
    );
}

fn addr(w: &Wizard) -> Option<String> {
    Some(w.addr.text.trim().to_string()).filter(|a| !a.is_empty())
}

fn list_databases(s: &mut App) {
    let Some(w) = s.home.vault.as_mut() else {
        return;
    };
    w.generation = next_generation();
    let generation = w.generation;
    w.connecting = false;
    w.step = Step::Database;
    w.databases = Load::Loading;
    w.error = None;
    let (mount, a) = (w.mount.text.trim().to_string(), addr(w));
    s.home.vault_addr = a.clone();
    let remembered = a.clone();
    s.prefs.change(|g| g.vault_addr = remembered);
    let store = s.store.clone();
    s.tasks.spawn(
        vault::list_databases(&store, mount, a),
        move |s, result, _| databases_listed(s, generation, result),
    );
}

fn databases_listed(s: &mut App, generation: u64, result: GuiResult<Vec<String>>) {
    let Some(w) = waiting(s, generation) else {
        return;
    };
    w.databases = match result {
        Ok(list) if list.is_empty() => Load::Failed(
            "No database configs in this mount. Check the mount path and your token's permissions."
                .into(),
        ),
        Ok(list) => Load::Ready(list),
        Err(e) => Load::Failed(e.to_string()),
    };
}

fn pick_database(s: &mut App, database: String) {
    let Some(w) = s.home.vault.as_mut() else {
        return;
    };
    abandon_connect(w);
    w.generation = next_generation();
    let generation = w.generation;
    w.database = Some(database.clone());
    w.role = None;
    w.roles = Load::Loading;
    w.step = Step::Role;
    let (mount, a) = (w.mount.text.trim().to_string(), addr(w));
    let store = s.store.clone();
    s.tasks.spawn(vault::list_roles(&store, mount, database, a), move |s, result, _| {
        let Some(w) = waiting(s, generation) else { return };
        match result {
            Ok(roles) if roles.len() == 1 => {
                w.role = roles.first().cloned();
                w.roles = Load::Ready(roles);
                w.step = Step::Confirm;
            }
            Ok(roles) if roles.is_empty() => w.roles = Load::Failed("Your token can't read any role of this database. Ask for access, or pick another database.".into()),
            Ok(roles) => {
                // Highlight the role the form named
                w.role = roles.iter().find(|r| **r == w.hint.role).cloned();
                w.roles = Load::Ready(roles);
            }
            Err(e) => w.roles = Load::Failed(e.to_string()),
        }
    });
}

fn spec(w: &Wizard) -> VaultSpec {
    VaultSpec {
        role: w.role.clone().unwrap_or_default(),
        mount: w.mount.text.trim().to_string(),
        database: w.database.clone().unwrap_or_default(),
    }
}

fn connect(s: &mut App) {
    let Some(w) = s.home.vault.as_mut() else {
        return;
    };
    let spec = spec(w);
    let request = ConnectRequest::url(urls::build_vault_url(&spec))
        .vault_addr(addr(w))
        .read_only(w.read_only);
    w.generation = next_generation();
    let generation = w.generation;
    w.connecting = true;
    w.error = None;
    let store = s.store.clone();
    s.tasks.spawn(
        ConnectionHandle::connect(request, store),
        move |s, result, _| connected(s, generation, result),
    );
}

fn connected(
    s: &mut App,
    generation: u64,
    result: GuiResult<(ConnectionHandle, ConnectionSummary)>,
) {
    let waiting = waiting(s, generation).is_some();
    match result {
        Ok((handle, summary)) => {
            // Closed or started over meanwhile: nobody wants this session
            let Some(w) = s.home.vault.take_if(|w| w.generation == generation) else {
                handle.close();
                return;
            };
            if w.form == Some(s.home.form.generation) {
                s.home.form.touched = false;
            }
            crate::conns::register(s, Some(handle), summary, None, w.env);
        }
        Err(e) if waiting => {
            if let Some(w) = s.home.vault.as_mut() {
                w.connecting = false;
                w.error = Some(e.to_string());
            }
        }
        Err(_) => {}
    }
}

fn stepper(w: &Wizard, k: &Kit) -> El {
    let c = &k.c;
    let steps = [
        (Step::Address, "Address"),
        (Step::Database, "Database"),
        (Step::Role, "Role"),
        (Step::Confirm, "Connect"),
    ];
    let current = steps.iter().position(|(s, _)| *s == w.step).unwrap_or(0);
    let mut r = row().gap(6.0).center_y();
    for (i, (step, label)) in steps.iter().enumerate() {
        let done = i < current;
        let step = *step;
        let mut item = row()
            .gap(6.0)
            .center_y()
            .child(
                row()
                    .size(18.0, 18.0)
                    .radius(9.0)
                    .center()
                    .fill(if i <= current {
                        c.bg_accent
                    } else {
                        c.layer_02
                    })
                    .child(
                        text((i + 1).to_string())
                            .font(crate::theme::ty::BADGE)
                            .color(if i <= current {
                                c.text_contrast
                            } else {
                                c.text_muted
                            }),
                    ),
            )
            .child(
                text(*label)
                    .font(k.ty.text_small_medium)
                    .color(if i == current {
                        c.text_base
                    } else {
                        c.text_muted
                    }),
            );
        if done {
            item = item
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut App| go_back(s, step));
        }
        r = r.child(item);
        if i + 1 < steps.len() {
            r = r.child(el().w(18.0).h(1.0).fill(c.border_weak));
        }
    }
    r
}

fn list(items: &[String], selected: Option<&str>, k: &Kit, pick: fn(&mut App, String)) -> El {
    let c = &k.c;
    let mut column = col().w_full().gap(2.0);
    for item in items {
        let value = item.clone();
        let is = selected == Some(item.as_str());
        column = column.child(
            row()
                .w_full()
                .h(32.0)
                .px(10.0)
                .radius(6.0)
                .center_y()
                .cursor(Cursor::Pointer)
                .fill(if is {
                    c.layer_02
                } else {
                    rune::Color::TRANSPARENT
                })
                .hover(c.hover)
                .child(
                    text(item.clone())
                        .font(rune::TextStyle {
                            size: 12.5,
                            ..k.ty.mono
                        })
                        .color(c.text_base),
                )
                .on_press(move |s: &mut App| pick(s, value.clone())),
        );
    }
    col()
        .w_full()
        .max_h(280.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(column)
}

pub fn view(s: &App, k: &Kit, layer: &mut Vec<El>) {
    let Some(w) = &s.home.vault else { return };
    let c = &k.c;
    let mut body = col().w_full().gap(14.0).child(stepper(w, k));
    let loading = |label: String| {
        row()
            .gap(8.0)
            .center_y()
            .child(Spinner::new().size(14.0).build(k))
            .child(text(label).font(k.ty.text_small).color(c.text_muted))
    };
    let failure = |e: &str| {
        row()
            .w_full()
            .gap(8.0)
            .items_start()
            .padding(10.0)
            .radius(8.0)
            .fill(c.danger.bg)
            .child(icon(&icons::CIRCLE_X, 14.0).color(c.danger.icon))
            .child(
                text(e.to_string())
                    .font(k.ty.text_small)
                    .color(c.text_base)
                    .wrap()
                    .shrink(),
            )
    };
    match w.step {
        Step::Address => {
            let hint = if w.detecting {
                "Looking for VAULT_ADDR and a token…".to_string()
            } else if let Some(src) = &w.detected {
                format!("Detected from {src}")
            } else if w.addr.text.trim().is_empty() {
                "No address detected. Enter it, or set VAULT_ADDR before launching DBCrust.".into()
            } else {
                String::new()
            };
            body = body
                .child(
                    col()
                        .gap(6.0)
                        .child(
                            text("Vault address")
                                .font(k.ty.text_small_medium)
                                .color(c.text_muted),
                        )
                        .child(
                            TextInput::new(&w.addr)
                                .width(None)
                                .placeholder("https://vault.example.com:8200")
                                .label("Vault address")
                                .on_edit(|s: &mut App| addr_edit(s))
                                .build(k),
                        ),
                )
                .child(text(hint).font(k.ty.text_small).color(c.text_faint))
                .child(
                    col()
                        .gap(6.0)
                        .child(
                            text("Mount")
                                .font(k.ty.text_small_medium)
                                .color(c.text_muted),
                        )
                        .child(
                            TextInput::new(&w.mount)
                                .width(None)
                                .placeholder("database")
                                .label("Mount")
                                .on_edit(|s: &mut App| mount_edit(s))
                                .build(k),
                        )
                        .child(
                            text("Secrets engine that holds the database configs")
                                .font(k.ty.text_small)
                                .color(c.text_faint),
                        ),
                );
            if !w.token && !w.detecting {
                body = body.child(failure("No Vault token found. Set VAULT_TOKEN, run `vault login`, or configure vault_credential_process, then continue."));
            }
            body = body.child(
                row().w_full().justify_end().child(
                    Button::new("List databases")
                        .variant(ButtonVariant::Submit)
                        .control_size(ControlSize::Regular)
                        .on_press(|s: &mut App| list_databases(s))
                        .build(k),
                ),
            );
        }
        Step::Database => match &w.databases {
            Load::Loading | Load::Idle => {
                body = body.child(loading(format!(
                    "Listing databases in “{}”…",
                    w.mount.text.trim()
                )))
            }
            Load::Failed(e) => {
                body = body.child(failure(e)).child(
                    Button::new("Try again")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut App| list_databases(s))
                        .build(k),
                )
            }
            Load::Ready(list_) => {
                body = body
                    .child(
                        text(format!(
                            "{} databases in “{}”",
                            list_.len(),
                            w.mount.text.trim()
                        ))
                        .font(k.ty.ui_medium)
                        .color(c.text_base),
                    )
                    .child(list(list_, w.database.as_deref(), k, pick_database));
            }
        },
        Step::Role => match &w.roles {
            Load::Loading | Load::Idle => {
                body = body.child(loading("Reading the roles your token can use…".into()))
            }
            Load::Failed(e) => body = body.child(failure(e)),
            Load::Ready(roles) => {
                body = body
                    .child(
                        text("Choose a role")
                            .font(k.ty.ui_medium)
                            .color(c.text_base),
                    )
                    .child(list(roles, w.role.as_deref(), k, pick_role));
            }
        },
        Step::Confirm => {
            let sp = spec(w);
            let prop = |l: &str, v: String| {
                crate::widgets::property(
                    k,
                    l,
                    text(v)
                        .font(rune::TextStyle {
                            size: 12.5,
                            ..k.ty.mono
                        })
                        .color(c.text_base),
                )
            };
            body = body
                .child(
                    col()
                        .w_full()
                        .px(14.0)
                        .py(6.0)
                        .radius(8.0)
                        .fill(c.layer_01)
                        .child(prop(
                            "Address",
                            addr(w).unwrap_or_else(|| "from VAULT_ADDR".into()),
                        ))
                        .child(prop("Mount", sp.mount.clone()))
                        .child(prop("Database", sp.database.clone()))
                        .child(prop("Role", sp.role.clone())),
                )
                .child(
                    text(urls::build_vault_url(&sp))
                        .font(rune::TextStyle {
                            size: 12.0,
                            ..k.ty.mono
                        })
                        .color(c.text_faint),
                )
                .child(
                    text("Vault issues short-lived credentials for this role when you connect.")
                        .font(k.ty.text_small)
                        .color(c.text_muted),
                );
            if let Some(e) = &w.error {
                body = body.child(failure(e));
            }
            body = body.child(
                row().w_full().justify_end().child(
                    Button::new(if w.connecting {
                        "Connecting…"
                    } else {
                        "Connect"
                    })
                    .variant(ButtonVariant::Submit)
                    .control_size(ControlSize::Regular)
                    .icon(&icons::PLUG)
                    .disabled(w.connecting)
                    .on_press(|s: &mut App| connect(s))
                    .build(k),
                ),
            );
        }
    }
    Dialog::new("vault", "Connect with Vault")
        .open(true)
        .width(560.0)
        .child(body)
        .on_close(|s: &mut App| s.home.vault = None)
        .build(k, layer);
}

fn mount_edit(s: &mut App) -> &mut TextEdit {
    match s.home.vault.as_mut() {
        Some(w) => &mut w.mount,
        None => &mut s.scratch_edit,
    }
}

fn addr_edit(s: &mut App) -> &mut TextEdit {
    match s.home.vault.as_mut() {
        Some(w) => &mut w.addr,
        None => &mut s.scratch_edit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Pane;
    use crate::home::form::Kind;

    #[test]
    fn a_reply_to_an_earlier_wizard_is_dropped() {
        let mut app = App::demo();
        open(&mut app);
        let earlier = app.home.vault.as_ref().unwrap().generation;
        app.home.vault = None;
        open(&mut app);
        databases_listed(&mut app, earlier, Ok(vec!["other".into()]));
        assert_eq!(app.home.vault.as_ref().unwrap().databases, Load::Idle);
    }

    #[test]
    fn the_wizard_takes_the_form_switch_and_hint() {
        let mut app = App::demo();
        app.home.pane = Pane::Form;
        app.home.form.kind = Kind::Vault;
        app.home.form.read_only = true;
        app.home.form.vault = urls::parse_vault_url("vault://kv-db/shop");
        open(&mut app);
        let w = app.home.vault.as_ref().unwrap();
        assert!(w.read_only);
        assert_eq!(w.mount.text, "kv-db");
        assert_eq!(w.database.as_deref(), Some("shop"));
    }

    #[test]
    fn changing_a_choice_while_connecting_abandons_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.db");
        std::fs::File::create(&path).unwrap();
        let changes: [fn(&mut App); 3] = [
            |app| go_back(app, Step::Role),
            |app| pick_role(app, "other".into()),
            |app| pick_database(app, "other".into()),
        ];
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for change in changes {
            let mut app = App::demo();
            open(&mut app);
            let w = app.home.vault.as_mut().unwrap();
            (w.step, w.connecting) = (Step::Confirm, true);
            let generation = w.generation;
            change(&mut app);
            let w = app.home.vault.as_ref().unwrap();
            assert!(!w.connecting, "Connect is offered again");
            // Any live connection stands in for Vault's
            let opened = runtime.block_on(ConnectionHandle::connect(
                ConnectRequest::url(format!("sqlite://{}", path.display())),
                app.store.clone(),
            ));
            assert!(opened.is_ok());
            connected(&mut app, generation, opened);
            assert!(app.conns.is_empty(), "nobody asked for it any more");
            assert!(app.home.vault.is_some(), "the wizard stays");
        }
    }

    #[test]
    fn a_connection_arriving_after_the_wizard_closed_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.db");
        std::fs::File::create(&path).unwrap();
        let mut app = App::demo();
        open(&mut app);
        let generation = app.home.vault.as_ref().unwrap().generation;
        // Any live connection stands in for Vault's
        let opened = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(ConnectionHandle::connect(
                ConnectRequest::url(format!("sqlite://{}", path.display())),
                app.store.clone(),
            ));
        assert!(opened.is_ok());
        app.home.vault = None;
        connected(&mut app, generation, opened);
        assert!(app.conns.is_empty());
    }
}
