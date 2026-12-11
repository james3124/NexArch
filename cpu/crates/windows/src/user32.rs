//! USER32 window, message, input, cursor, clipboard and monitor subsystem.
//!
//! Windows, window classes, the posted-message queue, timers, keyboard
//! state, cursors, the clipboard and monitor geometry are modelled in
//! guest-visible tables.  Message synthesis mirrors what SDL2's Windows
//! backend expects (`WM_CREATE`, `WM_SIZE`, `WM_ACTIVATE(APP)`,
//! `WM_SETFOCUS`/`WM_KILLFOCUS`, `WM_PAINT`, `WM_TIMER`, `WM_DESTROY`,
//! `WM_DPICHANGED`, `WM_DISPLAYCHANGE`, `WM_WINDOWPOSCHANGED`).  Messages
//! that need guest code re-entry (`DispatchMessage`, `SendMessage`, dialog
//! procedures) are delivered through the session.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use nexarch_common::{GuestArch, GuestMemory, Protect};

use crate::api::Win32;

/// USER32 module name.
pub const USER32_MODULE: &str = "user32.dll";

/// Emulated screen width.
pub const SCREEN_WIDTH: i32 = 1280;
/// Emulated screen height.
pub const SCREEN_HEIGHT: i32 = 720;

/// First pseudo window handle.
const FIRST_HWND: u64 = 0x0001_0000;
/// The desktop window handle.
const DESKTOP_HWND: u64 = 0x0001_0000;
/// The primary monitor handle.
pub const PRIMARY_MONITOR: u64 = 0x0004_0001;
/// Window-station handle returned by `GetProcessWindowStation`.
const WINDOW_STATION: u64 = 0x0005_0001;
/// Desktop handle for `GetThreadDesktop`-style queries.
const DESKTOP_OBJECT: u64 = 0x0005_0002;
/// Device-notification handle.
const DEVICE_NOTIFICATION: u64 = 0x0005_0003;

/// `WM_NULL`.
pub const WM_NULL: u32 = 0x0000;
/// `WM_IME_STARTCOMPOSITION`.
pub const WM_IME_STARTCOMPOSITION: u32 = 0x010D;
/// `WM_IME_ENDCOMPOSITION`.
pub const WM_IME_ENDCOMPOSITION: u32 = 0x010E;
/// `WM_IME_COMPOSITION`.
pub const WM_IME_COMPOSITION: u32 = 0x010F;
/// `WM_CREATE`.
pub const WM_CREATE: u32 = 0x0001;
/// `WM_DESTROY`.
pub const WM_DESTROY: u32 = 0x0002;
/// `WM_MOVE`.
pub const WM_MOVE: u32 = 0x0003;
/// `WM_SIZE`.
pub const WM_SIZE: u32 = 0x0005;
/// `WM_ACTIVATE`.
pub const WM_ACTIVATE: u32 = 0x0006;
/// `WM_SETFOCUS`.
pub const WM_SETFOCUS: u32 = 0x0007;
/// `WM_KILLFOCUS`.
pub const WM_KILLFOCUS: u32 = 0x0008;
/// `WM_PAINT`.
pub const WM_PAINT: u32 = 0x000F;
/// `WM_CLOSE`.
pub const WM_CLOSE: u32 = 0x0010;
/// `WM_QUIT`.
pub const WM_QUIT: u32 = 0x0012;
/// `WM_ERASEBKGND`.
pub const WM_ERASEBKGND: u32 = 0x0014;
/// `WM_SHOWWINDOW`.
pub const WM_SHOWWINDOW: u32 = 0x0018;
/// `WM_ACTIVATEAPP`.
pub const WM_ACTIVATEAPP: u32 = 0x001C;
/// `WM_SETCURSOR`.
pub const WM_SETCURSOR: u32 = 0x0020;
/// `WM_NCHITTEST`.
pub const WM_NCHITTEST: u32 = 0x0084;
/// `WM_MOUSEACTIVATE`.
pub const WM_MOUSEACTIVATE: u32 = 0x0021;
/// `WM_GETMINMAXINFO`.
pub const WM_GETMINMAXINFO: u32 = 0x0024;
/// `WM_KEYDOWN`.
pub const WM_KEYDOWN: u32 = 0x0100;
/// `WM_KEYUP`.
pub const WM_KEYUP: u32 = 0x0101;
/// `WM_CHAR`.
pub const WM_CHAR: u32 = 0x0102;
/// `WM_SYSKEYDOWN`.
pub const WM_SYSKEYDOWN: u32 = 0x0104;
/// `WM_SYSKEYUP`.
pub const WM_SYSKEYUP: u32 = 0x0105;
/// `WM_SYSCHAR`.
pub const WM_SYSCHAR: u32 = 0x0106;
/// `WM_TIMER`.
pub const WM_TIMER: u32 = 0x0113;
/// `WM_MOUSEMOVE`.
pub const WM_MOUSEMOVE: u32 = 0x0200;
/// `WM_LBUTTONDOWN`.
pub const WM_LBUTTONDOWN: u32 = 0x0201;
/// `WM_LBUTTONUP`.
pub const WM_LBUTTONUP: u32 = 0x0202;
/// `WM_RBUTTONDOWN`.
pub const WM_RBUTTONDOWN: u32 = 0x0204;
/// `WM_RBUTTONUP`.
pub const WM_RBUTTONUP: u32 = 0x0205;
/// `WM_MBUTTONDOWN`.
pub const WM_MBUTTONDOWN: u32 = 0x0207;
/// `WM_MBUTTONUP`.
pub const WM_MBUTTONUP: u32 = 0x0208;
/// `WM_MOUSEWHEEL`.
pub const WM_MOUSEWHEEL: u32 = 0x020A;
/// `WM_CAPTURECHANGED`.
pub const WM_CAPTURECHANGED: u32 = 0x0215;
/// `WM_DISPLAYCHANGE`.
pub const WM_DISPLAYCHANGE: u32 = 0x007E;
/// `WM_WINDOWPOSCHANGED`.
pub const WM_WINDOWPOSCHANGED: u32 = 0x0047;
/// `WM_WINDOWPOSCHANGING`.
pub const WM_WINDOWPOSCHANGING: u32 = 0x0046;
/// `WM_DPICHANGED`.
pub const WM_DPICHANGED: u32 = 0x02E0;
/// `WM_NCDESTROY`.
pub const WM_NCDESTROY: u32 = 0x0082;

/// `SW_HIDE`.
const SW_HIDE: i32 = 0;
/// `SW_SHOWMINIMIZED`.
const SW_SHOWMINIMIZED: i32 = 2;
/// `SW_MINIMIZE`.
const SW_MINIMIZE: i32 = 6;
/// `SW_SHOWMINNOACTIVE`.
const SW_SHOWMINNOACTIVE: i32 = 7;

/// `WA_INACTIVE`.
const WA_INACTIVE: u64 = 0;
/// `WA_ACTIVE`.
const WA_ACTIVE: u64 = 1;

/// One posted message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message {
    /// Target window (0 for thread messages).
    pub hwnd: u64,
    /// Message id.
    pub message: u32,
    /// Word parameter.
    pub wparam: u64,
    /// Long parameter.
    pub lparam: u64,
}

/// A registered window class.
#[derive(Clone, Debug, Default)]
struct ClassInfo {
    wndproc: u64,
    /// Guest pointer to the class name string passed at registration.
    name_ptr: u64,
    style: u32,
    icon: u64,
    cursor: u64,
    background: u64,
    menu: u64,
    instance: u64,
}

/// A created window.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug)]
struct Window {
    class: String,
    wndproc: u64,
    title: String,
    x: i32,
    y: i32,
    /// Window (outer) width, including the non-client frame.
    width: i32,
    /// Window (outer) height.
    height: i32,
    visible: bool,
    minimized: bool,
    destroyed: bool,
    style: u64,
    ex_style: u64,
    parent: u64,
    id: u64,
    instance: u64,
    menu: u64,
    user_data: u64,
    extra: BTreeMap<i32, u64>,
    dirty: bool,
    update_rect: Option<(i32, i32, i32, i32)>,
    cursor: u64,
    icon: u64,
    region: u64,
    layered: Option<(u32, u32)>,
    props: BTreeMap<String, u64>,
    /// Checked once so `WM_DPICHANGED` is synthesised only for the first show.
    dpi_posted: bool,
    windowpos_scratch: u64,
    dpi_rect_scratch: u64,
}

/// A window timer.
#[derive(Clone, Debug)]
struct Timer {
    hwnd: u64,
    id: u64,
    elapse: u32,
    callback: u64,
    next_due: Instant,
}

/// USER32 state: classes, windows, message queue, input and object tables.
#[derive(Debug)]
pub struct User32 {
    classes: BTreeMap<String, ClassInfo>,
    windows: BTreeMap<u64, Window>,
    queue: VecDeque<Message>,
    next_hwnd: u64,
    active: u64,
    foreground: u64,
    focus: u64,
    capture: u64,
    next_timer: u64,
    timers: BTreeMap<u64, Timer>,
    dialog_results: BTreeMap<u64, u64>,
    /// Raw keyboard bytes (high bit held, bit 0 toggled).
    keyboard: [u8; 256],
    /// Last `GetAsyncKeyState` result per virtual key.
    async_state: [u16; 256],
    keyboard_layout: u64,
    cursor: u64,
    show_cursor: i32,
    clip: Option<(i32, i32, i32, i32)>,
    cursor_pos: (i32, i32),
    next_object: u64,
    icons: BTreeSet<u64>,
    cursors: BTreeSet<u64>,
    clipboard: Vec<(u32, u64)>,
    clipboard_owner: u64,
    clipboard_seq: u32,
    /// Menu handles minted by `GetSystemMenu` (menus are otherwise inert).
    menus: BTreeSet<u64>,
    /// `EnableMouseInPointer` state (default enabled, as on Windows 10+).
    mouse_in_pointer: bool,
    /// `(usage_page, usage, flags, hwnd_target)` from `RegisterRawInputDevices`.
    raw_input: Vec<(u16, u16, u32, u64)>,
    /// Mouse button bits currently held (`MK_LBUTTON` ...).
    mouse_buttons: u32,
    /// Which mouse-button bit each active pointer owns.
    pointer_buttons: BTreeMap<u32, u32>,
    window_messages: BTreeMap<String, u32>,
    next_window_message: u32,
    queue_status_seen: u32,
    ime_contexts: BTreeMap<u64, u64>,
    next_ime: u64,
    /// Composition strings by IME context handle.
    ime_compositions: BTreeMap<u64, Vec<u16>>,
    /// Committed result strings by IME context handle.
    ime_results: BTreeMap<u64, Vec<u16>>,
}

impl Default for User32 {
    fn default() -> Self {
        Self::new()
    }
}

impl User32 {
    /// Create empty state with the emulated 1280x720 desktop.
    #[must_use]
    pub fn new() -> Self {
        Self {
            classes: BTreeMap::new(),
            windows: BTreeMap::new(),
            queue: VecDeque::new(),
            next_hwnd: FIRST_HWND + 1,
            active: 0,
            foreground: 0,
            focus: 0,
            capture: 0,
            next_timer: 1,
            timers: BTreeMap::new(),
            dialog_results: BTreeMap::new(),
            keyboard: [0; 256],
            async_state: [0; 256],
            keyboard_layout: 0x0409_0409,
            cursor: 0,
            show_cursor: 0,
            clip: None,
            cursor_pos: (SCREEN_WIDTH / 2, SCREEN_HEIGHT / 2),
            next_object: 1,
            icons: BTreeSet::new(),
            cursors: BTreeSet::new(),
            clipboard: Vec::new(),
            clipboard_owner: 0,
            clipboard_seq: 1,
            menus: BTreeSet::new(),
            mouse_in_pointer: true,
            raw_input: Vec::new(),
            mouse_buttons: 0,
            pointer_buttons: BTreeMap::new(),
            window_messages: BTreeMap::new(),
            next_window_message: 0xC000,
            queue_status_seen: 0,
            ime_contexts: BTreeMap::new(),
            next_ime: 0,
            ime_compositions: BTreeMap::new(),
            ime_results: BTreeMap::new(),
        }
    }

    /// Number of live (not destroyed) windows.
    #[must_use]
    pub fn window_count(&self) -> usize {
        self.windows.values().filter(|w| !w.destroyed).count()
    }

    /// Number of queued messages.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Window procedure registered for `hwnd` (also for windows whose
    /// `WM_DESTROY`/`WM_NCDESTROY` messages are still queued).
    #[must_use]
    pub fn wndproc(&self, hwnd: u64) -> u64 {
        self.windows.get(&hwnd).map_or(0, |w| w.wndproc)
    }

    /// Child window of `parent` with control id `id`, if any.
    #[must_use]
    pub fn child_by_id(&self, parent: u64, id: u64) -> u64 {
        self.windows
            .iter()
            .find(|(_, window)| !window.destroyed && window.parent == parent && window.id == id)
            .map(|(hwnd, _)| *hwnd)
            .unwrap_or(0)
    }

    /// Register a window class and return its atom.
    pub fn register_class(&mut self, name: String, wndproc: u64) -> u64 {
        self.register_class_ex(name, wndproc, 0, 0, 0, 0, 0, 0, 0)
    }

    /// Register a window class with the full `WNDCLASS(EX)` data.
    #[allow(clippy::too_many_arguments)]
    pub fn register_class_ex(
        &mut self,
        name: String,
        wndproc: u64,
        name_ptr: u64,
        style: u32,
        icon: u64,
        cursor: u64,
        background: u64,
        menu: u64,
        instance: u64,
    ) -> u64 {
        self.classes.insert(
            name,
            ClassInfo {
                wndproc,
                name_ptr,
                style,
                icon,
                cursor,
                background,
                menu,
                instance,
            },
        );
        1
    }

    /// Remove a class; returns whether it existed.
    pub fn unregister_class(&mut self, name: &str) -> bool {
        self.classes.remove(name).is_some()
    }

    /// Class record for `name`.
    fn class(&self, name: &str) -> Option<&ClassInfo> {
        self.classes.get(name)
    }

    /// Live top-level window handles in creation order.
    #[must_use]
    pub fn handles(&self) -> Vec<u64> {
        self.windows
            .iter()
            .filter(|(_, w)| !w.destroyed)
            .map(|(h, _)| *h)
            .collect()
    }

    /// Create a modal dialog window (`#32770`) and return its handle.
    pub fn create_dialog(&mut self, parent: u64) -> u64 {
        let hwnd = self.create_window("#32770".to_owned(), String::new(), 0, 0, 0);
        if let Some(window) = self.windows.get_mut(&hwnd) {
            window.parent = parent;
        }
        hwnd
    }

    /// Record the result passed to `EndDialog`.
    pub fn set_dialog_result(&mut self, hwnd: u64, result: u64) {
        self.dialog_results.insert(hwnd, result);
    }

    /// Take (and clear) the recorded dialog result.
    pub fn take_dialog_result(&mut self, hwnd: u64) -> Option<u64> {
        self.dialog_results.remove(&hwnd)
    }

    /// Remove and return the oldest queued message.
    pub fn pop_message(&mut self) -> Option<Message> {
        self.pump_timers();
        self.queue.pop_front()
    }

    /// Remove and return the first queued message matching the
    /// `GetMessage`/`PeekMessage` window and message-id filter.
    pub fn fetch_message(&mut self, hwnd: u64, filter_min: u32, filter_max: u32) -> Option<Message> {
        self.pump_timers();
        let position = self
            .queue
            .iter()
            .position(|message| message_matches(message, hwnd, filter_min, filter_max))?;
        self.queue.remove(position)
    }

    /// Peek at the first queued message matching the filter without
    /// removing it.
    pub fn peek_message(&mut self, hwnd: u64, filter_min: u32, filter_max: u32) -> Option<Message> {
        self.pump_timers();
        self.queue
            .iter()
            .find(|message| message_matches(message, hwnd, filter_min, filter_max))
            .copied()
    }

    /// Push a message onto the queue (used by `PostMessage` and quit).
    pub fn post(&mut self, message: Message) {
        self.queue.push_back(message);
    }

    fn post_msg(&mut self, hwnd: u64, message: u32, wparam: u64, lparam: u64) {
        self.post(Message {
            hwnd,
            message,
            wparam,
            lparam,
        });
    }

    /// Create a window for `class` and return its handle.
    pub fn create_window(
        &mut self,
        class: String,
        title: String,
        width: i32,
        height: i32,
        style: u64,
    ) -> u64 {
        self.create_window_at(class, title, 0, 0, width, height, style, 0, 0, 0)
    }

    /// Create a window with position, extended style, parent and menu/id.
    #[allow(clippy::too_many_arguments)]
    pub fn create_window_at(
        &mut self,
        class: String,
        title: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        style: u64,
        ex_style: u64,
        parent: u64,
        menu: u64,
    ) -> u64 {
        let wndproc = self.classes.get(&class).map_or(0, |c| c.wndproc);
        let cursor = self.classes.get(&class).map_or(0, |c| c.cursor);
        let icon = self.classes.get(&class).map_or(0, |c| c.icon);
        let hwnd = self.next_hwnd;
        self.next_hwnd += 4;
        self.windows.insert(
            hwnd,
            Window {
                class,
                wndproc,
                title,
                x,
                y,
                width,
                height,
                visible: false,
                minimized: false,
                destroyed: false,
                style,
                ex_style,
                parent,
                id: menu,
                instance: 0,
                menu,
                user_data: 0,
                extra: BTreeMap::new(),
                dirty: false,
                update_rect: None,
                cursor,
                icon,
                region: 0,
                layered: None,
                props: BTreeMap::new(),
                dpi_posted: false,
                windowpos_scratch: 0,
                dpi_rect_scratch: 0,
            },
        );
        hwnd
    }

    /// Non-client frame for a window style: `(border_x, border_y, caption)`.
    fn frame_metrics(style: u64) -> (i32, i32, i32) {
        const WS_BORDER: u64 = 0x0080_0000;
        const WS_DLGFRAME: u64 = 0x0040_0000;
        const WS_CAPTION: u64 = 0x00C0_0000;
        const WS_THICKFRAME: u64 = 0x0004_0000;
        let caption = if style & WS_CAPTION == WS_CAPTION {
            23
        } else {
            0
        };
        let border = if style & WS_THICKFRAME != 0 {
            8
        } else {
            i32::from(style & (WS_BORDER | WS_DLGFRAME) != 0)
        };
        (border, border, caption)
    }

    fn menu_height(window: &Window) -> i32 {
        const WS_CHILD: u64 = 0x4000_0000;
        if window.menu != 0 && window.style & WS_CHILD == 0 {
            19
        } else {
            0
        }
    }

    /// Client rectangle `(left, top, right, bottom)` of a live window.
    #[must_use]
    pub fn client_rect(&self, hwnd: u64) -> Option<(i32, i32, i32, i32)> {
        if hwnd == DESKTOP_HWND {
            return Some((0, 0, SCREEN_WIDTH, SCREEN_HEIGHT));
        }
        let window = self.windows.get(&hwnd)?;
        if window.destroyed {
            return None;
        }
        let (bx, by, caption) = Self::frame_metrics(window.style);
        let width = (window.width - 2 * bx).max(0);
        let height = (window.height - caption - 2 * by - Self::menu_height(window)).max(0);
        Some((0, 0, width, height))
    }

    /// Window rectangle `(left, top, right, bottom)`.
    #[must_use]
    pub fn window_rect(&self, hwnd: u64) -> Option<(i32, i32, i32, i32)> {
        if hwnd == DESKTOP_HWND {
            return Some((0, 0, SCREEN_WIDTH, SCREEN_HEIGHT));
        }
        let window = self.windows.get(&hwnd)?;
        if window.destroyed {
            return None;
        }
        Some((
            window.x,
            window.y,
            window.x + window.width,
            window.y + window.height,
        ))
    }

    /// Primary monitor rectangle.
    #[must_use]
    pub const fn primary_monitor_rect() -> (i32, i32, i32, i32) {
        (0, 0, SCREEN_WIDTH, SCREEN_HEIGHT)
    }

    /// Resolve a monitor handle (`0` means the primary monitor).
    #[must_use]
    pub const fn is_primary_monitor(handle: u64) -> bool {
        handle == 0 || handle == PRIMARY_MONITOR
    }

    /// Post a `WM_TIMER` for every expired timer (coalescing duplicates),
    /// then re-arm it.
    pub fn pump_timers(&mut self) {
        let now = Instant::now();
        let mut due = Vec::new();
        for timer in self.timers.values_mut() {
            if timer.next_due <= now {
                due.push((timer.hwnd, timer.id, timer.callback));
                timer.next_due = now + Duration::from_millis(u64::from(timer.elapse.max(1)));
            }
        }
        for (hwnd, id, callback) in due {
            let already = self
                .queue
                .iter()
                .any(|m| m.message == WM_TIMER && m.hwnd == hwnd && m.wparam == id);
            if !already {
                self.post_msg(hwnd, WM_TIMER, id, callback);
            }
        }
    }

    /// `QS_*` bits describing the current queue.
    #[must_use]
    pub fn queue_bits(&self) -> u32 {
        let mut bits = 0u32;
        for message in &self.queue {
            bits |= match message.message {
                WM_TIMER => 0x0010,  // QS_TIMER
                WM_PAINT => 0x0020,  // QS_PAINT
                WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP | WM_CHAR => 0x0001, // QS_KEY
                WM_MOUSEMOVE => 0x0002, // QS_MOUSEMOVE
                WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
                | WM_MBUTTONUP | WM_MOUSEWHEEL => 0x0004, // QS_MOUSEBUTTON
                _ => 0x0008,        // QS_POSTMESSAGE
            };
        }
        if !self.raw_input.is_empty() {
            bits |= 0x0400; // QS_RAWINPUT
        }
        bits
    }

    /// Whether pending input matches a `MsgWaitForMultipleObjects` wake mask.
    pub fn has_input_for_mask(&mut self, mask: u32) -> bool {
        self.pump_timers();
        self.queue_bits() & mask != 0
    }

    /// IME context for `hwnd` (0 follows the focus window).
    pub fn ime_context(&mut self, hwnd: u64) -> u64 {
        let target = if hwnd == 0 { self.focus } else { hwnd };
        if target == 0 || !self.windows.contains_key(&target) {
            return 0;
        }
        if let Some(context) = self.ime_contexts.get(&target) {
            return *context;
        }
        let context = 0x0001_0001u64.wrapping_add(self.next_ime * 4);
        self.next_ime += 1;
        self.ime_contexts.insert(target, context);
        context
    }

    /// `ImmReleaseContext`: forget the context when it matches.
    pub fn ime_release(&mut self, hwnd: u64, context: u64) -> bool {
        let target = if hwnd == 0 { self.focus } else { hwnd };
        if self.ime_contexts.get(&target) == Some(&context) {
            self.ime_contexts.remove(&target);
            true
        } else {
            context != 0
        }
    }

    /// `ImmAssociateContext`: install a new context (0 detaches) and return
    /// the previous one.
    pub fn ime_associate(&mut self, hwnd: u64, context: u64) -> u64 {
        let target = if hwnd == 0 { self.focus } else { hwnd };
        if target == 0 {
            return 0;
        }
        if context == 0 {
            self.ime_contexts.remove(&target).unwrap_or(0)
        } else {
            self.ime_contexts.insert(target, context).unwrap_or(0)
        }
    }

    /// Window currently associated with an IME context handle.
    fn ime_window_for_context(&self, context: u64) -> Option<u64> {
        self.ime_contexts
            .iter()
            .find_map(|(hwnd, ctx)| (*ctx == context).then_some(*hwnd))
    }

    /// `ImmSetCompositionStringW` state update: store the composition
    /// (GCS_COMPSTR) or result (GCS_RESULTSTR) string and queue the
    /// matching `WM_IME_*` messages to the associated window.
    pub fn ime_set_composition(&mut self, context: u64, dw_index: u64, units: &[u16]) -> bool {
        if context == 0 {
            return false;
        }
        let window = self.ime_window_for_context(context);
        match dw_index {
            0x0008 | 0x0002 => {
                // GCS_COMPSTR / GCS_COMPREADSTR
                let was_empty = self
                    .ime_compositions
                    .get(&context)
                    .map_or(true, |value| value.is_empty());
                self.ime_compositions.insert(context, units.to_vec());
                if let Some(hwnd) = window {
                    if was_empty && !units.is_empty() {
                        self.post(Message {
                            hwnd,
                            message: WM_IME_STARTCOMPOSITION,
                            wparam: 0,
                            lparam: 0,
                        });
                    }
                    self.post(Message {
                        hwnd,
                        message: WM_IME_COMPOSITION,
                        wparam: 0,
                        lparam: 0x0008,
                    });
                }
                true
            }
            0x0200 | 0x0400 => {
                // GCS_RESULTSTR / GCS_RESULTREADSTR
                self.ime_results.insert(context, units.to_vec());
                true
            }
            _ => false,
        }
    }

    /// Current composition (`result=false`) or committed result string.
    #[must_use]
    pub fn ime_composition(&self, context: u64, result: bool) -> Vec<u16> {
        let source = if result {
            &self.ime_results
        } else {
            &self.ime_compositions
        };
        source.get(&context).cloned().unwrap_or_default()
    }

    /// Commit the composition string into the result string
    /// (`ImmNotifyIME` ISC_COMMITSTR), queueing the composition and
    /// end-composition messages.
    pub fn ime_commit(&mut self, context: u64) -> bool {
        let Some(comp) = self.ime_compositions.remove(&context) else {
            return false;
        };
        if comp.is_empty() {
            return false;
        }
        self.ime_results.insert(context, comp);
        if let Some(hwnd) = self.ime_window_for_context(context) {
            self.post(Message {
                hwnd,
                message: WM_IME_COMPOSITION,
                wparam: 0,
                lparam: 0x0200,
            });
            self.post(Message {
                hwnd,
                message: WM_IME_ENDCOMPOSITION,
                wparam: 0,
                lparam: 0,
            });
        }
        true
    }
}

fn arch(win32: &Win32) -> GuestArch {
    win32.arch()
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// Reinterpret the low 32 bits of `value` as an `i32`.
fn low_i32(value: u64) -> i32 {
    i32::from_ne_bytes((value as u32).to_ne_bytes())
}

fn read_ptr(win32: &Win32, at: u64) -> u64 {
    if arch(win32) == GuestArch::X64 {
        win32.memory.read_u64(at).unwrap_or(0)
    } else {
        u64::from(win32.memory.read_u32(at).unwrap_or(0))
    }
}

fn write_ptr(win32: &mut Win32, at: u64, value: u64) {
    if at == 0 {
        return;
    }
    if arch(win32) == GuestArch::X64 {
        let _ = win32.memory.write_u64(at, value);
    } else {
        let _ = win32.memory.write_u32(at, value as u32);
    }
}

fn read_cstring(win32: &Win32, address: u64) -> String {
    if address == 0 {
        return String::new();
    }
    win32
        .memory
        .read_cstring(address, 260)
        .unwrap_or_default()
}

fn read_wide(win32: &Win32, address: u64) -> String {
    if address == 0 {
        return String::new();
    }
    let mut out = String::new();
    for i in 0..260u64 {
        let unit = win32.memory.read_u16(address + i * 2).unwrap_or(0);
        if unit == 0 {
            break;
        }
        out.push(char::from_u32(u32::from(unit)).unwrap_or('?'));
    }
    out
}

/// Write a NUL-terminated ANSI string, truncated to `capacity` bytes.
fn write_cstring(win32: &mut Win32, at: u64, text: &str, capacity: usize) -> usize {
    if at == 0 || capacity == 0 {
        return 0;
    }
    let bytes = text.as_bytes();
    let count = bytes.len().min(capacity - 1);
    let _ = win32.memory.write(at, &bytes[..count]);
    let _ = win32.memory.write_u8(at + count as u64, 0);
    count
}

/// Write a NUL-terminated UTF-16 string, truncated to `capacity` units.
fn write_wide(win32: &mut Win32, at: u64, text: &str, capacity: usize) -> usize {
    if at == 0 || capacity == 0 {
        return 0;
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let count = units.len().min(capacity - 1);
    for (i, unit) in units[..count].iter().enumerate() {
        let _ = win32.memory.write_u16(at + i as u64 * 2, *unit);
    }
    let _ = win32.memory.write_u16(at + count as u64 * 2, 0);
    count
}

fn read_rect(win32: &Win32, ptr: u64) -> (i32, i32, i32, i32) {
    if ptr == 0 {
        return (0, 0, 0, 0);
    }
    (
        low_i32(u64::from(win32.memory.read_u32(ptr).unwrap_or(0))),
        low_i32(u64::from(win32.memory.read_u32(ptr + 4).unwrap_or(0))),
        low_i32(u64::from(win32.memory.read_u32(ptr + 8).unwrap_or(0))),
        low_i32(u64::from(win32.memory.read_u32(ptr + 12).unwrap_or(0))),
    )
}

fn write_rect(win32: &mut Win32, ptr: u64, rect: (i32, i32, i32, i32)) {
    if ptr == 0 {
        return;
    }
    let _ = win32.memory.write_u32(ptr, rect.0 as u32);
    let _ = win32.memory.write_u32(ptr + 4, rect.1 as u32);
    let _ = win32.memory.write_u32(ptr + 8, rect.2 as u32);
    let _ = win32.memory.write_u32(ptr + 12, rect.3 as u32);
}

/// Read a `POINT` passed by value.  x64 receives it packed into one
/// argument slot; x86 passes it as two 32-bit stack arguments.
fn read_point_arg(win32: &Win32, args: &[u64], index: usize) -> (i32, i32) {
    if arch(win32) == GuestArch::X64 {
        let packed = arg(args, index);
        (low_i32(packed), low_i32(packed >> 32))
    } else {
        (low_i32(arg(args, index)), low_i32(arg(args, index + 1)))
    }
}

fn message_matches(message: &Message, hwnd: u64, filter_min: u32, filter_max: u32) -> bool {
    (hwnd == 0 || message.hwnd == hwnd)
        && (filter_max == 0 || (message.message >= filter_min && message.message <= filter_max))
}

/// Write a `MSG` structure into guest memory. `GetMessage`/`PeekMessage`
/// and the session's blocking path share this layout for both pointer
/// widths.
pub fn write_message(win32: &mut Win32, ptr: u64, msg: &Message) {
    if ptr == 0 {
        return;
    }
    let x64 = arch(win32) == GuestArch::X64;
    let (px, py) = win32.user32.cursor_pos;
    if x64 {
        let _ = win32.memory.write_u64(ptr, msg.hwnd);
        let _ = win32.memory.write_u32(ptr + 8, msg.message);
        let _ = win32.memory.write_u32(ptr + 12, 0);
        let _ = win32.memory.write_u64(ptr + 16, msg.wparam);
        let _ = win32.memory.write_u64(ptr + 24, msg.lparam);
        let _ = win32.memory.write_u32(ptr + 32, 0);
        let _ = win32.memory.write_u32(ptr + 36, px as u32);
        let _ = win32.memory.write_u32(ptr + 40, py as u32);
    } else {
        let _ = win32.memory.write_u32(ptr, msg.hwnd as u32);
        let _ = win32.memory.write_u32(ptr + 4, msg.message);
        let _ = win32.memory.write_u32(ptr + 8, msg.wparam as u32);
        let _ = win32.memory.write_u32(ptr + 12, msg.lparam as u32);
        let _ = win32.memory.write_u32(ptr + 16, 0);
        let _ = win32.memory.write_u32(ptr + 20, px as u32);
        let _ = win32.memory.write_u32(ptr + 24, py as u32);
    }
}

/// Read the message id from a guest `MSG`.
fn message_id(win32: &Win32, ptr: u64) -> u32 {
    let offset = if arch(win32) == GuestArch::X64 { 8 } else { 4 };
    win32.memory.read_u32(ptr + offset).unwrap_or(0)
}

/// Read a message's word/long parameters from a guest `MSG`.
fn message_params(win32: &Win32, ptr: u64) -> (u64, u64) {
    if arch(win32) == GuestArch::X64 {
        (
            win32.memory.read_u64(ptr + 16).unwrap_or(0),
            win32.memory.read_u64(ptr + 24).unwrap_or(0),
        )
    } else {
        (
            u64::from(win32.memory.read_u32(ptr + 8).unwrap_or(0)),
            u64::from(win32.memory.read_u32(ptr + 12).unwrap_or(0)),
        )
    }
}

fn live_window(win32: &Win32, hwnd: u64) -> Option<&Window> {
    win32
        .user32
        .windows
        .get(&hwnd)
        .filter(|window| !window.destroyed)
}

fn frame_of(win32: &Win32, hwnd: u64) -> (i32, i32, i32) {
    live_window(win32, hwnd).map_or((0, 0, 0), |w| User32::frame_metrics(w.style))
}

fn client_size(win32: &Win32, hwnd: u64) -> (i32, i32) {
    win32
        .user32
        .client_rect(hwnd)
        .map_or((0, 0), |r| (r.2 - r.0, r.3 - r.1))
}

fn post_msg(win32: &mut Win32, hwnd: u64, message: u32, wparam: u64, lparam: u64) {
    win32.user32.post_msg(hwnd, message, wparam, lparam);
}

fn activate_messages(win32: &mut Win32, hwnd: u64) {
    post_msg(win32, hwnd, WM_ACTIVATEAPP, 1, 0);
    post_msg(win32, hwnd, WM_ACTIVATE, WA_ACTIVE, 0);
    post_msg(win32, hwnd, WM_SETFOCUS, 0, 0);
    post_msg(win32, hwnd, WM_SETCURSOR, hwnd, 0x0200_0001);
    win32.user32.focus = hwnd;
    win32.user32.active = hwnd;
    win32.user32.foreground = hwnd;
}

fn deactivate_messages(win32: &mut Win32, hwnd: u64) {
    post_msg(win32, hwnd, WM_KILLFOCUS, 0, 0);
    post_msg(win32, hwnd, WM_ACTIVATE, WA_INACTIVE, 0);
    post_msg(win32, hwnd, WM_ACTIVATEAPP, 0, 0);
    if win32.user32.focus == hwnd {
        win32.user32.focus = 0;
    }
}

/// Fill the per-window scratch with a `WINDOWPOS` and post
/// `WM_WINDOWPOSCHANGED`.
fn post_windowpos_changed(win32: &mut Win32, hwnd: u64, flags: u32) {
    let Some((scratch, x, y, cx, cy)) = win32.user32.windows.get(&hwnd).map(|w| {
        (
            w.windowpos_scratch,
            w.x,
            w.y,
            w.width,
            w.height,
        )
    }) else {
        return;
    };
    if scratch != 0 {
        let x64 = arch(win32) == GuestArch::X64;
        if x64 {
            let _ = win32.memory.write_u64(scratch, hwnd);
            let _ = win32.memory.write_u64(scratch + 8, 0);
            let _ = win32.memory.write_u32(scratch + 16, x as u32);
            let _ = win32.memory.write_u32(scratch + 20, y as u32);
            let _ = win32.memory.write_u32(scratch + 24, cx as u32);
            let _ = win32.memory.write_u32(scratch + 28, cy as u32);
            let _ = win32.memory.write_u32(scratch + 32, flags);
        } else {
            let _ = win32.memory.write_u32(scratch, hwnd as u32);
            let _ = win32.memory.write_u32(scratch + 4, 0);
            let _ = win32.memory.write_u32(scratch + 8, x as u32);
            let _ = win32.memory.write_u32(scratch + 12, y as u32);
            let _ = win32.memory.write_u32(scratch + 16, cx as u32);
            let _ = win32.memory.write_u32(scratch + 20, cy as u32);
            let _ = win32.memory.write_u32(scratch + 24, flags);
        }
    }
    post_msg(win32, hwnd, WM_WINDOWPOSCHANGED, 0, scratch);
}

/// Post `WM_DPICHANGED` (96 DPI) with a suggested `RECT`.
fn post_dpi_changed(win32: &mut Win32, hwnd: u64) {
    let Some((scratch, rect, already)) = win32.user32.windows.get(&hwnd).map(|w| {
        (
            w.dpi_rect_scratch,
            (w.x, w.y, w.x + w.width, w.y + w.height),
            w.dpi_posted,
        )
    }) else {
        return;
    };
    if already {
        return;
    }
    if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
        window.dpi_posted = true;
    }
    if scratch != 0 {
        write_rect(win32, scratch, rect);
    }
    let dpi = 96u64;
    post_msg(
        win32,
        hwnd,
        WM_DPICHANGED,
        dpi | (dpi << 16),
        scratch,
    );
}

/// Show/hide a window, synthesising the activation and sizing messages
/// SDL's Windows backend expects.  Returns the previous visibility.
fn show_window_inner(win32: &mut Win32, hwnd: u64, cmd: i32) -> u64 {
    let Some((was_visible, width, height)) = live_window(win32, hwnd)
        .map(|w| (w.visible, w.width, w.height))
    else {
        return 0;
    };
    let visible = cmd != SW_HIDE;
    if visible && !was_visible {
        let minimized = matches!(cmd, SW_SHOWMINIMIZED | SW_MINIMIZE | SW_SHOWMINNOACTIVE);
        if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
            window.visible = true;
            window.minimized = minimized;
            window.style |= 0x1000_0000; // WS_VISIBLE
        }
        post_msg(win32, hwnd, WM_SHOWWINDOW, 1, 0);
        activate_messages(win32, hwnd);
        let (width, height) = client_size(win32, hwnd);
        let _ = (width, height);
        let (cw, ch) = client_size(win32, hwnd);
        post_msg(
            win32,
            hwnd,
            WM_SIZE,
            0, // SIZE_RESTORED
            u64::from(cw as u32) | (u64::from(ch as u32) << 16),
        );
        post_dpi_changed(win32, hwnd);
        post_windowpos_changed(win32, hwnd, 0);
    } else if !visible && was_visible {
        if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
            window.visible = false;
            window.style &= !0x1000_0000;
        }
        post_msg(win32, hwnd, WM_SHOWWINDOW, 0, 0);
        deactivate_messages(win32, hwnd);
    }
    let _ = (width, height);
    u64::from(was_visible)
}

/// Destroy a window: post `WM_DESTROY`/`WM_NCDESTROY` and retire it.
fn destroy_window_inner(win32: &mut Win32, hwnd: u64) -> u64 {
    let Some((has_proc, was_active)) = win32
        .user32
        .windows
        .get(&hwnd)
        .filter(|w| !w.destroyed)
        .map(|w| (w.wndproc != 0, win32.user32.active == hwnd))
    else {
        return 0;
    };
    post_msg(win32, hwnd, WM_DESTROY, 0, 0);
    post_msg(win32, hwnd, WM_NCDESTROY, 0, 0);
    if !has_proc {
        // No guest procedure will run DefWindowProc(WM_DESTROY), so post
        // the quit message ourselves to keep `while (GetMessage(...))`
        // loops terminating.
        win32.user32.post(Message {
            hwnd: 0,
            message: WM_QUIT,
            wparam: 0,
            lparam: 0,
        });
        win32.notify_message_queued();
    }
    if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
        window.destroyed = true;
        window.visible = false;
    }
    if was_active {
        win32.user32.active = 0;
    }
    if win32.user32.focus == hwnd {
        win32.user32.focus = 0;
    }
    if win32.user32.capture == hwnd {
        win32.user32.capture = 0;
    }
    if win32.user32.foreground == hwnd {
        win32.user32.foreground = 0;
    }
    1
}

// ---------------------------------------------------------------------------
// Window classes
// ---------------------------------------------------------------------------

fn register_class_common(win32: &mut Win32, args: &[u64], wide: bool, ex: bool) -> u64 {
    let ptr = arg(args, 0);
    if ptr == 0 {
        return 0;
    }
    let x64 = arch(win32) == GuestArch::X64;
    let (style_off, proc_off, inst_off, icon_off, cursor_off, bkgd_off, menu_off, name_off) =
        match (ex, x64) {
            (true, true) => (4, 8, 24, 32, 40, 48, 56, 64),
            (true, false) => (4, 8, 20, 24, 28, 32, 36, 40),
            (false, true) => (0, 8, 24, 32, 40, 48, 56, 64),
            (false, false) => (0, 4, 16, 20, 24, 28, 32, 36),
        };
    let wndproc = read_ptr(win32, ptr + proc_off);
    let name_ptr = read_ptr(win32, ptr + name_off);
    let name = if wide {
        read_wide(win32, name_ptr)
    } else {
        read_cstring(win32, name_ptr)
    };
    let style = win32.memory.read_u32(ptr + style_off).unwrap_or(0);
    let instance = read_ptr(win32, ptr + inst_off);
    let icon = read_ptr(win32, ptr + icon_off);
    let cursor = read_ptr(win32, ptr + cursor_off);
    let background = read_ptr(win32, ptr + bkgd_off);
    let menu = read_ptr(win32, ptr + menu_off);
    win32.user32.register_class_ex(
        name,
        wndproc,
        name_ptr,
        style,
        icon,
        cursor,
        background,
        menu,
        instance,
    )
}

fn register_class_a(win32: &mut Win32, args: &[u64]) -> u64 {
    register_class_common(win32, args, false, false)
}

fn register_class_w(win32: &mut Win32, args: &[u64]) -> u64 {
    register_class_common(win32, args, true, false)
}

fn register_class_ex_a(win32: &mut Win32, args: &[u64]) -> u64 {
    register_class_common(win32, args, false, true)
}

fn register_class_ex_w(win32: &mut Win32, args: &[u64]) -> u64 {
    register_class_common(win32, args, true, true)
}

fn unregister_class(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name_ptr = arg(args, 1);
    let name = if wide {
        read_wide(win32, name_ptr)
    } else {
        read_cstring(win32, name_ptr)
    };
    u64::from(win32.user32.unregister_class(&name))
}

/// `GetClassInfoExA/W(hInstance, lpszClass, lpWndClassEx)`.
fn get_class_info_ex(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name_ptr = arg(args, 1);
    let out = arg(args, 2);
    let name = if wide {
        read_wide(win32, name_ptr)
    } else {
        read_cstring(win32, name_ptr)
    };
    let Some(class) = win32.user32.class(&name).cloned() else {
        return 0;
    };
    if out == 0 {
        return 1;
    }
    let x64 = arch(win32) == GuestArch::X64;
    let (cb_cls, cb_wnd, icon_sm_off) = if x64 { (16, 20, 72) } else { (12, 16, 44) };
    let _ = win32.memory.write_u32(out, if x64 { 80 } else { 48 });
    let _ = win32.memory.write_u32(out + 4, class.style);
    write_ptr(win32, out + 8, class.wndproc);
    let _ = win32.memory.write_u32(out + cb_cls, 0);
    let _ = win32.memory.write_u32(out + cb_wnd, 0);
    write_ptr(win32, out + if x64 { 24 } else { 20 }, class.instance);
    write_ptr(win32, out + if x64 { 32 } else { 24 }, class.icon);
    write_ptr(win32, out + if x64 { 40 } else { 28 }, class.cursor);
    write_ptr(win32, out + if x64 { 48 } else { 32 }, class.background);
    write_ptr(win32, out + if x64 { 56 } else { 36 }, class.menu);
    write_ptr(win32, out + if x64 { 64 } else { 40 }, class.name_ptr);
    write_ptr(win32, out + icon_sm_off, class.icon);
    1
}

// ---------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn create_window(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let class = if wide {
        read_wide(win32, arg(args, 1))
    } else {
        read_cstring(win32, arg(args, 1))
    };
    let title = if wide {
        read_wide(win32, arg(args, 2))
    } else {
        read_cstring(win32, arg(args, 2))
    };
    let style = arg(args, 3);
    let mut x = low_i32(arg(args, 4));
    let mut y = low_i32(arg(args, 5));
    // CW_USEDEFAULT
    if arg(args, 4) as u32 == 0x8000_0000 {
        x = 0;
    }
    if arg(args, 5) as u32 == 0x8000_0000 {
        y = 0;
    }
    let width = low_i32(arg(args, 6));
    let height = low_i32(arg(args, 7));
    let parent = arg(args, 8);
    let menu = arg(args, 9);
    let instance = arg(args, 10);
    let hwnd = win32.user32.create_window_at(
        class,
        title,
        x,
        y,
        width.max(0),
        height.max(0),
        style,
        arg(args, 0),
        parent,
        menu,
    );
    let scratch = win32
        .memory
        .allocate(0x80, Protect::ReadWrite)
        .unwrap_or(0);
    if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
        window.instance = instance;
        window.windowpos_scratch = scratch;
        window.dpi_rect_scratch = scratch + 0x40;
    }
    win32.user32.active = hwnd;
    win32.user32.foreground = hwnd;
    // Real CreateWindowEx delivers WM_CREATE before returning.  Guest
    // re-entry is session-owned, so the message is queued ahead of the
    // ShowWindow messages instead.
    post_msg(win32, hwnd, WM_CREATE, 0, 0);
    hwnd
}

fn destroy_window(win32: &mut Win32, args: &[u64]) -> u64 {
    destroy_window_inner(win32, arg(args, 0))
}

fn show_window(win32: &mut Win32, args: &[u64]) -> u64 {
    show_window_inner(win32, arg(args, 0), low_i32(arg(args, 1)))
}

fn get_client_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let rect = arg(args, 1);
    let Some((left, top, right, bottom)) = win32.user32.client_rect(hwnd) else {
        return 0;
    };
    write_rect(win32, rect, (left, top, right, bottom));
    1
}

fn get_window_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let rect = arg(args, 1);
    let Some(window_rect) = win32.user32.window_rect(hwnd) else {
        return 0;
    };
    write_rect(win32, rect, window_rect);
    1
}

fn adjust_window_rect(win32: &mut Win32, args: &[u64], _ex: bool) -> u64 {
    let rect_ptr = arg(args, 0);
    let style = arg(args, 1);
    let menu = arg(args, 2);
    if rect_ptr == 0 {
        return 0;
    }
    let (bx, by, caption) = User32::frame_metrics(style);
    let menu_height = if menu != 0 { 19 } else { 0 };
    let mut rect = read_rect(win32, rect_ptr);
    rect.0 -= bx;
    rect.1 -= caption + by;
    rect.2 += bx;
    rect.3 += caption + by + menu_height;
    write_rect(win32, rect_ptr, rect);
    1
}

fn adjust_window_rect_plain(win32: &mut Win32, args: &[u64]) -> u64 {
    adjust_window_rect(win32, args, false)
}

fn adjust_window_rect_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    adjust_window_rect(win32, args, true)
}

fn client_to_screen(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let point = arg(args, 1);
    let (bx, by, caption) = frame_of(win32, hwnd);
    let (wx, wy) = live_window(win32, hwnd).map_or((0, 0), |w| (w.x, w.y));
    let (dx, dy) = (wx + bx, wy + caption + by);
    if point != 0 {
        let x = low_i32(u64::from(win32.memory.read_u32(point).unwrap_or(0)));
        let y = low_i32(u64::from(win32.memory.read_u32(point + 4).unwrap_or(0)));
        let _ = win32.memory.write_u32(point, (x + dx) as u32);
        let _ = win32.memory.write_u32(point + 4, (y + dy) as u32);
    }
    1
}

fn screen_to_client(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let point = arg(args, 1);
    let (bx, by, caption) = frame_of(win32, hwnd);
    let (wx, wy) = live_window(win32, hwnd).map_or((0, 0), |w| (w.x, w.y));
    let (dx, dy) = (wx + bx, wy + caption + by);
    if point != 0 {
        let x = low_i32(u64::from(win32.memory.read_u32(point).unwrap_or(0)));
        let y = low_i32(u64::from(win32.memory.read_u32(point + 4).unwrap_or(0)));
        let _ = win32.memory.write_u32(point, (x - dx) as u32);
        let _ = win32.memory.write_u32(point + 4, (y - dy) as u32);
    }
    1
}

fn set_window_text(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let hwnd = arg(args, 0);
    let text = if wide {
        read_wide(win32, arg(args, 1))
    } else {
        read_cstring(win32, arg(args, 1))
    };
    if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
        window.title = text;
    }
    1
}

fn get_window_text(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let hwnd = arg(args, 0);
    let buffer = arg(args, 1);
    let capacity = arg(args, 2) as usize;
    let title = live_window(win32, hwnd).map_or_else(String::new, |w| w.title.clone());
    if wide {
        u64::from(write_wide(win32, buffer, &title, capacity) as u32)
    } else {
        u64::from(write_cstring(win32, buffer, &title, capacity) as u32)
    }
}

fn get_window_text_length(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let hwnd = arg(args, 0);
    let title = live_window(win32, hwnd).map_or_else(String::new, |w| w.title.clone());
    if wide {
        title.encode_utf16().count() as u64
    } else {
        title.len() as u64
    }
}

fn get_window_long(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let index = low_i32(arg(args, 1));
    let Some(window) = win32.user32.windows.get(&hwnd) else {
        return 0;
    };
    match index {
        -4 => window.wndproc,
        -6 => window.instance,
        -8 => window.parent,
        -12 => window.id,
        -16 => window.style,
        -20 => window.ex_style,
        -21 => window.user_data,
        _ => window.extra.get(&index).copied().unwrap_or(0),
    }
}

fn set_window_long(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let index = low_i32(arg(args, 1));
    let value = arg(args, 2);
    let Some(window) = win32.user32.windows.get_mut(&hwnd) else {
        return 0;
    };
    let slot = match index {
        -4 => &mut window.wndproc,
        -6 => &mut window.instance,
        -8 => &mut window.parent,
        -12 => &mut window.id,
        -16 => &mut window.style,
        -20 => &mut window.ex_style,
        -21 => &mut window.user_data,
        _ => {
            return window.extra.insert(index, value).unwrap_or(0);
        }
    };
    let old = *slot;
    *slot = value;
    old
}

fn set_window_pos(win32: &mut Win32, args: &[u64]) -> u64 {
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SWP_HIDEWINDOW: u32 = 0x0080;
    let hwnd = arg(args, 0);
    let insert_after = arg(args, 1);
    let mut x = low_i32(arg(args, 2));
    let mut y = low_i32(arg(args, 3));
    let mut cx = low_i32(arg(args, 4));
    let mut cy = low_i32(arg(args, 5));
    let flags = arg(args, 6) as u32;
    let Some(window) = win32.user32.windows.get(&hwnd).filter(|w| !w.destroyed) else {
        return 0;
    };
    if flags & SWP_NOSIZE != 0 {
        cx = window.width;
        cy = window.height;
    }
    if flags & SWP_NOMOVE != 0 {
        x = window.x;
        y = window.y;
    }
    let old = (window.x, window.y, window.width, window.height);
    let Some(window) = win32.user32.windows.get_mut(&hwnd) else {
        return 0;
    };
    if flags & SWP_NOSIZE == 0 {
        if cx > 0 {
            window.width = cx;
        }
        if cy > 0 {
            window.height = cy;
        }
    }
    if flags & SWP_NOMOVE == 0 {
        window.x = x;
        window.y = y;
    }
    let new = (window.x, window.y, window.width, window.height);
    if flags & SWP_NOZORDER == 0 && insert_after != hwnd {
        win32.user32.active = hwnd;
    }
    let _ = insert_after;
    if flags & SWP_SHOWWINDOW != 0 {
        show_window_inner(win32, hwnd, 1);
    } else if flags & SWP_HIDEWINDOW != 0 {
        show_window_inner(win32, hwnd, SW_HIDE);
    }
    post_windowpos_changed(win32, hwnd, flags);
    if new.0 != old.0 || new.1 != old.1 {
        post_msg(
            win32,
            hwnd,
            WM_MOVE,
            0,
            u64::from(new.0 as u32) | (u64::from(new.1 as u32) << 16),
        );
    }
    if new.2 != old.2 || new.3 != old.3 {
        let (cw, ch) = client_size(win32, hwnd);
        post_msg(
            win32,
            hwnd,
            WM_SIZE,
            0,
            u64::from(cw as u32) | (u64::from(ch as u32) << 16),
        );
    }
    1
}

#[allow(clippy::match_same_arms, clippy::too_many_lines)]
fn get_system_metrics(_win32: &mut Win32, args: &[u64]) -> u64 {
    let index = arg(args, 0) as u32;
    let value: i32 = match index {
        0 => SCREEN_WIDTH,  // SM_CXSCREEN
        1 => SCREEN_HEIGHT, // SM_CYSCREEN
        2 => 17,            // SM_CXVSCROLL
        3 => 17,            // SM_CYHSCROLL
        4 => 23,            // SM_CYCAPTION
        5 => 1,             // SM_CXBORDER
        6 => 1,             // SM_CYBORDER
        7 => 3,             // SM_CXDLGFRAME
        8 => 3,             // SM_CYDLGFRAME
        9 => 17,            // SM_CYVTHUMB
        10 => 17,           // SM_CXHTHUMB
        11 => 32,           // SM_CXICON
        12 => 32,           // SM_CYICON
        13 => 32,           // SM_CXCURSOR
        14 => 32,           // SM_CYCURSOR
        15 => 19,           // SM_CYMENU
        16 => SCREEN_WIDTH, // SM_CXFULLSCREEN
        17 => SCREEN_HEIGHT, // SM_CYFULLSCREEN
        19 => 1,            // SM_MOUSEPRESENT
        23 => 0,            // SM_SWAPBUTTON
        32 => 8,            // SM_CXFRAME
        33 => 8,            // SM_CYFRAME
        36 => 4,            // SM_CXDOUBLECLK
        37 => 4,            // SM_CYDOUBLECLK
        43 => 3,            // SM_CMOUSEBUTTONS
        49 => 16,           // SM_CXSMICON
        50 => 16,           // SM_CYSMICON
        68 => 4,            // SM_CXDRAG
        69 => 4,            // SM_CYDRAG
        75 => 1,            // SM_MOUSEWHEELPRESENT
        76 => 0,            // SM_XVIRTUALSCREEN
        77 => 0,            // SM_YVIRTUALSCREEN
        78 => SCREEN_WIDTH, // SM_CXVIRTUALSCREEN
        79 => SCREEN_HEIGHT, // SM_CYVIRTUALSCREEN
        80 => 1,            // SM_CMONITORS
        81 => 1,            // SM_SAMEDISPLAYFORMAT
        94 => 0,            // SM_DIGITIZER
        95 => 0,            // SM_MAXIMUMTOUCHES
        0x1000 => 0,        // SM_REMOTESESSION
        _ => 0,
    };
    value as u64 & 0xffff_ffff
}

fn get_desktop_window(_win32: &mut Win32, _args: &[u64]) -> u64 {
    DESKTOP_HWND
}

fn get_active_window(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.active
}

fn get_foreground_window(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.foreground
}

fn set_foreground_window(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    if live_window(win32, hwnd).is_none() {
        return 0;
    }
    let was_active = win32.user32.active == hwnd;
    win32.user32.foreground = hwnd;
    win32.user32.active = hwnd;
    if !was_active {
        activate_messages(win32, hwnd);
    }
    1
}

fn set_active_window(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let previous = win32.user32.active;
    if live_window(win32, hwnd).is_some() {
        win32.user32.active = hwnd;
        win32.user32.foreground = hwnd;
    }
    previous
}

fn bring_window_to_top(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    if live_window(win32, hwnd).is_none() {
        return 0;
    }
    win32.user32.active = hwnd;
    win32.user32.foreground = hwnd;
    1
}

fn set_focus(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let previous = win32.user32.focus;
    if hwnd != 0 && live_window(win32, hwnd).is_none() {
        return previous;
    }
    if previous == hwnd {
        return previous;
    }
    if previous != 0 {
        post_msg(win32, previous, WM_KILLFOCUS, hwnd, 0);
    }
    win32.user32.focus = hwnd;
    if hwnd != 0 {
        post_msg(win32, hwnd, WM_SETFOCUS, previous, 0);
        win32.user32.active = hwnd;
    }
    previous
}

fn get_focus(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.focus
}

fn get_capture(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.capture
}

fn is_child(win32: &mut Win32, args: &[u64]) -> u64 {
    let parent = arg(args, 0);
    let mut child = arg(args, 1);
    if child == parent {
        return 0;
    }
    if parent == DESKTOP_HWND {
        return u64::from(
            live_window(win32, child).is_some_and(|w| w.parent == 0 || w.parent == DESKTOP_HWND),
        );
    }
    for _ in 0..64 {
        let Some(window) = win32.user32.windows.get(&child) else {
            break;
        };
        if window.parent == parent {
            return 1;
        }
        if window.parent == 0 {
            break;
        }
        child = window.parent;
    }
    0
}

fn get_parent(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    win32
        .user32
        .windows
        .get(&hwnd)
        .filter(|w| !w.destroyed)
        .map_or(0, |w| w.parent)
}

fn get_dlg_item(win32: &mut Win32, args: &[u64]) -> u64 {
    let parent = arg(args, 0);
    let id = arg(args, 1);
    win32
        .user32
        .windows
        .iter()
        .find(|(_, w)| !w.destroyed && w.parent == parent && w.id == id)
        .map_or(0, |(hwnd, _)| *hwnd)
}

fn get_menu(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    win32
        .user32
        .windows
        .get(&hwnd)
        .map_or(0, |w| w.menu)
}

fn is_window(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    u64::from(hwnd == DESKTOP_HWND || live_window(win32, hwnd).is_some())
}

fn is_window_visible(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    u64::from(live_window(win32, hwnd).is_some_and(|w| w.visible))
}

fn is_iconic(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    u64::from(live_window(win32, hwnd).is_some_and(|w| w.minimized))
}

fn window_from_point(win32: &mut Win32, args: &[u64]) -> u64 {
    let (x, y) = read_point_arg(win32, args, 0);
    let found = win32
        .user32
        .windows
        .iter()
        .rev()
        .find(|(_, w)| {
            !w.destroyed
                && w.visible
                && x >= w.x
                && y >= w.y
                && x < w.x + w.width
                && y < w.y + w.height
        })
        .map(|(hwnd, _)| *hwnd);
    found.unwrap_or(DESKTOP_HWND)
}

fn window_from_dc(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.active
}

fn pt_in_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let rect = read_rect(win32, arg(args, 0));
    let (x, y) = read_point_arg(win32, args, 1);
    u64::from(x >= rect.0 && x < rect.2 && y >= rect.1 && y < rect.3)
}

fn is_rect_empty(win32: &mut Win32, args: &[u64]) -> u64 {
    let rect = read_rect(win32, arg(args, 0));
    u64::from(rect.2 <= rect.0 || rect.3 <= rect.1)
}

fn offset_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let rect = arg(args, 0);
    let dx = low_i32(arg(args, 1));
    let dy = low_i32(arg(args, 2));
    if rect != 0 {
        for (offset, delta) in [(0u64, dx), (4, dy), (8, dx), (12, dy)] {
            let value = low_i32(u64::from(win32.memory.read_u32(rect + offset).unwrap_or(0)));
            let _ = win32
                .memory
                .write_u32(rect + offset, value.wrapping_add(delta) as u32);
        }
    }
    1
}

fn invalidate_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let rect_ptr = arg(args, 1);
    let rect = if rect_ptr != 0 {
        Some(read_rect(win32, rect_ptr))
    } else {
        None
    };
    let targets: Vec<u64> = if hwnd == 0 {
        win32
            .user32
            .windows
            .iter()
            .filter(|(_, w)| !w.destroyed)
            .map(|(h, _)| *h)
            .collect()
    } else {
        vec![hwnd]
    };
    for target in targets {
        let (_, _, right, bottom) = win32
            .user32
            .client_rect(target)
            .unwrap_or((0, 0, 0, 0));
        let update = rect.unwrap_or((0, 0, right, bottom));
        let Some(window) = win32.user32.windows.get_mut(&target) else {
            continue;
        };
        if window.destroyed {
            continue;
        }
        window.dirty = true;
        window.update_rect = Some(update);
        let already = win32
            .user32
            .queue
            .iter()
            .any(|m| m.hwnd == target && m.message == WM_PAINT);
        if !already {
            post_msg(win32, target, WM_PAINT, 0, 0);
        }
    }
    1
}

fn validate_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    if hwnd == 0 {
        for window in win32.user32.windows.values_mut() {
            window.dirty = false;
            window.update_rect = None;
        }
    } else if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
        window.dirty = false;
        window.update_rect = None;
    }
    1
}

fn get_update_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let rect = arg(args, 1);
    let erase = arg(args, 2);
    let Some(window) = win32.user32.windows.get(&hwnd) else {
        return 0;
    };
    if !window.dirty {
        return 0;
    }
    let update = window.update_rect.unwrap_or((0, 0, 0, 0));
    write_rect(win32, rect, update);
    if erase != 0 {
        if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
            window.dirty = false;
            window.update_rect = None;
        }
    }
    1
}

fn update_window(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let dirty = win32
        .user32
        .windows
        .get(&hwnd)
        .is_some_and(|w| w.dirty);
    if dirty {
        let already = win32
            .user32
            .queue
            .iter()
            .any(|m| m.hwnd == hwnd && m.message == WM_PAINT);
        if !already {
            post_msg(win32, hwnd, WM_PAINT, 0, 0);
        }
    }
    1
}

fn get_cursor_pos(win32: &mut Win32, args: &[u64]) -> u64 {
    let point = arg(args, 0);
    let (x, y) = win32.user32.cursor_pos;
    if point != 0 {
        let _ = win32.memory.write_u32(point, x as u32);
        let _ = win32.memory.write_u32(point + 4, y as u32);
    }
    1
}

fn set_cursor_pos(win32: &mut Win32, args: &[u64]) -> u64 {
    let x = low_i32(arg(args, 0)).clamp(0, SCREEN_WIDTH - 1);
    let y = low_i32(arg(args, 1)).clamp(0, SCREEN_HEIGHT - 1);
    win32.user32.cursor_pos = (x, y);
    1
}

fn clip_cursor(win32: &mut Win32, args: &[u64]) -> u64 {
    let rect = arg(args, 0);
    if rect == 0 {
        win32.user32.clip = None;
    } else {
        win32.user32.clip = Some(read_rect(win32, rect));
    }
    1
}

fn get_clip_cursor(win32: &mut Win32, args: &[u64]) -> u64 {
    let rect = arg(args, 0);
    let clip = win32
        .user32
        .clip
        .unwrap_or((0, 0, SCREEN_WIDTH, SCREEN_HEIGHT));
    write_rect(win32, rect, clip);
    1
}

fn set_cursor(win32: &mut Win32, args: &[u64]) -> u64 {
    let cursor = arg(args, 0);
    let previous = win32.user32.cursor;
    win32.user32.cursor = cursor;
    previous
}

fn get_cursor(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.cursor
}

fn show_cursor(win32: &mut Win32, args: &[u64]) -> u64 {
    let show = arg(args, 0) != 0;
    win32.user32.show_cursor += if show { 1 } else { -1 };
    (win32.user32.show_cursor as i64) as u64
}

/// `EqualRect(lprc1, lprc2)`: component-wise rectangle comparison.
fn equal_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let read = |ptr: u64| -> Option<[i32; 4]> {
        if ptr == 0 {
            return None;
        }
        let mut rect = [0i32; 4];
        for (slot, value) in rect.iter_mut().enumerate() {
            *value = win32.memory.read_u32(ptr + slot as u64 * 4).ok()? as i32;
        }
        Some(rect)
    };
    match (read(arg(args, 0)), read(arg(args, 1))) {
        (Some(a), Some(b)) => u64::from(a == b),
        _ => 0,
    }
}

fn window_matches(
    win32: &Win32,
    window: &Window,
    class_ptr: u64,
    title_ptr: u64,
    wide: bool,
) -> bool {
    if class_ptr != 0 {
        let class = if wide {
            read_wide(win32, class_ptr)
        } else {
            read_cstring(win32, class_ptr)
        };
        if !class.is_empty() && !window.class.eq_ignore_ascii_case(&class) {
            return false;
        }
    }
    if title_ptr != 0 {
        let title = if wide {
            read_wide(win32, title_ptr)
        } else {
            read_cstring(win32, title_ptr)
        };
        if !title.is_empty() && !window.title.eq_ignore_ascii_case(&title) {
            return false;
        }
    }
    true
}

/// `FindWindowA/W(lpClassName, lpWindowName)`: first top-level window
/// (creation order) matching the optional class/title, else NULL.
fn find_window(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let found = win32
        .user32
        .windows
        .iter()
        .find(|(_, window)| {
            !window.destroyed
                && window.parent == 0
                && window_matches(win32, window, arg(args, 0), arg(args, 1), wide)
        })
        .map(|(hwnd, _)| *hwnd)
        .unwrap_or(0);
    if found == 0 {
        win32.last_error = 2; // ERROR_FILE_NOT_FOUND
    }
    found
}

/// `FindWindowExA/W(hwndParent, hwndChildAfter, lpszClass, lpszTitle)`:
/// sibling search under `hwndParent` (top level when null), starting
/// after `hwndChildAfter`.
fn find_window_ex(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let parent = arg(args, 0);
    let after = arg(args, 1);
    let found = win32
        .user32
        .windows
        .iter()
        .filter(|(hwnd, window)| {
            **hwnd > after && !window.destroyed && window.parent == parent
        })
        .find(|(_, window)| window_matches(win32, window, arg(args, 2), arg(args, 3), wide))
        .map(|(hwnd, _)| *hwnd)
        .unwrap_or(0);
    if found == 0 {
        win32.last_error = 2; // ERROR_FILE_NOT_FOUND
    }
    found
}

/// `EnumDisplaySettingsExW`: same mode record as `EnumDisplaySettingsW`
/// (the Ex flags do not change the single emulated mode).
fn enum_display_settings_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    enum_display_settings(win32, args)
}

/// `CreateCursor`: mint a cursor handle in the same space `LoadCursor`
/// uses (no hotspot/pixel model behind it).
fn create_cursor(win32: &mut Win32, _args: &[u64]) -> u64 {
    let handle = 0x0003_0000 | (win32.user32.cursors.len() as u64 + 1);
    win32.user32.cursors.insert(handle);
    handle
}

/// `DestroyCursor(hCursor)`.
fn destroy_cursor(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.user32.cursors.remove(&arg(args, 0)))
}

/// `AppendMenuW`: menus are not modelled; accept the call inertly.
fn append_menu(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `CheckMenuItem`: items are never created, so the previous state is
/// always unchecked (0).
fn check_menu_item(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `CallNextHookEx`: no hook chain is modelled.
fn call_next_hook_ex(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

fn rect4_read(win32: &Win32, ptr: u64) -> Option<[i32; 4]> {
    if ptr == 0 {
        return None;
    }
    let mut rect = [0i32; 4];
    for (slot, value) in rect.iter_mut().enumerate() {
        *value = win32.memory.read_u32(ptr + slot as u64 * 4).ok()? as i32;
    }
    Some(rect)
}

fn rect4_write(win32: &mut Win32, ptr: u64, rect: &[i32; 4]) -> bool {
    if ptr == 0 {
        return false;
    }
    for (slot, value) in rect.iter().enumerate() {
        if win32
            .memory
            .write_u32(ptr + slot as u64 * 4, *value as u32)
            .is_err()
        {
            return false;
        }
    }
    true
}

fn rect_is_empty(rect: &[i32; 4]) -> bool {
    rect[2] <= rect[0] || rect[3] <= rect[1]
}

/// `CopyRect(lprcDst, lprcSrc)`.
fn copy_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    match rect4_read(win32, arg(args, 1)) {
        Some(rect) => u64::from(rect4_write(win32, arg(args, 0), &rect)),
        None => 0,
    }
}

/// `InflateRect(lprc, dx, dy)`.
fn inflate_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 0);
    let Some(mut rect) = rect4_read(win32, ptr) else {
        return 0;
    };
    let dx = arg(args, 1) as u32 as i32;
    let dy = arg(args, 2) as u32 as i32;
    rect[0] -= dx;
    rect[1] -= dy;
    rect[2] += dx;
    rect[3] += dy;
    u64::from(rect4_write(win32, ptr, &rect))
}

/// `IntersectRect(lprcDst, lprcSrc1, lprcSrc2)`.
fn intersect_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let (Some(a), Some(b)) = (rect4_read(win32, arg(args, 1)), rect4_read(win32, arg(args, 2))) else {
        return 0;
    };
    let out = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    if rect_is_empty(&out) {
        let _ = rect4_write(win32, arg(args, 0), &[0, 0, 0, 0]);
        0
    } else {
        u64::from(rect4_write(win32, arg(args, 0), &out))
    }
}

/// `UnionRect(lprcDst, lprcSrc1, lprcSrc2)`.
fn union_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let (Some(a), Some(b)) = (rect4_read(win32, arg(args, 1)), rect4_read(win32, arg(args, 2))) else {
        return 0;
    };
    let out = if rect_is_empty(&a) && rect_is_empty(&b) {
        [0, 0, 0, 0]
    } else if rect_is_empty(&a) {
        b
    } else if rect_is_empty(&b) {
        a
    } else {
        [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
    };
    if rect_is_empty(&out) {
        let _ = rect4_write(win32, arg(args, 0), &out);
        0
    } else {
        u64::from(rect4_write(win32, arg(args, 0), &out))
    }
}

/// `SetRectEmpty(lprc)`.
fn set_rect_empty(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(rect4_write(win32, arg(args, 0), &[0, 0, 0, 0]))
}

/// `IsZoomed(hWnd)`: maximized style bit, as in the main window model.
fn is_zoomed(win32: &mut Win32, args: &[u64]) -> u64 {
    win32
        .user32
        .windows
        .get(&arg(args, 0))
        .map_or(0, |w| u64::from(w.style & 0x0100_0000 != 0))
}

/// `GetAncestor(hWnd, gaFlags)`.
fn get_ancestor(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    if !win32.user32.windows.contains_key(&hwnd) {
        win32.last_error = 87;
        return 0;
    }
    match arg(args, 1) {
        1 => win32.user32.windows.get(&hwnd).map_or(0, |w| w.parent),
        2 | 3 => {
            let mut current = hwnd;
            loop {
                let parent = win32.user32.windows.get(&current).map_or(0, |w| w.parent);
                if parent == 0 || parent == current {
                    return current;
                }
                current = parent;
            }
        }
        _ => {
            win32.last_error = 87;
            0
        }
    }
}

/// `GetWindow(hWnd, uCmd)`.
fn get_window(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let Some(window) = win32.user32.windows.get(&hwnd) else {
        return 0;
    };
    let parent = window.parent;
    match arg(args, 1) {
        4 => parent, // GW_OWNER
        5 => win32
            .user32
            .windows
            .iter()
            .find(|(_, w)| !w.destroyed && w.parent == hwnd)
            .map_or(0, |(h, _)| *h),
        0 | 1 | 2 | 3 => {
            let siblings: Vec<u64> = win32
                .user32
                .windows
                .iter()
                .filter(|(_, w)| !w.destroyed && w.parent == parent)
                .map(|(h, _)| *h)
                .collect();
            let pos = siblings.iter().position(|h| *h == hwnd);
            match (arg(args, 1), pos) {
                (0, _) => siblings.first().copied().unwrap_or(0),
                (1, _) => siblings.last().copied().unwrap_or(0),
                (2, Some(index)) => siblings.get(index + 1).copied().unwrap_or(0),
                (3, Some(index)) if index > 0 => siblings[index - 1],
                _ => 0,
            }
        }
        _ => 0,
    }
}

/// `MoveWindow(hWnd, X, Y, nWidth, nHeight, bRepaint)`.
fn move_window(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    match win32.user32.windows.get_mut(&hwnd) {
        Some(window) if !window.destroyed => {
            window.x = arg(args, 1) as u32 as i32;
            window.y = arg(args, 2) as u32 as i32;
            window.width = arg(args, 3) as u32 as i32;
            window.height = arg(args, 4) as u32 as i32;
            1
        }
        _ => 0,
    }
}

/// `GetWindowPlacement(hWnd, lpwndpl)`: 52-byte `WINDOWPLACEMENT`.
fn get_window_placement(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let out = arg(args, 1);
    let Some(window) = win32.user32.windows.get(&hwnd) else {
        return 0;
    };
    if out == 0 {
        win32.last_error = 87;
        return 0;
    }
    let show_cmd = if window.minimized {
        2
    } else if window.style & 0x0100_0000 != 0 {
        3
    } else if window.visible {
        1
    } else {
        0
    };
    let normal = [
        window.x,
        window.y,
        window.x + window.width,
        window.y + window.height,
    ];
    let _ = win32.memory.write(out, &vec![0u8; 52]);
    let _ = win32.memory.write_u32(out, 52);
    let _ = win32.memory.write_u32(out + 8, show_cmd);
    rect4_write(win32, out + 28, &normal);
    1
}

/// `SetWindowPlacement(hWnd, lpwndpl)`.
fn set_window_placement(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let source = arg(args, 1);
    if source == 0 {
        return 0;
    }
    let show_cmd = win32.memory.read_u32(source + 8).unwrap_or(0);
    let normal = rect4_read(win32, source + 28);
    match win32.user32.windows.get_mut(&hwnd) {
        Some(window) if !window.destroyed => {
            if let Some(rect) = normal {
                window.x = rect[0];
                window.y = rect[1];
                window.width = rect[2] - rect[0];
                window.height = rect[3] - rect[1];
            }
            window.minimized = show_cmd == 2;
            window.visible = show_cmd != 0;
            1
        }
        _ => 0,
    }
}

/// `GetCaretPos(lpPoint)`: no caret is modelled; report the origin.
fn get_caret_pos(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = 87;
        return 0;
    }
    let _ = win32.memory.write(out, &[0u8; 8]);
    1
}

/// `GetCaretBlinkTime()`: the Windows default blink rate.
fn get_caret_blink_time(_win32: &mut Win32, _args: &[u64]) -> u64 {
    530
}

fn class_info_of<'a>(win32: &'a Win32, hwnd: u64) -> Option<(String, &'a ClassInfo)> {
    let window = win32.user32.windows.get(&hwnd)?;
    let info = win32
        .user32
        .classes
        .get(&window.class)
        .or_else(|| win32.user32.classes.get(&window.class.to_ascii_lowercase()))?;
    Some((window.class.clone(), info))
}

/// `GetClassLongW(hWnd, nIndex)` (legacy 32-bit getters).
fn get_class_long_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some((_, info)) = class_info_of(win32, arg(args, 0)) else {
        win32.last_error = 1400;
        return 0;
    };
    match arg(args, 1) as u32 as i32 {
        -4 => info.wndproc,
        -10 => info.background,
        -12 => info.cursor,
        -14 => info.icon,
        -16 => info.instance,
        -26 => u64::from(info.style),
        _ => 0,
    }
}

/// `SetClassLongW(hWnd, nIndex, dwNewLong)`: returns the previous value.
fn set_class_long_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let class_name = win32
        .user32
        .windows
        .get(&hwnd)
        .map(|w| w.class.clone());
    let Some(class_name) = class_name else {
        win32.last_error = 1400;
        return 0;
    };
    let key = if win32.user32.classes.contains_key(&class_name) {
        class_name
    } else {
        class_name.to_ascii_lowercase()
    };
    let Some(info) = win32.user32.classes.get_mut(&key) else {
        win32.last_error = 1400;
        return 0;
    };
    let value = arg(args, 2);
    match arg(args, 1) as u32 as i32 {
        -4 => {
            let previous = info.wndproc;
            info.wndproc = value;
            if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
                window.wndproc = value;
            }
            previous
        }
        -10 => {
            let previous = info.background;
            info.background = value;
            previous
        }
        -12 => {
            let previous = info.cursor;
            info.cursor = value;
            previous
        }
        -14 => {
            let previous = info.icon;
            info.icon = value;
            previous
        }
        -16 => {
            let previous = info.instance;
            info.instance = value;
            previous
        }
        -26 => {
            let previous = u64::from(info.style);
            info.style = value as u32;
            previous
        }
        _ => 0,
    }
}

/// `GetClipboardOwner()`.
fn get_clipboard_owner(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.clipboard_owner
}

/// `GetClipboardViewer()`: no viewer chain is modelled.
fn get_clipboard_viewer(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `GetOpenClipboardWindow()`.
fn get_open_clipboard_window(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.clipboard_owner
}

/// `GetInputState()`: no queued input at the Win32 layer.
fn get_input_state(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `GetKeyNameTextW(lParam, lpString, nSize)`: US-layout scan-code names.
fn get_key_name_text_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let scan = ((arg(args, 0) >> 16) & 0xff) as u32;
    let extended = arg(args, 0) >> 24 & 1 != 0;
    let name = match scan {
        0x01 => "Escape",
        0x0E => "Backspace",
        0x0F => "Tab",
        0x1C => {
            if extended {
                "Num Enter"
            } else {
                "Enter"
            }
        }
        0x39 => "Space",
        0x3B => "F1",
        0x3C => "F2",
        0x3D => "F3",
        0x3E => "F4",
        0x3F => "F5",
        0x40 => "F6",
        0x41 => "F7",
        0x42 => "F8",
        0x43 => "F9",
        0x44 => "F10",
        0x57 => "F11",
        0x58 => "F12",
        0xC7 => "Home",
        0xC8 => "Up",
        0xC9 => "Page Up",
        0xD0 => "Down",
        0xD1 => "Page Down",
        0xCB => "Left",
        0xCD => "Right",
        0xD2 => "Insert",
        0xD3 => "Delete",
        0x02 => "1",
        0x03 => "2",
        0x04 => "3",
        0x05 => "4",
        0x06 => "5",
        0x07 => "6",
        0x08 => "7",
        0x09 => "8",
        0x0A => "9",
        0x0B => "0",
        0x10 => "Q",
        0x11 => "W",
        0x12 => "E",
        0x13 => "R",
        0x14 => "T",
        0x15 => "Y",
        0x16 => "U",
        0x17 => "I",
        0x18 => "O",
        0x19 => "P",
        0x1E => "A",
        0x1F => "S",
        0x20 => "D",
        0x21 => "F",
        0x22 => "G",
        0x23 => "H",
        0x24 => "J",
        0x25 => "K",
        0x26 => "L",
        0x2C => "Z",
        0x2D => "X",
        0x2E => "C",
        0x2F => "V",
        0x30 => "B",
        0x31 => "N",
        0x32 => "M",
        _ => return 0,
    };
    let buffer = arg(args, 1);
    let capacity = arg(args, 2) as usize;
    if buffer == 0 || capacity == 0 {
        return 0;
    }
    let copied = write_wide(win32, buffer, name, capacity);
    copied as u64
}

/// `GetKeyboardLayoutNameW(pwszKLID)`.
fn get_keyboard_layout_name_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 0);
    if buffer == 0 {
        win32.last_error = 87;
        return 0;
    }
    let layout = win32.user32.keyboard_layout;
    let text = format!("{:08X}", layout & 0xffff);
    let written = write_wide(win32, buffer, &text, 9);
    u64::from(written > 0)
}

/// `LoadKeyboardLayoutW(pwszKLID, Flags)`: returns the new HKL.
fn load_keyboard_layout_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let name = arg(args, 0);
    let langid = if name >> 16 == 0 {
        name & 0xffff
    } else {
        let mut hash = 0x811c_9dc5u32;
        let text = read_wide(win32, name);
        for byte in text.bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        u64::from(hash & 0xffff)
    };
    let hkl = langid | (langid << 16);
    win32.user32.keyboard_layout = hkl;
    hkl
}

/// `MapVirtualKeyExA(uCode, uMapType, dwhLib)`: layout is not modelled,
/// delegates to `MapVirtualKey`.
fn map_virtual_key_ex_a(win32: &mut Win32, args: &[u64]) -> u64 {
    map_virtual_key(win32, args)
}

/// `VkKeyScanW(ch)`: en-US single-byte mapping, shift state in bit 8.
fn vk_key_scan_w(_win32: &mut Win32, args: &[u64]) -> u64 {
    let ch = char::from_u32(arg(args, 0) as u32).unwrap_or('\0');
    let (vk, shift): (u32, u32) = match ch {
        'a'..='z' => (u32::from(ch.to_ascii_uppercase() as u8), 0),
        'A'..='Z' => (u32::from(ch as u8), 1),
        '0'..='9' => (u32::from(ch as u8), 0),
        ' ' => (0x20, 0),
        '\r' | '\n' => (0x0D, 0),
        '\t' => (0x09, 0),
        '\u{8}' => (0x08, 0),
        '!' => (0x31, 1),
        '@' => (0x32, 1),
        '#' => (0x33, 1),
        '$' => (0x34, 1),
        '%' => (0x35, 1),
        '^' => (0x36, 1),
        '&' => (0x37, 1),
        '*' => (0x38, 1),
        '(' => (0x39, 1),
        ')' => (0x30, 1),
        '-' => (0xBD, 0),
        '_' => (0xBD, 1),
        '=' => (0xBB, 0),
        '+' => (0xBB, 1),
        '[' => (0xDB, 0),
        '{' => (0xDB, 1),
        ']' => (0xDD, 0),
        '}' => (0xDD, 1),
        '\\' => (0xDC, 0),
        '|' => (0xDC, 1),
        ';' => (0xBA, 0),
        ':' => (0xBA, 1),
        '\'' => (0xDE, 0),
        '"' => (0xDE, 1),
        ',' => (0xBC, 0),
        '<' => (0xBC, 1),
        '.' => (0xBE, 0),
        '>' => (0xBE, 1),
        '/' => (0xBF, 0),
        '?' => (0xBF, 1),
        '`' => (0xC0, 0),
        '~' => (0xC0, 1),
        _ => return u64::MAX,
    };
    u64::from((shift << 8) | vk)
}

/// `GetMessagePos()`: cursor position packed as in `GetCursorPos` points.
fn get_message_pos(win32: &mut Win32, _args: &[u64]) -> u64 {
    let (x, y) = win32.user32.cursor_pos;
    u64::from(((y as u16 as u32) << 16) | (x as u16 as u32))
}

/// `GetMessageTime()`: message timestamps are not retained.
fn get_message_time(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `PostQuitMessage(nExitCode)`: queue `WM_QUIT` for this thread.
fn post_quit_message(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.user32.queue.push_back(Message {
        hwnd: 0,
        message: WM_QUIT,
        wparam: arg(args, 0),
        lparam: 0,
    });
    0
}

/// `GetSystemMenu(hWnd, bRevert)`: mint a system-menu handle (inert).
fn get_system_menu(win32: &mut Win32, args: &[u64]) -> u64 {
    if !win32.user32.windows.contains_key(&arg(args, 0)) {
        win32.last_error = 1400;
        return 0;
    }
    let handle = 0x0005_0000 | (win32.user32.next_object & 0xffff);
    win32.user32.next_object += 1;
    win32.user32.menus.insert(handle);
    handle
}

/// `GetMenuState(hMenu, uId, uFlags)`: no items are ever present.
fn get_menu_state(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::MAX // -1: item does not exist
}

/// `GetIconInfo(hIcon, lpIconInfo)`.
fn get_icon_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let icon = arg(args, 0);
    let out = arg(args, 1);
    if out == 0 || !win32.user32.icons.contains(&icon) {
        win32.last_error = 87;
        return 0;
    }
    let x64 = win32.arch() == GuestArch::X64;
    let size = if x64 { 32 } else { 20 };
    let _ = win32.memory.write(out, &vec![0u8; size]);
    let _ = win32.memory.write_u32(out, 1); // fIcon
    1
}

/// `LoadImageA/W(hInst, lpszName, uType, cxDesired, cyDesired, fuLoad)`.
fn load_image(win32: &mut Win32, args: &[u64]) -> u64 {
    match arg(args, 2) {
        1 => {
            // IMAGE_ICON
            let handle = 0x0003_0000 | (win32.user32.next_object & 0xffff);
            win32.user32.next_object += 1;
            win32.user32.icons.insert(handle);
            handle
        }
        2 => {
            // IMAGE_CURSOR
            let handle = 0x0002_0000 | (win32.user32.next_object & 0xffff);
            win32.user32.next_object += 1;
            win32.user32.cursors.insert(handle);
            handle
        }
        _ => 0, // IMAGE_BITMAP is a GDI object; not modelled here.
    }
}

/// `EnableMouseInPointer(fEnable)`: returns the previous state.
fn enable_mouse_in_pointer(win32: &mut Win32, args: &[u64]) -> u64 {
    let previous = win32.user32.mouse_in_pointer;
    win32.user32.mouse_in_pointer = arg(args, 0) != 0;
    u64::from(previous)
}

/// `IsMouseInPointerEnabled(pointerId)`.
fn is_mouse_in_pointer_enabled(win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(win32.user32.mouse_in_pointer)
}

/// `GetPointerInfo(pointerId, lpPointerInfo)`: zeroed record with the id.
fn get_pointer_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        win32.last_error = 87;
        return 0;
    }
    let _ = win32.memory.write(out, &vec![0u8; 104]);
    let _ = win32.memory.write_u32(out, 4); // PT_MOUSE
    let _ = win32
        .memory
        .write_u32(out + 4, arg(args, 0) as u32);
    1
}

/// `GetThreadDesktop(dwThreadId)`: a single desktop (handle 0x10001).
fn get_thread_desktop(win32: &mut Win32, args: &[u64]) -> u64 {
    let tid = arg(args, 0) as u32;
    if tid == 0 || win32.threads.get(tid).is_some() {
        0x0001_0001
    } else {
        0
    }
}

/// `AllowSetForegroundWindow(dwProcessId)`.
fn allow_set_foreground_window(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `AdjustWindowRectExForDpi(lprc, dwStyle, bMenu, dwExStyle, dpi)`:
/// DPI is fixed at 96 in the model, so this is `AdjustWindowRectEx`.
fn adjust_window_rect_ex_for_dpi(win32: &mut Win32, args: &[u64]) -> u64 {
    adjust_window_rect_ex(win32, args)
}

/// `WaitForInputIdle(hProcess, dwMilliseconds)`: input is always idle.
fn wait_for_input_idle(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `SetParent(hWnd, hWndParent)`: returns the previous parent.
fn set_parent(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let new_parent = arg(args, 1);
    if new_parent != 0 && !win32.user32.windows.contains_key(&new_parent) {
        win32.last_error = 1400;
        return 0;
    }
    match win32.user32.windows.get_mut(&hwnd) {
        Some(window) if !window.destroyed => {
            let previous = window.parent;
            window.parent = new_parent;
            previous
        }
        _ => 0,
    }
}

/// `SetDlgItemTextA/W(hDlg, nIDDlgItem, lpString)`.
fn set_dlg_item_text(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let child = win32.user32.child_by_id(arg(args, 0), arg(args, 1));
    if child == 0 {
        return 0;
    }
    let text = if wide {
        read_wide(win32, arg(args, 2))
    } else {
        read_cstring(win32, arg(args, 2))
    };
    if let Some(window) = win32.user32.windows.get_mut(&child) {
        window.title = text;
        1
    } else {
        0
    }
}

/// `SendMessageTimeoutA/W` fallback (the session intercept handles guest
/// window procedures): with no procedure to run, report timeout/failure.
fn send_message_timeout_fallback(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 6) != 0 {
        let _ = if win32.arch() == GuestArch::X64 {
            win32.memory.write_u64(arg(args, 6), 0)
        } else {
            win32.memory.write_u32(arg(args, 6), 0)
        };
    }
    0
}

/// `SendDlgItemMessageA/W` fallback (session intercept runs the proc).
fn send_dlg_item_message_fallback(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `UnhookWindowsHookEx(hhk)`: no hook chain is modelled.
fn unhook_windows_hook_ex(_win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(arg(args, 0) != 0)
}

/// `QueryDisplayConfig` / `GetDisplayConfigBufferSizes` /
/// `DisplayConfigGetDeviceInfo`: one emulated display; the config query
/// surface reports ERROR_INVALID_PARAMETER (no path/mode enumeration).
fn display_config_query(_win32: &mut Win32, _args: &[u64]) -> u64 {
    87 // ERROR_INVALID_PARAMETER
}

/// `wsprintfW(lpOutput, lpFmt, ...)`: wide formatting via the CRT engine.
fn wsprintf_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let dest = arg(args, 0);
    if dest == 0 {
        return 0;
    }
    let format = read_wide(win32, arg(args, 1));
    let mut cursor = crate::crtprintf::VaCursor::for_call(win32, args, 2);
    let bytes = crate::crtprintf::format(win32, format.as_bytes(), &mut cursor, true);
    let _ = win32.memory.write(dest, &bytes);
    let _ = win32.memory.write_u16(dest + bytes.len() as u64, 0);
    (bytes.len() / 2) as u64
}

fn load_cursor(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name = arg(args, 1);
    let id = if name >> 16 == 0 {
        name & 0xffff
    } else {
        let text = if wide {
            read_wide(win32, name)
        } else {
            read_cstring(win32, name)
        };
        let mut hash = 0x811c_9dc5u32;
        for byte in text.bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        u64::from(hash & 0xffff)
    };
    let handle = 0x0002_0000 | (id & 0xffff);
    win32.user32.cursors.insert(handle);
    handle
}

fn load_icon(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name = arg(args, 1);
    let id = if name >> 16 == 0 {
        name & 0xffff
    } else {
        let text = if wide {
            read_wide(win32, name)
        } else {
            read_cstring(win32, name)
        };
        let mut hash = 0x811c_9dc5u32;
        for byte in text.bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        u64::from(hash & 0xffff)
    };
    let handle = 0x0003_0000 | (id & 0xffff);
    win32.user32.icons.insert(handle);
    handle
}

fn create_icon_from_resource(win32: &mut Win32, args: &[u64]) -> u64 {
    let bits = arg(args, 0);
    let _ = bits;
    let handle = 0x0003_0000 | (win32.user32.next_object & 0xffff);
    win32.user32.next_object += 1;
    win32.user32.icons.insert(handle);
    handle
}

fn create_icon_indirect(win32: &mut Win32, args: &[u64]) -> u64 {
    let info = arg(args, 0);
    let _ = info;
    let handle = 0x0003_0000 | (win32.user32.next_object & 0xffff);
    win32.user32.next_object += 1;
    win32.user32.icons.insert(handle);
    handle
}

fn destroy_icon(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

fn mouse_key_down(win32: &Win32, vk: u8) -> Option<bool> {
    let bit = match vk {
        1 => 0x0001, // VK_LBUTTON
        2 => 0x0002, // VK_RBUTTON
        4 => 0x0010, // VK_MBUTTON
        _ => return None,
    };
    Some(win32.user32.mouse_buttons & bit != 0)
}

fn get_async_key_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let vk = (arg(args, 0) & 0xff) as usize;
    let down = mouse_key_down(win32, vk as u8)
        .unwrap_or_else(|| win32.input.is_key_down(vk as u8));
    let previous = win32.user32.async_state[vk];
    let mut now = if down { 0x8000u16 } else { 0 };
    if down && previous & 0x8000 == 0 {
        now |= 0x0001;
    }
    win32.user32.async_state[vk] = now;
    u64::from(now)
}

fn key_down(win32: &Win32, vk: u8) -> bool {
    win32.input.is_key_down(vk) || win32.user32.keyboard[usize::from(vk)] & 0x80 != 0
}

fn get_key_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let vk = (arg(args, 0) & 0xff) as u8;
    let mut state = 0u16;
    let down = mouse_key_down(win32, vk).unwrap_or_else(|| key_down(win32, vk));
    if down {
        state |= 0x8000;
    }
    if matches!(vk, 0x14 | 0x90 | 0x91) && win32.user32.keyboard[usize::from(vk)] & 0x01 != 0 {
        state |= 0x0001; // caps/num/scroll lock toggled
    }
    u64::from(state)
}

fn get_keyboard_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 0);
    for vk in 0..256usize {
        let mut byte = win32.user32.keyboard[vk] & 0x01;
        if key_down(win32, vk as u8) {
            byte |= 0x80;
        }
        let _ = win32.memory.write_u8(buffer + vk as u64, byte);
    }
    1
}

fn set_keyboard_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 0);
    for vk in 0..256u64 {
        if let Ok(byte) = win32.memory.read_u8(buffer + vk) {
            win32.user32.keyboard[vk as usize] = byte;
        }
    }
    1
}

fn get_keyboard_layout(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.keyboard_layout
}

fn get_keyboard_layout_list(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = arg(args, 0) as usize;
    let buffer = arg(args, 1);
    if buffer != 0 && count >= 1 {
        write_ptr(win32, buffer, win32.user32.keyboard_layout);
    }
    1
}

fn to_unicode(win32: &mut Win32, args: &[u64]) -> u64 {
    let vk = (arg(args, 0) & 0xff) as u8;
    let buffer = arg(args, 3);
    let capacity = arg(args, 4) as usize;
    if buffer == 0 || capacity == 0 {
        return 0;
    }
    let state_ptr = arg(args, 2);
    let (shift, caps) = if state_ptr != 0 {
        (
            win32.memory.read_u8(state_ptr + 0x10).unwrap_or(0) & 0x80 != 0,
            win32.memory.read_u8(state_ptr + 0x14).unwrap_or(0) & 0x01 != 0,
        )
    } else {
        (
            key_down(win32, 0x10),
            win32.user32.keyboard[0x14] & 0x01 != 0,
        )
    };
    let Some(unit) = vk_to_char(vk, shift, caps) else {
        return 0;
    };
    let _ = win32.memory.write_u16(buffer, unit);
    1
}

fn vk_to_char(vk: u8, shift: bool, caps: bool) -> Option<u16> {
    match vk {
        0x08 => Some(0x08),
        0x09 => Some(0x09),
        0x0D => Some(0x0D),
        0x1B => Some(0x1B),
        0x20 => Some(0x20),
        0x30..=0x39 => {
            let digit = u16::from(vk - 0x30);
            let shifted = [
                u16::from(b')'),
                u16::from(b'!'),
                u16::from(b'@'),
                u16::from(b'#'),
                u16::from(b'$'),
                u16::from(b'%'),
                u16::from(b'^'),
                u16::from(b'&'),
                u16::from(b'*'),
                u16::from(b'('),
            ];
            Some(if shift {
                shifted[usize::from(digit)]
            } else {
                u16::from(b'0') + digit
            })
        }
        0x41..=0x5A => {
            let base = u16::from(vk);
            Some(if shift ^ caps { base } else { base + 32 })
        }
        0x60..=0x69 => Some(u16::from(vk)),
        0x6A => Some(u16::from(b'*')),
        0x6B => Some(u16::from(b'+')),
        0x6D => Some(u16::from(b'-')),
        0x6E => Some(u16::from(b'.')),
        0x6F => Some(u16::from(b'/')),
        0xBA => Some(if shift { u16::from(b':') } else { u16::from(b';') }),
        0xBB => Some(if shift { u16::from(b'+') } else { u16::from(b'=') }),
        0xBC => Some(if shift { u16::from(b'<') } else { u16::from(b',') }),
        0xBD => Some(if shift { u16::from(b'_') } else { u16::from(b'-') }),
        0xBE => Some(if shift { u16::from(b'>') } else { u16::from(b'.') }),
        0xBF => Some(if shift { u16::from(b'?') } else { u16::from(b'/') }),
        0xC0 => Some(if shift { u16::from(b'~') } else { u16::from(b'`') }),
        0xDB => Some(if shift { u16::from(b'{') } else { u16::from(b'[') }),
        0xDC => Some(if shift { u16::from(b'|') } else { u16::from(b'\\') }),
        0xDD => Some(if shift { u16::from(b'}') } else { u16::from(b']') }),
        0xDE => Some(if shift { u16::from(b'"') } else { u16::from(b'\'') }),
        _ => None,
    }
}

/// US scan-code table `(virtual key, set-1 scan code)`.
const VK_SCAN: &[(u8, u8)] = &[
    (0x1B, 0x01), (0x31, 0x02), (0x32, 0x03), (0x33, 0x04), (0x34, 0x05),
    (0x35, 0x06), (0x36, 0x07), (0x37, 0x08), (0x38, 0x09), (0x39, 0x0A),
    (0x30, 0x0B), (0xBD, 0x0C), (0xBB, 0x0D), (0x08, 0x0E), (0x09, 0x0F),
    (0x51, 0x10), (0x57, 0x11), (0x45, 0x12), (0x52, 0x13), (0x54, 0x14),
    (0x59, 0x15), (0x55, 0x16), (0x49, 0x17), (0x4F, 0x18), (0x50, 0x19),
    (0xDB, 0x1A), (0xDD, 0x1B), (0x0D, 0x1C), (0x11, 0x1D),
    (0x41, 0x1E), (0x53, 0x1F), (0x44, 0x20), (0x46, 0x21), (0x47, 0x22),
    (0x48, 0x23), (0x4A, 0x24), (0x4B, 0x25), (0x4C, 0x26), (0xBA, 0x27),
    (0xDE, 0x28), (0xC0, 0x29), (0x10, 0x2A), (0xDC, 0x2B),
    (0x5A, 0x2C), (0x58, 0x2D), (0x43, 0x2E), (0x56, 0x2F), (0x42, 0x30),
    (0x4E, 0x31), (0x4D, 0x32), (0xBC, 0x33), (0xBE, 0x34), (0xBF, 0x35),
    (0x10, 0x36), (0x12, 0x38), (0x20, 0x39), (0x14, 0x3A),
    (0x70, 0x3B), (0x71, 0x3C), (0x72, 0x3D), (0x73, 0x3E), (0x74, 0x3F),
    (0x75, 0x40), (0x76, 0x41), (0x77, 0x42), (0x78, 0x43), (0x79, 0x44),
    (0x90, 0x45), (0x91, 0x46),
    (0x67, 0x47), (0x68, 0x48), (0x69, 0x49), (0x6D, 0x4A), (0x64, 0x4B),
    (0x65, 0x4C), (0x66, 0x4D), (0x6B, 0x4E), (0x61, 0x4F), (0x62, 0x50),
    (0x63, 0x51), (0x60, 0x52), (0x6E, 0x53),
    (0x7A, 0x57), (0x7B, 0x58),
];

fn map_virtual_key(_win32: &mut Win32, args: &[u64]) -> u64 {
    let code = (arg(args, 0) & 0xff) as u8;
    let map_type = arg(args, 1) as u32;
    match map_type {
        // MAPVK_VK_TO_VSC
        0 => VK_SCAN
            .iter()
            .find(|(vk, _)| *vk == code)
            .map_or(0, |(_, scan)| u64::from(*scan)),
        // MAPVK_VSC_TO_VK
        1 => VK_SCAN
            .iter()
            .find(|(_, scan)| *scan == code)
            .map_or(0, |(vk, _)| u64::from(*vk)),
        // MAPVK_VK_TO_CHAR
        2 => u64::from(vk_to_char(code, true, false).unwrap_or(0)),
        // MAPVK_VSC_TO_VK_EX: distinguish left/right modifiers.
        3 => match code {
            0x2A => 0xA0, // VK_LSHIFT
            0x36 => 0xA1, // VK_RSHIFT
            0x1D => 0xA2, // VK_LCONTROL
            0x38 => 0xA4, // VK_LMENU
            _ => VK_SCAN
                .iter()
                .find(|(_, scan)| *scan == code)
                .map_or(0, |(vk, _)| u64::from(*vk)),
        },
        _ => 0,
    }
}

fn translate_message(win32: &mut Win32, args: &[u64]) -> u64 {
    let msg = arg(args, 0);
    if msg == 0 {
        return 0;
    }
    let id = message_id(win32, msg);
    if id != WM_KEYDOWN && id != WM_SYSKEYDOWN {
        return 0;
    }
    let (wparam, lparam) = message_params(win32, msg);
    let vk = (wparam & 0xff) as u8;
    let shift = key_down(win32, 0x10);
    let caps = win32.user32.keyboard[0x14] & 0x01 != 0;
    let Some(unit) = vk_to_char(vk, shift, caps) else {
        return 0;
    };
    let message = if id == WM_KEYDOWN { WM_CHAR } else { WM_SYSCHAR };
    let hwnd = if arch(win32) == GuestArch::X64 {
        win32.memory.read_u64(msg).unwrap_or(0)
    } else {
        u64::from(win32.memory.read_u32(msg).unwrap_or(0))
    };
    post_msg(win32, hwnd, message, u64::from(unit), lparam);
    1
}

fn post_message(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let message = Message {
        hwnd,
        message: arg(args, 1) as u32,
        wparam: arg(args, 2),
        lparam: arg(args, 3),
    };
    if hwnd == 0xffff {
        let targets: Vec<u64> = win32.user32.handles();
        for target in targets {
            win32.user32.post(Message { hwnd: target, ..message });
        }
    } else {
        win32.user32.post(message);
    }
    // Wake threads parked in GetMessage.
    win32.notify_message_queued();
    1
}

fn post_thread_message(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.user32.post(Message {
        hwnd: 0,
        message: arg(args, 1) as u32,
        wparam: arg(args, 2),
        lparam: arg(args, 3),
    });
    win32.notify_message_queued();
    1
}

/// Shared `PeekMessage`/`GetMessage` body: `get` blocks (returns
/// `WM_QUIT` when idle), `peek` only removes when `remove` is set.
fn fetch_message(win32: &mut Win32, args: &[u64], peek: bool, remove: bool) -> u64 {
    let msg_ptr = arg(args, 0);
    // PeekMessage/GetMessage( lpMsg, hWnd, wMsgFilterMin, wMsgFilterMax, ...):
    // select the first queued message matching the window and id range.
    let hwnd = arg(args, 1);
    let filter_min = arg(args, 2) as u32;
    let filter_max = arg(args, 3) as u32;
    let found = if peek {
        win32
            .user32
            .peek_message(hwnd, filter_min, filter_max)
            .map(|message| (message, remove))
    } else {
        win32
            .user32
            .fetch_message(hwnd, filter_min, filter_max)
            .map(|message| (message, true))
    };
    if let Some((message, remove)) = found {
        if remove && peek {
            // The peek above did not remove; drop the matching entry now.
            let _ = win32
                .user32
                .fetch_message(hwnd, filter_min, filter_max);
        }
        write_message(win32, msg_ptr, &message);
        // GetMessage returns 0 when it retrieves WM_QUIT.
        return u64::from(peek || message.message == WM_QUIT);
    }
    if peek {
        0
    } else {
        // Idle direct dispatch: report WM_QUIT so a `while (GetMessage(...))`
        // loop exits. The session intercepts guest GetMessage calls and parks
        // scheduler-managed threads instead.
        write_message(
            win32,
            msg_ptr,
            &Message {
                hwnd: 0,
                message: WM_QUIT,
                wparam: 0,
                lparam: 0,
            },
        );
        0
    }
}

fn get_message(win32: &mut Win32, args: &[u64]) -> u64 {
    fetch_message(win32, args, false, true)
}

fn peek_message(win32: &mut Win32, args: &[u64]) -> u64 {
    let remove = arg(args, 4) & 1 != 0;
    fetch_message(win32, args, true, remove)
}

#[allow(clippy::match_same_arms)]
fn def_window_proc(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let msg = arg(args, 1) as u32;
    let wparam = arg(args, 2);
    let lparam = arg(args, 3);
    match msg {
        WM_CLOSE => destroy_window_inner(win32, hwnd),
        WM_DESTROY => {
            // Convenience for windows without a guest procedure: a real
            // app posts WM_QUIT from its WM_DESTROY handler.
            if win32.user32.wndproc(hwnd) == 0 {
                win32.user32.post(Message {
                    hwnd: 0,
                    message: WM_QUIT,
                    wparam,
                    lparam,
                });
                win32.notify_message_queued();
            }
            0
        }
        WM_PAINT => {
            if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
                window.dirty = false;
                window.update_rect = None;
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_SETCURSOR => {
            let hit = (lparam & 0xffff) as u32;
            if hit == 1 {
                // HTCLIENT: install the window's cursor.
                let cursor = win32
                    .user32
                    .windows
                    .get(&hwnd)
                    .map_or(0, |w| w.cursor);
                if cursor != 0 {
                    win32.user32.cursor = cursor;
                }
                return 1;
            }
            0
        }
        WM_NCHITTEST => 1,       // HTCLIENT
        WM_MOUSEACTIVATE => 1,   // MA_ACTIVATE
        WM_GETMINMAXINFO => 0,
        0x007F => {
            // WM_GETICON
            win32
                .user32
                .windows
                .get(&hwnd)
                .map_or(0, |w| w.icon)
        }
        WM_NCDESTROY => 0,
        _ => 0,
    }
}

fn call_window_proc(win32: &mut Win32, args: &[u64]) -> u64 {
    let previous = arg(args, 0);
    let hwnd = arg(args, 1);
    let current = win32.user32.wndproc(hwnd);
    if previous == 0 || previous == current {
        return def_window_proc(win32, &args[1..]);
    }
    0
}

fn dispatch_message(_win32: &mut Win32, _args: &[u64]) -> u64 {
    // In a real session the core re-enters the window procedure; a direct
    // dispatch simply consumes the message.
    0
}

fn send_message(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    if win32.user32.wndproc(hwnd) == 0 {
        return def_window_proc(win32, args);
    }
    // Guest code re-entry is session-owned.
    0
}

fn set_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let mut id = arg(args, 1);
    let elapse = arg(args, 2) as u32;
    let callback = arg(args, 3);
    if id == 0 {
        id = win32.user32.next_timer;
        win32.user32.next_timer += 1;
    }
    if elapse == 0 {
        win32.user32.timers.remove(&id);
        return 0;
    }
    win32.user32.timers.insert(
        id,
        Timer {
            hwnd,
            id,
            elapse,
            callback,
            next_due: Instant::now() + Duration::from_millis(u64::from(elapse)),
        },
    );
    id
}

fn kill_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let id = arg(args, 1);
    let matches = win32
        .user32
        .timers
        .get(&id)
        .is_some_and(|timer| timer.hwnd == hwnd);
    if matches {
        win32.user32.timers.remove(&id);
        1
    } else {
        0
    }
}

fn set_capture(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let previous = win32.user32.capture;
    win32.user32.capture = hwnd;
    if previous != 0 && previous != hwnd {
        post_msg(win32, previous, WM_CAPTURECHANGED, 0, hwnd);
    }
    previous
}

fn release_capture(win32: &mut Win32, _args: &[u64]) -> u64 {
    let previous = win32.user32.capture;
    win32.user32.capture = 0;
    if previous != 0 {
        post_msg(win32, previous, WM_CAPTURECHANGED, 0, 0);
    }
    1
}

fn msg_wait_for_multiple_objects(win32: &mut Win32, args: &[u64]) -> u64 {
    const WAIT_TIMEOUT: u64 = 0x102;
    let count = arg(args, 0) as usize;
    let handles = arg(args, 1);
    let timeout = arg(args, 2) as u32;
    let mask = arg(args, 3) as u32;
    if win32.user32.has_input_for_mask(mask) {
        return 0x100 + count as u64; // WAIT_OBJECT_0 + nCount
    }
    if timeout == 0 {
        return WAIT_TIMEOUT;
    }
    if count > 0 {
        return win32.user32_wait_objects(count, handles, false, timeout);
    }
    // No handles and no input: report a timeout instead of blocking the
    // host (the session scheduler owns real parking).
    WAIT_TIMEOUT
}

fn wait_message(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

fn get_queue_status(win32: &mut Win32, args: &[u64]) -> u64 {
    let mask = arg(args, 0) as u32;
    win32.user32.pump_timers();
    let current = win32.user32.queue_bits();
    let changed = current & !win32.user32.queue_status_seen & mask;
    win32.user32.queue_status_seen = current;
    u64::from((current & mask) << 16 | changed)
}

fn register_window_message(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name_ptr = arg(args, 0);
    let name = if wide {
        read_wide(win32, name_ptr)
    } else {
        read_cstring(win32, name_ptr)
    };
    if name.is_empty() {
        return 0;
    }
    if let Some(id) = win32.user32.window_messages.get(&name) {
        return u64::from(*id);
    }
    let id = win32.user32.next_window_message;
    win32.user32.next_window_message = win32.user32.next_window_message.wrapping_add(1);
    win32.user32.window_messages.insert(name, id);
    u64::from(id)
}

// ---------------------------------------------------------------------------
// Monitors and display
// ---------------------------------------------------------------------------

fn monitor_from_point(win32: &mut Win32, args: &[u64]) -> u64 {
    let (x, y) = read_point_arg(win32, args, 0);
    let flags = arg(args, if arch(win32) == GuestArch::X64 { 1 } else { 2 }) as u32;
    if (0..SCREEN_WIDTH).contains(&x) && (0..SCREEN_HEIGHT).contains(&y) {
        return PRIMARY_MONITOR;
    }
    match flags {
        0 => 0, // MONITOR_DEFAULTTONULL
        _ => PRIMARY_MONITOR,
    }
}

fn monitor_from_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let rect = read_rect(win32, arg(args, 0));
    let flags = arg(args, 1) as u32;
    if rect.0 < SCREEN_WIDTH && rect.2 > 0 && rect.1 < SCREEN_HEIGHT && rect.3 > 0 {
        return PRIMARY_MONITOR;
    }
    match flags {
        0 => 0,
        _ => PRIMARY_MONITOR,
    }
}

fn monitor_from_window(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let flags = arg(args, 1) as u32;
    if win32.user32.window_rect(hwnd).is_some() {
        return PRIMARY_MONITOR;
    }
    match flags {
        0 => 0,
        _ => PRIMARY_MONITOR,
    }
}

fn get_monitor_info(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let monitor = arg(args, 0);
    let info = arg(args, 1);
    if info == 0 {
        return 0;
    }
    let size = win32.memory.read_u32(info).unwrap_or(0);
    if !User32::is_primary_monitor(monitor) {
        return 0;
    }
    let (left, top, right, bottom) = User32::primary_monitor_rect();
    let _ = win32.memory.write_u32(info, size);
    write_rect(win32, info + 4, (left, top, right, bottom));
    write_rect(win32, info + 20, (left, top, right, bottom));
    let _ = win32.memory.write_u32(info + 36, 1); // MONITORINFOF_PRIMARY
    let device_size = if wide { 64 } else { 32 };
    if size >= 40 + device_size {
        let name = "\\\\.\\DISPLAY1";
        if wide {
            let _ = write_wide(win32, info + 40, name, 32);
        } else {
            let _ = write_cstring(win32, info + 40, name, 32);
        }
    }
    1
}

fn enum_display_monitors(_win32: &mut Win32, _args: &[u64]) -> u64 {
    // The session intercepts this call to run the MONITORENUMPROC callback;
    // without a callback the enumeration still succeeds.
    1
}

fn enum_display_devices(win32: &mut Win32, args: &[u64]) -> u64 {
    let index = arg(args, 1) as u32;
    let device = arg(args, 2);
    if index != 0 || device == 0 {
        return 0;
    }
    let cb = win32.memory.read_u32(device).unwrap_or(840);
    let _ = win32.memory.write_u32(device, cb);
    if cb >= 68 {
        let _ = write_wide(win32, device + 4, "\\\\.\\DISPLAY1", 32);
    }
    if cb >= 324 {
        let _ = write_wide(win32, device + 68, "NexArch Virtual Display", 128);
    }
    if cb >= 328 {
        // DISPLAY_DEVICE_ATTACHED_TO_DESKTOP | DISPLAY_DEVICE_PRIMARY_DEVICE
        let _ = win32.memory.write_u32(device + 324, 0x5);
    }
    if cb >= 584 {
        let _ = write_wide(win32, device + 328, "NexArch-Display-1", 128);
    }
    if cb >= 840 {
        let _ = write_wide(win32, device + 584, "\\Registry\\Machine\\System\\NexArch", 128);
    }
    1
}

fn enum_display_settings(win32: &mut Win32, args: &[u64]) -> u64 {
    let mode = arg(args, 1) as u32;
    let devmode = arg(args, 2);
    if devmode == 0 || (mode != 0 && mode != u32::MAX) {
        return 0;
    }
    // DEVMODEW: dmSize at +68, dmFields at +72, dmBitsPerPel +168,
    // dmPelsWidth +172, dmPelsHeight +176, dmDisplayFrequency +184.
    for offset in 0..220u64 {
        let _ = win32.memory.write_u8(devmode + offset, 0);
    }
    let _ = write_wide(win32, devmode, "NexArch Display", 32);
    let _ = win32.memory.write_u16(devmode + 64, 0x0401); // dmSpecVersion
    let _ = win32.memory.write_u16(devmode + 68, 220); // dmSize
    let _ = win32.memory.write_u32(
        devmode + 72,
        0x0004_0000 | 0x0008_0000 | 0x0010_0000 | 0x0040_0000, // BITSPERPEL|PELSWIDTH|PELSHEIGHT|DISPLAYFREQUENCY
    );
    let _ = win32.memory.write_u32(devmode + 168, 32);
    let _ = win32.memory.write_u32(devmode + 172, SCREEN_WIDTH as u32);
    let _ = win32.memory.write_u32(devmode + 176, SCREEN_HEIGHT as u32);
    let _ = win32.memory.write_u32(devmode + 184, 60);
    1
}

fn change_display_settings(win32: &mut Win32, _args: &[u64]) -> u64 {
    // DISP_CHANGE_SUCCESSFUL; tell the active window the mode is the
    // emulated 1280x720x32@60.
    let target = win32.user32.active;
    if target != 0 {
        post_msg(
            win32,
            target,
            WM_DISPLAYCHANGE,
            32,
            u64::from(SCREEN_WIDTH as u32) | (u64::from(SCREEN_HEIGHT as u32) << 16),
        );
    }
    0
}

// ---------------------------------------------------------------------------
// System parameters
// ---------------------------------------------------------------------------

fn write_bool(win32: &mut Win32, ptr: u64, value: bool) {
    if ptr != 0 {
        let _ = win32.memory.write_u32(ptr, u32::from(value));
    }
}

#[allow(clippy::match_same_arms)]
fn system_parameters_info(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let action = arg(args, 0) as u32;
    let ui_param = arg(args, 1);
    let param = arg(args, 2);
    match action {
        // SPI_GETMOUSE / SPI_SETMOUSE: int[3] = threshold1, threshold2, acceleration.
        0x0003 => {
            if param != 0 {
                let _ = win32.memory.write_u32(param, 6);
                let _ = win32.memory.write_u32(param + 4, 10);
                let _ = win32.memory.write_u32(param + 8, 1);
            }
            1
        }
        0x0004 => 1,
        // SPI_GETWORKAREA
        0x0030 => {
            write_rect(win32, param, User32::primary_monitor_rect());
            1
        }
        0x002F => 1, // SPI_SETWORKAREA
        0x0010 => {
            write_bool(win32, param, false); // SPI_GETSCREENSAVEACTIVE
            1
        }
        0x0011 => 1, // SPI_SETSCREENSAVEACTIVE
        0x0072 => {
            write_bool(win32, param, false); // SPI_GETSCREENSAVERRUNNING
            1
        }
        0x0068 => {
            if param != 0 {
                let _ = win32.memory.write_u32(param, 3); // SPI_GETWHEELSCROLLLINES
            }
            1
        }
        0x100A => {
            write_bool(win32, param, true); // SPI_GETKEYBOARDCUES
            1
        }
        0x1042 => {
            write_bool(win32, param, true); // SPI_GETCLIENTAREAANIMATION
            1
        }
        0x1044 => {
            if param != 0 {
                let _ = win32.memory.write_u32(param, 96); // SPI_GETDPISCALINGS
            }
            1
        }
        // SPI_GETSCREENREADER / SPI_GETAUDIODESCRIPTION / high-contrast flags.
        0x0046 | 0x0042 | 0x1040 => {
            write_bool(win32, param, false);
            1
        }
        // SPI_GETICONMETRICS: ICONMETRICS with the 32x32 icon grid.
        0x002D => {
            if param != 0 {
                let _ = win32.memory.write_u32(param, 20 + 13 * 4);
                for i in 0..13u32 {
                    let _ = win32.memory.write_u32(param + 4 + u64::from(i) * 4, 0);
                }
                let _ = win32.memory.write_u32(param + 4, 32); // iWidth
                let _ = win32.memory.write_u32(param + 8, 32); // iHeight
            }
            1
        }
        _ => {
            let _ = (ui_param, wide);
            0
        }
    }
}

// ---------------------------------------------------------------------------
// Keyboard / IME / clipboard helpers
// ---------------------------------------------------------------------------

fn get_prop(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let hwnd = arg(args, 0);
    let name_ptr = arg(args, 1);
    let name = if wide {
        read_wide(win32, name_ptr)
    } else {
        read_cstring(win32, name_ptr)
    };
    win32
        .user32
        .windows
        .get(&hwnd)
        .and_then(|w| w.props.get(&name).copied())
        .unwrap_or(0)
}

fn set_prop(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let hwnd = arg(args, 0);
    let name_ptr = arg(args, 1);
    let value = arg(args, 2);
    let name = if wide {
        read_wide(win32, name_ptr)
    } else {
        read_cstring(win32, name_ptr)
    };
    win32
        .user32
        .windows
        .get_mut(&hwnd)
        .and_then(|w| w.props.insert(name, value))
        .unwrap_or(0)
}

fn remove_prop(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let hwnd = arg(args, 0);
    let name_ptr = arg(args, 1);
    let name = if wide {
        read_wide(win32, name_ptr)
    } else {
        read_cstring(win32, name_ptr)
    };
    win32
        .user32
        .windows
        .get_mut(&hwnd)
        .and_then(|w| w.props.remove(&name))
        .unwrap_or(0)
}

fn open_clipboard(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.user32.clipboard_owner = arg(args, 0);
    1
}

fn close_clipboard(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.clipboard_owner = 0;
    1
}

fn empty_clipboard(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.user32.clipboard.clear();
    win32.user32.clipboard_seq = win32.user32.clipboard_seq.wrapping_add(1);
    1
}

fn set_clipboard_data(win32: &mut Win32, args: &[u64]) -> u64 {
    let format = arg(args, 0) as u32;
    let data = arg(args, 1);
    win32.user32.clipboard.retain(|(f, _)| *f != format);
    win32.user32.clipboard.push((format, data));
    win32.user32.clipboard_seq = win32.user32.clipboard_seq.wrapping_add(1);
    data
}

fn get_clipboard_data(win32: &mut Win32, args: &[u64]) -> u64 {
    let format = arg(args, 0) as u32;
    win32
        .user32
        .clipboard
        .iter()
        .find(|(f, _)| *f == format)
        .map_or(0, |(_, data)| *data)
}

fn is_clipboard_format_available(win32: &mut Win32, args: &[u64]) -> u64 {
    let format = arg(args, 0) as u32;
    u64::from(
        win32
            .user32
            .clipboard
            .iter()
            .any(|(f, _)| *f == format),
    )
}

fn get_clipboard_sequence_number(win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(win32.user32.clipboard_seq)
}

// ---------------------------------------------------------------------------
// Raw input
// ---------------------------------------------------------------------------

fn register_raw_input_devices(win32: &mut Win32, args: &[u64]) -> u64 {
    let devices = arg(args, 0);
    let count = arg(args, 1) as usize;
    if devices == 0 || count == 0 {
        return 0;
    }
    let x64 = arch(win32) == GuestArch::X64;
    let stride: u64 = if x64 { 16 } else { 12 };
    for index in 0..count {
        let entry = devices + index as u64 * stride;
        let usage_page = win32.memory.read_u16(entry).unwrap_or(0);
        let usage = win32.memory.read_u16(entry + 2).unwrap_or(0);
        let flags = win32.memory.read_u32(entry + 4).unwrap_or(0);
        let target = read_ptr(win32, entry + 8);
        if flags & 0x0000_0001 != 0 {
            // RIDEV_REMOVE
            win32
                .user32
                .raw_input
                .retain(|(page, use_id, _, _)| !(*page == usage_page && *use_id == usage));
        } else {
            win32
                .user32
                .raw_input
                .retain(|(page, use_id, _, _)| !(*page == usage_page && *use_id == usage));
            win32
                .user32
                .raw_input
                .push((usage_page, usage, flags, target));
        }
    }
    1
}

fn get_raw_input_data(win32: &mut Win32, args: &[u64]) -> u64 {
    let header = arg(args, 0);
    let data = arg(args, 1);
    let size_ptr = arg(args, 2);
    let command = arg(args, 3) as u32;
    let x64 = arch(win32) == GuestArch::X64;
    let header_size: u32 = if x64 { 24 } else { 16 };
    if data == 0 {
        if size_ptr != 0 {
            let _ = win32.memory.write_u32(size_ptr, header_size);
        }
        return 0;
    }
    if header == 0 {
        return u64::from(u32::MAX);
    }
    let capacity = if size_ptr != 0 {
        win32.memory.read_u32(size_ptr).unwrap_or(0)
    } else {
        0
    };
    if capacity < header_size {
        return u64::from(u32::MAX);
    }
    if command == 0x1000_0005 {
        // RID_HEADER
        write_raw_input_header(win32, data, 0, header_size);
        if size_ptr != 0 {
            let _ = win32.memory.write_u32(size_ptr, header_size);
        }
        return u64::from(header_size);
    }
    // No input device is attached to the emulated raw-input pipeline, so
    // there is never payload data behind a WM_INPUT lParam.
    u64::from(u32::MAX)
}

fn write_raw_input_header(win32: &mut Win32, at: u64, kind: u32, size: u32) {
    let _ = win32.memory.write_u32(at, kind);
    let _ = win32.memory.write_u32(at + 4, size);
    if arch(win32) == GuestArch::X64 {
        let _ = win32.memory.write_u64(at + 8, 0);
        let _ = win32.memory.write_u64(at + 16, 0);
    } else {
        let _ = win32.memory.write_u32(at + 8, 0);
        let _ = win32.memory.write_u32(at + 12, 0);
    }
}

fn get_raw_input_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = arg(args, 1);
    if count != 0 {
        let _ = win32.memory.write_u32(count, 0);
    }
    0
}

fn def_raw_input_proc(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

fn get_raw_input_device_list(win32: &mut Win32, args: &[u64]) -> u64 {
    let list = arg(args, 0);
    let count = arg(args, 1) as u32;
    let x64 = arch(win32) == GuestArch::X64;
    let stride: u64 = if x64 { 16 } else { 8 };
    if list != 0 {
        for index in 0..count.min(2) {
            let entry = list + u64::from(index) * stride;
            write_ptr(win32, entry, u64::from(index) + 1);
            let _ = win32.memory.write_u32(entry + if x64 { 8 } else { 4 }, index + 1);
        }
    }
    2
}

#[allow(clippy::match_same_arms)]
fn get_raw_input_device_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let device = arg(args, 0);
    let command = arg(args, 1) as u32;
    let data = arg(args, 2);
    let size_ptr = arg(args, 3);
    match command {
        // RIDI_DEVICENAME
        0x2000_0007 => {
            let name = if device == 2 {
                "\\\\?\\Root#RawMouse#0000"
            } else {
                "\\\\?\\Root#RawKeyboard#0000"
            };
            let needed = name.len() as u32 + 1;
            if data == 0 {
                if size_ptr != 0 {
                    let _ = win32.memory.write_u32(size_ptr, needed);
                }
                return 0;
            }
            let capacity = if size_ptr != 0 {
                win32.memory.read_u32(size_ptr).unwrap_or(0)
            } else {
                0
            };
            let written = write_cstring(win32, data, name, capacity as usize);
            if size_ptr != 0 {
                let _ = win32.memory.write_u32(size_ptr, written as u32 + 1);
            }
            written as u64 + 1
        }
        // RIDI_DEVICEINFO
        0x2000_000B => {
            const INFO_SIZE: u32 = 24;
            if size_ptr != 0 {
                let _ = win32.memory.write_u32(size_ptr, INFO_SIZE);
            }
            if data == 0 {
                return 0;
            }
            let capacity = if size_ptr != 0 {
                win32.memory.read_u32(size_ptr).unwrap_or(0)
            } else {
                0
            };
            if capacity < INFO_SIZE {
                return 0;
            }
            let _ = win32.memory.write_u32(data, INFO_SIZE);
            let kind = if device == 2 { 2 } else { 1 };
            let _ = win32.memory.write_u32(data + 4, kind);
            if kind == 1 {
                let _ = win32.memory.write_u32(data + 8, 1); // keyboard Mode
                let _ = win32.memory.write_u32(data + 12, 12); // NumberOfFunctionKeys
                let _ = win32.memory.write_u32(data + 16, 3); // NumberOfIndicators
                let _ = win32.memory.write_u32(data + 20, 101); // NumberOfKeysTotal
            } else {
                let _ = win32.memory.write_u32(data + 8, 0); // mouse Id
                let _ = win32.memory.write_u32(data + 12, 3); // NumberOfButtons
                let _ = win32.memory.write_u32(data + 16, 100); // SampleRate
                let _ = win32.memory.write_u32(data + 20, 1); // HasHorizontalWheel
            }
            u64::from(INFO_SIZE)
        }
        // RIDI_PREPARSEDDATA
        0x2000_0005 => 0,
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Process / window station
// ---------------------------------------------------------------------------

fn get_process_window_station(_win32: &mut Win32, _args: &[u64]) -> u64 {
    WINDOW_STATION
}

fn get_user_object_information(win32: &mut Win32, args: &[u64]) -> u64 {
    let object = arg(args, 0);
    let index = arg(args, 1) as u32;
    let info = arg(args, 2);
    let length = arg(args, 3) as usize;
    let needed = arg(args, 4);
    match index {
        // UOI_NAME
        2 => {
            let name = if object == DESKTOP_OBJECT {
                "Default"
            } else {
                "WinSta0"
            };
            let bytes = (name.encode_utf16().count() + 1) * 2;
            if needed != 0 {
                let _ = win32.memory.write_u32(needed, bytes as u32);
            }
            if info == 0 || length < bytes {
                return 0;
            }
            let _ = write_wide(win32, info, name, length / 2);
            1
        }
        // UOI_FLAGS
        5 => {
            if needed != 0 {
                let _ = win32.memory.write_u32(needed, 12);
            }
            if info == 0 || length < 12 {
                return 0;
            }
            let _ = win32.memory.write_u32(info, 0); // fInherit
            let _ = win32.memory.write_u32(info + 4, 0); // fReserved
            let _ = win32.memory.write_u32(info + 8, 1); // WSF_VISIBLE
            1
        }
        _ => 0,
    }
}

fn register_device_notification(win32: &mut Win32, args: &[u64]) -> u64 {
    let _ = win32.memory.read_u32(arg(args, 1));
    DEVICE_NOTIFICATION
}

fn unregister_device_notification(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

fn get_window_thread_process_id(win32: &mut Win32, args: &[u64]) -> u64 {
    let process_ptr = arg(args, 1);
    if process_ptr != 0 {
        let _ = win32.memory.write_u32(process_ptr, win32.process_id);
    }
    u64::from(win32.threads.current_id())
}

fn get_class_name(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let hwnd = arg(args, 0);
    let buffer = arg(args, 1);
    let capacity = arg(args, 2) as usize;
    let class = win32
        .user32
        .windows
        .get(&hwnd)
        .map_or_else(String::new, |w| w.class.clone());
    if wide {
        u64::from(write_wide(win32, buffer, &class, capacity) as u32)
    } else {
        u64::from(write_cstring(win32, buffer, &class, capacity) as u32)
    }
}

fn get_window_rgn(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let region = arg(args, 1);
    let Some(handle) = win32.user32.windows.get(&hwnd).map(|w| w.region) else {
        return 0;
    };
    let rect = match win32.gdi.get(handle) {
        Some(crate::gdi32::GdiObject::Region { rect }) => *rect,
        _ => None,
    };
    let _ = win32.gdi.set_region_rect(region, rect);
    match rect {
        None => 1,    // NULLREGION
        Some(_) => 2, // SIMPLEREGION
    }
}

fn get_layered_window_attributes(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let color = arg(args, 1);
    let alpha = arg(args, 2);
    let flags = arg(args, 3);
    let Some((key, value)) = win32.user32.windows.get(&hwnd).and_then(|w| w.layered) else {
        return 0;
    };
    if color != 0 {
        let _ = win32.memory.write_u32(color, key);
    }
    if alpha != 0 {
        let _ = win32.memory.write_u8(alpha, value as u8);
    }
    if flags != 0 {
        // LWA_ALPHA (2) when an alpha value is set, else LWA_COLORKEY (1).
        let _ = win32.memory.write_u32(flags, if value != 0 { 2 } else { 1 });
    }
    1
}

fn set_layered_window_attributes(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let key = arg(args, 1) as u32;
    let alpha = arg(args, 2) as u32;
    if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
        window.layered = Some((key, alpha));
    }
    1
}

fn set_window_rgn(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let region = arg(args, 1);
    if let Some(window) = win32.user32.windows.get_mut(&hwnd) {
        window.region = region;
    }
    1
}

fn get_double_click_time(_win32: &mut Win32, _args: &[u64]) -> u64 {
    500
}

fn get_message_extra_info(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

fn load_string(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

fn char_prev(win32: &mut Win32, args: &[u64]) -> u64 {
    let start = arg(args, 0);
    let current = arg(args, 1);
    if current <= start {
        start
    } else {
        let _ = win32.memory.read_u8(current - 1);
        current - 1
    }
}

fn track_mouse_event(win32: &mut Win32, args: &[u64]) -> u64 {
    let event = arg(args, 0);
    let _ = win32.memory.read_u32(event);
    1
}

#[allow(clippy::too_many_arguments)]
fn draw_text(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = arg(args, 0);
    let text = arg(args, 1);
    let count = low_i32(arg(args, 2));
    let rect_ptr = arg(args, 3);
    let format = arg(args, 4) as u32;
    let length = if count < 0 {
        let mut n = 0u32;
        while win32.memory.read_u16(text + u64::from(n) * 2).unwrap_or(0) != 0 {
            n += 1;
            if n > 4096 {
                break;
            }
        }
        n
    } else {
        count as u32
    };
    let rect = read_rect(win32, rect_ptr);
    if format & 0x0400 != 0 {
        // DT_CALCRECT
        let height = 8i32;
        let width = low_i32(u64::from(length)) * 8;
        write_rect(win32, rect_ptr, (rect.0, rect.1, rect.0 + width, rect.1 + height));
        return u64::from(height as u32);
    }
    let _ = win32.dispatch(
        crate::gdi32::GDI32_MODULE,
        "TextOutW",
        &[dc, rect.0 as u32 as u64, rect.1 as u32 as u64, text, u64::from(length)],
    );
    8
}

fn register_window_message_a(win32: &mut Win32, args: &[u64]) -> u64 {
    register_window_message(win32, args, false)
}

fn register_window_message_w(win32: &mut Win32, args: &[u64]) -> u64 {
    register_window_message(win32, args, true)
}

// ---------------------------------------------------------------------------
// Host input bridge
// ---------------------------------------------------------------------------

/// Origin of a window's client area in screen coordinates.
fn client_origin(win32: &Win32, hwnd: u64) -> (i32, i32) {
    let Some(window) = live_window(win32, hwnd) else {
        return (0, 0);
    };
    let (bx, by, caption) = User32::frame_metrics(window.style);
    (window.x + bx, window.y + caption + by)
}

fn input_target(win32: &Win32) -> u64 {
    if win32.user32.focus != 0 {
        return win32.user32.focus;
    }
    if win32.user32.active != 0 {
        return win32.user32.active;
    }
    win32
        .user32
        .windows
        .iter()
        .find(|(_, w)| !w.destroyed)
        .map_or(0, |(h, _)| *h)
}

fn modifier_state(win32: &Win32) -> u32 {
    let mut state = win32.user32.mouse_buttons;
    if key_down(win32, 0x10) {
        state |= 0x0004; // MK_SHIFT
    }
    if key_down(win32, 0x11) {
        state |= 0x0008; // MK_CONTROL
    }
    state
}

fn mouse_lparam(x: i32, y: i32) -> u64 {
    u64::from(x as u32 & 0xffff) | (u64::from(y as u32 & 0xffff) << 16)
}

/// `lParam` for a keyboard message: repeat count, scan code, extended and
/// alt-context bits, previous state and transition.
fn key_lparam(vk: u8, up: bool, alt: bool) -> u64 {
    let scan = u64::from(VK_SCAN.iter().find(|(k, _)| *k == vk).map_or(0, |(_, s)| *s));
    let extended = matches!(
        vk,
        0x21 | 0x22 | 0x23 | 0x24 | 0x25 | 0x26 | 0x27 | 0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D
            | 0x6F | 0xA3 | 0xA5
    );
    let mut lparam = 1 | (scan << 16);
    if extended {
        lparam |= 1 << 24;
    }
    if alt {
        lparam |= 1 << 29;
    }
    if up {
        lparam |= (1 << 30) | (1 << 31);
    }
    lparam
}

/// Apply a host input event to the guest-facing input state and synthesise
/// the Win32 keyboard/mouse messages SDL's Windows backend expects.
/// `WM_CHAR` is produced by the guest's own `TranslateMessage` call, as on
/// Windows.
#[allow(clippy::too_many_lines)]
pub fn route_input_event(win32: &mut Win32, event: gfx_core::InputEvent) {
    use gfx_core::InputEvent;
    win32.input.apply(event);
    match event {
        InputEvent::Key { code, pressed } => {
            let vk = (code & 0xff) as u8;
            if pressed {
                // Caps/Num/Scroll Lock toggle on each key-down.
                match vk {
                    0x14 | 0x90 | 0x91 => {
                        win32.user32.keyboard[usize::from(vk)] ^= 0x01;
                    }
                    _ => {}
                }
            }
            let target = input_target(win32);
            if target == 0 {
                return;
            }
            let alt = key_down(win32, 0x12);
            let sys = alt
                && matches!(
                    vk,
                    0x09 | 0x0D | 0x1B | 0x20 | 0x25..=0x28 | 0x70..=0x87
                );
            let up = !pressed;
            let message = match (up, sys) {
                (false, false) => WM_KEYDOWN,
                (false, true) => WM_SYSKEYDOWN,
                (true, false) => WM_KEYUP,
                (true, true) => WM_SYSKEYUP,
            };
            let lparam = key_lparam(vk, up, alt);
            post_msg(win32, target, message, u64::from(vk), lparam);
        }
        InputEvent::PointerMove { x, y, .. } => {
            let target = input_target(win32);
            let (ox, oy) = client_origin(win32, target);
            let (cx, cy) = (x as i32, y as i32);
            win32.user32.cursor_pos = (ox + cx, oy + cy);
            let state = modifier_state(win32);
            post_msg(
                win32,
                target,
                WM_MOUSEMOVE,
                u64::from(state),
                mouse_lparam(cx, cy),
            );
        }
        InputEvent::PointerDown { pointer, x, y } => {
            let target = input_target(win32);
            let (ox, oy) = client_origin(win32, target);
            let (cx, cy) = (x as i32, y as i32);
            win32.user32.cursor_pos = (ox + cx, oy + cy);
            let bit = if win32.user32.mouse_buttons & 0x0001 == 0 {
                0x0001
            } else if win32.user32.mouse_buttons & 0x0002 == 0 {
                0x0002
            } else {
                0x0010
            };
            win32.user32.pointer_buttons.insert(pointer, bit);
            win32.user32.mouse_buttons |= bit;
            win32.user32.capture = target;
            let message = match bit {
                0x0001 => WM_LBUTTONDOWN,
                0x0002 => WM_RBUTTONDOWN,
                _ => WM_MBUTTONDOWN,
            };
            let state = modifier_state(win32);
            post_msg(
                win32,
                target,
                message,
                u64::from(state),
                mouse_lparam(cx, cy),
            );
        }
        InputEvent::PointerUp { pointer } => {
            let target = input_target(win32);
            let bit = win32.user32.pointer_buttons.remove(&pointer).unwrap_or(0);
            win32.user32.mouse_buttons &= !bit;
            if win32.user32.capture == target {
                win32.user32.capture = 0;
            }
            let (ox, oy) = client_origin(win32, target);
            let (cx, cy) = (win32.user32.cursor_pos.0 - ox, win32.user32.cursor_pos.1 - oy);
            let message = match bit {
                0x0001 => WM_LBUTTONUP,
                0x0002 => WM_RBUTTONUP,
                _ => WM_MBUTTONUP,
            };
            let state = modifier_state(win32);
            post_msg(
                win32,
                target,
                message,
                u64::from(state),
                mouse_lparam(cx, cy),
            );
        }
        InputEvent::Scroll { dy } => {
            let target = input_target(win32);
            let delta = (dy * 120.0) as i32;
            let wparam =
                u64::from(modifier_state(win32)) | (u64::from(delta as u32 & 0xffff) << 16);
            let (sx, sy) = win32.user32.cursor_pos;
            post_msg(win32, target, WM_MOUSEWHEEL, wparam, mouse_lparam(sx, sy));
        }
        InputEvent::Resize { width, height } => {
            let target = input_target(win32);
            let (bx, by, caption) = frame_of(win32, target);
            if let Some(window) = win32.user32.windows.get_mut(&target) {
                window.width = low_i32(u64::from(width)) + 2 * bx;
                window.height = low_i32(u64::from(height)) + caption + 2 * by;
            }
            post_msg(
                win32,
                target,
                WM_SIZE,
                0,
                u64::from(width) | (u64::from(height) << 16),
            );
        }
        InputEvent::Pause => {
            let target = input_target(win32);
            deactivate_messages(win32, target);
        }
        InputEvent::Resume => {
            let target = input_target(win32);
            activate_messages(win32, target);
        }
    }
    win32.notify_message_queued();
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the USER32 exports on `win32` (idempotent).
#[allow(clippy::too_many_lines)]
pub fn register_user32_modules(win32: &mut Win32) {
    if win32.proc_address(USER32_MODULE, "RegisterClassA").is_some() {
        return;
    }
    let exports: &[(&str, crate::api::NativeThunk)] = &[
        // Classes
        ("RegisterClassA", register_class_a),
        ("RegisterClassW", register_class_w),
        ("RegisterClassExA", register_class_ex_a),
        ("RegisterClassExW", register_class_ex_w),
        ("UnregisterClassA", |w, a| unregister_class(w, a, false)),
        ("UnregisterClassW", |w, a| unregister_class(w, a, true)),
        ("GetClassInfoExA", |w, a| get_class_info_ex(w, a, false)),
        ("GetClassInfoExW", |w, a| get_class_info_ex(w, a, true)),
        // Windows
        ("CreateWindowExA", |w, a| create_window(w, a, false)),
        ("CreateWindowExW", |w, a| create_window(w, a, true)),
        ("DestroyWindow", destroy_window),
        ("DefWindowProcA", def_window_proc),
        ("DefWindowProcW", def_window_proc),
        ("CallWindowProcA", call_window_proc),
        ("CallWindowProcW", call_window_proc),
        ("ShowWindow", show_window),
        ("ShowWindowAsync", show_window),
        ("UpdateWindow", update_window),
        ("GetClientRect", get_client_rect),
        ("GetWindowRect", get_window_rect),
        ("AdjustWindowRect", adjust_window_rect_plain),
        ("AdjustWindowRectEx", adjust_window_rect_ex),
        ("ClientToScreen", client_to_screen),
        ("ScreenToClient", screen_to_client),
        ("SetWindowTextA", |w, a| set_window_text(w, a, false)),
        ("SetWindowTextW", |w, a| set_window_text(w, a, true)),
        ("GetWindowTextA", |w, a| get_window_text(w, a, false)),
        ("GetWindowTextW", |w, a| get_window_text(w, a, true)),
        ("GetWindowTextLengthA", |w, a| get_window_text_length(w, a, false)),
        ("GetWindowTextLengthW", |w, a| get_window_text_length(w, a, true)),
        ("SetWindowPos", set_window_pos),
        ("GetWindowLongA", get_window_long),
        ("GetWindowLongW", get_window_long),
        ("GetWindowLongPtrA", get_window_long),
        ("GetWindowLongPtrW", get_window_long),
        ("SetWindowLongA", set_window_long),
        ("SetWindowLongW", set_window_long),
        ("SetWindowLongPtrA", set_window_long),
        ("SetWindowLongPtrW", set_window_long),
        ("GetParent", get_parent),
        ("IsChild", is_child),
        ("GetDlgItem", get_dlg_item),
        ("GetMenu", get_menu),
        ("GetClassNameA", |w, a| get_class_name(w, a, false)),
        ("GetClassNameW", |w, a| get_class_name(w, a, true)),
        ("GetWindowRgn", get_window_rgn),
        ("SetWindowRgn", set_window_rgn),
        ("GetLayeredWindowAttributes", get_layered_window_attributes),
        ("SetLayeredWindowAttributes", set_layered_window_attributes),
        ("IsWindow", is_window),
        ("IsWindowVisible", is_window_visible),
        ("IsIconic", is_iconic),
        ("WindowFromPoint", window_from_point),
        ("WindowFromDC", window_from_dc),
        ("PtInRect", pt_in_rect),
        ("IsRectEmpty", is_rect_empty),
        ("OffsetRect", offset_rect),
        // Messages
        ("PostMessageA", post_message),
        ("PostMessageW", post_message),
        ("PostThreadMessageA", post_thread_message),
        ("PostThreadMessageW", post_thread_message),
        ("PeekMessageA", peek_message),
        ("PeekMessageW", peek_message),
        ("GetMessageA", get_message),
        ("GetMessageW", get_message),
        ("TranslateMessage", translate_message),
        ("DispatchMessageA", dispatch_message),
        ("DispatchMessageW", dispatch_message),
        ("SendMessageA", send_message),
        ("SendMessageW", send_message),
        ("WaitMessage", wait_message),
        ("GetQueueStatus", get_queue_status),
        ("MsgWaitForMultipleObjects", msg_wait_for_multiple_objects),
        ("MsgWaitForMultipleObjectsEx", msg_wait_for_multiple_objects),
        ("RegisterWindowMessageA", register_window_message_a),
        ("RegisterWindowMessageW", register_window_message_w),
        // Painting
        ("InvalidateRect", invalidate_rect),
        ("ValidateRect", validate_rect),
        ("GetUpdateRect", get_update_rect),
        // Timers and capture
        ("SetTimer", set_timer),
        ("KillTimer", kill_timer),
        ("SetCapture", set_capture),
        ("ReleaseCapture", release_capture),
        ("GetCapture", get_capture),
        // Input
        ("MapVirtualKeyA", map_virtual_key),
        ("MapVirtualKeyW", map_virtual_key),
        ("GetAsyncKeyState", get_async_key_state),
        ("GetKeyState", get_key_state),
        ("GetKeyboardState", get_keyboard_state),
        ("SetKeyboardState", set_keyboard_state),
        ("ToUnicode", to_unicode),
        ("ToUnicodeEx", to_unicode),
        ("GetKeyboardLayout", get_keyboard_layout),
        ("GetKeyboardLayoutList", get_keyboard_layout_list),
        // Cursor
        ("GetCursorPos", get_cursor_pos),
        ("SetCursorPos", set_cursor_pos),
        ("ClipCursor", clip_cursor),
        ("GetClipCursor", get_clip_cursor),
        ("SetCursor", set_cursor),
        ("GetCursor", get_cursor),
        ("ShowCursor", show_cursor),
        ("LoadCursorA", |w, a| load_cursor(w, a, false)),
        ("LoadCursorW", |w, a| load_cursor(w, a, true)),
        ("LoadIconA", |w, a| load_icon(w, a, false)),
        ("LoadIconW", |w, a| load_icon(w, a, true)),
        ("CreateIconFromResource", create_icon_from_resource),
        ("CreateIconFromResourceEx", create_icon_from_resource),
        ("CreateIconIndirect", create_icon_indirect),
        ("DestroyIcon", destroy_icon),
        ("CreateCursor", create_cursor),
        ("DestroyCursor", destroy_cursor),
        ("FindWindowA", |w, a| find_window(w, a, false)),
        ("FindWindowW", |w, a| find_window(w, a, true)),
        ("FindWindowExA", |w, a| find_window_ex(w, a, false)),
        ("FindWindowExW", |w, a| find_window_ex(w, a, true)),
        ("EnumDisplaySettingsExW", enum_display_settings_ex),
        ("EqualRect", equal_rect),
        ("AppendMenuW", append_menu),
        ("CheckMenuItem", check_menu_item),
        ("CallNextHookEx", call_next_hook_ex),
        ("CopyRect", copy_rect),
        ("InflateRect", inflate_rect),
        ("IntersectRect", intersect_rect),
        ("UnionRect", union_rect),
        ("SetRectEmpty", set_rect_empty),
        ("IsZoomed", is_zoomed),
        ("GetAncestor", get_ancestor),
        ("GetWindow", get_window),
        ("MoveWindow", move_window),
        ("GetWindowPlacement", get_window_placement),
        ("SetWindowPlacement", set_window_placement),
        ("GetCaretPos", get_caret_pos),
        ("GetCaretBlinkTime", get_caret_blink_time),
        ("GetClassLongW", get_class_long_w),
        ("SetClassLongW", set_class_long_w),
        ("GetClipboardOwner", get_clipboard_owner),
        ("GetClipboardViewer", get_clipboard_viewer),
        ("GetOpenClipboardWindow", get_open_clipboard_window),
        ("GetInputState", get_input_state),
        ("GetKeyNameTextW", get_key_name_text_w),
        ("GetKeyboardLayoutNameW", get_keyboard_layout_name_w),
        ("LoadKeyboardLayoutW", load_keyboard_layout_w),
        ("MapVirtualKeyExA", map_virtual_key_ex_a),
        ("VkKeyScanW", vk_key_scan_w),
        ("GetMessagePos", get_message_pos),
        ("GetMessageTime", get_message_time),
        ("PostQuitMessage", post_quit_message),
        ("GetSystemMenu", get_system_menu),
        ("GetMenuState", get_menu_state),
        ("GetIconInfo", get_icon_info),
        ("LoadImageA", load_image),
        ("LoadImageW", load_image),
        ("EnableMouseInPointer", enable_mouse_in_pointer),
        ("IsMouseInPointerEnabled", is_mouse_in_pointer_enabled),
        ("GetPointerInfo", get_pointer_info),
        ("GetThreadDesktop", get_thread_desktop),
        ("AllowSetForegroundWindow", allow_set_foreground_window),
        ("AdjustWindowRectExForDpi", adjust_window_rect_ex_for_dpi),
        ("WaitForInputIdle", wait_for_input_idle),
        ("SetParent", set_parent),
        ("SetDlgItemTextA", |w, a| set_dlg_item_text(w, a, false)),
        ("SetDlgItemTextW", |w, a| set_dlg_item_text(w, a, true)),
        ("SendMessageTimeoutA", send_message_timeout_fallback),
        ("SendMessageTimeoutW", send_message_timeout_fallback),
        ("SendDlgItemMessageA", send_dlg_item_message_fallback),
        ("SendDlgItemMessageW", send_dlg_item_message_fallback),
        ("UnhookWindowsHookEx", unhook_windows_hook_ex),
        ("QueryDisplayConfig", display_config_query),
        ("GetDisplayConfigBufferSizes", display_config_query),
        ("DisplayConfigGetDeviceInfo", display_config_query),
        ("wsprintfW", wsprintf_w),
        // Focus / activation
        ("SetForegroundWindow", set_foreground_window),
        ("GetForegroundWindow", get_foreground_window),
        ("GetActiveWindow", get_active_window),
        ("SetActiveWindow", set_active_window),
        ("BringWindowToTop", bring_window_to_top),
        ("SetFocus", set_focus),
        ("GetFocus", get_focus),
        // System metrics and display
        ("GetSystemMetrics", get_system_metrics),
        ("GetDesktopWindow", get_desktop_window),
        ("SystemParametersInfoA", |w, a| system_parameters_info(w, a, false)),
        ("SystemParametersInfoW", |w, a| system_parameters_info(w, a, true)),
        ("EnumDisplayMonitors", enum_display_monitors),
        ("EnumDisplayDevicesA", enum_display_devices),
        ("EnumDisplayDevicesW", enum_display_devices),
        ("EnumDisplaySettingsA", enum_display_settings),
        ("EnumDisplaySettingsW", enum_display_settings),
        ("ChangeDisplaySettingsA", change_display_settings),
        ("ChangeDisplaySettingsW", change_display_settings),
        ("ChangeDisplaySettingsExA", change_display_settings),
        ("ChangeDisplaySettingsExW", change_display_settings),
        ("MonitorFromWindow", monitor_from_window),
        ("MonitorFromPoint", monitor_from_point),
        ("MonitorFromRect", monitor_from_rect),
        ("GetMonitorInfoA", |w, a| get_monitor_info(w, a, false)),
        ("GetMonitorInfoW", |w, a| get_monitor_info(w, a, true)),
        // Raw input
        ("RegisterRawInputDevices", register_raw_input_devices),
        ("GetRawInputData", get_raw_input_data),
        ("GetRawInputBuffer", get_raw_input_buffer),
        ("DefRawInputProc", def_raw_input_proc),
        ("GetRawInputDeviceList", get_raw_input_device_list),
        ("GetRawInputDeviceInfoA", get_raw_input_device_info),
        ("GetRawInputDeviceInfoW", get_raw_input_device_info),
        // Clipboard and properties
        ("OpenClipboard", open_clipboard),
        ("CloseClipboard", close_clipboard),
        ("EmptyClipboard", empty_clipboard),
        ("SetClipboardData", set_clipboard_data),
        ("GetClipboardData", get_clipboard_data),
        ("IsClipboardFormatAvailable", is_clipboard_format_available),
        ("GetClipboardSequenceNumber", get_clipboard_sequence_number),
        ("GetPropA", |w, a| get_prop(w, a, false)),
        ("GetPropW", |w, a| get_prop(w, a, true)),
        ("SetPropA", |w, a| set_prop(w, a, false)),
        ("SetPropW", |w, a| set_prop(w, a, true)),
        ("RemovePropA", |w, a| remove_prop(w, a, false)),
        ("RemovePropW", |w, a| remove_prop(w, a, true)),
        // Device notifications and window station
        ("RegisterDeviceNotificationA", register_device_notification),
        ("RegisterDeviceNotificationW", register_device_notification),
        ("UnregisterDeviceNotification", unregister_device_notification),
        ("GetProcessWindowStation", get_process_window_station),
        ("GetUserObjectInformationA", get_user_object_information),
        ("GetUserObjectInformationW", get_user_object_information),
        // Misc
        ("GetWindowThreadProcessId", get_window_thread_process_id),
        ("GetDoubleClickTime", get_double_click_time),
        ("GetMessageExtraInfo", get_message_extra_info),
        ("LoadStringA", load_string),
        ("LoadStringW", load_string),
        ("CharPrevA", char_prev),
        ("TrackMouseEvent", track_mouse_event),
        ("DrawTextA", draw_text),
        ("DrawTextW", draw_text),
        ("MessageBoxA", |w, a| message_box(w, a, false)),
        ("MessageBoxW", |w, a| message_box(w, a, true)),
        ("EndDialog", end_dialog),
        ("DialogBoxIndirectParamA", dialog_box_indirect),
        ("DialogBoxIndirectParamW", dialog_box_indirect),
        ("LookupIconIdFromDirectory", lookup_icon_id),
        ("LookupIconIdFromDirectoryEx", lookup_icon_id),
        ("GetDCEx", get_dc_ex),
    ];
    // The USER32 base already exists among the built-in modules; append the
    // exports to it instead of registering a second module.
    for &(name, thunk) in exports {
        let _ = win32.register_native_export(USER32_MODULE, name, thunk);
    }
}

fn get_dc_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.opengl.get_dc(arg(args, 0))
}

fn dialog_box_indirect(win32: &mut Win32, args: &[u64]) -> u64 {
    let parent = arg(args, 2);
    let hwnd = win32.user32.create_dialog(parent);
    // The dialog procedure cannot be re-entered from a thunk; the dialog
    // is created and immediately reports failure (0) instead.
    let _ = hwnd;
    0
}

fn message_box(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    // The text is read so the guest string stays valid and visible to a
    // debugger; there is no interactive dialog to show it in.
    let _text = if wide {
        read_wide(win32, arg(args, 1))
    } else {
        read_cstring(win32, arg(args, 1))
    };
    1 // IDOK
}

/// `LookupIconIdFromDirectory(Ex)`: pick the icon id whose size best
/// matches the requested dimensions from a `GRPICONDIR` block.
fn lookup_icon_id(win32: &mut Win32, args: &[u64]) -> u64 {
    let directory = arg(args, 0);
    let cx = arg(args, 2);
    let cy = arg(args, 3);
    if directory == 0 {
        return 0;
    }
    let count = win32.memory.read_u16(directory + 4).unwrap_or(0);
    let mut best_id = 0u64;
    let mut best_score = u64::MAX;
    for i in 0..u64::from(count).min(64) {
        // GRPICONDIRENTRY (14 bytes): bWidth, bHeight, ..., nID at +12.
        let entry = directory + 6 + i * 14;
        let width = u64::from(win32.memory.read_u8(entry).unwrap_or(0));
        let height = u64::from(win32.memory.read_u8(entry + 1).unwrap_or(0));
        let width = if width == 0 { 256 } else { width };
        let height = if height == 0 { 256 } else { height };
        let id = u64::from(win32.memory.read_u16(entry + 12).unwrap_or(0));
        let score = width.abs_diff(cx) + height.abs_diff(cy);
        if score < best_score {
            best_score = score;
            best_id = id;
        }
    }
    best_id
}

fn end_dialog(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    let result = arg(args, 1);
    win32.user32.set_dialog_result(hwnd, result);
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::InputEvent;

    fn alloc(w: &mut Win32, size: u64) -> u64 {
        w.memory.allocate(size, Protect::ReadWrite).unwrap()
    }

    fn write_ascii(w: &mut Win32, at: u64, text: &str) {
        w.memory.write(at, text.as_bytes()).unwrap();
        w.memory.write_u8(at + text.len() as u64, 0).unwrap();
    }

    fn write_utf16(w: &mut Win32, at: u64, text: &str) {
        for (i, unit) in text.encode_utf16().enumerate() {
            w.memory.write_u16(at + i as u64 * 2, unit).unwrap();
        }
        w.memory
            .write_u16(at + text.encode_utf16().count() as u64 * 2, 0)
            .unwrap();
    }

    fn register_test_class(w: &mut Win32, name: &str) -> u64 {
        let cls = alloc(w, 0x100);
        let class_name = alloc(w, 0x40);
        write_ascii(w, class_name, name);
        // x64 WNDCLASSA: lpfnWndProc at +8, lpszClassName at +64.
        w.memory.write_u64(cls + 8, 0x0040_1000).unwrap();
        w.memory.write_u64(cls + 64, class_name).unwrap();
        w.dispatch(USER32_MODULE, "RegisterClassA", &[cls])
            .unwrap()
    }

    #[test]
    fn user32_batch_d_rect_window_class_and_misc() {
        let mut w = Win32::new();
        assert_eq!(register_test_class(&mut w, "MyClass"), 1);
        let class_name = alloc(&mut w, 0x40);
        write_ascii(&mut w, class_name, "MyClass");
        let hwnd = create_test_window(&mut w, class_name, 0);
        assert_ne!(hwnd, 0);
        // Rect algebra.
        let rect = alloc(&mut w, 0x20);
        for (i, v) in [0i32, 0, 10, 10].iter().enumerate() {
            w.memory.write_u32(rect + i as u64 * 4, *v as u32).unwrap();
        }
        assert_eq!(
            w.dispatch(USER32_MODULE, "InflateRect", &[rect, 2, 3]).unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(rect).unwrap() as i32, -2);
        assert_eq!(w.memory.read_u32(rect + 4).unwrap() as i32, -3);
        assert_eq!(w.memory.read_u32(rect + 8).unwrap() as i32, 12);
        assert_eq!(w.memory.read_u32(rect + 12).unwrap() as i32, 13);
        let rect2 = alloc(&mut w, 0x20);
        for (i, v) in [5i32, 5, 20, 20].iter().enumerate() {
            w.memory.write_u32(rect2 + i as u64 * 4, *v as u32).unwrap();
        }
        let dst = alloc(&mut w, 0x20);
        assert_eq!(
            w.dispatch(USER32_MODULE, "IntersectRect", &[dst, rect, rect2])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(dst).unwrap() as i32, 5);
        assert_eq!(w.memory.read_u32(dst + 8).unwrap() as i32, 12);
        assert_eq!(
            w.dispatch(USER32_MODULE, "UnionRect", &[dst, rect, rect2])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(dst).unwrap() as i32, -2);
        assert_eq!(w.memory.read_u32(dst + 8).unwrap() as i32, 20);
        assert_eq!(
            w.dispatch(USER32_MODULE, "CopyRect", &[dst, rect]).unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(dst + 8).unwrap() as i32, 12);
        assert_eq!(
            w.dispatch(USER32_MODULE, "SetRectEmpty", &[dst]).unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(dst).unwrap(), 0);
        // Ancestor / GetWindow / placement / move / parent.
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetAncestor", &[hwnd, 2]).unwrap(),
            hwnd
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetWindow", &[hwnd, 4]).unwrap(),
            0
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "MoveWindow", &[hwnd, 7, 9, 111, 222, 1])
                .unwrap(),
            1
        );
        let placement = alloc(&mut w, 0x40);
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetWindowPlacement", &[hwnd, placement])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(placement).unwrap(), 52);
        assert_eq!(w.memory.read_u32(placement + 28).unwrap() as i32, 7);
        assert_eq!(w.memory.read_u32(placement + 36).unwrap() as i32, 118);
        // Class long: style (-26) roundtrip.
        let style_before = w
            .dispatch(USER32_MODULE, "GetClassLongW", &[hwnd, 0xFFFF_FFE6u64])
            .unwrap();
        assert_eq!(
            w.dispatch(
                USER32_MODULE,
                "SetClassLongW",
                &[hwnd, 0xFFFF_FFE6u64, 0x1234]
            )
            .unwrap(),
            style_before
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetClassLongW", &[hwnd, 0xFFFF_FFE6u64])
                .unwrap(),
            0x1234
        );
        // Key name + VkKeyScan + message pos.
        let kbuf = alloc(&mut w, 0x40);
        let lparam = (0x1E_u64) << 16; // scan code for 'A'
        let copied = w
            .dispatch(USER32_MODULE, "GetKeyNameTextW", &[lparam, kbuf, 16])
            .unwrap();
        assert_eq!(copied, 1);
        assert_eq!(w.memory.read_u16(kbuf).unwrap(), u32::from('A') as u16);
        assert_eq!(
            w.dispatch(USER32_MODULE, "VkKeyScanW", &[u64::from('a')]).unwrap(),
            0x41
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "VkKeyScanW", &[u64::from('A')]).unwrap(),
            0x141
        );
        // PostQuitMessage queues WM_QUIT (0x12) at the thread queue tail.
        w.dispatch(USER32_MODULE, "PostQuitMessage", &[7]).unwrap();
        let msg = alloc(&mut w, 0x20);
        // Drain to the quit message via PeekMessage remove-all loop bound.
        let mut saw_quit = false;
        for _ in 0..64 {
            if w.dispatch(USER32_MODULE, "PeekMessageA", &[msg, 0, 0, 0, 1])
                .unwrap()
                == 0
            {
                break;
            }
            if w.memory.read_u32(msg + 8).unwrap() == WM_QUIT {
                saw_quit = true;
                break;
            }
        }
        assert!(saw_quit);
        // System menu minting + dlg item text.
        assert_ne!(
            w.dispatch(USER32_MODULE, "GetSystemMenu", &[hwnd, 0])
                .unwrap(),
            0
        );
        let child = create_test_window(&mut w, class_name, 0);
        assert_eq!(
            w.dispatch(USER32_MODULE, "SetParent", &[child, hwnd])
                .unwrap(),
            0
        );
        let text = alloc(&mut w, 0x40);
        write_ascii(&mut w, text, "ChildText");
        let child_id = w.user32.windows.get(&child).map(|win| win.id).unwrap_or(0);
        // create_test_window uses id 0; SetDlgItemText by id 0 of child.
        assert_eq!(
            w.dispatch(
                USER32_MODULE,
                "SetDlgItemTextA",
                &[hwnd, child_id, text]
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn find_window_equal_rect_cursor_and_display_ex() {
        let mut w = Win32::new();
        assert_eq!(register_test_class(&mut w, "MyClass"), 1);
        let class_name = alloc(&mut w, 0x40);
        write_ascii(&mut w, class_name, "MyClass");
        let hwnd = create_test_window(&mut w, class_name, 0);
        assert_ne!(hwnd, 0);
        // FindWindowA by class and by title (title is "Title").
        assert_eq!(
            w.dispatch(USER32_MODULE, "FindWindowA", &[class_name, 0])
                .unwrap(),
            hwnd
        );
        let title = alloc(&mut w, 0x40);
        write_ascii(&mut w, title, "Title");
        assert_eq!(
            w.dispatch(USER32_MODULE, "FindWindowA", &[0, title])
                .unwrap(),
            hwnd
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "FindWindowExA", &[0, 0, class_name, 0])
                .unwrap(),
            hwnd
        );
        let missing = alloc(&mut w, 0x40);
        write_ascii(&mut w, missing, "Nope");
        assert_eq!(
            w.dispatch(USER32_MODULE, "FindWindowA", &[missing, 0])
                .unwrap(),
            0
        );
        // EqualRect.
        let r1 = alloc(&mut w, 0x20);
        let r2 = alloc(&mut w, 0x20);
        for (i, value) in [1i32, 2, 3, 4].iter().enumerate() {
            w.memory
                .write_u32(r1 + i as u64 * 4, *value as u32)
                .unwrap();
            w.memory
                .write_u32(r2 + i as u64 * 4, *value as u32)
                .unwrap();
        }
        assert_eq!(w.dispatch(USER32_MODULE, "EqualRect", &[r1, r2]).unwrap(), 1);
        w.memory.write_u32(r2 + 4, 9).unwrap();
        assert_eq!(w.dispatch(USER32_MODULE, "EqualRect", &[r1, r2]).unwrap(), 0);
        // CreateCursor / DestroyCursor roundtrip.
        let cursor = w.dispatch(USER32_MODULE, "CreateCursor", &[0, 0, 0, 1, 1, 0, 0, 0, 0]).unwrap();
        assert_ne!(cursor, 0);
        assert_eq!(
            w.dispatch(USER32_MODULE, "DestroyCursor", &[cursor]).unwrap(),
            1
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "DestroyCursor", &[cursor]).unwrap(),
            0
        );
        // EnumDisplaySettingsExW delegates to the single emulated mode.
        let devmode = alloc(&mut w, 0x100);
        assert_eq!(
            w.dispatch(
                USER32_MODULE,
                "EnumDisplaySettingsExW",
                &[0, u64::from(u32::MAX), devmode, 0]
            )
            .unwrap(),
            1
        );
        assert_eq!(w.dispatch(USER32_MODULE, "AppendMenuW", &[0, 0, 1, 0]).unwrap(), 1);
        assert_eq!(w.dispatch(USER32_MODULE, "CheckMenuItem", &[0, 1, 0]).unwrap(), 0);
    }

    fn create_test_window(w: &mut Win32, class: u64, style: u64) -> u64 {
        let title = alloc(w, 0x40);
        write_ascii(w, title, "Title");
        w.dispatch(
            USER32_MODULE,
            "CreateWindowExA",
            &[0, class, title, style, 100, 50, 320, 240, 0, 0, 0, 0],
        )
        .unwrap()
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn window_class_window_and_messages() {
        let mut w = Win32::new();
        assert_eq!(register_test_class(&mut w, "MyClass"), 1);
        let class_name = {
            let cls = alloc(&mut w, 0x40);
            write_ascii(&mut w, cls, "MyClass");
            cls
        };
        let hwnd = create_test_window(&mut w, class_name, 0);
        assert_ne!(hwnd, 0);
        assert_eq!(w.user32.wndproc(hwnd), 0x0040_1000);
        assert_eq!(w.user32.window_count(), 1);

        // CreateWindowEx queues WM_CREATE first (guest re-entry is session
        // owned, so it cannot be delivered synchronously from the thunk).
        let msg = alloc(&mut w, 0x40);
        assert_eq!(
            w.dispatch(USER32_MODULE, "PeekMessageA", &[msg, 0, 0, 0, 1])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(msg + 8).unwrap(), WM_CREATE);

        let rect = alloc(&mut w, 0x20);
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetClientRect", &[hwnd, rect])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(rect + 8).unwrap(), 320);
        assert_eq!(w.memory.read_u32(rect + 12).unwrap(), 240);

        assert_eq!(
            w.dispatch(USER32_MODULE, "PostMessageA", &[hwnd, 0x100, 1, 2])
                .unwrap(),
            1
        );
        assert_eq!(w.user32.queued(), 1);
        assert_eq!(
            w.dispatch(USER32_MODULE, "PeekMessageA", &[msg, 0, 0, 0, 0])
                .unwrap(),
            1
        );
        assert_eq!(w.user32.queued(), 1, "PM_NOREMOVE keeps the message");
        assert_eq!(w.memory.read_u32(msg + 8).unwrap(), 0x100);
        assert_eq!(
            w.dispatch(USER32_MODULE, "PeekMessageA", &[msg, 0, 0, 0, 1])
                .unwrap(),
            1
        );
        assert_eq!(w.user32.queued(), 0);
        // An idle GetMessage reports WM_QUIT.
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetMessageA", &[msg, 0, 0, 0])
                .unwrap(),
            0
        );
        assert_eq!(w.memory.read_u32(msg + 8).unwrap(), WM_QUIT);

        // Filtered peek: only the message for the requested window and range.
        w.dispatch(USER32_MODULE, "PostMessageA", &[hwnd, 0x111, 0, 0])
            .unwrap();
        w.dispatch(USER32_MODULE, "PostMessageA", &[hwnd + 4, 0x222, 0, 0])
            .unwrap();
        assert_eq!(
            w.dispatch(USER32_MODULE, "PeekMessageA", &[msg, hwnd + 4, 0, 0, 0])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(msg + 8).unwrap(), 0x222);
        assert_eq!(w.user32.queued(), 2, "PM_NOREMOVE keeps both");
        assert_eq!(
            w.dispatch(USER32_MODULE, "PeekMessageA", &[msg, 0, 0x111, 0x111, 1])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(msg + 8).unwrap(), 0x111);
        assert_eq!(w.user32.queued(), 1);

        // Window longs round-trip (GWL_USERDATA = -21).
        assert_eq!(
            w.dispatch(
                USER32_MODULE,
                "SetWindowLongPtrW",
                &[hwnd, (-21i64) as u64, 0x1234]
            )
            .unwrap(),
            0
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetWindowLongPtrW", &[hwnd, (-21i64) as u64])
                .unwrap(),
            0x1234
        );
        // Timers, capture and rectangle offsetting.
        let timer = w
            .dispatch(USER32_MODULE, "SetTimer", &[hwnd, 0, 100, 0])
            .unwrap();
        assert_ne!(timer, 0);
        assert_eq!(
            w.dispatch(USER32_MODULE, "KillTimer", &[hwnd, timer])
                .unwrap(),
            1
        );
        assert_eq!(w.dispatch(USER32_MODULE, "SetCapture", &[hwnd]).unwrap(), 0);
        assert_eq!(w.dispatch(USER32_MODULE, "ReleaseCapture", &[]).unwrap(), 1);
        let r = alloc(&mut w, 0x10);
        for (i, value) in [10u32, 20, 30, 40].iter().enumerate() {
            w.memory.write_u32(r + i as u64 * 4, *value).unwrap();
        }
        assert_eq!(
            w.dispatch(USER32_MODULE, "OffsetRect", &[r, 5, 6]).unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(r).unwrap(), 15);
        assert_eq!(w.memory.read_u32(r + 4).unwrap(), 26);
        assert_eq!(w.memory.read_u32(r + 12).unwrap(), 46);
        assert_eq!(
            w.dispatch(USER32_MODULE, "MapVirtualKeyW", &[65, 0]).unwrap(),
            0x1E
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "MapVirtualKeyW", &[0x1E, 1]).unwrap(),
            65
        );
        // GRPICONDIR: 32x32 (id 1) and 16x16 (id 2).
        let dir = alloc(&mut w, 0x40);
        w.memory.write_u16(dir + 4, 2).unwrap();
        for (index, (size, id)) in [(32u8, 1u16), (16, 2)].iter().enumerate() {
            let entry = dir + 6 + index as u64 * 14;
            w.memory.write_u8(entry, *size).unwrap();
            w.memory.write_u8(entry + 1, *size).unwrap();
            w.memory.write_u16(entry + 12, *id).unwrap();
        }
        assert_eq!(
            w.dispatch(
                USER32_MODULE,
                "LookupIconIdFromDirectoryEx",
                &[dir, 1, 16, 16, 0]
            )
            .unwrap(),
            2
        );
        assert_eq!(
            w.dispatch(
                USER32_MODULE,
                "LookupIconIdFromDirectoryEx",
                &[dir, 1, 32, 32, 0]
            )
            .unwrap(),
            1
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "DestroyWindow", &[hwnd]).unwrap(),
            1
        );
        assert_eq!(w.user32.window_count(), 0);
        assert_eq!(w.dispatch(USER32_MODULE, "IsWindow", &[hwnd]).unwrap(), 0);
    }

    #[test]
    fn posted_messages_wake_get_message_waiters() {
        use crate::scheduling::SchedulingRequest;

        let mut w = Win32::new();
        assert_eq!(
            w.dispatch(USER32_MODULE, "PostMessageA", &[0x1234, 0x200, 7, 9])
                .unwrap(),
            1
        );
        assert!(matches!(
            w.take_scheduling_requests().as_slice(),
            [SchedulingRequest::MessageQueued]
        ));
        let message = w.user32.fetch_message(0x1234, 0, 0).unwrap();
        assert_eq!(
            (
                message.hwnd,
                message.message,
                message.wparam,
                message.lparam
            ),
            (0x1234, 0x200, 7, 9)
        );
        assert!(w.user32.fetch_message(0x1234, 0, 0).is_none());
        // Filtering: a message for another window is not fetched.
        assert_eq!(
            w.dispatch(USER32_MODULE, "PostMessageA", &[0x10, 0x111, 0, 0])
                .unwrap(),
            1
        );
        assert!(w.user32.fetch_message(0x20, 0, 0).is_none());
        assert!(w.user32.fetch_message(0x10, 0x111, 0x111).is_some());
    }

    #[test]
    fn window_rects_and_coordinates() {
        let mut w = Win32::new();
        let class = {
            let cls = alloc(&mut w, 0x40);
            write_ascii(&mut w, cls, "RectClass");
            cls
        };
        register_test_class(&mut w, "RectClass");
        // WS_OVERLAPPEDWINDOW = caption + thick frame, no menu.
        let hwnd = create_test_window(&mut w, class, 0x00CF_0000);
        let rect = alloc(&mut w, 0x20);
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetWindowRect", &[hwnd, rect])
                .unwrap(),
            1
        );
        assert_eq!(read_rect(&w, rect), (100, 50, 420, 290));
        // 8px thick border each side, 23px caption.
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetClientRect", &[hwnd, rect])
                .unwrap(),
            1
        );
        assert_eq!(read_rect(&w, rect), (0, 0, 304, 201));

        // AdjustWindowRect grows a client rect into a window rect.
        write_rect(&mut w, rect, (0, 0, 320, 240));
        assert_eq!(
            w.dispatch(USER32_MODULE, "AdjustWindowRectEx", &[rect, 0x00CF_0000, 0, 0])
                .unwrap(),
            1
        );
        assert_eq!(read_rect(&w, rect), (-8, -31, 328, 271));
        // A menu adds its height.
        write_rect(&mut w, rect, (0, 0, 320, 240));
        w.dispatch(USER32_MODULE, "AdjustWindowRect", &[rect, 0x00CF_0000, 1])
            .unwrap();
        assert_eq!(read_rect(&w, rect), (-8, -31, 328, 290));

        // Client (0,0) is the window origin plus frame.
        let point = alloc(&mut w, 8);
        w.memory.write_u32(point, 10).unwrap();
        w.memory.write_u32(point + 4, 20).unwrap();
        assert_eq!(
            w.dispatch(USER32_MODULE, "ClientToScreen", &[hwnd, point])
                .unwrap(),
            1
        );
        assert_eq!(
            (w.memory.read_u32(point).unwrap(), w.memory.read_u32(point + 4).unwrap()),
            (118, 101)
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "ScreenToClient", &[hwnd, point])
                .unwrap(),
            1
        );
        assert_eq!(
            (w.memory.read_u32(point).unwrap(), w.memory.read_u32(point + 4).unwrap()),
            (10, 20)
        );
    }

    #[test]
    fn show_destroy_and_activation_messages() {
        let mut w = Win32::new();
        let class = {
            let cls = alloc(&mut w, 0x40);
            write_ascii(&mut w, cls, "ShowClass");
            cls
        };
        register_test_class(&mut w, "ShowClass");
        let hwnd = create_test_window(&mut w, class, 0);
        assert_eq!(
            w.dispatch(USER32_MODULE, "ShowWindow", &[hwnd, 5]).unwrap(),
            0,
            "was hidden"
        );
        let mut seen = Vec::new();
        while let Some(message) = w.user32.fetch_message(0, 0, 0) {
            seen.push(message.message);
            if seen.len() > 16 {
                break;
            }
        }
        assert_eq!(seen[0], WM_CREATE);
        assert_eq!(seen[1], WM_SHOWWINDOW);
        assert_eq!(seen[2], WM_ACTIVATEAPP);
        assert_eq!(seen[3], WM_ACTIVATE);
        assert_eq!(seen[4], WM_SETFOCUS);
        assert_eq!(seen[5], WM_SETCURSOR);
        assert_eq!(seen[6], WM_SIZE);
        assert!(seen.contains(&WM_DPICHANGED));
        assert!(seen.contains(&WM_WINDOWPOSCHANGED));
        assert_eq!(w.user32.focus, hwnd);
        assert_eq!(
            w.dispatch(USER32_MODULE, "ShowWindow", &[hwnd, 5]).unwrap(),
            1,
            "already visible"
        );
        // Hiding posts the deactivation messages.
        assert_eq!(
            w.dispatch(USER32_MODULE, "ShowWindow", &[hwnd, 0]).unwrap(),
            1
        );
        let mut hidden = Vec::new();
        while let Some(message) = w.user32.fetch_message(0, 0, 0) {
            hidden.push(message.message);
        }
        assert_eq!(hidden[0], WM_SHOWWINDOW);
        assert_eq!(hidden[1], WM_KILLFOCUS);
        assert_eq!(hidden[2], WM_ACTIVATE);
        assert_eq!(hidden[3], WM_ACTIVATEAPP);

        assert_eq!(
            w.dispatch(USER32_MODULE, "DestroyWindow", &[hwnd]).unwrap(),
            1
        );
        let mut destroyed = Vec::new();
        while let Some(message) = w.user32.fetch_message(0, 0, 0) {
            destroyed.push(message.message);
        }
        assert_eq!(destroyed, vec![WM_DESTROY, WM_NCDESTROY]);
        // A window with no guest procedure gets a WM_QUIT so plain
        // `while (GetMessage(...))` loops terminate.
        let plain = w
            .user32
            .create_window("NoProc".to_owned(), String::new(), 10, 10, 0);
        assert_eq!(
            w.dispatch(USER32_MODULE, "DestroyWindow", &[plain]).unwrap(),
            1
        );
        let mut plain_messages = Vec::new();
        while let Some(message) = w.user32.fetch_message(0, 0, 0) {
            plain_messages.push(message.message);
        }
        assert_eq!(plain_messages, vec![WM_DESTROY, WM_NCDESTROY, WM_QUIT]);
    }

    #[test]
    fn windowpos_struct_layout_both_widths() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut w = Win32::new();
            w.set_arch(arch);
            let hwnd = w.user32.create_window_at(
                "Cls".to_owned(),
                String::new(),
                100,
                50,
                320,
                240,
                0,
                0,
                0,
                0,
            );
            let scratch = alloc(&mut w, 0x80);
            if let Some(window) = w.user32.windows.get_mut(&hwnd) {
                window.windowpos_scratch = scratch;
                window.dpi_rect_scratch = scratch + 0x40;
            }
            w.dispatch(USER32_MODULE, "ShowWindow", &[hwnd, 5])
                .unwrap();
            let mut windowpos = None;
            let mut dpi = None;
            while let Some(message) = w.user32.fetch_message(0, 0, 0) {
                if message.message == WM_WINDOWPOSCHANGED {
                    windowpos = Some(message.lparam);
                }
                if message.message == WM_DPICHANGED {
                    dpi = Some(message.lparam);
                }
            }
            let ptr = windowpos.expect("WM_WINDOWPOSCHANGED posted");
            assert_eq!(ptr, scratch);
            if arch == GuestArch::X64 {
                assert_eq!(w.memory.read_u64(ptr).unwrap(), hwnd);
                assert_eq!(low_i32(u64::from(w.memory.read_u32(ptr + 16).unwrap())), 100);
                assert_eq!(low_i32(u64::from(w.memory.read_u32(ptr + 20).unwrap())), 50);
                assert_eq!(w.memory.read_u32(ptr + 24).unwrap(), 320);
                assert_eq!(w.memory.read_u32(ptr + 28).unwrap(), 240);
            } else {
                assert_eq!(u64::from(w.memory.read_u32(ptr).unwrap()), hwnd);
                assert_eq!(low_i32(u64::from(w.memory.read_u32(ptr + 8).unwrap())), 100);
                assert_eq!(low_i32(u64::from(w.memory.read_u32(ptr + 12).unwrap())), 50);
                assert_eq!(w.memory.read_u32(ptr + 16).unwrap(), 320);
                assert_eq!(w.memory.read_u32(ptr + 20).unwrap(), 240);
            }
            let dpi_ptr = dpi.expect("WM_DPICHANGED posted");
            assert_eq!(read_rect(&w, dpi_ptr), (100, 50, 420, 290));
        }
    }

    #[test]
    fn msg_struct_layout_both_widths() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut w = Win32::new();
            w.set_arch(arch);
            w.dispatch(USER32_MODULE, "PostMessageA", &[0x1234, 0x200, 7, 9])
                .unwrap();
            let msg = alloc(&mut w, 0x40);
            assert_eq!(
                w.dispatch(USER32_MODULE, "PeekMessageA", &[msg, 0, 0, 0, 1])
                    .unwrap(),
                1
            );
            if arch == GuestArch::X64 {
                assert_eq!(w.memory.read_u64(msg).unwrap(), 0x1234);
                assert_eq!(w.memory.read_u32(msg + 8).unwrap(), 0x200);
                assert_eq!(w.memory.read_u64(msg + 16).unwrap(), 7);
                assert_eq!(w.memory.read_u64(msg + 24).unwrap(), 9);
            } else {
                assert_eq!(w.memory.read_u32(msg).unwrap(), 0x1234);
                assert_eq!(w.memory.read_u32(msg + 4).unwrap(), 0x200);
                assert_eq!(w.memory.read_u32(msg + 8).unwrap(), 7);
                assert_eq!(w.memory.read_u32(msg + 12).unwrap(), 9);
            }
        }
    }

    #[test]
    fn key_state_and_to_unicode() {
        let mut w = Win32::new();
        w.input.apply(InputEvent::Key {
            code: 0x41,
            pressed: true,
        });
        // First call reports the newly pressed bit, later calls only the
        // high "currently down" bit.
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetAsyncKeyState", &[0x41]).unwrap(),
            0x8001
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetAsyncKeyState", &[0x41]).unwrap(),
            0x8000
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetKeyState", &[0x41]).unwrap() & 0x8000,
            0x8000
        );
        let buffer = alloc(&mut w, 256);
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetKeyboardState", &[buffer]).unwrap(),
            1
        );
        assert_eq!(w.memory.read_u8(buffer + 0x41).unwrap() & 0x80, 0x80);

        // Shift down: 'A'; shift up: 'a'.
        let shift_state = alloc(&mut w, 256);
        w.memory.write_u8(shift_state + 0x10, 0x80).unwrap();
        let out = alloc(&mut w, 8);
        assert_eq!(
            w.dispatch(USER32_MODULE, "ToUnicode", &[0x41, 0x1E, shift_state, out, 4])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u16(out).unwrap(), u16::from(b'A'));
        w.memory.write_u8(shift_state + 0x10, 0).unwrap();
        assert_eq!(
            w.dispatch(USER32_MODULE, "ToUnicode", &[0x41, 0x1E, shift_state, out, 4])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u16(out).unwrap(), u16::from(b'a'));
        // Caps lock flips the case with shift off.
        w.memory.write_u8(shift_state + 0x14, 0x01).unwrap();
        w.dispatch(USER32_MODULE, "ToUnicode", &[0x41, 0x1E, shift_state, out, 4])
            .unwrap();
        assert_eq!(w.memory.read_u16(out).unwrap(), u16::from(b'A'));
        // The shift state array round-trips through SetKeyboardState.
        assert_eq!(
            w.dispatch(USER32_MODULE, "SetKeyboardState", &[shift_state])
                .unwrap(),
            1
        );
        assert_eq!(w.user32.keyboard[0x14] & 1, 1);
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetKeyboardLayout", &[0]).unwrap(),
            0x0409_0409
        );
    }

    #[test]
    fn translate_message_posts_char() {
        let mut w = Win32::new();
        let msg = alloc(&mut w, 0x40);
        // WM_KEYDOWN 'A' (scan code 0x1E in the high word of lParam).
        if let Some(hwnd) = None::<u64> {
            let _ = hwnd;
        }
        w.user32.post(Message {
            hwnd: 0,
            message: WM_KEYDOWN,
            wparam: 0x41,
            lparam: 0x001E_0001,
        });
        assert_eq!(
            w.dispatch(USER32_MODULE, "PeekMessageA", &[msg, 0, 0, 0, 1])
                .unwrap(),
            1
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "TranslateMessage", &[msg])
                .unwrap(),
            1
        );
        let message = w.user32.fetch_message(0, 0, 0).unwrap();
        assert_eq!(message.message, WM_CHAR);
        assert_eq!(message.wparam, u64::from(b'a'));
    }

    #[test]
    fn raw_input_registration_and_devices() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut w = Win32::new();
            w.set_arch(arch);
            let device = alloc(&mut w, 16);
            w.memory.write_u16(device, 1).unwrap(); // HID_USAGE_PAGE_GENERIC
            w.memory.write_u16(device + 2, 6).unwrap(); // HID_USAGE_GENERIC_KEYBOARD
            w.memory.write_u32(device + 4, 0).unwrap();
            if arch == GuestArch::X64 {
                w.memory.write_u64(device + 8, 0x10001).unwrap();
            } else {
                w.memory.write_u32(device + 8, 0x10001).unwrap();
            }
            assert_eq!(
                w.dispatch(USER32_MODULE, "RegisterRawInputDevices", &[device, 1, 16])
                    .unwrap(),
                1
            );
            assert_eq!(w.user32.raw_input.len(), 1);

            let list = alloc(&mut w, 0x40);
            assert_eq!(
                w.dispatch(USER32_MODULE, "GetRawInputDeviceList", &[list, 2, 16])
                    .unwrap(),
                2
            );
            if arch == GuestArch::X64 {
                assert_eq!(w.memory.read_u64(list).unwrap(), 1);
                assert_eq!(w.memory.read_u32(list + 8).unwrap(), 1);
                assert_eq!(w.memory.read_u64(list + 16).unwrap(), 2);
                assert_eq!(w.memory.read_u32(list + 24).unwrap(), 2);
            } else {
                assert_eq!(w.memory.read_u32(list).unwrap(), 1);
                assert_eq!(w.memory.read_u32(list + 4).unwrap(), 1);
                assert_eq!(w.memory.read_u32(list + 8).unwrap(), 2);
                assert_eq!(w.memory.read_u32(list + 12).unwrap(), 2);
            }

            // Device names and info structures.
            let size = alloc(&mut w, 4);
            let buffer = alloc(&mut w, 0x80);
            w.memory.write_u32(size, 0x80).unwrap();
            assert!(
                w.dispatch(
                    USER32_MODULE,
                    "GetRawInputDeviceInfoA",
                    &[1, 0x2000_0007, buffer, size]
                )
                .unwrap()
                    > 0
            );
            assert!(read_cstring(&w, buffer).contains("RawKeyboard"));
            let info = alloc(&mut w, 0x20);
            w.memory.write_u32(size, 0x20).unwrap();
            assert_eq!(
                w.dispatch(
                    USER32_MODULE,
                    "GetRawInputDeviceInfoA",
                    &[2, 0x2000_000B, info, size]
                )
                .unwrap(),
                24
            );
            assert_eq!(w.memory.read_u32(info).unwrap(), 24);
            assert_eq!(w.memory.read_u32(info + 4).unwrap(), 2); // mouse
            // No WM_INPUT payload exists: GetRawInputData reports failure
            // for a real lParam, and a size query succeeds with the header.
            assert_eq!(
                w.dispatch(USER32_MODULE, "GetRawInputData", &[0, buffer, size, 0x1000_0003, 0])
                    .unwrap(),
                u64::from(u32::MAX)
            );
        }
    }

    #[test]
    fn monitor_info_and_display_settings() {
        let mut w = Win32::new();
        let info = alloc(&mut w, 128);
        w.memory.write_u32(info, 104).unwrap();
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetMonitorInfoW", &[PRIMARY_MONITOR, info])
                .unwrap(),
            1
        );
        assert_eq!(read_rect(&w, info + 4), (0, 0, 1280, 720));
        assert_eq!(read_rect(&w, info + 20), (0, 0, 1280, 720));
        assert_eq!(w.memory.read_u32(info + 36).unwrap(), 1);
        assert_eq!(read_wide(&w, info + 40), "\\\\.\\DISPLAY1");

        let point = alloc(&mut w, 8);
        w.memory.write_u32(point, 100).unwrap();
        w.memory.write_u32(point + 4, 100).unwrap();
        assert_eq!(
            w.dispatch(USER32_MODULE, "MonitorFromPoint", &[point, 2])
                .unwrap(),
            PRIMARY_MONITOR
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetSystemMetrics", &[0]).unwrap(),
            1280
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetSystemMetrics", &[1]).unwrap(),
            720
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetSystemMetrics", &[80]).unwrap(),
            1
        );

        let devmode = alloc(&mut w, 0x100);
        assert_eq!(
            w.dispatch(USER32_MODULE, "EnumDisplaySettingsW", &[0, u64::MAX, devmode])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(devmode + 168).unwrap(), 32);
        assert_eq!(w.memory.read_u32(devmode + 172).unwrap(), 1280);
        assert_eq!(w.memory.read_u32(devmode + 176).unwrap(), 720);
        assert_eq!(w.memory.read_u32(devmode + 184).unwrap(), 60);
        assert_eq!(
            w.dispatch(USER32_MODULE, "EnumDisplaySettingsW", &[0, 5, devmode])
                .unwrap(),
            0
        );

        let device = alloc(&mut w, 0x400);
        w.memory.write_u32(device, 0x400).unwrap();
        assert_eq!(
            w.dispatch(USER32_MODULE, "EnumDisplayDevicesW", &[0, 0, device, 0])
                .unwrap(),
            1
        );
        assert_eq!(read_wide(&w, device + 4), "\\\\.\\DISPLAY1");
        assert_eq!(
            w.dispatch(USER32_MODULE, "EnumDisplayDevicesW", &[0, 1, device, 0])
                .unwrap(),
            0
        );
    }

    #[test]
    fn timer_delivery() {
        let mut w = Win32::new();
        let hwnd = w
            .user32
            .create_window("T".to_owned(), String::new(), 10, 10, 0);
        let id = w
            .dispatch(USER32_MODULE, "SetTimer", &[hwnd, 0, 1, 0])
            .unwrap();
        assert_ne!(id, 0);
        std::thread::sleep(Duration::from_millis(5));
        w.user32.pump_timers();
        assert_eq!(w.user32.queued(), 1, "one WM_TIMER");
        // Duplicate timers coalesce while the message is still queued.
        w.user32.pump_timers();
        assert_eq!(w.user32.queued(), 1);
        let message = w.user32.fetch_message(0, WM_TIMER, WM_TIMER).unwrap();
        assert_eq!(message.hwnd, hwnd);
        assert_eq!(message.wparam, id);
        assert_eq!(
            w.dispatch(USER32_MODULE, "KillTimer", &[hwnd, id]).unwrap(),
            1
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "KillTimer", &[hwnd, id]).unwrap(),
            0
        );
    }

    #[test]
    fn cursor_functions() {
        let mut w = Win32::new();
        let arrow = w
            .dispatch(USER32_MODULE, "LoadCursorW", &[0, 32512])
            .unwrap();
        assert_ne!(arrow, 0);
        assert_eq!(w.dispatch(USER32_MODULE, "SetCursor", &[arrow]).unwrap(), 0);
        assert_eq!(w.dispatch(USER32_MODULE, "GetCursor", &[]).unwrap(), arrow);
        assert_eq!(w.dispatch(USER32_MODULE, "ShowCursor", &[1]).unwrap(), 1);
        assert_eq!(w.dispatch(USER32_MODULE, "ShowCursor", &[0]).unwrap(), 0);

        let clip = alloc(&mut w, 16);
        write_rect(&mut w, clip, (10, 20, 30, 40));
        assert_eq!(w.dispatch(USER32_MODULE, "ClipCursor", &[clip]).unwrap(), 1);
        let out = alloc(&mut w, 16);
        assert_eq!(w.dispatch(USER32_MODULE, "GetClipCursor", &[out]).unwrap(), 1);
        assert_eq!(read_rect(&w, out), (10, 20, 30, 40));
        assert_eq!(w.dispatch(USER32_MODULE, "ClipCursor", &[0]).unwrap(), 1);
        w.dispatch(USER32_MODULE, "GetClipCursor", &[out]).unwrap();
        assert_eq!(read_rect(&w, out), (0, 0, 1280, 720));

        assert_eq!(
            w.dispatch(USER32_MODULE, "SetCursorPos", &[300, 200]).unwrap(),
            1
        );
        let point = alloc(&mut w, 8);
        w.dispatch(USER32_MODULE, "GetCursorPos", &[point]).unwrap();
        assert_eq!(w.memory.read_u32(point).unwrap(), 300);
        assert_eq!(w.memory.read_u32(point + 4).unwrap(), 200);
    }

    #[test]
    fn window_text_props_and_clipboard() {
        let mut w = Win32::new();
        let hwnd = w
            .user32
            .create_window("PropClass".to_owned(), String::new(), 100, 100, 0);
        let text = alloc(&mut w, 0x40);
        write_utf16(&mut w, text, "Hello");
        assert_eq!(
            w.dispatch(USER32_MODULE, "SetWindowTextW", &[hwnd, text])
                .unwrap(),
            1
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetWindowTextLengthW", &[hwnd])
                .unwrap(),
            5
        );
        let out = alloc(&mut w, 0x40);
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetWindowTextW", &[hwnd, out, 0x20])
                .unwrap(),
            5
        );
        assert_eq!(read_wide(&w, out), "Hello");

        let name = alloc(&mut w, 0x20);
        write_utf16(&mut w, name, "prop");
        assert_eq!(
            w.dispatch(USER32_MODULE, "SetPropW", &[hwnd, name, 42])
                .unwrap(),
            0
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetPropW", &[hwnd, name]).unwrap(),
            42
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "RemovePropW", &[hwnd, name]).unwrap(),
            42
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetPropW", &[hwnd, name]).unwrap(),
            0
        );

        assert_eq!(w.dispatch(USER32_MODULE, "OpenClipboard", &[hwnd]).unwrap(), 1);
        assert_eq!(w.dispatch(USER32_MODULE, "EmptyClipboard", &[]).unwrap(), 1);
        assert_eq!(
            w.dispatch(USER32_MODULE, "SetClipboardData", &[13, 0x5000])
                .unwrap(),
            0x5000
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "IsClipboardFormatAvailable", &[13])
                .unwrap(),
            1
        );
        assert_eq!(
            w.dispatch(USER32_MODULE, "GetClipboardData", &[13]).unwrap(),
            0x5000
        );
        assert_eq!(w.dispatch(USER32_MODULE, "CloseClipboard", &[]).unwrap(), 1);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn host_input_bridges_to_window_messages() {
        let mut w = Win32::new();
        let hwnd = w.user32.create_window_at(
            "Input".to_owned(),
            String::new(),
            0,
            0,
            320,
            240,
            0,
            0,
            0,
            0,
        );
        w.user32.focus = hwnd;

        route_input_event(
            &mut w,
            InputEvent::Key {
                code: 0x41,
                pressed: true,
            },
        );
        let key = w.user32.fetch_message(0, WM_KEYDOWN, WM_KEYDOWN).unwrap();
        assert_eq!(key.hwnd, hwnd);
        assert_eq!(key.wparam, 0x41);
        assert_eq!((key.lparam >> 16) & 0xff, 0x1E, "scan code");
        assert_eq!(key.lparam & 0xffff, 1, "repeat count");
        assert_eq!(key.lparam & (1 << 31), 0, "key down transition");

        route_input_event(
            &mut w,
            InputEvent::Key {
                code: 0x41,
                pressed: false,
            },
        );
        let key = w.user32.fetch_message(0, WM_KEYUP, WM_KEYUP).unwrap();
        assert_eq!(key.lparam & (1 << 30), 1 << 30, "previous state");
        assert_eq!(key.lparam & (1 << 31), 1 << 31, "key up transition");

        // Shift + key becomes a system key when Alt is held.
        route_input_event(
            &mut w,
            InputEvent::Key {
                code: 0x12,
                pressed: true,
            },
        );
        route_input_event(
            &mut w,
            InputEvent::Key {
                code: 0x0D,
                pressed: true,
            },
        );
        let sys = w
            .user32
            .fetch_message(0, WM_SYSKEYDOWN, WM_SYSKEYDOWN)
            .unwrap();
        assert_eq!(sys.wparam, 0x0Du64);
        assert_ne!(sys.lparam & (1 << 29), 0, "alt context");
        route_input_event(
            &mut w,
            InputEvent::Key {
                code: 0x12,
                pressed: false,
            },
        );

        route_input_event(
            &mut w,
            InputEvent::PointerMove {
                pointer: 1,
                x: 10.0,
                y: 20.0,
            },
        );
        let moved = w
            .user32
            .fetch_message(0, WM_MOUSEMOVE, WM_MOUSEMOVE)
            .unwrap();
        assert_eq!(moved.lparam & 0xffff, 10);
        assert_eq!((moved.lparam >> 16) & 0xffff, 20);

        route_input_event(
            &mut w,
            InputEvent::PointerDown {
                pointer: 1,
                x: 10.0,
                y: 20.0,
            },
        );
        let down = w
            .user32
            .fetch_message(0, WM_LBUTTONDOWN, WM_LBUTTONDOWN)
            .unwrap();
        assert_eq!(down.wparam & 1, 1, "MK_LBUTTON");
        assert_eq!(w.user32.capture, hwnd);
        route_input_event(&mut w, InputEvent::PointerUp { pointer: 1 });
        let up = w
            .user32
            .fetch_message(0, WM_LBUTTONUP, WM_LBUTTONUP)
            .unwrap();
        assert_eq!(up.wparam & 1, 0);
        assert_eq!(w.user32.capture, 0);

        route_input_event(&mut w, InputEvent::Scroll { dy: 1.0 });
        let wheel = w
            .user32
            .fetch_message(0, WM_MOUSEWHEEL, WM_MOUSEWHEEL)
            .unwrap();
        assert_eq!((wheel.wparam >> 16) & 0xffff, 120);

        route_input_event(&mut w, InputEvent::Pause);
        assert!(w.user32.fetch_message(0, WM_KILLFOCUS, WM_KILLFOCUS).is_some());
        route_input_event(&mut w, InputEvent::Resume);
        assert!(w.user32.fetch_message(0, WM_SETFOCUS, WM_SETFOCUS).is_some());
    }

    /// Every USER32 export imported by the Ren'Py engine binary
    /// (`librenpython.dll`) resolves through the builtin module.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn renpy_user32_imports_are_registered() {
        let imports: &[&str] = &[
            "AdjustWindowRectEx", "CallWindowProcW", "ChangeDisplaySettingsExW",
            "CharPrevA", "ClientToScreen", "ClipCursor", "CloseClipboard",
            "CreateIconFromResource", "CreateIconIndirect", "CreateWindowExA",
            "CreateWindowExW", "DefWindowProcA", "DefWindowProcW", "DestroyIcon",
            "DestroyWindow", "DialogBoxIndirectParamW", "DispatchMessageW", "DrawTextW",
            "EmptyClipboard", "EndDialog", "EnumDisplayDevicesW", "EnumDisplayMonitors",
            "EnumDisplaySettingsW", "GetAsyncKeyState", "GetClassInfoExW", "GetClientRect",
            "GetClipCursor", "GetClipboardData", "GetClipboardSequenceNumber",
            "GetCursorPos", "GetDC", "GetDesktopWindow", "GetDlgItem",
            "GetDoubleClickTime", "GetFocus", "GetKeyState", "GetKeyboardLayout",
            "GetKeyboardState", "GetMenu", "GetMessageExtraInfo", "GetMessageW",
            "GetMonitorInfoW", "GetParent", "GetProcessWindowStation", "GetPropW",
            "GetRawInputData", "GetRawInputDeviceInfoA", "GetRawInputDeviceList",
            "GetSystemMetrics", "GetUpdateRect", "GetUserObjectInformationW",
            "GetWindowLongPtrW", "GetWindowLongW", "GetWindowRect",
            "GetWindowTextLengthW", "GetWindowTextW", "GetWindowThreadProcessId",
            "InvalidateRect", "IsClipboardFormatAvailable", "IsIconic", "IsRectEmpty",
            "IsWindow", "IsWindowVisible", "KillTimer", "LoadCursorA", "LoadCursorW",
            "LoadIconW", "LoadStringA", "MapVirtualKeyW", "MessageBoxA", "MessageBoxW",
            "OpenClipboard", "PeekMessageW", "PostMessageW", "PostThreadMessageW",
            "PtInRect", "RegisterClassA", "RegisterClassExA", "RegisterClassExW",
            "RegisterClassW", "RegisterDeviceNotificationW", "RegisterRawInputDevices",
            "ReleaseDC", "RemovePropW", "ScreenToClient", "SendMessageW",
            "SetClipboardData", "SetCursor", "SetCursorPos", "SetFocus",
            "SetForegroundWindow", "SetLayeredWindowAttributes", "SetPropW", "SetTimer",
            "SetWindowLongPtrW", "SetWindowLongW", "SetWindowPos", "SetWindowRgn",
            "SetWindowTextW", "ShowWindow", "SystemParametersInfoA",
            "SystemParametersInfoW", "ToUnicode", "TrackMouseEvent", "TranslateMessage",
            "UnregisterClassA", "UnregisterClassW", "UnregisterDeviceNotification",
            "ValidateRect", "WindowFromDC", "WindowFromPoint",
        ];
        let w = Win32::new();
        let missing: Vec<&str> = imports
            .iter()
            .copied()
            .filter(|name| w.proc_address(USER32_MODULE, name).is_none())
            .collect();
        assert!(missing.is_empty(), "unregistered USER32 imports: {missing:?}");
    }

    #[test]
    fn register_class_ex_layout_both_widths() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut w = Win32::new();
            w.set_arch(arch);
            let x64 = arch == GuestArch::X64;
            let cls = alloc(&mut w, 0x100);
            let name = alloc(&mut w, 0x40);
            write_ascii(&mut w, name, "ExClass");
            // WNDCLASSEXA: style +4, lpfnWndProc +8, hInstance at 24/20,
            // lpszClassName at 64/40.
            w.memory.write_u32(cls + 4, 0x0020).unwrap();
            w.memory.write_u64(cls + 8, 0x0040_1000).unwrap();
            if x64 {
                w.memory.write_u64(cls + 24, 0x5000_0000).unwrap();
                w.memory.write_u64(cls + 64, name).unwrap();
            } else {
                w.memory.write_u32(cls + 20, 0x5000_0000).unwrap();
                w.memory.write_u32(cls + 40, name as u32).unwrap();
            }
            assert_eq!(
                w.dispatch(USER32_MODULE, "RegisterClassExA", &[cls]).unwrap(),
                1
            );
            let hwnd = w
                .user32
                .create_window("ExClass".to_owned(), String::new(), 10, 10, 0);
            assert_eq!(w.user32.wndproc(hwnd), 0x0040_1000);

            // GetClassInfoExA writes the same record back.
            let out = alloc(&mut w, 0x100);
            assert_eq!(
                w.dispatch(USER32_MODULE, "GetClassInfoExA", &[0, name, out])
                    .unwrap(),
                1
            );
            assert_eq!(w.memory.read_u32(out + 4).unwrap(), 0x0020);
            assert_eq!(w.memory.read_u64(out + 8).unwrap(), 0x0040_1000);
            if x64 {
                assert_eq!(w.memory.read_u64(out + 64).unwrap(), name);
            } else {
                assert_eq!(u64::from(w.memory.read_u32(out + 40).unwrap()), name);
            }
            assert_eq!(
                w.dispatch(USER32_MODULE, "UnregisterClassA", &[0, name])
                    .unwrap(),
                1
            );
        }
    }
}
