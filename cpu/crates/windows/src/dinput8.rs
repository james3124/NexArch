//! DirectInput 8 COM surface backed by the shared host input state.
//!
//! This implements the system keyboard, mouse and gamepad devices used by
//! older games. Guest COM objects point at guest vtables whose slots are
//! native thunks, matching the other Windows compatibility modules.

use std::collections::BTreeMap;

use nexarch_common::{GuestMemory, Protect};

use crate::api::{NativeThunk, Win32};

pub const DINPUT8_MODULE: &str = "dinput8.dll";

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_FAIL: u64 = 0x8000_4005;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const DIERR_NOTFOUND: u64 = 0x8007_0002;
const DIERR_NOTACQUIRED: u64 = 0x8007_000C;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiKind {
    DirectInput8,
    Device,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiDeviceKind {
    Keyboard,
    Mouse,
    Gamepad,
}

#[derive(Debug)]
struct DiObject {
    kind: DiKind,
    refs: u32,
    acquired: bool,
    device: Option<DiDeviceKind>,
    last_pointer: Option<(f32, f32)>,
    last_scroll: f32,
}

/// DirectInput state owned by [`Win32`].
#[derive(Debug)]
pub struct Dinput8 {
    objects: BTreeMap<u64, DiObject>,
    vtables: BTreeMap<(DiKind, u8), u64>,
}

impl Default for Dinput8 {
    fn default() -> Self {
        Self::new()
    }
}

impl Dinput8 {
    #[must_use]
    pub fn new() -> Self {
        Self {
            objects: BTreeMap::new(),
            vtables: BTreeMap::new(),
        }
    }
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn ptr_size(win32: &Win32) -> u32 {
    u32::from(win32.arch().bytes())
}

fn read_ptr(win32: &Win32, at: u64) -> u64 {
    if ptr_size(win32) == 8 {
        win32.memory.read_u64(at).unwrap_or(0)
    } else {
        u64::from(win32.memory.read_u32(at).unwrap_or(0))
    }
}

fn write_ptr(win32: &mut Win32, at: u64, value: u64) {
    if at == 0 {
        return;
    }
    if ptr_size(win32) == 8 {
        let _ = win32.memory.write_u64(at, value);
    } else {
        let _ = win32.memory.write_u32(at, value as u32);
    }
}

#[derive(Clone, Copy)]
struct Method {
    slot: usize,
    name: &'static str,
    thunk: NativeThunk,
}

const fn method(slot: usize, name: &'static str, thunk: NativeThunk) -> Method {
    Method { slot, name, thunk }
}

const COMMON_METHODS: &[Method] = &[
    method(0, "IUnknown::QueryInterface", com_query_interface),
    method(1, "IUnknown::AddRef", com_add_ref),
    method(2, "IUnknown::Release", com_release),
];

const DIRECTINPUT_METHODS: &[Method] = &[
    method(3, "IDirectInput8::CreateDevice", di_create_device),
    method(4, "IDirectInput8::EnumDevices", di_enum_devices),
    method(5, "IDirectInput8::GetDeviceStatus", di_get_device_status),
];

const DEVICE_METHODS: &[Method] = &[
    method(3, "IDirectInputDevice8::GetCapabilities", di_get_capabilities),
    method(7, "IDirectInputDevice8::Acquire", di_acquire),
    method(8, "IDirectInputDevice8::Unacquire", di_unacquire),
    method(9, "IDirectInputDevice8::GetDeviceState", di_get_device_state),
    method(10, "IDirectInputDevice8::GetDeviceData", di_get_device_data),
    method(11, "IDirectInputDevice8::SetDataFormat", di_set_data_format),
    method(12, "IDirectInputDevice8::SetEventNotification", di_set_event_notification),
    method(13, "IDirectInputDevice8::SetCooperativeLevel", di_set_cooperative_level),
    method(20, "IDirectInputDevice8::Poll", di_poll),
];

fn methods_for(kind: DiKind) -> &'static [Method] {
    match kind {
        DiKind::DirectInput8 => DIRECTINPUT_METHODS,
        DiKind::Device => DEVICE_METHODS,
    }
}

fn slot_count(kind: DiKind) -> usize {
    match kind {
        DiKind::DirectInput8 => 11,
        DiKind::Device => 32,
    }
}

fn all_methods() -> Vec<Method> {
    let mut methods = COMMON_METHODS.to_vec();
    methods.extend_from_slice(DIRECTINPUT_METHODS);
    methods.extend_from_slice(DEVICE_METHODS);
    methods
}

fn create_object(win32: &mut Win32, kind: DiKind, device: Option<DiDeviceKind>) -> u64 {
    let vtable = vtable_for(win32, kind);
    if vtable == 0 {
        return 0;
    }
    let object = win32.memory.allocate(0x20, Protect::ReadWrite).unwrap_or(0);
    if object == 0 {
        return 0;
    }
    write_ptr(win32, object, vtable);
    win32.dinput8.objects.insert(
        object,
        DiObject {
            kind,
            refs: 1,
            acquired: false,
            device,
            last_pointer: None,
            last_scroll: 0.0,
        },
    );
    object
}

fn vtable_for(win32: &mut Win32, kind: DiKind) -> u64 {
    let key = (kind, win32.arch().bytes());
    if let Some(&vtable) = win32.dinput8.vtables.get(&key) {
        return vtable;
    }
    let stride = u64::from(win32.arch().bytes());
    let memory = win32
        .memory
        .allocate(slot_count(kind) as u64 * stride, Protect::ReadWrite)
        .unwrap_or(0);
    if memory == 0 {
        return 0;
    }
    let stub = win32.proc_address(DINPUT8_MODULE, "ComStub").unwrap_or(0);
    for slot in 0..slot_count(kind) {
        write_ptr(win32, memory + slot as u64 * stride, stub);
    }
    for entry in COMMON_METHODS.iter().chain(methods_for(kind)) {
        if let Some(address) = win32.proc_address(DINPUT8_MODULE, entry.name) {
            write_ptr(win32, memory + entry.slot as u64 * stride, address);
        }
    }
    win32.dinput8.vtables.insert(key, memory);
    memory
}

fn com_stub(_win32: &mut Win32, _args: &[u64]) -> u64 {
    E_NOTIMPL
}

fn com_query_interface(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    if !win32.dinput8.objects.contains_key(&this) {
        return E_NOINTERFACE;
    }
    write_ptr(win32, out, this);
    com_add_ref(win32, args);
    S_OK
}

fn com_add_ref(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let Some(object) = win32.dinput8.objects.get_mut(&this) else {
        return 0;
    };
    object.refs = object.refs.saturating_add(1);
    u64::from(object.refs)
}

fn com_release(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let Some(object) = win32.dinput8.objects.get_mut(&this) else {
        return 0;
    };
    object.refs = object.refs.saturating_sub(1);
    if object.refs == 0 {
        win32.dinput8.objects.remove(&this);
        0
    } else {
        u64::from(object.refs)
    }
}

fn direct_input8_create(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 3);
    if out == 0 {
        return E_POINTER;
    }
    let object = create_object(win32, DiKind::DirectInput8, None);
    if object == 0 {
        return E_OUTOFMEMORY;
    }
    write_ptr(win32, out, object);
    S_OK
}

fn guid_device(win32: &Win32, at: u64) -> Option<DiDeviceKind> {
    if at == 0 {
        return None;
    }
    let mut guid = [0u8; 16];
    win32.memory.read(at, &mut guid).ok()?;
    match &guid[..4] {
        [0x60, 0x2B, 0x1D, 0x6F] => Some(DiDeviceKind::Mouse),
        [0x61, 0x2B, 0x1D, 0x6F] => Some(DiDeviceKind::Keyboard),
        [0x62, 0x2B, 0x1D, 0x6F] => Some(DiDeviceKind::Gamepad),
        _ => None,
    }
}

fn di_create_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let Some(device) = guid_device(win32, arg(args, 1)) else {
        return DIERR_NOTFOUND;
    };
    let object = create_object(win32, DiKind::Device, Some(device));
    if object == 0 {
        return E_OUTOFMEMORY;
    }
    write_ptr(win32, out, object);
    S_OK
}

fn di_enum_devices(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn di_get_device_status(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn di_get_capabilities(win32: &mut Win32, args: &[u64]) -> u64 {
    let caps = arg(args, 1);
    if caps == 0 {
        return E_POINTER;
    }
    let size = win32.memory.read_u32(caps).unwrap_or(0) as usize;
    if size == 0 || size > 1024 {
        return E_INVALIDARG;
    }
    let mut bytes = vec![0u8; size];
    bytes[..4].copy_from_slice(&(size as u32).to_le_bytes());
    if win32.memory.write(caps, &bytes).is_err() {
        return E_INVALIDARG;
    }
    S_OK
}

fn di_acquire(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some(object) = win32.dinput8.objects.get_mut(&arg(args, 0)) else {
        return E_INVALIDARG;
    };
    object.acquired = true;
    S_OK
}

fn di_unacquire(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some(object) = win32.dinput8.objects.get_mut(&arg(args, 0)) else {
        return E_INVALIDARG;
    };
    object.acquired = false;
    S_OK
}

fn di_poll(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some(object) = win32.dinput8.objects.get(&arg(args, 0)) else {
        return E_INVALIDARG;
    };
    if object.acquired { S_OK } else { DIERR_NOTACQUIRED }
}

fn di_get_device_data(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = arg(args, 3);
    if count != 0 {
        let _ = win32.memory.write_u32(count, 0);
    }
    S_OK
}

fn di_set_data_format(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn di_set_event_notification(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn di_set_cooperative_level(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn vk_to_dik(vk: u8) -> Option<u8> {
    Some(match vk {
        0x08 => 0x0E, // backspace
        0x09 => 0x0F, // tab
        0x0D => 0x1C, // enter
        0x10 => 0x2A, // shift
        0x11 => 0x1D, // control
        0x12 => 0x38, // alt
        0x14 => 0x3A, // caps lock
        0x1B => 0x01, // escape
        0x20 => 0x39, // space
        0x21 => 0xC9, // page up
        0x22 => 0xD1, // page down
        0x23 => 0xCF, // end
        0x24 => 0xC7, // home
        0x25 => 0xCB, // left
        0x26 => 0xC8, // up
        0x27 => 0xCD, // right
        0x28 => 0xD0, // down
        0x2D => 0xD2, // insert
        0x2E => 0xD3, // delete
        0x30 => 0x0B, // 0
        0x31..=0x39 => (vk - 0x30 + 1) as u8, // 1..9
        0x41..=0x5A => {
            const LETTERS: [u8; 26] = [
                0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
                0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
            ];
            LETTERS[usize::from(vk - 0x41)]
        }
        0x70..=0x79 => 0x3B + (vk - 0x70), // F1..F10
        0x7A => 0x57, // F11
        0x7B => 0x58, // F12
        0xA0 => 0x2A, // left shift
        0xA1 => 0x36, // right shift
        0xA2 => 0x1D, // left control
        0xA3 => 0x9D, // right control
        0xA4 => 0x38, // left alt
        0xA5 => 0xB8, // right alt
        _ => return None,
    })
}

fn keyboard_bytes(input: &nexarch_input::InputState) -> [u8; 256] {
    let mut bytes = [0u8; 256];
    for vk in 0..=u8::MAX {
        if let Some(dik) = vk_to_dik(vk) {
            if input.is_key_down(vk) {
                bytes[usize::from(dik)] = 0x80;
            }
        }
    }
    bytes
}

fn put_i32(bytes: &mut [u8], offset: usize, value: i32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn axis(value: i16) -> i32 {
    i32::from(value) * 65_536
}

fn gamepad_bytes(input: &nexarch_input::InputState, slot: u32) -> [u8; 80] {
    let pad = input.xinput_get_state(slot).unwrap_or_default();
    let mut bytes = [0u8; 80];
    put_i32(&mut bytes, 0, axis(pad.left_stick.0));
    put_i32(&mut bytes, 4, axis(pad.left_stick.1));
    put_i32(&mut bytes, 8, i32::from(pad.left_trigger) * 257);
    put_i32(&mut bytes, 12, axis(pad.right_stick.0));
    put_i32(&mut bytes, 16, axis(pad.right_stick.1));
    put_i32(&mut bytes, 20, i32::from(pad.right_trigger) * 257);
    for pov in bytes[32..48].chunks_exact_mut(4) {
        pov.copy_from_slice(&u32::MAX.to_le_bytes());
    }
    for button in 0..16 {
        if pad.buttons & (1u16 << button) != 0 {
            bytes[48 + button] = 0x80;
        }
    }
    bytes
}

fn mouse_bytes(
    input: &nexarch_input::InputState,
    last_pointer: Option<(f32, f32)>,
    last_scroll: f32,
) -> [u8; 16] {
    let (x, y) = input.pointer();
    let (dx, dy) = last_pointer.map_or((0.0, 0.0), |(lx, ly)| (x - lx, y - ly));
    let dz = input.scroll() - last_scroll;
    let mut bytes = [0u8; 16];
    put_i32(&mut bytes, 0, dx.round() as i32);
    put_i32(&mut bytes, 4, dy.round() as i32);
    put_i32(&mut bytes, 8, dz.round() as i32);
    if input.active_pointers() > 0 {
        bytes[12] = 0x80;
    }
    bytes
}

fn di_get_device_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let size = arg(args, 1);
    let out = arg(args, 2);
    let Some(object) = win32.dinput8.objects.get(&this) else {
        return E_INVALIDARG;
    };
    let Some(device) = object.device else {
        return E_INVALIDARG;
    };
    if !object.acquired {
        return DIERR_NOTACQUIRED;
    }
    if out == 0 {
        return E_POINTER;
    }
    let input = win32.input.clone();
    let bytes: Vec<u8> = match device {
        DiDeviceKind::Keyboard => keyboard_bytes(&input).to_vec(),
        DiDeviceKind::Mouse => mouse_bytes(&input, object.last_pointer, object.last_scroll).to_vec(),
        DiDeviceKind::Gamepad => gamepad_bytes(&input, 0).to_vec(),
    };
    if size < bytes.len() as u64 {
        return E_INVALIDARG;
    }
    if win32.memory.write(out, &bytes).is_err() {
        return E_INVALIDARG;
    }
    if device == DiDeviceKind::Mouse {
        if let Some(object) = win32.dinput8.objects.get_mut(&this) {
            object.last_pointer = Some(input.pointer());
            object.last_scroll = input.scroll();
        }
    }
    S_OK
}

/// Register `dinput8.dll` exports and the DirectInput 8 COM vtables.
pub fn register_dinput8_modules(win32: &mut Win32) {
    if win32.proc_address(DINPUT8_MODULE, "DirectInput8Create").is_some() {
        return;
    }
    let _ = win32.register_native_export(DINPUT8_MODULE, "ComStub", com_stub);
    let mut seen = std::collections::BTreeSet::new();
    for entry in all_methods() {
        if seen.insert(entry.name) {
            let _ = win32.register_native_export(DINPUT8_MODULE, entry.name, entry.thunk);
        }
    }
    let _ = win32.register_native_export(DINPUT8_MODULE, "DirectInput8Create", direct_input8_create);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_mapping_uses_directinput_scan_codes() {
        assert_eq!(vk_to_dik(b'A'), Some(0x1E));
        assert_eq!(vk_to_dik(b'Z'), Some(0x2C));
        assert_eq!(vk_to_dik(b'1'), Some(0x02));
        assert_eq!(vk_to_dik(0x25), Some(0xCB));
        assert_eq!(vk_to_dik(0x26), Some(0xC8));
    }

    #[test]
    fn directinput8_keyboard_com_path_reports_pressed_keys() {
        let mut w = Win32::new();
        let protect = Protect::ReadWrite;
        let out = w.memory.allocate(8, protect).unwrap();
        assert_eq!(
            w.dispatch("dinput8.dll", "DirectInput8Create", &[0, 0x800, 0, out, 0]),
            Some(0)
        );
        let direct_input = read_ptr(&w, out);
        assert_ne!(direct_input, 0);

        let guid = w.memory.allocate(16, protect).unwrap();
        w.memory
            .write(
                guid,
                &[0x61, 0x2B, 0x1D, 0x6F, 0xA0, 0xD5, 0xCF, 0x11, 0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0, 0],
            )
            .unwrap();
        let device_out = w.memory.allocate(8, protect).unwrap();
        let vtable = read_ptr(&w, direct_input);
        let create_device = read_ptr(&w, vtable + 3 * 8);
        assert_eq!(
            w.call_address(create_device, &[direct_input, guid, device_out, 0]),
            Some(0)
        );
        let device = read_ptr(&w, device_out);
        assert_ne!(device, 0);

        let device_vtable = read_ptr(&w, device);
        let acquire = read_ptr(&w, device_vtable + 7 * 8);
        assert_eq!(w.call_address(acquire, &[device]), Some(0));
        w.input.apply(gfx_core::InputEvent::Key {
            code: 0x41,
            pressed: true,
        });
        let state = w.memory.allocate(256, protect).unwrap();
        let get_state = read_ptr(&w, device_vtable + 9 * 8);
        assert_eq!(
            w.call_address(get_state, &[device, 256, state]),
            Some(0)
        );
        let mut bytes = [0u8; 256];
        w.memory.read(state, &mut bytes).unwrap();
        assert_eq!(bytes[0x1E], 0x80, "DIK_A must be pressed");
    }

    #[test]
    fn gamepad_state_has_dijoystate_layout() {
        let input = nexarch_input::InputState::new();
        let bytes = gamepad_bytes(&input, 0);
        assert_eq!(bytes.len(), 80);
        assert!(bytes[32..48].chunks_exact(4).all(|pov| pov == u32::MAX.to_le_bytes()));
    }
}
