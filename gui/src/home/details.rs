//! The right pane for a selected entry: what it connects to, how (Docker
//! routes, environment, access), its attempts, and Connect / Test / Edit.

use super::attempts;
use crate::app::App;
use crate::icons;
use crate::menus::{self, Entry as MenuEntry};
use crate::widgets;
use dbcrust_gui_core::launcher::{
    self, DockerListState, Entry, EnvColor, EnvTag, Publish, Source, TargetIdentity,
};
use dbcrust_gui_core::{ConnectionId, DatabaseTypeExt};
use rune::{Cursor, Cx, El, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Switch};

/// The live connection standing for list entry `key`, if one is open.
pub fn live_for(s: &App, key: &str) -> Option<ConnectionId> {
    let listing = s.home.listing();
    let entry = listing.entry(key)?;
    let identity: TargetIdentity = match entry.source {
        Source::Session(i) => {
            let name = &s.home.sessions.get(i)?.name;
            s.home
                .session_identities
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, id)| id.clone())?
        }
        Source::Recent(i) => TargetIdentity::from_url(&s.home.recents.get(i)?.url)?,
        Source::Docker(i) => {
            let DockerListState::Ready { containers, .. } = &s.home.docker else {
                return None;
            };
            let pin = s.home.daemon.as_ref().and_then(launcher::daemon_pin);
            TargetIdentity::container(&containers.get(i)?.name, pin.as_deref())
        }
    };
    // Docker sessions and recents open on the current context's daemon
    let pin = s.home.daemon.as_ref().and_then(launcher::daemon_pin);
    let server = super::planned_vault_server(s);
    let identity = identity
        .with_docker_daemon(pin.as_deref())
        .with_vault_server(server.as_deref());
    if !identity.may_reuse() {
        return None;
    }
    s.conns
        .iter()
        .find(|c| c.identity.as_ref() == Some(&identity))
        .map(|c| c.id)
}

fn container<'a>(s: &'a App, e: &Entry) -> Option<&'a dbcrust_gui_core::docker::DockerContainer> {
    let Source::Docker(i) = e.source else {
        return None;
    };
    let DockerListState::Ready { containers, .. } = &s.home.docker else {
        return None;
    };
    containers.get(i)
}

pub fn view(s: &App, k: &Kit, cx: &mut Cx<App>, _layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let listing = s.home.listing();
    let Some(e) = s
        .home
        .selected
        .as_deref()
        .and_then(|key| listing.entry(key))
        .cloned()
    else {
        return widgets::empty_state(
            k,
            &icons::PLUG,
            "Pick a connection",
            "Choose one on the left to see how it connects, or create a new one.",
            Some(
                Button::new("New connection")
                    .variant(ButtonVariant::Submit)
                    .control_size(ControlSize::Regular)
                    .icon(&icons::PLUS)
                    .on_press(|s: &mut App| super::open_new_form(s))
                    .build(k),
            ),
        );
    };
    let key = e.key.clone();
    let meta = s.home.meta(&key);
    let forced = super::forced_read_only(s);
    let docker = container(s, &e);
    let stopped = docker.is_some_and(|d| !d.running);
    let live = live_for(s, &key);
    let engine = e.db_type.clone();

    // Header
    let badge = match &engine {
        Some(db) => widgets::engine_badge(k, db, 44.0),
        None => widgets::source_badge(k, &icons::CONTAINER, 220.0, 44.0),
    };
    let mut sub = row().gap(8.0).center_y().flex_wrap();
    if let Some(db) = &engine {
        sub = sub.child(text(db.display_name()).font(k.ty.ui).color(c.text_muted));
    }
    if docker.is_some() {
        sub = sub.child(text("· Docker").font(k.ty.ui).color(c.text_muted));
    }
    if let Some(tag) = meta.env_tag() {
        sub = sub.child(widgets::env_tag(k, &tag));
    }
    if meta.read_only || forced {
        sub = sub.child(widgets::read_only_chip(k));
    }
    let mut header = row().w_full().gap(14.0).center_y().child(badge).child(
        col()
            .grow(1.0)
            .min_w(0.0)
            .gap(4.0)
            .child(
                text(e.title.clone())
                    .font(crate::theme::ty::PAGE_TITLE)
                    .color(c.text_base)
                    .truncate(),
            )
            .child(sub),
    );
    if live.is_some()
        && !s
            .home
            .attempts
            .iter()
            .any(|a| a.target == key && a.is_running())
    {
        header = header.child(
            row()
                .h(24.0)
                .px(9.0)
                .gap(6.0)
                .radius(12.0)
                .center_y()
                .fill(c.success.bg)
                .child(el().size(7.0, 7.0).radius(3.5).fill(c.success.icon))
                .child(
                    text("Connected")
                        .font(k.ty.text_small_medium)
                        .color(c.success.fg),
                ),
        );
    }

    // Properties
    let mono = rune::TextStyle {
        size: 12.5,
        ..k.ty.mono
    };
    let value = |t: String| text(t).font(k.ty.ui).color(c.text_base).wrap();
    let mut props = col()
        .w_full()
        .px(16.0)
        .py(8.0)
        .radius(10.0)
        .fill(c.layer_01)
        .border(1.0, c.border_weak);
    match (&e.source, docker) {
        (Source::Docker(_), Some(d)) => {
            let state = row()
                .gap(6.0)
                .center_y()
                .child(el().size(7.0, 7.0).radius(3.5).fill(if d.running {
                    c.success.icon
                } else {
                    c.icon_faint
                }))
                .child(
                    text(if d.running { "Running" } else { "Stopped" })
                        .font(k.ty.ui_medium)
                        .color(c.text_base),
                )
                .child(
                    text(d.status.clone())
                        .font(k.ty.text_small)
                        .color(c.text_faint)
                        .truncate(),
                );
            props = props.child(widgets::property(k, "Container", state));
            if let DockerListState::Ready {
                context: Some(ctx), ..
            } = &s.home.docker
            {
                props = props.child(widgets::property(k, "Context", value(ctx.clone())));
            }
            props = props.child(widgets::property(
                k,
                "Image",
                text(d.image.clone()).font(mono).color(c.text_base).wrap(),
            ));
            props = props.child(widgets::property(
                k,
                "Database port",
                value(d.container_port.map_or("Unknown".into(), |p| p.to_string())),
            ));
            let publish = launcher::publish_state(d);
            let mut pub_line = col().gap(2.0).child(value(publish.status_line()));
            if publish == Publish::NotPublished {
                pub_line = pub_line.child(
                    text("DBCrust picks the route when you connect")
                        .font(k.ty.text_small)
                        .color(c.text_faint),
                );
            }
            props = props.child(widgets::property(k, "Publishing", pub_line));
            let route = if !d.running {
                "Start the container to connect".to_string()
            } else {
                live.and_then(|id| s.conn(id))
                    .and_then(|l| l.handle.as_ref())
                    .and_then(|h| h.route())
                    .map(|r| match &r.helper {
                        Some(h) => format!("{} · {h} relay", r.kind.label()),
                        None => format!("{} · {}:{}", r.kind.label(), r.host, r.port),
                    })
                    .unwrap_or_else(|| match publish {
                        Publish::Published { host, port } => {
                            format!("Direct through {host}:{port}")
                        }
                        _ => "Chosen when you connect".into(),
                    })
            };
            props = props.child(widgets::property(k, "Route", value(route)));
        }
        (Source::Session(i), _) => {
            if let Some(session) = s.home.sessions.get(*i) {
                props = props.child(widgets::property(
                    k,
                    "Connection",
                    text(session.target.clone())
                        .font(mono)
                        .color(c.text_base)
                        .wrap(),
                ));
            }
            if let Some(db) = &engine {
                props = props.child(widgets::property(
                    k,
                    "Engine",
                    value(db.display_name().into()),
                ));
            }
        }
        (Source::Recent(i), _) => {
            if let Some(r) = s.home.recents.get(*i) {
                props = props.child(widgets::property(
                    k,
                    "Connection",
                    text(launcher::recent_endpoint(r))
                        .font(mono)
                        .color(c.text_base)
                        .wrap(),
                ));
                let age = chrono::Utc::now()
                    .signed_duration_since(r.timestamp)
                    .num_seconds();
                props = props.child(widgets::property(
                    k,
                    "Last used",
                    value(dbcrust_gui_core::url_builder::relative_age(age)),
                ));
            }
            if let Some(db) = &engine {
                props = props.child(widgets::property(
                    k,
                    "Engine",
                    value(db.display_name().into()),
                ));
            }
        }
        _ => {}
    }
    props = props.child(widgets::property(
        k,
        "Environment",
        env_picker(&key, meta.env_tag(), k),
    ));
    let ro_hint = if forced {
        "Settings make every connection read-only"
    } else if meta.read_only {
        "Writes are blocked"
    } else {
        "Reads and writes"
    };
    let key_ro = key.clone();
    props = props.child(widgets::property(
        k,
        "Access",
        row()
            .gap(10.0)
            .center_y()
            .child(
                Switch::new(meta.read_only || forced)
                    .label("Open read-only")
                    .hide_label()
                    .disabled(forced)
                    .on_toggle(move |s: &mut App| {
                        let mut m = s.home.meta(&key_ro);
                        m.read_only = !m.read_only;
                        super::set_meta(s, m);
                    })
                    .build(k),
            )
            .child(
                col()
                    .gap(1.0)
                    .child(
                        text("Open read-only")
                            .font(k.ty.ui_medium)
                            .color(c.text_base),
                    )
                    .child(text(ro_hint).font(k.ty.text_small).color(c.text_faint)),
            ),
    ));

    let note = match (&e.source, &engine) {
        (Source::Docker(_), _) => {
            Some("User, password and database come from the container's environment variables.")
        }
        (Source::Session(_), Some(db)) if !db.is_file_based() => Some(
            "Passwords are never stored with a saved connection: DBCrust finds them in its secret store, ~/.pgpass or ~/.my.cnf, or runs the session’s password_command.",
        ),
        _ => None,
    };
    let mut content = col()
        .w_full()
        .max_w(680.0)
        .gap(18.0)
        .child(header)
        .child(attempts::panels(
            s,
            &key,
            k,
            (!matches!(e.source, Source::Docker(_))).then(|| key.clone()),
        ))
        .child(props);
    if let Some(n) = note {
        content = content.child(
            row()
                .w_full()
                .gap(8.0)
                .items_start()
                .child(icon(&icons::INFO, 13.0).color(c.icon_faint).mt(2.0))
                .child(
                    text(n)
                        .font(k.ty.text_small)
                        .color(c.text_faint)
                        .wrap()
                        .shrink()
                        .min_w(0.0)
                        .grow(1.0),
                ),
        );
    }

    // Footer
    let wide = cx.layout_size("main").is_some_and(|[w, _]| w >= 1000.0);
    let mut hints = row().gap(16.0).center_y().grow(1.0);
    if stopped {
        hints = hints.child(
            text("Stopped containers can't be connected to. Start it, then refresh.")
                .font(k.ty.text_small)
                .color(c.text_faint)
                .wrap(),
        );
    } else {
        hints = hints.child(widgets::hint(k, &["↵"], "Connect"));
        if wide {
            hints = hints.child(widgets::hint(k, &[widgets::shift_key(), "↵"], "Read-only"));
        }
        if !matches!(e.source, Source::Docker(_)) {
            hints = hints.child(widgets::hint(k, &[widgets::mod_key(), "E"], "Edit"));
        }
    }
    let busy =
        s.home.attempts.iter().any(|a| {
            (a.target == key || a.target == attempts::test_target(&key)) && a.is_running()
        });
    let (kc, kt, ke, km) = (key.clone(), key.clone(), key.clone(), key.clone());
    let reuse = live.is_some_and(|id| {
        s.conn(id)
            .is_some_and(|l| l.summary.read_only == (meta.read_only || forced))
    });
    let primary_label = if reuse { "Open workspace" } else { "Connect" };
    let mut buttons = row().gap(6.0).center_y();
    buttons = buttons.child(widgets::icon_button(
        k,
        &icons::MORE,
        "More",
        move |s: &mut App, _| s.toggle_menu(&format!("entry:{km}")),
    ));
    if !matches!(e.source, Source::Docker(_)) {
        buttons = buttons.child(
            Button::new("Edit")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .on_press(move |s: &mut App| super::form::edit_entry(s, &ke, false))
                .build(k),
        );
    }
    buttons = buttons
        .child(
            Button::new("Test")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .disabled(stopped || busy)
                .help("Connect and close again: nothing is opened or recorded")
                .on_press(move |s: &mut App| super::test_key(s, &kt))
                .build(k),
        )
        .child(
            Button::new(primary_label)
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Regular)
                .icon(if reuse {
                    &icons::ARROW_RIGHT
                } else {
                    &icons::PLUG
                })
                .disabled(stopped || busy)
                .on_press(move |s: &mut App| super::connect_key(s, &kc, None))
                .build(k),
        );
    let footer = row()
        .key("details-footer")
        .w_full()
        .h(60.0)
        .px(28.0)
        .gap(12.0)
        .center_y()
        .child(
            el().key("rule")
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .h(1.0)
                .fill(c.border_weak),
        )
        .child(hints)
        .child(buttons);
    col()
        .key("details")
        .w_full()
        .h_full()
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(
                    col()
                        .w_full()
                        .px(28.0)
                        .pt(24.0)
                        .pb(28.0)
                        .items_center()
                        .child(content),
                ),
        )
        .child(footer)
}

/// The environment pills: None, Local, Development, Staging, Production.
fn env_picker(key: &str, current: Option<EnvTag>, k: &Kit) -> El {
    let c = &k.c;
    let mut pills = row().gap(6.0).flex_wrap();
    let none_selected = current.is_none();
    let k0 = key.to_string();
    pills = pills.child(pill(k, "None", None, none_selected, move |s: &mut App| {
        let mut m = s.home.meta(&k0);
        m.set_env(None);
        super::set_meta(s, m);
    }));
    for (label, color) in launcher::ENVIRONMENT_PRESETS {
        let selected = current.as_ref().is_some_and(|t| t.label == label);
        let kk = key.to_string();
        pills = pills.child(pill(k, label, Some(color), selected, move |s: &mut App| {
            let mut m = s.home.meta(&kk);
            m.set_env(Some(EnvTag {
                label: label.to_string(),
                color,
            }));
            super::set_meta(s, m);
        }));
    }
    let _ = c;
    pills
}

fn pill(
    k: &Kit,
    label: &str,
    color: Option<EnvColor>,
    selected: bool,
    f: impl Fn(&mut App) + 'static,
) -> El {
    let c = &k.c;
    let tint = color.map(|col| crate::theme::env_tint(col, k));
    let mut p = row()
        .h(24.0)
        .px(9.0)
        .gap(6.0)
        .radius(12.0)
        .center_y()
        .cursor(Cursor::Pointer)
        .border(
            1.0,
            if selected {
                tint.map_or(c.border_strong, |t| t.solid)
            } else {
                c.border_weak
            },
        )
        .child(
            text(label.to_string())
                .font(k.ty.text_small_medium)
                .color(if selected { c.text_base } else { c.text_muted }),
        );
    if let Some(t) = tint {
        p = p.child(el().size(7.0, 7.0).radius(3.5).fill(t.solid));
        if selected {
            p = p.fill(t.fill);
        }
    } else if selected {
        p = p.fill(c.layer_02);
    }
    p.hover(c.hover).on_press(f)
}

/// The context / "…" menu of a list entry.
pub fn entry_menu(s: &App, e: &Entry, k: &Kit, layer: &mut Vec<El>) {
    let id = format!("entry:{}", e.key);
    if !s.menu_open(&id) {
        return;
    }
    let key = e.key.clone();
    let is_docker = matches!(e.source, Source::Docker(_));
    let is_session = matches!(e.source, Source::Session(_));
    let target = match e.source {
        Source::Docker(_) => e.title.clone(),
        _ => e.subtitle.clone(),
    };
    let (k1, k2, k3, k4, k5) = (
        key.clone(),
        key.clone(),
        key.clone(),
        key.clone(),
        key.clone(),
    );
    let entries = move || {
        let mut v: Vec<MenuEntry> = vec![
            menus::icon_item(&icons::PLUG, "Connect", move |s, _| {
                super::connect_key(s, &k1, None)
            })
            .shortcut("↵")
            .into(),
            menus::icon_item(&icons::LOCK, "Connect read-only", move |s, _| {
                super::connect_key(s, &k2, Some(true))
            })
            .shortcut(widgets::shift_chord("↵"))
            .into(),
        ];
        if !is_docker {
            v.push(
                menus::icon_item(&icons::PENCIL, "Edit", move |s, _| {
                    super::form::edit_entry(s, &k3, false)
                })
                .shortcut(widgets::mod_chord("E"))
                .into(),
            );
        }
        v.push(MenuEntry::Separator);
        v.push(
            menus::item(
                if is_session {
                    "Duplicate"
                } else {
                    "Save as connection…"
                },
                move |s, _| super::form::edit_entry(s, &k4, true),
            )
            .into(),
        );
        let t = target.clone();
        v.push(
            menus::icon_item(&icons::COPY, "Copy target", move |s, tx: &mut Tx| {
                tx.copy(t.clone());
                s.notices.copied("Copied the target");
            })
            .into(),
        );
        if !is_docker {
            v.push(MenuEntry::Separator);
            v.push(
                menus::icon_item(
                    &icons::TRASH,
                    if is_session {
                        "Delete…"
                    } else {
                        "Remove from Recent…"
                    },
                    move |s, _| super::confirm_remove(s, &k5),
                )
                .into(),
            );
        }
        v
    };
    let fallback = None;
    menus::context(s, k, &id, fallback, entries, layer);
}
