//! The remote desktop window.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use ironrdp_client::rdp::RdpInputEvent;
use slint::platform::PointerEventButton;
use slint::winit_030::winit::dpi::PhysicalPosition;
use slint::winit_030::winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use slint::winit_030::winit::event_loop::ActiveEventLoop;
use slint::winit_030::winit::keyboard::PhysicalKey;
use slint::winit_030::winit::monitor::MonitorHandle;
use slint::winit_030::winit::window::{
    Cursor, CursorIcon, CustomCursor, Fullscreen, WindowAttributes, WindowId,
};
use slint::winit_030::{CustomApplicationHandler, EventResult, WinitWindowAccessor as _, winit};
use slint::{CloseRequestResponse, ComponentHandle as _, Image, Model as _, Timer, TimerMode, VecModel};

use crate::app::{see_monitors, set_frame_theme};
use crate::engine::{Engine, Pointer};
use crate::frame::{Placement, tile_rects};
use crate::grab::Grabber;
use crate::input::{Input, Shortcut};
use crate::profile::Profile;
use crate::{Appearance, SessionWindow, Theme, Tile, repaint};

/// Wait until resizing pauses before asking the server for a new size.
const RESIZE_DELAY: Duration = Duration::from_millis(250);
/// The window reports its new state in steps, so look at it when they are over.
const SETTLE_DELAY: Duration = Duration::from_millis(100);
const BAR_HIDE_DELAY: Duration = Duration::from_millis(500);
/// How close to the top the mouse brings in the bar of a window, in logical pixels. The mouse doesn't
/// stop there as it does at the edge of the screen, so it takes more than one.
const BAR_REACH: f32 = 6.0;
const RETRY_DELAY: Duration = Duration::from_millis(8);

thread_local! {
    static CURRENT: RefCell<Option<Rc<Session>>> = const { RefCell::new(None) };
    /// The monitor for the window about to be created.
    static OPEN_ON: RefCell<Option<MonitorHandle>> = const { RefCell::new(None) };
}

/// Slint can only ask for full screen on any monitor, so add which one when a window is created.
pub fn choose_monitor(attributes: WindowAttributes) -> WindowAttributes {
    match OPEN_ON.take() {
        Some(monitor) => attributes.with_fullscreen(Some(Fullscreen::Borderless(Some(monitor)))),
        None => attributes,
    }
}

fn current() -> Option<Rc<Session>> {
    CURRENT.with_borrow(Clone::clone)
}

pub struct Session {
    window: SessionWindow,
    engine: Rc<Engine>,
    options: Options,
    tiles: Rc<VecModel<Tile>>,
    generation: Cell<u64>,
    desktop: Cell<(u32, u32)>,
    size: Cell<(u32, u32)>,
    /// Physical pixels per logical pixel on the current monitor.
    scale: Cell<f64>,
    /// The scale in percent that the server knows about.
    server_scale: Cell<u32>,
    placement: Cell<Placement>,
    input: RefCell<Input>,
    // Declared after the window's users; released in `close` before the window goes away.
    grabber: RefCell<Option<Grabber>>,
    focused: Cell<bool>,
    cursor: RefCell<RemoteCursor>,
    mouse: Cell<PhysicalPosition<f64>>,
    /// Who gets the mouse until all buttons are up: the session, or the connection bar.
    pressed: Cell<Pressed>,
    over_bar: Cell<bool>,
    bar_wanted: Cell<bool>,
    /// How the window was last seen, once it was on the screen.
    shape: Cell<Option<Shape>>,
    timers: Timers,
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Normal,
    Maximized,
    FullScreen,
}

struct Options {
    fit: bool,
    bar: bool,
    keys: i64,
}

#[derive(Default)]
struct Timers {
    settle: Timer,
    resize: Timer,
    bar: Timer,
    retry: Timer,
}

#[derive(Clone, Copy, PartialEq)]
enum Pressed {
    Nothing,
    Session(u32),
    Bar(u32),
}

#[derive(Default)]
struct RemoteCursor {
    waiting: Option<Pointer>,
    shown: Option<Cursor>,
    hidden: bool,
}

impl Session {
    /// Opens the window, in full screen on `monitor` if given. `server_scale` is what the server was
    /// told. `on_close` runs when the user asks to leave the session.
    pub fn open(
        engine: Rc<Engine>,
        profile: &Profile,
        computer: &str,
        monitor: Option<MonitorHandle>,
        server_scale: u32,
        on_close: impl Fn() + Clone + 'static,
    ) -> Result<Rc<Self>, slint::PlatformError> {
        OPEN_ON.set(monitor.filter(|_| profile.full_screen()));
        let window = SessionWindow::new()?;
        repaint::after_resize(window.window(), {
            let window = window.as_weak();
            move || {
                if let Some(window) = window.upgrade() {
                    window.set_repaint(!window.get_repaint());
                }
            }
        });
        let tiles = Rc::new(VecModel::default());
        // The window has its attributes by now, so this must not reach the next one.
        OPEN_ON.take();
        window.set_tiles(Rc::clone(&tiles).into());
        window.set_computer(computer.into());
        window.set_bar_pinned(profile.flag("pinconnectionbar"));

        let full_screen = profile.full_screen();
        let size = profile.window_size().unwrap_or((1280, 720));
        window.window().set_size(slint::PhysicalSize::new(size.0, size.1));
        window.window().set_fullscreen(full_screen);

        let session = Rc::new(Self {
            input: RefCell::new(Input::new(engine.input.clone())),
            engine,
            options: Options {
                fit: profile.flag("dynamic resolution"),
                bar: profile.flag("displayconnectionbar"),
                keys: profile.int("keyboardhook"),
            },
            tiles,
            generation: Cell::new(0),
            desktop: Cell::new((0, 0)),
            size: Cell::new(size),
            scale: Cell::new(f64::from(window.window().scale_factor())),
            server_scale: Cell::new(server_scale),
            placement: Cell::new(Placement { x: 0.0, y: 0.0, scale: 1.0 }),
            grabber: RefCell::new(None),
            focused: Cell::new(false),
            cursor: RefCell::default(),
            mouse: Cell::new(PhysicalPosition::new(-1.0, -1.0)),
            pressed: Cell::new(Pressed::Nothing),
            over_bar: Cell::new(false),
            bar_wanted: Cell::new(false),
            shape: Cell::new(None),
            timers: Timers::default(),
            window,
        });

        session.window.on_disconnect(on_close.clone());
        session.window.window().on_close_requested(move || {
            on_close();
            CloseRequestResponse::KeepWindowShown
        });
        session.on_window(SessionWindow::on_minimize, |session| {
            // Not through Slint: Wayland never tells that a window is back, so Slint would take it as
            // minimized forever, ignore the next request, and stop noticing that it gets maximized.
            session.window.window().with_winit_window(|window| window.set_minimized(true));
        });
        session.on_window(SessionWindow::on_toggle_full_screen, Self::toggle_full_screen);

        CURRENT.set(Some(Rc::clone(&session)));
        session.draw();
        session.show_bar_briefly();
        session.window.show()?;
        Ok(session)
    }

    fn on_window(self: &Rc<Self>, register: fn(&SessionWindow, Box<dyn FnMut()>), action: fn(&Self)) {
        let weak = Rc::downgrade(self);
        register(&self.window, Box::new(move || with(&weak, action)));
    }

    pub fn close(&self) {
        // The grab refers to the native window, so it has to go first.
        self.grabber.take();
        CURRENT.set(None);
        let _ = self.window.hide();
    }

    /// The name of the monitor the window is on.
    pub fn monitor(&self) -> Option<String> {
        self.window.window().with_winit_window(|window| window.current_monitor()?.name()).flatten()
    }

    pub fn is_pinned(&self) -> bool {
        self.window.get_bar_pinned()
    }

    pub fn apply_appearance(&self, appearance: Appearance) {
        self.window.global::<Theme>().invoke_apply(appearance);
        set_frame_theme(&self.window, appearance, |window| window.global::<Theme>().get_dark());
    }

    pub fn set_notice(&self, text: &str) {
        self.window.set_notice(text.into());
    }

    pub fn set_pointer(&self, pointer: Pointer) {
        self.cursor.borrow_mut().waiting = Some(pointer);
    }

    /// Shows new picture data.
    pub fn draw(&self) {
        let (changed, resized) = {
            let mut frame = self.engine.lock_frame();
            let resized = frame.generation() != self.generation.replace(frame.generation());
            self.desktop.set(frame.size());
            (frame.take_dirty(), resized)
        };
        if resized {
            let images = changed.into_iter().map(|(_, pixels)| Image::from_rgb8(pixels));
            let tiles: Vec<Tile> = images.map(|source| Tile { source, ..Default::default() }).collect();
            self.tiles.set_vec(tiles);
            self.lay_out();
        } else {
            for (index, pixels) in changed {
                if let Some(mut tile) = self.tiles.row_data(index) {
                    tile.source = Image::from_rgb8(pixels);
                    self.tiles.set_row_data(index, tile);
                }
            }
        }
    }

    /// Positions the picture inside the window.
    fn lay_out(&self) {
        let desktop = self.desktop.get();
        if desktop.0 == 0 {
            return;
        }
        let placement = Placement::fit(self.size.get(), desktop, self.options.fit);
        self.placement.set(placement);
        self.window.set_exact(placement.scale == 1.0);
        let scale = self.scale.get();
        for (index, rect) in tile_rects(desktop.0, desktop.1).enumerate() {
            if let Some(mut tile) = self.tiles.row_data(index) {
                let [left, top, right, bottom] = placement.edges(rect).map(|edge| (edge / scale) as f32);
                (tile.left, tile.top, tile.right, tile.bottom) = (left, top, right, bottom);
                self.tiles.set_row_data(index, tile);
            }
        }
    }

    /// The window got another size, or a monitor with another scale. The size can stay the same then.
    fn resized(self: &Rc<Self>, size: (u32, u32), scale: f64) {
        if size.0 == 0 || size.1 == 0 {
            return;
        }
        let before = (self.size.replace(size), self.scale.replace(scale));
        if before != (size, scale) {
            self.lay_out();
        }
        if self.options.fit {
            let weak = Rc::downgrade(self);
            self.timers.resize.start(TimerMode::SingleShot, RESIZE_DELAY, move || {
                with(&weak, Self::request_size);
            });
        }
        self.settle_soon();
    }

    fn settle_soon(&self) {
        self.timers.settle.start(TimerMode::SingleShot, SETTLE_DELAY, || {
            if let Some(session) = current() {
                session.settled();
            }
        });
    }

    /// Follows changes made with the title bar or the shortcuts of the desktop.
    fn settled(&self) {
        let window = self.window.window();
        let now = if window.is_fullscreen() {
            Shape::FullScreen
        } else if window.is_maximized() {
            Shape::Maximized
        } else {
            Shape::Normal
        };
        let before = self.shape.replace(Some(now));
        match (before, now) {
            // Maximizing goes to full screen, as in the Windows client. It must not stay maximized
            // behind that: leaving would take two steps, and KWin runs an animation for each, which
            // together push the window onto the next monitor. KWin only listens before full screen.
            (Some(Shape::Normal), Shape::Maximized) => {
                window.set_maximized(false);
                self.set_full_screen(true);
            }
            // The window was maximized on its way to full screen. Leaving goes back to a window.
            (Some(Shape::FullScreen), Shape::Maximized) => window.set_maximized(false),
            _ => {}
        }
        // Also when the desktop did it, such as from the menu of the title bar.
        if before.is_some_and(|before| (before == Shape::FullScreen) != (now == Shape::FullScreen)) {
            self.show_bar_briefly();
        }
        self.update_bar();
        self.update_grab();
    }

    /// Asks the server for a desktop that matches the window.
    fn request_size(&self) {
        let (width, height) = self.size.get();
        // The protocol wants an even width and sides of at least 200.
        let (width, height) = (width.clamp(200, 8192) & !1, height.clamp(200, 8192));
        let desktop = self.desktop.get();
        let scale = percent(self.scale.get());
        let fits = width.abs_diff(desktop.0) < 2 && height == desktop.1;
        if desktop.0 == 0 || (fits && scale == self.server_scale.get()) {
            return;
        }
        self.server_scale.set(scale);
        let _ = self.engine.input.try_send(RdpInputEvent::Resize {
            width: width as u16,
            height: height as u16,
            scale_factor: scale,
            physical_size: None,
        });
    }

    fn set_full_screen(&self, on: bool) {
        self.window.window().set_fullscreen(on);
        self.over_bar.set(false);
        self.show_bar_briefly();
        self.update_grab();
        self.settle_soon();
    }

    fn toggle_full_screen(&self) {
        self.set_full_screen(!self.window.window().is_fullscreen());
    }

    fn show_bar_briefly(&self) {
        self.bar_wanted.set(true);
        self.update_bar();
        self.hide_bar_after(Duration::from_secs(3));
    }

    fn hide_bar_after(&self, delay: Duration) {
        self.timers.bar.start(TimerMode::SingleShot, delay, || {
            if let Some(session) = current()
                && !session.over_bar.get()
            {
                session.bar_wanted.set(false);
                session.update_bar();
            }
        });
    }

    fn update_bar(&self) {
        // A window has a title bar already, so there the bar only comes when asked for.
        let pinned = self.window.get_bar_pinned() && self.window.window().is_fullscreen();
        self.window.set_bar_visible(self.options.bar && (pinned || self.bar_wanted.get()));
    }

    fn update_grab(&self) {
        let wanted = match self.options.keys {
            0 => false,
            1 => true,
            _ => self.window.window().is_fullscreen(),
        } && self.focused.get()
            && self.window.get_notice().is_empty();
        let mut grabber = self.grabber.borrow_mut();
        if grabber.is_none() && wanted {
            *grabber = self.window.window().with_winit_window(Grabber::new);
        }
        if let Some(grabber) = grabber.as_mut() {
            grabber.set(wanted);
        }
    }

    fn event(
        self: &Rc<Self>,
        event_loop: &ActiveEventLoop,
        window: &winit::window::Window,
        event: &WindowEvent,
    ) -> EventResult {
        // Messages on top of the session are ordinary user interface.
        let interactive = self.window.get_notice().is_empty();
        match event {
            WindowEvent::Resized(size) => self.resized((size.width, size.height), window.scale_factor()),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.resized(self.size.get(), *scale_factor);
            }
            WindowEvent::Focused(focused) => {
                self.focused.set(*focused);
                if !focused {
                    self.send(Input::release_all);
                    self.pressed.set(Pressed::Nothing);
                }
                self.update_grab();
            }
            WindowEvent::KeyboardInput { event, is_synthetic, .. } if interactive => {
                if let PhysicalKey::Code(key) = event.physical_key
                    && !is_synthetic
                {
                    let pressed = event.state == ElementState::Pressed;
                    match self.send(|input| input.key(key, pressed)) {
                        Some(Shortcut::ToggleFullScreen) => self.toggle_full_screen(),
                        Some(Shortcut::ShowBar) => self.show_bar_briefly(),
                        None => {}
                    }
                }
                return EventResult::PreventDefault;
            }
            WindowEvent::CursorMoved { position, .. } if interactive => {
                self.mouse.set(*position);
                return self.mouse_moved(window);
            }
            WindowEvent::CursorEntered { .. } => self.show_cursor(window),
            WindowEvent::CursorLeft { .. } => {
                if self.over_bar.replace(false) {
                    self.hide_bar_after(BAR_HIDE_DELAY);
                }
            }
            WindowEvent::MouseInput { state, button, .. } if interactive => {
                let down = *state == ElementState::Pressed;
                if down && self.pressed.get() == Pressed::Nothing {
                    // The bar can come in under a mouse that stands still.
                    self.set_over_bar(window, self.on_bar(window));
                }
                let pressed = match (self.pressed.get(), down) {
                    (Pressed::Nothing, true) if self.over_bar.get() => Pressed::Bar(1),
                    (Pressed::Nothing, true) => Pressed::Session(1),
                    (Pressed::Nothing, false) => Pressed::Nothing,
                    (Pressed::Session(n), true) => Pressed::Session(n + 1),
                    (Pressed::Bar(n), true) => Pressed::Bar(n + 1),
                    (Pressed::Session(1) | Pressed::Bar(1), false) => Pressed::Nothing,
                    (Pressed::Session(n), false) => Pressed::Session(n - 1),
                    (Pressed::Bar(n), false) => Pressed::Bar(n - 1),
                };
                let before = self.pressed.replace(pressed);
                if matches!(before, Pressed::Bar(_)) || matches!(pressed, Pressed::Bar(_)) {
                    self.click_bar(window, *button, down);
                    return EventResult::PreventDefault;
                }
                self.send(|input| input.mouse_button(*button, down));
                return EventResult::PreventDefault;
            }
            WindowEvent::MouseWheel { delta, .. } if interactive => {
                if !self.over_bar.get() {
                    // Local events are positive when content moves right and down.
                    let (x, y) = match delta {
                        MouseScrollDelta::LineDelta(x, y) => (f64::from(*x), f64::from(*y)),
                        MouseScrollDelta::PixelDelta(delta) => {
                            let notch = 50.0 * window.scale_factor();
                            (delta.x / notch, delta.y / notch)
                        }
                    };
                    self.send(|input| input.scroll(-x, y));
                }
                return EventResult::PreventDefault;
            }
            _ => {}
        }
        self.apply_pointer(event_loop, window);
        EventResult::Propagate
    }

    /// Whether the bar is, or would come in, above this place.
    fn below_bar(&self, x: f32) -> bool {
        let left = self.window.get_bar_left();
        (left..left + self.window.get_bar_width()).contains(&x)
    }

    fn on_bar(&self, window: &winit::window::Window) -> bool {
        let mouse = self.mouse.get().to_logical::<f32>(window.scale_factor());
        self.window.get_bar_visible() && self.below_bar(mouse.x) && mouse.y < self.window.get_bar_height()
    }

    /// Returns whether the mouse was over the bar before.
    fn set_over_bar(&self, window: &winit::window::Window, over: bool) -> bool {
        let before = self.over_bar.replace(over);
        if over && !before {
            window.set_cursor_visible(true);
            window.set_cursor(CursorIcon::Default);
        }
        before
    }

    /// Slint only knows about mouse moves over the bar, so tell it where the click is.
    fn click_bar(&self, window: &winit::window::Window, button: MouseButton, down: bool) {
        let mouse = self.mouse.get().to_logical::<f32>(window.scale_factor());
        let position = slint::LogicalPosition::new(mouse.x, mouse.y);
        let button = match button {
            MouseButton::Left => PointerEventButton::Left,
            MouseButton::Right => PointerEventButton::Right,
            MouseButton::Middle => PointerEventButton::Middle,
            _ => PointerEventButton::Other,
        };
        self.window.window().dispatch_event(if down {
            slint::platform::WindowEvent::PointerPressed { position, button }
        } else {
            slint::platform::WindowEvent::PointerReleased { position, button }
        });
    }

    fn mouse_moved(&self, window: &winit::window::Window) -> EventResult {
        let position = self.mouse.get();
        let logical = position.to_logical::<f32>(window.scale_factor());

        // Touching the top edge slides the bar in, except while dragging something.
        let at_top = position.y <= 1.0 || (logical.y <= BAR_REACH && !self.window.window().is_fullscreen());
        if at_top
            && self.below_bar(logical.x)
            && self.pressed.get() == Pressed::Nothing
            && !self.bar_wanted.replace(true)
        {
            self.update_bar();
        }

        let over_bar = match self.pressed.get() {
            Pressed::Bar(_) => true,
            Pressed::Session(_) => false,
            Pressed::Nothing => self.on_bar(window),
        };
        let was_over_bar = self.set_over_bar(window, over_bar);
        if over_bar {
            return EventResult::Propagate;
        }
        let target = self.placement.get().to_desktop((position.x, position.y), self.desktop.get());
        self.send(|input| input.mouse_move(target));
        if was_over_bar {
            self.hide_bar_after(BAR_HIDE_DELAY);
            // The bar needs to see the mouse leave.
            return EventResult::Propagate;
        }
        self.show_cursor(window);
        EventResult::PreventDefault
    }

    /// Uses the input translator and retries soon if the session is busy.
    fn send<T>(&self, action: impl FnOnce(&mut Input) -> T) -> T {
        let mut input = self.input.borrow_mut();
        let result = action(&mut input);
        if !input.flush() {
            self.timers.retry.start(TimerMode::Repeated, RETRY_DELAY, || {
                if let Some(session) = current()
                    && session.input.borrow_mut().flush()
                {
                    session.timers.retry.stop();
                }
            });
        }
        result
    }

    /// Creates the cursor most recently sent by the server.
    fn apply_pointer(&self, event_loop: &ActiveEventLoop, window: &winit::window::Window) {
        {
            let mut cursor = self.cursor.borrow_mut();
            let Some(pointer) = cursor.waiting.take() else {
                return;
            };
            cursor.hidden = matches!(pointer, Pointer::Hidden);
            cursor.shown = match pointer {
                Pointer::Image { rgba, width, height, hotspot } => {
                    CustomCursor::from_rgba(rgba, width, height, hotspot.0, hotspot.1)
                        .ok()
                        .map(|source| event_loop.create_custom_cursor(source).into())
                }
                Pointer::Default | Pointer::Hidden => None,
            };
        }
        if !self.over_bar.get() {
            window.set_cursor(self.cursor.borrow().shown.clone().unwrap_or_default());
            window.set_cursor_visible(!self.cursor.borrow().hidden);
        }
    }

    fn show_cursor(&self, window: &winit::window::Window) {
        let cursor = self.cursor.borrow();
        if !self.over_bar.get() {
            window.set_cursor(cursor.shown.clone().unwrap_or_default());
            window.set_cursor_visible(!cursor.hidden);
        }
    }
}

/// A display scale as the protocol wants it.
pub fn percent(scale: f64) -> u32 {
    ((scale * 100.0).round() as u32).clamp(100, 500)
}

fn with(session: &Weak<Session>, action: fn(&Session)) {
    if let Some(session) = session.upgrade() {
        action(&session);
    }
}

/// Sees window events before the user interface does.
pub struct EventHook;

impl CustomApplicationHandler for EventHook {
    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _: WindowId,
        winit_window: Option<&winit::window::Window>,
        slint_window: Option<&slint::Window>,
        event: &WindowEvent,
    ) -> EventResult {
        let (Some(session), Some(window), Some(target)) = (current(), winit_window, slint_window) else {
            return EventResult::Propagate;
        };
        if !std::ptr::eq(session.window.window(), target) {
            return EventResult::Propagate;
        }
        session.event(event_loop, window, event)
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) -> EventResult {
        if let Some(session) = current() {
            session.window.window().with_winit_window(|window| session.apply_pointer(event_loop, window));
        } else {
            see_monitors(event_loop);
        }
        EventResult::Propagate
    }
}
