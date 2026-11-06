//! "Connect with Vault": address → database → role → connect, each step
//! asking Vault what the token can use. Replies of steps already left are
//! dropped.

use crate::app::App;
use crate::icons;
use dbcrust_gui_core::ConnectRequest;
use dbcrust_gui_core::url_builder::{self as urls, VaultSpec};
use dbcrust_gui_core::vault;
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
    generation: u64,
}

pub fn open(s: &mut App) {
    let read_only = s
        .home
        .selected
        .as_ref()
        .is_some_and(|k| s.home.meta(k).read_only)
        || super::forced_read_only(s);
    let addr = s.home.vault_addr.clone().unwrap_or_default();
    s.home.vault = Some(Wizard {
        step: Step::Address,
        addr: TextEdit::new(addr),
        mount: TextEdit::new("database"),
        detected: None,
        detecting: true,
        token: true,
        databases: Load::Idle,
        roles: Load::Idle,
        database: None,
        role: None,
        connecting: false,
        error: None,
        read_only,
        generation: 0,
    });
    let store = s.store.clone();
    s.tasks.blocking(
        move || vault::detect_environment(&store),
        |s, env, _| {
            let Some(w) = s.home.vault.as_mut() else {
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
    w.generation += 1;
    let generation = w.generation;
    w.step = Step::Database;
    w.databases = Load::Loading;
    w.error = None;
    let (mount, a) = (w.mount.text.trim().to_string(), addr(w));
    s.home.vault_addr = a.clone();
    let remembered = a.clone();
    s.prefs.change(|g| g.vault_addr = remembered);
    let store = s.store.clone();
    s.tasks.spawn(vault::list_databases(&store, mount, a), move |s, result, _| {
        let Some(w) = s.home.vault.as_mut().filter(|w| w.generation == generation) else { return };
        w.databases = match result {
            Ok(list) if list.is_empty() => Load::Failed("No database configs in this mount. Check the mount path and your token's permissions.".into()),
            Ok(list) => Load::Ready(list),
            Err(e) => Load::Failed(e.to_string()),
        };
    });
}

fn pick_database(s: &mut App, database: String) {
    let Some(w) = s.home.vault.as_mut() else {
        return;
    };
    w.generation += 1;
    let generation = w.generation;
    w.database = Some(database.clone());
    w.role = None;
    w.roles = Load::Loading;
    w.step = Step::Role;
    let (mount, a) = (w.mount.text.trim().to_string(), addr(w));
    let store = s.store.clone();
    s.tasks.spawn(vault::list_roles(&store, mount, database, a), move |s, result, _| {
        let Some(w) = s.home.vault.as_mut().filter(|w| w.generation == generation) else { return };
        match result {
            Ok(roles) if roles.len() == 1 => {
                w.role = roles.first().cloned();
                w.roles = Load::Ready(roles);
                w.step = Step::Confirm;
            }
            Ok(roles) if roles.is_empty() => w.roles = Load::Failed("Your token can't read any role of this database. Ask for access, or pick another database.".into()),
            Ok(roles) => w.roles = Load::Ready(roles),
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
    w.connecting = true;
    w.error = None;
    let store = s.store.clone();
    s.tasks.spawn(
        dbcrust_gui_core::ConnectionHandle::connect(request, store),
        |s, result, _| match result {
            Ok((handle, summary)) => {
                s.home.vault = None;
                crate::conns::register(s, Some(handle), summary, None, None);
            }
            Err(e) => {
                if let Some(w) = s.home.vault.as_mut() {
                    w.connecting = false;
                    w.error = Some(e.to_string());
                }
            }
        },
    );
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
            item = item.cursor(Cursor::Pointer).on_press(move |s: &mut App| {
                if let Some(w) = s.home.vault.as_mut() {
                    w.step = step;
                }
            });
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
                    .child(list(roles, w.role.as_deref(), k, |s, role| {
                        if let Some(w) = s.home.vault.as_mut() {
                            w.role = Some(role);
                            w.step = Step::Confirm;
                        }
                    }));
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
