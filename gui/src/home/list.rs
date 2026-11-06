//! The left pane of the Connections page: search, the All / Saved / Recent
//! / Docker filter, and one list of saved sessions, recent connections and
//! containers.

use super::{Pane, attempts};
use crate::app::App;
use crate::icons;
use crate::widgets;
use dbcrust_gui_core::launcher::{
    DockerListState, DockerNote, Filter, ListRow, Listing, Section, Source,
};
use rune::{Color, Cursor, El, PointerPress, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, TextInput};

pub fn view(s: &App, k: &Kit, narrow: bool, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let listing = s.home.listing();
    let header = row()
        .w_full()
        .h(40.0)
        .gap(8.0)
        .center_y()
        .child(
            text("Connections")
                .font(crate::theme::ty::HEADING)
                .color(c.text_base)
                .grow(1.0),
        )
        .child(
            Button::new("New")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .icon(&icons::PLUS)
                .help(format!(
                    "New connection ({})",
                    crate::commands::Command::NewConnection
                        .shortcut()
                        .unwrap_or_default()
                ))
                .on_press(|s: &mut App| super::open_new_form(s))
                .build(k),
        );
    let mut search = TextInput::new(&s.home.search)
        .width(None)
        .placeholder("Search connections…")
        .leading_icon(&icons::SEARCH)
        .label("Search connections")
        .on_edit(|s: &mut App| &mut s.home.search)
        .on_key(|s: &mut App, ev: &rune::KeyEvent, tx: &mut Tx| {
            matches!(
                ev.key,
                rune::Key::Up | rune::Key::Down | rune::Key::Enter | rune::Key::Escape
            ) && super::key(s, ev, tx)
        });
    if !s.home.search.text.is_empty() {
        search = search.clear_button();
    }
    let search = search.build(k);
    let mut chips = row().w_full().gap(4.0).center_y();
    for f in Filter::ALL {
        let count = match f {
            Filter::All => None,
            Filter::Saved => Some(listing.saved_count),
            Filter::Recent => Some(listing.recent_count),
            Filter::Docker => Some(listing.docker_count),
        };
        let active = s.home.filter == f;
        let mut chip = row()
            .key(format!("filter-{}", f.label()))
            .role("tab")
            .checked(active)
            .h(26.0)
            .px(9.0)
            .gap(5.0)
            .radius(13.0)
            .center_y()
            .cursor(Cursor::Pointer)
            .child(
                text(f.label())
                    .font(k.ty.text_small_medium)
                    .color(if active { c.text_base } else { c.text_muted }),
            );
        if let Some(n) = count.filter(|n| *n > 0) {
            chip = chip.child(
                text(n.to_string())
                    .font(k.ty.text_xsmall)
                    .color(c.text_faint),
            );
        }
        chip = if active {
            chip.fill(c.layer_02).border(1.0, c.border_weak)
        } else {
            chip.hover(c.hover)
        };
        chips = chips.child(chip.on_press(move |s: &mut App| s.home.filter = f));
    }

    let body = if let Some(note) = &listing.docker_block {
        docker_block(s, note, k)
    } else if listing.entries.is_empty() {
        empty(s, k)
    } else {
        rows(s, &listing, k, layer)
    };
    let vault = row().w_full().pt(8.0).child(
        Button::new("Connect with Vault…")
            .variant(ButtonVariant::Ghost)
            .control_size(ControlSize::Regular)
            .icon(&icons::KEY)
            .on_press(|s: &mut App| super::vault::open(s))
            .build(k),
    );
    col()
        .key("home-list")
        .w(if narrow { 280.0 } else { 320.0 })
        .h_full()
        .px(14.0)
        .pt(10.0)
        .pb(12.0)
        .gap(10.0)
        .child(header)
        .child(search)
        .child(chips)
        .child(col().w_full().grow(1.0).min_h(0.0).child(body))
        .child(vault)
}

fn section_label(section: Section) -> &'static str {
    section.label()
}

fn rows(s: &App, listing: &Listing, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let mut list = col().key("home-rows").w_full().gap(2.0).pb(8.0);
    for r in &listing.rows {
        match r {
            ListRow::Header { section, count } => {
                let mut h =
                    row().w_full().h(28.0).px(6.0).mt(6.0).center_y().child(
                        widgets::eyebrow(k, section_label(*section), Some(*count)).grow(1.0),
                    );
                if *section == Section::Docker {
                    let spinning = s.home.discovering;
                    h = h.child(if spinning {
                        rune_kit::Spinner::new().size(12.0).build(k)
                    } else {
                        widgets::icon_button(
                            k,
                            &icons::REFRESH,
                            "Look for containers again",
                            |s: &mut App, _| super::discover(s),
                        )
                    });
                }
                list = list.child(h);
            }
            ListRow::Entry(i) => {
                if let Some(e) = listing.entries.get(*i) {
                    list = list.child(entry_row(s, e, k));
                    super::details::entry_menu(s, e, k, layer);
                }
            }
            ListRow::Note(note) => list = list.child(note_row(note, k)),
        }
    }
    let _ = c;
    col()
        .key("home-scroll")
        .w_full()
        .h_full()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(10.0)
        .child(list)
}

fn entry_row(s: &App, e: &dbcrust_gui_core::launcher::Entry, k: &Kit) -> El {
    let c = &k.c;
    let key = e.key.clone();
    let selected =
        s.home.selected.as_deref() == Some(e.key.as_str()) && s.home.pane == Pane::Details;
    let stopped = matches!(e.source, Source::Docker(_)) && e.trailing == "Stopped";
    let badge = match (&e.db_type, e.source) {
        (Some(db), _) => widgets::engine_badge(k, db, 32.0),
        (None, Source::Docker(_)) => widgets::source_badge(k, &icons::CONTAINER, 220.0, 32.0),
        (None, _) => widgets::source_badge(k, &icons::DATABASE, 250.0, 32.0),
    };
    let live = super::details::live_for(s, &e.key).is_some();
    let mut badge = el().child(badge.opacity(if stopped { 0.5 } else { 1.0 }));
    if live {
        badge = badge.child(
            el().absolute(25.0, 25.0)
                .size(9.0, 9.0)
                .radius(4.5)
                .fill(c.success.icon)
                .border(2.0, c.bg_base),
        );
    }
    let meta = s.home.meta(&e.key);
    let mut title = row().gap(6.0).center_y().min_w(0.0).child(
        text(e.title.clone())
            .font(k.ty.ui_medium)
            .color(if stopped { c.text_muted } else { c.text_base })
            .truncate()
            .shrink()
            .min_w(0.0),
    );
    if let Some(tag) = meta.env_tag() {
        title = title.child(widgets::env_tag(k, &tag));
    }
    if meta.read_only {
        title = title.child(icon(&icons::LOCK, 11.0).color(c.warning.icon));
    }
    let trailing: El = if s
        .home
        .attempt(&e.key)
        .is_some_and(attempts::Attempt::is_running)
    {
        rune_kit::Spinner::new().size(13.0).build(k)
    } else if live {
        text("Connected")
            .font(k.ty.text_xsmall_medium)
            .color(c.success.fg)
    } else {
        text(e.trailing.clone())
            .font(k.ty.text_xsmall)
            .color(c.text_faint)
    };
    let (k1, k2, k3) = (key.clone(), key.clone(), key.clone());
    let mut r = row()
        .key(format!("entry-{key}"))
        .role("option")
        .checked(selected)
        .w_full()
        .h(52.0)
        .px(8.0)
        .gap(10.0)
        .radius(9.0)
        .center_y()
        .cursor(Cursor::Pointer)
        .child(badge)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(title)
                .child(
                    text(e.subtitle.clone())
                        .font(k.ty.text_small)
                        .color(c.text_faint)
                        .truncate(),
                ),
        )
        .child(trailing)
        .on_press(move |s: &mut App| super::select(s, k1.clone()))
        .on_double_press(move |s: &mut App| super::connect_key(s, &k2, None))
        .on_secondary_press(move |s: &mut App, at: PointerPress, _tx: &mut Tx| {
            super::select(s, k3.clone());
            s.context_menu(format!("entry:{k3}"), at);
        });
    r = if selected {
        r.fill(c.layer_02)
    } else {
        r.hover(c.hover)
    };
    r
}

fn note_row(note: &DockerNote, k: &Kit) -> El {
    let c = &k.c;
    match note {
        DockerNote::Loading => {
            let skeleton = |w: f32| {
                row()
                    .w_full()
                    .h(52.0)
                    .px(8.0)
                    .gap(10.0)
                    .center_y()
                    .child(el().size(32.0, 32.0).radius(9.0).fill(c.layer_01))
                    .child(
                        col()
                            .gap(6.0)
                            .child(el().w(w).h(10.0).radius(5.0).fill(c.layer_01))
                            .child(el().w(w * 0.6).h(8.0).radius(4.0).fill(c.layer_01)),
                    )
            };
            col()
                .w_full()
                .child(skeleton(150.0))
                .child(skeleton(120.0))
                .child(skeleton(170.0))
        }
        DockerNote::Empty { context } => {
            let text_ = match context {
                Some(ctx) => format!("No containers in “{ctx}”"),
                None => "No database containers found".into(),
            };
            row()
                .w_full()
                .h(36.0)
                .px(8.0)
                .gap(8.0)
                .center_y()
                .child(
                    text(text_)
                        .font(k.ty.text_small)
                        .color(c.text_faint)
                        .grow(1.0),
                )
                .child(
                    Button::new("Refresh")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Mini)
                        .on_press(|s: &mut App| super::discover(s))
                        .build(k),
                )
        }
        DockerNote::Problem { kind, context } => {
            let title = match context {
                Some(ctx) => format!("{} · “{ctx}”", kind.title()),
                None => kind.title().to_string(),
            };
            row()
                .w_full()
                .h(36.0)
                .px(8.0)
                .gap(8.0)
                .center_y()
                .child(icon(&icons::ALERT, 13.0).color(c.warning.icon))
                .child(
                    text(title)
                        .font(k.ty.text_small)
                        .color(c.text_muted)
                        .grow(1.0)
                        .truncate(),
                )
                .child(
                    Button::new("Retry")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Mini)
                        .on_press(|s: &mut App| super::discover(s))
                        .build(k),
                )
        }
    }
}

fn docker_block(s: &App, note: &DockerNote, k: &Kit) -> El {
    match note {
        DockerNote::Loading => note_row(note, k),
        DockerNote::Empty { .. } => widgets::empty_state(
            k,
            &icons::CONTAINER,
            "No database containers",
            "PostgreSQL, MySQL, MongoDB, ClickHouse and Elasticsearch containers show up here, running or stopped.",
            Some(
                Button::new("Refresh")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .icon(&icons::REFRESH)
                    .on_press(|s: &mut App| super::discover(s))
                    .build(k),
            ),
        ),
        DockerNote::Problem { kind, context } => {
            let message = match &s.home.docker {
                DockerListState::Problem { message, .. } => message.clone(),
                _ => String::new(),
            };
            let glyph = match kind {
                dbcrust_gui_core::launcher::DockerProblemKind::PermissionDenied => &icons::LOCK,
                dbcrust_gui_core::launcher::DockerProblemKind::Unsupported => &icons::UNPLUG,
                _ => &icons::CONTAINER,
            };
            let body = format!("{} {}", kind.advice(context.as_deref()), message);
            widgets::empty_state(
                k,
                glyph,
                kind.title(),
                &body,
                Some(
                    Button::new("Retry")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .icon(&icons::REFRESH)
                        .on_press(|s: &mut App| super::discover(s))
                        .build(k),
                ),
            )
        }
    }
}

fn empty(s: &App, k: &Kit) -> El {
    let q = s.home.search.text.trim();
    let (title, body) = if !q.is_empty() {
        (
            format!("Nothing matches “{q}”"),
            "Try a name, a host, an engine or an image.".to_string(),
        )
    } else {
        match s.home.filter {
            Filter::Saved => (
                "No saved connections".into(),
                "Fill in the form and choose Save.".into(),
            ),
            Filter::Recent => (
                "No recent connections".into(),
                "Connections you open appear here, newest first.".into(),
            ),
            _ if s.home.sessions.is_empty() && s.home.recents.is_empty() => (
                "Saved connections appear here".into(),
                "Connect once and it shows up under Recent. Save it to keep it.".into(),
            ),
            _ => (
                "Nothing here yet".into(),
                "Create a connection to get started.".into(),
            ),
        }
    };
    let _ = Color::TRANSPARENT;
    widgets::empty_state(k, &icons::DATABASE, &title, &body, None)
}
