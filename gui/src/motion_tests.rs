//! Switching tabs, pages and results is instant: during no frame of a switch
//! do the old and the new content both show. Menus close at once, the
//! palette and dialogs enter with a very short fade and leave at once, the
//! sidebar moves once, and Reduce Motion is respected.

use crate::app::App;
use crate::test_util::{rect_of, scene_runtime};
use rune::{ElementInfo, Key, KeyEvent, Runtime};

const DT: f64 = 1.0 / 60.0;

fn components(e: &ElementInfo) -> impl Iterator<Item = &str> {
    e.path.split('/')
}

/// Painting something: a live or leaving element with area and opacity.
fn inked(e: &ElementInfo) -> bool {
    !e.virtual_extent && e.rect[2] * e.rect[3] > 0.0 && e.opacity * e.layer_opacity > 0.001
}

/// Every visible element on `root` (a path component), exiting ones included.
fn ink_of(rt: &Runtime<App>, root: &str) -> Vec<String> {
    rt.elements()
        .iter()
        .filter(|e| inked(e) && components(e).any(|c| c == root))
        .map(|e| {
            format!(
                "{} (opacity {:.2}, exiting {})",
                e.path, e.opacity, e.exiting
            )
        })
        .collect()
}

fn live_root_opacity(rt: &Runtime<App>, root: &str) -> Option<f32> {
    rt.elements()
        .iter()
        .find(|e| !e.exiting && e.key.as_deref() == Some(root))
        .map(|e| e.opacity * e.layer_opacity)
}

fn press_at(rt: &mut Runtime<App>, x: f32, y: f32) {
    rt.pointer_move(x, y);
    rt.frame(DT);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    // The press runs between frames: this is the first frame after it.
    rt.frame(DT);
}

fn key(rt: &mut Runtime<App>, key: Key) {
    rt.key(KeyEvent {
        key,
        mods: Default::default(),
    });
}

fn centre(rect: [f32; 4]) -> (f32, f32) {
    (rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0)
}

/// Step 30 frames; after each one, `old` has no ink and `new` is whole.
fn assert_only_destination(rt: &mut Runtime<App>, old: &str, gone: &[&str], new: &str) {
    for step in 0..=30 {
        if step > 0 {
            rt.frame(DT);
        }
        let mut ghosts = ink_of(rt, old);
        for extra in gone {
            ghosts.extend(ink_of(rt, extra));
        }
        assert!(
            ghosts.is_empty(),
            "frame {step} after the switch still paints {} elements of {old} or the palette, \
             e.g. {:#?}",
            ghosts.len(),
            &ghosts[..ghosts.len().min(4)]
        );
        let opacity = live_root_opacity(rt, new);
        assert!(
            opacity.is_some_and(|o| (o - 1.0).abs() < 0.001),
            "frame {step}: {new} is {opacity:?}, wanted whole"
        );
    }
}

#[test]
fn a_tab_press_shows_only_the_new_tab_from_the_first_frame() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    let old_tab = rt.state.active_tab;
    let new_tab = rt
        .state
        .tabs
        .iter()
        .map(|t| t.id)
        .find(|id| *id != old_tab && rt.state.query(*id).is_some())
        .expect("the scene has a second query tab");
    let old = format!("query-{}", old_tab.as_u64());
    let new = format!("query-{}", new_tab.as_u64());
    assert!(ink_of(&rt, &old).len() > 10, "the old tab shows before");

    let (x, y) = centre(rect_of(&rt, &format!("tab-{}", new_tab.as_u64())));
    press_at(&mut rt, x, y);
    assert_eq!(rt.state.active_tab, new_tab, "the press activated the tab");
    assert_only_destination(&mut rt, &old, &[], &new);
}

#[test]
fn opening_a_table_from_the_palette_shows_only_the_table() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    let old_tab = rt.state.active_tab;
    let old = format!("query-{}", old_tab.as_u64());
    rt.update(|s, _| crate::palette::open(s, crate::palette::Mode::All));
    rt.frame(DT);
    for c in "orders".chars() {
        key(&mut rt, Key::Text(c.to_string()));
        rt.frame(DT);
    }
    for _ in 0..30 {
        rt.frame(DT);
    }
    key(&mut rt, Key::Enter);
    // The first frame after Enter.
    rt.frame(DT);
    assert_ne!(rt.state.active_tab, old_tab, "Enter opened the table");
    let new = format!("inspector-{}", rt.state.active_tab.as_u64());
    assert_only_destination(&mut rt, &old, &["palette-layer", "palette-scrim"], &new);
}

/// What the overlay layer paints right now (anything above the window).
fn overlay_ink(rt: &Runtime<App>) -> Vec<String> {
    rt.elements()
        .iter()
        .filter(|e| {
            inked(e) && {
                let mut parts = components(e);
                parts.next() == Some("kit-root") && parts.next().is_some_and(|c| c != "shell")
            }
        })
        .map(|e| format!("{} ({:.2})", e.path, e.opacity))
        .collect()
}

/// An input-caused commit, as a press or a key makes.
fn animated(rt: &mut Runtime<App>, f: impl FnOnce(&mut App, &mut rune::Tx) + 'static) {
    rt.update(move |s, tx| {
        tx.animated();
        f(s, tx);
    });
    rt.frame(DT);
}

fn tab_ids(rt: &Runtime<App>) -> Vec<dbcrust_gui_core::TabId> {
    rt.state.tabs.iter().map(|t| t.id).collect()
}

#[test]
fn going_back_and_forth_quickly_never_mixes_two_tabs() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    let a = rt.state.active_tab;
    let b = tab_ids(&rt).into_iter().find(|t| *t != a).unwrap();
    animated(&mut rt, move |s, _| crate::tabs::activate(s, b));
    rt.frame(DT);
    animated(&mut rt, move |s, _| crate::tabs::activate(s, a));
    for step in 0..=20 {
        if step > 0 {
            rt.frame(DT);
        }
        let ghosts = ink_of(&rt, &format!("query-{}", b.as_u64()));
        assert!(
            ghosts.is_empty(),
            "frame {step}: {} elements of the tab left",
            ghosts.len()
        );
        assert_eq!(
            live_root_opacity(&rt, &format!("query-{}", a.as_u64())),
            Some(1.0)
        );
    }
}

#[test]
fn closing_the_front_tab_shows_the_next_one_alone() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    let a = rt.state.active_tab;
    animated(&mut rt, move |s, tx| crate::tabs::close(s, a, tx));
    let front = rt.state.active_tab;
    assert_ne!(front, a);
    let old = format!("query-{}", a.as_u64());
    let new = format!("query-{}", front.as_u64());
    assert_only_destination(&mut rt, &old, &[], &new);
    assert!(
        rt.elements()
            .iter()
            .all(|e| !e.path.contains(&format!("tab-{}", a.as_u64())) || !inked(e)),
        "the closed tab's label left the strip at once"
    );
}

#[test]
fn settings_and_home_replace_the_page_at_once() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    let query = format!("query-{}", rt.state.active_tab.as_u64());
    animated(&mut rt, |s, _| crate::tabs::open_settings(s, None));
    assert_only_destination(&mut rt, &query, &[], "settings");
    animated(&mut rt, |s, _| crate::tabs::show_home(s));
    assert_only_destination(&mut rt, "settings", &[], "home");
}

#[test]
fn a_menu_opens_and_closes_in_one_frame() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    let id = format!("more:{}", rt.state.active_tab.as_u64());
    assert!(overlay_ink(&rt).is_empty(), "{:?}", overlay_ink(&rt));
    animated(&mut rt, move |s, _| s.toggle_menu(&id));
    assert!(
        !overlay_ink(&rt).is_empty(),
        "the menu shows on the first frame"
    );
    assert!(
        overlay_ink(&rt).iter().all(|p| p.ends_with("(1.00)")),
        "and whole: {:?}",
        overlay_ink(&rt)
    );
    key(&mut rt, Key::Escape);
    rt.frame(DT);
    assert_eq!(
        rt.state.menu.as_ref().map(|m| &m.id),
        None,
        "Escape closed it"
    );
    assert!(
        overlay_ink(&rt).is_empty(),
        "no fading menu on the first frame after: {:?}",
        overlay_ink(&rt)
    );
}

#[test]
fn the_palette_fades_in_very_briefly_and_leaves_at_once() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    animated(&mut rt, |s, _| {
        crate::palette::open(s, crate::palette::Mode::All)
    });
    let scrim = live_root_opacity(&rt, "palette-scrim");
    assert_eq!(scrim, Some(1.0), "the scrim is there at once");
    for _ in 0..8 {
        rt.frame(DT);
    }
    assert_eq!(
        live_root_opacity(&rt, "palette-layer"),
        Some(1.0),
        "the palette is whole after 130 ms"
    );
    key(&mut rt, Key::Escape);
    rt.frame(DT);
    assert!(rt.state.palette.is_none());
    assert!(
        ink_of(&rt, "palette-layer").is_empty() && ink_of(&rt, "palette-scrim").is_empty(),
        "no palette or scrim after Escape: {:?}",
        overlay_ink(&rt)
    );
}

#[test]
fn a_dialog_fades_in_briefly_and_leaves_at_once() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    animated(&mut rt, |s, _| {
        s.dialog = Some(crate::dialogs::Dialog::About)
    });
    assert!(live_root_opacity(&rt, "about-scrim").is_some_and(|o| o > 0.99));
    for _ in 0..8 {
        rt.frame(DT);
    }
    assert_eq!(live_root_opacity(&rt, "about-layer"), Some(1.0));
    animated(&mut rt, |s, _| s.dialog = None);
    assert!(
        overlay_ink(&rt).is_empty(),
        "nothing of the dialog stays: {:?}",
        overlay_ink(&rt)
    );
}

fn main_left(rt: &Runtime<App>) -> f32 {
    rect_of(rt, "main")[0]
}

#[test]
fn the_sidebar_moves_once_and_settles() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    let open = main_left(&rt);
    animated(&mut rt, |s, tx| {
        crate::commands::run(s, crate::commands::Command::ToggleSidebar, tx)
    });
    let mut xs = vec![main_left(&rt)];
    for _ in 0..60 {
        rt.frame(DT);
        xs.push(main_left(&rt));
    }
    let closed = *xs.last().unwrap();
    assert!(
        closed < open - 100.0,
        "the panel took the sidebar's room: {open} → {closed}"
    );
    assert!(
        xs.iter().any(|x| *x < open - 1.0 && *x > closed + 1.0),
        "it moved through places in between, not in one jump: {xs:?}"
    );
    assert!(
        xs.windows(2).all(|w| w[1] <= w[0] + 0.01),
        "and only one way: {xs:?}"
    );
    let settled_at = xs.iter().position(|x| (*x - closed).abs() < 0.5).unwrap();
    assert!(
        settled_at <= 20,
        "within a third of a second, took {settled_at} frames"
    );
}

#[test]
fn reduce_motion_lands_everything_on_the_first_frame() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    rt.set_system_reduced_motion(true);
    rt.frame(DT);
    assert!(rt.reduced_motion());
    let open = main_left(&rt);
    animated(&mut rt, |s, tx| {
        crate::commands::run(s, crate::commands::Command::ToggleSidebar, tx)
    });
    let first = main_left(&rt);
    assert!(
        first < open - 100.0,
        "the sidebar is already gone: {open} → {first}"
    );
    // Overlays are whole at once too.
    animated(&mut rt, |s, _| {
        crate::palette::open(s, crate::palette::Mode::All)
    });
    assert_eq!(live_root_opacity(&rt, "palette-layer"), Some(1.0));
    animated(&mut rt, |s, _| s.palette = None);
    assert!(ink_of(&rt, "palette-layer").is_empty());
}

/// Every fill and text colour on screen, by element.
fn colours(rt: &Runtime<App>) -> Vec<String> {
    rt.elements()
        .iter()
        .filter(|e| !e.exiting)
        .map(|e| format!("{} {:?} {:?}", e.path, e.effective_fill, e.text_color))
        .collect()
}

#[test]
fn colours_follow_a_theme_change_on_the_first_frame() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    let before = colours(&rt);
    animated(&mut rt, crate::lifecycle::toggle_theme);
    let first = colours(&rt);
    for _ in 0..30 {
        rt.frame(DT);
    }
    let settled = colours(&rt);
    assert_ne!(before, settled, "the theme changed");
    assert_eq!(first, settled, "no colour needed more frames to arrive");
}

/// Switching between query tabs back and forth: at every frame of each
/// switch the old tab paints nothing, the new one is whole, and nothing is
/// left leaving or flying from one place to another (an animation that would
/// outlast the switch).
#[test]
fn switching_between_tabs_leaves_no_animation_behind() {
    let mut rt = scene_runtime("query", (1440.0, 900.0), 1.0, true);
    let a = rt.state.active_tab;
    let b = tab_ids(&rt)
        .into_iter()
        .find(|t| *t != a && rt.state.query(*t).is_some())
        .expect("a second query tab");
    for (from, to) in [(a, b), (b, a), (a, b)] {
        animated(&mut rt, move |s, _| crate::tabs::activate(s, to));
        let old = format!("query-{}", from.as_u64());
        let new = format!("query-{}", to.as_u64());
        for step in 0..=6 {
            if step > 0 {
                rt.frame(DT);
            }
            let ghosts = ink_of(&rt, &old);
            assert!(
                ghosts.is_empty(),
                "frame {step}: {:#?}",
                &ghosts[..ghosts.len().min(3)]
            );
            assert_eq!(live_root_opacity(&rt, &new), Some(1.0), "frame {step}");
            let moving: Vec<String> = rt
                .elements()
                .iter()
                .filter(|e| (e.exiting || e.flying) && inked(e))
                .map(|e| e.path.clone())
                .collect();
            assert!(moving.is_empty(), "frame {step}: still moving {moving:#?}");
        }
    }
}
