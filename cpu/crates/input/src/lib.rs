//! `nexarch-input` — translate host `gfx_core::InputEvent`s into a stable,
//! XInput-shaped gamepad/keyboard state for guest code.
//!
//! The host (Android JNI, a desktop window, a replay file) pushes
//! [`InputEvent`]s into [`InputState::apply`]. The guest side then polls
//! [`InputState::xinput_get_state`], [`InputState::is_key_down`] and
//! [`InputState::pointer`]. Nothing here calls into the host, which keeps the
//! render thread free of JNI traffic.
//!
//! # Device mapping
//!
//! Four gamepad slots are exposed, matching XInput's four player slots:
//!
//! * Slot 0 is the keyboard gamepad. Key events are mapped to XInput button
//!   bits and triggers by [`key_to_button`] / [`key_to_trigger`].
//! * A pointer (touch or mouse) is assigned to the first free slot among
//!   1..=3 when it goes down. Its position drives the left stick; the primary
//!   pointer button drives the `A` bit. Pointer-up releases the slot.
//! * A fourth pointer is ignored; guests see at most four devices.
//! * `Pause` clears all keys, buttons, sticks and triggers (as Android does
//!   when the activity loses focus) and sets [`InputState::is_paused`].
//!   `Resume` clears the paused flag.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::similar_names)]

use gfx_core::InputEvent;

/// D-pad up (`XINPUT_GAMEPAD_DPAD_UP`).
pub const XINPUT_GAMEPAD_DPAD_UP: u16 = 0x0001;
/// D-pad down.
pub const XINPUT_GAMEPAD_DPAD_DOWN: u16 = 0x0002;
/// D-pad left.
pub const XINPUT_GAMEPAD_DPAD_LEFT: u16 = 0x0004;
/// D-pad right.
pub const XINPUT_GAMEPAD_DPAD_RIGHT: u16 = 0x0008;
/// Start button.
pub const XINPUT_GAMEPAD_START: u16 = 0x0010;
/// Back button.
pub const XINPUT_GAMEPAD_BACK: u16 = 0x0020;
/// Left thumbstick pressed.
pub const XINPUT_GAMEPAD_LEFT_THUMB: u16 = 0x0040;
/// Right thumbstick pressed.
pub const XINPUT_GAMEPAD_RIGHT_THUMB: u16 = 0x0080;
/// Left shoulder button.
pub const XINPUT_GAMEPAD_LEFT_SHOULDER: u16 = 0x0100;
/// Right shoulder button.
pub const XINPUT_GAMEPAD_RIGHT_SHOULDER: u16 = 0x0200;
/// A / Cross button.
pub const XINPUT_GAMEPAD_A: u16 = 0x1000;
/// B / Circle button.
pub const XINPUT_GAMEPAD_B: u16 = 0x2000;
/// X / Square button.
pub const XINPUT_GAMEPAD_X: u16 = 0x4000;
/// Y / Triangle button.
pub const XINPUT_GAMEPAD_Y: u16 = 0x8000;

/// Map a Windows virtual-key code to an XInput button bit.
///
/// The table covers the keys a touch-screen or keyboard-based title needs:
/// arrows to the D-pad, `Space`/`Z` to A, letters A/B/X/Y to their matching
/// face buttons, `Enter` to Start, `Escape` to Back, `Shift`/`Control` to the
/// shoulders, and `Q`/`E` to the triggers (see [`key_to_trigger`]).
#[must_use]
pub const fn key_to_button(vk: u8) -> Option<u16> {
    match vk {
        0x08 | 0x1B => Some(XINPUT_GAMEPAD_BACK), // VK_BACK, VK_ESCAPE
        0x0D => Some(XINPUT_GAMEPAD_START),       // VK_RETURN
        0x10 => Some(XINPUT_GAMEPAD_LEFT_SHOULDER), // VK_SHIFT
        0x11 => Some(XINPUT_GAMEPAD_RIGHT_SHOULDER), // VK_CONTROL
        0x20 | 0x5A => Some(XINPUT_GAMEPAD_A),    // VK_SPACE, 'Z'
        0x25 => Some(XINPUT_GAMEPAD_DPAD_LEFT),
        0x26 => Some(XINPUT_GAMEPAD_DPAD_UP),
        0x27 => Some(XINPUT_GAMEPAD_DPAD_RIGHT),
        0x28 => Some(XINPUT_GAMEPAD_DPAD_DOWN),
        0x41 | 0x58 => Some(XINPUT_GAMEPAD_X), // 'A', 'X'
        0x42 => Some(XINPUT_GAMEPAD_B),        // 'B'
        0x59 => Some(XINPUT_GAMEPAD_Y),        // 'Y'
        _ => None,
    }
}

/// Map a Windows virtual-key code to a gamepad trigger index (`0` = left,
/// `1` = right). `Q` and `E` are used because they sit above WASD.
#[must_use]
pub const fn key_to_trigger(vk: u8) -> Option<usize> {
    match vk {
        0x51 => Some(0), // 'Q'
        0x45 => Some(1), // 'E'
        _ => None,
    }
}

/// XInput-compatible controller snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gamepad {
    /// Bitmask of [`XINPUT_GAMEPAD_*`] buttons currently held.
    pub buttons: u16,
    /// Left stick, each axis in `-32768..=32767`.
    pub left_stick: (i16, i16),
    /// Right stick, each axis in `-32768..=32767`.
    pub right_stick: (i16, i16),
    /// Left trigger, `0..=255`.
    pub left_trigger: u8,
    /// Right trigger, `0..=255`.
    pub right_trigger: u8,
    /// Monotonic counter incremented whenever this device's state changes.
    pub packet: u32,
}

/// Aggregate host input state.
#[derive(Clone, Debug)]
pub struct InputState {
    keys: [bool; 256],
    pointer_pos: (f32, f32),
    size: (u32, u32),
    /// Slot currently owned by each active pointer id.
    pointers: [(u32, usize); 3],
    pointer_count: usize,
    gamepads: [Gamepad; 4],
    key_events: Vec<InputEvent>,
    scroll: f32,
    paused: bool,
}

impl Default for InputState {
    fn default() -> Self {
        Self::new()
    }
}

impl InputState {
    /// Create an empty state with a nominal `1280x720` coordinate space.
    #[must_use]
    pub fn new() -> Self {
        Self {
            keys: [false; 256],
            pointer_pos: (0.0, 0.0),
            size: (1280, 720),
            pointers: [(0, 0); 3],
            pointer_count: 0,
            gamepads: [Gamepad::default(); 4],
            key_events: Vec::new(),
            scroll: 0.0,
            paused: false,
        }
    }

    /// Apply one host event, updating keys, pointers and gamepads.
    pub fn apply(&mut self, event: InputEvent) {
        match event {
            InputEvent::PointerDown { pointer, x, y } => {
                self.pointer_pos = (x, y);
                let Some(slot) = self.acquire_pointer(pointer) else {
                    return;
                };
                self.pointers[slot - 1] = (pointer, slot);
                self.pointer_count += 1;
                let stick = self.stick(x, y);
                let pad = &mut self.gamepads[slot];
                pad.buttons |= XINPUT_GAMEPAD_A;
                pad.left_stick = stick;
                pad.packet = pad.packet.wrapping_add(1);
            }
            InputEvent::PointerMove { pointer, x, y } => {
                self.pointer_pos = (x, y);
                if let Some(slot) = self.slot_for_pointer(pointer) {
                    let stick = self.stick(x, y);
                    let pad = &mut self.gamepads[slot];
                    pad.left_stick = stick;
                    pad.packet = pad.packet.wrapping_add(1);
                }
            }
            InputEvent::PointerUp { pointer } => {
                if let Some(index) = self.pointers[..self.pointer_count]
                    .iter()
                    .position(|(id, _)| *id == pointer)
                {
                    let slot = self.pointers[index].1;
                    let pad = &mut self.gamepads[slot];
                    pad.buttons &= !XINPUT_GAMEPAD_A;
                    pad.left_stick = (0, 0);
                    pad.packet = pad.packet.wrapping_add(1);
                    self.pointers[index] = self.pointers[self.pointer_count - 1];
                    self.pointer_count -= 1;
                }
            }
            InputEvent::Key { code, pressed } => {
                let vk = u8::try_from(code).unwrap_or(u8::MAX);
                let changed = self.keys[usize::from(vk)] != pressed;
                self.keys[usize::from(vk)] = pressed;
                self.push_key_event(InputEvent::Key { code, pressed });
                if changed && !self.paused {
                    self.apply_key(vk, pressed);
                }
            }
            InputEvent::Scroll { dy } => {
                self.scroll += dy;
            }
            InputEvent::Resize { width, height } => {
                self.size = (width, height);
            }
            InputEvent::Pause => {
                self.paused = true;
                self.release_all();
            }
            InputEvent::Resume => {
                self.paused = false;
            }
        }
    }

    /// Replace a slot's gamepad snapshot from host input (physical
    /// controllers via the Android bridge). The packet counter
    /// increments only when the visible state actually changes.
    pub fn set_gamepad_state(&mut self, slot: u32, pad: Gamepad) {
        let Some(existing) = self.gamepads.get_mut(slot as usize) else {
            return;
        };
        if existing.buttons == pad.buttons
            && existing.left_stick == pad.left_stick
            && existing.right_stick == pad.right_stick
            && existing.left_trigger == pad.left_trigger
            && existing.right_trigger == pad.right_trigger
        {
            return;
        }
        let packet = existing.packet.wrapping_add(1);
        *existing = Gamepad {
            packet,
            ..pad
        };
    }

    /// Read a gamepad snapshot. Slots `0..4` are always valid; XInput reports
    /// an idle device rather than an error for an unplugged slot, so an
    /// untouched slot returns a zeroed snapshot.
    #[must_use]
    pub fn xinput_get_state(&self, slot: u32) -> Option<Gamepad> {
        usize::try_from(slot)
            .ok()
            .and_then(|index| self.gamepads.get(index).copied())
    }

    /// Whether a virtual key is currently held.
    #[must_use]
    pub fn is_key_down(&self, vk: u8) -> bool {
        self.keys[usize::from(vk)]
    }

    /// Last pointer position in logical pixels.
    #[must_use]
    pub const fn pointer(&self) -> (f32, f32) {
        self.pointer_pos
    }

    /// Key down/up events received so far, oldest first (capped at 256).
    #[must_use]
    pub fn key_events(&self) -> &[InputEvent] {
        &self.key_events
    }

    /// Forget recorded key events.
    pub fn clear_key_events(&mut self) {
        self.key_events.clear();
    }

    /// Take the recorded key events, leaving the log empty.
    pub fn take_key_events(&mut self) -> Vec<InputEvent> {
        core::mem::take(&mut self.key_events)
    }

    /// Whether the host sent `Pause` without a matching `Resume`.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Logical surface size last reported by `Resize`.
    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Accumulated scroll delta.
    #[must_use]
    pub const fn scroll(&self) -> f32 {
        self.scroll
    }

    /// Number of pointers currently assigned to gamepad slots.
    #[must_use]
    pub const fn active_pointers(&self) -> usize {
        self.pointer_count
    }

    /// Assign a pointer to the first free non-keyboard slot (1..=3).
    fn acquire_pointer(&self, pointer: u32) -> Option<usize> {
        if self.slot_for_pointer(pointer).is_some() {
            return None;
        }
        if self.pointer_count >= self.pointers.len() {
            return None;
        }
        Some(self.pointer_count + 1)
    }

    fn slot_for_pointer(&self, pointer: u32) -> Option<usize> {
        self.pointers[..self.pointer_count]
            .iter()
            .find(|(id, _)| *id == pointer)
            .map(|(_, slot)| *slot)
    }

    /// Map logical pixels to a normalized stick axis with edge clamping.
    fn stick(&self, x: f32, y: f32) -> (i16, i16) {
        (Self::axis(x, self.size.0), Self::axis(y, self.size.1))
    }

    fn axis(value: f32, extent: u32) -> i16 {
        if extent == 0 {
            return 0;
        }
        let normalized = (value / extent as f32 * 2.0 - 1.0).clamp(-1.0, 1.0);
        (normalized * f32::from(i16::MAX)) as i16
    }

    fn push_key_event(&mut self, event: InputEvent) {
        if self.key_events.len() == 256 {
            self.key_events.remove(0);
        }
        self.key_events.push(event);
    }

    fn apply_key(&mut self, vk: u8, pressed: bool) {
        let pad = &mut self.gamepads[0];
        if let Some(bit) = key_to_button(vk) {
            if pressed {
                pad.buttons |= bit;
            } else {
                pad.buttons &= !bit;
            }
            pad.packet = pad.packet.wrapping_add(1);
        }
        if let Some(trigger) = key_to_trigger(vk) {
            let value = if pressed { 255 } else { 0 };
            match trigger {
                0 => pad.left_trigger = value,
                1 => pad.right_trigger = value,
                _ => {}
            }
            pad.packet = pad.packet.wrapping_add(1);
        }
    }

    /// Clear transient state on pause; keep the slot assignments so pointers
    /// continuing to move after a resume still target the same device.
    fn release_all(&mut self) {
        self.keys = [false; 256];
        for pad in &mut self.gamepads {
            pad.buttons = 0;
            pad.left_stick = (0, 0);
            pad.right_stick = (0, 0);
            pad.left_trigger = 0;
            pad.right_trigger = 0;
            pad.packet = pad.packet.wrapping_add(1);
        }
        self.scroll = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_down_up_tracked_and_mapped_to_slot_zero() {
        let mut input = InputState::new();
        input.apply(InputEvent::Key {
            code: 0x20,
            pressed: true,
        }); // Space -> A
        assert!(input.is_key_down(0x20));
        let pad = input.xinput_get_state(0).unwrap();
        assert_eq!(pad.buttons, XINPUT_GAMEPAD_A);
        assert_eq!(pad.packet, 1);

        input.apply(InputEvent::Key {
            code: 0x26,
            pressed: true,
        }); // Up
        let pad = input.xinput_get_state(0).unwrap();
        assert_eq!(pad.buttons, XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_DPAD_UP);
        assert_eq!(pad.packet, 2);

        input.apply(InputEvent::Key {
            code: 0x20,
            pressed: false,
        });
        assert!(!input.is_key_down(0x20));
        let pad = input.xinput_get_state(0).unwrap();
        assert_eq!(pad.buttons, XINPUT_GAMEPAD_DPAD_UP);

        input.apply(InputEvent::Key {
            code: 0x26,
            pressed: false,
        });
        assert_eq!(input.xinput_get_state(0).unwrap().buttons, 0);
        assert_eq!(input.key_events().len(), 4);
        assert_eq!(
            input.key_events()[0],
            InputEvent::Key {
                code: 0x20,
                pressed: true
            }
        );
        assert_eq!(
            input.key_events()[3],
            InputEvent::Key {
                code: 0x26,
                pressed: false
            }
        );
        input.clear_key_events();
        assert!(input.key_events().is_empty());
    }

    #[test]
    fn triggers_and_unmapped_keys() {
        let mut input = InputState::new();
        input.apply(InputEvent::Key {
            code: 0x51,
            pressed: true,
        }); // Q
        assert_eq!(input.xinput_get_state(0).unwrap().left_trigger, 255);
        input.apply(InputEvent::Key {
            code: 0x45,
            pressed: true,
        }); // E
        let pad = input.xinput_get_state(0).unwrap();
        assert_eq!(pad.left_trigger, 255);
        assert_eq!(pad.right_trigger, 255);
        input.apply(InputEvent::Key {
            code: 0x51,
            pressed: false,
        });
        assert_eq!(input.xinput_get_state(0).unwrap().left_trigger, 0);
        input.apply(InputEvent::Key {
            code: 999,
            pressed: true,
        });
        assert_eq!(input.xinput_get_state(0).unwrap().packet, 3);
    }

    #[test]
    fn pointer_maps_to_slot_and_stick() {
        let mut input = InputState::new();
        input.apply(InputEvent::Resize {
            width: 1000,
            height: 500,
        });
        input.apply(InputEvent::PointerDown {
            pointer: 7,
            x: 1000.0,
            y: 0.0,
        });
        assert_eq!(input.pointer(), (1000.0, 0.0));
        assert_eq!(input.active_pointers(), 1);
        let pad = input.xinput_get_state(1).unwrap();
        assert_eq!(pad.buttons, XINPUT_GAMEPAD_A);
        assert_eq!(pad.left_stick, (i16::MAX, -i16::MAX));
        assert_eq!(input.xinput_get_state(0).unwrap().buttons, 0);

        input.apply(InputEvent::PointerMove {
            pointer: 7,
            x: 500.0,
            y: 250.0,
        });
        assert_eq!(input.xinput_get_state(1).unwrap().left_stick, (0, 0));
        assert_eq!(input.xinput_get_state(1).unwrap().packet, 2);

        input.apply(InputEvent::PointerUp { pointer: 7 });
        let pad = input.xinput_get_state(1).unwrap();
        assert_eq!(pad.buttons, 0);
        assert_eq!(pad.left_stick, (0, 0));
        assert_eq!(input.active_pointers(), 0);
        // Releasing frees the slot for the next pointer.
        input.apply(InputEvent::PointerDown {
            pointer: 8,
            x: 0.0,
            y: 500.0,
        });
        assert_eq!(
            input.xinput_get_state(1).unwrap().left_stick,
            (-i16::MAX, i16::MAX)
        );
    }

    #[test]
    fn four_gamepads_and_slot_bounds() {
        let mut input = InputState::new();
        for (pointer, x) in [(1, 100.0), (2, 200.0), (3, 300.0), (4, 400.0)] {
            input.apply(InputEvent::PointerDown {
                pointer,
                x,
                y: 100.0,
            });
        }
        assert_eq!(input.active_pointers(), 3);
        assert_eq!(input.xinput_get_state(1).unwrap().buttons, XINPUT_GAMEPAD_A);
        assert_eq!(input.xinput_get_state(2).unwrap().buttons, XINPUT_GAMEPAD_A);
        assert_eq!(input.xinput_get_state(3).unwrap().buttons, XINPUT_GAMEPAD_A);
        assert_eq!(input.xinput_get_state(4), None);
        assert_eq!(input.xinput_get_state(u32::MAX), None);
        assert!(input.xinput_get_state(0).is_some());

        input.apply(InputEvent::Scroll { dy: -1.5 });
        assert_eq!(input.scroll(), -1.5);
    }

    #[test]
    fn pause_clears_state_resume_keeps_flag() {
        let mut input = InputState::new();
        input.apply(InputEvent::Key {
            code: 0x41,
            pressed: true,
        });
        input.apply(InputEvent::PointerDown {
            pointer: 1,
            x: 10.0,
            y: 10.0,
        });
        assert_eq!(input.xinput_get_state(0).unwrap().buttons, XINPUT_GAMEPAD_X);
        input.apply(InputEvent::Pause);
        assert!(input.is_paused());
        assert!(!input.is_key_down(0x41));
        assert_eq!(input.xinput_get_state(0).unwrap().buttons, 0);
        assert_eq!(input.xinput_get_state(1).unwrap().left_stick, (0, 0));
        // Keys pressed while paused are still recorded but do not drive pads.
        input.apply(InputEvent::Key {
            code: 0x41,
            pressed: true,
        });
        assert!(input.is_key_down(0x41));
        assert_eq!(input.xinput_get_state(0).unwrap().buttons, 0);
        input.apply(InputEvent::Resume);
        assert!(!input.is_paused());
    }
}
