//! Dropdowns and context menus over rune-kit's `Menu`. One menu is open at a
//! time (`App::menu`, by id); every item closes it before acting.

use crate::app::App;
use crate::commands::Command;
use rune::{El, Icon, Tx, el};
use rune_kit::{Kit, Menu, MenuItem};

/// An item that closes the menu, then runs `f`.
pub fn item(label: impl Into<String>, f: impl Fn(&mut App, &mut Tx) + 'static) -> MenuItem {
    MenuItem::new(label).on_select_tx(move |s: &mut App, tx: &mut Tx| {
        s.menu = None;
        f(s, tx);
    })
}

pub fn icon_item(
    glyph: &'static Icon,
    label: impl Into<String>,
    f: impl Fn(&mut App, &mut Tx) + 'static,
) -> MenuItem {
    item(label, f).icon(glyph)
}

/// A command of the catalogue, with its icon and shortcut.
pub fn command(cmd: Command, enabled: bool) -> MenuItem {
    let mut i = item(cmd.label(), move |s, tx| crate::commands::run(s, cmd, tx))
        .icon(cmd.icon())
        .disabled(!enabled);
    if let Some(sc) = cmd.shortcut() {
        i = i.shortcut(sc);
    }
    i
}

pub enum Entry {
    Item(Box<MenuItem>),
    Separator,
    Label(String),
}

impl From<MenuItem> for Entry {
    fn from(i: MenuItem) -> Self {
        Entry::Item(Box::new(i))
    }
}

fn fill(mut menu: Menu, entries: Vec<Entry>) -> Menu {
    for e in entries {
        menu = match e {
            Entry::Item(i) => menu.item(*i),
            Entry::Separator => menu.separator(),
            Entry::Label(l) => menu.group_label(l),
        };
    }
    menu
}

/// A dropdown under `trigger`, open while `App::menu` is `id`.
pub fn dropdown(
    s: &App,
    k: &Kit,
    id: &str,
    trigger: El,
    entries: impl FnOnce() -> Vec<Entry>,
    min_width: f32,
    layer: &mut Vec<El>,
) -> El {
    let open = s.menu_open(id);
    let mut menu = Menu::new(id)
        .trigger(trigger)
        .open(open)
        .min_width(min_width)
        .on_close(|s: &mut App| s.menu = None);
    if open {
        menu = fill(menu, entries());
    }
    menu.build(k, layer)
}

/// A context menu at the pointer, open while `App::menu` is `id`. A menu
/// opened by a button rather than a right-click opens at `fallback` (window
/// points), when given.
pub fn context(
    s: &App,
    k: &Kit,
    id: &str,
    fallback: Option<(f32, f32)>,
    entries: impl FnOnce() -> Vec<Entry>,
    layer: &mut Vec<El>,
) {
    let Some(m) = s.menu.as_ref().filter(|m| m.id == id) else {
        return;
    };
    let Some((x, y)) = m.at.map(|p| (p.x, p.y)).or(fallback) else {
        return;
    };
    let menu = Menu::new(format!("ctx-{id}"))
        .trigger(el())
        .open(true)
        .at(x, y)
        .min_width(200.0)
        .on_close(|s: &mut App| s.menu = None);
    let menu = fill(menu, entries());
    let _ = menu.build(k, layer);
}
