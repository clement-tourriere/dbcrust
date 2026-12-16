//! Helpers for the headless view tests (editor hit area, motion): a runtime on
//! one of the demo scenes and element lookups by key.

use crate::app::{self, App};
use rune::text::TextSystem;
use rune::{Env, Runtime};
use std::sync::Arc;

/// A runtime on the named demo scene.
pub(crate) fn scene_runtime(name: &str, size: (f32, f32), scale: f32, dark: bool) -> Runtime<App> {
    let mut state = App::demo();
    let (_, build) = crate::scenes::SCENES
        .iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("no scene named {name}"));
    build(&mut state);
    let mut text = TextSystem::new(crate::theme::FONTS, crate::theme::FAMILIES);
    text.set_respect_user_font_smoothing(false);
    let mut rt = Runtime::with_text(
        state,
        crate::shell::view,
        size,
        Env {
            system_dark: dark,
            scale,
        },
        text,
    );
    rt.poll = Some(app::poll);
    rt.state.tasks.set_waker(Arc::new(|| {}));
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    rt
}

/// The window rectangle `[x, y, w, h]` of the live element keyed `key`.
pub(crate) fn rect_of(rt: &Runtime<App>, key: &str) -> [f32; 4] {
    rt.elements()
        .into_iter()
        .find(|e| !e.exiting && e.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("no live element keyed {key}"))
        .rect
}
