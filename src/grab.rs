//! Sends system shortcuts such as Alt+Tab and the Windows key to the remote computer.

#[cfg(target_os = "linux")]
pub use linux::Grabber;
#[cfg(not(target_os = "linux"))]
pub use other::Grabber;

#[cfg(target_os = "linux")]
mod linux {
    use slint::winit_030::winit::raw_window_handle::{
        HasDisplayHandle as _, HasWindowHandle as _, RawDisplayHandle, RawWindowHandle,
    };
    use slint::winit_030::winit::window::Window;
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::{wl_registry, wl_seat, wl_surface};
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy as _, QueueHandle, delegate_noop};
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Manager,
        zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1 as Inhibitor,
    };

    /// Owns the grab of one window. Must be dropped before that window.
    #[expect(clippy::large_enum_variant, reason = "there is only one at a time")]
    pub enum Grabber {
        Wayland(Box<Wayland>),
        X11(X11),
        Unsupported,
    }

    impl Grabber {
        pub fn new(window: &Window) -> Self {
            let (Ok(display), Ok(handle)) = (window.display_handle(), window.window_handle()) else {
                return Self::Unsupported;
            };
            let grabber = match (display.as_raw(), handle.as_raw()) {
                (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(window)) => {
                    Wayland::new(display.display.as_ptr(), window.surface.as_ptr())
                        .map(|wayland| Self::Wayland(Box::new(wayland)))
                }
                (RawDisplayHandle::Xlib(display), RawWindowHandle::Xlib(window)) => {
                    display.display.and_then(|display| {
                        let xlib = x11_dl::xlib::Xlib::open().ok()?;
                        Some(Self::X11(X11 {
                            xlib,
                            display: display.as_ptr().cast(),
                            window: window.window,
                            active: false,
                        }))
                    })
                }
                _ => None,
            };
            grabber.unwrap_or(Self::Unsupported)
        }

        pub fn set(&mut self, active: bool) {
            match self {
                Self::Wayland(wayland) => wayland.set(active),
                Self::X11(x11) => x11.set(active),
                Self::Unsupported => {}
            }
        }
    }

    pub struct Wayland {
        connection: Connection,
        queue: EventQueue<Sink>,
        manager: Manager,
        seat: wl_seat::WlSeat,
        surface: wl_surface::WlSurface,
        inhibitor: Option<Inhibitor>,
    }

    /// Ignores every event: the compositor decides by itself when the grab applies.
    struct Sink;

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Sink {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    delegate_noop!(Sink: Manager);
    delegate_noop!(Sink: ignore Inhibitor);
    delegate_noop!(Sink: ignore wl_seat::WlSeat);

    impl Wayland {
        fn new(display: *mut std::ffi::c_void, surface: *mut std::ffi::c_void) -> Option<Self> {
            // SAFETY: both pointers come from the live window that owns this grabber.
            let backend = unsafe { wayland_backend::client::Backend::from_foreign_display(display.cast()) };
            let connection = Connection::from_backend(backend);
            let (globals, queue) = registry_queue_init::<Sink>(&connection).ok()?;
            let handle = queue.handle();
            let manager = globals.bind(&handle, 1..=1, ()).ok()?;
            let seat = globals.bind(&handle, 1..=1, ()).ok()?;
            // SAFETY: as above; the surface outlives the grabber.
            let id = unsafe {
                wayland_backend::client::ObjectId::from_ptr(
                    wl_surface::WlSurface::interface(),
                    surface.cast(),
                )
            }
            .ok()?;
            let surface = wl_surface::WlSurface::from_id(&connection, id).ok()?;
            Some(Self { connection, queue, manager, seat, surface, inhibitor: None })
        }

        fn set(&mut self, active: bool) {
            if active == self.inhibitor.is_some() {
                return;
            }
            if active {
                let handle = self.queue.handle();
                let inhibitor = self.manager.inhibit_shortcuts(&self.surface, &self.seat, &handle, ());
                self.inhibitor = Some(inhibitor);
            } else if let Some(inhibitor) = self.inhibitor.take() {
                inhibitor.destroy();
            }
            let _ = self.queue.dispatch_pending(&mut Sink);
            let _ = self.connection.flush();
        }
    }

    impl Drop for Wayland {
        fn drop(&mut self) {
            self.set(false);
            self.manager.destroy();
            let _ = self.connection.flush();
        }
    }

    pub struct X11 {
        xlib: x11_dl::xlib::Xlib,
        display: *mut x11_dl::xlib::Display,
        window: x11_dl::xlib::Window,
        active: bool,
    }

    impl X11 {
        fn set(&mut self, active: bool) {
            use x11_dl::xlib::{CurrentTime, GrabModeAsync, GrabSuccess, True};
            if active == self.active {
                return;
            }
            // SAFETY: the display and window belong to the live window that owns this grabber.
            unsafe {
                if active {
                    let result = (self.xlib.XGrabKeyboard)(
                        self.display,
                        self.window,
                        True,
                        GrabModeAsync,
                        GrabModeAsync,
                        CurrentTime,
                    );
                    self.active = result == GrabSuccess;
                } else {
                    (self.xlib.XUngrabKeyboard)(self.display, CurrentTime);
                    self.active = false;
                }
                (self.xlib.XFlush)(self.display);
            }
        }
    }

    impl Drop for X11 {
        fn drop(&mut self) {
            self.set(false);
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod other {
    use slint::winit_030::winit::window::Window;

    /// System shortcuts stay on the local computer on this platform.
    pub struct Grabber;

    impl Grabber {
        pub fn new(_: &Window) -> Self {
            Self
        }

        pub fn set(&mut self, _: bool) {}
    }
}
