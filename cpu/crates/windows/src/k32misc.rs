//! Miscellaneous Win32 probes that span kernel32, ntdll and user32:
//! DPI awareness, the documented Windows version block
//! (`RtlGetVersion`/`GetVersion`/`GetVersionEx`), date/time formatting with
//! locale picture strings (`GetDateFormat*`/`GetTimeFormat*`) and
//! `FreeLibraryAndExitThread`.
//!
//! Every export is registered into the module that owns it on Windows
//! (`kernel32.dll`, `ntdll.dll`, `user32.dll`) through
//! [`Win32::register_native_export`], so loader imports and `GetProcAddress`
//! resolve them exactly like the built-in surface. This file is deliberately
//! separate from [`crate::k32extra`] so the kernel32 tail and this probe set
//! can evolve independently.
//!
//! Version policy: the runtime reports one documented identity everywhere -
//! Windows 10, version 0, build 19045 (22H2), platform `VER_PLATFORM_WIN32_NT`,
//! service pack 0, workstation product type. The host's own OS version is
//! never leaked into the guest.

use std::sync::atomic::{AtomicU32, Ordering};

use nexarch_common::GuestMemory;

use crate::api::{NativeThunk, Win32};

/// Major version reported by every version API in this runtime.
pub const WINDOWS_MAJOR_VERSION: u32 = 10;
/// Minor version reported by every version API in this runtime.
pub const WINDOWS_MINOR_VERSION: u32 = 0;
/// Build number reported by every version API in this runtime: the final
/// Windows 10 22H2 build.
pub const WINDOWS_BUILD_NUMBER: u32 = 19045;
/// `VER_PLATFORM_WIN32_NT`.
pub const VER_PLATFORM_WIN32_NT: u32 = 2;
/// `VER_NT_WORKSTATION`.
pub const VER_NT_WORKSTATION: u8 = 1;
/// `VER_SUITE_SINGLEUSERTS` suite bit reported in `OSVERSIONINFOEX`.
pub const VER_SUITE_SINGLEUSERTS: u16 = 0x0100;

/// `ERROR_SUCCESS`.
const ERROR_SUCCESS: u32 = 0;
/// `ERROR_ACCESS_DENIED`.
const ERROR_ACCESS_DENIED: u32 = 5;
/// `ERROR_INVALID_PARAMETER`.
const ERROR_INVALID_PARAMETER: u32 = 87;
/// `ERROR_INSUFFICIENT_BUFFER`.
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
/// `ERROR_INVALID_WINDOW_HANDLE`.
const ERROR_INVALID_WINDOW_HANDLE: u32 = 1400;

/// `STATUS_SUCCESS`.
const STATUS_SUCCESS: u64 = 0;
/// `STATUS_ACCESS_VIOLATION`.
const STATUS_ACCESS_VIOLATION: u64 = 0xC000_0005;
/// `STATUS_INVALID_PARAMETER`.
const STATUS_INVALID_PARAMETER: u64 = 0xC000_000D;

/// `sizeof(OSVERSIONINFOA)`.
const OSVERSIONINFOA_SIZE: u32 = 148;
/// `sizeof(OSVERSIONINFOEXA)`.
const OSVERSIONINFOEXA_SIZE: u32 = 156;
/// `sizeof(OSVERSIONINFOW)`.
const OSVERSIONINFOW_SIZE: u32 = 276;
/// `sizeof(OSVERSIONINFOEXW)`.
const OSVERSIONINFOEXW_SIZE: u32 = 284;

/// `DATE_SHORTDATE`.
const DATE_SHORTDATE: u32 = 0x0000_0001;
/// `DATE_LONGDATE`.
const DATE_LONGDATE: u32 = 0x0000_0002;
/// `DATE_YEARMONTH`.
const DATE_YEARMONTH: u32 = 0x0000_0008;
/// `DATE_MONTHDAY`.
const DATE_MONTHDAY: u32 = 0x0000_0100;

/// `TIME_NOMINUTESORSECONDS`.
const TIME_NOMINUTESORSECONDS: u32 = 0x0000_0001;
/// `TIME_NOSECONDS`.
const TIME_NOSECONDS: u32 = 0x0000_0002;
/// `TIME_NOTIMEMARKER`.
const TIME_NOTIMEMARKER: u32 = 0x0000_0004;
/// `TIME_FORCE24HOURFORMAT`.
const TIME_FORCE24HOURFORMAT: u32 = 0x0000_0008;

/// `DPI_AWARENESS_CONTEXT_UNAWARE`.
const DPI_AWARENESS_CONTEXT_UNAWARE: i32 = -1;
/// `DPI_AWARENESS_CONTEXT_SYSTEM_AWARE`.
const DPI_AWARENESS_CONTEXT_SYSTEM_AWARE: i32 = -2;
/// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE`.
const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE: i32 = -3;
/// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`.
const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: i32 = -4;
/// `DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED`.
const DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED: i32 = -5;

/// `USER_DEFAULT_SCREEN_DPI`.
const USER_DEFAULT_SCREEN_DPI: u64 = 96;

/// Process-wide DPI awareness state: `0` unset, `1` explicitly unaware,
/// `2` system aware, `3` per-monitor aware. DPI awareness is a process
/// property on Windows and a NexArch process hosts one guest, so a
/// process-wide cell is the faithful model (it survives `Win32` re-creation
/// in tests, like the real process).
static DPI_AWARENESS: AtomicU32 = AtomicU32::new(0);

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn read_wide_string(win32: &Win32, address: u64) -> Option<String> {
    if address == 0 {
        return None;
    }
    let mut units = Vec::new();
    for index in 0..32_768u64 {
        let unit = win32.memory.read_u16(address + index * 2).ok()?;
        if unit == 0 {
            return Some(String::from_utf16_lossy(&units));
        }
        units.push(unit);
    }
    Some(String::from_utf16_lossy(&units))
}

fn read_ansi_string(win32: &Win32, address: u64) -> Option<String> {
    if address == 0 {
        return None;
    }
    let mut bytes = Vec::new();
    for index in 0..32_768u64 {
        let byte = win32.memory.read_u8(address + index).ok()?;
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    // en-US picture strings and output are ASCII; high bytes map as Latin-1.
    Some(bytes.iter().map(|b| char::from(*b)).collect())
}

// ---------------------------------------------------------------------------
// DPI awareness (user32)
// ---------------------------------------------------------------------------

fn set_process_dpi_aware(win32: &mut Win32, _args: &[u64]) -> u64 {
    if DPI_AWARENESS
        .compare_exchange(0, 2, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        // Awareness can only be set once per process.
        win32.last_error = ERROR_ACCESS_DENIED;
        return 0;
    }
    win32.last_error = ERROR_SUCCESS;
    1
}

fn is_process_dpi_aware(_win32: &mut Win32, _args: &[u64]) -> u64 {
    // Levels 2/3 are system/per-monitor aware; 1 is explicitly unaware.
    u64::from(DPI_AWARENESS.load(Ordering::SeqCst) >= 2)
}

fn set_process_dpi_awareness_context(win32: &mut Win32, args: &[u64]) -> u64 {
    let context = arg(args, 0) as u32 as i32;
    let level = match context {
        DPI_AWARENESS_CONTEXT_UNAWARE => 1,
        DPI_AWARENESS_CONTEXT_SYSTEM_AWARE => 2,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE
        | DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
        | DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED => 3,
        _ => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    if DPI_AWARENESS
        .compare_exchange(0, level, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        win32.last_error = ERROR_ACCESS_DENIED;
        return 0;
    }
    win32.last_error = ERROR_SUCCESS;
    1
}

fn get_dpi_for_window(win32: &mut Win32, args: &[u64]) -> u64 {
    let hwnd = arg(args, 0);
    if hwnd == 0 {
        return 0;
    }
    if !win32.user32.handles().contains(&hwnd) {
        win32.last_error = ERROR_INVALID_WINDOW_HANDLE;
        return 0;
    }
    // No DPI scaling exists in this runtime; every window is at 96 DPI.
    USER_DEFAULT_SCREEN_DPI
}

/// `E_INVALIDARG` as an `HRESULT`.
const E_INVALIDARG: u64 = 0x8007_0057;
/// `E_ACCESSDENIED` as an `HRESULT`.
const E_ACCESSDENIED: u64 = 0x8007_0005;

/// SHCORE `SetProcessDpiAwareness(PROCESS_DPI_AWARENESS)`: stores the
/// awareness level once per process, like the user32 setters above.
fn set_process_dpi_awareness(_win32: &mut Win32, args: &[u64]) -> u64 {
    // PROCESS_DPI_UNAWARE=0, PROCESS_DPI_SYSTEM_AWARE=1,
    // PROCESS_DPI_PER_MONITOR_AWARE=2 map onto levels 1/2/3.
    let level = match arg(args, 0) {
        0 => 1,
        1 => 2,
        2 => 3,
        _ => return E_INVALIDARG,
    };
    if DPI_AWARENESS
        .compare_exchange(0, level, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return E_ACCESSDENIED;
    }
    0 // S_OK
}

/// SHCORE `GetProcessDpiAwareness(HANDLE, PROCESS_DPI_AWARENESS*)`.
fn get_process_dpi_awareness(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        return E_INVALIDARG;
    }
    let awareness: u32 = match DPI_AWARENESS.load(Ordering::SeqCst) {
        2 => 1, // PROCESS_DPI_SYSTEM_AWARE
        3 => 2, // PROCESS_DPI_PER_MONITOR_AWARE
        _ => 0, // unset or explicitly unaware
    };
    let _ = win32.memory.write_u32(out, awareness);
    0 // S_OK
}

/// SHCORE `GetDpiForMonitor(HMONITOR, MONITOR_DPI_TYPE, UINT*)`: every
/// monitor in this runtime reports the default 96 DPI.
fn get_dpi_for_monitor(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 2);
    if out == 0 {
        return E_INVALIDARG;
    }
    let _ = win32.memory.write_u32(out, USER_DEFAULT_SCREEN_DPI as u32);
    0 // S_OK
}

// ---------------------------------------------------------------------------
// Version block (kernel32 / ntdll)
// ---------------------------------------------------------------------------

/// Layout of the caller's `OSVERSIONINFO(EX)` buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VersionLayout {
    /// `OSVERSIONINFOA/W`.
    Base,
    /// `OSVERSIONINFOEXA/W`.
    Extended,
}

/// Why a version buffer could not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VersionLayoutError {
    /// Null or unreadable buffer pointer.
    InvalidPointer,
    /// `dwOSVersionInfoSize` is neither the base nor the EX size.
    InvalidSize,
}

fn version_layout(
    win32: &Win32,
    ptr: u64,
    ansi: bool,
) -> Result<VersionLayout, VersionLayoutError> {
    if ptr == 0 {
        return Err(VersionLayoutError::InvalidPointer);
    }
    let size = win32
        .memory
        .read_u32(ptr)
        .map_err(|_| VersionLayoutError::InvalidPointer)?;
    let (base, extended) = if ansi {
        (OSVERSIONINFOA_SIZE, OSVERSIONINFOEXA_SIZE)
    } else {
        (OSVERSIONINFOW_SIZE, OSVERSIONINFOEXW_SIZE)
    };
    if size == base {
        Ok(VersionLayout::Base)
    } else if size == extended {
        Ok(VersionLayout::Extended)
    } else {
        Err(VersionLayoutError::InvalidSize)
    }
}

/// Fill `OSVERSIONINFO(EX)A/W` fields after `dwOSVersionInfoSize` was
/// validated. Returns `false` when a guest write failed.
fn fill_version_info(win32: &mut Win32, ptr: u64, ansi: bool, layout: VersionLayout) -> bool {
    let mut ok = true;
    ok &= win32.memory.write_u32(ptr + 4, WINDOWS_MAJOR_VERSION).is_ok();
    ok &= win32.memory.write_u32(ptr + 8, WINDOWS_MINOR_VERSION).is_ok();
    ok &= win32.memory.write_u32(ptr + 12, WINDOWS_BUILD_NUMBER).is_ok();
    ok &= win32.memory.write_u32(ptr + 16, VER_PLATFORM_WIN32_NT).is_ok();
    // szCSDVersion[128]: empty on Windows 10.
    let csd_bytes = if ansi { 128u64 } else { 256 };
    let zeros = vec![0u8; csd_bytes as usize];
    ok &= win32.memory.write(ptr + 20, &zeros).is_ok();
    if layout == VersionLayout::Extended {
        let ex = ptr + 20 + csd_bytes;
        ok &= win32.memory.write_u16(ex, 0).is_ok(); // wServicePackMajor
        ok &= win32.memory.write_u16(ex + 2, 0).is_ok(); // wServicePackMinor
        ok &= win32
            .memory
            .write_u16(ex + 4, VER_SUITE_SINGLEUSERTS)
            .is_ok(); // wSuiteMask
        ok &= win32
            .memory
            .write_u8(ex + 6, VER_NT_WORKSTATION)
            .is_ok(); // wProductType
        ok &= win32.memory.write_u8(ex + 7, 0).is_ok(); // wReserved
    }
    ok
}

fn rtl_get_version(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 0);
    match version_layout(win32, ptr, false) {
        Ok(layout) => {
            if fill_version_info(win32, ptr, false, layout) {
                STATUS_SUCCESS
            } else {
                STATUS_ACCESS_VIOLATION
            }
        }
        Err(VersionLayoutError::InvalidPointer) => STATUS_ACCESS_VIOLATION,
        Err(VersionLayoutError::InvalidSize) => STATUS_INVALID_PARAMETER,
    }
}

/// `GetVersionExA`/`GetVersionExW` body, also used by the kernel32-extra
/// dispatch so both paths share one implementation.
pub(crate) fn get_version_ex(win32: &mut Win32, args: &[u64], ansi: bool) -> u64 {
    let ptr = arg(args, 0);
    match version_layout(win32, ptr, ansi) {
        Ok(layout) => {
            if fill_version_info(win32, ptr, ansi, layout) {
                win32.last_error = ERROR_SUCCESS;
                1
            } else {
                win32.last_error = ERROR_INVALID_PARAMETER;
                0
            }
        }
        Err(VersionLayoutError::InvalidPointer) => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            0
        }
        Err(VersionLayoutError::InvalidSize) => {
            win32.last_error = ERROR_INSUFFICIENT_BUFFER;
            0
        }
    }
}

fn get_version_ex_w(win32: &mut Win32, args: &[u64]) -> u64 {
    get_version_ex(win32, args, false)
}

fn get_version_ex_a(win32: &mut Win32, args: &[u64]) -> u64 {
    get_version_ex(win32, args, true)
}

/// Packed `GetVersion` value: build in the high word, minor/major in the low
/// word. Matches what `RtlGetVersion` and `GetVersionEx` report.
#[must_use]
pub const fn packed_windows_version() -> u32 {
    (WINDOWS_BUILD_NUMBER << 16)
        | ((WINDOWS_MINOR_VERSION & 0xFF) << 8)
        | (WINDOWS_MAJOR_VERSION & 0xFF)
}

fn get_version(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(packed_windows_version())
}

// ---------------------------------------------------------------------------
// Date/time formatting (kernel32)
// ---------------------------------------------------------------------------

/// A guest `SYSTEMTIME` (eight `WORD`s; identical on x86 and x64).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

impl SystemTime {
    fn read(win32: &Win32, ptr: u64) -> Option<Self> {
        if ptr == 0 {
            return None;
        }
        let field = |offset: u64| win32.memory.read_u16(ptr + offset).ok();
        Some(Self {
            year: field(0)?,
            month: field(2)?,
            day_of_week: field(4)?,
            day: field(6)?,
            hour: field(8)?,
            minute: field(10)?,
            second: field(12)?,
            milliseconds: field(14)?,
        })
    }

    fn now() -> Self {
        let t = crate::time::break_down_utc(crate::time::unix_time_ms_now());
        Self {
            year: t.year,
            month: t.month,
            day_of_week: t.day_of_week,
            day: t.day,
            hour: t.hour,
            minute: t.minute,
            second: t.second,
            milliseconds: t.milliseconds,
        }
    }

    fn valid_date(&self) -> bool {
        (1..=12).contains(&self.month) && (1..=31).contains(&self.day)
    }

    fn valid_time(&self) -> bool {
        self.hour <= 23
            && self.minute <= 59
            && self.second <= 59
            && self.milliseconds <= 999
    }

    /// Day of week (0 = Sunday) derived from the date fields, so callers that
    /// leave `wDayOfWeek` unset still get the correct day name.
    fn computed_day_of_week(&self) -> usize {
        // Sakamoto's algorithm.
        const OFFSETS: [i64; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
        let month = i64::from(self.month.clamp(1, 12));
        let mut year = i64::from(self.year);
        if month < 3 {
            year -= 1;
        }
        let index = (month as usize) - 1;
        ((year
            + year / 4
            - year / 100
            + year / 400
            + OFFSETS[index]
            + i64::from(self.day))
            % 7)
            .rem_euclid(7) as usize
    }
}

const LONG_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const SHORT_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const LONG_DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const SHORT_DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// Expand a date picture string (`M/d/yyyy`, `dddd, MMMM d, yyyy`, ...).
fn format_date_picture(picture: &str, time: &SystemTime) -> String {
    let chars: Vec<char> = picture.chars().collect();
    let month = usize::from(time.month.clamp(1, 12)) - 1;
    let day_of_week = time.computed_day_of_week();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '\'' {
            index += 1;
            while index < chars.len() {
                if chars[index] == '\'' {
                    if chars.get(index + 1) == Some(&'\'') {
                        out.push('\'');
                        index += 2;
                    } else {
                        index += 1;
                        break;
                    }
                } else {
                    out.push(chars[index]);
                    index += 1;
                }
            }
            continue;
        }
        let mut run = 1;
        while chars.get(index + run) == Some(&c) {
            run += 1;
        }
        match c {
            'd' => match run {
                1 => out.push_str(&time.day.to_string()),
                2 => out.push_str(&format!("{:02}", time.day)),
                3 => out.push_str(SHORT_DAYS[day_of_week]),
                _ => out.push_str(LONG_DAYS[day_of_week]),
            },
            'M' => match run {
                1 => out.push_str(&time.month.to_string()),
                2 => out.push_str(&format!("{:02}", time.month)),
                3 => out.push_str(SHORT_MONTHS[month]),
                _ => out.push_str(LONG_MONTHS[month]),
            },
            'y' => match run {
                1 => out.push_str(&(time.year % 100).to_string()),
                2 => out.push_str(&format!("{:02}", time.year % 100)),
                _ => out.push_str(&format!("{:04}", time.year)),
            },
            'g' => out.push_str("A.D."),
            _ => out.extend(std::iter::repeat_n(c, run)),
        }
        index += run;
    }
    out
}

/// Expand a time picture string (`h:mm:ss tt`, `HH:mm`, ...).
fn format_time_picture(picture: &str, time: &SystemTime) -> String {
    let chars: Vec<char> = picture.chars().collect();
    let hour12 = match time.hour % 12 {
        0 => 12,
        other => other,
    };
    let marker = if time.hour < 12 { "AM" } else { "PM" };
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '\'' {
            index += 1;
            while index < chars.len() {
                if chars[index] == '\'' {
                    if chars.get(index + 1) == Some(&'\'') {
                        out.push('\'');
                        index += 2;
                    } else {
                        index += 1;
                        break;
                    }
                } else {
                    out.push(chars[index]);
                    index += 1;
                }
            }
            continue;
        }
        let mut run = 1;
        while chars.get(index + run) == Some(&c) {
            run += 1;
        }
        match c {
            'h' => {
                if run == 1 {
                    out.push_str(&hour12.to_string());
                } else {
                    out.push_str(&format!("{hour12:02}"));
                }
            }
            'H' => {
                if run == 1 {
                    out.push_str(&time.hour.to_string());
                } else {
                    out.push_str(&format!("{:02}", time.hour));
                }
            }
            'm' => {
                if run == 1 {
                    out.push_str(&time.minute.to_string());
                } else {
                    out.push_str(&format!("{:02}", time.minute));
                }
            }
            's' => {
                if run == 1 {
                    out.push_str(&time.second.to_string());
                } else {
                    out.push_str(&format!("{:02}", time.second));
                }
            }
            't' => {
                if run == 1 {
                    out.push_str(&marker[..1]);
                } else {
                    out.push_str(marker);
                }
            }
            _ => out.extend(std::iter::repeat_n(c, run)),
        }
        index += run;
    }
    out
}

/// Write formatted text the way `GetDateFormat*`/`GetTimeFormat*` do:
/// query the size with `cch == 0`, fail with `ERROR_INSUFFICIENT_BUFFER`
/// when the caller's buffer is too small, and return the character count
/// including the terminating NUL on success.
fn write_formatted(
    win32: &mut Win32,
    text: &str,
    buffer: u64,
    cch: i32,
    ansi: bool,
) -> u64 {
    let needed = if ansi {
        text.len()
    } else {
        text.encode_utf16().count()
    } + 1;
    if cch < 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    if cch == 0 || buffer == 0 {
        return needed as u64;
    }
    if (cch as usize) < needed {
        win32.last_error = ERROR_INSUFFICIENT_BUFFER;
        return 0;
    }
    if ansi {
        let mut bytes: Vec<u8> = text
            .chars()
            .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
            .collect();
        bytes.push(0);
        if win32.memory.write(buffer, &bytes).is_err() {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    } else {
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(0);
        for (index, unit) in units.iter().enumerate() {
            if win32
                .memory
                .write_u16(buffer + (index as u64) * 2, *unit)
                .is_err()
            {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        }
    }
    win32.last_error = ERROR_SUCCESS;
    needed as u64
}

fn get_date_format(win32: &mut Win32, args: &[u64], ansi: bool) -> u64 {
    let flags = arg(args, 1) as u32;
    let date_ptr = arg(args, 2);
    let format_ptr = arg(args, 3);
    let buffer = arg(args, 4);
    let cch = arg(args, 5) as u32 as i32;
    let time = if date_ptr == 0 {
        SystemTime::now()
    } else {
        match SystemTime::read(win32, date_ptr) {
            Some(time) if time.valid_date() => time,
            _ => {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        }
    };
    let picture = if format_ptr != 0 {
        let read = if ansi {
            read_ansi_string(win32, format_ptr)
        } else {
            read_wide_string(win32, format_ptr)
        };
        match read {
            Some(text) => text,
            None => {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        }
    } else if flags & DATE_SHORTDATE != 0 {
        "M/d/yyyy".to_owned()
    } else if flags & DATE_LONGDATE != 0 {
        "dddd, MMMM d, yyyy".to_owned()
    } else if flags & DATE_YEARMONTH != 0 {
        "MMMM yyyy".to_owned()
    } else if flags & DATE_MONTHDAY != 0 {
        "MMMM d".to_owned()
    } else {
        // Default short date when no date flag is given.
        "M/d/yyyy".to_owned()
    };
    let text = format_date_picture(&picture, &time);
    write_formatted(win32, &text, buffer, cch, ansi)
}

fn get_time_format(win32: &mut Win32, args: &[u64], ansi: bool) -> u64 {
    let flags = arg(args, 1) as u32;
    let time_ptr = arg(args, 2);
    let format_ptr = arg(args, 3);
    let buffer = arg(args, 4);
    let cch = arg(args, 5) as u32 as i32;
    let time = if time_ptr == 0 {
        SystemTime::now()
    } else {
        match SystemTime::read(win32, time_ptr) {
            Some(time) if time.valid_time() => time,
            _ => {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        }
    };
    let picture = if format_ptr != 0 {
        let read = if ansi {
            read_ansi_string(win32, format_ptr)
        } else {
            read_wide_string(win32, format_ptr)
        };
        match read {
            Some(text) => text,
            None => {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        }
    } else {
        let twelve_hour = flags & TIME_FORCE24HOURFORMAT == 0;
        let mut picture = String::new();
        if flags & TIME_NOMINUTESORSECONDS != 0 {
            picture.push_str(if twelve_hour { "h" } else { "H" });
        } else if flags & TIME_NOSECONDS != 0 {
            picture.push_str(if twelve_hour { "h:mm" } else { "H:mm" });
        } else {
            picture.push_str(if twelve_hour { "h:mm:ss" } else { "H:mm:ss" });
        }
        if twelve_hour && flags & TIME_NOTIMEMARKER == 0 {
            picture.push_str(" tt");
        }
        picture
    };
    let text = format_time_picture(&picture, &time);
    write_formatted(win32, &text, buffer, cch, ansi)
}

fn get_date_format_w(win32: &mut Win32, args: &[u64]) -> u64 {
    get_date_format(win32, args, false)
}

fn get_date_format_a(win32: &mut Win32, args: &[u64]) -> u64 {
    get_date_format(win32, args, true)
}

fn get_time_format_w(win32: &mut Win32, args: &[u64]) -> u64 {
    get_time_format(win32, args, false)
}

fn get_time_format_a(win32: &mut Win32, args: &[u64]) -> u64 {
    get_time_format(win32, args, true)
}

// ---------------------------------------------------------------------------
// FreeLibraryAndExitThread (kernel32)
// ---------------------------------------------------------------------------

/// `NtQueryInformationThread(hThread, ThreadInformationClass, ThreadInformation, ThreadInformationLength, ReturnLength)`:
/// class 0 (`ThreadBasicInformation`) is filled from the thread model;
/// other classes report `STATUS_INVALID_INFO_CLASS`.
fn nt_query_information_thread(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let class = arg(args, 1) as u32;
    let buffer = arg(args, 2);
    let capacity = arg(args, 3) as usize;
    let ret_ptr = arg(args, 4);
    let tid = match win32.handles.get(handle) {
        Some(crate::handle::KernelObject::Thread { id, .. }) => *id,
        _ => return 0xC000_0008, // STATUS_INVALID_HANDLE
    };
    if class != 0 {
        return 0xC000_0003; // STATUS_INVALID_INFO_CLASS
    }
    let x64 = win32.arch() == nexarch_common::GuestArch::X64;
    let needed: usize = if x64 { 48 } else { 28 };
    if ret_ptr != 0 {
        let _ = win32.memory.write_u32(ret_ptr, needed as u32);
    }
    if buffer == 0 || capacity < needed {
        return 0xC000_0023; // STATUS_BUFFER_TOO_SMALL
    }
    let _ = win32.memory.write(buffer, &vec![0u8; needed]);
    let _ = win32.memory.write_u32(buffer, 259); // ExitStatus = STILL_ACTIVE
    if x64 {
        let _ = win32
            .memory
            .write_u64(buffer + 16, u64::from(win32.process_id));
        let _ = win32.memory.write_u64(buffer + 24, u64::from(tid));
        let _ = win32.memory.write_u64(buffer + 32, u64::MAX); // AffinityMask
        let _ = win32.memory.write_u32(buffer + 40, 8); // Priority
        let _ = win32.memory.write_u32(buffer + 44, 8); // BasePriority
    } else {
        let _ = win32.memory.write_u32(buffer + 8, win32.process_id);
        let _ = win32.memory.write_u32(buffer + 12, tid);
        let _ = win32.memory.write_u32(buffer + 16, u32::MAX);
        let _ = win32.memory.write_u32(buffer + 20, 8);
        let _ = win32.memory.write_u32(buffer + 24, 8);
    }
    0
}

/// `RtlGetLastNtStatus()`: map the last Win32 error to its NTSTATUS twin.
fn rtl_get_last_nt_status(win32: &mut Win32, _args: &[u64]) -> u64 {
    let status: u32 = match win32.last_error {
        0 => 0,
        2 => 0xC000_0225,  // STATUS_NOT_FOUND
        5 => 0xC000_0022,  // STATUS_ACCESS_DENIED
        6 => 0xC000_0008,  // STATUS_INVALID_HANDLE
        87 => 0xC000_000D, // STATUS_INVALID_PARAMETER
        122 => 0xC000_0023, // STATUS_BUFFER_TOO_SMALL
        259 => 0x8000_0006, // STATUS_NO_MORE_ENTRIES
        997 => 0x0000_0103, // STATUS_PENDING
        _ => 0xC000_0001,  // STATUS_UNSUCCESSFUL
    };
    u64::from(status)
}

/// `RtlIsCriticalSectionLockedByThread(CriticalSection)`.
fn rtl_is_critical_section_locked_by_thread(win32: &mut Win32, args: &[u64]) -> u64 {
    let cs = arg(args, 0);
    let current = win32.threads.current_id();
    win32
        .critical_sections
        .get(&cs)
        .map_or(0, |(owner, depth, _)| {
            u64::from(*owner != 0 && *owner == current && *depth > 0)
        })
}

/// `RtlCaptureStackBackTrace(FramesToSkip, FramesToCapture, BackTrace, HashKey)`:
/// no walk frames are modelled; captures zero frames.
fn rtl_capture_stack_back_trace(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

fn free_library_and_exit_thread(win32: &mut Win32, args: &[u64]) -> u64 {
    let module = arg(args, 0);
    let exit_code = arg(args, 1);
    // Decrement the module reference count through the canonical
    // FreeLibrary implementation, then terminate the current thread exactly
    // like ExitThread. Windows never returns from this call; the session
    // consumes the ThreadExit scheduling request.
    let _ = win32.dispatch("kernel32.dll", "FreeLibrary", &[module]);
    let _ = win32.dispatch("kernel32.dll", "ExitThread", &[exit_code]);
    0
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the DPI, version, date/time and thread-exit probes into their
/// owning modules.
pub fn register_misc_modules(win32: &mut Win32) {
    let kernel32: &[(&str, NativeThunk)] = &[
        ("GetVersion", get_version),
        ("GetVersionExW", get_version_ex_w),
        ("GetVersionExA", get_version_ex_a),
        ("GetDateFormatW", get_date_format_w),
        ("GetDateFormatA", get_date_format_a),
        ("GetTimeFormatW", get_time_format_w),
        ("GetTimeFormatA", get_time_format_a),
        ("FreeLibraryAndExitThread", free_library_and_exit_thread),
    ];
    for &(name, thunk) in kernel32 {
        let _ = win32.register_native_export("kernel32.dll", name, thunk);
    }
    let _ = win32.register_native_export("ntdll.dll", "RtlGetVersion", rtl_get_version);
    let _ = win32.register_native_export(
        "ntdll.dll",
        "NtQueryInformationThread",
        nt_query_information_thread,
    );
    let _ = win32.register_native_export(
        "ntdll.dll",
        "RtlGetLastNtStatus",
        rtl_get_last_nt_status,
    );
    let _ = win32.register_native_export(
        "ntdll.dll",
        "RtlIsCriticalSectionLockedByThread",
        rtl_is_critical_section_locked_by_thread,
    );
    let _ = win32.register_native_export(
        "ntdll.dll",
        "RtlCaptureStackBackTrace",
        rtl_capture_stack_back_trace,
    );
    let user32: &[(&str, NativeThunk)] = &[
        ("SetProcessDPIAware", set_process_dpi_aware),
        ("IsProcessDPIAware", is_process_dpi_aware),
        (
            "SetProcessDpiAwarenessContext",
            set_process_dpi_awareness_context,
        ),
        ("GetDpiForWindow", get_dpi_for_window),
    ];
    for &(name, thunk) in user32 {
        let _ = win32.register_native_export("user32.dll", name, thunk);
    }
    let shcore: &[(&str, NativeThunk)] = &[
        ("SetProcessDpiAwareness", set_process_dpi_awareness),
        ("GetProcessDpiAwareness", get_process_dpi_awareness),
        ("GetDpiForMonitor", get_dpi_for_monitor),
    ];
    for &(name, thunk) in shcore {
        let _ = win32.register_native_export("shcore.dll", name, thunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    const SCRATCH: u64 = 0x0030_0000;

    fn setup() -> Win32 {
        let mut win32 = Win32::new();
        win32.memory.reserve(SCRATCH, 0x4000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x4000, Protect::ReadWrite)
            .unwrap();
        win32
    }

    fn write_time(win32: &mut Win32, at: u64, time: &SystemTime) {
        for (index, field) in [
            time.year,
            time.month,
            time.day_of_week,
            time.day,
            time.hour,
            time.minute,
            time.second,
            time.milliseconds,
        ]
        .iter()
        .enumerate()
        {
            win32
                .memory
                .write_u16(at + (index as u64) * 2, *field)
                .unwrap();
        }
    }

    fn read_wide(win32: &Win32, at: u64) -> String {
        let mut units = Vec::new();
        for index in 0..256u64 {
            let unit = win32.memory.read_u16(at + index * 2).unwrap();
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        String::from_utf16_lossy(&units)
    }

    fn sample_time() -> SystemTime {
        SystemTime {
            year: 2024,
            month: 2,
            day_of_week: 4,
            day: 29,
            hour: 13,
            minute: 5,
            second: 9,
            milliseconds: 123,
        }
    }

    #[test]
    fn rtl_get_version_fills_ex_fields() {
        let mut win32 = setup();
        win32.memory.write_u32(SCRATCH, 284).unwrap();
        assert_eq!(
            win32.dispatch("ntdll.dll", "RtlGetVersion", &[SCRATCH]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u32(SCRATCH + 4).unwrap(), 10);
        assert_eq!(win32.memory.read_u32(SCRATCH + 8).unwrap(), 0);
        assert_eq!(win32.memory.read_u32(SCRATCH + 12).unwrap(), 19045);
        assert_eq!(win32.memory.read_u32(SCRATCH + 16).unwrap(), 2);
        assert_eq!(win32.memory.read_u16(SCRATCH + 276).unwrap(), 0);
        assert_eq!(win32.memory.read_u16(SCRATCH + 280).unwrap(), 0x100);
        assert_eq!(win32.memory.read_u8(SCRATCH + 282).unwrap(), 1);
        assert_eq!(win32.memory.read_u8(SCRATCH + 283).unwrap(), 0);
    }

    #[test]
    fn rtl_get_version_size_errors() {
        let mut win32 = setup();
        win32.memory.write_u32(SCRATCH, 276).unwrap();
        assert_eq!(
            win32.dispatch("ntdll.dll", "RtlGetVersion", &[SCRATCH]),
            Some(STATUS_SUCCESS)
        );
        win32.memory.write_u32(SCRATCH, 100).unwrap();
        assert_eq!(
            win32.dispatch("ntdll.dll", "RtlGetVersion", &[SCRATCH]),
            Some(STATUS_INVALID_PARAMETER)
        );
        assert_eq!(
            win32.dispatch("ntdll.dll", "RtlGetVersion", &[0]),
            Some(STATUS_ACCESS_VIOLATION)
        );
    }

    #[test]
    fn get_version_matches_the_version_block() {
        let mut win32 = setup();
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetVersion", &[]),
            Some(u64::from(packed_windows_version()))
        );
        assert_eq!(packed_windows_version(), 0x4A65_000A);
    }

    #[test]
    fn get_version_ex_wide_and_ansi() {
        let mut win32 = setup();
        // Wide EX block.
        win32.memory.write_u32(SCRATCH, 284).unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetVersionExW", &[SCRATCH]),
            Some(1)
        );
        assert_eq!(win32.last_error, 0);
        assert_eq!(win32.memory.read_u32(SCRATCH + 12).unwrap(), 19045);
        // ANSI EX block: CSDVersion is 128 bytes, EX fields start at 148.
        let ansi = SCRATCH + 0x400;
        win32.memory.write_u32(ansi, 156).unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetVersionExA", &[ansi]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(ansi + 12).unwrap(), 19045);
        assert_eq!(win32.memory.read_u16(ansi + 148).unwrap(), 0);
        assert_eq!(win32.memory.read_u16(ansi + 152).unwrap(), 0x100);
        // Wrong size is rejected with ERROR_INSUFFICIENT_BUFFER.
        win32.memory.write_u32(SCRATCH, 999).unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetVersionExW", &[SCRATCH]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INSUFFICIENT_BUFFER);
    }

    #[test]
    fn date_format_defaults_and_picture() {
        let mut win32 = setup();
        write_time(&mut win32, SCRATCH + 0x100, &sample_time());
        let time_ptr = SCRATCH + 0x100;
        let buffer = SCRATCH + 0x200;
        // Short date.
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetDateFormatW",
                &[0x0409, u64::from(DATE_SHORTDATE), time_ptr, 0, buffer, 64],
            ),
            Some(10)
        );
        assert_eq!(read_wide(&win32, buffer), "2/29/2024");
        // Long date.
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetDateFormatW",
                &[0x0409, u64::from(DATE_LONGDATE), time_ptr, 0, buffer, 64],
            ),
            Some(28)
        );
        assert_eq!(
            read_wide(&win32, buffer),
            "Thursday, February 29, 2024"
        );
        // Explicit picture string.
        let picture = SCRATCH + 0x300;
        for (index, unit) in "yyyy-MM-dd".encode_utf16().enumerate() {
            win32
                .memory
                .write_u16(picture + index as u64 * 2, unit)
                .unwrap();
        }
        win32
            .memory
            .write_u16(picture + 10 * 2, 0)
            .unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetDateFormatW",
                &[0x0409, 0, time_ptr, picture, buffer, 64],
            ),
            Some(11)
        );
        assert_eq!(read_wide(&win32, buffer), "2024-02-29");
    }

    #[test]
    fn date_format_query_size_and_small_buffer() {
        let mut win32 = setup();
        write_time(&mut win32, SCRATCH + 0x100, &sample_time());
        let time_ptr = SCRATCH + 0x100;
        let buffer = SCRATCH + 0x200;
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetDateFormatW",
                &[0x0409, u64::from(DATE_SHORTDATE), time_ptr, 0, buffer, 0],
            ),
            Some(10)
        );
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetDateFormatW",
                &[0x0409, u64::from(DATE_SHORTDATE), time_ptr, 0, buffer, 4],
            ),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INSUFFICIENT_BUFFER);
    }

    #[test]
    fn date_format_rejects_invalid_system_time() {
        let mut win32 = setup();
        let mut time = sample_time();
        time.month = 13;
        write_time(&mut win32, SCRATCH + 0x100, &time);
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetDateFormatW",
                &[0x0409, 0, SCRATCH + 0x100, 0, SCRATCH + 0x200, 64],
            ),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn time_format_defaults_and_flags() {
        let mut win32 = setup();
        write_time(&mut win32, SCRATCH + 0x100, &sample_time());
        let time_ptr = SCRATCH + 0x100;
        let buffer = SCRATCH + 0x200;
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetTimeFormatW",
                &[0x0409, 0, time_ptr, 0, buffer, 64],
            ),
            Some(11)
        );
        assert_eq!(read_wide(&win32, buffer), "1:05:09 PM");
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetTimeFormatW",
                &[
                    0x0409,
                    u64::from(TIME_FORCE24HOURFORMAT),
                    time_ptr,
                    0,
                    buffer,
                    64
                ],
            ),
            Some(9)
        );
        assert_eq!(read_wide(&win32, buffer), "13:05:09");
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetTimeFormatW",
                &[0x0409, u64::from(TIME_NOSECONDS), time_ptr, 0, buffer, 64],
            ),
            Some(8)
        );
        assert_eq!(read_wide(&win32, buffer), "1:05 PM");
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetTimeFormatW",
                &[0x0409, u64::from(TIME_NOTIMEMARKER), time_ptr, 0, buffer, 64],
            ),
            Some(8)
        );
        assert_eq!(read_wide(&win32, buffer), "1:05:09");
    }

    #[test]
    fn time_format_picture_and_ansi() {
        let mut win32 = setup();
        write_time(&mut win32, SCRATCH + 0x100, &sample_time());
        let time_ptr = SCRATCH + 0x100;
        let buffer = SCRATCH + 0x200;
        let picture = SCRATCH + 0x300;
        for (index, unit) in "HH:mm:ss".encode_utf16().enumerate() {
            win32
                .memory
                .write_u16(picture + index as u64 * 2, unit)
                .unwrap();
        }
        win32.memory.write_u16(picture + 16, 0).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetTimeFormatW",
                &[0x0409, 0, time_ptr, picture, buffer, 64],
            ),
            Some(9)
        );
        assert_eq!(read_wide(&win32, buffer), "13:05:09");
        // ANSI output: one byte per character plus NUL.
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetTimeFormatA",
                &[0x0409, 0, time_ptr, 0, buffer, 64],
            ),
            Some(11)
        );
        let mut bytes = Vec::new();
        for index in 0..16u64 {
            let byte = win32.memory.read_u8(buffer + index).unwrap();
            if byte == 0 {
                break;
            }
            bytes.push(byte);
        }
        assert_eq!(String::from_utf8(bytes).unwrap(), "1:05:09 PM");
    }

    #[test]
    fn dpi_awareness_is_set_once() {
        let mut win32 = setup();
        // Any earlier test may have won the race; the invariant is that once
        // set, awareness stays on and a second set is denied.
        let first = win32.dispatch("user32.dll", "SetProcessDPIAware", &[]);
        assert!(first == Some(1) || first == Some(0));
        assert_eq!(
            win32.dispatch("user32.dll", "IsProcessDPIAware", &[]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("user32.dll", "SetProcessDPIAware", &[]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_ACCESS_DENIED);
    }

    #[test]
    fn dpi_awareness_context_validation() {
        let mut win32 = setup();
        // Invalid context.
        assert_eq!(
            win32.dispatch("user32.dll", "SetProcessDpiAwarenessContext", &[7]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
        // Valid context (may be denied when awareness was already set).
        let result = win32.dispatch(
            "user32.dll",
            "SetProcessDpiAwarenessContext",
            &[u64::from(u32::MAX - 1)], // DPI_AWARENESS_CONTEXT_SYSTEM_AWARE
        );
        assert!(result == Some(1) || result == Some(0));
    }

    #[test]
    fn shcore_dpi_queries_are_state_independent() {
        let mut win32 = setup();
        // Invalid awareness values and null out-pointers are E_INVALIDARG.
        assert_eq!(
            win32.dispatch("shcore.dll", "SetProcessDpiAwareness", &[99]),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            win32.dispatch("shcore.dll", "GetProcessDpiAwareness", &[0, 0]),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            win32.dispatch("shcore.dll", "GetDpiForMonitor", &[1, 0, 0]),
            Some(E_INVALIDARG)
        );
        // A valid GetProcessDpiAwareness writes a documented level (the
        // process-wide level may already have been set by another test).
        assert_eq!(
            win32.dispatch("shcore.dll", "GetProcessDpiAwareness", &[0, SCRATCH]),
            Some(0)
        );
        assert!(win32.memory.read_u32(SCRATCH).unwrap() <= 2);
        // Every monitor reports 96 DPI.
        assert_eq!(
            win32.dispatch("shcore.dll", "GetDpiForMonitor", &[1, 1, SCRATCH + 4]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u32(SCRATCH + 4).unwrap(), 96);
    }

    #[test]
    fn get_dpi_for_window_uses_the_window_table() {
        let mut win32 = setup();
        assert_eq!(
            win32.dispatch("user32.dll", "GetDpiForWindow", &[0]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("user32.dll", "GetDpiForWindow", &[0x1234]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_WINDOW_HANDLE);
        let hwnd = win32.user32.create_dialog(0);
        assert_eq!(
            win32.dispatch("user32.dll", "GetDpiForWindow", &[hwnd]),
            Some(96)
        );
    }

    #[test]
    fn free_library_and_exit_thread_requests_thread_exit() {
        let mut win32 = setup();
        let base = win32
            .module_base("kernel32.dll")
            .expect("kernel32 registered");
        assert_eq!(
            win32.dispatch("kernel32.dll", "FreeLibraryAndExitThread", &[base, 7]),
            Some(0)
        );
        let requests = win32.take_scheduling_requests();
        assert!(requests.iter().any(|request| matches!(
            request,
            crate::scheduling::SchedulingRequest::ThreadExit { exit_code: 7, .. }
        )));
    }
}
