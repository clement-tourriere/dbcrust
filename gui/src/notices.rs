//! Transient notifications (toasts), bottom right. Info and success notices
//! leave on their own; errors stay until dismissed.

use crate::app::App;
use crate::icons;
use rune::{El, Icon, icon};
use rune_kit::{Kit, Toast, ToastRegion};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Warning,
    Error,
}

/// What a notice's button does.
#[derive(Clone, Debug, PartialEq)]
pub enum NoticeAction {
    ReopenClosedTab,
    RevealPath(PathBuf),
}

#[derive(Clone, Debug)]
pub struct Notice {
    pub id: u64,
    pub tone: Tone,
    pub title: String,
    pub body: Option<String>,
    pub action: Option<(String, NoticeAction)>,
    /// Seconds it stays; `None` until dismissed.
    ttl: Option<f64>,
    expires: Option<f64>,
}

#[derive(Default)]
pub struct Notices {
    items: Vec<Notice>,
    next_id: u64,
}

/// At most this many on screen: older ones go first.
const MAX_SHOWN: usize = 4;

impl Notices {
    pub fn push(&mut self, tone: Tone, title: impl Into<String>, body: Option<String>) -> u64 {
        self.next_id += 1;
        let ttl = match tone {
            Tone::Info | Tone::Success => Some(4.0),
            Tone::Warning => Some(7.0),
            Tone::Error => None,
        };
        let title = title.into();
        // The same message again replaces the old one instead of stacking.
        self.items.retain(|n| !(n.title == title && n.body == body));
        self.items.push(Notice {
            id: self.next_id,
            tone,
            title,
            body,
            action: None,
            ttl,
            expires: None,
        });
        if self.items.len() > MAX_SHOWN {
            let drop = self.items.len() - MAX_SHOWN;
            self.items.drain(..drop);
        }
        self.next_id
    }

    pub fn info(&mut self, title: impl Into<String>, body: Option<String>) {
        self.push(Tone::Info, title, body);
    }

    pub fn success(&mut self, title: impl Into<String>, body: Option<String>) {
        self.push(Tone::Success, title, body);
    }

    pub fn warning(&mut self, title: impl Into<String>, body: impl Into<String>) {
        self.push(Tone::Warning, title, Some(body.into()));
    }

    pub fn error(&mut self, title: impl Into<String>, body: impl Into<String>) {
        self.push(Tone::Error, title, Some(body.into()));
    }

    /// A short confirmation ("Copied the value").
    pub fn copied(&mut self, what: impl Into<String>) {
        self.push(Tone::Success, what, None);
    }

    /// The id of the notice pushed last.
    pub fn latest(&self) -> u64 {
        self.next_id
    }

    pub fn with_action(&mut self, id: u64, label: impl Into<String>, action: NoticeAction) {
        if let Some(n) = self.items.iter_mut().find(|n| n.id == id) {
            n.action = Some((label.into(), action));
            n.ttl = n.ttl.map(|t| t.max(8.0));
        }
    }

    pub fn dismiss(&mut self, id: u64) {
        self.items.retain(|n| n.id != id);
    }

    pub fn dismiss_titled(&mut self, title: &str) {
        self.items.retain(|n| n.title != title);
    }

    pub fn items(&self) -> &[Notice] {
        &self.items
    }

    /// From `poll`: start the clocks of new notices and drop expired ones.
    pub fn expire(&mut self, clock: f64) -> bool {
        for n in &mut self.items {
            if n.expires.is_none() {
                if let Some(ttl) = n.ttl {
                    n.expires = Some(clock + ttl);
                }
            }
        }
        let before = self.items.len();
        self.items.retain(|n| n.expires.is_none_or(|t| t > clock));
        before != self.items.len()
    }

    pub fn next_expiry(&self) -> Option<f64> {
        self.items.iter().filter_map(|n| n.expires).reduce(f64::min)
    }
}

fn tone_icon(tone: Tone) -> &'static Icon {
    match tone {
        Tone::Info => &icons::INFO,
        Tone::Success => &icons::CIRCLE_CHECK,
        Tone::Warning => &icons::TRIANGLE_ALERT,
        Tone::Error => &icons::CIRCLE_X,
    }
}

pub fn view(s: &App, k: &Kit) -> El {
    let mut region = ToastRegion::new();
    for n in s.notices.items() {
        let ink = match n.tone {
            Tone::Info => k.c.icon_muted,
            Tone::Success => k.c.success.icon,
            Tone::Warning => k.c.warning.icon,
            Tone::Error => k.c.danger.icon,
        };
        let id = n.id;
        let mut toast = Toast::new(format!("notice-{id}"), n.title.clone())
            .lead(icon(tone_icon(n.tone), 16.0).color(ink))
            .on_close(move |s: &mut App| s.notices.dismiss(id));
        if let Some(body) = &n.body {
            toast = toast.description(body.clone());
        }
        if let Some((label, action)) = &n.action {
            let action = action.clone();
            toast = toast.action(k, label, true, move |s: &mut App, tx| {
                s.notices.dismiss(id);
                run_action(s, &action, tx);
            });
        }
        region = region.toast(toast.build(k));
    }
    region.build(k)
}

fn run_action(s: &mut App, action: &NoticeAction, tx: &mut rune::Tx) {
    match action {
        NoticeAction::ReopenClosedTab => crate::tabs::reopen_closed(s, tx),
        NoticeAction::RevealPath(path) => crate::files::reveal(s, path),
    }
}
