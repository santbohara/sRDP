//! Turns local keyboard and mouse events into RDP input.

use std::collections::VecDeque;

use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_input::{Database, MouseButton, MousePosition, Operation, WheelRotations};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_pdu::input::mouse::PointerFlags;
use slint::winit_030::winit::event::MouseButton as LocalButton;
use slint::winit_030::winit::keyboard::KeyCode;

use crate::keymap::scancode;

/// One notch of a mouse wheel.
const NOTCH: f64 = 120.0;
/// Touchpad scrolling is sent in steps of a quarter notch.
const STEP: f64 = NOTCH / 4.0;
/// The most events one input message can hold in its short form.
const BATCH: usize = 15;

/// Key combinations handled here instead of on the remote computer, as in the Windows client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    ToggleFullScreen,
    ShowBar,
}

pub struct Input {
    state: Database,
    sender: RdpInputSender,
    /// Events the session was too busy to accept. Key releases must never be lost.
    queue: VecDeque<FastPathInputEvent>,
    scroll: (f64, f64),
}

impl Input {
    pub fn new(sender: RdpInputSender) -> Self {
        Self { state: Database::new(), sender, queue: VecDeque::new(), scroll: (0.0, 0.0) }
    }

    pub fn key(&mut self, key: KeyCode, pressed: bool) -> Option<Shortcut> {
        if pressed
            && self.held(KeyCode::ControlLeft, KeyCode::ControlRight)
            && self.held(KeyCode::AltLeft, KeyCode::AltRight)
        {
            match key {
                KeyCode::Pause => return Some(Shortcut::ToggleFullScreen),
                KeyCode::Home => return Some(Shortcut::ShowBar),
                KeyCode::End => {
                    if let Some(delete) = scancode(KeyCode::Delete) {
                        self.apply([Operation::KeyPressed(delete), Operation::KeyReleased(delete)]);
                    }
                    return None;
                }
                _ => {}
            }
        }
        if let Some(code) = scancode(key) {
            self.apply([if pressed { Operation::KeyPressed(code) } else { Operation::KeyReleased(code) }]);
        }
        None
    }

    fn held(&self, left: KeyCode, right: KeyCode) -> bool {
        [left, right].into_iter().filter_map(scancode).any(|code| self.state.is_key_pressed(code))
    }

    pub fn mouse_move(&mut self, (x, y): (u16, u16)) {
        self.apply([Operation::MouseMove(MousePosition { x, y })]);
    }

    pub fn mouse_button(&mut self, button: LocalButton, pressed: bool) {
        let button = match button {
            LocalButton::Left => MouseButton::Left,
            LocalButton::Right => MouseButton::Right,
            LocalButton::Middle => MouseButton::Middle,
            LocalButton::Back => MouseButton::X1,
            LocalButton::Forward => MouseButton::X2,
            LocalButton::Other(_) => return,
        };
        self.apply([if pressed {
            Operation::MouseButtonPressed(button)
        } else {
            Operation::MouseButtonReleased(button)
        }]);
    }

    /// Scrolls by wheel notches: positive is right and up.
    pub fn scroll(&mut self, right: f64, up: f64) {
        let take = |total: &mut f64, delta: f64| {
            *total += delta * NOTCH;
            let units = (*total / STEP).trunc() * STEP;
            *total -= units;
            units.clamp(-NOTCH * 2.0, NOTCH * 2.0) as i16
        };
        let units = [(false, take(&mut self.scroll.0, right)), (true, take(&mut self.scroll.1, up))];
        for (is_vertical, rotation_units) in units {
            if rotation_units != 0 {
                self.apply([Operation::WheelRotations(WheelRotations { is_vertical, rotation_units })]);
            }
        }
    }

    /// Releases everything, so no key stays down when the window loses the keyboard.
    pub fn release_all(&mut self) {
        let events = self.state.release_all();
        self.push(events);
    }

    /// Sends waiting events. Returns `false` while some are still waiting.
    pub fn flush(&mut self) -> bool {
        while !self.queue.is_empty() {
            let Ok(permit) = self.sender.try_reserve() else {
                return false;
            };
            let count = self.queue.len().min(BATCH);
            permit.send(RdpInputEvent::FastPath(self.queue.drain(..count).collect()));
        }
        true
    }

    fn apply(&mut self, operations: impl IntoIterator<Item = Operation>) {
        let events = self.state.apply(operations);
        self.push(events);
    }

    fn push(&mut self, events: impl IntoIterator<Item = FastPathInputEvent>) {
        for event in events {
            // Only the latest of several waiting mouse positions matters.
            if is_move(&event) && self.queue.back().is_some_and(is_move) {
                self.queue.pop_back();
            }
            self.queue.push_back(event);
        }
        self.flush();
    }
}

fn is_move(event: &FastPathInputEvent) -> bool {
    matches!(event, FastPathInputEvent::MouseEvent(mouse) if mouse.flags == PointerFlags::MOVE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_pdu::input::fast_path::KeyboardFlags;

    fn sent(receiver: &mut tokio::sync::mpsc::Receiver<RdpInputEvent>) -> Vec<FastPathInputEvent> {
        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            if let RdpInputEvent::FastPath(batch) = event {
                events.extend(batch);
            }
        }
        events
    }

    fn keys(events: &[FastPathInputEvent]) -> Vec<(u8, bool)> {
        events
            .iter()
            .filter_map(|event| match event {
                FastPathInputEvent::KeyboardEvent(flags, code) => {
                    Some((*code, !flags.contains(KeyboardFlags::RELEASE)))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn ctrl_alt_end_sends_ctrl_alt_delete() {
        let (sender, mut receiver) = RdpInputSender::channel(16);
        let mut input = Input::new(sender);
        input.key(KeyCode::ControlLeft, true);
        input.key(KeyCode::AltLeft, true);
        assert_eq!(input.key(KeyCode::End, true), None);
        input.key(KeyCode::End, false);
        assert_eq!(keys(&sent(&mut receiver)), [(0x1D, true), (0x38, true), (0x53, true), (0x53, false)]);
    }

    #[test]
    fn client_shortcuts_stay_local() {
        let (sender, mut receiver) = RdpInputSender::channel(16);
        let mut input = Input::new(sender);
        assert_eq!(input.key(KeyCode::Home, true), None);
        input.key(KeyCode::Home, false);
        input.key(KeyCode::ControlRight, true);
        input.key(KeyCode::AltLeft, true);
        sent(&mut receiver);
        assert_eq!(input.key(KeyCode::Pause, true), Some(Shortcut::ToggleFullScreen));
        assert_eq!(input.key(KeyCode::Home, true), Some(Shortcut::ShowBar));
        assert!(sent(&mut receiver).is_empty());
    }

    #[test]
    fn a_full_queue_loses_no_key_and_merges_moves() {
        let (sender, mut receiver) = RdpInputSender::channel(1);
        let mut input = Input::new(sender);
        input.key(KeyCode::KeyA, true);
        for x in 1..50 {
            input.mouse_move((x, 1));
        }
        input.key(KeyCode::KeyA, false);
        assert!(!input.flush());
        let mut events = sent(&mut receiver);
        assert!(input.flush());
        events.extend(sent(&mut receiver));
        assert_eq!(keys(&events), [(0x1E, true), (0x1E, false)]);
        let moves: Vec<_> = events.iter().filter(|event| is_move(event)).collect();
        assert_eq!(moves.len(), 1);
        assert!(matches!(moves[0], FastPathInputEvent::MouseEvent(mouse) if mouse.x_position == 49));
    }

    #[test]
    fn losing_focus_releases_keys() {
        let (sender, mut receiver) = RdpInputSender::channel(16);
        let mut input = Input::new(sender);
        input.key(KeyCode::AltLeft, true);
        input.release_all();
        assert_eq!(keys(&sent(&mut receiver)), [(0x38, true), (0x38, false)]);
        input.key(KeyCode::AltLeft, false);
        assert!(sent(&mut receiver).is_empty());
    }

    #[test]
    fn small_scrolls_add_up() {
        let (sender, mut receiver) = RdpInputSender::channel(16);
        let mut input = Input::new(sender);
        let units = |events: Vec<FastPathInputEvent>| -> Vec<i16> {
            events
                .iter()
                .filter_map(|event| match event {
                    FastPathInputEvent::MouseEvent(mouse) => Some(mouse.number_of_wheel_rotation_units),
                    _ => None,
                })
                .collect()
        };
        input.scroll(0.0, 0.1);
        input.scroll(0.0, 0.1);
        assert!(sent(&mut receiver).is_empty());
        input.scroll(0.0, 0.1);
        assert_eq!(units(sent(&mut receiver)), [30]);
        input.scroll(0.0, -1.0);
        assert_eq!(units(sent(&mut receiver)), [-90]);
    }
}
