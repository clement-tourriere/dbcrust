//! The window: a sidebar (navigation and the explorer) beside a framed
//! panel whose toolbar holds the tabs, the tab in front under it, and the
//! overlay layer (menus, dialogs, the palette, notices) above everything.

use crate::app::App;
use crate::commands::Command;
use crate::icons;
use crate::tabs::{Tab, TabKind};
use crate::theme;
use crate::widgets;
use dbcrust_gui_core::TabId;
use rune::{
    Anim, Color, Cursor, Cx, El, Key, KeyEvent, PointerPress, Spring, Tx, col, el, icon, row, text,
    text_input,
};
use rune_kit::shell::{PaneMotion, SidebarRow, SidebarToggle, SplitView, Toolbar};
use rune_kit::{ControlSize, Kit};

pub fn view(s: &App, cx: &mut Cx<App>) -> El {
    s.system_dark.set(cx.system_dark());
    let dark = s.dark(cx.system_dark());
    let k = theme::kit(dark);
    cx.caption_color(k.c.text_base);
    let insets = cx.chrome_insets();
    let mut layer: Vec<El> = Vec::new();

    let reduced = cx.is_reduced_motion();
    // Content and chrome change at once (`motion`): only the pane as a whole
    // moves when the sidebar opens or closes.
    let main = crate::motion::instant(main_panel(s, k, cx, &mut layer));
    let tabs = crate::motion::instant(tab_strip(s, k, cx, &mut layer));
    let actions = crate::motion::instant(toolbar_actions(s, k, insets.trailing));
    let side = crate::motion::instant(sidebar(s, k, cx, &mut layer));
    let split = SplitView::new(main)
        .sidebar(&s.sidebar, |s: &mut App| &mut s.sidebar, side)
        .toolbar(Toolbar::new().leading(tabs).trailing(actions))
        .titlebar_inset(insets.leading.max(cx.titlebar_inset()))
        .frame_inset(8.0)
        .toolbar_in_panel()
        .sidebar_padding(10.0, 10.0)
        .sidebar_toggle(
            SidebarToggle::new()
                .size(ControlSize::Regular)
                .in_header()
                .shortcut(sidebar_shortcut()),
        )
        .pane_motion(
            PaneMotion::new()
                .spring(Spring::new(0.16, 0.0))
                .fade_tail(0.15)
                .reduced_motion_fade(0.0),
        )
        .reduced_motion(reduced)
        .build(k);
    let split = if reduced {
        crate::motion::instant(split)
    } else {
        split
    };

    crate::dialogs::view(s, k, cx, &mut layer);
    crate::palette::view(s, k, &mut layer);
    layer.push(crate::notices::view(s, k));
    let layer = crate::motion::layers(layer, reduced);
    rune_kit::root(
        split
            .fill(theme::surfaces(k).page)
            .hover_motion_within(Anim::INSTANT, Anim::INSTANT),
        layer,
    )
}

fn sidebar_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘B"
    } else {
        "Ctrl+B"
    }
}

fn nav_row(
    k: &Kit,
    key: &str,
    glyph: &'static rune::Icon,
    label: &str,
    cmd: Command,
    selected: bool,
) -> El {
    let mut r = SidebarRow::new(label)
        .icon(glyph)
        .height(30.0)
        .selected(selected)
        .on_select(move |s: &mut App, tx: &mut Tx| crate::commands::run(s, cmd, tx));
    if let Some(sc) = cmd.shortcut() {
        r = r.detail(sc);
    }
    r.build(k).key(key.to_string())
}

fn sidebar(s: &App, k: &Kit, cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let home_front = matches!(s.front().map(|t| &t.kind), Some(TabKind::Home));
    let settings_front = matches!(s.front().map(|t| &t.kind), Some(TabKind::Settings));
    let brand = row()
        .key("brand")
        .h(34.0)
        .px(8.0)
        .gap(8.0)
        .center_y()
        .window_drag()
        .child(
            row()
                .size(20.0, 20.0)
                .radius(6.0)
                .fill(rune_theme_opencode::brand(k.dark))
                .center()
                .child(icon(&icons::DATABASE, 12.0).color(Color::WHITE)),
        )
        .child(text("DBCrust").font(k.ty.ui_medium).color(c.text_base));
    let nav = col()
        .key("nav")
        .w_full()
        .gap(1.0)
        .child(nav_row(
            k,
            "nav-home",
            &icons::HOME,
            "Connections",
            Command::ShowHome,
            home_front,
        ))
        .child(nav_row(
            k,
            "nav-search",
            &icons::SEARCH,
            "Search",
            Command::CommandPalette,
            false,
        ))
        .child(nav_row(
            k,
            "nav-new",
            &icons::FILE_PLUS,
            "New query",
            Command::NewQuery,
            false,
        ));
    let heading = row()
        .key("explorer-heading")
        .w_full()
        .h(28.0)
        .px(8.0)
        .mt(10.0)
        .center_y()
        .hover_group()
        .child(
            widgets::eyebrow(
                k,
                "Open connections",
                (!s.conns.is_empty()).then_some(s.conns.len()),
            )
            .grow(1.0),
        )
        .child(
            row()
                .group_opacity(if s.conns.is_empty() { 0.0 } else { 0.5 }, 1.0)
                .child(widgets::icon_button(
                    k,
                    &icons::REFRESH,
                    "Refresh schema",
                    |s: &mut App, _| {
                        if let Some(id) = s.active_conn {
                            crate::conns::refresh_schema(s, id);
                        }
                    },
                ))
                .child(widgets::icon_button(
                    k,
                    &icons::CHEVRONS_UP_DOWN,
                    "Collapse all",
                    |s: &mut App, _| crate::explorer::collapse_all(s),
                )),
        )
        .child(widgets::icon_button(
            k,
            &icons::PLUS,
            "New connection",
            |s: &mut App, _| crate::home::open_new_form(s),
        ));
    let footer = col().w_full().gap(1.0).child(nav_row(
        k,
        "nav-settings",
        &icons::SETTINGS,
        "Settings",
        Command::OpenSettings,
        settings_front,
    ));
    col()
        .key("sidebar")
        .w_full()
        .h_full()
        .gap(2.0)
        .child(brand)
        .child(nav)
        .child(heading)
        .child(crate::explorer::view(s, k, cx, layer))
        .child(footer)
}

fn toolbar_actions(s: &App, k: &Kit, trailing_inset: f32) -> El {
    let dark_now = k.dark;
    let theme_help = if dark_now {
        "Switch to the light theme"
    } else {
        "Switch to the dark theme"
    };
    let palette_help = format!(
        "Command palette ({})",
        Command::CommandPalette.shortcut().unwrap_or_default()
    );
    let _ = s;
    // Toolbar already has 12pt right padding plus the 8pt panel frame inset
    // (20pt total); pad further when OS caption buttons occupy the top-right.
    row()
        .key("toolbar-actions")
        .gap(2.0)
        .pr((trailing_inset - 12.0).max(0.0))
        .center_y()
        .child(widgets::icon_button(
            k,
            if dark_now { &icons::SUN } else { &icons::MOON },
            theme_help,
            |s: &mut App, tx| crate::lifecycle::toggle_theme(s, tx),
        ))
        .child(
            widgets::icon_button(k, &icons::COMMAND, &palette_help, |s: &mut App, _| {
                crate::palette::open(s, crate::palette::Mode::All)
            })
            .key("toolbar-palette"),
        )
}

/// What a tab shows in the strip.
fn tab_face(s: &App, tab: &Tab, k: &Kit) -> (El, String, Option<String>) {
    let c = &k.c;
    match &tab.kind {
        TabKind::Home => (
            icon(&icons::PLUG, 14.0).color(c.icon_muted),
            "Connections".into(),
            None,
        ),
        TabKind::Settings => (
            icon(&icons::SETTINGS, 14.0).color(c.icon_muted),
            "Settings".into(),
            None,
        ),
        TabKind::Table(t) => {
            let conn = s.conn(t.conn).map(|l| l.summary.label.clone());
            (
                icon(&icons::TABLE, 14.0).color(c.icon_muted),
                t.table.name.clone(),
                conn,
            )
        }
        TabKind::Query(q) => {
            let lead = if q.is_running() && s.active_tab == tab.id {
                // The results show the one moving indicator of what is running.
                icon(&icons::PLAY, 12.0).color(c.text_accent)
            } else if q.is_running() {
                rune_kit::Spinner::new().size(12.0).build(k)
            } else {
                icon(&icons::TERMINAL, 14.0).color(c.icon_muted)
            };
            let conn = q
                .conn
                .and_then(|id| s.conn(id))
                .map(|l| l.summary.label.clone());
            (lead, q.title.clone(), conn)
        }
    }
}

fn tab_strip(s: &App, k: &Kit, _cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let mut strip = row().key("tabs").gap(2.0).center_y().h(34.0);
    for tab in &s.tabs {
        strip = strip.child(tab_el(s, tab, k, layer));
    }
    let strip = row()
        .key("tabs-scroll")
        .shrink()
        .min_w(0.0)
        .h(36.0)
        .scroll_x()
        .scroll_edge_fade(16.0)
        .child(strip);
    row()
        .key("tab-band")
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .center_y()
        .child(strip)
        .child(all_tabs(s, k, layer))
        .child(widgets::icon_button(
            k,
            &icons::PLUS,
            &format!(
                "New query ({})",
                Command::NewQuery.shortcut().unwrap_or_default()
            ),
            |s: &mut App, tx| crate::tabs::new_query(s, tx),
        ))
        .child(el().grow(1.0).h(36.0).window_drag())
}

/// Every tab in a dropdown, for a strip that no longer fits.
fn all_tabs(s: &App, k: &Kit, layer: &mut Vec<El>) -> El {
    use crate::menus::{self, Entry};
    if s.tabs.len() < 4 {
        return el();
    }
    let trigger = widgets::icon_button(k, &icons::CHEVRON_DOWN, "All tabs", |s: &mut App, _| {
        s.toggle_menu("all-tabs")
    })
    .key("all-tabs-button");
    let entries: Vec<(TabId, String, bool)> = s
        .tabs
        .iter()
        .map(|t| {
            let conn = t
                .conn()
                .and_then(|c| s.conn(c))
                .map(|l| l.summary.label.clone());
            let modified = matches!(&t.kind, TabKind::Query(q) if q.is_modified());
            let label = match conn {
                Some(c) => format!("{} · {c}{}", t.title(), if modified { " ●" } else { "" }),
                None => t.title(),
            };
            (t.id, label, t.id == s.active_tab)
        })
        .collect();
    menus::dropdown(
        s,
        k,
        "all-tabs",
        trigger,
        move || {
            entries
                .into_iter()
                .map(|(id, label, active)| {
                    Entry::from(
                        menus::item(label, move |s, _| crate::tabs::activate(s, id))
                            .checked(active),
                    )
                })
                .collect()
        },
        280.0,
        layer,
    )
}

fn tab_el(s: &App, tab: &Tab, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let id = tab.id;
    let active = s.active_tab == id;
    let (lead, title, conn) = tab_face(s, tab, k);
    let accent = tab
        .conn()
        .and_then(|cid| s.conn(cid))
        .map(|l| theme::accent(l.accent, k.dark));
    let modified = matches!(&tab.kind, TabKind::Query(q) if q.is_modified());
    let renaming = match &tab.kind {
        TabKind::Query(q) => q.renaming.as_ref(),
        _ => None,
    };
    let label: El = match renaming {
        Some(edit) => text_input(edit, k.ty.ui_medium)
            .key("rename")
            .single_line()
            .w(160.0)
            .color(c.text_base)
            .caret(c.text_base, k.selection())
            .on_edit(move |s: &mut App| rename_edit(s, id))
            .on_submit(move |s: &mut App, _tx: &mut Tx| crate::tabs::commit_rename(s, id))
            .on_input_key(move |s: &mut App, ev: &KeyEvent, _tx: &mut Tx| {
                if matches!(ev.key, Key::Escape) {
                    crate::tabs::cancel_rename(s, id);
                    return true;
                }
                false
            }),
        None => text(title.clone())
            .font(if active { k.ty.ui_medium } else { k.ty.ui })
            .color(if active { c.text_base } else { c.text_muted })
            .truncate()
            .max_w(if conn.is_some() { 180.0 } else { 220.0 }),
    };
    let mut inner = row()
        .gap(7.0)
        .center_y()
        .min_w(0.0)
        .child(lead)
        .child(label);
    if let Some(conn_label) = &conn {
        let mut seg = row().gap(5.0).center_y();
        if let Some(a) = accent {
            seg = seg.child(el().size(6.0, 6.0).radius(3.0).fill(a));
        }
        seg = seg.child(
            text(conn_label.clone())
                .font(k.ty.text_small)
                .color(c.text_faint)
                .truncate()
                .max_w(120.0),
        );
        inner = inner.child(seg);
    } else if matches!(tab.kind, TabKind::Query(_)) {
        inner = inner.child(
            text("No connection")
                .font(rune::TextStyle {
                    italic: true,
                    ..k.ty.text_small
                })
                .color(c.text_faint),
        );
    }
    let closable = tab.closable();
    let close = if closable {
        let close_btn = row()
            .key("close")
            .role("button")
            .label("Close tab")
            .size(18.0, 18.0)
            .radius(4.0)
            .center()
            .hover(c.hover)
            .cursor(Cursor::Pointer)
            .child(icon(&icons::X, 12.0).color(c.icon_muted))
            .on_press(move |s: &mut App, tx: &mut Tx| crate::tabs::close(s, id, tx));
        if modified {
            // A dot that turns into the close button under the pointer.
            el().size(18.0, 18.0)
                .child(
                    el().absolute(6.0, 6.0)
                        .size(6.0, 6.0)
                        .radius(3.0)
                        .fill(c.text_muted)
                        .group_opacity(1.0, 0.0),
                )
                .child(close_btn.absolute(0.0, 0.0).group_opacity(0.0, 1.0))
        } else if active {
            close_btn
        } else {
            close_btn.group_opacity(0.0, 1.0)
        }
    } else {
        el()
    };
    let help = match (&tab.kind, &conn) {
        (TabKind::Query(q), Some(cl)) => format!(
            "{} · {cl}{}",
            q.title,
            if q.is_modified() { " · modified" } else { "" }
        ),
        (TabKind::Query(q), None) => format!("{} · no connection", q.title),
        (_, Some(cl)) => format!("{title} · {cl}"),
        _ => title.clone(),
    };
    let mut e = row()
        .key(format!("tab-{}", id.as_u64()))
        .role("tab")
        .label(title.clone())
        .checked(active)
        .h(30.0)
        .pl(10.0)
        .pr(if closable { 6.0 } else { 10.0 })
        .gap(6.0)
        .radius(8.0)
        .center_y()
        .hover_group()
        .cursor(Cursor::Pointer)
        .help(help)
        .child(inner)
        .child(close)
        .pointer_buttons([rune::PointerButton::Primary, rune::PointerButton::Middle])
        .on_press(move |s: &mut App, tx: &mut Tx| {
            if tx.button() == rune::PointerButton::Middle {
                if closable {
                    crate::tabs::close(s, id, tx);
                }
            } else {
                crate::tabs::activate(s, id);
            }
        })
        .on_double_press(move |s: &mut App| crate::tabs::start_rename(s, id))
        .on_secondary_press(move |s: &mut App, at: PointerPress, _tx: &mut Tx| {
            crate::tabs::activate(s, id);
            s.context_menu(format!("tab:{}", id.as_u64()), at);
        });
    if active {
        e = e.fill(c.layer_02).border(1.0, c.border_weak);
        if let Some(a) = accent {
            e = e.child(
                el().key("edge")
                    .pin(Some(10.0), None, Some(10.0), Some(-1.0))
                    .h(2.0)
                    .radius(1.0)
                    .fill(a),
            );
        }
    } else {
        e = e.hover(c.hover);
    }
    tab_menu(s, tab, k, layer);
    e
}

fn rename_edit(s: &mut App, tab: TabId) -> &mut rune::TextEdit {
    if let Some(i) = s.tabs.iter().position(|t| t.id == tab) {
        if let TabKind::Query(q) = &mut s.tabs[i].kind {
            if let Some(edit) = q.renaming.as_mut() {
                return edit;
            }
        }
    }
    &mut s.scratch_edit
}

fn tab_menu(s: &App, tab: &Tab, k: &Kit, layer: &mut Vec<El>) {
    use crate::menus::{self, Entry};
    let id = tab.id;
    let menu_id = format!("tab:{}", id.as_u64());
    if !s.menu_open(&menu_id) || !tab.closable() {
        return;
    }
    let is_query = matches!(tab.kind, TabKind::Query(_));
    let pos = s.tabs.iter().position(|t| t.id == id).unwrap_or(0);
    let others = s.tabs.iter().any(|t| t.id != id && t.closable());
    let right = s.tabs[pos + 1..].iter().any(Tab::closable);
    menus::context(
        s,
        k,
        &menu_id,
        None,
        move || {
            vec![
                menus::icon_item(&icons::PENCIL, "Rename tab", move |s, _| {
                    crate::tabs::start_rename(s, id)
                })
                .disabled(!is_query)
                .into(),
                Entry::Separator,
                menus::icon_item(&icons::X, "Close tab", move |s, tx| {
                    crate::tabs::close(s, id, tx)
                })
                .into(),
                menus::item("Close other tabs", move |s, tx| {
                    crate::tabs::close_others(s, id, tx)
                })
                .disabled(!others)
                .into(),
                menus::item("Close tabs to the right", move |s, tx| {
                    crate::tabs::close_to_the_right(s, id, tx)
                })
                .disabled(!right)
                .into(),
            ]
        },
        layer,
    );
}

/// The framed panel: the tab in front and a status line.
fn main_panel(s: &App, k: &Kit, cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let content = match s.front().map(|t| (t.id, &t.kind)) {
        Some((_, TabKind::Home)) => crate::home::view(s, k, cx, layer),
        Some((id, TabKind::Query(_))) => {
            crate::query::results::cell_menu(s, crate::query::grid::Host::Query(id), k, layer);
            crate::query::view(s, id, k, cx, layer)
        }
        Some((id, TabKind::Table(_))) => {
            crate::query::results::cell_menu(s, crate::query::grid::Host::Table(id), k, layer);
            crate::inspector::view(s, id, k, cx, layer)
        }
        Some((_, TabKind::Settings)) => crate::settings::view(s, k, cx, layer),
        None => el(),
    };
    col()
        .key("main")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(
            col()
                .key("content")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(content),
        )
        .child(status_line(s, k))
}

fn status_line(s: &App, k: &Kit) -> El {
    let c = &k.c;
    let front_conn = s.front().and_then(Tab::conn).or(s.active_conn);
    let left = match front_conn.and_then(|id| s.conn(id)) {
        Some(l) => {
            let mut r = row()
                .gap(6.0)
                .center_y()
                .child(widgets::accent_dot(k, l.accent, 6.0))
                .child(
                    text(l.summary.label.clone())
                        .font(k.ty.text_small_medium)
                        .color(c.text_muted),
                )
                .child(
                    text(format!(
                        "· {} · {}",
                        l.summary.type_name(),
                        l.summary.target()
                    ))
                    .font(k.ty.text_small)
                    .color(c.text_faint)
                    .truncate(),
                );
            if l.summary.read_only {
                r = r.child(icon(&icons::LOCK, 11.0).color(c.warning.icon));
            }
            r
        }
        None => row()
            .gap(6.0)
            .center_y()
            .child(icon(&icons::UNPLUG, 12.0).color(c.icon_faint))
            .child(
                text("Not connected")
                    .font(k.ty.text_small)
                    .color(c.text_faint),
            ),
    };
    let mut right = row().gap(12.0).center_y();
    if let Some((_, q)) = s.front_query() {
        let (line, col_) = q.caret_position();
        right = right.child(
            text(format!("Ln {line}, Col {col_}"))
                .font(rune::TextStyle {
                    size: 11.5,
                    ..k.ty.mono
                })
                .color(c.text_faint),
        );
    }
    let n = s.conns.len();
    right = right.child(
        text(match n {
            0 => "No connections".to_string(),
            1 => "1 connection".into(),
            n => format!("{n} connections"),
        })
        .font(k.ty.text_small)
        .color(c.text_faint),
    );
    row()
        .key("status")
        .w_full()
        .h(26.0)
        .px(12.0)
        .gap(12.0)
        .center_y()
        .child(
            el().key("status-rule")
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .h(1.0)
                .fill(c.border_weak),
        )
        .child(row().grow(1.0).min_w(0.0).child(left))
        .child(right)
}

#[cfg(test)]
mod tests {
    use crate::test_util::{rect_of, scene_runtime};

    #[test]
    fn toolbar_actions_clear_trailing_window_controls() {
        let width = 1280.0;
        let trailing = 138.0; // Windows 11 three 46pt caption buttons
        let mut rt = scene_runtime("home", (width, 800.0), 1.0, true);
        let [x0, _, w0, _] = rect_of(&rt, "toolbar-palette");
        assert!(
            x0 + w0 > width - trailing,
            "without trailing chrome insets, palette button should sit near the right edge"
        );

        let mut insets = rune::ChromeInsets::default();
        insets.trailing = trailing;
        insets.height = 56.0;
        rt.set_chrome_insets(insets);
        // Let SplitView's toolbar spring settle after the inset change.
        for _ in 0..45 {
            rt.frame(1.0 / 30.0);
        }
        let [x, _, w, _] = rect_of(&rt, "toolbar-palette");
        let buttons_right = x + w;
        assert!(
            buttons_right <= width - trailing,
            "toolbar palette button right edge {buttons_right} overlaps caption region starting at {}",
            width - trailing
        );
    }
}
