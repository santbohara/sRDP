//! Draws a window in full after its size changed.
//!
//! On Wayland, softbuffer keeps the age of a buffer when it resizes it. The renderer then trusts
//! pixels that no longer exist and only draws what changed, which leaves gaps.

use std::cell::Cell;

use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor as _};

/// `touch` must change something that covers the whole window.
pub fn after_resize(window: &slint::Window, touch: impl Fn() + 'static) {
    let drawn = Cell::new(window.size());
    window.on_winit_window_event(move |window, event| {
        if matches!(event, WindowEvent::RedrawRequested) && drawn.replace(window.size()) != window.size() {
            touch();
        }
        EventResult::Propagate
    });
}
