//! The pure half of the tray and the window lifecycle: what the menu says
//! ([`build_menu`]), which command each entry runs ([`TrayCommand`]), what
//! closing the window does ([`close_decision`]) and how long a lost tray host
//! is waited for ([`HostGrace`]). Nothing here touches the OS or the window,
//! so all of it is unit-tested.
//!
//! Menus show names only ([`safe_label`]): never URLs, hosts or credentials.

use crate::commands::Command;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Saved sessions listed under Connect.
pub const MAX_SESSIONS: usize = 15;
/// Recent connections listed under Connect (after removing duplicates).
pub const MAX_RECENTS: usize = 5;
/// Longest label shown in the menu before it is cut with an ellipsis.
pub const MAX_LABEL_CHARS: usize = 44;
/// How long a hidden app waits for a lost tray host to come back (Explorer
/// and desktop shells register again after a restart) before it shows its
/// window.
pub const HOST_GRACE: Duration = Duration::from_secs(5);

// ----- Closing the window -----

/// What a close of the window does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseDecision {
    /// Quit (the final save, then the process ends).
    Quit,
    /// A question of the lifecycle is already on screen: keep the window.
    Ignore,
    /// Keep the window and say, once, that the app is about to stay around.
    ExplainFirst,
    /// Hide the window; the app keeps running behind its tray icon.
    Hide,
    /// Keep the window and ask: statements are still running.
    ConfirmQuit,
}

/// Everything [`close_decision`] looks at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CloseContext {
    pub quitting: bool,
    /// The quit confirmation, the first-close explanation or the failed
    /// final save is on screen.
    pub asking: bool,
    /// "Keep running" is on.
    pub keep_running: bool,
    /// [`ready`]: there is a tray icon and something shows it.
    pub ready: bool,
    pub notice_shown: bool,
    pub queries_running: bool,
}

pub fn close_decision(c: CloseContext) -> CloseDecision {
    if c.quitting {
        CloseDecision::Quit
    } else if c.asking {
        CloseDecision::Ignore
    } else if c.keep_running && c.ready && !c.notice_shown {
        CloseDecision::ExplainFirst
    } else if c.keep_running && c.ready {
        CloseDecision::Hide
    } else if c.queries_running {
        CloseDecision::ConfirmQuit
    } else {
        CloseDecision::Quit
    }
}

/// Is there a way back to a hidden window? Only with a tray icon that
/// something draws: an unknown answer (`None`, a Linux host not probed yet)
/// is a no.
pub fn ready(has_tray: bool, host_shown: Option<bool>) -> bool {
    has_tray && host_shown == Some(true)
}

/// The wait between losing the tray host and bringing the window back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostGrace {
    deadline: Option<Instant>,
}

impl HostGrace {
    /// The host appeared (`shown`) or went away while the window was
    /// `hidden`.
    pub fn host_changed(&mut self, shown: bool, hidden: bool, now: Instant) {
        if shown || !hidden {
            self.deadline = None;
        } else if self.deadline.is_none() {
            self.deadline = Some(now + HOST_GRACE);
        }
    }

    pub fn cancel(&mut self) {
        self.deadline = None;
    }

    /// How long is left, while a wait is running.
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.deadline.map(|d| d.saturating_duration_since(now))
    }

    /// True once, when the wait is over.
    pub fn expired(&mut self, now: Instant) -> bool {
        let over = self.deadline.is_some_and(|d| now >= d);
        if over {
            self.deadline = None;
        }
        over
    }
}

// ----- Wording -----

/// The desktop the app runs on, for the words that differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Windows,
    Linux,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Platform::Mac
        } else if cfg!(target_os = "windows") {
            Platform::Windows
        } else {
            Platform::Linux
        }
    }
}

/// Platform words used in the first-close dialog and the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wording {
    /// Where the icon lives: "menu bar", "notification area", "system tray".
    pub area: &'static str,
    /// How to get the window back.
    pub reopen: &'static str,
    /// The quit shortcut, as written in the UI.
    pub quit_shortcut: &'static str,
}

impl Wording {
    pub fn for_platform(platform: Platform, dock_icon_hidden: bool) -> Self {
        match platform {
            Platform::Mac => Wording {
                area: "menu bar",
                reopen: if dock_icon_hidden {
                    "Open it from the menu bar"
                } else {
                    "Open it from the menu bar or the Dock"
                },
                quit_shortcut: "⌘Q",
            },
            Platform::Windows => Wording {
                area: "notification area",
                reopen: "Open it from its tray icon (it may be under the ^ arrow)",
                quit_shortcut: "Ctrl+Q",
            },
            Platform::Linux => Wording {
                area: "system tray",
                reopen: "Open it from its tray icon",
                quit_shortcut: "Ctrl+Q",
            },
        }
    }

    pub fn current(dock_icon_hidden: bool) -> Self {
        Self::for_platform(Platform::current(), dock_icon_hidden)
    }

    /// The text of the one-time dialog shown before the first hide.
    pub fn first_close_message(&self) -> String {
        format!(
            "DBCrust will keep running in the {}. Connections and queries stay active. {}; {} quits.",
            self.area, self.reopen, self.quit_shortcut
        )
    }
}

// ----- Commands -----

/// What a tray entry does. The id round-trips through the OS menu item and
/// carries no URL and no position in a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    /// Show the window.
    Open,
    NewQuery,
    NewConnection,
    /// Show the Connections page, where the lists the menu cuts are whole.
    AllConnections,
    /// Connect a saved session, by name.
    ConnectSession(String),
    /// Connect a recent connection, by [`recent_key`].
    ConnectRecent(u64),
    /// Show the window with this live connection (`ConnectionId::as_u64`).
    OpenConnection(u64),
    ConnectionNewQuery(u64),
    Disconnect(u64),
    DisconnectAll,
    Settings,
    Quit,
}

impl TrayCommand {
    /// The OS menu item id.
    pub fn id(&self) -> String {
        match self {
            TrayCommand::Open => "open".into(),
            TrayCommand::NewQuery => "new-query".into(),
            TrayCommand::NewConnection => "new-connection".into(),
            TrayCommand::AllConnections => "all-connections".into(),
            TrayCommand::ConnectSession(name) => format!("session:{name}"),
            TrayCommand::ConnectRecent(key) => format!("recent:{key:016x}"),
            TrayCommand::OpenConnection(id) => format!("conn-open:{id}"),
            TrayCommand::ConnectionNewQuery(id) => format!("conn-query:{id}"),
            TrayCommand::Disconnect(id) => format!("conn-disconnect:{id}"),
            TrayCommand::DisconnectAll => "disconnect-all".into(),
            TrayCommand::Settings => "settings".into(),
            TrayCommand::Quit => "quit".into(),
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        Some(match id {
            "open" => TrayCommand::Open,
            "new-query" => TrayCommand::NewQuery,
            "new-connection" => TrayCommand::NewConnection,
            "all-connections" => TrayCommand::AllConnections,
            "disconnect-all" => TrayCommand::DisconnectAll,
            "settings" => TrayCommand::Settings,
            "quit" => TrayCommand::Quit,
            _ => {
                let (kind, value) = id.split_once(':')?;
                match kind {
                    "session" => TrayCommand::ConnectSession(value.to_string()),
                    "recent" => TrayCommand::ConnectRecent(u64::from_str_radix(value, 16).ok()?),
                    "conn-open" => TrayCommand::OpenConnection(value.parse().ok()?),
                    "conn-query" => TrayCommand::ConnectionNewQuery(value.parse().ok()?),
                    "conn-disconnect" => TrayCommand::Disconnect(value.parse().ok()?),
                    _ => return None,
                }
            }
        })
    }

    /// The app command this entry stands for: its chord is shown beside it.
    pub fn command(&self) -> Option<Command> {
        match self {
            TrayCommand::NewQuery => Some(Command::NewQuery),
            TrayCommand::NewConnection => Some(Command::NewConnection),
            TrayCommand::Settings => Some(Command::OpenSettings),
            TrayCommand::Quit => Some(Command::Quit),
            _ => None,
        }
    }

    /// Does the pick bring the window up? Disconnecting and quitting show it
    /// themselves, only when they have to ask.
    pub fn shows_window(&self) -> bool {
        !matches!(
            self,
            TrayCommand::Disconnect(_) | TrayCommand::DisconnectAll | TrayCommand::Quit
        )
    }
}

/// A stable identity for a recent connection (FNV-1a of its stored URL), so
/// the menu item id carries neither the URL nor an index that could go stale
/// before the click.
pub fn recent_key(url: &str) -> u64 {
    url.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

// ----- Labels -----

/// What a connection is called in the menu: the saved session's name, else
/// the database (a file's base name), else the engine. Never a URL, a host
/// or a user, so a session named like one (DBCrust suggests `db@host`) is
/// shown by its database.
pub fn safe_label(session_name: Option<&str>, database: &str, engine: &str) -> String {
    if let Some(name) = session_name
        .map(str::trim)
        .filter(|n| !n.is_empty() && !is_address(n))
    {
        return name.to_string();
    }
    let database = database.split(['?', '#']).next().unwrap_or_default().trim();
    let base = base_name(database);
    // Anything that still reads like part of an address is not a name.
    if base.is_empty() || database.contains("://") || is_address(base) {
        engine.to_string()
    } else {
        base.to_string()
    }
}

/// Does `name` read like an address: a URL, `user@host`, `host:port`, an IP
/// or a dotted host name?
fn is_address(name: &str) -> bool {
    const FILE_EXTENSIONS: &[&str] = &[
        "csv", "db", "ddb", "duckdb", "gz", "json", "jsonl", "ndjson", "parquet", "sql", "sqlite",
        "sqlite3", "tsv",
    ];
    if name.contains('@') || name.contains("://") || name.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let has_port = name.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
    });
    let dotted_host = name.rsplit_once('.').is_some_and(|(_, last)| {
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            && last.len() >= 2
            && last.chars().all(|c| c.is_ascii_alphabetic())
            && !FILE_EXTENSIONS.iter().any(|e| last.eq_ignore_ascii_case(e))
    });
    has_port || dotted_host
}

fn base_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
}

/// The database a stored URL names (its path, never its authority), for
/// [`safe_label`]. An S3 bucket is the authority, and a name. The URL is cut
/// before anything is decoded: an encoded `/` in a password stays there.
pub fn url_database(url: &str) -> String {
    let url = url.split(" # ").next().unwrap_or(url).trim();
    let url = url.split(['?', '#']).next().unwrap_or_default();
    let (scheme, rest) = url.split_once("://").unwrap_or(("file", url));
    if matches!(
        scheme,
        "file" | "sqlite" | "duckdb" | "parquet" | "csv" | "json"
    ) {
        let path = percent_decode(rest);
        let name = base_name(&path);
        return if name == ":memory:" {
            String::new()
        } else {
            name.to_string()
        };
    }
    // Past the credentials, whatever they hold.
    let rest = rest.rsplit_once('@').map_or(rest, |(_, after)| after);
    let rest = rest.trim_end_matches('/');
    let name = match rest.split_once('/') {
        Some((bucket, _)) if scheme == "s3" => bucket,
        Some((_, path)) => path.rsplit('/').next().unwrap_or_default(),
        None if scheme == "s3" => rest,
        None => "",
    };
    percent_decode(name)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| text.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Cut a long name so the menu stays narrow.
pub fn shorten(label: &str) -> String {
    let label = label.trim();
    if label.chars().count() <= MAX_LABEL_CHARS {
        return label.to_string();
    }
    let kept: String = label.chars().take(MAX_LABEL_CHARS - 1).collect();
    format!("{}…", kept.trim_end())
}

// ----- The menu -----

/// Everything the menu shows, copied out of the app state. Equal snapshots
/// give identical menus, so the OS menu is rebuilt only when this changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraySnapshot {
    /// Live connections, in opening order.
    pub connections: Vec<TrayConnection>,
    /// Query tabs currently executing.
    pub running_queries: usize,
    /// A connection is being opened.
    pub connecting: bool,
    pub quitting: bool,
    pub sessions: Vec<TraySession>,
    /// Recent connections, newest first.
    pub recents: Vec<TrayRecent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayConnection {
    /// `ConnectionId::as_u64`.
    pub id: u64,
    /// [`safe_label`].
    pub label: String,
    /// "PostgreSQL", "SQLite", …
    pub engine: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraySession {
    pub name: String,
    /// What the menu shows: [`safe_label`], never an address.
    pub label: String,
    /// A live connection was opened from it.
    pub open: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayRecent {
    pub key: u64,
    /// [`safe_label`].
    pub label: String,
}

/// One entry of the tray menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuEntry {
    /// Disabled text: the status line and section headings.
    Label(String),
    Action {
        command: TrayCommand,
        label: String,
        enabled: bool,
        checked: bool,
    },
    Submenu {
        label: String,
        enabled: bool,
        items: Vec<MenuEntry>,
    },
    Separator,
}

fn action(command: TrayCommand, label: impl Into<String>, enabled: bool) -> MenuEntry {
    MenuEntry::Action {
        command,
        label: label.into(),
        enabled,
        checked: false,
    }
}

/// "No connections", "2 connections · 1 query running", "Quitting…".
pub fn status_text(snapshot: &TraySnapshot) -> String {
    if snapshot.quitting {
        return "Quitting…".to_string();
    }
    let mut parts = vec![match snapshot.connections.len() {
        0 => "No connections".to_string(),
        1 => "1 connection".to_string(),
        n => format!("{n} connections"),
    }];
    match snapshot.running_queries {
        0 => {}
        1 => parts.push("1 query running".to_string()),
        n => parts.push(format!("{n} queries running")),
    }
    if snapshot.connecting {
        parts.push("Connecting…".to_string());
    }
    parts.join(" · ")
}

/// The whole menu for `snapshot`.
pub fn build_menu(snapshot: &TraySnapshot) -> Vec<MenuEntry> {
    let connected = !snapshot.connections.is_empty();
    let mut menu = vec![
        MenuEntry::Label(status_text(snapshot)),
        MenuEntry::Separator,
        action(TrayCommand::Open, "Open DBCrust", true),
        action(TrayCommand::NewQuery, "New query", connected),
        MenuEntry::Separator,
        connect_menu(snapshot),
        MenuEntry::Submenu {
            label: "Connections".into(),
            enabled: connected,
            items: connection_menus(&snapshot.connections),
        },
        action(TrayCommand::DisconnectAll, "Disconnect all", connected),
        MenuEntry::Separator,
        action(TrayCommand::Settings, "Settings…", true),
        MenuEntry::Separator,
        action(TrayCommand::Quit, "Quit DBCrust", true),
    ];
    if snapshot.quitting {
        disable(&mut menu);
    }
    menu
}

fn disable(entries: &mut [MenuEntry]) {
    for entry in entries {
        match entry {
            MenuEntry::Action { enabled, .. } => *enabled = false,
            MenuEntry::Submenu { enabled, items, .. } => {
                *enabled = false;
                disable(items);
            }
            MenuEntry::Label(_) | MenuEntry::Separator => {}
        }
    }
}

/// Saved sessions (sorted, capped), recents that are neither repeated nor
/// named like a saved session (capped), then "New connection…".
fn connect_menu(snapshot: &TraySnapshot) -> MenuEntry {
    let mut sessions: Vec<&TraySession> = snapshot.sessions.iter().collect();
    sessions.sort_by_key(|s| (s.name.to_lowercase(), s.name.clone()));
    sessions.dedup_by(|a, b| a.name == b.name);
    let mut cut = sessions.len() > MAX_SESSIONS;
    sessions.truncate(MAX_SESSIONS);
    // Two sessions can be left with the same label: number the later ones.
    let mut labels: std::collections::HashMap<&str, usize> = Default::default();
    let sessions: Vec<(&TraySession, String)> = sessions
        .into_iter()
        .map(|s| {
            let n = labels.entry(s.label.as_str()).or_default();
            *n += 1;
            let label = match *n {
                1 => shorten(&s.label),
                n => format!("{} ({n})", shorten(&s.label)),
            };
            (s, label)
        })
        .collect();

    let saved: HashSet<String> = snapshot
        .sessions
        .iter()
        .map(|s| s.name.to_lowercase())
        .collect();
    let mut seen_keys = HashSet::new();
    let mut seen_labels = HashSet::new();
    let mut recents: Vec<&TrayRecent> = snapshot
        .recents
        .iter()
        .filter(|recent| {
            let label = recent.label.to_lowercase();
            !saved.contains(&label) && seen_keys.insert(recent.key) && seen_labels.insert(label)
        })
        .collect();
    cut |= recents.len() > MAX_RECENTS;
    recents.truncate(MAX_RECENTS);

    let mut items = Vec::new();
    if !sessions.is_empty() {
        items.push(MenuEntry::Label("Saved".into()));
        items.extend(sessions.into_iter().map(|(s, label)| MenuEntry::Action {
            command: TrayCommand::ConnectSession(s.name.clone()),
            label,
            enabled: true,
            checked: s.open,
        }));
    }
    if !recents.is_empty() {
        if !items.is_empty() {
            items.push(MenuEntry::Separator);
        }
        items.push(MenuEntry::Label("Recent".into()));
        items.extend(recents.into_iter().map(|recent| {
            action(
                TrayCommand::ConnectRecent(recent.key),
                shorten(&recent.label),
                true,
            )
        }));
    }
    if !items.is_empty() {
        items.push(MenuEntry::Separator);
    }
    if cut {
        items.push(action(
            TrayCommand::AllConnections,
            "All connections…",
            true,
        ));
    }
    items.push(action(TrayCommand::NewConnection, "New connection…", true));
    MenuEntry::Submenu {
        label: "Connect".into(),
        enabled: true,
        items,
    }
}

/// One submenu per live connection; two of the same name are numbered.
fn connection_menus(connections: &[TrayConnection]) -> Vec<MenuEntry> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    connections
        .iter()
        .map(|c| {
            let name = shorten(&c.label);
            let n = seen.entry(name.clone()).or_insert(0);
            *n += 1;
            let mut title = name;
            if *n > 1 {
                title.push_str(&format!(" ({n})"));
            }
            title.push_str(&format!(" · {}", c.engine));
            if c.read_only {
                title.push_str(" · read-only");
            }
            MenuEntry::Submenu {
                label: title,
                enabled: true,
                items: vec![
                    action(TrayCommand::OpenConnection(c.id), "Open", true),
                    action(TrayCommand::ConnectionNewQuery(c.id), "New query", true),
                    action(TrayCommand::Disconnect(c.id), "Disconnect", true),
                ],
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn connection(id: u64, label: &str, engine: &str) -> TrayConnection {
        TrayConnection {
            id,
            label: label.into(),
            engine: engine.into(),
            read_only: false,
        }
    }

    fn session(name: &str) -> TraySession {
        TraySession {
            name: name.into(),
            label: name.into(),
            open: false,
        }
    }

    fn recent(label: &str, url: &str) -> TrayRecent {
        TrayRecent {
            key: recent_key(url),
            label: label.into(),
        }
    }

    fn submenu<'a>(menu: &'a [MenuEntry], title: &str) -> &'a [MenuEntry] {
        menu.iter()
            .find_map(|item| match item {
                MenuEntry::Submenu { label, items, .. } if label == title => Some(items.as_slice()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no submenu {title}"))
    }

    fn action_labels(items: &[MenuEntry]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| match item {
                MenuEntry::Action { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect()
    }

    fn all_labels(items: &[MenuEntry], out: &mut Vec<String>) {
        for item in items {
            match item {
                MenuEntry::Label(l) | MenuEntry::Action { label: l, .. } => out.push(l.clone()),
                MenuEntry::Submenu { label, items, .. } => {
                    out.push(label.clone());
                    all_labels(items, out);
                }
                MenuEntry::Separator => {}
            }
        }
    }

    fn enabled_of(menu: &[MenuEntry], wanted: &str) -> Option<bool> {
        menu.iter().find_map(|item| match item {
            MenuEntry::Action { label, enabled, .. }
            | MenuEntry::Submenu { label, enabled, .. }
                if label == wanted =>
            {
                Some(*enabled)
            }
            _ => None,
        })
    }

    // ----- Closing -----

    /// quitting, asking, keep running, ready, notice shown, queries running.
    fn context(bits: u8) -> CloseContext {
        let bit = |n: u8| bits & (1 << n) != 0;
        CloseContext {
            quitting: bit(0),
            asking: bit(1),
            keep_running: bit(2),
            ready: bit(3),
            notice_shown: bit(4),
            queries_running: bit(5),
        }
    }

    #[test]
    fn close_decision_full_table() {
        for bits in 0..64 {
            let c = context(bits);
            let d = close_decision(c);
            let expected = match (c.quitting, c.asking, c.keep_running && c.ready) {
                (true, _, _) => CloseDecision::Quit,
                (false, true, _) => CloseDecision::Ignore,
                (false, false, true) if c.notice_shown => CloseDecision::Hide,
                (false, false, true) => CloseDecision::ExplainFirst,
                (false, false, false) if c.queries_running => CloseDecision::ConfirmQuit,
                (false, false, false) => CloseDecision::Quit,
            };
            assert_eq!(d, expected, "{c:?}");
            // Never hide without a way back.
            if d == CloseDecision::Hide {
                assert!(c.ready && c.keep_running, "{c:?}");
            }
        }
    }

    #[rstest]
    #[case(true, Some(true), true)]
    #[case(true, Some(false), false)]
    #[case(true, None, false)]
    #[case(false, Some(true), false)]
    #[case(false, None, false)]
    fn ready_needs_a_tray_something_shows(
        #[case] tray: bool,
        #[case] host: Option<bool>,
        #[case] expected: bool,
    ) {
        assert_eq!(ready(tray, host), expected);
    }

    #[test]
    fn a_lost_host_is_waited_for_then_reported_once() {
        let start = Instant::now();
        let mut grace = HostGrace::default();
        grace.host_changed(false, true, start);
        assert_eq!(grace.remaining(start), Some(HOST_GRACE));
        // A second report does not push the deadline back.
        grace.host_changed(false, true, start + Duration::from_secs(3));
        assert!(!grace.expired(start + Duration::from_secs(4)));
        assert!(grace.expired(start + HOST_GRACE));
        assert!(!grace.expired(start + HOST_GRACE));
        assert_eq!(grace.remaining(start), None);
    }

    #[rstest]
    #[case::the_host_returns(true, true)]
    #[case::the_window_is_up(false, false)]
    fn the_wait_is_cancelled(#[case] shown: bool, #[case] hidden: bool) {
        let start = Instant::now();
        let mut grace = HostGrace::default();
        grace.host_changed(false, true, start);
        grace.host_changed(shown, hidden, start + Duration::from_secs(1));
        assert!(!grace.expired(start + HOST_GRACE * 2));
    }

    // ----- Wording -----

    #[rstest]
    #[case(Platform::Mac, false, "menu bar", "menu bar or the Dock", "⌘Q")]
    #[case(Platform::Mac, true, "menu bar", "from the menu bar;", "⌘Q")]
    #[case(
        Platform::Windows,
        false,
        "notification area",
        "under the ^ arrow",
        "Ctrl+Q"
    )]
    #[case(Platform::Linux, false, "system tray", "its tray icon;", "Ctrl+Q")]
    fn first_close_message_names_the_platform(
        #[case] platform: Platform,
        #[case] dock_hidden: bool,
        #[case] area: &str,
        #[case] fragment: &str,
        #[case] quit: &str,
    ) {
        let wording = Wording::for_platform(platform, dock_hidden);
        assert_eq!(wording.area, area);
        let message = wording.first_close_message();
        assert!(message.starts_with(&format!("DBCrust will keep running in the {area}. ")));
        assert!(message.contains("Connections and queries stay active."));
        assert!(message.contains(fragment), "{message}");
        assert!(message.ends_with(&format!("{quit} quits.")), "{message}");
        if dock_hidden {
            assert!(!message.contains("Dock"), "{message}");
        }
    }

    // ----- Commands -----

    #[rstest]
    #[case(TrayCommand::Open)]
    #[case(TrayCommand::NewQuery)]
    #[case(TrayCommand::NewConnection)]
    #[case(TrayCommand::AllConnections)]
    #[case(TrayCommand::ConnectSession("prod: eu/west, a:b".into()))]
    #[case(TrayCommand::ConnectRecent(recent_key("postgres://app@db/shop")))]
    #[case(TrayCommand::OpenConnection(7))]
    #[case(TrayCommand::ConnectionNewQuery(12))]
    #[case(TrayCommand::Disconnect(3))]
    #[case(TrayCommand::DisconnectAll)]
    #[case(TrayCommand::Settings)]
    #[case(TrayCommand::Quit)]
    fn command_ids_round_trip(#[case] command: TrayCommand) {
        assert_eq!(TrayCommand::parse(&command.id()), Some(command));
    }

    #[rstest]
    #[case("")]
    #[case("nope")]
    #[case("conn-query:x")]
    #[case("recent:zz")]
    #[case("session")]
    #[case("label:status")]
    fn unknown_ids_are_ignored(#[case] id: &str) {
        assert_eq!(TrayCommand::parse(id), None);
    }

    #[test]
    fn recent_ids_do_not_carry_the_url() {
        let url = "postgres://app@db.internal:5432/shop";
        let id = TrayCommand::ConnectRecent(recent_key(url)).id();
        assert!(!id.contains("db.internal") && !id.contains("postgres"));
        assert_eq!(recent_key(url), recent_key(url));
        assert_ne!(
            recent_key(url),
            recent_key("postgres://app@db.internal:5432/other")
        );
    }

    // ----- Labels -----

    #[rstest]
    #[case(Some("prod"), "shop", "prod")]
    #[case(Some("  "), "shop", "shop")]
    #[case(None, "shop", "shop")]
    #[case(None, "/home/me/data/shop.db", "shop.db")]
    #[case(None, "C:\\data\\shop.db", "shop.db")]
    #[case(None, "/data/sales.csv?header=true", "sales.csv")]
    #[case(None, "", "SQLite")]
    #[case(None, "app@db.internal", "SQLite")]
    #[case(None, "postgres://db.internal/shop", "SQLite")]
    #[case(Some("shop@db.example.com"), "shop", "shop")]
    #[case(Some("db.example.com"), "", "SQLite")]
    #[case(Some("10.0.0.5"), "shop", "shop")]
    #[case(Some("dbhost:5432"), "", "SQLite")]
    #[case(Some("sales.parquet"), "", "sales.parquet")]
    #[case(Some("shop (vault)"), "", "shop (vault)")]
    #[case(None, "db.example.com", "SQLite")]
    fn labels_are_names(
        #[case] session: Option<&str>,
        #[case] database: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(safe_label(session, database, "SQLite"), expected);
    }

    #[rstest]
    #[case("postgres://app@db.internal:5432/shop?sslmode=require", "shop")]
    #[case("postgres://app@db.internal:5432", "")]
    #[case("postgres://app@db.internal:5432/", "")]
    #[case("sqlite:////home/me/My%20Data/shop.db", "shop.db")]
    #[case("/home/me/sales.parquet", "sales.parquet")]
    #[case("docker://my-container/appdb", "appdb")]
    #[case("vault://role@database/reporting", "reporting")]
    #[case("s3://KEY@bucket/prefix", "bucket")]
    #[case("s3://bucket", "bucket")]
    #[case("duckdb://:memory:", "")]
    #[case("postgres://app:se%2Fcret@db.internal", "")]
    #[case("postgres://app:se/cret@db.internal/shop", "shop")]
    #[case("s3://KEY:se/cret@bucket/prefix", "bucket")]
    #[case("shop.db", "shop.db")]
    #[case("data/shop.db", "shop.db")]
    #[case("C:\\data\\shop.db", "shop.db")]
    #[case("sqlite://shop.db", "shop.db")]
    fn url_database_is_the_path(#[case] url: &str, #[case] expected: &str) {
        assert_eq!(url_database(url), expected);
    }

    // ----- Status -----

    #[rstest]
    #[case(0, 0, false, false, "No connections")]
    #[case(1, 0, false, false, "1 connection")]
    #[case(2, 1, false, false, "2 connections · 1 query running")]
    #[case(3, 2, false, false, "3 connections · 2 queries running")]
    #[case(0, 0, true, false, "No connections · Connecting…")]
    #[case(1, 1, true, false, "1 connection · 1 query running · Connecting…")]
    #[case(2, 1, true, true, "Quitting…")]
    fn status_line(
        #[case] connections: usize,
        #[case] running: usize,
        #[case] connecting: bool,
        #[case] quitting: bool,
        #[case] expected: &str,
    ) {
        let snapshot = TraySnapshot {
            connections: (0..connections as u64)
                .map(|id| connection(id, "db", "SQLite"))
                .collect(),
            running_queries: running,
            connecting,
            quitting,
            ..TraySnapshot::default()
        };
        assert_eq!(status_text(&snapshot), expected);
    }

    // ----- Menu -----

    /// The root, in order: a separator is "-", the rest its label.
    fn shape(menu: &[MenuEntry]) -> Vec<&str> {
        menu.iter()
            .map(|item| match item {
                MenuEntry::Label(l)
                | MenuEntry::Action { label: l, .. }
                | MenuEntry::Submenu { label: l, .. } => l.as_str(),
                MenuEntry::Separator => "-",
            })
            .collect()
    }

    #[rstest]
    #[case::idle(TraySnapshot::default(), "No connections")]
    #[case::connected(
        TraySnapshot { connections: vec![connection(1, "shop", "SQLite")], ..TraySnapshot::default() },
        "1 connection"
    )]
    #[case::quitting(TraySnapshot { quitting: true, ..TraySnapshot::default() }, "Quitting…")]
    fn the_root_keeps_its_order(#[case] snapshot: TraySnapshot, #[case] status: &str) {
        assert_eq!(
            shape(&build_menu(&snapshot)),
            [
                status,
                "-",
                "Open DBCrust",
                "New query",
                "-",
                "Connect",
                "Connections",
                "Disconnect all",
                "-",
                "Settings…",
                "-",
                "Quit DBCrust"
            ]
        );
    }

    #[test]
    fn idle_menu_disables_what_needs_a_connection() {
        let menu = build_menu(&TraySnapshot::default());
        assert_eq!(enabled_of(&menu, "Open DBCrust"), Some(true));
        assert_eq!(enabled_of(&menu, "New query"), Some(false));
        assert_eq!(enabled_of(&menu, "Connect"), Some(true));
        assert_eq!(enabled_of(&menu, "Connections"), Some(false));
        assert_eq!(enabled_of(&menu, "Disconnect all"), Some(false));
        assert_eq!(enabled_of(&menu, "Settings…"), Some(true));
        assert_eq!(enabled_of(&menu, "Quit DBCrust"), Some(true));
        let connect = submenu(&menu, "Connect");
        assert_eq!(connect.len(), 1, "no empty sections, no separators");
        assert_eq!(action_labels(connect), ["New connection…"]);
    }

    #[test]
    fn quitting_disables_everything() {
        fn any_enabled(items: &[MenuEntry]) -> bool {
            items.iter().any(|item| match item {
                MenuEntry::Action { enabled, .. } => *enabled,
                MenuEntry::Submenu { enabled, items, .. } => *enabled || any_enabled(items),
                _ => false,
            })
        }
        let menu = build_menu(&TraySnapshot {
            connections: vec![connection(1, "shop", "SQLite")],
            sessions: vec![session("prod")],
            quitting: true,
            ..TraySnapshot::default()
        });
        assert!(!any_enabled(&menu), "{menu:?}");
    }

    #[test]
    fn live_connections_get_open_new_query_and_disconnect() {
        let snapshot = TraySnapshot {
            connections: vec![
                connection(4, "shop", "PostgreSQL"),
                TrayConnection {
                    read_only: true,
                    ..connection(9, "reports", "MySQL")
                },
                connection(11, "shop", "SQLite"),
            ],
            running_queries: 1,
            ..TraySnapshot::default()
        };
        let menu = build_menu(&snapshot);
        let connections = submenu(&menu, "Connections");
        assert_eq!(
            shape(connections),
            [
                "shop · PostgreSQL",
                "reports · MySQL · read-only",
                "shop (2) · SQLite"
            ]
        );
        let shop = submenu(connections, "shop · PostgreSQL");
        assert_eq!(action_labels(shop), ["Open", "New query", "Disconnect"]);
        assert!(matches!(
            &shop[2],
            MenuEntry::Action {
                command: TrayCommand::Disconnect(4),
                enabled: true,
                ..
            }
        ));
        assert_eq!(enabled_of(&menu, "New query"), Some(true));
        assert_eq!(enabled_of(&menu, "Disconnect all"), Some(true));
    }

    #[test]
    fn saved_sessions_are_sorted_capped_and_checked_when_open() {
        let mut sessions: Vec<TraySession> = (0..20)
            .map(|n| session(&format!("session {n:02}")))
            .collect();
        sessions.push(TraySession {
            name: "Alpha".into(),
            label: "Alpha".into(),
            open: true,
        });
        sessions.push(session("beta"));
        sessions.reverse();
        let menu = build_menu(&TraySnapshot {
            sessions,
            ..TraySnapshot::default()
        });
        let connect = submenu(&menu, "Connect");
        let labels = action_labels(connect);
        assert_eq!(labels.len(), MAX_SESSIONS + 2);
        assert_eq!(&labels[..3], ["Alpha", "beta", "session 00"]);
        assert_eq!(
            &labels[MAX_SESSIONS..],
            ["All connections…", "New connection…"]
        );
        assert_eq!(connect[0], MenuEntry::Label("Saved".into()));
        assert!(matches!(
            &connect[1],
            MenuEntry::Action { checked: true, .. }
        ));
        assert!(matches!(
            &connect[2],
            MenuEntry::Action { checked: false, .. }
        ));
    }

    #[test]
    fn recents_are_deduplicated_capped_and_skip_saved_sessions() {
        let menu = build_menu(&TraySnapshot {
            sessions: vec![session("Shop")],
            recents: vec![
                recent("shop", "postgres://a/shop"), // same name as a saved session
                recent("analytics", "postgres://a/analytics"),
                recent("Analytics", "postgres://b/analytics"), // same label
                recent("analytics (copy)", "postgres://a/analytics"), // same url
                recent("logs", "postgres://a/logs"),
                recent("r3", "postgres://a/r3"),
                recent("r4", "postgres://a/r4"),
                recent("r5", "postgres://a/r5"),
                recent("r6", "postgres://a/r6"),
            ],
            ..TraySnapshot::default()
        });
        let connect = submenu(&menu, "Connect");
        assert_eq!(
            shape(connect),
            [
                "Saved",
                "Shop",
                "-",
                "Recent",
                "analytics",
                "logs",
                "r3",
                "r4",
                "r5",
                "-",
                "All connections…",
                "New connection…"
            ]
        );
    }

    #[test]
    fn lists_that_fit_have_no_all_connections_entry() {
        let menu = build_menu(&TraySnapshot {
            recents: vec![recent("logs", "postgres://a/logs")],
            ..TraySnapshot::default()
        });
        assert_eq!(
            shape(submenu(&menu, "Connect")),
            ["Recent", "logs", "-", "New connection…"]
        );
    }

    #[test]
    fn labels_are_short_and_never_show_an_address() {
        let long = "a very long saved connection name that would make the menu absurdly wide";
        let url = "postgres://user:secret@db.internal:5432/shop";
        let file = "sqlite:////srv/db.internal/a@b.db";
        let menu = build_menu(&TraySnapshot {
            connections: vec![connection(
                1,
                &safe_label(None, "app@db.internal", "PostgreSQL"),
                "PostgreSQL",
            )],
            sessions: vec![session(long)],
            recents: vec![
                recent(&safe_label(None, &url_database(url), "PostgreSQL"), url),
                recent(&safe_label(None, &url_database(file), "SQLite"), file),
            ],
            ..TraySnapshot::default()
        });
        let mut labels = Vec::new();
        all_labels(&menu, &mut labels);
        for label in &labels {
            assert!(
                !label.contains("://") && !label.contains('@') && !label.contains("db.internal"),
                "{label}"
            );
        }
        let connect = submenu(&menu, "Connect");
        let cut = action_labels(connect)[0];
        assert!(cut.ends_with('…') && cut.chars().count() <= MAX_LABEL_CHARS);
        // The command still names the full session.
        assert!(connect.iter().any(|item| matches!(
            item,
            MenuEntry::Action { command: TrayCommand::ConnectSession(name), .. } if name == long
        )));
    }

    #[test]
    fn equal_snapshots_build_equal_menus() {
        let snapshot = TraySnapshot {
            connections: vec![connection(1, "shop", "SQLite")],
            sessions: vec![session("b"), session("a")],
            ..TraySnapshot::default()
        };
        assert_eq!(build_menu(&snapshot), build_menu(&snapshot.clone()));
    }
}
