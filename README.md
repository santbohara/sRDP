# sRDP

Secure RDP: a simple, fast Remote Desktop client. It works like Remote Desktop Connection on
Windows: type a computer name, press Connect, and the session opens in full screen.

## Features

- Full screen by default, or a window. The remote desktop follows the size of the window.
- Connection bar in full screen and in a window, where it slides in when the mouse touches the top.
- Multiple saved computers, and standard `.rdp` files.
- With several monitors, a full screen session opens on the one last used for that computer, or on one
  you choose under Options, Display.
- Shared clipboard for text and images, remote sound, and an optional shared home folder.
- Alt+Tab and other system shortcuts go to the remote computer in full screen.
- Remote Desktop Gateway, and automatic reconnecting when the server supports it.
- Network Level Authentication. A password is asked for only after the remote computer answers, and
  an unknown certificate is never trusted without a question.
- Passwords are kept in the system keyring, never in a file.
- Light and dark theme, following the system or chosen by hand.

sRDP is at an early stage and is developed on Linux first.

## Usage

```
srdp                          open the connect window
srdp office-pc                connect to a computer
srdp office-pc:3390           use another port than 3389
srdp work.rdp                 connect with a saved file
srdp /v:office-pc /w:1280 /h:720
```

| Keys in a session | Action |
| --- | --- |
| Ctrl+Alt+Break | Enter or leave full screen. Maximizing the window also enters it |
| Ctrl+Alt+Home | Show the connection bar |
| Ctrl+Alt+End | Send Ctrl+Alt+Delete |

## Build

Needs Rust 1.94 or newer. Sound also needs CMake and the ALSA headers, on Fedora
`sudo dnf install cmake alsa-lib-devel`.

```
cargo build --release
```

Without sound:

```
cargo build --release --no-default-features
```

To make an RPM in `target/generate-rpm`, build the release first, then:

```
cargo install cargo-generate-rpm
packaging/third-party-licenses.py target/THIRD-PARTY-LICENSES
cargo generate-rpm
```

`cargo run --example test_server` starts a local server with a test picture, for trying the client
without a Windows computer.

## License

MIT. The user interface is made with [Slint](https://slint.dev), and the protocol is
[IronRDP](https://github.com/Devolutions/IronRDP).
