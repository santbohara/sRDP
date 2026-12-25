//! Connection settings, stored as standard `.rdp` files.

use std::path::Path;

use anyhow::{Context as _, bail};
use ironrdp_propertyset::PropertySet;

pub const DEFAULT_PORT: u16 = 3389;

/// Where a full screen session opens. Other clients ignore this property.
const MONITOR_KEY: &str = "srdp monitor";

/// The monitor for a new full screen session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Monitor {
    /// Where the last session with the same computer was.
    Last,
    /// Where the connect window is.
    Same,
    Named(String),
}

/// Settings of one connection. Unknown `.rdp` properties are kept when saving.
#[derive(Clone, Debug)]
pub struct Profile {
    props: PropertySet,
}

/// The defaults of the Windows client, plus sizing the remote desktop to the window.
const DEFAULTS: &[(&str, i64)] = &[
    ("screen mode id", 2),
    ("session bpp", 32),
    ("smart sizing", 1),
    ("dynamic resolution", 1),
    ("displayconnectionbar", 1),
    ("pinconnectionbar", 1),
    ("audiomode", 0),
    ("audiocapturemode", 0),
    ("keyboardhook", 2),
    ("redirectclipboard", 1),
    ("connection type", 7),
    ("allow font smoothing", 1),
    ("allow desktop composition", 1),
    ("disable wallpaper", 0),
    ("disable full window drag", 0),
    ("disable menu anims", 0),
    ("disable themes", 0),
    ("autoreconnection enabled", 1),
    ("authentication level", 2),
];

impl Default for Profile {
    fn default() -> Self {
        let mut props = PropertySet::new();
        for (key, value) in DEFAULTS {
            props.insert((*key).to_owned(), *value);
        }
        Self { props }
    }
}

impl Profile {
    /// Reads `.rdp` text. Lines that are not understood are skipped, as the Windows client does.
    pub fn parse(text: &str) -> Self {
        let mut profile = Self::default();
        for line in text.lines() {
            let mut parts = line.trim_end_matches('\r').splitn(3, ':');
            let (Some(key), Some(kind), Some(value)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let key = key.trim().to_lowercase();
            match kind {
                "i" => {
                    if let Ok(value) = value.trim().parse::<i64>() {
                        profile.props.insert(key, value);
                    }
                }
                "s" => {
                    profile.props.insert(key, value.to_owned());
                }
                _ => {}
            }
        }
        profile
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("Can't open {}", path.display()))?;
        if bytes.len() > 1024 * 1024 {
            bail!("{} is not a Remote Desktop file", path.display());
        }
        let profile = Self::parse(&decode(&bytes));
        Ok(profile)
    }

    /// Writes the profile. Passwords are never included.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        crate::store::write_private(path, self.to_text().as_bytes())
            .with_context(|| format!("Can't save {}", path.display()))
    }

    pub fn to_text(&self) -> String {
        let mut props = self.props.clone();
        for key in ["cleartextpassword", "gatewaypassword", "password 51"] {
            props.remove(key);
        }
        ironrdp_rdpfile::write(&props).replace('\n', "\r\n")
    }

    pub fn props(&self) -> &PropertySet {
        &self.props
    }

    pub fn text(&self, key: &str) -> &str {
        self.props.get::<&str>(key).unwrap_or_default()
    }

    pub fn int(&self, key: &str) -> i64 {
        self.props.get::<i64>(key).unwrap_or_default()
    }

    pub fn flag(&self, key: &str) -> bool {
        self.int(key) != 0
    }

    /// Sets a text property. An empty value removes it.
    pub fn set_text(&mut self, key: &str, value: &str) {
        let value = value.trim();
        if value.is_empty() {
            self.props.remove(key);
        } else {
            self.props.insert(key.to_owned(), value.to_owned());
        }
    }

    pub fn set_int(&mut self, key: &str, value: i64) {
        self.props.insert(key.to_owned(), value);
    }

    pub fn set_flag(&mut self, key: &str, value: bool) {
        self.set_int(key, i64::from(value));
    }

    pub fn full_screen(&self) -> bool {
        self.int("screen mode id") != 1
    }

    /// The fixed desktop size, when the session is not full screen.
    pub fn window_size(&self) -> Option<(u32, u32)> {
        if self.full_screen() {
            return None;
        }
        let side = |key| u32::try_from(self.int(key)).ok().filter(|v| (200..=8192).contains(v));
        Some((side("desktopwidth")?, side("desktopheight")?))
    }

    pub fn monitor(&self) -> Monitor {
        match self.text(MONITOR_KEY) {
            "" => Monitor::Last,
            "*" => Monitor::Same,
            name => Monitor::Named(name.to_owned()),
        }
    }

    pub fn set_monitor(&mut self, monitor: &Monitor) {
        self.set_text(
            MONITOR_KEY,
            match monitor {
                Monitor::Last => "",
                Monitor::Same => "*",
                Monitor::Named(name) => name,
            },
        );
    }

    /// The computer and port to connect to.
    pub fn address(&self) -> anyhow::Result<Address> {
        let mut address = Address::parse(self.text("full address"))?;
        if address.port.is_none() {
            address.port = u16::try_from(self.int("server port")).ok().filter(|p| *p != 0);
        }
        Ok(address)
    }
}

/// A computer name or IP address with an optional port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub host: String,
    pub port: Option<u16>,
}

impl Address {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        if text.is_empty() {
            bail!("Enter the name or IP address of the remote computer.");
        }
        if text.contains(|c: char| c.is_whitespace() || c.is_control() || "/\\@?#".contains(c)) {
            bail!("\u{201c}{text}\u{201d} is not a valid computer name.");
        }
        let port = |port: &str| {
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .with_context(|| format!("\u{201c}{port}\u{201d} is not a valid port number."))
        };

        let (host, port) = if let Some(rest) = text.strip_prefix('[') {
            let (host, tail) =
                rest.split_once(']').context("The IPv6 address is missing a \u{201c}]\u{201d}.")?;
            match tail.strip_prefix(':') {
                Some(value) => (host, Some(port(value)?)),
                None if tail.is_empty() => (host, None),
                None => bail!("\u{201c}{text}\u{201d} is not a valid computer name."),
            }
        } else {
            match text.split_once(':') {
                // More than one colon without brackets is a plain IPv6 address.
                Some((_, tail)) if tail.contains(':') => (text, None),
                Some((host, value)) => (host, Some(port(value)?)),
                None => (text, None),
            }
        };
        if host.is_empty() {
            bail!("Enter the name or IP address of the remote computer.");
        }
        if host.contains(':') && host.parse::<std::net::Ipv6Addr>().is_err() {
            bail!("\u{201c}{host}\u{201d} is not a valid IPv6 address.");
        }
        Ok(Self { host: host.to_owned(), port })
    }

    pub fn port(&self) -> u16 {
        self.port.unwrap_or(DEFAULT_PORT)
    }
}

/// Splits `DOMAIN\user`. Names such as `user@example.com` are kept whole.
pub fn split_user(user: &str) -> (Option<&str>, &str) {
    match user.trim().split_once('\\') {
        Some((domain, name)) if !domain.is_empty() => (Some(domain), name),
        Some((_, name)) => (None, name),
        None => (None, user.trim()),
    }
}

/// The Windows client saves UTF-16 with a byte order mark; other tools write UTF-8.
fn decode(bytes: &[u8]) -> String {
    let utf16 = |read: fn([u8; 2]) -> u16, body: &[u8]| {
        let units: Vec<u16> = body.as_chunks().0.iter().copied().map(read).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, body @ ..] => utf16(u16::from_le_bytes, body),
        [0xFE, 0xFF, body @ ..] => utf16(u16::from_be_bytes, body),
        [0xEF, 0xBB, 0xBF, body @ ..] => String::from_utf8_lossy(body).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_full_screen_and_fitted() {
        let profile = Profile::default();
        assert!(profile.full_screen());
        assert!(profile.flag("dynamic resolution"));
        assert_eq!(profile.window_size(), None);
    }

    #[test]
    fn reads_windows_utf16_files() {
        let text = "full address:s:server01:3390\r\nscreen mode id:i:1\r\ndesktopwidth:i:1280\r\n\
                    desktopheight:i:720\r\npassword 51:b:0102\r\nkdcproxyname:s:\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let profile = Profile::parse(&decode(&bytes));
        let address = profile.address().unwrap();
        assert_eq!((address.host.as_str(), address.port()), ("server01", 3390));
        assert_eq!(profile.window_size(), Some((1280, 720)));
    }

    #[test]
    fn unknown_properties_survive_and_passwords_do_not() {
        let profile = Profile::parse("vendor key:s:keep me\nClearTextPassword:s:hunter2\n");
        let text = profile.to_text();
        assert!(text.contains("vendor key:s:keep me\r\n"));
        assert!(!text.contains("hunter2"));
        let again = Profile::parse(&text);
        assert_eq!(again.text("vendor key"), "keep me");
    }

    #[test]
    fn monitor_is_kept_in_files() {
        let mut profile = Profile::default();
        assert_eq!(profile.monitor(), Monitor::Last);
        for monitor in [Monitor::Named("DP-3".into()), Monitor::Same, Monitor::Last] {
            profile.set_monitor(&monitor);
            assert_eq!(Profile::parse(&profile.to_text()).monitor(), monitor);
        }
    }

    #[test]
    fn parses_addresses() {
        let ok = |text: &str| {
            let a = Address::parse(text).unwrap();
            (a.host, a.port)
        };
        assert_eq!(ok(" pc-1 "), ("pc-1".into(), None));
        assert_eq!(ok("10.0.0.5:3390"), ("10.0.0.5".into(), Some(3390)));
        assert_eq!(ok("fe80::1"), ("fe80::1".into(), None));
        assert_eq!(ok("[fe80::1]:3390"), ("fe80::1".into(), Some(3390)));
        for bad in ["", "  ", "a b", "pc:0", "pc:99999", "[fe80::1", "host/path", ":3389", "a:b:c"] {
            assert!(Address::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn splits_domain_users() {
        assert_eq!(split_user(r"CORP\ann"), (Some("CORP"), "ann"));
        assert_eq!(split_user("ann@corp.example"), (None, "ann@corp.example"));
        assert_eq!(split_user(r".\ann"), (Some("."), "ann"));
        assert_eq!(split_user("ann"), (None, "ann"));
    }
}
