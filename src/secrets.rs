//! Saved passwords, kept in the system keyring and nowhere else.

use anyhow::{Context as _, anyhow};

const SERVICE: &str = "sRDP";

fn entry(computer: &str, user: &str) -> anyhow::Result<keyring::Entry> {
    let account = format!("{}@{}", user.to_lowercase(), computer.to_lowercase());
    keyring::Entry::new(SERVICE, &account).map_err(|error| match error {
        keyring::Error::NoDefaultStore => anyhow!("no system keyring is running"),
        error => error.into(),
    })
}

/// Calls here can wait for the user to unlock the keyring, so keep them off the UI thread.
pub fn load(computer: &str, user: &str) -> Option<String> {
    entry(computer, user).ok()?.get_password().ok()
}

pub fn save(computer: &str, user: &str, password: &str) -> anyhow::Result<()> {
    entry(computer, user)
        .and_then(|entry| Ok(entry.set_password(password)?))
        .context("The password could not be saved")
}

pub fn delete(computer: &str, user: &str) {
    if let Ok(entry) = entry(computer, user) {
        let _ = entry.delete_credential();
    }
}
