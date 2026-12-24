//! Runs the RDP client on its own threads and reports what happens as [`Event`]s.

use std::collections::HashSet;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use anyhow::Context as _;
use ironrdp_client::config::{Config, ConfigBuilder};
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::rdp::{AutoReconnectDecision, RdpClient, RdpInputSender, RdpOutputEvent};
use ironrdp_connector::ConnectorErrorKind;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::rdp::client_info::PerformanceFlags;
use sha2::{Digest as _, Sha256};
use x509_cert::der::Decode as _;

use crate::frame::{Frame, TileRect};
use crate::profile::{Address, Profile, split_user};
use crate::store::{Store, Trust};

/// The Windows client gives up after the same number of attempts.
const RECONNECT_ATTEMPTS: u32 = 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Request {
    pub profile: Profile,
    pub user: String,
    pub password: String,
    pub desktop: (u32, u32),
    /// Local display scale in percent.
    pub scale: u32,
}

pub enum Event {
    Certificate(CertificateQuestion),
    Connected,
    /// New picture data is waiting in [`Engine::frame`].
    Frame,
    Pointer(Pointer),
    Reconnecting {
        attempt: u32,
        of: u32,
    },
    Reconnected,
    Closed(Closed),
}

pub enum Pointer {
    Default,
    Hidden,
    Image { rgba: Vec<u8>, width: u16, height: u16, hotspot: (u16, u16) },
}

#[derive(Debug)]
pub enum Closed {
    /// Ended normally, by the user or by signing out.
    Normal,
    BadCredentials(String),
    Failed {
        title: &'static str,
        text: String,
        detail: String,
    },
}

pub struct CertificateQuestion {
    pub endpoint: String,
    pub name: String,
    pub issuer: String,
    pub problem: &'static str,
    pub fingerprint: String,
    pub changed: bool,
    /// Dropping this refuses the certificate.
    pub answer: mpsc::Sender<bool>,
}

pub struct Engine {
    pub input: RdpInputSender,
    pub frame: Arc<Mutex<Frame>>,
    frame_waiting: Arc<AtomicBool>,
}

impl Engine {
    pub fn start(
        request: Request,
        store: Store,
        emit: impl Fn(Event) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let emit: Emit = Arc::new(emit);
        let refused = Arc::new(AtomicBool::new(false));
        let config = build_config(&request, store, &emit, &refused)?;

        let (events, mut receiver) = output_channel(64);
        let mut client = RdpClient::new(config, events).with_desktop_updates();
        if request.profile.flag("autoreconnection enabled") {
            client = client.with_auto_reconnect(RECONNECT_ATTEMPTS);
        }
        #[cfg(unix)]
        if request.profile.flag(HOME_KEY)
            && let Some(home) = std::env::home_dir()
        {
            use ironrdp_rdpdr_native::backend::NixRdpdrBackendFactory;
            let factory = NixRdpdrBackendFactory::new(home.to_string_lossy().into_owned())
                .with_drive(1, "Home".to_owned());
            client = client.with_rdpdr_backend_factory(Box::new(factory));
        }

        let engine = Self {
            input: client.input_sender(),
            frame: Arc::new(Mutex::new(Frame::new())),
            frame_waiting: Arc::default(),
        };
        let mut reporter = Reporter {
            emit,
            frame: Arc::clone(&engine.frame),
            frame_waiting: Arc::clone(&engine.frame_waiting),
            refused,
            closed: false,
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("srdp-net")
            .enable_all()
            .build()
            .context("Can't start the network threads")?;
        std::thread::Builder::new().name("srdp-session".into()).spawn(move || {
            runtime.block_on(async move {
                let report = tokio::spawn(async move {
                    while let Some(event) = receiver.recv().await {
                        reporter.handle(event);
                    }
                    reporter.finish();
                });
                client.run().await;
                let _ = report.await;
            });
        })?;
        Ok(engine)
    }

    /// Takes the picture to read new tiles from it.
    pub fn lock_frame(&self) -> MutexGuard<'_, Frame> {
        // Cleared first: an update that arrives while the lock is held is reported again.
        self.frame_waiting.store(false, Ordering::Release);
        self.frame.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Leaves the session. Programs keep running on the remote computer.
    pub fn close(&self) {
        self.input.request_close();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.close();
    }
}

/// Shares the home folder with the remote computer.
pub const HOME_KEY: &str = "srdp share home";

type Emit = Arc<dyn Fn(Event) + Send + Sync>;

struct Reporter {
    emit: Emit,
    frame: Arc<Mutex<Frame>>,
    frame_waiting: Arc<AtomicBool>,
    refused: Arc<AtomicBool>,
    closed: bool,
}

impl Reporter {
    fn handle(&mut self, event: RdpOutputEvent) {
        match event {
            RdpOutputEvent::Connected => (self.emit)(Event::Connected),
            RdpOutputEvent::DesktopUpdate(update) => {
                let area = update.region();
                let region = TileRect {
                    x: area.left.into(),
                    y: area.top.into(),
                    width: u32::from(area.right.saturating_sub(area.left)) + 1,
                    height: u32::from(area.bottom.saturating_sub(area.top)) + 1,
                };
                let desktop = (update.width().get().into(), update.height().get().into());
                self.draw(desktop, region, update.buffer());
            }
            RdpOutputEvent::Image { buffer, width, height } => {
                let (width, height) = (width.get().into(), height.get().into());
                self.draw((width, height), TileRect { x: 0, y: 0, width, height }, &buffer);
            }
            RdpOutputEvent::PointerDefault => (self.emit)(Event::Pointer(Pointer::Default)),
            RdpOutputEvent::PointerHidden => (self.emit)(Event::Pointer(Pointer::Hidden)),
            RdpOutputEvent::PointerBitmap(pointer) => (self.emit)(Event::Pointer(Pointer::Image {
                rgba: pointer.bitmap_data.clone(),
                width: pointer.width,
                height: pointer.height,
                hotspot: (pointer.hotspot_x, pointer.hotspot_y),
            })),
            RdpOutputEvent::AutoReconnecting { attempt, maximum_attempts, response, .. } => {
                (self.emit)(Event::Reconnecting { attempt, of: maximum_attempts });
                let _ = response.send(AutoReconnectDecision::Continue);
            }
            RdpOutputEvent::AutoReconnected => (self.emit)(Event::Reconnected),
            RdpOutputEvent::ConnectionFailure(error) => {
                let closed = if self.refused.load(Ordering::Acquire) {
                    Closed::Normal
                } else {
                    explain_connect_error(&error)
                };
                self.close(closed);
            }
            RdpOutputEvent::Terminated(Ok(_)) => self.close(Closed::Normal),
            RdpOutputEvent::Terminated(Err(error)) => self.close(Closed::Failed {
                title: "Your remote session has ended",
                text:
                    "The connection to the remote computer was lost. Check your network, then connect again."
                        .into(),
                detail: readable_cause(&error.report().to_string()),
            }),
            _ => {}
        }
    }

    fn draw(&self, desktop: (u32, u32), region: TileRect, pixels: &[u32]) {
        self.frame.lock().unwrap_or_else(PoisonError::into_inner).update(desktop, region, pixels);
        if !self.frame_waiting.swap(true, Ordering::AcqRel) {
            (self.emit)(Event::Frame);
        }
    }

    fn close(&mut self, reason: Closed) {
        if !std::mem::replace(&mut self.closed, true) {
            (self.emit)(Event::Closed(reason));
        }
    }

    /// The client stopped. Whatever happened, the window must learn that the session is over.
    fn finish(&mut self) {
        self.close(Closed::Normal);
    }
}

fn build_config(
    request: &Request,
    store: Store,
    emit: &Emit,
    refused: &Arc<AtomicBool>,
) -> anyhow::Result<Config> {
    let profile = &request.profile;
    let address = profile.address()?;
    let mut props = profile.props().clone();
    let bracketed =
        if address.host.contains(':') { format!("[{}]", address.host) } else { address.host.clone() };
    props.insert("full address".to_owned(), format!("{bracketed}:{}", address.port()));
    // The gateway gets the credentials that were just entered.
    props.insert("gatewaycredentialssource".to_owned(), 0i64);
    // Sizes come from the display and the window, not from the file.
    for key in
        ["desktopwidth", "desktopheight", "desktopscalefactor", "devicescalefactor", "alternate full address"]
    {
        props.remove(key);
    }

    let (domain, user) = split_user(&request.user);
    let side = |value: u32| u16::try_from(value.clamp(200, 8192)).unwrap_or(1024);
    let mut builder = ConfigBuilder::from_property_set(&props)
        .context("These connection settings can't be used")?
        .with_username(user)
        .with_password(request.password.as_str())
        .with_client_build(client_build())
        .with_client_dir("C:\\Windows\\System32\\mstscax.dll")
        .with_client_name(client_name())
        .with_platform(platform())
        .with_desktop_width(side(request.desktop.0) & !1)
        .with_desktop_height(side(request.desktop.1))
        .with_desktop_scale_factor(request.scale.clamp(100, 500))
        .with_performance_flags(performance(profile))
        .with_tcp_connect_attempt_timeout(CONNECT_TIMEOUT)
        .with_connection_timeout(Duration::from_secs(120))
        .with_certificate_validation(ironrdp_tls::CertificateValidation::Strict)
        .with_certificate_validation_callback(certificate_check(
            profile.int("authentication level"),
            store,
            Arc::clone(emit),
            Arc::clone(refused),
        ));
    if let Some(domain) = domain {
        builder = builder.with_domain(domain);
    }
    builder.build().context("These connection settings can't be used")
}

fn performance(profile: &Profile) -> PerformanceFlags {
    [
        ("disable wallpaper", PerformanceFlags::DISABLE_WALLPAPER),
        ("disable full window drag", PerformanceFlags::DISABLE_FULLWINDOWDRAG),
        ("disable menu anims", PerformanceFlags::DISABLE_MENUANIMATIONS),
        ("disable themes", PerformanceFlags::DISABLE_THEMING),
        ("allow font smoothing", PerformanceFlags::ENABLE_FONT_SMOOTHING),
        ("allow desktop composition", PerformanceFlags::ENABLE_DESKTOP_COMPOSITION),
    ]
    .into_iter()
    .filter(|(key, _)| profile.flag(key))
    .fold(PerformanceFlags::empty(), |all, (_, flag)| all | flag)
}

fn client_build() -> u32 {
    let part = |text: &str| text.parse::<u32>().unwrap_or(0);
    part(env!("CARGO_PKG_VERSION_MAJOR")) * 10_000
        + part(env!("CARGO_PKG_VERSION_MINOR")) * 100
        + part(env!("CARGO_PKG_VERSION_PATCH"))
}

/// The protocol has room for 15 characters.
fn client_name() -> String {
    let name = gethostname::gethostname().to_string_lossy().into_owned();
    let short: String = name.split('.').next().unwrap_or_default().chars().take(15).collect();
    if short.is_empty() { "sRDP".into() } else { short }
}

fn platform() -> MajorPlatformType {
    if cfg!(windows) {
        MajorPlatformType::WINDOWS
    } else if cfg!(target_os = "macos") {
        MajorPlatformType::MACINTOSH
    } else {
        MajorPlatformType::UNIX
    }
}

/// Decides about certificates that the system does not trust, which includes those that Windows
/// computers create for themselves.
fn certificate_check(
    level: i64,
    store: Store,
    emit: Emit,
    refused: Arc<AtomicBool>,
) -> ironrdp_tls::CertificateValidationCallback {
    let accepted = Mutex::new(HashSet::new());
    Arc::new(move |certificate, endpoint, problem| {
        let fingerprint = hex(&Sha256::digest(certificate));
        let key = (endpoint.to_owned(), fingerprint.clone());
        let trust = store.trust(endpoint, &fingerprint);
        if level == 0
            || trust == Trust::Trusted
            || accepted.lock().unwrap_or_else(PoisonError::into_inner).contains(&key)
        {
            return true;
        }
        if level == 1 {
            return false;
        }

        let (name, issuer) = certificate_names(certificate);
        let (answer, wait) = mpsc::channel();
        emit(Event::Certificate(CertificateQuestion {
            endpoint: endpoint.to_owned(),
            name,
            issuer,
            problem: explain_certificate(problem),
            fingerprint,
            changed: trust == Trust::Changed,
            answer,
        }));
        let accept = wait.recv().unwrap_or(false);
        if accept {
            accepted.lock().unwrap_or_else(PoisonError::into_inner).insert(key);
        } else {
            refused.store(true, Ordering::Release);
        }
        accept
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn certificate_names(der: &[u8]) -> (String, String) {
    match x509_cert::Certificate::from_der(der) {
        Ok(certificate) => {
            let body = certificate.tbs_certificate();
            (common_name(&body.subject().to_string()), common_name(&body.issuer().to_string()))
        }
        Err(_) => ("Unknown".into(), "Unknown".into()),
    }
}

/// The readable part of a distinguished name such as `CN=server01,O=Example`.
fn common_name(name: &str) -> String {
    let common = name.split(',').find_map(|part| part.trim().strip_prefix("CN="));
    let text: String = common.unwrap_or(name).chars().filter(|c| !c.is_control()).take(200).collect();
    if text.is_empty() { "Unknown".into() } else { text }
}

fn explain_certificate(problem: &str) -> &'static str {
    let has = |text| problem.contains(text);
    if has("Expired") || has("expired") {
        "Expired or not valid yet"
    } else if has("NotValidForName") || has("not valid for name") {
        "Issued for a different computer name"
    } else if has("UnknownIssuer") || has("CaUsedAsEndEntity") {
        "Not from a trusted authority"
    } else {
        "Could not be verified"
    }
}

/// The last cause in an error report, as a sentence. The full report goes to the terminal.
fn readable_cause(report: &str) -> String {
    eprintln!("srdp: {report}");
    let cause = report.rsplit("caused by: ").next().unwrap_or(report);
    let cause = cause.split(": https://").next().unwrap_or(cause);
    let cause = cause.split(" (os error").next().unwrap_or(cause).trim().trim_end_matches('.');
    let mut letters = cause.chars();
    letters.next().map(|first| format!("{}{}.", first.to_uppercase(), letters.as_str())).unwrap_or_default()
}

/// Contacts the remote computer and checks that it speaks Remote Desktop, without signing in.
/// Waits for the network, so it needs a thread of its own.
pub fn reach(profile: &Profile) -> Result<(), Closed> {
    let direct = || {
        let address = profile.address().map_err(io::Error::other)?;
        greet(dial(&address.host, address.port())?, profile.text("loadbalanceinfo"))
    };
    let gateway = || {
        let address = Address::parse(profile.text("gatewayhostname")).map_err(io::Error::other)?;
        dial(&address.host, address.port.unwrap_or(443)).map(drop)
    };
    let result = match profile.int("gatewayusagemethod") {
        1 => gateway(),
        2 => direct().or_else(|_| gateway()),
        _ => direct(),
    };
    result.map_err(|error| explain_failure(Some(error.kind()), &error.to_string()))
}

fn dial(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut result = Err(io::Error::new(ErrorKind::NotFound, "failed to lookup address information"));
    for address in (host, port).to_socket_addrs()? {
        result = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT);
        if result.is_ok() {
            break;
        }
    }
    result
}

/// Sends the first message of the protocol and expects a connection confirm.
fn greet(mut stream: TcpStream, routing_token: &str) -> io::Result<()> {
    stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    stream.write_all(&connection_request(routing_token))?;
    let mut reply = [0; 6];
    stream.read_exact(&mut reply)?;
    if reply[0] == 3 && reply[5] & 0xF0 == 0xD0 {
        Ok(())
    } else {
        Err(io::Error::new(ErrorKind::InvalidData, "the reply is not from a Remote Desktop server"))
    }
}

/// An X.224 connection request that offers TLS and Network Level Authentication.
fn connection_request(routing_token: &str) -> Vec<u8> {
    let mut variable = Vec::new();
    // The length has one byte. A longer token can't be sent, and brokers don't make them.
    if !routing_token.is_empty() && routing_token.len() < 200 {
        variable.extend_from_slice(routing_token.as_bytes());
        variable.extend_from_slice(b"\r\n");
    }
    variable.extend_from_slice(&[1, 0, 8, 0, 0x0B, 0, 0, 0]);
    let length = variable.len() as u8;
    let mut message = vec![3, 0, 0, length + 11, length + 6, 0xE0, 0, 0, 0, 0, 0];
    message.append(&mut variable);
    message
}

fn explain_connect_error(error: &ironrdp_connector::ConnectorError) -> Closed {
    let detail = error.report().to_string();
    if matches!(error.kind(), ConnectorErrorKind::Credssp(_) | ConnectorErrorKind::AccessDenied) {
        return Closed::BadCredentials(detail);
    }

    let mut io = None;
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(found) = cause.downcast_ref::<std::io::Error>() {
            io = Some(found.kind());
        }
        source = cause.source();
    }
    explain_failure(io, &detail)
}

fn explain_failure(kind: Option<ErrorKind>, detail: &str) -> Closed {
    let text = match kind {
        Some(ErrorKind::ConnectionRefused) => {
            "The remote computer refused the connection. Check that Remote Desktop is turned on and that the port is right."
        }
        Some(
            ErrorKind::TimedOut
            | ErrorKind::WouldBlock
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable,
        ) => "The remote computer did not respond. Check that it is turned on and connected to the network.",
        _ if detail.contains("lookup") || detail.contains("resolve") => {
            "The computer can't be found. Check the name and try again."
        }
        Some(ErrorKind::InvalidData) if detail.contains("not from a Remote Desktop") => {
            "The computer answered, but not with Remote Desktop. Check the port number."
        }
        Some(ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof) => {
            "The remote computer closed the connection before the session started."
        }
        _ => "The connection could not be completed.",
    };
    Closed::Failed {
        title: "Can't connect to the remote computer",
        text: text.into(),
        detail: readable_cause(detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn performance_flags_follow_the_profile() {
        let mut profile = Profile::default();
        assert_eq!(
            performance(&profile),
            PerformanceFlags::ENABLE_FONT_SMOOTHING | PerformanceFlags::ENABLE_DESKTOP_COMPOSITION
        );
        profile.set_flag("disable wallpaper", true);
        profile.set_flag("allow desktop composition", false);
        assert_eq!(
            performance(&profile),
            PerformanceFlags::ENABLE_FONT_SMOOTHING | PerformanceFlags::DISABLE_WALLPAPER
        );
    }

    /// Runs `reach` against a server that sends `reply` after the first message.
    fn reach_server(reply: &'static [u8]) -> (Result<(), Closed>, Vec<u8>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut profile = Profile::default();
        profile.set_text("full address", &listener.local_addr().unwrap().to_string());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = vec![0; 19];
            stream.read_exact(&mut request).unwrap();
            stream.write_all(reply).unwrap();
            request
        });
        (reach(&profile), server.join().unwrap())
    }

    fn failure(result: Result<(), Closed>) -> String {
        match result {
            Err(Closed::Failed { text, .. }) => text,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_remote_desktop_server_is_recognized() {
        let confirm = &[3, 0, 0, 19, 14, 0xD0, 0, 0, 0x12, 0x34, 0, 2, 0, 8, 0, 2, 0, 0, 0];
        let (result, request) = reach_server(confirm);
        assert!(result.is_ok());
        assert_eq!(request, [3, 0, 0, 19, 14, 0xE0, 0, 0, 0, 0, 0, 1, 0, 8, 0, 0x0B, 0, 0, 0]);
    }

    #[test]
    fn other_servers_are_refused_before_a_password_is_asked() {
        assert!(failure(reach_server(b"SSH-2.0-OpenSSH_10.0\r\n").0).contains("not with Remote Desktop"));
        assert!(failure(reach_server(b"").0).contains("closed the connection"));
        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().to_string()
        };
        let mut profile = Profile::default();
        profile.set_text("full address", &closed_port);
        assert!(failure(reach(&profile)).contains("refused"));
    }

    #[test]
    fn routing_tokens_are_part_of_the_request() {
        let request = connection_request("Cookie: msts=1.2.3");
        assert_eq!(usize::from(request[3]), request.len());
        assert_eq!(usize::from(request[4]), request.len() - 5);
        assert_eq!(&request[11..31], b"Cookie: msts=1.2.3\r\n");
    }

    #[test]
    fn causes_are_readable() {
        assert_eq!(
            readable_cause("[read frame] custom error, caused by: peer closed connection: https://docs.rs/x"),
            "Peer closed connection."
        );
        assert_eq!(readable_cause("Name or service not known"), "Name or service not known.");
        assert_eq!(readable_cause("x, caused by: Connection refused (os error 111)"), "Connection refused.");
        assert_eq!(readable_cause(""), "");
    }

    #[test]
    fn names_are_readable() {
        assert_eq!(common_name("CN=server01,O=Example"), "server01");
        assert_eq!(common_name("O=Example"), "O=Example");
        assert_eq!(common_name(""), "Unknown");
        assert!(client_name().chars().count() <= 15);
    }

    #[test]
    fn config_accepts_every_address_form() {
        for address in ["server01", "10.0.0.1:3390", "fe80::1", "[fe80::1]:3390"] {
            let mut profile = Profile::default();
            profile.set_text("full address", address);
            let request = Request {
                profile,
                user: r"CORP\ann".into(),
                password: "x".into(),
                desktop: (1921, 1080),
                scale: 125,
            };
            let store = Store::new(std::env::temp_dir().join("srdp-unused"));
            let emit: Emit = Arc::new(|_| {});
            let config = build_config(&request, store, &emit, &Arc::default()).expect(address);
            assert!(!config.destination().name().is_empty());
        }
    }
}
