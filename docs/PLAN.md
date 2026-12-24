# sRDP plan

sRDP stands for "secure RDP". The command, package and settings folder are `srdp`.

Goal: the simplicity of the Windows Remote Desktop Connection app on Linux, Windows and macOS,
with a modern look, a small download and low memory use.

## Principles

- Same flow as `mstsc`: type a computer name, press Connect, get a full screen session.
- Every option lives behind "Show Options". Nothing else is on screen by default.
- Standard `.rdp` files are the native profile format, so files move to and from Windows.
- No option is shown unless it works.

## Architecture

| Part | Choice | Why |
| --- | --- | --- |
| Protocol | IronRDP (`ironrdp-client`) | Pure Rust, maintained, no C libraries to ship |
| UI | Slint, Fluent style | Close to the Windows look, light and dark, small binary |
| Rendering | Slint software renderer | No GPU driver loaded, so memory stays low |
| Passwords | System keyring | Never written to disk by sRDP |

| Module | Role |
| --- | --- |
| `profile` | `.rdp` load, save and typed settings |
| `store` | Config folder, recent computers, trusted certificates, chosen theme |
| `secrets` | Keyring access |
| `engine` | Runs the RDP client on its own threads and reports events |
| `frame` | Remote desktop picture, split into tiles so only changed parts are redrawn |
| `input`, `keymap` | Local keyboard and mouse to RDP input |
| `grab` | Sends system shortcuts such as Alt+Tab to the remote computer |
| `session` | The remote desktop window and connection bar |
| `app` | The connect window and the overall flow |

`ui/theme.slint` holds the sizes, colors and shared parts of the windows. Every page is 480 px wide,
has its content in the middle, and ends in a footer with one centered or two equal buttons.

## Milestones

1. **0.1** Connect window, credentials and certificate prompts, full screen session with dynamic
   resize, connection bar, clipboard, sound, home folder sharing, gateway, `.rdp` files.
   RPM for local testing.
2. **0.2** Repository, CI, and packages: rpm, deb, AppImage, exe, dmg.
3. **Later** Multiple monitors, printers, smart cards, system shortcuts on Windows and macOS,
   H.264 graphics, translations.

## Known limits

- Automatic reconnecting needs a server that sends a reconnect cookie, as Windows does. Without
  one, a lost connection ends the session with a message.
- `ironrdp-client` 0.3 has no clipboard on macOS. A backend exists in `ironrdp-cliprdr-native` and
  has to be connected by hand.
- Sound needs CMake (for Opus) and the ALSA headers at build time.
