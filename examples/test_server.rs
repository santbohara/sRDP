//! A local RDP server with a test picture, for trying the client without a Windows computer.
//!
//! Run `cargo run --example test_server`, then connect to `localhost:3390` with the user name
//! `test` and the password `test`. Input from the client is printed. With `-- --still` nothing moves
//! in the picture, which shows mistakes that the next update would paint over.

use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ironrdp_pdu::rdp::session_info::ServerAutoReconnect;
#[cfg(target_os = "linux")]
use ironrdp_server::CliprdrServerFactory;
use ironrdp_server::{
    BitmapUpdate, Credentials, DesktopSize, DisplayContext, DisplayUpdate, KeyboardEvent, MouseEvent,
    PixelFormat, RGBAPointer, RdpServer, RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler,
    ServerResult,
};
use tokio::sync::Notify;
use tokio_rustls::{TlsAcceptor, rustls};

const BOX: u16 = 64;

#[derive(Clone)]
struct Desktop {
    size: Arc<Mutex<DesktopSize>>,
    resized: Arc<Notify>,
}

#[async_trait::async_trait]
impl RdpServerDisplay for Desktop {
    async fn size(&mut self) -> DesktopSize {
        *self.size.lock().unwrap()
    }

    async fn request_initial_size(&mut self, wanted: DesktopSize) -> DesktopSize {
        println!("desktop {}x{}", wanted.width, wanted.height);
        *self.size.lock().unwrap() = wanted;
        wanted
    }

    async fn updates(&mut self, _: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let mut timer = tokio::time::interval(Duration::from_millis(33));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let size = *self.size.lock().unwrap();
        Ok(Box::new(Updates { desktop: self.clone(), size, step: 0, timer }))
    }

    fn request_layout(&mut self, layout: ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout) {
        if let Some(monitor) = layout.monitors().first() {
            let (width, height) = monitor.dimensions();
            println!("layout {width}x{height} scale {:?}", monitor.desktop_scale_factor());
            *self.size.lock().unwrap() = DesktopSize { width: width as u16, height: height as u16 };
            self.resized.notify_one();
        }
    }
}

struct Updates {
    desktop: Desktop,
    size: DesktopSize,
    step: u32,
    timer: tokio::time::Interval,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        tokio::select! {
            () = self.desktop.resized.notified() => {
                return Ok(Some(DisplayUpdate::Resize(*self.desktop.size.lock().unwrap())));
            }
            _ = self.timer.tick(), if self.step < 2 || !still() => {}
        }
        let step = self.step;
        self.step += 1;
        let DesktopSize { width, height } = self.size;
        Ok(Some(match step {
            0 => draw(self.size, (0, 0, width, height), None),
            1 => DisplayUpdate::RGBAPointer(pointer()),
            // A box that moves along the middle of the desktop.
            _ => {
                let track = u32::from(width.saturating_sub(BOX + 8)).max(1);
                let x = ((step * 4) % track) as u16;
                let y = height / 2 - BOX / 2;
                if x < 4 {
                    // Back at the start: draw the whole row, which also removes the box at the end.
                    return Ok(Some(draw(self.size, (0, y, width, BOX), Some(x + 4))));
                }
                draw(self.size, (x, y, (BOX + 8).min(width), BOX), Some(x + 4))
            }
        }))
    }
}

fn still() -> bool {
    std::env::args().any(|arg| arg == "--still")
}

/// A picture that shows scaling and alignment mistakes: one pixel lines, a gradient, and a
/// different color in each corner.
fn color(size: DesktopSize, x: u16, y: u16) -> [u8; 3] {
    let (w, h) = (u32::from(size.width), u32::from(size.height));
    let (px, py) = (u32::from(x), u32::from(y));
    let edge = 24;
    match (px < edge, px >= w - edge, py < edge, py >= h - edge) {
        (true, _, true, _) => [230, 60, 60],
        (_, true, true, _) => [60, 200, 90],
        (true, _, _, true) => [60, 110, 230],
        (_, true, _, true) => [240, 200, 40],
        _ if px == 0 || py == 0 || px == w - 1 || py == h - 1 => [255, 255, 255],
        _ if (100..200).contains(&px) && (100..200).contains(&py) => {
            [[0; 3], [255; 3]][((px + py) % 2) as usize]
        }
        _ if px % 64 == 0 || py % 64 == 0 => [70, 130, 190],
        _ => [(20 + px * 20 / w) as u8, (60 + py * 60 / h) as u8, (120 + px * 80 / w) as u8],
    }
}

fn draw(
    size: DesktopSize,
    (left, top, width, height): (u16, u16, u16, u16),
    moving: Option<u16>,
) -> DisplayUpdate {
    let mut data = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in top..top + height {
        for x in left..left + width {
            let [r, g, b] = match moving {
                Some(start) if (start..start + BOX).contains(&x) => [250, 250, 250],
                _ => color(size, x, y),
            };
            data.extend([b, g, r, 255]);
        }
    }
    DisplayUpdate::Bitmap(BitmapUpdate {
        x: left,
        y: top,
        width: NonZeroU16::new(width).unwrap(),
        height: NonZeroU16::new(height).unwrap(),
        format: PixelFormat::BgrX32,
        data: Bytes::from(data),
        stride: NonZeroUsize::new(usize::from(width) * 4).unwrap(),
    })
}

/// A ring, so the hotspot in the middle is easy to check.
fn pointer() -> RGBAPointer {
    let mut data = Vec::new();
    for y in 0..32i32 {
        for x in 0..32i32 {
            let distance = (x - 16).pow(2) + (y - 16).pow(2);
            data.extend(if (100..196).contains(&distance) { [255, 140, 0, 255] } else { [0; 4] });
        }
    }
    RGBAPointer { cache_index: 0, width: 32, height: 32, hot_x: 16, hot_y: 16, data }
}

struct Input;

impl RdpServerInputHandler for Input {
    fn keyboard(&mut self, event: KeyboardEvent) {
        println!("{event:?}");
    }

    fn mouse(&mut self, event: MouseEvent) {
        println!("{event:?}");
    }
}

/// Shares the clipboard of the desktop the server runs on. Run the server and the client in
/// different desktop sessions to see text move between them.
#[cfg(target_os = "linux")]
mod clipboard {
    use ironrdp_cliprdr::backend::{
        ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory,
    };
    use ironrdp_cliprdr_native::{LinuxClipboard, StubClipboard};
    use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
    use tokio::sync::mpsc::UnboundedSender;

    #[derive(Default)]
    pub struct Clipboard(Option<LinuxClipboard>);

    #[derive(Debug)]
    struct Proxy(UnboundedSender<ServerEvent>);

    impl ClipboardMessageProxy for Proxy {
        fn send_clipboard_message(&self, message: ClipboardMessage) {
            let _ = self.0.send(ServerEvent::Clipboard(message));
        }
    }

    impl ServerEventSender for Clipboard {
        fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
            self.0 = LinuxClipboard::new(Proxy(sender))
                .inspect_err(|error| println!("no clipboard: {error}"))
                .ok();
        }
    }

    impl CliprdrBackendFactory for Clipboard {
        fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
            let mut backend = match &self.0 {
                Some(clipboard) => clipboard.backend_factory().build_cliprdr_backend(),
                None => StubClipboard::new().backend_factory().build_cliprdr_backend(),
            };
            // Only clients are asked for this, and copies are not announced before it.
            backend.on_request_format_list();
            backend
        }
    }

    impl CliprdrServerFactory for Clipboard {}
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port = std::env::args().skip(1).find(|arg| arg != "--still");
    let port: u16 = port.map_or(Ok(3390), |port| port.parse())?;
    let identity = rcgen::generate_simple_self_signed(vec!["srdp-test".to_owned()])?;
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], key.into())?;
    let public_key = rcgen::PublicKeyData::der_bytes(&identity.signing_key).to_vec();

    let desktop = Desktop {
        size: Arc::new(Mutex::new(DesktopSize { width: 1280, height: 720 })),
        resized: Arc::default(),
    };
    #[cfg(target_os = "linux")]
    let clipboard = Some(Box::<clipboard::Clipboard>::default() as Box<dyn CliprdrServerFactory>);
    #[cfg(not(target_os = "linux"))]
    let clipboard = None;

    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], port))
        .with_hybrid(TlsAcceptor::from(Arc::new(tls)), public_key)
        .with_input_handler(Input)
        .with_display_handler(desktop)
        .with_cliprdr_factory(clipboard)
        // Lets a dropped client come back, like Windows does.
        .with_auto_reconnect_cookie(Some(ServerAutoReconnect { logon_id: 1, random_bits: [0; 16] }))
        .with_honor_client_desktop_size(Some(DesktopSize { width: 8192, height: 8192 }))
        .build();
    server.set_credentials(Some(Credentials {
        username: "test".into(),
        password: "test".into(),
        domain: None,
    }));
    println!("listening on localhost:{port}, user test, password test");
    server.run().await?;
    Ok(())
}
