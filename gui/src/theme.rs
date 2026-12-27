//! The look: OpenCode's design language (`rune-theme-opencode`: tokens,
//! Inter + IBM Plex Mono) plus the few colours DBCrust adds on top — engine
//! hues, connection accents and environment tags. Views read colours from
//! the kit (`k.c.*`); the only literal hues live here.

use dbcrust_gui_core::DatabaseType;
use dbcrust_gui_core::gui_state::ThemeModeSetting;
use dbcrust_gui_core::launcher::EnvColor;
use rune::{Anim, Color, Spring, TextStyle, oklch};
use rune_kit::Kit;
use std::sync::OnceLock;

/// Light or dark for this frame: the saved mode, or the system's.
pub fn is_dark(mode: ThemeModeSetting, system_dark: bool) -> bool {
    match mode {
        ThemeModeSetting::System => system_dark,
        ThemeModeSetting::Light => false,
        ThemeModeSetting::Dark => true,
    }
}

/// The kit for one appearance: OpenCode's, with its motion tokens set to
/// none, so controls, overlays and hover/press feedback land at once (see
/// `motion`).
pub fn kit(dark: bool) -> &'static Kit {
    static KITS: OnceLock<[Kit; 2]> = OnceLock::new();
    let kits = KITS.get_or_init(|| {
        [false, true].map(|dark| {
            let mut kit = rune_theme_opencode::kit(dark).clone();
            kit.motion.control = Spring::NONE;
            kit.motion.overlay = Spring::NONE;
            kit.motion.disclosure = Spring::NONE;
            kit.motion.hover = Some((Anim::INSTANT, Anim::INSTANT));
            kit.motion.press = Some((Anim::INSTANT, Anim::INSTANT));
            kit
        })
    });
    &kits[usize::from(dark)]
}

/// The fonts every window loads: Inter and IBM Plex Mono.
pub const FONTS: &[&[u8]] = rune_theme_opencode::FONTS;
pub const FAMILIES: (&str, &str) = rune_theme_opencode::FAMILIES;

/// Type sizes the app uses beyond the kit's scale.
pub mod ty {
    use super::TextStyle;
    /// Large page titles (Connections, Settings).
    pub const PAGE_TITLE: TextStyle = TextStyle::new(20.0, 600.0).lh(26.0).tracking(-0.2);
    /// Section headings inside a page.
    pub const HEADING: TextStyle = TextStyle::new(14.0, 600.0).lh(20.0);
    /// Uppercase section labels (sidebar groups, form sections).
    pub const EYEBROW: TextStyle = TextStyle::new(11.0, 600.0).lh(14.0).tracking(0.4);
    /// Tiny monogram inside engine badges.
    pub const BADGE: TextStyle = TextStyle::new(9.5, 700.0).lh(10.0).tracking(0.1);
}

/// A colour that reads as `hue`, tuned for the appearance: soft fill and a
/// strong ink, for badges and chips.
#[derive(Clone, Copy, Debug)]
pub struct Tint {
    pub fill: Color,
    pub ink: Color,
    pub solid: Color,
}

pub fn tint(hue: f32, dark: bool) -> Tint {
    if dark {
        Tint {
            fill: oklch(0.34, 0.07, hue),
            ink: oklch(0.86, 0.11, hue),
            solid: oklch(0.70, 0.15, hue),
        }
    } else {
        Tint {
            fill: oklch(0.93, 0.045, hue),
            ink: oklch(0.42, 0.13, hue),
            solid: oklch(0.60, 0.16, hue),
        }
    }
}

/// A neutral tint for engines without a hue of their own.
pub fn neutral_tint(k: &Kit) -> Tint {
    Tint {
        fill: k.c.layer_02,
        ink: k.c.text_muted,
        solid: k.c.icon_muted,
    }
}

/// Each engine's monogram and hue (`None`: neutral).
pub fn engine_mark(db: &DatabaseType) -> (&'static str, Option<f32>) {
    use DatabaseType as D;
    match db {
        D::PostgreSQL => ("PG", Some(250.0)),
        D::MySQL => ("My", Some(215.0)),
        D::SQLite => ("SL", Some(200.0)),
        D::ClickHouse => ("CH", Some(95.0)),
        D::MongoDB => ("Mo", Some(150.0)),
        D::Elasticsearch => ("ES", Some(185.0)),
        D::WhiteDragon => ("WD", Some(300.0)),
        D::Redis => ("Rd", Some(25.0)),
        D::SqlServer => ("SQ", Some(10.0)),
        D::Redshift => ("RS", Some(275.0)),
        D::LibSql => ("Tu", Some(165.0)),
        D::InfluxDB => ("In", Some(285.0)),
        D::S3 => ("S3", Some(55.0)),
        D::DynamoDB => ("DD", Some(265.0)),
        D::CloudWatchLogs => ("CW", Some(340.0)),
        D::Parquet => ("Pq", Some(70.0)),
        D::CSV => ("CSV", Some(140.0)),
        D::JSON => ("JS", Some(80.0)),
        D::DuckDB => ("Dk", Some(90.0)),
        D::Oracle => ("Or", Some(30.0)),
        #[allow(unreachable_patterns)]
        _ => ("DB", None),
    }
}

/// The eight connection accents: one per live connection, in opening order,
/// so two open connections never look alike.
const ACCENT_HUES: [f32; 8] = [250.0, 150.0, 55.0, 300.0, 15.0, 195.0, 95.0, 330.0];

pub fn accent(slot: usize, dark: bool) -> Color {
    let hue = ACCENT_HUES[slot % ACCENT_HUES.len()];
    if dark {
        oklch(0.72, 0.15, hue)
    } else {
        oklch(0.58, 0.17, hue)
    }
}

/// The hue of an environment tag colour.
pub fn env_hue(color: EnvColor) -> Option<f32> {
    match color {
        EnvColor::Green => Some(150.0),
        EnvColor::Blue => Some(250.0),
        EnvColor::Amber => Some(75.0),
        EnvColor::Red => Some(25.0),
        EnvColor::Purple => Some(305.0),
        EnvColor::Gray => None,
    }
}

pub fn env_tint(color: EnvColor, k: &Kit) -> Tint {
    match env_hue(color) {
        Some(h) => tint(h, k.dark),
        None => neutral_tint(k),
    }
}

/// Colours DBCrust's own surfaces use, derived from the kit.
pub struct Surfaces {
    /// The window behind the sidebar and the framed panel.
    pub page: Color,
    /// The framed main panel.
    pub panel: Color,
    /// A raised card inside the panel.
    pub card: Color,
    /// Grid header and gutters.
    pub chrome: Color,
    /// Hairlines between regions.
    pub rule: Color,
    /// The statement Run would execute, in the editor.
    pub statement: Color,
    /// Selected row in lists and grids.
    pub selected: Color,
    /// NULL and empty markers in results.
    pub null_ink: Color,
}

pub fn surfaces(k: &Kit) -> Surfaces {
    let c = &k.c;
    Surfaces {
        page: c.page,
        panel: c.bg_base,
        card: c.layer_01,
        chrome: if k.dark { c.layer_01 } else { c.bg_deep },
        rule: c.border_weak,
        statement: k.alpha(c.text_accent, if k.dark { 0.12 } else { 0.08 }),
        selected: k.alpha(c.text_accent, if k.dark { 0.22 } else { 0.14 }),
        null_ink: c.text_faint,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_mode_follows_the_os_and_explicit_modes_win() {
        assert!(is_dark(ThemeModeSetting::System, true));
        assert!(!is_dark(ThemeModeSetting::System, false));
        assert!(is_dark(ThemeModeSetting::Dark, false));
        assert!(!is_dark(ThemeModeSetting::Light, true));
    }

    #[test]
    fn every_engine_has_a_short_monogram() {
        for db in DatabaseType::supported_types() {
            let (mark, _) = engine_mark(&db);
            assert!((1..=3).contains(&mark.len()), "{db:?}: {mark}");
        }
    }
}
