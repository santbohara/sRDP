//! The connect window and the flow from there to a session and back.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;

use slint::winit_030::WinitWindowAccessor as _;
use slint::winit_030::winit;
use slint::winit_030::winit::dpi::PhysicalSize;
use slint::winit_030::winit::event_loop::ActiveEventLoop;
use slint::winit_030::winit::monitor::MonitorHandle;
use slint::{CloseRequestResponse, ComponentHandle, Model as _, ModelRc, SharedString, VecModel};

use crate::engine::{self, Closed, Engine, Event, HOME_KEY, Request};
use crate::profile::{Address, Monitor, Profile};
use crate::session::{Session, percent};
use crate::store::{Store, config_dir};
use crate::{Appearance, MainWindow, Options, Page, RecentItem, Theme, repaint, secrets};

const SIZES: &[(u32, u32)] = &[
    (640, 480),
    (800, 600),
    (1024, 768),
    (1280, 720),
    (1280, 1024),
    (1366, 768),
    (1440, 900),
    (1600, 900),
    (1680, 1050),
    (1920, 1080),
    (1920, 1200),
    (2560, 1440),
    (3840, 2160),
];

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Runs `action` on the UI thread. Safe to call from any thread, and after the app has closed.
/// The title bar has a theme of its own, and only exists once the window is on the screen.
/// `is_dark` is asked at that time, because the system's choice can arrive late.
pub fn set_frame_theme<T: ComponentHandle + 'static>(
    component: &T,
    appearance: Appearance,
    is_dark: impl Fn(&T) -> bool + 'static,
) {
    // Windows and macOS keep the title bar in step with the system by themselves.
    let follow = appearance == Appearance::System && cfg!(any(windows, target_os = "macos"));
    let component = component.as_weak();
    let _ = slint::spawn_local(async move {
        if let Some(component) = component.upgrade()
            && let Ok(window) = component.window().winit_window().await
        {
            let theme =
                if is_dark(&component) { winit::window::Theme::Dark } else { winit::window::Theme::Light };
            window.set_theme((!follow).then_some(theme));
        }
    });
}

/// Groups of four on two equal lines, to compare by eye.
fn readable_fingerprint(hex: &str) -> String {
    let digits: Vec<char> = hex.chars().collect();
    let groups: Vec<String> = digits.chunks(4).map(|group| group.iter().collect()).collect();
    let lines: Vec<String> = groups.chunks(8).map(|line| line.join(" ")).collect();
    lines.join("\n")
}

fn on_ui(action: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = APP.with_borrow(Clone::clone) {
            action(&app);
        }
    });
}

/// What to do at startup, from the command line.
#[derive(Default)]
pub struct Launch {
    pub profile: Option<Profile>,
    pub file: Option<PathBuf>,
    pub connect: bool,
    pub password: Option<String>,
}

pub struct App {
    window: MainWindow,
    store: Store,
    /// The profile behind the window. Holds properties the window does not show.
    profile: RefCell<Profile>,
    file: RefCell<Option<PathBuf>>,
    link: RefCell<Option<Link>>,
    /// Identifies the connection attempt, so late news from a cancelled one is ignored.
    attempt: Cell<u64>,
    answer: RefCell<Option<(mpsc::Sender<bool>, String, String)>>,
    screens: RefCell<Vec<Screen>>,
    /// What the entries of the monitor box stand for.
    monitors: RefCell<Vec<Monitor>>,
    /// Started for one connection: close when it ends.
    single: Cell<bool>,
    /// The user name in the window was typed there, so it stays when the computer changes.
    user_typed: Cell<bool>,
}

/// A connected monitor.
#[derive(PartialEq)]
struct Screen {
    name: String,
    size: PhysicalSize<u32>,
    handle: MonitorHandle,
}

/// The connection in use.
struct Link {
    computer: String,
    user: String,
    password: String,
    remember: bool,
    profile: Profile,
    /// The local display scale in percent that the server was told.
    scale: u32,
    engine: Rc<Engine>,
    session: Option<Rc<Session>>,
}

pub fn run(launch: Launch) -> Result<(), slint::PlatformError> {
    let window = MainWindow::new()?;
    repaint::after_resize(window.window(), {
        let window = window.as_weak();
        move || {
            if let Some(window) = window.upgrade() {
                window.set_repaint(!window.get_repaint());
            }
        }
    });
    let store = Store::new(config_dir());
    window.set_version(env!("CARGO_PKG_VERSION").into());
    window.set_audio_available(cfg!(feature = "audio"));
    window.set_home_available(cfg!(unix));

    // The last settings come without the user name, which belongs to a computer.
    let mut profile = launch.profile.unwrap_or_else(|| {
        let mut profile = store.default_profile();
        profile.set_text("username", "");
        profile
    });
    fill_known_user(&store, &mut profile);

    let app = Rc::new(App {
        profile: RefCell::new(profile),
        file: RefCell::new(launch.file),
        window,
        store,
        link: RefCell::new(None),
        attempt: Cell::new(0),
        answer: RefCell::new(None),
        screens: RefCell::default(),
        monitors: RefCell::default(),
        single: Cell::new(launch.connect),
        user_typed: Cell::new(false),
    });
    APP.set(Some(Rc::clone(&app)));
    app.bind();
    app.refresh_recent();
    app.show_profile();
    app.window.show()?;
    app.apply_appearance();

    if launch.connect {
        connect_when_shown(launch.password, 100);
    } else {
        app.window.invoke_focus_page();
    }
    let result = slint::run_event_loop_until_quit();
    app.end_link();
    APP.set(None);
    result
}

/// Uses the name that last worked for this computer, unless the profile has one.
fn fill_known_user(store: &Store, profile: &mut Profile) {
    if profile.text("username").is_empty()
        && let Some(known) = store.find(profile.text("full address"))
    {
        profile.set_text("username", &known.user);
    }
}

/// The monitor is known only once the window is on a screen, so wait for that. Connects
/// anyway when no more tries are left.
fn connect_when_shown(password: Option<String>, tries: u32) {
    slint::Timer::single_shot(std::time::Duration::from_millis(20), move || {
        let Some(app) = APP.with_borrow(Clone::clone) else {
            return;
        };
        if tries == 0 || app.here().is_some() {
            app.connect(password);
        } else {
            connect_when_shown(password, tries - 1);
        }
    });
}

/// Notes the connected monitors, which can change while the connect window is open. The list of a
/// window is no use for this: on Wayland, winit names every monitor twice and only forgets one of the
/// two when it is unplugged.
pub fn see_monitors(event_loop: &ActiveEventLoop) {
    let Some(app) = APP.with_borrow(Clone::clone) else {
        return;
    };
    let screens: Vec<Screen> = event_loop
        .available_monitors()
        .filter_map(|handle| Some(Screen { name: handle.name()?, size: handle.size(), handle }))
        .collect();
    if *app.screens.borrow() != screens {
        *app.screens.borrow_mut() = screens;
        app.list_monitors(app.picked_monitor().unwrap_or(Monitor::Last));
    }
}

impl App {
    fn bind(self: &Rc<Self>) {
        let window = &self.window;
        window.on_connect(self.action(|app| app.connect(None)));
        window.on_credentials_entered(self.action(Self::credentials_entered));
        window.on_cancel(self.action(Self::cancel));
        window.on_forget_credentials(self.action(Self::forget_credentials));
        window.on_computer_edited(self.action(|app| {
            app.window.set_error("".into());
            app.update_user();
        }));
        window.on_user_edited(self.action(|app| {
            app.user_typed.set(!app.window.get_options().user.trim().is_empty());
            app.window.set_error("".into());
            app.update_saved();
        }));
        let app = Rc::downgrade(self);
        window.on_appearance_picked(move |appearance| {
            if let Some(app) = app.upgrade() {
                app.store.save_appearance(match appearance {
                    Appearance::System => "system",
                    Appearance::Light => "light",
                    Appearance::Dark => "dark",
                });
                app.apply_appearance();
            }
        });
        window.on_open(self.action(Self::open_file));
        window.on_save(self.action(|app| match app.file.borrow().clone() {
            Some(path) => app.save_to(&path),
            None => app.save_as(),
        }));
        window.on_save_as(self.action(Self::save_as));

        let app = Rc::downgrade(self);
        window.on_picked(move |item| {
            if let Some(app) = app.upgrade() {
                let mut options = app.window.get_options();
                options.computer = item.computer;
                options.user = item.user;
                app.window.set_options(options);
                app.user_typed.set(false);
                app.window.set_error("".into());
                app.update_saved();
            }
        });
        let app = Rc::downgrade(self);
        window.on_forget(move |computer| {
            if let Some(app) = app.upgrade() {
                app.store.forget(&computer);
                app.refresh_recent();
                app.update_user();
            }
        });
        let app = Rc::downgrade(self);
        window.on_certificate_answered(move |accept| {
            if let Some(app) = app.upgrade() {
                app.answer_certificate(accept);
            }
        });
        window.window().on_close_requested(|| {
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        });
    }

    fn action(self: &Rc<Self>, action: fn(&Rc<Self>)) -> impl Fn() + 'static {
        let app = Rc::downgrade(self);
        move || {
            if let Some(app) = app.upgrade() {
                action(&app);
            }
        }
    }

    /// The monitor the connect window is on, once it is on the screen.
    fn here(&self) -> Option<MonitorHandle> {
        self.window.window().with_winit_window(|window| window.current_monitor()).flatten()
    }

    /// The monitor for a session: the chosen one, or the one the connect window is on when that is
    /// not connected.
    fn monitor(&self) -> Option<MonitorHandle> {
        let profile = self.profile.borrow();
        let wanted = match profile.monitor() {
            Monitor::Last => self.store.find(profile.text("full address")).map(|known| known.monitor),
            Monitor::Same => None,
            Monitor::Named(name) => Some(name),
        };
        let screens = self.screens.borrow();
        let find = |name| screens.iter().find(|screen| screen.name == name);
        wanted
            .and_then(find)
            .map(|screen| screen.handle.clone())
            .or_else(|| self.here())
            .or_else(|| screens.first().map(|screen| screen.handle.clone()))
    }

    /// The size of the screen for a session, in physical pixels.
    fn screen(&self) -> Option<(u32, u32)> {
        self.monitor()
            .map(|monitor| (monitor.size().width, monitor.size().height))
            .filter(|(width, height)| *width >= 200 && *height >= 200)
    }

    /// The display scale to begin with. Wayland rounds the scale of a monitor up, so take the exact
    /// one of the connect window where it can be right. The session window corrects it.
    fn scale(&self) -> u32 {
        let here = f64::from(self.window.window().scale_factor());
        percent(self.monitor().map_or(here, |monitor| monitor.scale_factor().min(here)))
    }

    fn picked_monitor(&self) -> Option<Monitor> {
        self.monitors.borrow().get(self.window.get_options().monitor as usize).cloned()
    }

    /// Lists the monitors to choose from, with `chosen` selected.
    fn list_monitors(&self, chosen: Monitor) {
        let mut monitors = vec![Monitor::Last, Monitor::Same];
        let mut labels: Vec<SharedString> =
            vec!["Last used for this computer".into(), "Same as this window".into()];
        for Screen { name, size, .. } in self.screens.borrow().iter() {
            labels.push(slint::format!("{name}, {} by {} pixels", size.width, size.height));
            monitors.push(Monitor::Named(name.clone()));
        }
        let index = monitors.iter().position(|monitor| *monitor == chosen).unwrap_or_else(|| {
            if let Monitor::Named(name) = &chosen {
                labels.push(slint::format!("{name}, not connected"));
            }
            monitors.push(chosen);
            monitors.len() - 1
        });
        *self.monitors.borrow_mut() = monitors;
        if !self.window.get_monitors().iter().eq(labels.iter().cloned()) {
            self.window.set_monitors(ModelRc::new(VecModel::from(labels)));
        }
        let mut options = self.window.get_options();
        options.monitor = index as i32;
        self.window.set_options(options);
    }

    fn sizes(&self) -> &'static [(u32, u32)] {
        SIZES
    }

    /// Fills the window from the profile.
    fn show_profile(&self) {
        let profile = self.profile.borrow();
        let sizes = self.sizes();
        let mut labels: Vec<SharedString> =
            sizes.iter().map(|(w, h)| slint::format!("{w} by {h} pixels")).collect();
        labels.push("Full Screen".into());
        self.window.set_sizes(ModelRc::new(VecModel::from(labels)));

        let size = match profile.window_size() {
            Some((width, height)) => {
                let area = |(w, h): (u32, u32)| u64::from(w) * u64::from(h);
                let wanted = area((width, height));
                sizes
                    .iter()
                    .position(|size| *size == (width, height))
                    .or_else(|| (0..sizes.len()).min_by_key(|i| area(sizes[*i]).abs_diff(wanted)))
                    .unwrap_or(0)
            }
            None => sizes.len(),
        };
        let index = |key, count: i64| i32::try_from(profile.int(key).clamp(0, count - 1)).unwrap_or(0);
        self.window.set_options(Options {
            computer: profile.text("full address").into(),
            user: profile.text("username").into(),
            save_credentials: !profile.flag("prompt for credentials"),
            size: size as i32,
            colors: i32::from(profile.int("session bpp") > 16),
            fit: profile.flag("dynamic resolution"),
            bar: profile.flag("displayconnectionbar"),
            audio: index("audiomode", 3),
            microphone: profile.flag("audiocapturemode"),
            keys: index("keyboardhook", 3),
            clipboard: profile.flag("redirectclipboard"),
            home: profile.flag(HOME_KEY),
            wallpaper: !profile.flag("disable wallpaper"),
            smoothing: profile.flag("allow font smoothing"),
            composition: profile.flag("allow desktop composition"),
            dragging: !profile.flag("disable full window drag"),
            animations: !profile.flag("disable menu anims"),
            themes: !profile.flag("disable themes"),
            reconnect: profile.flag("autoreconnection enabled"),
            authentication: index("authentication level", 3),
            gateway_use: match profile.int("gatewayusagemethod") {
                1 => 1,
                2 => 2,
                _ => 0,
            },
            gateway: profile.text("gatewayhostname").into(),
            admin: profile.flag("administrative session"),
            monitor: 0,
        });
        drop(profile);
        self.list_monitors(self.profile.borrow().monitor());
        self.update_saved();
    }

    /// Reads the window back into the profile.
    fn read_window(&self) -> Profile {
        let options = self.window.get_options();
        let mut profile = self.profile.borrow_mut();
        profile.set_text("full address", &options.computer);
        profile.set_text("username", &options.user);
        profile.set_flag("prompt for credentials", !options.save_credentials);
        match self.sizes().get(options.size as usize) {
            Some((width, height)) => {
                profile.set_int("screen mode id", 1);
                profile.set_int("desktopwidth", i64::from(*width));
                profile.set_int("desktopheight", i64::from(*height));
            }
            None => profile.set_int("screen mode id", 2),
        }
        if let Some(monitor) = self.picked_monitor() {
            profile.set_monitor(&monitor);
        }
        profile.set_int("session bpp", if options.colors == 0 { 16 } else { 32 });
        profile.set_flag("dynamic resolution", options.fit);
        profile.set_flag("smart sizing", options.fit);
        profile.set_flag("displayconnectionbar", options.bar);
        profile.set_int("audiomode", options.audio.into());
        profile.set_flag("audiocapturemode", options.microphone);
        profile.set_int("keyboardhook", options.keys.into());
        profile.set_flag("redirectclipboard", options.clipboard);
        profile.set_flag(HOME_KEY, options.home);
        profile.set_flag("disable wallpaper", !options.wallpaper);
        profile.set_flag("allow font smoothing", options.smoothing);
        profile.set_flag("allow desktop composition", options.composition);
        profile.set_flag("disable full window drag", !options.dragging);
        profile.set_flag("disable menu anims", !options.animations);
        profile.set_flag("disable themes", !options.themes);
        profile.set_flag("autoreconnection enabled", options.reconnect);
        profile.set_int("authentication level", options.authentication.into());
        profile.set_int("gatewayusagemethod", options.gateway_use.into());
        profile.set_text("gatewayhostname", &options.gateway);
        profile.set_flag("administrative session", options.admin);
        profile.clone()
    }

    /// Uses the chosen theme in the windows and, where the system allows it, their title bars.
    fn apply_appearance(&self) {
        let appearance = match self.store.appearance().as_str() {
            "light" => Appearance::Light,
            "dark" => Appearance::Dark,
            _ => Appearance::System,
        };
        if self.window.global::<Theme>().get_appearance() != appearance {
            self.window.global::<Theme>().invoke_apply(appearance);
        }
        set_frame_theme(&self.window, appearance, |window| window.global::<Theme>().get_dark());
        if let Some(session) = self.session() {
            session.apply_appearance(appearance);
        }
    }

    fn refresh_recent(&self) {
        let items: Vec<RecentItem> = self
            .store
            .recent()
            .into_iter()
            .map(|recent| RecentItem { computer: recent.computer.into(), user: recent.user.into() })
            .collect();
        self.window.set_recent(ModelRc::new(VecModel::from(items)));
    }

    /// Shows the user name that last worked for the computer in the window, or none.
    fn update_user(&self) {
        if !self.user_typed.get() {
            let mut options = self.window.get_options();
            let user = self.store.find(&options.computer).map(|known| known.user).unwrap_or_default();
            if options.user != user.as_str() {
                options.user = user.into();
                self.window.set_options(options);
            }
        }
        self.update_saved();
    }

    fn update_saved(&self) {
        let options = self.window.get_options();
        self.window.set_credentials_saved(self.has_saved(&options.computer, &options.user));
    }

    fn has_saved(&self, computer: &str, user: &str) -> bool {
        self.store
            .find(computer)
            .is_some_and(|recent| recent.saved && recent.user.eq_ignore_ascii_case(user.trim()))
    }

    fn connect(self: &Rc<Self>, password: Option<String>) {
        let profile = self.read_window();
        let problem = match profile.address() {
            Err(error) => Some(error.to_string()),
            Ok(_)
                if profile.int("gatewayusagemethod") != 0
                    && Address::parse(profile.text("gatewayhostname")).is_err() =>
            {
                Some("Enter the name of the Remote Desktop Gateway.".into())
            }
            Ok(_) => None,
        };
        if let Some(problem) = problem {
            self.window.set_page(Page::Connect);
            self.window.set_error(problem.into());
            self.window.invoke_focus_page();
            return;
        }
        self.window.set_error("".into());
        self.window.set_prompt_remember(false);
        self.store.save_default_profile(&profile);

        let computer = profile.text("full address").to_owned();
        let user = profile.text("username").to_owned();
        self.window.set_target(computer.as_str().into());
        if let Some(password) = password.filter(|_| !user.is_empty()) {
            self.start(&user, &password, false);
        } else if !profile.flag("prompt for credentials") && self.has_saved(&computer, &user) {
            self.window.set_status("Reading the saved password\u{2026}".into());
            self.window.set_page(Page::Connecting);
            let attempt = self.next_attempt();
            // The keyring may ask the user to unlock it, so wait on another thread.
            std::thread::spawn(move || {
                let password = secrets::load(&computer, &user);
                on_ui(move |app| {
                    if app.attempt.get() == attempt {
                        match password {
                            Some(password) => app.start(&user, &password, true),
                            None => app.contact(user),
                        }
                    }
                });
            });
        } else {
            self.contact(user);
        }
    }

    /// Asks for the credentials once the computer answers. Nobody should type a password for a
    /// computer that is not there.
    fn contact(self: &Rc<Self>, user: String) {
        self.window.set_status("Contacting the remote computer\u{2026}".into());
        self.window.set_page(Page::Connecting);
        let attempt = self.next_attempt();
        let profile = self.profile.borrow().clone();
        std::thread::spawn(move || {
            let result = engine::reach(&profile);
            on_ui(move |app| {
                if app.attempt.get() == attempt {
                    match result {
                        Ok(()) => app.ask_credentials(&user, ""),
                        Err(reason) => app.closed(reason),
                    }
                }
            });
        });
    }

    fn ask_credentials(&self, user: &str, problem: &str) {
        self.window.set_prompt_user(user.into());
        self.window.set_prompt_password("".into());
        self.window.set_prompt_error(problem.into());
        self.window.set_page(Page::Credentials);
    }

    fn credentials_entered(self: &Rc<Self>) {
        let user = self.window.get_prompt_user().trim().to_owned();
        let password = self.window.get_prompt_password().to_string();
        if user.is_empty() {
            self.window.set_prompt_error("Enter a user name.".into());
            return;
        }
        self.window.set_prompt_password("".into());
        let remember = self.window.get_prompt_remember() && self.window.get_options().save_credentials;
        self.start(&user, &password, remember);
    }

    fn next_attempt(&self) -> u64 {
        self.attempt.set(self.attempt.get() + 1);
        self.attempt.get()
    }

    fn start(self: &Rc<Self>, user: &str, password: &str, remember: bool) {
        self.end_link();
        let attempt = self.next_attempt();
        let profile = self.profile.borrow().clone();
        let computer = profile.text("full address").to_owned();
        let scale = self.scale();
        let request = Request {
            desktop: profile.window_size().or_else(|| self.screen()).unwrap_or((1920, 1080)),
            scale,
            profile: profile.clone(),
            user: user.into(),
            password: password.into(),
        };
        self.window.set_status("Securing the connection and signing in\u{2026}".into());
        self.window.set_page(Page::Connecting);

        let engine = Engine::start(request, self.store.clone(), move |event| {
            on_ui(move |app| {
                if app.attempt.get() == attempt {
                    app.engine_event(event);
                }
            });
        });
        match engine {
            Ok(engine) => {
                *self.link.borrow_mut() = Some(Link {
                    computer,
                    user: user.into(),
                    password: password.into(),
                    remember,
                    profile,
                    scale,
                    engine: Rc::new(engine),
                    session: None,
                });
            }
            Err(error) => {
                self.show_message("Remote Desktop can't connect", &error.to_string(), &format!("{error:#}"));
            }
        }
    }

    fn session(&self) -> Option<Rc<Session>> {
        self.link.borrow().as_ref().and_then(|link| link.session.clone())
    }

    fn engine_event(self: &Rc<Self>, event: Event) {
        match event {
            Event::Certificate(question) => {
                self.window.set_target(question.endpoint.as_str().into());
                self.window.set_certificate_name(question.name.into());
                self.window.set_certificate_issuer(question.issuer.into());
                self.window.set_certificate_problem(question.problem.into());
                self.window.set_certificate_fingerprint(readable_fingerprint(&question.fingerprint).into());
                self.window.set_certificate_changed(question.changed);
                self.window.set_certificate_remember(false);
                *self.answer.borrow_mut() = Some((question.answer, question.endpoint, question.fingerprint));
                self.window.set_page(Page::Certificate);
                let _ = self.window.show();
            }
            Event::Connected => self.connected(),
            Event::Frame => {
                if let Some(session) = self.session() {
                    session.draw();
                }
            }
            Event::Pointer(pointer) => {
                if let Some(session) = self.session() {
                    session.set_pointer(pointer);
                }
            }
            Event::Reconnecting { attempt, of } => {
                if let Some(session) = self.session() {
                    session.set_notice(&format!("Trying to reconnect, attempt {attempt} of {of}"));
                }
            }
            Event::Reconnected => {
                if let Some(session) = self.session() {
                    session.set_notice("");
                }
            }
            Event::Closed(reason) => self.closed(reason),
        }
    }

    fn connected(self: &Rc<Self>) {
        let opened = {
            let mut link = self.link.borrow_mut();
            let Some(link) = link.as_mut().filter(|link| link.session.is_none()) else {
                return;
            };
            let app = Rc::downgrade(self);
            let on_close = move || {
                // Closing the window from inside its own event is not safe, so do it right after.
                if app.upgrade().is_some() {
                    on_ui(|app| app.closed(Closed::Normal));
                }
            };
            let (engine, monitor) = (Rc::clone(&link.engine), self.monitor());
            Session::open(engine, &link.profile, &link.computer, monitor, link.scale, on_close)
                .map(|session| link.session = Some(session))
        };
        if let Err(error) = opened {
            self.end_link();
            self.show_message("The session window can't be opened", &error.to_string(), "");
            return;
        }
        let _ = self.window.hide();
        self.apply_appearance();
        self.remember_link();
    }

    /// Keeps the computer in the recent list, and the password if the user asked for that.
    fn remember_link(&self) {
        let link = self.link.borrow();
        let Some(link) = link.as_ref() else {
            return;
        };
        let mut options = self.window.get_options();
        options.user = link.user.as_str().into();
        self.window.set_options(options);
        self.user_typed.set(false);
        self.profile.borrow_mut().set_text("username", &link.user);

        let saved = link.remember || self.has_saved(&link.computer, &link.user);
        self.store.remember(&link.computer, &link.user, saved && !link.remember);
        if link.remember {
            let (computer, user, password) =
                (link.computer.clone(), link.user.clone(), link.password.clone());
            std::thread::spawn(move || {
                let result = secrets::save(&computer, &user, &password);
                on_ui(move |app| {
                    app.store.remember(&computer, &user, result.is_ok());
                    app.refresh_recent();
                    app.update_saved();
                    if let Err(error) = result {
                        app.window.set_error(slint::format!("{error:#}."));
                    }
                });
            });
        }
        self.refresh_recent();
    }

    /// Closes the session window and the connection behind it.
    fn end_link(&self) {
        self.next_attempt();
        self.answer.take();
        let link = self.link.borrow_mut().take();
        if let Some(link) = link {
            if let Some(session) = &link.session {
                self.profile.borrow_mut().set_flag("pinconnectionbar", session.is_pinned());
                self.store.save_default_profile(&self.profile.borrow());
                if let Some(monitor) = session.monitor() {
                    self.store.remember_monitor(&link.computer, &monitor);
                }
                session.close();
            }
            link.engine.close();
        }
    }

    fn closed(self: &Rc<Self>, reason: Closed) {
        let user = self.link.borrow().as_ref().map(|link| link.user.clone()).unwrap_or_default();
        let had_session = self.session().is_some();
        self.end_link();
        match reason {
            Closed::Normal if self.single.get() && had_session => {
                let _ = slint::quit_event_loop();
                return;
            }
            Closed::Normal => {
                self.window.set_page(Page::Connect);
                self.update_saved();
            }
            Closed::BadCredentials(detail) => {
                eprintln!("srdp: {detail}");
                self.ask_credentials(
                    &user,
                    "Your credentials did not work. Check the user name and password.",
                );
            }
            Closed::Failed { title, text, detail } => self.show_message(title, &text, &detail),
        }
        let _ = self.window.show();
        self.apply_appearance();
        self.window.invoke_focus_page();
    }

    fn show_message(&self, title: &str, text: &str, detail: &str) {
        self.window.set_message_title(title.into());
        self.window.set_message_text(text.into());
        self.window.set_message_detail(if detail == text { "".into() } else { detail.into() });
        self.window.set_page(Page::Message);
    }

    fn cancel(self: &Rc<Self>) {
        self.end_link();
        self.window.set_prompt_password("".into());
        self.window.set_page(Page::Connect);
        self.window.invoke_focus_page();
    }

    fn answer_certificate(self: &Rc<Self>, accept: bool) {
        let Some((answer, endpoint, fingerprint)) = self.answer.take() else {
            return;
        };
        if accept {
            if self.window.get_certificate_remember() {
                self.store.add_trusted(&endpoint, &fingerprint);
            }
            self.window.set_page(Page::Connecting);
        }
        let _ = answer.send(accept);
        if !accept {
            self.cancel();
        }
    }

    fn forget_credentials(self: &Rc<Self>) {
        let options = self.window.get_options();
        let (computer, user) = (options.computer.trim().to_owned(), options.user.trim().to_owned());
        self.store.remember(&computer, &user, false);
        self.update_saved();
        std::thread::spawn(move || secrets::delete(&computer, &user));
    }

    fn open_file(self: &Rc<Self>) {
        let dialog = self.file_dialog().set_title("Open a Remote Desktop file");
        let _ = slint::spawn_local(async move {
            if let Some(file) = dialog.pick_file().await {
                let path = file.path().to_owned();
                on_ui(move |app| app.load_from(&path));
            }
        });
    }

    fn load_from(self: &Rc<Self>, path: &Path) {
        match Profile::load(path) {
            Ok(mut profile) => {
                fill_known_user(&self.store, &mut profile);
                self.user_typed.set(false);
                *self.profile.borrow_mut() = profile;
                *self.file.borrow_mut() = Some(path.to_owned());
                self.show_profile();
            }
            Err(error) => self.window.set_error(slint::format!("{error:#}")),
        }
    }

    fn save_as(self: &Rc<Self>) {
        let name = Address::parse(&self.window.get_options().computer)
            .map_or_else(|_| "Connection".to_owned(), |address| address.host.replace(':', "-"));
        let dialog =
            self.file_dialog().set_title("Save connection settings").set_file_name(format!("{name}.rdp"));
        let _ = slint::spawn_local(async move {
            if let Some(file) = dialog.save_file().await {
                let mut path = file.path().to_owned();
                if path.extension().is_none() {
                    path.set_extension("rdp");
                }
                on_ui(move |app| app.save_to(&path));
            }
        });
    }

    fn save_to(self: &Rc<Self>, path: &Path) {
        match self.read_window().save(path) {
            Ok(()) => {
                *self.file.borrow_mut() = Some(path.to_owned());
                self.window.set_error("".into());
            }
            Err(error) => self.window.set_error(slint::format!("{error:#}")),
        }
    }

    fn file_dialog(&self) -> rfd::AsyncFileDialog {
        let dialog = rfd::AsyncFileDialog::new().add_filter("Remote Desktop files", &["rdp", "RDP"]);
        match self.file.borrow().as_deref().and_then(Path::parent) {
            Some(folder) if !folder.as_os_str().is_empty() => dialog.set_directory(folder),
            _ => dialog,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_are_two_equal_lines() {
        let text = readable_fingerprint(&"0123456789abcdef".repeat(4));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, ["0123 4567 89ab cdef 0123 4567 89ab cdef"; 2]);
    }
}
