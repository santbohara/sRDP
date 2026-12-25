//! Files sRDP keeps between runs: the default profile, recent computers and trusted certificates.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::profile::Profile;

const MAX_RECENT: usize = 10;

pub fn config_dir() -> PathBuf {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let home = || var("HOME").unwrap_or_else(|| PathBuf::from("."));
    if cfg!(windows) {
        var("APPDATA").unwrap_or_else(|| PathBuf::from(".")).join("sRDP")
    } else if cfg!(target_os = "macos") {
        home().join("Library/Application Support/sRDP")
    } else {
        var("XDG_CONFIG_HOME")
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home().join(".config"))
            .join("srdp")
    }
}

/// Replaces a file in one step, readable only by the current user.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(name);
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

/// A computer used before, with the user name entered for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recent {
    pub computer: String,
    pub user: String,
    /// A password was saved, so the keyring is only opened when it has something to offer.
    pub saved: bool,
    /// The monitor its session was last on.
    pub monitor: String,
}

/// What is known about a server certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    Unknown,
    Trusted,
    /// Another certificate was trusted for this computer before.
    Changed,
}

/// Keeps the columns and lines of a file apart.
fn clean(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ").trim().to_owned()
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn default_profile(&self) -> Profile {
        Profile::load(&self.dir.join("Default.rdp")).unwrap_or_default()
    }

    pub fn save_default_profile(&self, profile: &Profile) {
        self.report("Default.rdp", profile.to_text());
    }

    /// `light`, `dark`, or nothing to follow the system.
    pub fn appearance(&self) -> String {
        self.read("appearance").trim().to_owned()
    }

    pub fn save_appearance(&self, name: &str) {
        self.report("appearance", format!("{name}\n"));
    }

    pub fn recent(&self) -> Vec<Recent> {
        self.read("recent")
            .lines()
            .filter_map(|line| {
                let mut parts = line.split('\t');
                let computer = parts.next().filter(|name| !name.is_empty())?.to_owned();
                let user = parts.next().unwrap_or_default().to_owned();
                let saved = parts.next() == Some("saved");
                let monitor = parts.next().unwrap_or_default().to_owned();
                Some(Recent { computer, user, saved, monitor })
            })
            .take(MAX_RECENT)
            .collect()
    }

    /// Moves a computer to the top of the recent list.
    pub fn remember(&self, computer: &str, user: &str, saved: bool) {
        let mut recent = self.recent();
        let monitor = self.find(computer).map(|old| old.monitor).unwrap_or_default();
        let entry = Recent { computer: clean(computer), user: clean(user), saved, monitor };
        recent.retain(|old| !old.computer.eq_ignore_ascii_case(&entry.computer));
        recent.insert(0, entry);
        recent.truncate(MAX_RECENT);
        self.write_recent(&recent);
    }

    /// Notes the monitor of a session, for computers in the recent list.
    pub fn remember_monitor(&self, computer: &str, monitor: &str) {
        let mut recent = self.recent();
        let Some(entry) = recent.iter_mut().find(|r| r.computer.eq_ignore_ascii_case(computer.trim())) else {
            return;
        };
        let monitor = clean(monitor);
        if entry.monitor != monitor {
            entry.monitor = monitor;
            self.write_recent(&recent);
        }
    }

    pub fn find(&self, computer: &str) -> Option<Recent> {
        self.recent().into_iter().find(|r| r.computer.eq_ignore_ascii_case(computer.trim()))
    }

    pub fn forget(&self, computer: &str) {
        let mut recent = self.recent();
        recent.retain(|old| !old.computer.eq_ignore_ascii_case(computer));
        self.write_recent(&recent);
    }

    fn write_recent(&self, recent: &[Recent]) {
        let text = recent
            .iter()
            .map(|r| {
                let saved = if r.saved { "saved" } else { "" };
                format!("{}\t{}\t{saved}\t{}\n", r.computer, r.user, r.monitor)
            })
            .collect();
        self.report("recent", text);
    }

    pub fn trust(&self, endpoint: &str, fingerprint: &str) -> Trust {
        match self.trusted_fingerprint(endpoint) {
            None => Trust::Unknown,
            Some(known) if known == fingerprint => Trust::Trusted,
            Some(_) => Trust::Changed,
        }
    }

    pub fn add_trusted(&self, endpoint: &str, fingerprint: &str) {
        let endpoint = endpoint.to_lowercase();
        let mut text: String = self
            .read("trusted_certificates")
            .lines()
            .filter(|line| line.split_once(' ').is_some_and(|(name, _)| name != endpoint))
            .map(|line| format!("{line}\n"))
            .collect();
        text.push_str(&format!("{endpoint} {fingerprint}\n"));
        self.report("trusted_certificates", text);
    }

    fn trusted_fingerprint(&self, endpoint: &str) -> Option<String> {
        let endpoint = endpoint.to_lowercase();
        self.read("trusted_certificates").lines().find_map(|line| {
            let (name, fingerprint) = line.split_once(' ')?;
            (name == endpoint).then(|| fingerprint.trim().to_owned())
        })
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    /// Losing these files is an inconvenience, not a reason to stop connecting.
    fn report(&self, name: &str, text: String) {
        if let Err(error) = write_private(&self.dir.join(name), text.as_bytes()) {
            eprintln!("srdp: can't save {name}: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(Store);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("srdp-test-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(Store::new(dir))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0.dir);
        }
    }

    #[test]
    fn recent_computers_are_unique_and_newest_first() {
        let scratch = Scratch::new("recent");
        let store = &scratch.0;
        for i in 0..12 {
            store.remember(&format!("pc{i}"), "ann", false);
        }
        store.remember("PC5", "bob\tx", true);
        let recent = store.recent();
        assert_eq!(recent.len(), MAX_RECENT);
        let newest =
            Recent { computer: "PC5".into(), user: "bob x".into(), saved: true, monitor: String::new() };
        assert_eq!(recent[0], newest);
        assert_eq!(recent.iter().filter(|r| r.computer.eq_ignore_ascii_case("pc5")).count(), 1);
        assert!(store.find(" pc5 ").is_some_and(|r| r.saved));
        store.forget("pc5");
        assert!(store.recent().iter().all(|r| !r.computer.eq_ignore_ascii_case("pc5")));
    }

    #[test]
    fn monitors_belong_to_computers() {
        let scratch = Scratch::new("monitor");
        let store = &scratch.0;
        let monitor = |computer| store.find(computer).map(|r| r.monitor);
        // A list written by an older version has no monitors.
        store.report("recent", "old\tann\tsaved\npc\tbob\t\n".into());
        assert_eq!(monitor("old").as_deref(), Some(""));
        store.remember_monitor("PC", "DP-3");
        store.remember("pc", "eve", true);
        assert_eq!(monitor("pc").as_deref(), Some("DP-3"));
        assert!(store.find("old").is_some_and(|r| r.saved && r.monitor.is_empty()));
        store.remember_monitor("unknown", "DP-3");
        assert_eq!(monitor("unknown"), None);
    }

    #[test]
    fn changed_certificates_are_detected() {
        let scratch = Scratch::new("trust");
        let store = &scratch.0;
        assert_eq!(store.trust("pc:3389", "aa"), Trust::Unknown);
        store.add_trusted("PC:3389", "aa");
        assert_eq!(store.trust("pc:3389", "aa"), Trust::Trusted);
        assert_eq!(store.trust("pc:3389", "bb"), Trust::Changed);
        assert_eq!(store.trust("pc:3390", "aa"), Trust::Unknown);
        store.add_trusted("pc:3389", "bb");
        assert_eq!(store.trust("pc:3389", "bb"), Trust::Trusted);
    }

    #[cfg(unix)]
    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = Scratch::new("mode");
        scratch.0.remember("pc", "ann", false);
        let mode = std::fs::metadata(scratch.0.dir.join("recent")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
