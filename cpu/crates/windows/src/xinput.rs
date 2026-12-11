//! XInput controller surface backed by the `nexarch-input` state model.
//!
//! The guest-visible structures (`XINPUT_STATE`, `XINPUT_GAMEPAD`,
//! `XINPUT_CAPABILITIES`, `XINPUT_VIBRATION`, `XINPUT_KEYSTROKE`,
//! `XINPUT_BATTERY_INFORMATION`) have identical layouts on x86 and x64: every
//! member is 1/2/4 bytes, so no pointer-width branch is required.
//!
//! Slot 0 is the keyboard-backed pad and is always reported connected. Slots
//! 1..=3 are backed by pointer input and report connected while a pointer
//! owns them (see [`nexarch_input::InputState::active_pointers`]). Vibration
//! requests are stored per slot; there is no host rumble backend here.

use nexarch_common::GuestMemory;

use crate::api::{NativeExport, NativeModule, NativeThunk, Win32};

/// `ERROR_SUCCESS`.
pub const ERROR_SUCCESS: u32 = 0;
/// `ERROR_BAD_ARGUMENTS`.
pub const ERROR_BAD_ARGUMENTS: u32 = 160;
/// `ERROR_DEVICE_NOT_CONNECTED`.
pub const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
/// `ERROR_EMPTY` (no keystroke available).
pub const ERROR_EMPTY: u32 = 4306;

/// `XINPUT_DEVTYPE_GAMEPAD`.
pub const XINPUT_DEVTYPE_GAMEPAD: u8 = 0x01;
/// `XINPUT_DEVSUBTYPE_GAMEPAD`.
pub const XINPUT_DEVSUBTYPE_GAMEPAD: u8 = 0x01;
/// `BATTERY_TYPE_DISCONNECTED`.
pub const BATTERY_TYPE_DISCONNECTED: u8 = 0x00;
/// `BATTERY_TYPE_WIRED`.
pub const BATTERY_TYPE_WIRED: u8 = 0x01;
/// `BATTERY_LEVEL_FULL`.
pub const BATTERY_LEVEL_FULL: u8 = 0x03;
/// `XINPUT_KEYSTROKE_KEYDOWN`.
pub const XINPUT_KEYSTROKE_KEYDOWN: u16 = 0x0001;
/// `XINPUT_KEYSTROKE_KEYUP`.
pub const XINPUT_KEYSTROKE_KEYUP: u16 = 0x0002;

/// XInput state owned by [`Win32`].
#[derive(Clone, Debug)]
pub struct Xinput {
    enabled: bool,
    vibration: [(u16, u16); 4],
    keystrokes: std::collections::VecDeque<(u16, u16, u16, u8, u8)>,
}

impl Default for Xinput {
    fn default() -> Self {
        Self::new()
    }
}

impl Xinput {
    /// Create the state with XInput enabled and no vibration.
    #[must_use]
    pub fn new() -> Self {
        Self {
            enabled: true,
            vibration: [(0, 0); 4],
            keystrokes: std::collections::VecDeque::new(),
        }
    }

    /// Whether `XInputEnable(TRUE)` was the last enable call.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Last vibration request for a slot (left, right motor speeds).
    #[must_use]
    pub fn vibration(&self, slot: usize) -> Option<(u16, u16)> {
        self.vibration.get(slot).copied()
    }

    /// Queue a keystroke for `XInputGetKeystroke`.
    pub fn push_keystroke(&mut self, virtual_key: u16, flags: u16, user: u8) {
        self.keystrokes
            .push_back((virtual_key, 0, flags, user, 0));
    }

    fn pop_keystroke(&mut self) -> Option<(u16, u16, u16, u8, u8)> {
        self.keystrokes.pop_front()
    }
}

impl Win32 {
    /// Host gamepad injection (Android bridge): replaces one slot's
    /// snapshot in the shared input state the guest polls.
    pub fn set_host_gamepad(&mut self, slot: u32, pad: nexarch_input::Gamepad) {
        self.input.set_gamepad_state(slot, pad);
    }

    /// Whether an XInput slot is currently connected in the input model.
    fn xinput_connected(&self, slot: u32) -> bool {
        match slot {
            0 => true,
            1..=3 => self.input.active_pointers() >= slot as usize,
            _ => false,
        }
    }

    /// Mirror new key events into the XInput keystroke queue (slot 0).
    fn xinput_collect_keystrokes(&mut self) {
        let events = self.input.take_key_events();
        for event in events {
            if let gfx_core::InputEvent::Key { code, pressed } = event {
                let vk = u16::try_from(code).unwrap_or(0);
                let flags = if pressed {
                    XINPUT_KEYSTROKE_KEYDOWN
                } else {
                    XINPUT_KEYSTROKE_KEYUP
                };
                self.xinput.push_keystroke(vk, flags, 0);
            }
        }
    }
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// Write one `XINPUT_STATE` (16 bytes) for `slot`.
fn write_state(win32: &mut Win32, slot: u32, pointer: u64) -> bool {
    if pointer == 0 {
        return false;
    }
    let pad = if win32.xinput.enabled {
        win32.input.xinput_get_state(slot).unwrap_or_default()
    } else {
        nexarch_input::Gamepad::default()
    };
    let mut bytes = [0u8; 16];
    bytes[0..4].copy_from_slice(&pad.packet.to_le_bytes());
    bytes[4..6].copy_from_slice(&pad.buttons.to_le_bytes());
    bytes[6] = pad.left_trigger;
    bytes[7] = pad.right_trigger;
    bytes[8..10].copy_from_slice(&pad.left_stick.0.to_le_bytes());
    bytes[10..12].copy_from_slice(&pad.left_stick.1.to_le_bytes());
    bytes[12..14].copy_from_slice(&pad.right_stick.0.to_le_bytes());
    bytes[14..16].copy_from_slice(&pad.right_stick.1.to_le_bytes());
    win32.memory.write(pointer, &bytes).is_ok()
}

fn xinput_get_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let slot = arg(args, 0) as u32;
    let pointer = arg(args, 1);
    if slot >= 4 || pointer == 0 {
        return u64::from(ERROR_BAD_ARGUMENTS);
    }
    if !win32.xinput_connected(slot) {
        return u64::from(ERROR_DEVICE_NOT_CONNECTED);
    }
    if !write_state(win32, slot, pointer) {
        return u64::from(ERROR_BAD_ARGUMENTS);
    }
    u64::from(ERROR_SUCCESS)
}

fn xinput_set_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let slot = arg(args, 0) as u32;
    let pointer = arg(args, 1);
    if slot >= 4 || pointer == 0 {
        return u64::from(ERROR_BAD_ARGUMENTS);
    }
    if !win32.xinput_connected(slot) {
        return u64::from(ERROR_DEVICE_NOT_CONNECTED);
    }
    let left = win32.memory.read_u16(pointer).unwrap_or(0);
    let right = win32.memory.read_u16(pointer + 2).unwrap_or(0);
    if let Some(slot) = win32.xinput.vibration.get_mut(slot as usize) {
        *slot = (left, right);
    }
    u64::from(ERROR_SUCCESS)
}

fn xinput_get_capabilities(win32: &mut Win32, args: &[u64]) -> u64 {
    let slot = arg(args, 0) as u32;
    let pointer = arg(args, 2);
    if slot >= 4 || pointer == 0 {
        return u64::from(ERROR_BAD_ARGUMENTS);
    }
    if !win32.xinput_connected(slot) {
        return u64::from(ERROR_DEVICE_NOT_CONNECTED);
    }
    let pad = win32.input.xinput_get_state(slot).unwrap_or_default();
    let mut bytes = [0u8; 20];
    bytes[0] = XINPUT_DEVTYPE_GAMEPAD;
    bytes[1] = XINPUT_DEVSUBTYPE_GAMEPAD;
    // Flags: 0 (wired, no force feedback, no PMD).
    bytes[4..6].copy_from_slice(&pad.buttons.to_le_bytes());
    bytes[6] = pad.left_trigger;
    bytes[7] = pad.right_trigger;
    bytes[8..10].copy_from_slice(&pad.left_stick.0.to_le_bytes());
    bytes[10..12].copy_from_slice(&pad.left_stick.1.to_le_bytes());
    bytes[12..14].copy_from_slice(&pad.right_stick.0.to_le_bytes());
    bytes[14..16].copy_from_slice(&pad.right_stick.1.to_le_bytes());
    // Vibration motors stay zero.
    if win32.memory.write(pointer, &bytes).is_err() {
        return u64::from(ERROR_BAD_ARGUMENTS);
    }
    u64::from(ERROR_SUCCESS)
}

fn xinput_enable(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.xinput.enabled = arg(args, 0) != 0;
    0
}

fn xinput_get_battery_information(win32: &mut Win32, args: &[u64]) -> u64 {
    let slot = arg(args, 0) as u32;
    let pointer = arg(args, 2);
    if slot >= 4 || pointer == 0 {
        return u64::from(ERROR_BAD_ARGUMENTS);
    }
    if !win32.xinput_connected(slot) {
        return u64::from(ERROR_DEVICE_NOT_CONNECTED);
    }
    let (kind, level) = if slot == 0 || win32.xinput_connected(slot) {
        (BATTERY_TYPE_WIRED, BATTERY_LEVEL_FULL)
    } else {
        (BATTERY_TYPE_DISCONNECTED, 0)
    };
    let _ = win32.memory.write_u8(pointer, kind);
    let _ = win32.memory.write_u8(pointer + 1, level);
    u64::from(ERROR_SUCCESS)
}

fn xinput_get_keystroke(win32: &mut Win32, args: &[u64]) -> u64 {
    let slot = arg(args, 0) as u32;
    let pointer = arg(args, 2);
    if slot >= 4 || pointer == 0 {
        return u64::from(ERROR_BAD_ARGUMENTS);
    }
    if !win32.xinput_connected(slot) {
        return u64::from(ERROR_DEVICE_NOT_CONNECTED);
    }
    win32.xinput_collect_keystrokes();
    let Some((virtual_key, unicode, flags, user, hid)) = win32.xinput.pop_keystroke() else {
        return u64::from(ERROR_EMPTY);
    };
    let mut bytes = [0u8; 8];
    bytes[0..2].copy_from_slice(&virtual_key.to_le_bytes());
    bytes[2..4].copy_from_slice(&unicode.to_le_bytes());
    bytes[4..6].copy_from_slice(&flags.to_le_bytes());
    bytes[6] = user;
    bytes[7] = hid;
    if win32.memory.write(pointer, &bytes).is_err() {
        return u64::from(ERROR_BAD_ARGUMENTS);
    }
    u64::from(ERROR_SUCCESS)
}

fn xinput_get_dsound_guids(win32: &mut Win32, args: &[u64]) -> u64 {
    let slot = arg(args, 0) as u32;
    let render = arg(args, 1);
    let capture = arg(args, 2);
    if slot >= 4 {
        return u64::from(ERROR_BAD_ARGUMENTS);
    }
    if !win32.xinput_connected(slot) {
        return u64::from(ERROR_DEVICE_NOT_CONNECTED);
    }
    let zero = [0u8; 16];
    if render != 0 {
        let _ = win32.memory.write(render, &zero);
    }
    if capture != 0 {
        let _ = win32.memory.write(capture, &zero);
    }
    u64::from(ERROR_SUCCESS)
}

const XINPUT13: &str = "xinput1_3.dll";
const XINPUT14: &str = "xinput1_4.dll";
const XINPUT910: &str = "xinput9_1_0.dll";

fn register(win32: &mut Win32, module: &str, exports: &[(&str, NativeThunk)]) {
    win32.register_native_module(NativeModule {
        name: module.to_owned(),
        base: 0,
        exports: exports
            .iter()
            .map(|&(name, thunk)| NativeExport {
                name: name.to_owned(),
                address: 0,
                thunk,
            })
            .collect(),
    });
}

/// Register the `xinput1_3.dll`, `xinput1_4.dll` and `xinput9_1_0.dll` exports.
pub fn register_xinput_modules(win32: &mut Win32) {
    register(
        win32,
        XINPUT13,
        &[
            ("XInputGetState", xinput_get_state),
            ("XInputSetState", xinput_set_state),
            ("XInputGetCapabilities", xinput_get_capabilities),
            ("XInputEnable", xinput_enable),
            ("XInputGetBatteryInformation", xinput_get_battery_information),
            ("XInputGetKeystroke", xinput_get_keystroke),
            ("XInputGetDSoundAudioDeviceGuids", xinput_get_dsound_guids),
        ],
    );
    register(
        win32,
        XINPUT14,
        &[
            ("XInputGetState", xinput_get_state),
            ("XInputSetState", xinput_set_state),
            ("XInputGetCapabilities", xinput_get_capabilities),
            ("XInputEnable", xinput_enable),
            ("XInputGetBatteryInformation", xinput_get_battery_information),
            ("XInputGetKeystroke", xinput_get_keystroke),
        ],
    );
    register(
        win32,
        XINPUT910,
        &[
            ("XInputGetState", xinput_get_state),
            ("XInputSetState", xinput_set_state),
            ("XInputGetCapabilities", xinput_get_capabilities),
            ("XInputEnable", xinput_enable),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::{GuestArch, Protect};

    const SCRATCH: u64 = 0x0030_0000;

    fn setup() -> Win32 {
        let mut win32 = Win32::new();
        win32.memory.reserve(SCRATCH, 0x1_0000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
            .unwrap();
        win32
    }

    #[test]
    fn get_state_reports_connected_slots_and_buttons() {
        let mut win32 = setup();
        let state = SCRATCH + 0x100;
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetState", &[0, state]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u32(state).unwrap(), 0);

        win32.input.apply(gfx_core::InputEvent::Key {
            code: 0x20,
            pressed: true,
        });
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetState", &[0, state]),
            Some(0)
        );
        assert_eq!(
            win32.memory.read_u16(state + 4).unwrap(),
            nexarch_input::XINPUT_GAMEPAD_A
        );
        assert_eq!(win32.memory.read_u32(state).unwrap(), 1);

        // Slot 1 has no pointer input yet.
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetState", &[1, state]),
            Some(u64::from(ERROR_DEVICE_NOT_CONNECTED))
        );
        win32.input.apply(gfx_core::InputEvent::PointerDown {
            pointer: 1,
            x: 10.0,
            y: 10.0,
        });
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetState", &[1, state]),
            Some(0)
        );
        // Out-of-range slot and null pointer.
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetState", &[4, state]),
            Some(u64::from(ERROR_BAD_ARGUMENTS))
        );
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetState", &[0, 0]),
            Some(u64::from(ERROR_BAD_ARGUMENTS))
        );
    }

    #[test]
    fn capabilities_battery_and_vibration() {
        let mut win32 = setup();
        let caps = SCRATCH + 0x200;
        assert_eq!(
            win32.dispatch("xinput1_4.dll", "XInputGetCapabilities", &[0, 0, caps]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u8(caps).unwrap(), XINPUT_DEVTYPE_GAMEPAD);
        assert_eq!(win32.memory.read_u8(caps + 1).unwrap(), XINPUT_DEVSUBTYPE_GAMEPAD);

        let vibration = SCRATCH + 0x300;
        win32.memory.write_u16(vibration, 100).unwrap();
        win32.memory.write_u16(vibration + 2, 200).unwrap();
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputSetState", &[0, vibration]),
            Some(0)
        );
        assert_eq!(win32.xinput.vibration(0), Some((100, 200)));
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputSetState", &[2, vibration]),
            Some(u64::from(ERROR_DEVICE_NOT_CONNECTED))
        );

        let battery = SCRATCH + 0x400;
        assert_eq!(
            win32.dispatch("xinput9_1_0.dll", "XInputGetBatteryInformation", &[0, 0, battery]),
            None,
            "xinput9_1_0 does not export battery information"
        );
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetBatteryInformation", &[0, 0, battery]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u8(battery).unwrap(), BATTERY_TYPE_WIRED);
        assert_eq!(win32.memory.read_u8(battery + 1).unwrap(), BATTERY_LEVEL_FULL);
    }

    #[test]
    fn enable_flag_neutralises_state() {
        let mut win32 = setup();
        win32.input.apply(gfx_core::InputEvent::Key {
            code: 0x20,
            pressed: true,
        });
        assert_eq!(win32.dispatch("xinput1_3.dll", "XInputEnable", &[0]), Some(0));
        assert!(!win32.xinput.enabled());
        let state = SCRATCH + 0x100;
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetState", &[0, state]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u16(state + 4).unwrap(), 0);
        win32.dispatch("xinput1_3.dll", "XInputEnable", &[1]);
        win32.dispatch("xinput1_3.dll", "XInputGetState", &[0, state]);
        assert_eq!(
            win32.memory.read_u16(state + 4).unwrap(),
            nexarch_input::XINPUT_GAMEPAD_A
        );
    }

    #[test]
    fn state_layout_is_identical_for_both_guest_widths() {
        let mut seen = Vec::new();
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup();
            win32.set_arch(arch);
            win32.input.apply(gfx_core::InputEvent::Key {
                code: 0x20,
                pressed: true,
            });
            let state = SCRATCH + 0x100;
            assert_eq!(
                win32.dispatch("xinput1_3.dll", "XInputGetState", &[0, state]),
                Some(0)
            );
            let mut bytes = [0u8; 16];
            win32.memory.read(state, &mut bytes).unwrap();
            seen.push(bytes);

            // XINPUT_VIBRATION is two WORDs on both widths.
            let vibration = SCRATCH + 0x300;
            win32.memory.write_u16(vibration, 0x1234).unwrap();
            win32.memory.write_u16(vibration + 2, 0x5678).unwrap();
            assert_eq!(
                win32.dispatch("xinput1_3.dll", "XInputSetState", &[0, vibration]),
                Some(0)
            );
            assert_eq!(win32.xinput.vibration(0), Some((0x1234, 0x5678)));
        }
        assert_eq!(
            seen[0], seen[1],
            "XINPUT_STATE has no pointer-width fields"
        );
        assert_eq!(
            u16::from_le_bytes([seen[0][4], seen[0][5]]),
            nexarch_input::XINPUT_GAMEPAD_A
        );
    }

    #[test]
    fn keystroke_queue_delivers_key_events() {
        let mut win32 = setup();
        win32.input.apply(gfx_core::InputEvent::Key {
            code: 0x41,
            pressed: true,
        });
        let keystroke = SCRATCH + 0x500;
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetKeystroke", &[0, 0, keystroke]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u16(keystroke).unwrap(), 0x41);
        assert_eq!(
            win32.memory.read_u16(keystroke + 4).unwrap(),
            XINPUT_KEYSTROKE_KEYDOWN
        );
        assert_eq!(
            win32.dispatch("xinput1_3.dll", "XInputGetKeystroke", &[0, 0, keystroke]),
            Some(u64::from(ERROR_EMPTY))
        );
    }
}
