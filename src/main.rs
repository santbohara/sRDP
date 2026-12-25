#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod engine;
mod frame;
mod grab;
mod input;
mod keymap;
mod profile;
mod repaint;
mod secrets;
mod session;
mod store;

slint::include_modules!();

use std::io::BufRead as _;
use std::path::PathBuf;
use std::process::ExitCode;

use app::Launch;
use profile::Profile;

const HELP: &str = "\
sRDP - secure RDP, a simple and fast Remote Desktop client

Usage: srdp [FILE.rdp | COMPUTER[:PORT]] [OPTIONS]

Without a computer or file, the connect window opens.

Options:
  -v, /v:COMPUTER      Connect to this computer
  -u, /u:USER          User name, such as DOMAIN\\user
  -f, /f               Start in full screen
  -w, /w:WIDTH         Width of the session window
  -h, /h:HEIGHT        Height of the session window
      /admin           Connect to the administrative session
      --edit           Open the file in the connect window without connecting
      --password-stdin Read the password from standard input
      --version        Show the version
      --help           Show this help
";

fn main() -> ExitCode {
    let launch = match parse(std::env::args().skip(1)) {
        Ok(Command::Run(launch)) => *launch,
        Ok(Command::Print(text)) => {
            println!("{}", text.trim_end());
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("srdp: {error:#}");
            return ExitCode::from(2);
        }
    };
    match start(launch) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("srdp: {error}");
            ExitCode::FAILURE
        }
    }
}

fn start(launch: Launch) -> Result<(), slint::PlatformError> {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_custom_application_handler(session::EventHook)
        .with_winit_window_attributes_hook(session::choose_monitor)
        .select()?;
    slint::set_xdg_app_id("srdp")?;
    app::run(launch)
}

enum Command {
    Run(Box<Launch>),
    Print(String),
}

/// Accepts the switches of the Windows client next to the usual Unix form.
fn parse(args: impl Iterator<Item = String>) -> anyhow::Result<Command> {
    use anyhow::{Context as _, bail};

    let mut args = args;
    let mut file = None;
    let mut computer = None;
    let mut user = None;
    let mut size = (None, None);
    let (mut full_screen, mut admin, mut edit, mut read_password) = (false, false, false, false);

    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once(':') {
            Some((name, value)) if name.starts_with('/') && name.len() <= 2 => {
                (name.to_lowercase(), Some(value.to_owned()))
            }
            _ => (arg.clone(), None),
        };
        let mut value =
            || inline.clone().or_else(|| args.next()).with_context(|| format!("{arg} needs a value"));
        let side = |text: String| {
            text.parse::<i64>()
                .ok()
                .filter(|side| (200..=8192).contains(side))
                .with_context(|| format!("{text} is not a valid size"))
        };
        match name.as_str() {
            "--help" | "/?" => return Ok(Command::Print(HELP.into())),
            "--version" => return Ok(Command::Print(format!("srdp {}", env!("CARGO_PKG_VERSION")))),
            "-v" | "/v" => computer = Some(value()?),
            "-u" | "/u" => user = Some(value()?),
            "-w" | "/w" => size.0 = Some(side(value()?)?),
            "-h" | "/h" => size.1 = Some(side(value()?)?),
            "-f" | "/f" => full_screen = true,
            "/admin" | "--admin" => admin = true,
            "--edit" | "/edit" => edit = true,
            "--password-stdin" => read_password = true,
            _ if arg.to_lowercase().ends_with(".rdp") => file = Some(PathBuf::from(&arg)),
            _ if arg.starts_with('-') => bail!("unknown option {arg}; see --help"),
            _ if computer.is_none() => computer = Some(arg),
            _ => bail!("unexpected argument {arg}; see --help"),
        }
    }

    let mut profile = file.as_deref().map(Profile::load).transpose()?;
    if computer.is_some() || user.is_some() || full_screen || admin || size != (None, None) {
        let profile = profile.get_or_insert_default();
        if let Some(computer) = &computer {
            profile::Address::parse(computer)?;
            profile.set_text("full address", computer);
        }
        if let Some(user) = &user {
            profile.set_text("username", user);
        }
        if admin {
            profile.set_flag("administrative session", true);
        }
        match size {
            (Some(width), Some(height)) if !full_screen => {
                profile.set_int("screen mode id", 1);
                profile.set_int("desktopwidth", width);
                profile.set_int("desktopheight", height);
            }
            (None, None) => {}
            _ if full_screen => {}
            _ => bail!("give both the width and the height"),
        }
        if full_screen {
            profile.set_int("screen mode id", 2);
        }
    }

    let password = if read_password {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).context("can't read the password")?;
        Some(line.trim_end_matches(['\r', '\n']).to_owned())
    } else {
        None
    };
    let connect = !edit && (computer.is_some() || file.is_some());
    Ok(Command::Run(Box::new(Launch { profile, file, connect, password })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(args: &[&str]) -> anyhow::Result<Launch> {
        match parse(args.iter().map(|arg| (*arg).to_owned()))? {
            Command::Run(launch) => Ok(*launch),
            Command::Print(text) => anyhow::bail!(text),
        }
    }

    #[test]
    fn windows_and_unix_switches_agree() {
        for args in [
            &["/v:pc:3390", "/u:ann", "/w:1280", "/h:720"][..],
            &["pc:3390", "-u", "ann", "-w", "1280", "-h", "720"],
        ] {
            let launch = launch(args).unwrap();
            let profile = launch.profile.unwrap();
            assert!(launch.connect);
            assert_eq!(profile.text("full address"), "pc:3390");
            assert_eq!(profile.text("username"), "ann");
            assert_eq!(profile.window_size(), Some((1280, 720)));
        }
    }

    #[test]
    fn no_arguments_open_the_window() {
        let launch = launch(&[]).unwrap();
        assert!(!launch.connect && launch.profile.is_none());
    }

    #[test]
    fn mistakes_are_reported() {
        for args in [
            &["--nope"][..],
            &["-u"],
            &["pc", "-w", "1280"],
            &["pc", "-w", "9", "-h", "9"],
            &["a", "b"],
            &["missing.rdp"],
        ] {
            assert!(launch(args).is_err(), "{args:?}");
        }
    }
}
