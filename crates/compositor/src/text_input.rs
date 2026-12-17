//! Wayland's `text-input-v3`, through which the compositor gives an app text
//! that no key gives. An app enables it while one of its text fields has the
//! keyboard. Smithay's own takes an app's requests only while an input
//! method is connected, and the desktop has none.
//!
//! Chromium needs it only before version 160, which takes a character past
//! U+FFFF from a key too.

use crate::{Focus, State, surface_of};
use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::{
    zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
    zwp_text_input_v3::{self, ZwpTextInputV3},
};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};

/// One app's text input.
struct TextInput {
    object: ZwpTextInputV3,
    /// How many times the app has committed what it asked for, which tells
    /// it which of its states a text is for.
    commits: u32,
    /// Whether the app asked for text, or for none, since its last commit.
    asked: Option<bool>,
    /// Whether the app takes text now.
    enabled: bool,
}

/// The text inputs of every app. Those of the app whose surface has the
/// keyboard have entered that surface.
#[derive(Default)]
pub struct TextInputs(Vec<TextInput>);

impl TextInputs {
    /// Offers `text-input-v3` to each client of `display`.
    pub fn new(display: &DisplayHandle) -> Self {
        display.create_global::<State, ZwpTextInputManagerV3, _>(1, ());
        Self::default()
    }

    /// The text inputs of the app whose surface is `surface`.
    fn of(&mut self, surface: &WlSurface) -> impl Iterator<Item = &mut TextInput> {
        let surface = surface.id();
        (self.0.iter_mut()).filter(move |input| input.object.id().same_client_as(&surface))
    }

    /// `surface` got the keyboard.
    pub fn enter(&mut self, surface: &WlSurface) {
        for input in self.of(surface) {
            input.object.enter(surface);
        }
    }

    /// `surface` lost the keyboard, and its app takes no text until it asks
    /// again.
    pub fn leave(&mut self, surface: &WlSurface) {
        for input in self.of(surface) {
            (input.asked, input.enabled) = (None, false);
            input.object.leave(surface);
        }
    }

    /// Whether the app whose surface is `surface` takes text now.
    pub fn takes(&self, surface: &WlSurface) -> bool {
        let surface = surface.id();
        (self.0.iter()).any(|input| input.enabled && input.object.id().same_client_as(&surface))
    }

    /// Gives `text` to the app whose surface is `surface`, which has the
    /// keyboard, and returns whether the app takes text now.
    pub fn give(&mut self, surface: &WlSurface, text: &str) -> bool {
        let Some(input) = self.of(surface).find(|input| input.enabled) else {
            return false;
        };
        input.object.commit_string(Some(text.to_owned()));
        input.object.done(input.commits);
        true
    }
}

impl State {
    /// The surface that has the keyboard, if it is one of `input`'s app.
    fn entered(&self, input: &ZwpTextInputV3) -> Option<WlSurface> {
        let Focus(window) = self.keyboard.current_focus()?;
        surface_of(&window).filter(|surface| surface.id().same_client_as(&input.id()))
    }
}

impl GlobalDispatch<ZwpTextInputManagerV3, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        manager: New<ZwpTextInputManagerV3>,
        (): &(),
        data: &mut DataInit<'_, Self>,
    ) {
        data.init(manager, ());
    }
}

impl Dispatch<ZwpTextInputManagerV3, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwpTextInputManagerV3,
        request: zwp_text_input_manager_v3::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<'_, Self>,
    ) {
        // The compositor has one seat, so the app needn't say which.
        if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = request {
            let object = data.init(id, ());
            if let Some(surface) = state.entered(&object) {
                object.enter(&surface);
            }
            state.text_inputs.0.push(TextInput {
                object,
                commits: 0,
                asked: None,
                enabled: false,
            });
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        object: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let entered = state.entered(object).is_some();
        let mut inputs = state.text_inputs.0.iter_mut();
        let Some(input) = inputs.find(|input| input.object == *object) else {
            return;
        };
        match request {
            // An app can ask before it hears that it lost the keyboard, which
            // counts for nothing.
            zwp_text_input_v3::Request::Enable if entered => input.asked = Some(true),
            zwp_text_input_v3::Request::Disable if entered => input.asked = Some(false),
            zwp_text_input_v3::Request::Commit => {
                input.commits = input.commits.wrapping_add(1);
                input.enabled = input.asked.take().unwrap_or(input.enabled);
            }
            // What the rest say, such as the text around the cursor, is for
            // an input method.
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, object: &ZwpTextInputV3, (): &()) {
        state.text_inputs.0.retain(|input| input.object != *object);
    }
}
