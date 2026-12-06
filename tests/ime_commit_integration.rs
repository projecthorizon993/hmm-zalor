//! What `TextEdit` does with the IME events the vendored egui-winit sends on Linux when an input
//! method commits without a preedit (see vendor/egui-winit/PATCHES.md).

use eframe::egui;
use egui::{Event, ImeEvent, Key, Modifiers};

/// Types each frame's events into a focused single-line `TextEdit` and returns its text.
fn typed(frames: Vec<Vec<Event>>) -> String {
    let ctx = egui::Context::default();
    let id = egui::Id::new("field");
    let mut text = String::new();
    // The first frame only gives the field focus, so it sees the events of the next ones.
    for events in std::iter::once(Vec::new()).chain(frames) {
        let input = egui::RawInput {
            events,
            focused: true,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.add(egui::TextEdit::singleline(&mut text).id(id))
                    .request_focus();
            });
        });
    }
    text
}

fn letters(s: &str) -> Vec<Vec<Event>> {
    s.chars()
        .map(|c| vec![Event::Text(c.to_string())])
        .collect()
}

fn backspace() -> Event {
    Event::Key {
        key: Key::Backspace,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

#[test]
fn commit_is_dropped_when_no_composition_started() {
    let mut frames = letters("th");
    frames.push(vec![
        Event::Ime(ImeEvent::Commit("ư".to_string())),
        Event::Ime(ImeEvent::Disabled),
    ]);
    assert_eq!(typed(frames), "th");
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use egui_winit::winit::event::Ime;
    use raw_window_handle::{DisplayHandle, HandleError, HasDisplayHandle};

    struct NoDisplay;

    impl HasDisplayHandle for NoDisplay {
        fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
            Err(HandleError::Unavailable)
        }
    }

    /// The egui events the vendored egui-winit makes from one winit IME event.
    fn translated(ime: Ime) -> Vec<Event> {
        let ctx = egui::Context::default();
        let mut state =
            egui_winit::State::new(ctx, egui::ViewportId::ROOT, &NoDisplay, None, None, None);
        state.on_ime(&ime);
        std::mem::take(&mut state.egui_input_mut().events)
    }

    #[test]
    fn commit_without_preedit_is_inserted() {
        // `thwr` in Telex: the letters arrive as keys, then Backspace and a commit replace the vowel.
        let mut frames = letters("th");
        frames.push(translated(Ime::Commit("ư".to_string())));
        frames.push(vec![backspace()]);
        frames.push(translated(Ime::Commit("ử".to_string())));
        assert_eq!(typed(frames), "thử");
    }
}
