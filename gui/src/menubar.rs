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

/// Every native menu item, in order.
pub fn items() -> Vec<MenuItem<App>> {
    use Command::*;
    let sep = |menu: &str| MenuItem::separator().menu(menu);
    // Replaces AppKit's own About item, instead of standing next to it.
    let about = MenuItem::about(title_case(About.label()), action(About))
        .id(format!("{About:?}"))
        .keys_first();
    let mut v = vec![about, item(OpenSettings, None)];
    v.extend([
        item(NewQuery, Some("File")),
        item(NewConnection, Some("File")),
        sep("File"),
        item(OpenSqlFile, Some("File")),
        item(SaveQueryAs, Some("File")),
        item(SaveQuery, Some("File")),
        sep("File"),
        item(SaveSession, Some("File")),
        item(Disconnect, Some("File")),
        sep("File"),
        item(CloseTab, Some("File")),
        item(ReopenClosedTab, Some("File")),
        item(ManageSavedQueries, Some("File")),
        item(ToggleSidebar, Some("View")),
        sep("View"),
        item(FocusExplorer, Some("View")),
        item(RefreshSchema, Some("View")),
        sep("View"),
        item(ToggleTheme, Some("View")),
        item(CommandPalette, Some("View")),
        item(RunStatement, Some("Query")),
        item(RunAll, Some("Query")),
        sep("Query"),
        item(CancelQuery, Some("Query")),
        sep("Query"),
        item(ExplainStatement, Some("Query")),
        item(ExplainAnalyze, Some("Query")),
        sep("Query"),
        item(FormatSql, Some("Query")),
        item(ToggleReadOnly, Some("Query")),
        sep("Query"),
        item(ExportResults, Some("Query")),
        item(ShowHome, Some("Window")),
        sep("Window"),
        item(NextTab, Some("Window")),
        item(PreviousTab, Some("Window")),
        item(SwitchTab, Some("Window")),
        item(RenameTab, Some("Window")),
    ]);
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
}
