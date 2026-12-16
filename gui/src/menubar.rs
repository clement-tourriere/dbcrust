//! The macOS menu bar and Dock menu, built from the command catalogue.
//! Other platforms have no native menu bar (Rune reports them unsupported);
//! the command palette and the key bindings are the same everywhere.

use crate::app::App;
use crate::commands::{ChordKey, Command};
use rune::{MenuItem, Tx};

/// A native action for `cmd` (menu actions are plain functions).
fn action(cmd: Command) -> fn(&mut App, &mut Tx) {
    macro_rules! each {
        ($($v:ident),* $(,)?) => {
            match cmd {
                $(Command::$v => |s: &mut App, tx: &mut Tx| perform(s, Command::$v, tx),)*
            }
        };
    }
    each!(
        NewQuery,
        NewConnection,
        OpenSqlFile,
        SaveQuery,
        SaveQueryAs,
        SaveSession,
        Disconnect,
        CloseTab,
        ReopenClosedTab,
        RunStatement,
        RunAll,
        CancelQuery,
        ExplainStatement,
        ExplainAnalyze,
        FormatSql,
        ToggleReadOnly,
        ExportResults,
        ToggleSidebar,
        FocusExplorer,
        RefreshSchema,
        ToggleTheme,
        CommandPalette,
        ShowHome,
        NextTab,
        PreviousTab,
        SwitchTab,
        RenameTab,
        About,
        OpenSettings,
        ManageSavedQueries,
        Quit,
    )
}

/// The menu bar and the Dock menu work while the window is hidden: what a
/// command shows needs the window first. (Quitting and disconnecting show it
/// themselves, when they have something to ask.)
fn perform(s: &mut App, cmd: Command, tx: &mut Tx) {
    if !matches!(
        cmd,
        Command::Quit | Command::Disconnect | Command::CancelQuery
    ) {
        crate::lifecycle::reveal(s, None);
    }
    crate::commands::run(s, cmd, tx);
}

/// `cmd`'s first chord as a native key equivalent ("mod+shift+t": ⌘ on
/// macOS, Ctrl elsewhere), for the menu bar and the tray menu.
pub(crate) fn equivalent(cmd: Command) -> Option<rune::Shortcut> {
    let chord = cmd.chords().into_iter().next()?;
    let mut parts: Vec<String> = Vec::new();
    if chord.ctrl {
        parts.push("ctrl".into());
    }
    if chord.alt {
        parts.push("alt".into());
    }
    if chord.shift {
        parts.push("shift".into());
    }
    if chord.secondary {
        parts.push("mod".into());
    }
    parts.push(match chord.key {
        ChordKey::Char(c) => c.to_string(),
        ChordKey::Enter => "enter".into(),
        ChordKey::Tab => "tab".into(),
        ChordKey::F(n) => format!("f{n}"),
        ChordKey::PageUp => "pageup".into(),
        ChordKey::PageDown => "pagedown".into(),
    });
    parts.join("+").parse().ok()
}

fn title_case(label: &str) -> String {
    const SMALL: [&str; 6] = ["as", "a", "an", "the", "to", "of"];
    label
        .split(' ')
        .enumerate()
        .map(|(i, w)| {
            if i > 0 && SMALL.contains(&w) {
                return w.to_string();
            }
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().chain(c).collect(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn item(cmd: Command, menu: Option<&str>) -> MenuItem<App> {
    let mut i = MenuItem::new(title_case(cmd.label()), action(cmd))
        .id(format!("{cmd:?}"))
        .keys_first();
    if let Some(m) = menu {
        i = i.menu(m);
    }
    // Shortcuts the window handles (⌘↵ in the editor…) still show in the menu.
    if let Some(eq) = equivalent(cmd) {
        i = i.key_equivalent(eq);
    }
    i
}

enum Spec {
    Item(Command, Option<&'static str>),
    Sep(&'static str),
}

const MENU_SPEC: &[Spec] = {
    use Command::*;
    use Spec::*;
    &[
        Item(OpenSettings, None),
        Item(NewQuery, Some("File")),
        Item(NewConnection, Some("File")),
        Sep("File"),
        Item(OpenSqlFile, Some("File")),
        Item(SaveQueryAs, Some("File")),
        Item(SaveQuery, Some("File")),
        Sep("File"),
        Item(SaveSession, Some("File")),
        Item(Disconnect, Some("File")),
        Sep("File"),
        Item(CloseTab, Some("File")),
        Item(ReopenClosedTab, Some("File")),
        Item(ManageSavedQueries, Some("File")),
        Item(ToggleSidebar, Some("View")),
        Sep("View"),
        Item(FocusExplorer, Some("View")),
        Item(RefreshSchema, Some("View")),
        Sep("View"),
        Item(ToggleTheme, Some("View")),
        Item(CommandPalette, Some("View")),
        Item(RunStatement, Some("Query")),
        Item(RunAll, Some("Query")),
        Sep("Query"),
        Item(CancelQuery, Some("Query")),
        Sep("Query"),
        Item(ExplainStatement, Some("Query")),
        Item(ExplainAnalyze, Some("Query")),
        Sep("Query"),
        Item(FormatSql, Some("Query")),
        Item(ToggleReadOnly, Some("Query")),
        Sep("Query"),
        Item(ExportResults, Some("Query")),
        Item(ShowHome, Some("Window")),
        Sep("Window"),
        Item(NextTab, Some("Window")),
        Item(PreviousTab, Some("Window")),
        Item(SwitchTab, Some("Window")),
        Item(RenameTab, Some("Window")),
    ]
};

/// Every native menu item, in order.
pub fn items() -> Vec<MenuItem<App>> {
    use Command::*;
    // Replaces AppKit's own About item, instead of standing next to it.
    let about = MenuItem::about(title_case(About.label()), action(About))
        .id(format!("{About:?}"))
        .keys_first();
    let mut v = vec![about];
    for entry in MENU_SPEC {
        match *entry {
            Spec::Item(cmd, menu) => v.push(item(cmd, menu)),
            Spec::Sep(menu) => v.push(MenuItem::separator().menu(menu)),
        }
    }
    v.push(
        MenuItem::new("New Query", action(NewQuery))
            .id("dock-new-query")
            .dock(),
    );
    v.push(
        MenuItem::new("New Connection…", action(NewConnection))
            .id("dock-new-connection")
            .dock(),
    );
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use strum::IntoEnumIterator;

    #[test]
    fn every_shortcut_is_a_valid_key_equivalent_and_titles_read_well() {
        for cmd in Command::iter() {
            if !cmd.chords().is_empty() {
                assert!(equivalent(cmd).is_some(), "{cmd:?}");
            }
        }
        assert_eq!(
            title_case("Save connection as session…"),
            "Save Connection as Session…"
        );
    }

    #[test]
    fn every_menubar_command_is_reachable_off_macos() {
        let palette: HashSet<Command> = Command::all().collect();
        let mut menu_cmds: HashSet<Command> = HashSet::from([Command::About]);
        for entry in MENU_SPEC {
            if let Spec::Item(cmd, _) = *entry {
                assert!(
                    menu_cmds.insert(cmd),
                    "{cmd:?} appears twice in the menu bar"
                );
                assert!(
                    palette.contains(&cmd),
                    "menu bar item {cmd:?} is not in Command::all()"
                );
            }
        }
        // Every Command except Quit (handled by the OS App menu on macOS) is
        // in the menu bar, and every Command (including Quit) is in Command::all().
        for cmd in Command::all() {
            if cmd != Command::Quit {
                assert!(menu_cmds.contains(&cmd), "{cmd:?} missing from menu bar");
            }
        }
    }
}
