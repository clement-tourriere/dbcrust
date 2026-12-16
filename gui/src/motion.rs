//! How the window moves: almost never.
//!
//! Switching tabs, pages and results changes what the window shows, and the
//! old and the new content must not be on screen together, so content and
//! chrome change at once. Menus open and close at once. The palette and the
//! dialogs fade in over a very short time to show that they are modal, and
//! leave at once, so a command can show its destination in the same frame.
//! The sidebar moves once, as a unit (see `shell`). Colours, hover and press
//! land at once too (`theme::kit`). Reduce Motion removes the remaining
//! entrance.

use rune::{Anim, Curve, Easing, El, Spring, Transition};

/// How long the palette and the dialogs take to appear.
const ENTRANCE: f32 = 0.10;

/// Everything inside `e` changes at once: the elements it gains or loses,
/// layout, opacity and transforms. `e` itself neither enters nor leaves
/// with a transition either.
pub fn instant(e: El) -> El {
    e.instant_changes()
        .motion(Spring::NONE)
        .transition(Transition::none())
}

/// A modal surface: a short fade in, gone at once on dismissal, and nothing
/// inside it animates.
pub fn entrance(e: El, reduced: bool) -> El {
    if reduced {
        return instant(e);
    }
    e.instant_changes()
        .motion(Spring::NONE)
        .transition(Transition::opacity())
        .transition_motion(Curve::tween(ENTRANCE, Easing::EASE_OUT), Anim::INSTANT)
}

/// The keys of the layers that may fade in: the palette and the dialogs of
/// `dialogs.rs` (Kit dialogs key their container `{key}-layer`).
const MODAL_LAYERS: &[&str] = &[
    "palette-layer",
    "confirm-layer",
    "first-close-layer",
    "save-session-layer",
    "save-query-layer",
    "open-database-layer",
    "about-layer",
    "vault-layer",
    "docker-details-layer",
    "discard-saved-query-layer",
    "secrets-unlock-layer",
];

/// The overlay layer as the window mounts it: every layer root lands at
/// once, except the frontmost modal surface, which fades in.
pub fn layers(layer: Vec<El>, reduced: bool) -> Vec<El> {
    let modal = |e: &El| e.key_ref().is_some_and(|k| MODAL_LAYERS.contains(&k));
    let frontmost = layer.iter().rposition(modal);
    layer
        .into_iter()
        .enumerate()
        .map(|(i, e)| {
            if Some(i) == frontmost {
                entrance(e, reduced)
            } else {
                instant(e)
            }
        })
        .collect()
}
