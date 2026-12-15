//! Settings › SSH tunnels: host patterns and the SSH server each one goes
//! through, a form to add or edit one, and a tester that says which tunnel
//! a host would use. Backtick commands are never run here.

use crate::app::App;
use crate::icons;
use crate::widgets;
use dbcrust_gui_core::dbcrust_app::config_editor;
use dbcrust_gui_core::dbcrust_core::password_sanitizer;
use rune::{El, TextEdit, TextStyle, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, TextInput};

#[derive(Default)]
pub struct Tunnels {
    /// The form: `Some(old pattern)` when editing one.
    pub editing: Option<Option<String>>,
    pub pattern: TextEdit,
    pub target: TextEdit,
    pub test_host: TextEdit,
}

fn patterns(s: &App) -> Vec<(String, String)> {
    s.store
        .try_read(config_editor::sorted_tunnel_patterns)
        .unwrap_or_default()
}

fn validation(s: &App) -> Result<(), String> {
    let t = &s.settings.tunnels;
    let pattern = t.pattern.text.trim();
    config_editor::validate_tunnel_pattern(pattern).map_err(|e| {
        e.split(": ")
            .last()
            .map(|r| format!("Not a valid regular expression: {r}"))
            .unwrap_or(e)
    })?;
    let old = t.editing.clone().flatten();
    if old.as_deref() != Some(pattern) && patterns(s).iter().any(|(p, _)| p == pattern) {
        return Err("A tunnel for this host pattern already exists. Edit it instead.".into());
    }
    let target = t.target.text.trim();
    s.store
        .try_read(|c| config_editor::validate_tunnel_target(c, target))
        .unwrap_or(Ok(()))
        .map_err(|_| "Use [user[:password]@]host[:port], e.g. deploy@bastion:22.".to_string())
}

fn save(s: &mut App) {
    if validation(s).is_err() {
        return;
    }
    let t = &s.settings.tunnels;
    let (pattern, target, old) = (
        t.pattern.text.trim().to_string(),
        t.target.text.trim().to_string(),
        t.editing.clone().flatten(),
    );
    s.store.update_settings(|c| {
        if let Some(old) = &old {
            c.ssh_tunnel_patterns.remove(old);
        }
        c.ssh_tunnel_patterns
            .insert(pattern.clone(), target.clone());
    });
    s.settings.tunnels.editing = None;
    s.settings.save_due = Some(std::time::Instant::now() + std::time::Duration::from_millis(400));
    s.notices.success("Saved the tunnel", None);
}

pub fn delete(s: &mut App, pattern: String) {
    s.store.update_settings(|c| {
        c.ssh_tunnel_patterns.remove(&pattern);
    });
    s.settings.save_due = Some(std::time::Instant::now() + std::time::Duration::from_millis(400));
}

fn edit_of(s: &mut App, which: u8) -> &mut TextEdit {
    let t = &mut s.settings.tunnels;
    match which {
        0 => &mut t.pattern,
        1 => &mut t.target,
        _ => &mut t.test_host,
    }
}

pub fn view(s: &App, k: &Kit, _layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let mono = TextStyle {
        size: 12.5,
        ..k.ty.mono
    };
    let list = patterns(s);
    let mut rows: Vec<El> = Vec::new();
    for (pattern, target) in &list {
        if s.settings.tunnels.editing.as_ref() == Some(&Some(pattern.clone())) {
            rows.push(form(s, k));
            continue;
        }
        let shown: El = if target.contains('`') {
            text("runs a command when connecting")
                .font(TextStyle {
                    italic: true,
                    ..k.ty.text_small
                })
                .color(c.text_muted)
        } else {
            text(password_sanitizer::sanitize_ssh_tunnel_string(target))
                .font(mono)
                .color(c.text_muted)
                .truncate()
        };
        let (p1, t1, p2) = (pattern.clone(), target.clone(), pattern.clone());
        rows.push(
            row()
                .w_full()
                .min_h(48.0)
                .px(16.0)
                .gap(10.0)
                .center_y()
                .hover_group()
                .child(
                    text(pattern.clone())
                        .font(mono)
                        .color(c.text_base)
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                )
                .child(text("→").font(k.ty.ui).color(c.text_faint))
                .child(row().grow(1.0).min_w(0.0).child(shown))
                .child(
                    row()
                        .group_opacity(0.4, 1.0)
                        .child(widgets::icon_button(
                            k,
                            &icons::PENCIL,
                            "Edit",
                            move |s: &mut App, _| {
                                let t = &mut s.settings.tunnels;
                                t.pattern.replace_text(p1.clone());
                                t.target.replace_text(t1.clone());
                                t.editing = Some(Some(p1.clone()));
                            },
                        ))
                        .child(widgets::icon_button(
                            k,
                            &icons::TRASH,
                            "Delete",
                            move |s: &mut App, _| {
                                s.dialog = Some(crate::dialogs::Dialog::Confirm(
                                    crate::dialogs::Confirm {
                                        title: format!("Delete the tunnel for “{p2}”?"),
                                        body: "Hosts matching this pattern will connect directly."
                                            .into(),
                                        confirm: "Delete tunnel".into(),
                                        danger: true,
                                        action: crate::dialogs::ConfirmAction::DeleteTunnel(
                                            p2.clone(),
                                        ),
                                    },
                                ));
                            },
                        )),
                ),
        );
    }
    if list.is_empty() && s.settings.tunnels.editing.is_none() {
        rows.push(
            row().px(16.0).py(14.0).child(
                text("No tunnels yet. Add one to reach databases through a bastion host.")
                    .font(k.ty.text_small)
                    .color(c.text_muted),
            ),
        );
    }
    if s.settings.tunnels.editing == Some(None) {
        rows.push(form(s, k));
    }
    let add = Button::new("Add tunnel")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .icon(&icons::PLUS)
        .disabled(s.settings.tunnels.editing.is_some())
        .on_press(|s: &mut App| {
            let t = &mut s.settings.tunnels;
            t.pattern.replace_text("");
            t.target.replace_text("");
            t.pattern.focused = true;
            t.editing = Some(None);
        })
        .build(k);

    // Tester
    let host = s.settings.tunnels.test_host.text.trim().to_string();
    let matches = if host.is_empty() {
        Vec::new()
    } else {
        s.store
            .try_read(|c| config_editor::matching_tunnel_patterns(c, &host))
            .unwrap_or_default()
    };
    let verdict = if host.is_empty() {
        "Type a database host to see which tunnel it would use.".to_string()
    } else if matches.is_empty() {
        format!("No pattern matches “{host}”: it connects directly.")
    } else if matches.len() == 1 {
        format!("“{host}” connects through:")
    } else {
        format!(
            "{} patterns match “{host}”. Only one is used and which one is not predictable: make the patterns not overlap.",
            matches.len()
        )
    };
    let mut tester = col()
        .w_full()
        .gap(10.0)
        .padding(16.0)
        .child(
            TextInput::new(&s.settings.tunnels.test_host)
                .width(None)
                .placeholder("db.internal.example.com")
                .label("Test a host")
                .on_edit(|s: &mut App| edit_of(s, 2))
                .build(k),
        )
        .child(
            text(verdict)
                .font(k.ty.text_small)
                .color(if matches.len() > 1 {
                    c.warning.fg
                } else {
                    c.text_muted
                })
                .wrap(),
        );
    for (p, t) in matches {
        tester = tester.child(
            text(format!(
                "{p} → {}",
                password_sanitizer::sanitize_ssh_tunnel_string(&t)
            ))
            .font(mono)
            .color(c.text_base),
        );
    }
    let card = |rows: Vec<El>| {
        let mut b = col()
            .w_full()
            .radius(10.0)
            .fill(c.layer_01)
            .border(1.0, c.border_weak)
            .clip_rounded(10.0);
        let n = rows.len();
        for (i, r) in rows.into_iter().enumerate() {
            b = b.child(r);
            if i + 1 < n {
                b = b.child(el().h(1.0).w_full().fill(c.border_weak));
            }
        }
        b
    };
    col()
        .w_full()
        .gap(18.0)
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .child(
                            text("Tunnels")
                                .font(k.ty.text_small_medium)
                                .color(c.text_muted)
                                .grow(1.0),
                        )
                        .child(add),
                )
                .child(card(rows)),
        )
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(
                    text("Test a host")
                        .font(k.ty.text_small_medium)
                        .color(c.text_muted),
                )
                .child(card(vec![tester])),
        )
}

fn form(s: &App, k: &Kit) -> El {
    let c = &k.c;
    let t = &s.settings.tunnels;
    let error = if t.pattern.text.trim().is_empty() && t.target.text.trim().is_empty() {
        None
    } else {
        validation(s).err()
    };
    let target = t.target.text.as_str();
    let hint = if target.contains('`') {
        (
            "The command in backticks runs each time a matching host connects. It is never run here.",
            c.text_muted,
        )
    } else if target.split('@').next().is_some_and(|u| u.contains(':')) && target.contains('@') {
        (
            "This password is saved in plain text in config.toml. Prefer an SSH key or ssh-agent.",
            c.warning.fg,
        )
    } else {
        (
            "[user@]host[:port] of the SSH server to go through. Backticks run a command at connect time.",
            c.text_faint,
        )
    };
    let editing = t.editing.clone().flatten().is_some();
    col()
        .w_full()
        .gap(12.0)
        .padding(16.0)
        .child(
            text(if editing { "Edit tunnel" } else { "New tunnel" })
                .font(k.ty.ui_medium)
                .color(c.text_base),
        )
        .child(
            col()
                .gap(6.0)
                .child(
                    text("Host pattern (regular expression)")
                        .font(k.ty.text_small_medium)
                        .color(c.text_muted),
                )
                .child(
                    TextInput::new(&t.pattern)
                        .width(None)
                        .placeholder("^db\\.internal\\..*$")
                        .on_edit(|s: &mut App| edit_of(s, 0))
                        .build(k),
                ),
        )
        .child(
            col()
                .gap(6.0)
                .child(
                    text("SSH target")
                        .font(k.ty.text_small_medium)
                        .color(c.text_muted),
                )
                .child(
                    TextInput::new(&t.target)
                        .width(None)
                        .placeholder("deploy@bastion.example.com:22")
                        .on_edit(|s: &mut App| edit_of(s, 1))
                        .on_submit(|s: &mut App, _tx: &mut Tx| save(s))
                        .build(k),
                )
                .child(text(hint.0).font(k.ty.text_small).color(hint.1).wrap()),
        )
        .child(match error {
            Some(e) => text(e).font(k.ty.text_small).color(c.danger.fg).wrap(),
            None => el(),
        })
        .child(
            row()
                .gap(8.0)
                .child(
                    Button::new(if editing { "Save tunnel" } else { "Add tunnel" })
                        .variant(ButtonVariant::Submit)
                        .control_size(ControlSize::Small)
                        .disabled(validation(s).is_err())
                        .on_press(|s: &mut App| save(s))
                        .build(k),
                )
                .child(
                    Button::new("Cancel")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut App| s.settings.tunnels.editing = None)
                        .build(k),
                ),
        )
}
