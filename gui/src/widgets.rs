//! Small presentation pieces every view shares: engine badges, connection
//! dots, environment tags, key hints, section labels and empty states.

use crate::icons;
use crate::theme::{self, ty};
use dbcrust_gui_core::DatabaseType;
use dbcrust_gui_core::launcher::EnvTag;
use rune::{Color, El, Icon, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit};

/// The engine's monogram in a rounded square (`size` points).
pub fn engine_badge(k: &Kit, db: &DatabaseType, size: f32) -> El {
    let (mark, hue) = theme::engine_mark(db);
    let t = hue.map_or_else(|| theme::neutral_tint(k), |h| theme::tint(h, k.dark));
    let font_size = (size * 0.42).clamp(8.0, 15.0) * if mark.len() > 2 { 0.85 } else { 1.0 };
    let style = rune::TextStyle {
        size: font_size,
        line_height: font_size,
        ..ty::BADGE
    };
    row()
        .size(size, size)
        .radius((size * 0.28).round())
        .fill(t.fill)
        .center()
        .child(text(mark).font(style).color(t.ink))
        .a11y_hidden()
}

/// The source badge of a Docker container or a Vault target.
pub fn source_badge(k: &Kit, glyph: &'static Icon, hue: f32, size: f32) -> El {
    let t = theme::tint(hue, k.dark);
    row()
        .size(size, size)
        .radius((size * 0.28).round())
        .fill(t.fill)
        .center()
        .child(icon(glyph, size * 0.55).color(t.ink))
        .a11y_hidden()
}

/// A live connection's accent dot.
pub fn accent_dot(k: &Kit, slot: usize, size: f32) -> El {
    el().size(size, size)
        .radius(size / 2.0)
        .fill(theme::accent(slot, k.dark))
        .a11y_hidden()
}

/// An environment tag: a pill with a dot and the label.
pub fn env_tag(k: &Kit, tag: &EnvTag) -> El {
    let t = theme::env_tint(tag.color, k);
    row()
        .h(18.0)
        .px(6.0)
        .gap(4.0)
        .radius(9.0)
        .fill(t.fill)
        .center_y()
        .child(el().size(6.0, 6.0).radius(3.0).fill(t.solid))
        .child(
            text(tag.label.clone())
                .font(k.ty.text_xsmall_medium)
                .color(t.ink),
        )
}

/// A small neutral chip (`read-only`, `PK`, a kind).
pub fn chip(k: &Kit, label: impl Into<String>, ink: Color, fill: Color) -> El {
    row()
        .h(18.0)
        .shrink()
        .min_w(0.0)
        .px(6.0)
        .radius(4.0)
        .fill(fill)
        .center_y()
        .child(
            text(label.into())
                .font(k.ty.text_xsmall_medium)
                .color(ink)
                .truncate()
                .shrink()
                .min_w(0.0),
        )
}

/// A lock and "Read-only", in the warning colour.
pub fn read_only_chip(k: &Kit) -> El {
    let c = &k.c;
    row()
        .h(18.0)
        .px(6.0)
        .gap(4.0)
        .radius(4.0)
        .fill(c.warning.bg)
        .center_y()
        .child(icon(&icons::LOCK, 11.0).color(c.warning.icon))
        .child(
            text("Read-only")
                .font(k.ty.text_xsmall_medium)
                .color(c.warning.fg),
        )
        .help("Statements that change data are blocked")
}

/// A bookmark and `Editing “name”`: the tab is bound to a saved query and
/// ⌘S updates it.
pub fn editing_chip(k: &Kit, name: &str) -> El {
    let c = &k.c;
    let save = crate::commands::Command::SaveQuery
        .shortcut()
        .map(|keys| format!(" ({keys})"))
        .unwrap_or_default();
    // It gives way before anything else on the bar: the name is cut with `…`
    // (the whole of it is in the help).
    row()
        .key("editing-chip")
        .h(18.0)
        .px(6.0)
        .gap(4.0)
        .radius(4.0)
        .fill(c.layer_02)
        .center_y()
        .shrink()
        .min_w(0.0)
        .max_w(240.0)
        .child(icon(&icons::BOOKMARK, 11.0).color(c.icon_muted))
        .child(
            text(format!("Editing “{name}”"))
                .font(k.ty.text_xsmall_medium)
                .color(c.text_muted)
                .truncate()
                .shrink()
                .min_w(0.0),
        )
        .help(format!(
            "Save{save} updates the saved query “{name}”. Parameters ($1, $*, $@) are filled in only when it is called by name."
        ))
}

/// A key hint: `["⌘", "↵"]` as key caps.
pub fn keys(k: &Kit, keys: &[&str]) -> El {
    rune_kit::Keybind::new(keys).build(k)
}

/// A key hint followed by what it does ("↵ Connect").
pub fn hint(k: &Kit, key_caps: &[&str], label: &str) -> El {
    row().gap(6.0).center_y().child(keys(k, key_caps)).child(
        text(label.to_string())
            .font(k.ty.text_small)
            .color(k.c.text_faint),
    )
}

/// An uppercase section label with an optional count.
pub fn eyebrow(k: &Kit, label: &str, count: Option<usize>) -> El {
    let mut r = row().gap(6.0).center_y().child(
        text(label.to_uppercase())
            .font(ty::EYEBROW)
            .color(k.c.text_faint),
    );
    if let Some(n) = count {
        r = r.child(text(n.to_string()).font(ty::EYEBROW).color(k.c.text_faint));
    }
    r
}

/// A centred empty state: an icon, a title, a sentence and an optional action.
pub fn empty_state(
    k: &Kit,
    glyph: &'static Icon,
    title: &str,
    body: &str,
    action: Option<El>,
) -> El {
    let c = &k.c;
    let mut column = col()
        .items_center()
        .gap(6.0)
        .max_w(360.0)
        .child(
            row()
                .size(40.0, 40.0)
                .radius(10.0)
                .fill(c.layer_01)
                .border(1.0, c.border_weak)
                .center()
                .mb(6.0)
                .child(icon(glyph, 18.0).color(c.icon_muted)),
        )
        .child(
            text(title.to_string())
                .font(k.ty.body_medium)
                .color(c.text_base)
                .align(rune::Align::Center),
        )
        .child(
            text(body.to_string())
                .font(k.ty.ui)
                .color(c.text_muted)
                .wrap()
                .align(rune::Align::Center),
        );
    if let Some(a) = action {
        column = column.child(el().mt(10.0).child(a));
    }
    col().w_full().h_full().center().padding(24.0).child(column)
}

/// A small ghost icon button with a tooltip.
pub fn icon_button<S: 'static>(
    k: &Kit,
    glyph: &'static Icon,
    help: &str,
    f: impl Fn(&mut S, &mut rune::Tx) + 'static,
) -> El {
    IconButton::new(glyph)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label(help)
        .help(help)
        .on_press(f)
        .build(k)
}

/// A labelled button of a given look.
pub fn button<S: 'static>(
    _k: &Kit,
    label: &str,
    variant: ButtonVariant,
    f: impl Fn(&mut S, &mut rune::Tx) + 'static,
) -> Button {
    Button::new(label)
        .variant(variant)
        .control_size(ControlSize::Regular)
        .on_press(f)
}

/// A thin horizontal rule.
pub fn rule(k: &Kit) -> El {
    el().h(1.0).w_full().fill(k.c.border_weak).a11y_hidden()
}

/// A thin vertical rule `h` points tall.
pub fn vrule(k: &Kit, h: f32) -> El {
    el().w(1.0).h(h).fill(k.c.border_weak).a11y_hidden()
}

/// A labelled value pair for property cards.
pub fn property(k: &Kit, label: &str, value: El) -> El {
    row()
        .w_full()
        .min_h(32.0)
        .py(6.0)
        .gap(16.0)
        .items_start()
        .child(
            text(label.to_string())
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .w(132.0)
                .mt(1.0),
        )
        .child(col().grow(1.0).shrink().min_w(0.0).child(value))
}

/// The modifier glyph of "secondary" (⌘ on macOS, Ctrl elsewhere).
pub fn mod_key() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl"
    }
}

/// The Shift modifier glyph (`⇧` on macOS, `Shift` elsewhere).
pub fn shift_key() -> &'static str {
    if cfg!(target_os = "macos") {
        "⇧"
    } else {
        "Shift"
    }
}

/// Format a primary-modifier shortcut label (`"⌘C"` on macOS, `"Ctrl+C"` elsewhere).
pub fn mod_chord(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⌘{key}")
    } else {
        format!("Ctrl+{key}")
    }
}

/// Format a Shift shortcut label (`"⇧↵"` on macOS, `"Shift+↵"` elsewhere).
pub fn shift_chord(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⇧{key}")
    } else {
        format!("Shift+{key}")
    }
}
