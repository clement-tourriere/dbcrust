//! Every command of the app, in one catalogue (strum `EnumIter`): key
//! bindings, the command palette and tooltips all come from here, so a new
//! command shows up everywhere at once.

use crate::app::App;
use crate::icons;
use crate::tabs::TabKind;
use rune::{Icon, Key, KeyEvent, Tx};
use strum::{EnumIter, IntoEnumIterator};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter)]
pub enum Command {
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Tabs,
    Connection,
    Query,
    Results,
    View,
    App,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::Tabs => "Tabs",
            Category::Connection => "Connection",
            Category::Query => "Query",
            Category::Results => "Results",
            Category::View => "View",
            Category::App => "App",
        }
    }
}

/// A key chord: `secondary` is ⌘ on macOS and Ctrl elsewhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    pub key: ChordKey,
    pub secondary: bool,
    pub shift: bool,
    pub alt: bool,
    /// The Control key itself (Ctrl-Tab), whatever the platform.
    pub ctrl: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChordKey {
    Char(char),
    Enter,
    Tab,
    F(u8),
    PageUp,
    PageDown,
}

const fn sec(c: char) -> Chord {
    Chord {
        key: ChordKey::Char(c),
        secondary: true,
        shift: false,
        alt: false,
        ctrl: false,
    }
}
const fn sec_shift(c: char) -> Chord {
    Chord {
        key: ChordKey::Char(c),
        secondary: true,
        shift: true,
        alt: false,
        ctrl: false,
    }
}
const fn sec_alt(c: char) -> Chord {
    Chord {
        key: ChordKey::Char(c),
        secondary: true,
        shift: false,
        alt: true,
        ctrl: false,
    }
}

impl Chord {
    pub fn matches(&self, ev: &KeyEvent) -> bool {
        let m = ev.mods;
        if m.shift != self.shift || m.alt != self.alt {
            return false;
        }
        let ctrl_ok = if self.ctrl {
            m.ctrl
        } else {
            !m.ctrl || (!cfg!(target_os = "macos") && self.secondary)
        };
        if !ctrl_ok {
            return false;
        }
        // Off macOS, Control is also the secondary modifier: Ctrl-Tab comes
        // with `cmd` set.
        let cmd = self.secondary || (self.ctrl && !cfg!(target_os = "macos"));
        match self.key {
            ChordKey::Char(c) => self.secondary && ev.is_command(c),
            ChordKey::Enter => matches!(ev.key, Key::Enter) && m.cmd == cmd,
            ChordKey::Tab => matches!(ev.key, Key::Tab) && m.cmd == cmd,
            ChordKey::F(n) => matches!(ev.key, Key::Function(f) if f == n) && m.cmd == cmd,
            ChordKey::PageUp => matches!(ev.key, Key::PageUp) && m.cmd == cmd,
            ChordKey::PageDown => matches!(ev.key, Key::PageDown) && m.cmd == cmd,
        }
    }

    /// The key caps, as shown in tooltips and the palette.
    pub fn caps(&self) -> Vec<String> {
        let mac = cfg!(target_os = "macos");
        let mut caps = Vec::new();
        if mac {
            if self.ctrl {
                caps.push("⌃".to_string());
            }
            if self.alt {
                caps.push("⌥".to_string());
            }
            if self.shift {
                caps.push("⇧".to_string());
            }
            if self.secondary {
                caps.push("⌘".to_string());
            }
        } else {
            if self.ctrl || self.secondary {
                caps.push("Ctrl".to_string());
            }
            if self.alt {
                caps.push("Alt".to_string());
            }
            if self.shift {
                caps.push("Shift".to_string());
            }
        }
        caps.push(match self.key {
            ChordKey::Char(',') => ",".into(),
            ChordKey::Char('.') => ".".into(),
            ChordKey::Char(c) => c.to_ascii_uppercase().to_string(),
            ChordKey::Enter => "↵".into(),
            ChordKey::Tab => if mac { "⇥" } else { "Tab" }.into(),
            ChordKey::F(n) => format!("F{n}"),
            ChordKey::PageUp => "PgUp".into(),
            ChordKey::PageDown => "PgDn".into(),
        });
        caps
    }

    /// One string ("⌘⇧T", "Ctrl+Shift+T").
    pub fn label(&self) -> String {
        let caps = self.caps();
        if cfg!(target_os = "macos") {
            caps.concat()
        } else {
            caps.join("+")
        }
    }
}

impl Command {
    pub fn label(self) -> &'static str {
        use Command::*;
        match self {
            NewQuery => "New query",
            NewConnection => "New connection…",
            OpenSqlFile => "Open SQL file…",
            SaveQuery => "Save",
            SaveQueryAs => "Save as…",
            SaveSession => "Save connection as session…",
            Disconnect => "Disconnect",
            CloseTab => "Close tab",
            ReopenClosedTab => "Reopen closed tab",
            RunStatement => "Run statement",
            RunAll => "Run all",
            CancelQuery => "Cancel query",
            ExplainStatement => "Explain statement",
            ExplainAnalyze => "Explain analyze",
            FormatSql => "Format SQL",
            ToggleReadOnly => "Toggle read-only mode",
            ExportResults => "Export results…",
            ToggleSidebar => "Toggle sidebar",
            FocusExplorer => "Filter tables",
            RefreshSchema => "Refresh schema",
            ToggleTheme => "Toggle theme",
            CommandPalette => "Show command palette",
            ShowHome => "Show connections",
            NextTab => "Next tab",
            PreviousTab => "Previous tab",
            SwitchTab => "Go to tab…",
            RenameTab => "Rename tab",
            About => "About DBCrust",
            OpenSettings => "Settings…",
            ManageSavedQueries => "Manage saved queries…",
            Quit => "Quit DBCrust",
        }
    }

    pub fn category(self) -> Category {
        use Command::*;
        match self {
            NewQuery | CloseTab | ReopenClosedTab | ShowHome | NextTab | PreviousTab
            | SwitchTab | RenameTab => Category::Tabs,
            NewConnection | SaveSession | Disconnect | ToggleReadOnly | RefreshSchema => {
                Category::Connection
            }
            OpenSqlFile | SaveQuery | SaveQueryAs | RunStatement | RunAll | CancelQuery
            | ExplainStatement | ExplainAnalyze | FormatSql => Category::Query,
            ExportResults => Category::Results,
            ToggleSidebar | FocusExplorer | ToggleTheme | CommandPalette => Category::View,
            About | OpenSettings | ManageSavedQueries | Quit => Category::App,
        }
    }

    pub fn icon(self) -> &'static Icon {
        use Command::*;
        match self {
            NewQuery => &icons::FILE_PLUS,
            NewConnection => &icons::PLUG,
            OpenSqlFile => &icons::FOLDER_OPEN,
            SaveQuery => &icons::BOOKMARK,
            SaveQueryAs => &icons::SAVE,
            SaveSession => &icons::SAVE,
            Disconnect => &icons::UNPLUG,
            CloseTab => &icons::X,
            ReopenClosedTab => &icons::UNDO,
            RunStatement => &icons::PLAY,
            RunAll => &icons::PLAY_ALL,
            CancelQuery => &icons::STOP,
            ExplainStatement => &icons::PLAN,
            ExplainAnalyze => &icons::GAUGE,
            FormatSql => &icons::WAND,
            ToggleReadOnly => &icons::LOCK,
            ExportResults => &icons::DOWNLOAD,
            ToggleSidebar => &icons::PANEL_LEFT,
            FocusExplorer => &icons::SEARCH,
            RefreshSchema => &icons::REFRESH,
            ToggleTheme => &icons::SUN,
            CommandPalette => &icons::COMMAND,
            ShowHome => &icons::HOME,
            NextTab => &icons::CHEVRON_RIGHT,
            PreviousTab => &icons::CHEVRON_LEFT,
            SwitchTab => &icons::ROWS,
            RenameTab => &icons::PENCIL,
            About => &icons::INFO,
            OpenSettings => &icons::SETTINGS,
            ManageSavedQueries => &icons::BOOKMARK,
            Quit => &icons::X,
        }
    }

    /// Extra words the palette matches.
    pub fn keywords(self) -> &'static str {
        use Command::*;
        match self {
            NewQuery => "tab editor sql console",
            NewConnection => "connect database home open",
            OpenSqlFile => "load import script",
            SaveQuery => "write file bookmark snippet favorite named query",
            SaveQueryAs => "save to file export write script sql file named query",
            SaveSession => "bookmark favorite connection",
            Disconnect => "close connection logout",
            CloseTab => "remove",
            ReopenClosedTab => "undo close restore recover draft",
            RunStatement => "execute current play",
            RunAll => "execute script everything",
            CancelQuery => "stop abort interrupt",
            ExplainStatement => "plan execution plan optimizer",
            ExplainAnalyze => "plan profile timing analyze",
            FormatSql => "beautify pretty indent",
            ToggleReadOnly => "guard safe lock write",
            ExportResults => "csv json markdown save download",
            ToggleSidebar => "explorer panel hide show",
            FocusExplorer => "sidebar tables schema tree explorer focus",
            RefreshSchema => "reload tables metadata",
            ToggleTheme => "dark light appearance mode",
            CommandPalette => "search commands quick open",
            ShowHome => "home connect welcome start connections",
            NextTab => "switch forward",
            PreviousTab => "switch back",
            SwitchTab => "switch find open tabs jump quick open",
            RenameTab => "title name label tab name",
            About => "version license help",
            OpenSettings => "preferences config options appearance",
            ManageSavedQueries => "named queries snippets bookmarks edit delete",
            Quit => "exit close app",
        }
    }

    /// Default key bindings, the first one shown in hints.
    pub fn chords(self) -> Vec<Chord> {
        use Command::*;
        let ctrl_tab = Chord {
            key: ChordKey::Tab,
            secondary: false,
            shift: false,
            alt: false,
            ctrl: true,
        };
        match self {
            NewQuery => vec![sec('t')],
            NewConnection => vec![sec('n')],
            OpenSqlFile => vec![sec('o')],
            SaveQuery => vec![sec('s')],
            SaveQueryAs => vec![sec_shift('s')],
            CloseTab => vec![sec('w')],
            ReopenClosedTab => vec![sec_shift('t')],
            RunStatement => vec![Chord {
                key: ChordKey::Enter,
                secondary: true,
                shift: false,
                alt: false,
                ctrl: false,
            }],
            RunAll => vec![Chord {
                key: ChordKey::Enter,
                secondary: true,
                shift: true,
                alt: false,
                ctrl: false,
            }],
            CancelQuery => vec![sec('.')],
            ExplainStatement => vec![sec('e')],
            ExplainAnalyze => vec![sec_shift('e')],
            FormatSql => vec![Chord {
                key: ChordKey::Char('f'),
                secondary: true,
                shift: true,
                alt: true,
                ctrl: false,
            }],
            ExportResults => vec![sec_alt('e')],
            ToggleSidebar => vec![sec('b')],
            FocusExplorer => vec![sec('0')],
            RefreshSchema => vec![sec('r')],
            ToggleTheme => vec![sec_alt('t')],
            CommandPalette => vec![sec('k'), sec_shift('p')],
            ShowHome => vec![sec_shift('h')],
            NextTab => vec![ctrl_tab, sec_shift(']')],
            PreviousTab => vec![
                Chord {
                    shift: true,
                    ..ctrl_tab
                },
                sec_shift('['),
            ],
            SwitchTab => vec![sec('p')],
            RenameTab => vec![Chord {
                key: ChordKey::F(2),
                secondary: false,
                shift: false,
                alt: false,
                ctrl: false,
            }],
            OpenSettings => vec![sec(',')],
            Quit => vec![sec('q')],
            SaveSession | Disconnect | ToggleReadOnly | About | ManageSavedQueries => vec![],
        }
    }

    pub fn shortcut(self) -> Option<String> {
        self.chords().first().map(Chord::label)
    }

    /// Commands that act on the active connection.
    pub fn needs_connection(self) -> bool {
        matches!(
            self,
            Command::Disconnect
                | Command::RefreshSchema
                | Command::ToggleReadOnly
                | Command::SaveSession
        )
    }

    pub fn all() -> impl Iterator<Item = Command> {
        Command::iter()
    }
}

/// The command a key chord stands for.
pub fn for_key(ev: &KeyEvent) -> Option<Command> {
    Command::iter().find(|c| c.chords().iter().any(|ch| ch.matches(ev)))
}

/// `⌘1`…`⌘9`: the tab at that position (9 is the last).
pub fn tab_number(ev: &KeyEvent) -> Option<usize> {
    if !ev.mods.cmd || ev.mods.shift || ev.mods.alt {
        return None;
    }
    match ev.key {
        Key::Command(c @ '1'..='9') => Some(c as usize - '0' as usize),
        _ => None,
    }
}

/// Do what `command` says.
pub fn run(s: &mut App, command: Command, tx: &mut Tx) {
    use Command::*;
    s.menu = None;
    // A question about quitting is modal for commands too: a key or the menu
    // bar must not act behind it.
    if s.question.is_some() && !matches!(command, CancelQuery | Quit) {
        return;
    }
    match command {
        NewQuery => crate::tabs::new_query(s, tx),
        NewConnection => crate::home::open_new_form(s),
        OpenSqlFile => crate::files::open_sql_file(s, tx),
        SaveQuery => crate::files::save(s, tx),
        SaveQueryAs => crate::files::save_as(s, tx),
        SaveSession => crate::dialogs::open_save_session(s),
        Disconnect => {
            if let Some(id) = s.active_conn {
                crate::lifecycle::request_disconnect(s, vec![id]);
            }
        }
        CloseTab => crate::tabs::close(s, s.active_tab, tx),
        ReopenClosedTab => crate::tabs::reopen_closed(s, tx),
        RunStatement => crate::query::run::run_current(s, s.active_tab, tx),
        RunAll => crate::query::run::run_all(s, s.active_tab, tx),
        CancelQuery => crate::query::run::cancel(s, s.active_tab),
        ExplainStatement => crate::query::run::explain(s, s.active_tab, false, tx),
        ExplainAnalyze => crate::query::run::explain(s, s.active_tab, true, tx),
        FormatSql => crate::query::format_sql(s, s.active_tab),
        ToggleReadOnly => {
            // The connection the front tab shows, not the one selected in
            // the sidebar; a tab without a connection has nothing to toggle
            let shown = match s.front() {
                Some(tab) if matches!(tab.kind, TabKind::Query(_) | TabKind::Table(_)) => {
                    tab.conn()
                }
                _ => s.active_conn,
            };
            let Some(live) = shown.and_then(|id| s.conn(id)) else {
                s.notices.info("This tab has no connection", None);
                return;
            };
            let (id, ro, label) = (live.id, !live.summary.read_only, live.summary.label.clone());
            crate::conns::set_read_only(s, id, ro);
            s.notices.info(
                if ro {
                    format!("{label} is now read-only")
                } else {
                    format!("{label} accepts writes again")
                },
                None,
            );
        }
        ExportResults => crate::query::results::export(s, s.active_tab, None, tx),
        ToggleSidebar => s.sidebar.toggle(),
        FocusExplorer => crate::explorer::focus_filter(s),
        RefreshSchema => {
            if let Some(id) = s.active_conn {
                crate::conns::refresh_schema(s, id);
            }
        }
        ToggleTheme => crate::lifecycle::toggle_theme(s, tx),
        CommandPalette => crate::palette::open(s, crate::palette::Mode::All),
        ShowHome => crate::tabs::show_home(s),
        NextTab => crate::tabs::cycle(s, 1),
        PreviousTab => crate::tabs::cycle(s, -1),
        SwitchTab => crate::palette::open(s, crate::palette::Mode::Tabs),
        RenameTab => crate::tabs::start_rename(s, s.active_tab),
        About => s.dialog = Some(crate::dialogs::Dialog::About),
        OpenSettings => crate::tabs::open_settings(s, None),
        ManageSavedQueries => {
            crate::tabs::open_settings(s, Some(crate::settings::Page::SavedQueries))
        }
        Quit => crate::lifecycle::request_quit(s, tx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[rstest::rstest]
    #[case::forward(false, Command::NextTab)]
    #[case::back(true, Command::PreviousTab)]
    fn ctrl_tab_cycles_tabs_on_every_platform(#[case] shift: bool, #[case] wanted: Command) {
        // What Rune reports for Control: off macOS it is `cmd` too.
        let mods = rune::Mods {
            ctrl: true,
            cmd: !cfg!(target_os = "macos"),
            shift,
            ..Default::default()
        };
        let key = KeyEvent {
            key: Key::Tab,
            mods,
        };
        assert_eq!(for_key(&key), Some(wanted));
    }

    #[test]
    fn labels_are_unique_and_no_two_commands_share_a_chord() {
        let mut labels = HashSet::new();
        let mut chords = Vec::new();
        for c in Command::iter() {
            assert!(labels.insert(c.label()), "{c:?}");
            for ch in c.chords() {
                assert!(!chords.contains(&ch), "{c:?} reuses {}", ch.label());
                chords.push(ch);
            }
        }
    }

    #[test]
    fn shortcuts_match_platform_conventions() {
        for c in Command::iter() {
            if let Some(sc) = c.shortcut() {
                if cfg!(target_os = "macos") {
                    assert!(!sc.contains("Ctrl+"), "{c:?}: {sc}");
                } else {
                    for glyph in ['⌘', '⇧', '⌥', '⌃', '⇥'] {
                        assert!(!sc.contains(glyph), "{c:?} leaked macOS glyph: {sc}");
                    }
                }
            }
        }
        let copy = crate::widgets::mod_chord("C");
        let ro = crate::widgets::shift_chord("↵");
        if cfg!(target_os = "macos") {
            assert_eq!(copy, "⌘C");
            assert_eq!(ro, "⇧↵");
        } else {
            assert_eq!(copy, "Ctrl+C");
            assert_eq!(ro, "Shift+↵");
        }
    }
}
